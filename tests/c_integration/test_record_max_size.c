/*
 * Record size limit test for the codegen-generated writers.
 *
 * A server configured with a small max_record_size makes the generated
 * RUSTY_VESSEL_log_cgtest_* functions cut their variable-length fields to fit
 * and flag what they cut. This drives them for real - no hand-packed
 * payloads - and reads the result back through a session: the surviving
 * bytes, the per-field truncation flag, and the two places truncation
 * shows in rendered text.
 *
 * Budget arithmetic is spelled out per case, because getting it wrong is
 * how a test like this passes for the wrong reason.
 */

#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <rusty-vessel/rusty-vessel.h>
#include "rusty-vessel-cgtest.h"
#include "vas.h"

/* UTF-8 for U+2026, the mark appended to a value that was cut. */
#define ELLIPSIS	"\xe2\x80\xa6"

/* The limit counts a record's marker and its rounding to 8 alongside
 * its payload, so a 40-byte limit leaves 32 bytes of payload - which is
 * what every case below reckons against. */
#define BUDGET		40
#define PAYLOAD		32

static RUSTY_VESSEL_Txt
txt(const char *s)
{
	RUSTY_VESSEL_Txt t;
	t.b = s;
	t.e = s + strlen(s);
	return t;
}

static int
txt_eq(RUSTY_VESSEL_Txt t, const char *want)
{
	size_t len = (size_t)(t.e - t.b);
	return len == strlen(want) && memcmp(t.b, want, len) == 0;
}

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

static void
check_str(RUSTY_VESSEL_Record *rec, size_t idx, const char *want, bool cut)
{
	RUSTY_VESSEL_Txt got;
	bool flag;
	assert(RUSTY_VESSEL_Record_read_str(rec, idx, &got) ==
	    RUSTY_VESSEL_E_OK);
	assert(txt_eq(got, want));
	assert(RUSTY_VESSEL_Record_field_is_truncated(rec, idx, &flag) ==
	    RUSTY_VESSEL_E_OK);
	assert(flag == cut);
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

	RUSTY_VESSEL_ServerSettings *settings =
	    RUSTY_VESSEL_ServerSettings_new();
	AN(settings);
	RUSTY_VESSEL_ServerSettings_set_max_record_size(settings, BUDGET);
	RUSTY_VESSEL_Server *server =
	    RUSTY_VESSEL_Server_new(socket_path, NULL, settings);
	AN(server);
	RUSTY_VESSEL_Server_start_accepting(server);
	RUSTY_VESSEL_ServerSettings_destroy(&settings);
	assert(RUSTY_VESSEL_Server_max_record_size(server) == BUDGET);
	printf("  Server with max_record_size=%d (payload %d)\n", BUDGET,
	    PAYLOAD);

	/* Registration writes a serialized schema far larger than the
	 * limit, so this succeeding at all is the exemption working. */
	AZ(RUSTY_VESSEL_register_cgtest(server));
	printf("  Registered cgtest schema under the limit\n");

	RUSTY_VESSEL_Session *session = NULL;
	assert(RUSTY_VESSEL_Session_connect(socket_path, "test-client", 5000,
	    &session) == RUSTY_VESSEL_E_OK);
	AN(session);
	uint64_t query_id = 0;
	assert(RUSTY_VESSEL_Session_add_query(session, "*", NULL, &query_id)
	    == RUSTY_VESSEL_E_OK);

	RUSTY_VESSEL_Log *txn = NULL;
	assert(RUSTY_VESSEL_Log_open_root(server, 100, 1, &txn) ==
	    RUSTY_VESSEL_E_OK);

	/* 0: kv, both fields fitting. Fixed 5, two prefixes -> floor 9,
	 * 23 of the 32 to share. "host" takes 4, "example.com" wants 12
	 * and gets it, so nothing is cut. */
	assert(RUSTY_VESSEL_log_cgtest_kv(txn, txt("host"), txt("example.com"))
	    == RUSTY_VESSEL_E_OK);

	/* 1: kv, first field eating the pool. 23 room rounds down to 22
	 * spendable, so a 40-byte key keeps 22 and leaves 1 - too little
	 * to be spent at all, so the value keeps its slot and nothing
	 * else. First come, first served, and visibly so. */
	assert(RUSTY_VESSEL_log_cgtest_kv(txn,
	    txt("0123456789012345678901234567890123456789"), txt("v"))
	    == RUSTY_VESSEL_E_OK);

	/* 2: logentry, u32 + one str. Fixed 7, one prefix -> floor 9,
	 * 23 to share, rounding down to 22. */
	assert(RUSTY_VESSEL_log_cgtest_logentry(txn, 500,
	    txt("0123456789012345678901234567890123456789"))
	    == RUSTY_VESSEL_E_OK);

	/* 3: reqheader, a %t record. Header 3 + "Cookie" + ": " -> 11,
	 * leaving 21 of the 32 for the value, taken whole since a text
	 * value carries no length prefix of its own. */
	assert(RUSTY_VESSEL_log_cgtest_reqheader(txn, txt("Cookie"), txt(": "),
	    txt("session=abc123def456ghi789")) == RUSTY_VESSEL_E_OK);

	/* 4: reqheader again, this time fitting. */
	assert(RUSTY_VESSEL_log_cgtest_reqheader(txn, txt("Host"), txt(": "),
	    txt("example.com")) == RUSTY_VESSEL_E_OK);

	/* 5: the formatted path, rendering short of the payload budget.
	 * Header 3 + "X" + ": " -> 6, and "42" brings it to 8. */
	assert(RUSTY_VESSEL_log_cgtest_reqheader_fmt_ts(txn, NULL, txt("X"),
	    txt(": "), "%d", 42) == RUSTY_VESSEL_E_OK);

	/* 6: the formatted path against a value that overruns. The tail
	 * is roomy, so the first reservation already granted the whole
	 * payload budget and `vsnprintf` filled exactly the span that
	 * survives - no second pass. One byte of the 21 goes to the NUL,
	 * which is written but never committed, so 20 of the value
	 * remain. */
	assert(RUSTY_VESSEL_log_cgtest_reqheader_fmt_ts(txn, NULL,
	    txt("Cookie"), txt(": "), "%s", "session=abc123def456ghi789xyz") ==
	    RUSTY_VESSEL_E_OK);

	/* Refused, not truncated: prefix and delimiter alone overrun the
	 * budget, and cutting them would move where the value starts. */
	assert(RUSTY_VESSEL_log_cgtest_reqheader(txn,
	    txt("0123456789012345678901234567890123456789"), txt(": "),
	    txt("v")) == RUSTY_VESSEL_E_OVERSIZED);
	assert(RUSTY_VESSEL_log_cgtest_reqheader_fmt_ts(txn, NULL,
	    txt("0123456789012345678901234567890123456789"), txt(": "),
	    "%d", 42) == RUSTY_VESSEL_E_OVERSIZED);

	RUSTY_VESSEL_Log_close(&txn);
	printf("  Wrote 7 records, two refused as OVERSIZED\n");

	RUSTY_VESSEL_Event *event = poll_for_event(session);
	AN(event);
	assert(RUSTY_VESSEL_Event_kind(event) ==
	    RUSTY_VESSEL_EVENT_QUERY_READY);

	RUSTY_VESSEL_RecordList *recs = NULL;
	assert(RUSTY_VESSEL_Event_records(event, &recs) == RUSTY_VESSEL_E_OK);
	/* The refused one never reached the log. */
	assert(RUSTY_VESSEL_RecordList_count(recs) == 7);

	RUSTY_VESSEL_Record rec;
	RUSTY_VESSEL_Text *payload = NULL;

	AN(RUSTY_VESSEL_RecordList_get(recs, 0, &rec));
	check_str(&rec, 0, "host", false);
	check_str(&rec, 1, "example.com", false);
	AZ(RUSTY_VESSEL_Record_truncated(&rec));
	printf("  kv within budget: intact, unflagged\n");

	AN(RUSTY_VESSEL_RecordList_get(recs, 1, &rec));
	check_str(&rec, 0, "0123456789012345678901", true);
	check_str(&rec, 1, "", true);
	AN(RUSTY_VESSEL_Record_truncated(&rec));
	assert(RUSTY_VESSEL_Record_render_payload(&rec, &payload) ==
	    RUSTY_VESSEL_E_OK);
	assert(txt_eq(RUSTY_VESSEL_Text_bytes(payload),
	    "0123456789012345678901" ELLIPSIS ": " ELLIPSIS));
	RUSTY_VESSEL_Text_destroy(&payload);
	printf("  kv starved: first field took 22, second kept only its slot\n");

	AN(RUSTY_VESSEL_RecordList_get(recs, 2, &rec));
	check_str(&rec, 1, "0123456789012345678901", true);
	AN(RUSTY_VESSEL_Record_truncated(&rec));
	printf("  logentry: fixed field intact, str cut to 22\n");

	AN(RUSTY_VESSEL_RecordList_get(recs, 3, &rec));
	RUSTY_VESSEL_Txt value;
	bool flag;
	assert(RUSTY_VESSEL_Record_read_text_value(&rec, 0, &value) ==
	    RUSTY_VESSEL_E_OK);
	assert(txt_eq(value, "session=abc123def456g"));
	assert(RUSTY_VESSEL_Record_field_is_truncated(&rec, 0, &flag) ==
	    RUSTY_VESSEL_E_OK);
	AN(flag);
	assert(RUSTY_VESSEL_Record_render_payload(&rec, &payload) ==
	    RUSTY_VESSEL_E_OK);
	assert(txt_eq(RUSTY_VESSEL_Text_bytes(payload),
	    "Cookie: session=abc123def456g" ELLIPSIS));
	RUSTY_VESSEL_Text_destroy(&payload);
	printf("  reqheader: value cut, prefix and delimiter untouched\n");

	AN(RUSTY_VESSEL_RecordList_get(recs, 4, &rec));
	AZ(RUSTY_VESSEL_Record_truncated(&rec));

	AN(RUSTY_VESSEL_RecordList_get(recs, 5, &rec));
	assert(RUSTY_VESSEL_Record_read_text_value(&rec, 0, &value) ==
	    RUSTY_VESSEL_E_OK);
	assert(txt_eq(value, "42"));
	AZ(RUSTY_VESSEL_Record_truncated(&rec));

	AN(RUSTY_VESSEL_RecordList_get(recs, 6, &rec));
	assert(RUSTY_VESSEL_Record_read_text_value(&rec, 0, &value) ==
	    RUSTY_VESSEL_E_OK);
	assert(txt_eq(value, "session=abc123def456"));
	AN(RUSTY_VESSEL_Record_truncated(&rec));
	printf("  reqheader_fmt: rendered value cut at the budget, less the NUL\n");

	/* The flag column marks exactly the records that lost data. */
	RUSTY_VESSEL_Text *rendered = NULL;
	assert(RUSTY_VESSEL_Event_render(event, NULL, NULL, &rendered) ==
	    RUSTY_VESSEL_E_OK);
	RUSTY_VESSEL_Txt text = RUSTY_VESSEL_Text_bytes(rendered);
	size_t text_len = (size_t)(text.e - text.b);
	int flagged = 0, records = 0;
	for (size_t i = 0; i < text_len; i++) {
		if (i > 0 && text.b[i - 1] != '\n')
			continue;
		if (text.b[i] != '-')
			continue;
		records++;
		/* The flag field's second column. */
		if (text.b[i + RUSTY_VESSEL_LAYOUT_MARKER_W + 2] == 'T')
			flagged++;
	}
	assert(records == 7);
	assert(flagged == 4);
	RUSTY_VESSEL_Text_destroy(&rendered);
	printf("  render: 4 of 7 record lines carry the T flag\n");

	RUSTY_VESSEL_RecordList_destroy(&recs);
	RUSTY_VESSEL_Event_destroy(&event);
	RUSTY_VESSEL_Session_close(&session);
	RUSTY_VESSEL_Server_destroy(&server);
	AZ(rmdir(tempdir));

	printf("test_record_max_size: PASSED\n");
	return (0);
}
