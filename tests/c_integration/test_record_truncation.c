/*
 * Truncation-reporting C integration test for the Rusty Vessel client API.
 *
 * A writer that has to cut a value short sets that field's bit in the
 * record's truncation bitmap. This covers the two accessors that read it
 * back - RUSTY_VESSEL_Record_field_is_truncated per field and
 * RUSTY_VESSEL_Record_truncated for the whole record - across a `%t` record, a
 * two-`%s` record, and a fixed-field record that has no bitmap at all,
 * plus the two places it surfaces in rendered text: the ellipsis after
 * the field that was cut, and the `T` flag column on the line.
 *
 * Payloads are hand-packed here, the same way this suite hand-packs
 * presence bitmaps, so that the accessors are tested against a payload
 * this file spells out rather than one an emitter produced.
 * test_record_max_size.c covers the other direction, driving the
 * generated writers until they set these bits themselves.
 */

#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <rusty-vessel/rusty-vessel.h>
#include "vas.h"

/* UTF-8 for U+2026, the mark appended to a value that was cut short. */
#define ELLIPSIS	"\xe2\x80\xa6"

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

static int
txt_eq(RUSTY_VESSEL_Txt txt, const char *want)
{
	size_t len = (size_t)(txt.e - txt.b);
	return len == strlen(want) && memcmp(txt.b, want, len) == 0;
}

/*
 * Pack `%t:line`: the truncation bitmap byte, the two length bytes, then
 * prefix, delimiter and value back to back. `cut` sets the sole field's
 * bit.
 */
static size_t
pack_text(uint8_t *buf, bool cut, const char *prefix, const char *delim,
    const char *value)
{
	size_t plen = strlen(prefix), dlen = strlen(delim);
	size_t vlen = strlen(value);
	buf[0] = cut ? 0x01 : 0x00;
	buf[1] = (uint8_t)plen;
	buf[2] = (uint8_t)dlen;
	memcpy(buf + 3, prefix, plen);
	memcpy(buf + 3 + plen, delim, dlen);
	memcpy(buf + 3 + plen + dlen, value, vlen);
	return 3 + plen + dlen + vlen;
}

/*
 * Pack `%s:key %s:value`: two u16 slots, the truncation bitmap byte, then
 * each string as [u16 len][bytes] padded to an even length. `cut_key` and
 * `cut_value` set bit 0 and bit 1 of the bitmap.
 */
static size_t
pack_pair(uint8_t *buf, const char *key, const char *value, bool cut_key,
    bool cut_value)
{
	const uint16_t fixed = 5;
	uint16_t key_len = (uint16_t)strlen(key);
	uint16_t value_len = (uint16_t)strlen(value);

	buf[4] = (cut_key ? 0x01 : 0x00) | (cut_value ? 0x02 : 0x00);

	uint16_t at = fixed;
	memcpy(buf, &at, 2);
	memcpy(buf + at, &key_len, 2);
	memcpy(buf + at + 2, key, key_len);
	size_t used = (size_t)at + 2 + key_len;
	if (key_len & 1)
		buf[used++] = 0;

	at = (uint16_t)used;
	memcpy(buf + 2, &at, 2);
	memcpy(buf + at, &value_len, 2);
	memcpy(buf + at + 2, value, value_len);
	used = (size_t)at + 2 + value_len;
	if (value_len & 1)
		buf[used++] = 0;
	return used;
}

static void
write_record(RUSTY_VESSEL_Log *txn, RUSTY_VESSEL_RecordId id,
    const uint8_t *buf, size_t len)
{
	uint8_t *p;
	assert(RUSTY_VESSEL_Log_reserve(txn, id, len, &p, NULL) ==
	    RUSTY_VESSEL_E_OK);
	memcpy(p, buf, len);
	RUSTY_VESSEL_Log_commit(txn, len, NULL);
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

	RUSTY_VESSEL_RecordId hdr_id =
	    register_record(server, "hdr", "%t:line");
	RUSTY_VESSEL_RecordId pair_id = register_record(server, "pair",
	    "%s:key %s:value");
	RUSTY_VESSEL_RecordId code_id =
	    register_record(server, "code", "%u16:code");
	printf("  Registered hdr + pair + code record types\n");

	RUSTY_VESSEL_Session *session = NULL;
	assert(RUSTY_VESSEL_Session_connect(socket_path, "test-client", 5000,
	    &session) == RUSTY_VESSEL_E_OK);
	AN(session);

	uint64_t query_id = 0;
	assert(RUSTY_VESSEL_Session_add_query(session, "*", NULL, &query_id)
	    == RUSTY_VESSEL_E_OK);

	uint8_t buf[256];
	size_t len;
	RUSTY_VESSEL_Log *txn = NULL;
	assert(RUSTY_VESSEL_Log_open_root(server, 100, 1, &txn) ==
	    RUSTY_VESSEL_E_OK);
	/* 0: intact text. */
	len = pack_text(buf, false, "Cookie", ": ", "session=abc");
	write_record(txn, hdr_id, buf, len);
	/* 1: the same text, cut short. */
	len = pack_text(buf, true, "Cookie", ": ", "session=abc");
	write_record(txn, hdr_id, buf, len);
	/* 2: two strings, only the second cut. */
	len = pack_pair(buf, "host", "example.com", false, true);
	write_record(txn, pair_id, buf, len);
	/* 3: two strings, both intact. */
	len = pack_pair(buf, "host", "example.com", false, false);
	write_record(txn, pair_id, buf, len);
	/* 4: a record with no field that can truncate. */
	uint16_t code = 200;
	memcpy(buf, &code, 2);
	write_record(txn, code_id, buf, 2);
	RUSTY_VESSEL_Log_close(&txn);
	printf("  Wrote txn xid=100 with 5 records\n");

	RUSTY_VESSEL_Event *event = poll_for_event(session);
	AN(event);
	assert(RUSTY_VESSEL_Event_kind(event) ==
	    RUSTY_VESSEL_EVENT_QUERY_READY);

	RUSTY_VESSEL_RecordList *recs = NULL;
	assert(RUSTY_VESSEL_Event_records(event, &recs) == RUSTY_VESSEL_E_OK);
	assert(RUSTY_VESSEL_RecordList_count(recs) == 5);

	RUSTY_VESSEL_Record rec;
	RUSTY_VESSEL_Text *payload = NULL;
	bool cut;

	/* Record 0: intact text - neither the field nor the record. */
	AN(RUSTY_VESSEL_RecordList_get(recs, 0, &rec));
	assert(RUSTY_VESSEL_Record_field_is_truncated(&rec, 0, &cut) ==
	    RUSTY_VESSEL_E_OK);
	AZ(cut);
	AZ(RUSTY_VESSEL_Record_truncated(&rec));
	assert(RUSTY_VESSEL_Record_render_payload(&rec, &payload) ==
	    RUSTY_VESSEL_E_OK);
	assert(txt_eq(RUSTY_VESSEL_Text_bytes(payload), "Cookie: session=abc"));
	RUSTY_VESSEL_Text_destroy(&payload);

	/* Record 1: the bit reads back on the field and on the record, and
	 * the rendered value carries the mark after what survived. */
	AN(RUSTY_VESSEL_RecordList_get(recs, 1, &rec));
	assert(RUSTY_VESSEL_Record_field_is_truncated(&rec, 0, &cut) ==
	    RUSTY_VESSEL_E_OK);
	AN(cut);
	AN(RUSTY_VESSEL_Record_truncated(&rec));
	assert(RUSTY_VESSEL_Record_render_payload(&rec, &payload) ==
	    RUSTY_VESSEL_E_OK);
	assert(txt_eq(RUSTY_VESSEL_Text_bytes(payload),
	    "Cookie: session=abc" ELLIPSIS));
	RUSTY_VESSEL_Text_destroy(&payload);
	/* The value itself is untouched: the bit is header, not content. */
	RUSTY_VESSEL_Txt t;
	assert(RUSTY_VESSEL_Record_read_text_value(&rec, 0, &t) ==
	    RUSTY_VESSEL_E_OK);
	assert(txt_eq(t, "session=abc"));
	printf("  hdr: field + record flags and the rendered mark verified\n");

	/* Record 2: per-field, so only the cut one reports. */
	AN(RUSTY_VESSEL_RecordList_get(recs, 2, &rec));
	assert(RUSTY_VESSEL_Record_field_is_truncated(&rec, 0, &cut) ==
	    RUSTY_VESSEL_E_OK);
	AZ(cut);
	assert(RUSTY_VESSEL_Record_field_is_truncated(&rec, 1, &cut) ==
	    RUSTY_VESSEL_E_OK);
	AN(cut);
	AN(RUSTY_VESSEL_Record_truncated(&rec));
	assert(RUSTY_VESSEL_Record_render_payload(&rec, &payload) ==
	    RUSTY_VESSEL_E_OK);
	assert(txt_eq(RUSTY_VESSEL_Text_bytes(payload),
	    "host example.com" ELLIPSIS));
	RUSTY_VESSEL_Text_destroy(&payload);
	/* An index past the last field is a caller error. */
	assert(RUSTY_VESSEL_Record_field_is_truncated(&rec, 2, &cut) ==
	    RUSTY_VESSEL_E_INVALID_ARG);
	printf("  pair: only the cut field reports, out-of-range rejected\n");

	/* Record 3: same type, nothing cut. */
	AN(RUSTY_VESSEL_RecordList_get(recs, 3, &rec));
	AZ(RUSTY_VESSEL_Record_truncated(&rec));

	/* Record 4: no field can truncate, so nothing does. */
	AN(RUSTY_VESSEL_RecordList_get(recs, 4, &rec));
	assert(RUSTY_VESSEL_Record_field_is_truncated(&rec, 0, &cut) ==
	    RUSTY_VESSEL_E_OK);
	AZ(cut);
	AZ(RUSTY_VESSEL_Record_truncated(&rec));
	printf("  code: a fixed-field record can never report truncation\n");

	/* The rendered event puts a `T` in the flag column of the cut lines
	 * and leaves it blank on the others. */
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
	assert(records == 5);
	assert(flagged == 2);
	RUSTY_VESSEL_Text_destroy(&rendered);
	printf("  render: 2 of 5 record lines carry the T flag\n");

	RUSTY_VESSEL_RecordList_destroy(&recs);
	RUSTY_VESSEL_Event_destroy(&event);
	RUSTY_VESSEL_Session_close(&session);
	RUSTY_VESSEL_Server_destroy(&server);
	AZ(rmdir(tempdir));

	printf("test_record_truncation: PASSED\n");
	return (0);
}
