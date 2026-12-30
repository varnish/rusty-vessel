/*
 * Consumer-side (client) C integration test for Rusty Vessel.
 *
 * Drives the RUSTY_VESSEL_Session surface against an in-process server: it
 * connects a session, exercises ping / server-name / connection-id /
 * describe-query introspection, opens a query and feeds it a finalized
 * transaction through the writer-side API, then polls the event loop
 * until the QueryReady match surfaces and renders it. It also registers
 * a named channel, writes a record into it, subscribes, and confirms
 * the ChannelReady event renders. It stops the server, turns
 * reconnecting off and on again at the disconnect, and reconnects the
 * session to the next one, then has the server end the connection.
 * Owned returns (Event, Text, lists) are released through their destroy
 * functions.
 *
 * The server and client live in one process, exactly like the Rust
 * client integration tests: the server's accept/deliver work runs on
 * its own background thread while this thread drives both the writer
 * and the session.
 */

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include <rusty-vessel/rusty-vessel.h>
#include "vas.h"

/* Poll the session until an event arrives or the attempt budget is
 * exhausted, past the sources joining and leaving it. Each attempt
 * waits up to 200ms; ~3s total. Returns the owned event (caller
 * destroys) or NULL if none arrived. */
static RUSTY_VESSEL_Event *
poll_for_event(RUSTY_VESSEL_Session *session)
{
	for (int i = 0; i < 15; i++) {
		RUSTY_VESSEL_Event *event = NULL;
		assert(RUSTY_VESSEL_Session_poll(session, 200, &event) ==
		    RUSTY_VESSEL_E_OK);
		if (event == NULL)
			continue;
		if (RUSTY_VESSEL_Event_kind(event) !=
		    RUSTY_VESSEL_EVENT_SOURCE_ADDED &&
		    RUSTY_VESSEL_Event_kind(event) !=
		    RUSTY_VESSEL_EVENT_SOURCE_ENDED)
			return event;
		RUSTY_VESSEL_Event_destroy(&event);
	}
	return NULL;
}

/* Milliseconds since the Unix epoch, now. */
static uint64_t
now_ms(void)
{
	struct timespec ts;

	AZ(clock_gettime(CLOCK_REALTIME, &ts));
	return ((uint64_t)ts.tv_sec * 1000 + (uint64_t)ts.tv_nsec / 1000000);
}

/* Assert `event` happened between `since` and now. */
static void
check_time(RUSTY_VESSEL_Event *event, uint64_t since)
{
	uint64_t t = RUSTY_VESSEL_Event_time_ms(event);

	assert(t >= since);
	assert(t <= now_ms());
}

/* Render an event (passing `focus` as the matched-header marker, or
 * NULL for none), assert the buffer is non-empty, optionally assert it
 * contains `expect`, and print it. */
static void
render_and_print(RUSTY_VESSEL_Event *event, const char *what, const char *focus,
    const char *expect)
{
	RUSTY_VESSEL_Text *text = NULL;
	assert(RUSTY_VESSEL_Event_render(event, focus, NULL, &text) ==
	    RUSTY_VESSEL_E_OK);
	AN(text);
	RUSTY_VESSEL_Txt bytes = RUSTY_VESSEL_Text_bytes(text);
	assert(bytes.e > bytes.b);
	if (expect != NULL) {
		char tmp[1024];
		int n = (int)(bytes.e - bytes.b);
		assert(n < (int)sizeof tmp);
		memcpy(tmp, bytes.b, n);
		tmp[n] = '\0';
		assert(strstr(tmp, expect) != NULL);
	}
	printf("  %s rendered:\n%.*s", what,
	    (int)(bytes.e - bytes.b), bytes.b);
	RUSTY_VESSEL_Text_destroy(&text);
	AZ(text);
}

/* Copy a session-side dump into `buf`, asserting the call succeeded. */
static void
session_dump(RUSTY_VESSEL_Session *session, RUSTY_VESSEL_DumpFormat format,
    bool include_unlisted, char *buf, size_t cap)
{
	RUSTY_VESSEL_Text *dump = NULL;
	int n;

	assert(RUSTY_VESSEL_Session_dump_schema(session, format,
	    include_unlisted, &dump) == RUSTY_VESSEL_E_OK);
	AN(dump);
	RUSTY_VESSEL_Txt bytes = RUSTY_VESSEL_Text_bytes(dump);
	n = (int)(bytes.e - bytes.b);
	assert(n > 0);
	assert(n < (int)cap);
	memcpy(buf, bytes.b, n);
	buf[n] = '\0';
	RUSTY_VESSEL_Text_destroy(&dump);
	AZ(dump);
}

/* As `session_dump`, from the producer side. */
static void
server_dump(RUSTY_VESSEL_Server *server, RUSTY_VESSEL_DumpFormat format,
    bool include_unlisted, char *buf, size_t cap)
{
	RUSTY_VESSEL_Text *dump = NULL;
	int n;

	assert(RUSTY_VESSEL_Server_dump_schema(server, format, include_unlisted,
	    &dump) == RUSTY_VESSEL_E_OK);
	AN(dump);
	RUSTY_VESSEL_Txt bytes = RUSTY_VESSEL_Text_bytes(dump);
	n = (int)(bytes.e - bytes.b);
	assert(n > 0);
	assert(n < (int)cap);
	memcpy(buf, bytes.b, n);
	buf[n] = '\0';
	RUSTY_VESSEL_Text_destroy(&dump);
	AZ(dump);
}

/* Whether `t` holds exactly the bytes of `s`. */
static int
txt_is(RUSTY_VESSEL_Txt t, const char *s)
{
	size_t n = strlen(s);

	if (n == 0)
		return (t.b == t.e);
	return ((size_t)(t.e - t.b) == n && memcmp(t.b, s, n) == 0);
}

/* Whether `t` starts with the bytes of `s`. */
static int
txt_starts(RUSTY_VESSEL_Txt t, const char *s)
{
	size_t n = strlen(s);

	return ((size_t)(t.e - t.b) >= n && memcmp(t.b, s, n) == 0);
}

/* Assert `event` holds one record, whose channel category and label are
 * `category` and `label`, at `level`, and whose compact render ends in
 * `tail`. The event gives the record's channel too, and no time. */
static void
check_channel_record(RUSTY_VESSEL_Event *event, const char *category,
    const char *label, uint8_t level, const char *tail)
{
	RUSTY_VESSEL_RecordList *recs = NULL;
	RUSTY_VESSEL_Record rec;
	RUSTY_VESSEL_RenderOptions compact = { .markers = false, .pad = false };
	RUSTY_VESSEL_Text *line = NULL;
	size_t n = strlen(tail);

	assert(RUSTY_VESSEL_Event_records(event, &recs) == RUSTY_VESSEL_E_OK);
	assert(RUSTY_VESSEL_RecordList_count(recs) == 1);
	AN(RUSTY_VESSEL_RecordList_get(recs, 0, &rec));
	assert(txt_is(rec.channel_category, category));
	assert(txt_is(rec.channel_label, label));
	assert(rec.level == level);
	assert(RUSTY_VESSEL_Event_xid(event) == rec.xid);
	assert(txt_is(RUSTY_VESSEL_Event_channel_category(event), category));
	assert(txt_is(RUSTY_VESSEL_Event_channel_label(event), label));
	assert(RUSTY_VESSEL_Event_level(event) == level);
	AZ(RUSTY_VESSEL_Event_time_ms(event));
	assert(RUSTY_VESSEL_Record_render(&rec, &compact, &line) ==
	    RUSTY_VESSEL_E_OK);
	RUSTY_VESSEL_Txt bytes = RUSTY_VESSEL_Text_bytes(line);
	assert((size_t)(bytes.e - bytes.b) >= n);
	assert(memcmp(bytes.e - n, tail, n) == 0);
	RUSTY_VESSEL_Text_destroy(&line);
	RUSTY_VESSEL_RecordList_destroy(&recs);
}

/* Dump the session's schema and report whether `needle` appears, asserting the
 * call itself succeeded. `want` is the expected presence (1) or absence (0). */
static int
dump_contains(RUSTY_VESSEL_Session *session, RUSTY_VESSEL_DumpFormat format,
    bool include_unlisted, const char *needle, int want)
{
	char buf[8192];
	int found;

	session_dump(session, format, include_unlisted, buf, sizeof buf);
	found = strstr(buf, needle) != NULL;
	if (found != want)
		printf("  dump_schema: %s %s\n%s\n",
		    want ? "missing" : "unexpected", needle, buf);
	return (found == want);
}

int main(void) {
	uint64_t start_ms = now_ms();
	const char *tmp = getenv("TMPDIR");
	if (tmp == NULL || *tmp == '\0')
		tmp = "/tmp";

	char tempdir[1024];
	char socket_path[1024];
	assert(snprintf(tempdir, sizeof tempdir, "%s/rusty-vessel-XXXXXX", tmp)
	    < (int)sizeof tempdir);
	AN(mkdtemp(tempdir));
	assert(snprintf(socket_path, sizeof socket_path, "%s/listen", tempdir)
	    < (int)sizeof socket_path);

	RUSTY_VESSEL_Server *server =
	    RUSTY_VESSEL_Server_new(socket_path, NULL, NULL);
	AN(server);
	RUSTY_VESSEL_Server_start_accepting(server);

	/* Register a "status" record type carrying a u16 code. */
	RUSTY_VESSEL_RecordSpec *spec =
	    RUSTY_VESSEL_RecordSpec_new(RUSTY_VESSEL_FORMAT_VERSION, "status");
	AN(spec);
	assert(RUSTY_VESSEL_RecordSpec_set_format(spec, "%u16:code") ==
	    RUSTY_VESSEL_E_OK);
	RUSTY_VESSEL_RecordId status_id =
	    RUSTY_VESSEL_Server_register_record_type(server, spec);
	assert(status_id > 0);
	RUSTY_VESSEL_RecordSpec_destroy(&spec);
	AZ(spec);
	printf("  Created server, registered status id=0x%llx\n",
	    (long long)status_id);

	/* --- Connection-time rejections (categorical, no last_error). --- */
	RUSTY_VESSEL_last_error_clear();
	RUSTY_VESSEL_Session *bad = NULL;
	assert(RUSTY_VESSEL_Session_connect(NULL, "c", 5000, &bad) ==
	    RUSTY_VESSEL_E_INVALID_ARG);
	AZ(bad);
	AZ(RUSTY_VESSEL_last_error());
	printf("  connect(path=NULL): INVALID_ARG, no last_error\n");

	/* --- Happy path: connect a session. --- */
	RUSTY_VESSEL_Session *session = NULL;
	assert(RUSTY_VESSEL_Session_connect(socket_path, "test-client", 5000,
	    &session) == RUSTY_VESSEL_E_OK);
	AN(session);
	printf("  Connected session\n");

	/* Introspection. */
	assert(RUSTY_VESSEL_Session_ping(session) == RUSTY_VESSEL_E_OK);
	RUSTY_VESSEL_Txt name = RUSTY_VESSEL_Session_server_name(session);
	assert(name.e > name.b);
	printf("  ping ok; server name=%.*s; connection_id=%llu\n",
	    (int)(name.e - name.b), name.b,
	    (unsigned long long)RUSTY_VESSEL_Session_connection_id(session));
	/* The server sends no info. */
	AN(txt_is(RUSTY_VESSEL_Session_server_info(session), ""));

	/* Expecting a server name: another one is refused at once, setting
	 * nothing, and the server's own is kept through the reconnect to
	 * the next server of that name below. Categorical, no last_error. */
	RUSTY_VESSEL_last_error_clear();
	assert(RUSTY_VESSEL_Session_expect_server_name(session, NULL) ==
	    RUSTY_VESSEL_E_INVALID_ARG);
	assert(RUSTY_VESSEL_Session_expect_server_name(session, "other") ==
	    RUSTY_VESSEL_E_WRONG_SERVER_NAME);
	AZ(RUSTY_VESSEL_last_error());
	assert(RUSTY_VESSEL_Session_expect_server_name(session,
	    "rusty-vessel-server") == RUSTY_VESSEL_E_OK);
	printf("  expect_server_name: WRONG_SERVER_NAME for another, OK for "
	    "its own\n");

	/* A fresh session with no readers is exhausted. */
	AN(RUSTY_VESSEL_Session_is_exhausted(session));

	/* describe_query returns the compiled pretty form. */
	RUSTY_VESSEL_Text *pretty = NULL;
	assert(RUSTY_VESSEL_Session_describe_query(session,
	    "status[code] == 200", NULL, &pretty) == RUSTY_VESSEL_E_OK);
	AN(pretty);
	RUSTY_VESSEL_Txt pbytes = RUSTY_VESSEL_Text_bytes(pretty);
	assert(pbytes.e > pbytes.b);
	printf("  describe_query ok (%d bytes)\n", (int)(pbytes.e - pbytes.b));
	RUSTY_VESSEL_Text_destroy(&pretty);

	/* --- Schema dump. --- */
	/* A second, unlisted record type: the flag rides the registry channel
	 * to this session, so filtering happens on what the server published. */
	RUSTY_VESSEL_RecordSpec *hspec =
	    RUSTY_VESSEL_RecordSpec_new(RUSTY_VESSEL_FORMAT_VERSION,
	    "debugonly");
	AN(hspec);
	assert(RUSTY_VESSEL_RecordSpec_set_format(hspec, "%u32:detail") ==
	    RUSTY_VESSEL_E_OK);
	RUSTY_VESSEL_RecordSpec_set_unlisted(hspec, true);
	assert(RUSTY_VESSEL_Server_register_record_type(server, hspec) > 0);
	RUSTY_VESSEL_RecordSpec_destroy(&hspec);
	AZ(hspec);

	/* Default dump: JSON, listed records only. */
	assert(dump_contains(session, RUSTY_VESSEL_DumpFormat_Json, false,
	    "\"status\"", 1));
	assert(dump_contains(session, RUSTY_VESSEL_DumpFormat_Json, false,
	    "debugonly", 0));
	/* Opting in brings the unlisted record back, flag and all. */
	assert(dump_contains(session, RUSTY_VESSEL_DumpFormat_Json, true,
	    "\"unlisted\": true", 1));
	/* TOML is the same tree in the importer's encoding. */
	assert(dump_contains(session, RUSTY_VESSEL_DumpFormat_Toml, false,
	    "[[records]]", 1));
	assert(dump_contains(session, RUSTY_VESSEL_DumpFormat_Toml, false,
	    "name = \"code\"", 1));
	/* Record ids are session state, not schema: never emitted. */
	assert(dump_contains(session, RUSTY_VESSEL_DumpFormat_Json, true,
	    "\"id\"", 0));
	printf("  dump_schema: unlisted filtered by default, both encodings ok\n");

	/* The producer-side dump needs no client and no drain, and must agree
	 * with what the consumer drained off the registry channel. */
	char cdump[8192], sdump[8192];
	session_dump(session, RUSTY_VESSEL_DumpFormat_Toml, true, cdump,
	    sizeof cdump);
	server_dump(server, RUSTY_VESSEL_DumpFormat_Toml, true, sdump,
	    sizeof sdump);
	assert(strcmp(cdump, sdump) == 0);
	server_dump(server, RUSTY_VESSEL_DumpFormat_Json, false, sdump,
	    sizeof sdump);
	assert(strstr(sdump, "debugonly") == NULL);
	printf("  Server_dump_schema agrees with the session view\n");

	/* "debugonly" was registered after connecting: the session
	 * announces it. */
	RUSTY_VESSEL_Event *changed = NULL;
	assert(RUSTY_VESSEL_Session_poll(session, 0, &changed) ==
	    RUSTY_VESSEL_E_OK);
	AN(changed);
	assert(RUSTY_VESSEL_Event_kind(changed) ==
	    RUSTY_VESSEL_EVENT_SCHEMA_CHANGED);
	check_time(changed, start_ms);
	render_and_print(changed, "SchemaChanged", NULL,
	    "schema: added debugonly");
	RUSTY_VESSEL_Event_destroy(&changed);

	/* --- Open a query and feed it a matching transaction. --- */
	uint64_t query_id = 0;
	assert(RUSTY_VESSEL_Session_add_query(session, "*", NULL, &query_id)
	    == RUSTY_VESSEL_E_OK);
	AZ(RUSTY_VESSEL_Session_is_exhausted(session));
	printf("  Opened query #%llu\n", (unsigned long long)query_id);

	/* The query joins the session ahead of anything naming it. */
	RUSTY_VESSEL_Event *added = NULL;
	assert(RUSTY_VESSEL_Session_poll(session, 0, &added) ==
	    RUSTY_VESSEL_E_OK);
	AN(added);
	assert(RUSTY_VESSEL_Event_kind(added) ==
	    RUSTY_VESSEL_EVENT_SOURCE_ADDED);
	assert(RUSTY_VESSEL_Event_source_id(added) == query_id);
	check_time(added, start_ms);
	render_and_print(added, "SourceAdded", NULL, "added: query \"*\"");
	RUSTY_VESSEL_Event_destroy(&added);

	/* Write + finalize a root transaction on the server side. */
	RUSTY_VESSEL_Log *txn = NULL;
	assert(RUSTY_VESSEL_Log_open_root(server, 100, 1, &txn) ==
	    RUSTY_VESSEL_E_OK);
	uint8_t *p;
	assert(RUSTY_VESSEL_Log_reserve(txn, status_id, 2, &p, NULL) ==
	    RUSTY_VESSEL_E_OK);
	uint16_t code = 200;
	memcpy(p, &code, 2);
	RUSTY_VESSEL_Log_commit(txn, 2, NULL);
	/* A producer holding the open log discovers its node index directly,
	 * without waiting for the transaction to complete. This is the idx it
	 * would hand a reader out-of-band. */
	uint32_t producer_idx = RUSTY_VESSEL_Log_idx(txn);
	AN(producer_idx);
	assert(RUSTY_VESSEL_Log_xid(txn) == 100);
	RUSTY_VESSEL_Log_close(&txn);
	AZ(txn);
	printf("  Wrote + finalized txn xid=100 (producer idx=%u)\n",
	    producer_idx);

	/* Poll until the QueryReady match surfaces. */
	RUSTY_VESSEL_Event *event = poll_for_event(session);
	AN(event);
	assert(RUSTY_VESSEL_Event_kind(event) ==
	    RUSTY_VESSEL_EVENT_QUERY_READY);
	assert(RUSTY_VESSEL_Event_source_id(event) == query_id);
	assert(RUSTY_VESSEL_Event_xid(event) == 100);
	printf("  QueryReady: source=%llu xid=%llu\n",
	    (unsigned long long)RUSTY_VESSEL_Event_source_id(event),
	    (unsigned long long)RUSTY_VESSEL_Event_xid(event));
	/* Render with a focus marker; the matched txn header must carry it. */
	render_and_print(event, "QueryReady", "MATCHED", "MATCHED");

	/* Discover the matched node's (idx, xid) and open a real-time channel
	 * view of it - the FFI reuse-race-guarded acquisition path. The event
	 * holds the node alive across the claim; the claim takes its own ref so
	 * the view outlives the event. */
	uint32_t matched_idx = RUSTY_VESSEL_Event_idx(event);
	AN(matched_idx);
	/* The idx a consumer discovers for a transaction is the same one its
	 * producer read off the open log handle. */
	assert(matched_idx == producer_idx);
	uint64_t view_id = 0;
	assert(RUSTY_VESSEL_Session_add_channel_view(session, matched_idx, 100,
	    &view_id) == RUSTY_VESSEL_E_OK);
	printf("  Opened channel view at (idx=%u, xid=100) => channel %llu\n",
	    matched_idx, (unsigned long long)view_id);
	/* A stale xid at the same slot is rejected by the reuse-race guard. */
	uint64_t stale_id = 0;
	assert(RUSTY_VESSEL_Session_add_channel_view(session, matched_idx, 999,
	    &stale_id) == RUSTY_VESSEL_E_NOT_FOUND);
	printf("  Stale (idx, xid) rejected with NOT_FOUND\n");

	RUSTY_VESSEL_Event_destroy(&event);
	AZ(event);

	/* The view delivers the matched node's record in real time, even after
	 * the originating query event is gone. */
	event = poll_for_event(session);
	AN(event);
	assert(RUSTY_VESSEL_Event_kind(event) ==
	    RUSTY_VESSEL_EVENT_CHANNEL_READY);
	assert(RUSTY_VESSEL_Event_source_id(event) == view_id);
	/* A view has no past. */
	AZ(RUSTY_VESSEL_Event_past(event));
	printf("  Channel view yielded the node's record (source=%llu)\n",
	    (unsigned long long)RUSTY_VESSEL_Event_source_id(event));
	/* A view's record has no channel name: it renders as `#<xid>`, at
	 * the level transaction 100 was opened at. */
	check_channel_record(event, "", "", 1, " #100 status 200");
	RUSTY_VESSEL_Event_destroy(&event);
	AZ(event);

	/* The transaction was finalized before the view opened, so with its
	 * record delivered the view ends, and its id is retired. */
	event = poll_for_event(session);
	AN(event);
	assert(RUSTY_VESSEL_Event_kind(event) ==
	    RUSTY_VESSEL_EVENT_CHANNEL_ENDED);
	assert(RUSTY_VESSEL_Event_source_id(event) == view_id);
	assert(RUSTY_VESSEL_Event_end_reason(event) ==
	    RUSTY_VESSEL_CHANNEL_END_CLOSED);
	render_and_print(event, "ChannelEnded", NULL, "closed: closed");
	RUSTY_VESSEL_Event_destroy(&event);
	AZ(event);
	uint64_t view_xid = 0;
	uint8_t view_level = 0;
	assert(RUSTY_VESSEL_Session_channel_info(session, view_id, 0, &view_xid,
	    &view_level) == RUSTY_VESSEL_E_NOT_FOUND);

	/* --- Named channel: write a record, subscribe, receive it. --- */
	RUSTY_VESSEL_Log *chan = NULL;
	assert(RUSTY_VESSEL_Log_new_channel(server, 7,
	    RUSTY_VESSEL_BACKLOG_UNBOUNDED, 0, &chan) == RUSTY_VESSEL_E_OK);
	assert(RUSTY_VESSEL_Log_reserve(chan, status_id, 2, &p, NULL) ==
	    RUSTY_VESSEL_E_OK);
	code = 404;
	memcpy(p, &code, 2);
	RUSTY_VESSEL_Log_commit(chan, 2, NULL);
	assert(RUSTY_VESSEL_Log_register_channel(chan, "events", "front") ==
	    RUSTY_VESSEL_E_OK);
	printf("  Registered channel \"events(front)\" with one record\n");

	/* list_channels sees it. */
	RUSTY_VESSEL_StringList *channels = NULL;
	assert(RUSTY_VESSEL_Session_list_channels(session, &channels) ==
	    RUSTY_VESSEL_E_OK);
	AN(channels);
	int saw_events = 0;
	for (uintptr_t i = 0; i < RUSTY_VESSEL_StringList_count(channels);
	    i++) {
		RUSTY_VESSEL_Txt cn;
		AN(RUSTY_VESSEL_StringList_get(channels, i, &cn));
		if (txt_is(cn, "events(front)"))
			saw_events = 1;
	}
	AN(saw_events);
	RUSTY_VESSEL_StringList_destroy(&channels);
	printf("  list_channels includes \"events(front)\"\n");

	/* An invalid pattern is refused. */
	uint64_t chan_id = 0;
	assert(RUSTY_VESSEL_Session_subscribe_channel(session, "a b",
	    RUSTY_VESSEL_REPLAY_PAST_THEN_LIVE, &chan_id)
	    == RUSTY_VESSEL_E_INVALID_ARG);
	assert(RUSTY_VESSEL_Session_subscribe_channel(session, "ev*",
	    RUSTY_VESSEL_REPLAY_PAST_THEN_LIVE, &chan_id)
	    == RUSTY_VESSEL_E_INVALID_ARG);
	printf("  Rejected invalid pattern: INVALID_ARG\n");

	/* Subscribe: the channel joins, then its record arrives. */
	assert(RUSTY_VESSEL_Session_subscribe_channel(session, "events(f*)",
	    RUSTY_VESSEL_REPLAY_PAST_THEN_LIVE, &chan_id) == RUSTY_VESSEL_E_OK);
	printf("  Subscribed to \"events(f*)\" => channel id %llu\n",
	    (unsigned long long)chan_id);

	event = poll_for_event(session);
	AN(event);
	assert(RUSTY_VESSEL_Event_kind(event) ==
	    RUSTY_VESSEL_EVENT_CHANNEL_JOINED);
	assert(RUSTY_VESSEL_Event_source_id(event) == chan_id);
	assert(RUSTY_VESSEL_Event_xid(event) == 7);
	assert(txt_is(RUSTY_VESSEL_Event_channel_category(event), "events"));
	assert(txt_is(RUSTY_VESSEL_Event_channel_label(event), "front"));
	assert(RUSTY_VESSEL_Event_end_reason(event) ==
	    RUSTY_VESSEL_CHANNEL_END_NONE);
	check_time(event, start_ms);
	render_and_print(event, "ChannelJoined", NULL, "joined: events(front)");
	RUSTY_VESSEL_Event_destroy(&event);

	event = poll_for_event(session);
	AN(event);
	assert(RUSTY_VESSEL_Event_kind(event) ==
	    RUSTY_VESSEL_EVENT_CHANNEL_READY);
	assert(RUSTY_VESSEL_Event_source_id(event) == chan_id);
	printf("  ChannelReady: source=%llu\n",
	    (unsigned long long)RUSTY_VESSEL_Event_source_id(event));
	/* Written before subscribing: past, flagged `P`. */
	AN(RUSTY_VESSEL_Event_past(event));
	render_and_print(event, "ChannelReady", NULL, "=   P ");
	check_channel_record(event, "events", "front", 0,
	    " @events(front) status 404");
	RUSTY_VESSEL_Event_destroy(&event);
	AZ(event);

	/* A past-only subscription reads the record, then leaves. */
	uint64_t past_id = 0;
	assert(RUSTY_VESSEL_Session_subscribe_channel(session, "events",
	    RUSTY_VESSEL_REPLAY_PAST_ONLY, &past_id) == RUSTY_VESSEL_E_OK);
	event = poll_for_event(session);
	AN(event);
	assert(RUSTY_VESSEL_Event_kind(event) ==
	    RUSTY_VESSEL_EVENT_CHANNEL_JOINED);
	assert(RUSTY_VESSEL_Event_source_id(event) == past_id);
	RUSTY_VESSEL_Event_destroy(&event);
	event = poll_for_event(session);
	AN(event);
	assert(RUSTY_VESSEL_Event_kind(event) ==
	    RUSTY_VESSEL_EVENT_CHANNEL_READY);
	assert(RUSTY_VESSEL_Event_source_id(event) == past_id);
	AN(RUSTY_VESSEL_Event_past(event));
	RUSTY_VESSEL_Event_destroy(&event);
	event = poll_for_event(session);
	AN(event);
	assert(RUSTY_VESSEL_Event_kind(event) ==
	    RUSTY_VESSEL_EVENT_CHANNEL_LEFT);
	assert(RUSTY_VESSEL_Event_source_id(event) == past_id);
	assert(RUSTY_VESSEL_Event_end_reason(event) ==
	    RUSTY_VESSEL_CHANNEL_END_PAST_COMPLETE);
	render_and_print(event, "ChannelLeft", NULL, "past complete");
	RUSTY_VESSEL_Event_destroy(&event);
	AZ(event);

	/* Closing the channel: it leaves the subscription. */
	RUSTY_VESSEL_Log_close(&chan);
	AZ(chan);
	event = poll_for_event(session);
	AN(event);
	assert(RUSTY_VESSEL_Event_kind(event) ==
	    RUSTY_VESSEL_EVENT_CHANNEL_LEFT);
	assert(RUSTY_VESSEL_Event_source_id(event) == chan_id);
	assert(RUSTY_VESSEL_Event_xid(event) == 7);
	assert(txt_is(RUSTY_VESSEL_Event_channel_category(event), "events"));
	assert(txt_is(RUSTY_VESSEL_Event_channel_label(event), "front"));
	assert(RUSTY_VESSEL_Event_end_reason(event) ==
	    RUSTY_VESSEL_CHANNEL_END_CLOSED);
	render_and_print(event, "ChannelLeft", NULL, "left: events(front)");
	RUSTY_VESSEL_Event_destroy(&event);
	AZ(event);

	/* --- The server stops: DISCONNECTED, then the session reconnects
	 * to the next server at the path. --- */
	uint64_t stopped_ms = now_ms();
	RUSTY_VESSEL_Server_destroy(&server);
	AZ(server);
	event = poll_for_event(session);
	AN(event);
	assert(RUSTY_VESSEL_Event_kind(event) ==
	    RUSTY_VESSEL_EVENT_DISCONNECTED);
	check_time(event, stopped_ms);
	RUSTY_VESSEL_Event_destroy(&event);
	AN(txt_starts(RUSTY_VESSEL_Session_disconnect_message(session),
	    "Shutdown"));
	AZ(RUSTY_VESSEL_Session_is_exhausted(session));
	/* Reconnecting off: the session stops at the disconnect, and poll
	 * has nothing, at once. */
	RUSTY_VESSEL_Session_set_reconnect(session, false);
	AN(RUSTY_VESSEL_Session_is_exhausted(session));
	assert(RUSTY_VESSEL_Session_poll(session, RUSTY_VESSEL_POLL_INFINITE,
	    &event) == RUSTY_VESSEL_E_OK);
	AZ(event);
	printf("  Reconnecting off: exhausted at the disconnect\n");
	RUSTY_VESSEL_Session_set_reconnect(session, true);
	AZ(RUSTY_VESSEL_Session_is_exhausted(session));
	uint64_t restarted_ms = now_ms();
	RUSTY_VESSEL_ServerSettings *restart =
	    RUSTY_VESSEL_ServerSettings_new();
	AN(restart);
	assert(RUSTY_VESSEL_ServerSettings_set_info(restart, "restarted") ==
	    RUSTY_VESSEL_E_OK);
	server = RUSTY_VESSEL_Server_new(socket_path, NULL, restart);
	AN(server);
	RUSTY_VESSEL_ServerSettings_destroy(&restart);
	RUSTY_VESSEL_Server_start_accepting(server);
	for (;;) {
		event = poll_for_event(session);
		AN(event);
		if (RUSTY_VESSEL_Event_kind(event) !=
		    RUSTY_VESSEL_EVENT_WAITING)
			break;
		check_time(event, stopped_ms);
		RUSTY_VESSEL_Event_destroy(&event);
	}
	assert(RUSTY_VESSEL_Event_kind(event) ==
	    RUSTY_VESSEL_EVENT_RECONNECTED);
	check_time(event, restarted_ms);
	RUSTY_VESSEL_Event_destroy(&event);
	AZ(event);
	AN(txt_is(RUSTY_VESSEL_Session_disconnect_message(session), ""));
	/* The name and info are the next server's. */
	AN(txt_is(RUSTY_VESSEL_Session_server_name(session),
	    "rusty-vessel-server"));
	AN(txt_is(RUSTY_VESSEL_Session_server_info(session), "restarted"));
	printf("  Server stopped: DISCONNECTED, then RECONNECTED to the next\n");

	/* --- The server ends the connection: a DISCONNECTED event. --- */
	assert(RUSTY_VESSEL_Server_shutdown_connection(server,
	    RUSTY_VESSEL_Session_connection_id(session)) == RUSTY_VESSEL_E_OK);
	event = poll_for_event(session);
	AN(event);
	assert(RUSTY_VESSEL_Event_kind(event) ==
	    RUSTY_VESSEL_EVENT_DISCONNECTED);
	assert(RUSTY_VESSEL_Event_source_id(event) == 0);
	render_and_print(event, "Disconnected", NULL,
	    "disconnected: ConnectionShutdown");
	RUSTY_VESSEL_Event_destroy(&event);
	AZ(event);
	AN(txt_starts(RUSTY_VESSEL_Session_disconnect_message(session),
	    "ConnectionShutdown"));
	/* The server ended it and runs on: the session does not reconnect. */
	AN(RUSTY_VESSEL_Session_is_exhausted(session));
	/* Then poll has nothing, at once. */
	assert(RUSTY_VESSEL_Session_poll(session, RUSTY_VESSEL_POLL_INFINITE,
	    &event) == RUSTY_VESSEL_E_OK);
	AZ(event);
	printf("  Server ended the connection: DISCONNECTED, then nothing\n");

	/* --- A session expecting a name ends at a server of another:
	 * poll returns WRONG_SERVER_NAME, and no RECONNECTED comes. --- */
	RUSTY_VESSEL_Session_close(&session);
	assert(RUSTY_VESSEL_Session_connect(socket_path, "test-client", 5000,
	    &session) == RUSTY_VESSEL_E_OK);
	assert(RUSTY_VESSEL_Session_expect_server_name(session,
	    "rusty-vessel-server") == RUSTY_VESSEL_E_OK);
	assert(RUSTY_VESSEL_Session_add_query(session, "*", NULL, &query_id)
	    == RUSTY_VESSEL_E_OK);
	RUSTY_VESSEL_Server_destroy(&server);
	event = poll_for_event(session);
	AN(event);
	assert(RUSTY_VESSEL_Event_kind(event) ==
	    RUSTY_VESSEL_EVENT_DISCONNECTED);
	RUSTY_VESSEL_Event_destroy(&event);
	RUSTY_VESSEL_ServerSettings *other = RUSTY_VESSEL_ServerSettings_new();
	AN(other);
	assert(RUSTY_VESSEL_ServerSettings_set_name(other, "other") ==
	    RUSTY_VESSEL_E_OK);
	server = RUSTY_VESSEL_Server_new(socket_path, NULL, other);
	AN(server);
	RUSTY_VESSEL_ServerSettings_destroy(&other);
	RUSTY_VESSEL_Server_start_accepting(server);
	RUSTY_VESSEL_last_error_clear();
	RUSTY_VESSEL_Error rc;
	for (int i = 0; i < 25; i++) {
		rc = RUSTY_VESSEL_Session_poll(session, 200, &event);
		if (rc != RUSTY_VESSEL_E_OK)
			break;
		if (event != NULL) {
			assert(RUSTY_VESSEL_Event_kind(event) !=
			    RUSTY_VESSEL_EVENT_RECONNECTED);
			RUSTY_VESSEL_Event_destroy(&event);
		}
	}
	assert(rc == RUSTY_VESSEL_E_WRONG_SERVER_NAME);
	AZ(RUSTY_VESSEL_last_error());
	AN(RUSTY_VESSEL_Session_is_exhausted(session));
	assert(RUSTY_VESSEL_Session_poll(session, RUSTY_VESSEL_POLL_INFINITE,
	    &event) == RUSTY_VESSEL_E_OK);
	AZ(event);
	printf("  Server of another name: WRONG_SERVER_NAME, exhausted\n");

	/* --- Teardown. --- */
	RUSTY_VESSEL_Session_close(&session);
	AZ(session);
	RUSTY_VESSEL_Server_destroy(&server);
	AZ(server);
	AZ(rmdir(tempdir));

	printf("test_client: PASSED\n");
	return (0);
}
