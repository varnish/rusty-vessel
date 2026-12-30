/*
 * Integration test for the codegen-generated formatted text emitters.
 *
 * A `%t` record gains a `_fmt_ts` / `_vfmt_ts` pair whose value is
 * rendered by vsnprintf directly into the reservation, with no
 * intermediate buffer: the reservation asks for the empty-value size and
 * takes whatever surplus the tail node has, retaking an exact
 * reservation and formatting again when the surplus turns out too small.
 *
 * Both paths must produce the same record, so the test writes into a
 * channel and reads the records back through a session, checking
 * prefix, delimiter and value. The large values are sized so the second
 * of the pair cannot fit alongside the first in a default 4096-byte
 * node, which is what drives the retry.
 */

#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <rusty-vessel/rusty-vessel.h>
#include "rusty-vessel-cgtest.h"
#include "vas.h"

/* Value length that cannot occur twice in one default-sized node, so
 * emitting two in a row forces the second onto the retry path. */
#define BIG_LEN		2500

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

/* A caller-side variadic wrapper: the only way to reach _vfmt_ts is
 * through a va_list, which is exactly why consumers need that entry
 * point at all. */
static RUSTY_VESSEL_Error
log_header(RUSTY_VESSEL_Log *log, const char *name, const char *fmt, ...)
{
	va_list ap;
	RUSTY_VESSEL_Error e;

	va_start(ap, fmt);
	e = RUSTY_VESSEL_log_cgtest_reqheader_vfmt_ts(log, NULL,
	    RUSTY_VESSEL_Txt_from_str(name), RUSTY_VESSEL_Txt_from_str(": "),
	    fmt, ap);
	va_end(ap);
	return e;
}

/* Assert that record `idx` of `recs` is a reqheader whose three parts
 * match, and whose truncation flag is `cut`. `value` NULL means "expect
 * BIG_LEN repeats of 'x'", except on a cut record, whose surviving
 * length is the server's limit rather than anything this test picked. */
static void
check_header(RUSTY_VESSEL_RecordList *recs, uintptr_t idx, const char *prefix,
    const char *delim, const char *value, int cut)
{
	RUSTY_VESSEL_Record rec;
	RUSTY_VESSEL_Txt t;

	AN(RUSTY_VESSEL_RecordList_get(recs, idx, &rec));
	assert(txt_eq(RUSTY_VESSEL_Record_name(&rec), "reqheader"));
	assert(RUSTY_VESSEL_Record_truncated(&rec) == (cut != 0));
	assert(RUSTY_VESSEL_Record_read_text_prefix(&rec, 0, &t) ==
	    RUSTY_VESSEL_E_OK);
	assert(txt_eq(t, prefix));
	assert(RUSTY_VESSEL_Record_read_text_delimiter(&rec, 0, &t) ==
	    RUSTY_VESSEL_E_OK);
	assert(txt_eq(t, delim));
	assert(RUSTY_VESSEL_Record_read_text_value(&rec, 0, &t) ==
	    RUSTY_VESSEL_E_OK);
	if (value != NULL) {
		assert(txt_eq(t, value));
		return;
	}
	if (cut)
		return;
	assert((size_t)(t.e - t.b) == BIG_LEN);
	for (const char *p = t.b; p < t.e; p++)
		assert(*p == 'x');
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
	AZ(RUSTY_VESSEL_register_cgtest(server));
	printf("  Created server, registered cgtest module\n");

	RUSTY_VESSEL_Log *chan = NULL;
	assert(RUSTY_VESSEL_Log_new_channel(server, 11,
	    RUSTY_VESSEL_BACKLOG_UNBOUNDED, 0, &chan) == RUSTY_VESSEL_E_OK);
	AN(chan);

	/* (1) Fast path: the value fits the surplus the tail had. */
	assert(RUSTY_VESSEL_log_cgtest_reqheader_fmt_ts(chan, NULL,
	    RUSTY_VESSEL_Txt_from_str("Cookie"),
	    RUSTY_VESSEL_Txt_from_str(": "), "session=%s; n=%d", "abc",
	    42) == RUSTY_VESSEL_E_OK);
	AZ(RUSTY_VESSEL_last_error());

	/* (2) Empty rendering: no value bytes, so no room is needed for
	 * the NUL vsnprintf would otherwise want. */
	assert(RUSTY_VESSEL_log_cgtest_reqheader_fmt_ts(chan, NULL,
	    RUSTY_VESSEL_Txt_from_str("Empty"), RUSTY_VESSEL_Txt_from_str(": "),
	    "%s", "")
	    == RUSTY_VESSEL_E_OK);
	AZ(RUSTY_VESSEL_last_error());

	/* (3) The va_list entry point, reached through a caller's own
	 * variadic wrapper. */
	assert(log_header(chan, "Via", "%s:%d", "proxy", 8080) ==
	    RUSTY_VESSEL_E_OK);
	AZ(RUSTY_VESSEL_last_error());

	/* (4) Two large values back to back. The first may still fit the
	 * node it lands in; the second cannot, so it takes the retry. */
	char bigval[BIG_LEN + 1];
	memset(bigval, 'x', BIG_LEN);
	bigval[BIG_LEN] = '\0';
	for (int i = 0; i < 2; i++) {
		assert(RUSTY_VESSEL_log_cgtest_reqheader_fmt_ts(chan, NULL,
		    RUSTY_VESSEL_Txt_from_str("Big"),
		    RUSTY_VESSEL_Txt_from_str(": "), "%s",
		    bigval) == RUSTY_VESSEL_E_OK);
		AZ(RUSTY_VESSEL_last_error());
	}

	/* A value beyond what one record may occupy is no longer refused:
	 * it is cut to fit and flagged, so a long header costs its tail
	 * rather than the whole record. A minimum field width renders the
	 * bytes without needing a buffer for them. */
	assert(RUSTY_VESSEL_log_cgtest_reqheader_fmt_ts(chan, NULL,
	    RUSTY_VESSEL_Txt_from_str("Huge"), RUSTY_VESSEL_Txt_from_str(": "),
	    "%*s", 100000, "y") == RUSTY_VESSEL_E_OK);
	AZ(RUSTY_VESSEL_last_error());
	printf("  emitted 6 formatted text records\n");

	/* Prefix and delimiter are validated before anything is reserved,
	 * exactly as on the slice-taking path. */
	char big[300];
	memset(big, 'p', sizeof big);
	RUSTY_VESSEL_Txt overlong;
	overlong.b = big;
	overlong.e = big + 256;
	assert(RUSTY_VESSEL_log_cgtest_reqheader_fmt_ts(chan, NULL, overlong,
	    RUSTY_VESSEL_Txt_from_str(": "),
	    "v") == RUSTY_VESSEL_E_INVALID_ARG);
	AZ(RUSTY_VESSEL_last_error());
	printf("  overlong prefix and oversized value rejected\n");

	assert(RUSTY_VESSEL_Log_register_channel(chan, "headers", NULL) ==
	    RUSTY_VESSEL_E_OK);

	/* Read the records back and check all three parts of each. */
	RUSTY_VESSEL_Session *session = NULL;
	assert(RUSTY_VESSEL_Session_connect(socket_path, "fmt-test", 5000,
	    &session) == RUSTY_VESSEL_E_OK);
	AN(session);
	uint64_t chan_id = 0;
	assert(RUSTY_VESSEL_Session_subscribe_channel(session, "headers",
	    RUSTY_VESSEL_REPLAY_PAST_THEN_LIVE, &chan_id)
	    == RUSTY_VESSEL_E_OK);

	/* The channel joins the subscription ahead of its records. */
	RUSTY_VESSEL_Event *joined = poll_for_event(session);
	AN(joined);
	assert(RUSTY_VESSEL_Event_kind(joined) ==
	    RUSTY_VESSEL_EVENT_CHANNEL_JOINED);
	RUSTY_VESSEL_Event_destroy(&joined);

	uintptr_t seen = 0;
	static const char *const prefixes[] =
	    {"Cookie", "Empty", "Via", "Big", "Big", "Huge"};
	static const char *const values[] =
	    {"session=abc; n=42", "", "proxy:8080", NULL, NULL, NULL};
	/* Only the last one overruns what a record may occupy. */
	static const int cuts[] = {0, 0, 0, 0, 0, 1};
	while (seen < 6) {
		RUSTY_VESSEL_Event *event = poll_for_event(session);
		AN(event);
		assert(RUSTY_VESSEL_Event_kind(event) ==
		    RUSTY_VESSEL_EVENT_CHANNEL_READY);
		RUSTY_VESSEL_RecordList *recs = NULL;
		assert(RUSTY_VESSEL_Event_records(event, &recs) ==
		    RUSTY_VESSEL_E_OK);
		AN(recs);
		for (uintptr_t i = 0; i < RUSTY_VESSEL_RecordList_count(recs);
		    i++) {
			assert(seen < 6);
			check_header(recs, i, prefixes[seen], ": ",
			    values[seen], cuts[seen]);
			seen++;
		}
		RUSTY_VESSEL_RecordList_destroy(&recs);
		RUSTY_VESSEL_Event_destroy(&event);
	}
	printf("  read back 6 records with matching prefix/delim/value\n");

	RUSTY_VESSEL_Session_close(&session);
	AZ(session);
	RUSTY_VESSEL_Log_close(&chan);
	AZ(chan);
	RUSTY_VESSEL_unbind_cgtest();
	RUSTY_VESSEL_Server_destroy(&server);
	AZ(server);
	AZ(rmdir(tempdir));

	printf("test_codegen_text_fmt: PASSED\n");
	return (0);
}
