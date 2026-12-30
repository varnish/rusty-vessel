/*
 * Per-record query-matching C integration test for the Rusty Vessel client API.
 *
 * Exercises the stand-alone record-predicate surface (the varnishtest
 * logexpect use case): RUSTY_VESSEL_Session_compile_query builds a reusable
 * RUSTY_VESSEL_Query, RUSTY_VESSEL_Query_matches_record tests a single record
 * against a caller-supplied (xid, level, anchor_ms) context, and
 * RUSTY_VESSEL_Query_destroy releases it. Covers leaf tests, cross-record
 * mismatch, vxid resolution against the supplied context, the xid==0
 * "no context" rule, level filters, timestamp meta-fields ([@time],
 * [@delta] with and without an anchor), and compile-error paths.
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

static RUSTY_VESSEL_Query *
compile(RUSTY_VESSEL_Session *session, const char *expr)
{
	RUSTY_VESSEL_Query *q = NULL;
	assert(RUSTY_VESSEL_Session_compile_query(session, expr, &q) ==
	    RUSTY_VESSEL_E_OK);
	AN(q);
	return q;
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

	RUSTY_VESSEL_RecordId status_id = register_record(server, "status",
	    "%u16:code");
	RUSTY_VESSEL_RecordId requrl_id =
	    register_record(server, "requrl", "%t:line");
	printf("  Registered status + requrl record types\n");

	RUSTY_VESSEL_Session *session = NULL;
	assert(RUSTY_VESSEL_Session_connect(socket_path, "test-client", 5000,
	    &session) == RUSTY_VESSEL_E_OK);
	AN(session);

	uint64_t query_id = 0;
	assert(RUSTY_VESSEL_Session_add_query(session, "*", NULL, &query_id)
	    == RUSTY_VESSEL_E_OK);

	/* One transaction xid=100 carrying status=200 then requrl. */
	RUSTY_VESSEL_Log *txn = NULL;
	assert(RUSTY_VESSEL_Log_open_root(server, 100, 1, &txn) ==
	    RUSTY_VESSEL_E_OK);
	uint8_t *p;
	assert(RUSTY_VESSEL_Log_reserve(txn, status_id, 2, &p, NULL) ==
	    RUSTY_VESSEL_E_OK);
	uint16_t code = 200;
	memcpy(p, &code, 2);
	RUSTY_VESSEL_Log_commit(txn, 2, NULL);
	/* Text record: [truncation=0][prefix_len=0][delim_len=0][value]. */
	static const uint8_t textbuf[] = {
		0, 0, 0, '/', 'i', 'n', 'd', 'e', 'x', '.', 'h', 't', 'm', 'l',
	};
	assert(RUSTY_VESSEL_Log_reserve(txn, requrl_id, sizeof textbuf, &p,
	    NULL) == RUSTY_VESSEL_E_OK);
	memcpy(p, textbuf, sizeof textbuf);
	RUSTY_VESSEL_Log_commit(txn, sizeof textbuf, NULL);
	RUSTY_VESSEL_Log_close(&txn);
	printf("  Wrote txn xid=100 with status + requrl records\n");

	RUSTY_VESSEL_Event *event = poll_for_event(session);
	AN(event);
	assert(RUSTY_VESSEL_Event_kind(event) ==
	    RUSTY_VESSEL_EVENT_QUERY_READY);

	/* Grab the two records plus the visit's (xid, level) context. */
	RUSTY_VESSEL_RecordList *recs = NULL;
	assert(RUSTY_VESSEL_Event_records(event, &recs) == RUSTY_VESSEL_E_OK);
	assert(RUSTY_VESSEL_RecordList_count(recs) == 2);
	RUSTY_VESSEL_Record status_rec, requrl_rec;
	AN(RUSTY_VESSEL_RecordList_get(recs, 0, &status_rec));
	AN(RUSTY_VESSEL_RecordList_get(recs, 1, &requrl_rec));

	RUSTY_VESSEL_VisitList *visits = NULL;
	assert(RUSTY_VESSEL_Event_visits(event, &visits) == RUSTY_VESSEL_E_OK);
	assert(RUSTY_VESSEL_VisitList_count(visits) == 1);
	RUSTY_VESSEL_VisitInfo vi;
	AN(RUSTY_VESSEL_VisitList_get(visits, 0, &vi));
	assert(vi.xid == 100);

	/* The Event's focal (xid, level) mirror the matched visit's, so a
	 * consumer reading records via the flat RUSTY_VESSEL_Event_records path
	 * has the context to drive matches_record without walking the
	 * visits. */
	assert(RUSTY_VESSEL_Event_xid(event) == vi.xid);
	assert(RUSTY_VESSEL_Event_level(event) == vi.level);

	/* --- Leaf tests against a single record. --- */
	RUSTY_VESSEL_Query *q = compile(session, "requrl eq '/index.html'");
	AN(RUSTY_VESSEL_Query_matches_record(q, &requrl_rec, vi.xid, vi.level,
	    0));
	/* The same match, driven purely off the flat-path Event context. */
	AN(RUSTY_VESSEL_Query_matches_record(q, &requrl_rec,
	    RUSTY_VESSEL_Event_xid(event), RUSTY_VESSEL_Event_level(event), 0));
	/* Same query against the status record: different type, no match. */
	AZ(RUSTY_VESSEL_Query_matches_record(q, &status_rec, vi.xid, vi.level,
	    0));
	RUSTY_VESSEL_Query_destroy(&q);
	AZ(q);

	q = compile(session, "requrl eq '/other'");
	AZ(RUSTY_VESSEL_Query_matches_record(q, &requrl_rec, vi.xid, vi.level,
	    0));
	RUSTY_VESSEL_Query_destroy(&q);

	q = compile(session, "status[code] == 200");
	AN(RUSTY_VESSEL_Query_matches_record(q, &status_rec, vi.xid, vi.level,
	    0));
	RUSTY_VESSEL_Query_destroy(&q);
	printf("  Leaf tests: requrl / status matched against single records\n");

	/* --- Cross-record `and` can never hold for one record. --- */
	q = compile(session, "requrl and status");
	AZ(RUSTY_VESSEL_Query_matches_record(q, &requrl_rec, vi.xid, vi.level,
	    0));
	AZ(RUSTY_VESSEL_Query_matches_record(q, &status_rec, vi.xid, vi.level,
	    0));
	RUSTY_VESSEL_Query_destroy(&q);
	printf("  Cross-record `and`: unsatisfiable by a single record\n");

	/* --- vxid resolves against the supplied context. --- */
	q = compile(session, "vxid == 100");
	AN(RUSTY_VESSEL_Query_matches_record(q, &status_rec, 100, vi.level, 0));
	AZ(RUSTY_VESSEL_Query_matches_record(q, &status_rec, 200, vi.level, 0));
	/* xid==0 means "no transaction context": vxid can't be satisfied. */
	AZ(RUSTY_VESSEL_Query_matches_record(q, &status_rec, 0, vi.level, 0));
	RUSTY_VESSEL_Query_destroy(&q);
	printf("  vxid: matches supplied context; absent (xid=0) => false\n");

	/* --- Absent context leaves non-vxid terms untouched. --- */
	q = compile(session, "requrl eq '/index.html'");
	AN(RUSTY_VESSEL_Query_matches_record(q, &requrl_rec, 0, vi.level, 0));
	RUSTY_VESSEL_Query_destroy(&q);
	q = compile(session, "requrl eq '/index.html' or vxid == 999");
	AN(RUSTY_VESSEL_Query_matches_record(q, &requrl_rec, 0, vi.level, 0));
	RUSTY_VESSEL_Query_destroy(&q);
	q = compile(session, "requrl eq '/nope' or vxid == 999");
	AZ(RUSTY_VESSEL_Query_matches_record(q, &requrl_rec, 0, vi.level, 0));
	RUSTY_VESSEL_Query_destroy(&q);
	printf("  Absent context: non-vxid predicate still evaluates\n");

	/* --- Level filter resolves against the supplied level. --- */
	q = compile(session, "{2+}requrl");
	AZ(RUSTY_VESSEL_Query_matches_record(q, &requrl_rec, vi.xid, 0, 0));
	AZ(RUSTY_VESSEL_Query_matches_record(q, &requrl_rec, vi.xid, 1, 0));
	AN(RUSTY_VESSEL_Query_matches_record(q, &requrl_rec, vi.xid, 2, 0));
	AN(RUSTY_VESSEL_Query_matches_record(q, &requrl_rec, vi.xid, 3, 0));
	RUSTY_VESSEL_Query_destroy(&q);
	printf("  Level filter: {2+} honours the supplied level\n");

	/* --- [@time]: compares the record's own timestamp, no context. --- */
	char qbuf[128];
	uint64_t ts_ms = requrl_rec.timestamp_ms;
	assert(ts_ms > 0);
	assert(snprintf(qbuf, sizeof qbuf, "requrl[@time] > %llu",
	    (unsigned long long)(ts_ms / 1000 - 10)) < (int)sizeof qbuf);
	q = compile(session, qbuf);
	AN(RUSTY_VESSEL_Query_matches_record(q, &requrl_rec, 0, 0, 0));
	RUSTY_VESSEL_Query_destroy(&q);
	assert(snprintf(qbuf, sizeof qbuf, "requrl[@time] > %llu",
	    (unsigned long long)(ts_ms / 1000 + 10)) < (int)sizeof qbuf);
	q = compile(session, qbuf);
	AZ(RUSTY_VESSEL_Query_matches_record(q, &requrl_rec, 0, 0, 0));
	RUSTY_VESSEL_Query_destroy(&q);
	printf("  [@time]: record timestamp bracketed by epoch operands\n");

	/* --- [@delta]: resolves against the supplied anchor. --- */
	q = compile(session, "requrl[@delta] > 2.0");
	/* Anchor 5s before the record: delta is 5s. */
	AN(RUSTY_VESSEL_Query_matches_record(q, &requrl_rec, vi.xid, vi.level,
	    ts_ms - 5000));
	/* Anchor at the record itself: delta is 0. */
	AZ(RUSTY_VESSEL_Query_matches_record(q, &requrl_rec, vi.xid, vi.level,
	    ts_ms));
	/* anchor_ms==0 means "no anchor": [@delta] can't be satisfied. */
	AZ(RUSTY_VESSEL_Query_matches_record(q, &requrl_rec, vi.xid, vi.level,
	    0));
	RUSTY_VESSEL_Query_destroy(&q);
	/* The wildcard form dispatches through the catch-all path. */
	q = compile(session, "*[@delta] > 2.0");
	AN(RUSTY_VESSEL_Query_matches_record(q, &status_rec, vi.xid, vi.level,
	    status_rec.timestamp_ms - 5000));
	RUSTY_VESSEL_Query_destroy(&q);
	printf("  [@delta]: anchored matches; absent anchor => false\n");

	/* --- Meta-field compile errors surface like any other. --- */
	RUSTY_VESSEL_last_error_clear();
	RUSTY_VESSEL_Query *badmeta = NULL;
	assert(RUSTY_VESSEL_Session_compile_query(session, "requrl[@bogus] > 1",
	    &badmeta) == RUSTY_VESSEL_E_GENERAL);
	AZ(badmeta);
	AN(strstr(RUSTY_VESSEL_last_error(), "unknown meta-field"));
	printf("  Meta compile error: unknown meta-field diagnosed\n");

	/* --- Compile error surfaces via General + last_error. --- */
	RUSTY_VESSEL_last_error_clear();
	RUSTY_VESSEL_Query *bad = NULL;
	assert(RUSTY_VESSEL_Session_compile_query(session, "nosuchrecord",
	    &bad) == RUSTY_VESSEL_E_GENERAL);
	AZ(bad);
	AN(RUSTY_VESSEL_last_error());
	printf("  Compile error: %s\n", RUSTY_VESSEL_last_error());

	RUSTY_VESSEL_VisitList_destroy(&visits);
	RUSTY_VESSEL_RecordList_destroy(&recs);
	RUSTY_VESSEL_Event_destroy(&event);

	/* --- A type registered after connecting: refresh, SCHEMA_CHANGED. --- */
	/* A query naming it fails to compile... */
	RUSTY_VESSEL_last_error_clear();
	RUSTY_VESSEL_Query *late = NULL;
	assert(RUSTY_VESSEL_Session_compile_query(session, "latecomer",
	    &late) == RUSTY_VESSEL_E_GENERAL);
	AZ(late);
	/* ...register it on the server and refresh: it compiles before any
	 * poll... */
	(void)register_record(server, "latecomer", "%t:line");
	RUSTY_VESSEL_Session_refresh_schema(session);
	assert(RUSTY_VESSEL_Session_compile_query(session, "latecomer",
	    &late) == RUSTY_VESSEL_E_OK);
	AN(late);
	RUSTY_VESSEL_Query_destroy(&late);
	/* ...and the next poll announces it. */
	event = poll_for_event(session);
	AN(event);
	assert(RUSTY_VESSEL_Event_kind(event) ==
	    RUSTY_VESSEL_EVENT_SCHEMA_CHANGED);
	AN(RUSTY_VESSEL_Event_time_ms(event));
	RUSTY_VESSEL_Text *notice = NULL;
	assert(RUSTY_VESSEL_Event_render(event, NULL, NULL, &notice) ==
	    RUSTY_VESSEL_E_OK);
	RUSTY_VESSEL_Txt bytes = RUSTY_VESSEL_Text_bytes(notice);
	char line[256];
	size_t len = (size_t)(bytes.e - bytes.b);
	assert(len < sizeof line);
	memcpy(line, bytes.b, len);
	line[len] = '\0';
	AN(strstr(line, "schema: added latecomer"));
	RUSTY_VESSEL_Text_destroy(&notice);
	RUSTY_VESSEL_Event_destroy(&event);
	printf("  Discovery: a refresh took in a post-connect type, which "
	    "SCHEMA_CHANGED announced\n");

	RUSTY_VESSEL_Session_close(&session);
	RUSTY_VESSEL_Server_destroy(&server);
	AZ(rmdir(tempdir));

	printf("test_query_matches: PASSED\n");
	return (0);
}
