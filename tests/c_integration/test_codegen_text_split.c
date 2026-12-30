/*
 * Integration test for the codegen-generated splitting text emitters.
 *
 * A `%t` record's `_fmt_split_ts` / `_vfmt_split_ts` pair formats the
 * whole text into the reservation, and its `_strands_split_ts` copies
 * the concatenated parts there, then each splits it at the first
 * separator into prefix, delimiter and value. The test writes the cases
 * into a channel, reads them back through a session, and checks each
 * record's three parts against the text as written, and the queries
 * that read a split record against an unsplit one.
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

#define MAX_CASES	40

/* Value length that cannot occur twice in one default-sized node, so
 * emitting two in a row forces the second onto the retry path. */
#define BIG_LEN		2500

/* Text length past what one record may hold. */
#define HUGE_LEN	100000

/* A record as emitted: the text the format renders to, and the split
 * it should get. A cut record holds a leading part of the text. */
struct split_case {
	char		*text;
	size_t		prefix_len;
	size_t		delim_len;
	int		cut;
};

static struct split_case cases[MAX_CASES];
static unsigned ncases;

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
expect(const char *text, size_t prefix_len, size_t delim_len, int cut)
{
	struct split_case *sc;

	assert(ncases < MAX_CASES);
	sc = &cases[ncases++];
	sc->text = strdup(text);
	AN(sc->text);
	sc->prefix_len = prefix_len;
	sc->delim_len = delim_len;
	sc->cut = cut;
}

static void
emit_case(RUSTY_VESSEL_Log *log, size_t prefix_len, size_t delim_len, int cut,
    char sep, const char *fmt, ...) __attribute__((format(printf, 6, 7)));

/* Emit through the va_list entry point, and expect the text the same
 * format and arguments render to. */
static void
emit_case(RUSTY_VESSEL_Log *log, size_t prefix_len, size_t delim_len, int cut,
    char sep, const char *fmt, ...)
{
	va_list ap, aq;
	char *text;
	int n;

	va_start(ap, fmt);
	va_copy(aq, ap);
	n = vsnprintf(NULL, 0, fmt, aq);
	va_end(aq);
	assert(n >= 0);
	text = malloc((size_t)n + 1);
	AN(text);
	va_copy(aq, ap);
	(void)vsnprintf(text, (size_t)n + 1, fmt, aq);
	va_end(aq);
	assert(RUSTY_VESSEL_log_cgtest_reqheader_vfmt_split_ts(log, NULL, sep,
	    fmt, ap) == RUSTY_VESSEL_E_OK);
	va_end(ap);
	AZ(RUSTY_VESSEL_last_error());
	expect(text, prefix_len, delim_len, cut);
	free(text);
}

/* Emit through the strands entry point, and expect the parts'
 * concatenation. */
static void
emit_strands_case(RUSTY_VESSEL_Log *log, size_t prefix_len, size_t delim_len,
    int cut, char sep, const char *const *parts, int n)
{
	size_t len = 0, off = 0, l;
	char *text;
	int i;

	for (i = 0; i < n; i++)
		if (parts[i] != NULL)
			len += strlen(parts[i]);
	text = malloc(len + 1);
	AN(text);
	for (i = 0; i < n; i++) {
		if (parts[i] == NULL)
			continue;
		l = strlen(parts[i]);
		memcpy(text + off, parts[i], l);
		off += l;
	}
	text[off] = '\0';
	assert(RUSTY_VESSEL_log_cgtest_reqheader_strands_split_ts(log, NULL,
	    sep, parts, n) == RUSTY_VESSEL_E_OK);
	AZ(RUSTY_VESSEL_last_error());
	expect(text, prefix_len, delim_len, cut);
	free(text);
}

static void
check_case(const RUSTY_VESSEL_Record *rec, const struct split_case *sc)
{
	RUSTY_VESSEL_Txt t;
	size_t len, vlen;

	assert(RUSTY_VESSEL_Record_truncated(rec) == (sc->cut != 0));
	assert(RUSTY_VESSEL_Record_read_text_full(rec, 0, &t) ==
	    RUSTY_VESSEL_E_OK);
	len = (size_t)(t.e - t.b);
	if (sc->cut)
		assert(len < strlen(sc->text));
	else
		assert(len == strlen(sc->text));
	assert(memcmp(t.b, sc->text, len) == 0);

	assert(RUSTY_VESSEL_Record_read_text_prefix(rec, 0, &t) ==
	    RUSTY_VESSEL_E_OK);
	assert((size_t)(t.e - t.b) == sc->prefix_len);
	assert(memcmp(t.b, sc->text, sc->prefix_len) == 0);
	assert(RUSTY_VESSEL_Record_read_text_delimiter(rec, 0, &t) ==
	    RUSTY_VESSEL_E_OK);
	assert((size_t)(t.e - t.b) == sc->delim_len);
	assert(memcmp(t.b, sc->text + sc->prefix_len, sc->delim_len) == 0);
	assert(RUSTY_VESSEL_Record_read_text_value(rec, 0, &t) ==
	    RUSTY_VESSEL_E_OK);
	vlen = len - sc->prefix_len - sc->delim_len;
	assert((size_t)(t.e - t.b) == vlen);
	assert(memcmp(t.b, sc->text + sc->prefix_len + sc->delim_len,
	    vlen) == 0);
}

struct query_case {
	const char	*expr;
	int		match;
};

/* `key: v` split: a query with the prefix reads the value, one without
 * it the full text. */
static const struct query_case split_queries[] = {
	{ "reqheader:key eq \"v\"",		1 },
	{ "reqheader:key[1] eq \"v\"",		1 },
	{ "reqheader eq \"key: v\"",		1 },
	{ "reqheader ~ \"^key: \"",		1 },
	{ "reqheader[1] eq \"key:\"",		1 },
	{ NULL, 0 }
};

/* `key: v` unsplit: only the queries without a prefix match. */
static const struct query_case unsplit_queries[] = {
	{ "reqheader:key eq \"v\"",		0 },
	{ "reqheader:key[1] eq \"v\"",		0 },
	{ "reqheader eq \"key: v\"",		1 },
	{ "reqheader ~ \"^key: \"",		1 },
	{ "reqheader[1] eq \"key:\"",		1 },
	{ NULL, 0 }
};

/* `word1 word2: word3`: the prefix is all of the text before the
 * separator. */
static const struct query_case words_queries[] = {
	{ "reqheader:\"word1 word2\" eq \"word3\"",	1 },
	{ "reqheader:\"word1 word2\"[1] eq \"word3\"",	1 },
	{ "reqheader:word1",				0 },
	{ "reqheader[1] eq \"word1\"",			1 },
	{ "reqheader[2] eq \"word2:\"",			1 },
	{ "reqheader[3] eq \"word3\"",			1 },
	{ NULL, 0 }
};

static void
check_queries(RUSTY_VESSEL_Session *session, const RUSTY_VESSEL_Record *rec,
    const struct query_case *qs)
{
	for (; qs->expr != NULL; qs++) {
		RUSTY_VESSEL_Query *q = NULL;
		assert(RUSTY_VESSEL_Session_compile_query(session, qs->expr, &q)
		    == RUSTY_VESSEL_E_OK);
		AN(q);
		assert(RUSTY_VESSEL_Query_matches_record(q, rec, 0, 0, 0) ==
		    (qs->match != 0));
		RUSTY_VESSEL_Query_destroy(&q);
	}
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
	assert(RUSTY_VESSEL_Log_new_channel(server, 12,
	    RUSTY_VESSEL_BACKLOG_UNBOUNDED, 0, &chan) == RUSTY_VESSEL_E_OK);
	AN(chan);

	char k255[256], k256[257], blanks[301];
	memset(k255, 'k', 255);
	k255[255] = '\0';
	memset(k256, 'k', 256);
	k256[256] = '\0';
	memset(blanks, ' ', 300);
	blanks[300] = '\0';

	/* Cases 0 and 1 are the split records the queries run on. */
	emit_case(chan, 3, 2, 0, ':', "%s: %s", "key", "v");
	emit_case(chan, 11, 2, 0, ':', "word1 word2: word3");
	emit_case(chan, 3, 1, 0, ':', "key:v");
	emit_case(chan, 3, 4, 0, ':', "key:  \tv");
	emit_case(chan, 1, 2, 0, ':', "a: b: c");
	emit_case(chan, 3, 1, 0, ':', "key:");
	emit_case(chan, 0, 0, 0, ':', "no separator");
	emit_case(chan, 0, 0, 0, ':', ":leading");
	emit_case(chan, 0, 0, 0, ':', "%s", "");
	emit_case(chan, 255, 2, 0, ':', "%s: v", k255);
	emit_case(chan, 0, 0, 0, ':', "%s: v", k256);
	emit_case(chan, 1, 255, 0, ':', "k:%sv", blanks);
	emit_case(chan, 1, 1, 0, '=', "a=b: c");
	/* Two large texts back to back: the second takes the retry. */
	char bigval[BIG_LEN + 1];
	memset(bigval, 'x', BIG_LEN);
	bigval[BIG_LEN] = '\0';
	emit_case(chan, 3, 2, 0, ':', "big: %s", bigval);
	emit_case(chan, 3, 2, 0, ':', "big: %s", bigval);
	/* Cut to the record's budget before the separator, then after. */
	emit_case(chan, 0, 0, 1, ':', "%*s: v", 100000, "k");
	emit_case(chan, 3, 2, 1, ':', "key: %0*d", 100000, 7);

	/* The strands entry point. The split runs over the concatenation,
	 * so the separator and the blanks after it may fall in any part. */
	unsigned strands_key = ncases;
	static const char *const s_key[] = {"key", ": ", "v"};
	emit_strands_case(chan, 3, 2, 0, ':', s_key, 3);
	static const char *const s_blanks[] = {"ke", "y:", " ", "\tv"};
	emit_strands_case(chan, 3, 3, 0, ':', s_blanks, 4);
	static const char *const s_holey[] = {NULL, "key", NULL, "", ":v"};
	emit_strands_case(chan, 3, 1, 0, ':', s_holey, 5);
	static const char *const s_none[] = {"no ", "separator"};
	emit_strands_case(chan, 0, 0, 0, ':', s_none, 2);
	static const char *const s_leading[] = {"", ":leading"};
	emit_strands_case(chan, 0, 0, 0, ':', s_leading, 2);
	emit_strands_case(chan, 0, 0, 0, ':', NULL, 0);
	const char *s_k255[] = {k255, ":", " v"};
	emit_strands_case(chan, 255, 2, 0, ':', s_k255, 3);
	const char *s_k256[] = {k256, ": v"};
	emit_strands_case(chan, 0, 0, 0, ':', s_k256, 2);
	const char *s_wide[] = {"k:", blanks, "v"};
	emit_strands_case(chan, 1, 255, 0, ':', s_wide, 3);
	static const char *const s_eq[] = {"a=b", ": c"};
	emit_strands_case(chan, 1, 1, 0, '=', s_eq, 2);
	/* Cut to the record's budget before the separator, then after. */
	static char huge[HUGE_LEN + 1];
	memset(huge, 'k', HUGE_LEN);
	const char *s_cut_before[] = {huge, ": v"};
	emit_strands_case(chan, 0, 0, 1, ':', s_cut_before, 2);
	const char *s_cut_after[] = {"key", ": ", huge};
	emit_strands_case(chan, 3, 2, 1, ':', s_cut_after, 3);
	/* A malformed array is refused, as on the unsplit entry point. */
	assert(RUSTY_VESSEL_log_cgtest_reqheader_strands_split_ts(chan, NULL,
	    ':', NULL, 3) == RUSTY_VESSEL_E_INVALID_ARG);
	assert(RUSTY_VESSEL_log_cgtest_reqheader_strands_split_ts(chan, NULL,
	    ':', s_key, -1) == RUSTY_VESSEL_E_INVALID_ARG);
	AZ(RUSTY_VESSEL_last_error());

	/* The variadic entry point. */
	assert(RUSTY_VESSEL_log_cgtest_reqheader_fmt_split_ts(chan, NULL, ':',
	    "%s: %d", "via", 8080) == RUSTY_VESSEL_E_OK);
	AZ(RUSTY_VESSEL_last_error());
	expect("via: 8080", 3, 2, 0);

	/* The last case is `key: v` unsplit, for the queries. */
	assert(RUSTY_VESSEL_log_cgtest_reqheader_fmt_ts(chan, NULL,
	    RUSTY_VESSEL_Txt_from_str(NULL), RUSTY_VESSEL_Txt_from_str(NULL),
	    "key: v")
	    == RUSTY_VESSEL_E_OK);
	AZ(RUSTY_VESSEL_last_error());
	expect("key: v", 0, 0, 0);
	printf("  emitted %u text records\n", ncases);

	assert(RUSTY_VESSEL_Log_register_channel(chan, "splits", NULL) ==
	    RUSTY_VESSEL_E_OK);

	RUSTY_VESSEL_Session *session = NULL;
	assert(RUSTY_VESSEL_Session_connect(socket_path, "split-test", 5000,
	    &session) == RUSTY_VESSEL_E_OK);
	AN(session);
	uint64_t chan_id = 0;
	assert(RUSTY_VESSEL_Session_subscribe_channel(session, "splits",
	    RUSTY_VESSEL_REPLAY_PAST_THEN_LIVE, &chan_id) == RUSTY_VESSEL_E_OK);

	RUSTY_VESSEL_Event *joined = poll_for_event(session);
	AN(joined);
	assert(RUSTY_VESSEL_Event_kind(joined) ==
	    RUSTY_VESSEL_EVENT_CHANNEL_JOINED);
	RUSTY_VESSEL_Event_destroy(&joined);

	unsigned seen = 0;
	while (seen < ncases) {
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
			RUSTY_VESSEL_Record rec;
			assert(seen < ncases);
			AN(RUSTY_VESSEL_RecordList_get(recs, i, &rec));
			check_case(&rec, &cases[seen]);
			if (seen == 0 || seen == strands_key)
				check_queries(session, &rec, split_queries);
			if (seen == 1)
				check_queries(session, &rec, words_queries);
			if (seen == ncases - 1)
				check_queries(session, &rec, unsplit_queries);
			seen++;
		}
		RUSTY_VESSEL_RecordList_destroy(&recs);
		RUSTY_VESSEL_Event_destroy(&event);
	}
	printf("  read back %u records split as expected\n", seen);
	printf("  queries match split and unsplit records as expected\n");

	for (unsigned i = 0; i < ncases; i++)
		free(cases[i].text);
	RUSTY_VESSEL_Session_close(&session);
	AZ(session);
	RUSTY_VESSEL_Log_close(&chan);
	AZ(chan);
	RUSTY_VESSEL_unbind_cgtest();
	RUSTY_VESSEL_Server_destroy(&server);
	AZ(server);
	AZ(rmdir(tempdir));

	printf("test_codegen_text_split: PASSED\n");
	return (0);
}
