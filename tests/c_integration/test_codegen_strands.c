/*
 * Integration test for the codegen-generated strands text emitter.
 *
 * A `%t` record gains a `_strands_ts` entry point whose value is an
 * array of C strings concatenated straight into the reservation, with
 * no intermediate buffer: the parts are measured, one exact reservation
 * is taken, and they are copied into it in a second pass.
 *
 * The contract is equivalence - the bytes on the wire are exactly what
 * the slice-taking form would have written for the concatenation - so
 * the test writes both spellings into a channel and reads them
 * back through a session, checking that they agree part for part.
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

/* Parts of the truncating value: enough bytes that no record may hold
 * them, split so the cut lands inside a part rather than between two. */
#define BIG_PARTS	40
#define BIG_PART_LEN	500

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

/* Assert that record `idx` of `recs` is a reqheader with the given
 * prefix and delimiter, whose value is `value` when `cut` is zero, and
 * a non-empty proper prefix of it when `cut` is one. */
static void
check_header(RUSTY_VESSEL_RecordList *recs, uintptr_t idx, const char *prefix,
    const char *value, int cut)
{
	RUSTY_VESSEL_Record rec;
	RUSTY_VESSEL_Txt t;
	bool field_cut;
	size_t len;

	AN(RUSTY_VESSEL_RecordList_get(recs, idx, &rec));
	assert(txt_eq(RUSTY_VESSEL_Record_name(&rec), "reqheader"));
	assert(RUSTY_VESSEL_Record_truncated(&rec) == (cut != 0));
	/* A %t record's sole field carries the cut bit the record-wide
	 * accessor reports, so the two must agree. */
	assert(RUSTY_VESSEL_Record_field_is_truncated(&rec, 0, &field_cut) ==
	    RUSTY_VESSEL_E_OK);
	assert(field_cut == (cut != 0));
	assert(RUSTY_VESSEL_Record_read_text_prefix(&rec, 0, &t) ==
	    RUSTY_VESSEL_E_OK);
	assert(txt_eq(t, prefix));
	assert(RUSTY_VESSEL_Record_read_text_delimiter(&rec, 0, &t) ==
	    RUSTY_VESSEL_E_OK);
	assert(txt_eq(t, ": "));
	assert(RUSTY_VESSEL_Record_read_text_value(&rec, 0, &t) ==
	    RUSTY_VESSEL_E_OK);
	if (!cut) {
		assert(txt_eq(t, value));
		return;
	}
	/* What survives is the head of the concatenation, cut wherever
	 * the budget ran out - which is inside a part, so a per-part
	 * copy that failed to clamp would show up here. */
	len = (size_t)(t.e - t.b);
	assert(len > 0 && len < strlen(value));
	assert(memcmp(t.b, value, len) == 0);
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

	/* (1) The ordinary case: several parts, concatenated. */
	static const char *const parts[] = {"session=", "abc", "; n=", "42"};
	assert(RUSTY_VESSEL_log_cgtest_reqheader_strands_ts(chan, NULL,
	    RUSTY_VESSEL_Txt_from_str("Cookie"),
	    RUSTY_VESSEL_Txt_from_str(": "), parts, 4) == RUSTY_VESSEL_E_OK);
	AZ(RUSTY_VESSEL_last_error());

	/* (2) The same value spelled as one slice. Equivalence is the
	 * contract, so record (1) and record (2) must be identical. */
	assert(RUSTY_VESSEL_log_cgtest_reqheader(chan,
	    RUSTY_VESSEL_Txt_from_str("Cookie"),
	    RUSTY_VESSEL_Txt_from_str(": "),
	    RUSTY_VESSEL_Txt_from_str("session=abc; n=42")) ==
	    RUSTY_VESSEL_E_OK);
	AZ(RUSTY_VESSEL_last_error());

	/* (3) NULL and empty parts contribute nothing - no separator and
	 * no placeholder. This is concatenation, not a join. */
	static const char *const holey[] = {NULL, "a", "", "b", NULL};
	assert(RUSTY_VESSEL_log_cgtest_reqheader_strands_ts(chan, NULL,
	    RUSTY_VESSEL_Txt_from_str("Holey"), RUSTY_VESSEL_Txt_from_str(": "),
	    holey, 5) == RUSTY_VESSEL_E_OK);
	AZ(RUSTY_VESSEL_last_error());

	/* (4) The empty strands: no parts at all, which a %t field holds
	 * as an empty value rather than an absent one. */
	assert(RUSTY_VESSEL_log_cgtest_reqheader_strands_ts(chan, NULL,
	    RUSTY_VESSEL_Txt_from_str("Empty"), RUSTY_VESSEL_Txt_from_str(": "),
	    NULL, 0) == RUSTY_VESSEL_E_OK);
	AZ(RUSTY_VESSEL_last_error());

	/* (5) More bytes than a record may occupy: cut to fit and
	 * flagged, exactly as an oversized slice would be. */
	static char big[BIG_PARTS * BIG_PART_LEN + 1];
	static char bigpart[BIG_PARTS][BIG_PART_LEN + 1];
	const char *bigparts[BIG_PARTS];
	for (int i = 0; i < BIG_PARTS; i++) {
		memset(bigpart[i], 'a' + (i % 26), BIG_PART_LEN);
		bigpart[i][BIG_PART_LEN] = '\0';
		bigparts[i] = bigpart[i];
		memcpy(big + i * BIG_PART_LEN, bigpart[i], BIG_PART_LEN);
	}
	big[BIG_PARTS * BIG_PART_LEN] = '\0';
	assert(RUSTY_VESSEL_log_cgtest_reqheader_strands_ts(chan, NULL,
	    RUSTY_VESSEL_Txt_from_str("Big"), RUSTY_VESSEL_Txt_from_str(": "),
	    bigparts, BIG_PARTS) == RUSTY_VESSEL_E_OK);
	AZ(RUSTY_VESSEL_last_error());
	printf("  emitted 5 text records, four of them from strands\n");

	/* A malformed array is caller data like a malformed slice, so it
	 * is refused rather than aborted on. A count of zero with no
	 * array is the empty strands and stays legal, as (4) showed. */
	assert(RUSTY_VESSEL_log_cgtest_reqheader_strands_ts(chan, NULL,
	    RUSTY_VESSEL_Txt_from_str("Bad"), RUSTY_VESSEL_Txt_from_str(": "),
	    NULL, 3) == RUSTY_VESSEL_E_INVALID_ARG);
	assert(RUSTY_VESSEL_log_cgtest_reqheader_strands_ts(chan, NULL,
	    RUSTY_VESSEL_Txt_from_str("Bad"), RUSTY_VESSEL_Txt_from_str(": "),
	    parts, -1) == RUSTY_VESSEL_E_INVALID_ARG);

	/* Prefix and delimiter are validated before anything is
	 * reserved, exactly as on the slice-taking path. */
	char overlong_buf[300];
	memset(overlong_buf, 'p', sizeof overlong_buf);
	RUSTY_VESSEL_Txt overlong;
	overlong.b = overlong_buf;
	overlong.e = overlong_buf + 256;
	assert(RUSTY_VESSEL_log_cgtest_reqheader_strands_ts(chan, NULL,
	    overlong, RUSTY_VESSEL_Txt_from_str(": "), parts, 4) ==
	    RUSTY_VESSEL_E_INVALID_ARG);
	AZ(RUSTY_VESSEL_last_error());
	printf("  bad part array and overlong prefix rejected\n");

	assert(RUSTY_VESSEL_Log_register_channel(chan, "headers", NULL) ==
	    RUSTY_VESSEL_E_OK);

	/* Read the records back and check every part of each. */
	RUSTY_VESSEL_Session *session = NULL;
	assert(RUSTY_VESSEL_Session_connect(socket_path, "strands-test", 5000,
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
	const char *const prefixes[] =
	    {"Cookie", "Cookie", "Holey", "Empty", "Big"};
	const char *const values[] =
	    {"session=abc; n=42", "session=abc; n=42", "ab", "", big};
	static const int cuts[] = {0, 0, 0, 0, 1};
	while (seen < 5) {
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
			assert(seen < 5);
			check_header(recs, i, prefixes[seen], values[seen],
			    cuts[seen]);
			seen++;
		}
		RUSTY_VESSEL_RecordList_destroy(&recs);
		RUSTY_VESSEL_Event_destroy(&event);
	}
	printf("  strands and slice spellings read back identical\n");

	RUSTY_VESSEL_Session_close(&session);
	AZ(session);
	RUSTY_VESSEL_Log_close(&chan);
	AZ(chan);
	RUSTY_VESSEL_unbind_cgtest();
	RUSTY_VESSEL_Server_destroy(&server);
	AZ(server);
	AZ(rmdir(tempdir));

	printf("test_codegen_strands: PASSED\n");
	return (0);
}
