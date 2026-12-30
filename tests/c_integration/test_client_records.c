/*
 * Structured record-access C integration test for the Rusty Vessel client API.
 *
 * Builds on test_client.c: opens a query, feeds it a transaction
 * carrying typed records (u16, enum, text, timestamp), then walks the
 * resulting event's RUSTY_VESSEL_RecordList and reads fields by type
 * (read_u16, read_u8, read_enum, enum_value, read_ts), checking
 * type-mismatch and metadata accessors along the way. Also covers a with-context
 * query (RUSTY_VESSEL_VisitList over a root+child tree) and structured access
 * to a channel record.
 */

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <rusty-vessel/rusty-vessel.h>
#include "vas.h"

/* The next event, past the sources joining and leaving the session. */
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

static int
txt_eq(RUSTY_VESSEL_Txt t, const char *s)
{
	size_t len = strlen(s);
	return (size_t)(t.e - t.b) == len && memcmp(t.b, s, len) == 0;
}

/* A RUSTY_VESSEL_Record_render line opens with a fixed 24-char absolute
 * timestamp and a separating space; the identity onward is what varies.
 * Compare the remainder (from byte 25) so the assertion is independent
 * of the dynamic timestamp. */
static int
render_tail_eq(RUSTY_VESSEL_Txt t, const char *s)
{
	size_t len = (size_t)(t.e - t.b);
	size_t want = strlen(s);
	return len >= 25 && (len - 25) == want && memcmp(t.b + 25, s, want) == 0;
}

static RUSTY_VESSEL_RecordId
register_record(RUSTY_VESSEL_Server *server, const char *name, const char *fmt)
{
	RUSTY_VESSEL_RecordSpec *spec =
	    RUSTY_VESSEL_RecordSpec_new(RUSTY_VESSEL_FORMAT_VERSION, name);
	AN(spec);
	assert(RUSTY_VESSEL_RecordSpec_set_format(spec, fmt) ==
	    RUSTY_VESSEL_E_OK);
	RUSTY_VESSEL_RecordId id =
	    RUSTY_VESSEL_Server_register_record_type(server, spec);
	assert(id > 0);
	RUSTY_VESSEL_RecordSpec_destroy(&spec);
	return id;
}

/* As register_record, plus a record-level display template. */
static RUSTY_VESSEL_RecordId
register_record_display(RUSTY_VESSEL_Server *server, const char *name,
    const char *fmt, const char *display)
{
	RUSTY_VESSEL_RecordSpec *spec =
	    RUSTY_VESSEL_RecordSpec_new(RUSTY_VESSEL_FORMAT_VERSION, name);
	AN(spec);
	assert(RUSTY_VESSEL_RecordSpec_set_format(spec, fmt) ==
	    RUSTY_VESSEL_E_OK);
	assert(RUSTY_VESSEL_RecordSpec_set_display(spec, display) ==
	    RUSTY_VESSEL_E_OK);
	RUSTY_VESSEL_RecordId id =
	    RUSTY_VESSEL_Server_register_record_type(server, spec);
	assert(id > 0);
	RUSTY_VESSEL_RecordSpec_destroy(&spec);
	return id;
}

/* Pack `%s:host %s?:proxy`: two u16 slots, the presence bitmap byte, the
 * truncation bitmap byte, then each string as [u16 len][bytes]. `proxy`
 * NULL leaves the presence bit clear; nothing here truncates. */
static size_t
pack_via(uint8_t *buf, const char *host, const char *proxy)
{
	uint16_t host_len = (uint16_t)strlen(host);
	uint16_t at = 6;
	memcpy(buf, &at, 2);
	buf[4] = 0;
	buf[5] = 0;
	memcpy(buf + at, &host_len, 2);
	memcpy(buf + at + 2, host, host_len);
	size_t used = (size_t)at + 2 + host_len;
	if (proxy == NULL) {
		uint16_t none = 0;
		memcpy(buf + 2, &none, 2);
		return used;
	}
	uint16_t proxy_len = (uint16_t)strlen(proxy);
	uint16_t proxy_at = (uint16_t)used;
	memcpy(buf + 2, &proxy_at, 2);
	buf[4] = 0x01;
	memcpy(buf + proxy_at, &proxy_len, 2);
	memcpy(buf + proxy_at + 2, proxy, proxy_len);
	return used + 2 + proxy_len;
}

int main(void) {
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

	RUSTY_VESSEL_RecordId status_id =
	    register_record(server, "status", "%u16:code");
	RUSTY_VESSEL_RecordId method_id = register_record(server, "method",
	    "%enum(GET,POST,PUT,DELETE):method");
	RUSTY_VESSEL_RecordId log_id =
	    register_record(server, "log", "%t:line");
	RUSTY_VESSEL_RecordId checkpoint_id =
	    register_record(server, "checkpoint", "%ts:when");
	/* Conditional display groups: " via " belongs to the optional proxy
	 * and leaves with it, and the {!proxy: ...} group covers the absent
	 * branch. */
	RUSTY_VESSEL_RecordId via_id = register_record_display(server, "via",
	    "%s:host %s?:proxy", "{host}{? via {proxy}?}{!proxy: (direct)!}");
	printf("  Registered status + method + log + checkpoint + via record "
	    "types\n");

	RUSTY_VESSEL_Session *session = NULL;
	assert(RUSTY_VESSEL_Session_connect(socket_path, "test-client", 5000,
	    &session) == RUSTY_VESSEL_E_OK);
	AN(session);

	uint64_t query_id = 0;
	assert(RUSTY_VESSEL_Session_add_query(session, "*", NULL, &query_id)
	    == RUSTY_VESSEL_E_OK);

	/* One transaction carrying status=200 then method=POST(=1). */
	RUSTY_VESSEL_Log *txn = NULL;
	assert(RUSTY_VESSEL_Log_open_root(server, 100, 1, &txn) ==
	    RUSTY_VESSEL_E_OK);
	uint8_t *p;
	assert(RUSTY_VESSEL_Log_reserve(txn, status_id, 2, &p, NULL) ==
	    RUSTY_VESSEL_E_OK);
	uint16_t code = 200;
	memcpy(p, &code, 2);
	RUSTY_VESSEL_Log_commit(txn, 2, NULL);
	assert(RUSTY_VESSEL_Log_reserve(txn, method_id, 1, &p, NULL) ==
	    RUSTY_VESSEL_E_OK);
	*p = 1; /* POST */
	RUSTY_VESSEL_Log_commit(txn, 1, NULL);
	/* A Text record:
	 * [truncation][prefix_len][delim_len][prefix delim value].
	 * prefix="FETCH"(5), delim=" "(1), value="hello world"(11). */
	static const uint8_t textbuf[] = {
		0, 5, 1, 'F', 'E', 'T', 'C', 'H', ' ',
		'h', 'e', 'l', 'l', 'o', ' ', 'w', 'o', 'r', 'l', 'd',
	};
	assert(RUSTY_VESSEL_Log_reserve(txn, log_id, sizeof textbuf, &p,
	    NULL) == RUSTY_VESSEL_E_OK);
	memcpy(p, textbuf, sizeof textbuf);
	RUSTY_VESSEL_Log_commit(txn, sizeof textbuf, NULL);
	/* A timestamp record: 2023-11-14T22:13:20.789123Z as epoch micros. */
	int64_t when = 1700000000789123LL;
	assert(RUSTY_VESSEL_Log_reserve(txn, checkpoint_id, 8, &p, NULL) ==
	    RUSTY_VESSEL_E_OK);
	memcpy(p, &when, 8);
	RUSTY_VESSEL_Log_commit(txn, 8, NULL);
	/* Two `via` records: proxy present, then absent. */
	uint8_t viabuf[64];
	size_t vialen = pack_via(viabuf, "example.com", "proxy.example.com");
	assert(RUSTY_VESSEL_Log_reserve(txn, via_id, vialen, &p, NULL) ==
	    RUSTY_VESSEL_E_OK);
	memcpy(p, viabuf, vialen);
	RUSTY_VESSEL_Log_commit(txn, vialen, NULL);
	vialen = pack_via(viabuf, "example.com", NULL);
	assert(RUSTY_VESSEL_Log_reserve(txn, via_id, vialen, &p, NULL) ==
	    RUSTY_VESSEL_E_OK);
	memcpy(p, viabuf, vialen);
	RUSTY_VESSEL_Log_commit(txn, vialen, NULL);
	RUSTY_VESSEL_Log_close(&txn);
	printf("  Wrote txn xid=100 with status + method + log + checkpoint + "
	    "via records\n");

	RUSTY_VESSEL_Event *event = poll_for_event(session);
	AN(event);
	assert(RUSTY_VESSEL_Event_kind(event) ==
	    RUSTY_VESSEL_EVENT_QUERY_READY);

	/* --- Structured field access over the matched chain. --- */
	RUSTY_VESSEL_RecordList *recs = NULL;
	assert(RUSTY_VESSEL_Event_records(event, &recs) == RUSTY_VESSEL_E_OK);
	AN(recs);
	assert(RUSTY_VESSEL_RecordList_count(recs) == 6);

	RUSTY_VESSEL_Record rec;

	/* Record 0: status (u16 code). */
	AN(RUSTY_VESSEL_RecordList_get(recs, 0, &rec));
	assert(txt_eq(RUSTY_VESSEL_Record_name(&rec), "status"));
	assert(!RUSTY_VESSEL_Record_is_phantom(&rec));
	assert(RUSTY_VESSEL_Record_field_count(&rec) == 1);
	assert(txt_eq(RUSTY_VESSEL_Record_field_name(&rec, 0), "code"));
	RUSTY_VESSEL_FieldType ft;
	AN(RUSTY_VESSEL_Record_field_type(&rec, 0, &ft));
	assert(ft == RUSTY_VESSEL_FieldType_U16);
	assert(!RUSTY_VESSEL_Record_field_is_optional(&rec, 0));
	uint16_t got_code = 0;
	assert(RUSTY_VESSEL_Record_read_u16(&rec, 0, &got_code) ==
	    RUSTY_VESSEL_E_OK);
	assert(got_code == 200);
	/* Wrong reader -> type mismatch -> INVALID_ARG (no last_error). */
	RUSTY_VESSEL_last_error_clear();
	RUSTY_VESSEL_Txt sbuf;
	assert(RUSTY_VESSEL_Record_read_str(&rec, 0, &sbuf) ==
	    RUSTY_VESSEL_E_INVALID_ARG);
	AZ(RUSTY_VESSEL_last_error());
	/* Out-of-range field index -> INVALID_ARG. */
	assert(RUSTY_VESSEL_Record_read_u16(&rec, 9, &got_code) ==
	    RUSTY_VESSEL_E_INVALID_ARG);
	/* Payload render: the %u16:code display spec yields just "200". */
	RUSTY_VESSEL_Text *payload = NULL;
	assert(RUSTY_VESSEL_Record_render_payload(&rec, &payload) ==
	    RUSTY_VESSEL_E_OK);
	assert(txt_eq(RUSTY_VESSEL_Text_bytes(payload), "200"));
	RUSTY_VESSEL_Text_destroy(&payload);
	AZ(payload);
	/* Full-line render: a transaction record has no channel name, so
	 * the identity is `#<xid>` (here #100). Compact + marker-less form
	 * (markers off so no `=`, pad off so single-spaced) is exact. */
	RUSTY_VESSEL_RenderOptions compact = { .markers = false, .pad = false };
	RUSTY_VESSEL_Text *line = NULL;
	assert(RUSTY_VESSEL_Record_render(&rec, &compact, &line) ==
	    RUSTY_VESSEL_E_OK);
	assert(render_tail_eq(RUSTY_VESSEL_Text_bytes(line),
	    "#100 status 200"));
	RUSTY_VESSEL_Text_destroy(&line);
	/* Padded (markers still off): the identity begins one space past the
	 * timestamp field, and the tail is id + name + payload with
	 * single-space separators. Expressed through the exported layout
	 * constants, which both documents the offsets and checks the header
	 * mirrors the library's grid (`#100` is 4 bytes, `200` is 3). */
	RUSTY_VESSEL_RenderOptions padded = { .markers = false, .pad = true };
	assert(RUSTY_VESSEL_Record_render(&rec, &padded, &line) ==
	    RUSTY_VESSEL_E_OK);
	RUSTY_VESSEL_Txt lb = RUSTY_VESSEL_Text_bytes(line);
	size_t id_off = RUSTY_VESSEL_LAYOUT_TS_W + 1;
	size_t tail =
	    RUSTY_VESSEL_LAYOUT_ID_W + 1 + RUSTY_VESSEL_LAYOUT_NAME_W + 1 + 3;
	assert((size_t)(lb.e - lb.b) - id_off == tail);
	assert(memcmp(lb.b + id_off, "#100", 4) == 0);
	assert(memcmp(lb.e - 3, "200", 3) == 0);
	RUSTY_VESSEL_Text_destroy(&line);
	/* Default options (NULL) turn markers on: the line gains the `=`
	 * standalone-record marker padded to the 4-column marker field. */
	assert(RUSTY_VESSEL_Record_render(&rec, NULL, &line) ==
	    RUSTY_VESSEL_E_OK);
	RUSTY_VESSEL_Txt db = RUSTY_VESSEL_Text_bytes(line);
	assert(memcmp(db.b, "=   ", 4) == 0);
	RUSTY_VESSEL_Text_destroy(&line);
	printf("  status: code=%u (field name/type/read/render verified)\n",
	    got_code);

	/* Record 1: method (enum). */
	AN(RUSTY_VESSEL_RecordList_get(recs, 1, &rec));
	assert(txt_eq(RUSTY_VESSEL_Record_name(&rec), "method"));
	AN(RUSTY_VESSEL_Record_field_type(&rec, 0, &ft));
	assert(ft == RUSTY_VESSEL_FieldType_Enum);
	uint8_t raw = 0;
	assert(RUSTY_VESSEL_Record_read_u8(&rec, 0, &raw) == RUSTY_VESSEL_E_OK);
	assert(raw == 1);
	RUSTY_VESSEL_Txt variant;
	assert(RUSTY_VESSEL_Record_read_enum(&rec, 0, &variant) ==
	    RUSTY_VESSEL_E_OK);
	assert(txt_eq(variant, "POST"));
	uint8_t v = 0;
	/* case-insensitive */
	AN(RUSTY_VESSEL_Record_enum_value(&rec, 0, "post", &v));
	assert(v == 1);
	AN(RUSTY_VESSEL_Record_enum_value(&rec, 0, "PUT", &v));
	assert(v == 2);
	AZ(RUSTY_VESSEL_Record_enum_value(&rec, 0, "NOPE", &v));
	/* Payload render: the enum display resolves value 1 to "POST". */
	assert(RUSTY_VESSEL_Record_render_payload(&rec, &payload) ==
	    RUSTY_VESSEL_E_OK);
	assert(txt_eq(RUSTY_VESSEL_Text_bytes(payload), "POST"));
	RUSTY_VESSEL_Text_destroy(&payload);
	printf("  method: raw=%u variant=POST, enum_value + render verified\n",
	    raw);

	/* Record 2: log (Text). Exercise the read_text_* family. */
	AN(RUSTY_VESSEL_RecordList_get(recs, 2, &rec));
	assert(txt_eq(RUSTY_VESSEL_Record_name(&rec), "log"));
	AN(RUSTY_VESSEL_Record_field_type(&rec, 0, &ft));
	assert(ft == RUSTY_VESSEL_FieldType_Text);
	RUSTY_VESSEL_Txt t;
	assert(RUSTY_VESSEL_Record_read_text_prefix(&rec, 0, &t) ==
	    RUSTY_VESSEL_E_OK);
	assert(txt_eq(t, "FETCH"));
	assert(RUSTY_VESSEL_Record_read_text_delimiter(&rec, 0, &t) ==
	    RUSTY_VESSEL_E_OK);
	assert(txt_eq(t, " "));
	assert(RUSTY_VESSEL_Record_read_text_value(&rec, 0, &t) ==
	    RUSTY_VESSEL_E_OK);
	assert(txt_eq(t, "hello world"));
	assert(RUSTY_VESSEL_Record_read_text_full(&rec, 0, &t) ==
	    RUSTY_VESSEL_E_OK);
	assert(txt_eq(t, "FETCH hello world"));
	assert(RUSTY_VESSEL_Record_read_text_subfield(&rec, 0, 1, &t) ==
	    RUSTY_VESSEL_E_OK);
	assert(txt_eq(t, "hello"));
	assert(RUSTY_VESSEL_Record_read_text_subfield(&rec, 0, 2, &t) ==
	    RUSTY_VESSEL_E_OK);
	assert(txt_eq(t, "world"));
	/* Subfield past the end -> NOT_FOUND. */
	assert(RUSTY_VESSEL_Record_read_text_subfield(&rec, 0, 3, &t) ==
	    RUSTY_VESSEL_E_NOT_FOUND);
	/* Wrong reader for a Text field -> type mismatch -> INVALID_ARG. */
	assert(RUSTY_VESSEL_Record_read_str(&rec, 0, &t) ==
	    RUSTY_VESSEL_E_INVALID_ARG);
	/* Payload render: the %t:line display spec yields the full text. */
	assert(RUSTY_VESSEL_Record_render_payload(&rec, &payload) ==
	    RUSTY_VESSEL_E_OK);
	assert(txt_eq(RUSTY_VESSEL_Text_bytes(payload), "FETCH hello world"));
	RUSTY_VESSEL_Text_destroy(&payload);
	printf("  log: text prefix/delimiter/value/full/subfield/render "
	    "verified\n");

	/* Record 3: checkpoint (%ts when). */
	AN(RUSTY_VESSEL_RecordList_get(recs, 3, &rec));
	assert(txt_eq(RUSTY_VESSEL_Record_name(&rec), "checkpoint"));
	assert(RUSTY_VESSEL_Record_field_count(&rec) == 1);
	assert(txt_eq(RUSTY_VESSEL_Record_field_name(&rec, 0), "when"));
	AN(RUSTY_VESSEL_Record_field_type(&rec, 0, &ft));
	assert(ft == RUSTY_VESSEL_FieldType_Timestamp);
	int64_t got_when = 0;
	assert(RUSTY_VESSEL_Record_read_ts(&rec, 0, &got_when) ==
	    RUSTY_VESSEL_E_OK);
	assert(got_when == when);
	/* A sibling scalar reader is a type mismatch, not an alias. */
	int64_t got_i64 = 0;
	assert(RUSTY_VESSEL_Record_read_i64(&rec, 0, &got_i64) ==
	    RUSTY_VESSEL_E_INVALID_ARG);
	/* Payload render: default %ts display is ISO-8601 UTC micros. */
	assert(RUSTY_VESSEL_Record_render_payload(&rec, &payload) ==
	    RUSTY_VESSEL_E_OK);
	assert(txt_eq(RUSTY_VESSEL_Text_bytes(payload),
	    "2023-11-14T22:13:20.789123Z"));
	RUSTY_VESSEL_Text_destroy(&payload);
	printf("  checkpoint: read_ts + type mismatch + ISO render "
	    "verified\n");

	/* Records 4 and 5: the same `via` display over both presence states.
	 * The template travelled with the schema, so the client renders the
	 * conditional groups without the server's help. */
	AN(RUSTY_VESSEL_RecordList_get(recs, 4, &rec));
	assert(txt_eq(RUSTY_VESSEL_Record_name(&rec), "via"));
	assert(RUSTY_VESSEL_Record_field_is_optional(&rec, 1));
	assert(RUSTY_VESSEL_Record_render_payload(&rec, &payload) ==
	    RUSTY_VESSEL_E_OK);
	assert(txt_eq(RUSTY_VESSEL_Text_bytes(payload),
	    "example.com via proxy.example.com"));
	RUSTY_VESSEL_Text_destroy(&payload);
	AN(RUSTY_VESSEL_RecordList_get(recs, 5, &rec));
	assert(RUSTY_VESSEL_Record_read_str(&rec, 1, &sbuf) ==
	    RUSTY_VESSEL_E_NOT_FOUND);
	assert(RUSTY_VESSEL_Record_render_payload(&rec, &payload) ==
	    RUSTY_VESSEL_E_OK);
	assert(txt_eq(RUSTY_VESSEL_Text_bytes(payload),
	    "example.com (direct)"));
	RUSTY_VESSEL_Text_destroy(&payload);
	printf("  via: conditional groups render both presence branches\n");

	RUSTY_VESSEL_RecordList_destroy(&recs);
	AZ(recs);

	/* --- Visits over a contextless match: exactly one visit. --- */
	RUSTY_VESSEL_VisitList *visits = NULL;
	assert(RUSTY_VESSEL_Event_visits(event, &visits) == RUSTY_VESSEL_E_OK);
	assert(RUSTY_VESSEL_VisitList_count(visits) == 1);
	RUSTY_VESSEL_VisitInfo vi;
	AN(RUSTY_VESSEL_VisitList_get(visits, 0, &vi));
	assert(vi.depth == 0);
	assert(vi.xid == 100);
	AN(vi.matched);
	RUSTY_VESSEL_RecordList *vrecs = NULL;
	assert(RUSTY_VESSEL_VisitList_records(visits, 0, &vrecs) ==
	    RUSTY_VESSEL_E_OK);
	assert(RUSTY_VESSEL_RecordList_count(vrecs) == 6);
	RUSTY_VESSEL_RecordList_destroy(&vrecs);
	RUSTY_VESSEL_VisitList_destroy(&visits);
	RUSTY_VESSEL_Event_destroy(&event);
	printf("  Contextless match: single matched visit, records reachable\n");

	/* --- With-context query over a root+child tree. --- */
	uint64_t ctx_query = 0;
	{
		RUSTY_VESSEL_QueryOptions *qo = RUSTY_VESSEL_QueryOptions_new();
		AN(qo);
		RUSTY_VESSEL_QueryOptions_set_with_context(qo, true);
		assert(RUSTY_VESSEL_Session_add_query(session, "*", qo,
		    &ctx_query) == RUSTY_VESSEL_E_OK);
		RUSTY_VESSEL_QueryOptions_destroy(&qo);
		AZ(qo);
	}
	RUSTY_VESSEL_Log *root = NULL, *child = NULL;
	assert(RUSTY_VESSEL_Log_open_root(server, 200, 1, &root) ==
	    RUSTY_VESSEL_E_OK);
	assert(RUSTY_VESSEL_Log_reserve(root, status_id, 2, &p, NULL) ==
	    RUSTY_VESSEL_E_OK);
	code = 200;
	memcpy(p, &code, 2);
	RUSTY_VESSEL_Log_commit(root, 2, NULL);
	assert(RUSTY_VESSEL_Log_open_child(root, 201,
	    RUSTY_VESSEL_Log_level(root) + 1, &child) == RUSTY_VESSEL_E_OK);
	assert(RUSTY_VESSEL_Log_reserve(child, status_id, 2, &p, NULL) ==
	    RUSTY_VESSEL_E_OK);
	code = 404;
	memcpy(p, &code, 2);
	RUSTY_VESSEL_Log_commit(child, 2, NULL);
	RUSTY_VESSEL_Log_close(&child);
	RUSTY_VESSEL_Log_close(&root);
	printf("  Wrote root(200) + child(201) tree\n");

	/* Drain events until the context match (source == ctx_query) lands. */
	int saw_tree = 0;
	for (int i = 0; i < 20 && !saw_tree; i++) {
		event = poll_for_event(session);
		AN(event);
		if (RUSTY_VESSEL_Event_source_id(event) == ctx_query) {
			assert(RUSTY_VESSEL_Event_visits(event, &visits) ==
			    RUSTY_VESSEL_E_OK);
			assert(RUSTY_VESSEL_VisitList_count(visits) == 2);
			uint64_t xids = 0;
			for (uintptr_t j = 0;
			    j < RUSTY_VESSEL_VisitList_count(visits); j++) {
				AN(RUSTY_VESSEL_VisitList_get(visits, j, &vi));
				xids |= vi.xid;
			}
			/* root(200) | child(201) bits both present. */
			assert(xids == (200 | 201));
			RUSTY_VESSEL_VisitList_destroy(&visits);
			saw_tree = 1;
		}
		RUSTY_VESSEL_Event_destroy(&event);
	}
	AN(saw_tree);
	printf("  Context match: 2 visits (root + child) walked\n");

	/* --- Structured access to a channel record. --- */
	RUSTY_VESSEL_Log *chan = NULL;
	assert(RUSTY_VESSEL_Log_new_channel(server, 7,
	    RUSTY_VESSEL_BACKLOG_UNBOUNDED, 0, &chan) == RUSTY_VESSEL_E_OK);
	assert(RUSTY_VESSEL_Log_reserve(chan, status_id, 2, &p, NULL) ==
	    RUSTY_VESSEL_E_OK);
	code = 503;
	memcpy(p, &code, 2);
	RUSTY_VESSEL_Log_commit(chan, 2, NULL);
	assert(RUSTY_VESSEL_Log_register_channel(chan, "events", NULL) ==
	    RUSTY_VESSEL_E_OK);

	uint64_t chan_id = 0;
	assert(RUSTY_VESSEL_Session_subscribe_channel(session, "events",
	    RUSTY_VESSEL_REPLAY_PAST_THEN_LIVE, &chan_id)
	    == RUSTY_VESSEL_E_OK);

	int saw_chan = 0;
	for (int i = 0; i < 20 && !saw_chan; i++) {
		event = poll_for_event(session);
		AN(event);
		if (RUSTY_VESSEL_Event_kind(event) ==
		    RUSTY_VESSEL_EVENT_CHANNEL_READY) {
			assert(RUSTY_VESSEL_Event_records(event, &recs) ==
			    RUSTY_VESSEL_E_OK);
			assert(RUSTY_VESSEL_RecordList_count(recs) == 1);
			AN(RUSTY_VESSEL_RecordList_get(recs, 0, &rec));
			assert(txt_eq(RUSTY_VESSEL_Record_name(&rec),
			    "status"));
			got_code = 0;
			assert(RUSTY_VESSEL_Record_read_u16(&rec, 0,
			    &got_code) == RUSTY_VESSEL_E_OK);
			assert(got_code == 503);
			/* The record names its channel by category, without a
			 * label. */
			assert(txt_eq(rec.channel_category, "events"));
			assert(rec.channel_label.b == rec.channel_label.e);
			/* Full-line render: a registered channel's record uses
			 * the `@<channel>` identity (the xid is not rendered). */
			RUSTY_VESSEL_Text *cline = NULL;
			RUSTY_VESSEL_RenderOptions copts = {
			    .markers = false, .pad = false };
			assert(RUSTY_VESSEL_Record_render(&rec, &copts,
			    &cline) == RUSTY_VESSEL_E_OK);
			assert(render_tail_eq(RUSTY_VESSEL_Text_bytes(cline),
			    "@events status 503"));
			RUSTY_VESSEL_Text_destroy(&cline);
			RUSTY_VESSEL_RecordList_destroy(&recs);
			saw_chan = 1;
		}
		RUSTY_VESSEL_Event_destroy(&event);
	}
	AN(saw_chan);
	printf("  Channel record: structured read code=503\n");

	RUSTY_VESSEL_Log_close(&chan);
	RUSTY_VESSEL_Session_close(&session);
	RUSTY_VESSEL_Server_destroy(&server);
	AZ(rmdir(tempdir));

	printf("test_client_records: PASSED\n");
	return (0);
}
