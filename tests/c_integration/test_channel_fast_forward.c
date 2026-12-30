/*
 * Channel fast-forward C integration test.
 *
 * Verifies RUSTY_VESSEL_Session_channel_fast_forward: after subscribing to a
 * channel that already has buffered (backlog) records, fast-forwarding
 * advances the reader to the live edge so those records are discarded and
 * only records appended afterwards are delivered. Also checks the
 * NOT_FOUND path for an unknown channel id.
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

/* Append one u16-valued record to the channel log. */
static void
write_counter(RUSTY_VESSEL_Log *chan, RUSTY_VESSEL_RecordId id, uint16_t value)
{
	uint8_t *p;
	assert(RUSTY_VESSEL_Log_reserve(chan, id, 2, &p, NULL) ==
	    RUSTY_VESSEL_E_OK);
	memcpy(p, &value, 2);
	RUSTY_VESSEL_Log_commit(chan, 2, NULL);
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

	RUSTY_VESSEL_RecordSpec *spec =
	    RUSTY_VESSEL_RecordSpec_new(RUSTY_VESSEL_FORMAT_VERSION, "counter");
	AN(spec);
	assert(RUSTY_VESSEL_RecordSpec_set_format(spec, "%u16:n") ==
	    RUSTY_VESSEL_E_OK);
	RUSTY_VESSEL_RecordId counter_id =
	    RUSTY_VESSEL_Server_register_record_type(server, spec);
	assert(counter_id > 0);
	RUSTY_VESSEL_RecordSpec_destroy(&spec);

	/* Channel with two backlog records committed before anyone subscribes. */
	RUSTY_VESSEL_Log *chan = NULL;
	assert(RUSTY_VESSEL_Log_new_channel(server, 7,
	    RUSTY_VESSEL_BACKLOG_UNBOUNDED, 0, &chan) == RUSTY_VESSEL_E_OK);
	AN(chan);
	write_counter(chan, counter_id, 1);
	write_counter(chan, counter_id, 2);
	assert(RUSTY_VESSEL_Log_register_channel(chan, "events", NULL) ==
	    RUSTY_VESSEL_E_OK);
	printf("  Channel 'events' with backlog {1, 2}\n");

	RUSTY_VESSEL_Session *session = NULL;
	assert(RUSTY_VESSEL_Session_connect(socket_path, "test-client", 5000,
	    &session) == RUSTY_VESSEL_E_OK);
	AN(session);

	uint64_t chan_id = 0;
	assert(RUSTY_VESSEL_Session_subscribe_channel(session, "events",
	    RUSTY_VESSEL_REPLAY_PAST_THEN_LIVE, &chan_id)
	    == RUSTY_VESSEL_E_OK);

	/* An unknown channel id is reported, not silently ignored. */
	assert(RUSTY_VESSEL_Session_channel_fast_forward(session,
	    chan_id + 1000) == RUSTY_VESSEL_E_NOT_FOUND);

	/* Skip the backlog to the live edge before polling anything. */
	assert(RUSTY_VESSEL_Session_channel_fast_forward(session, chan_id) ==
	    RUSTY_VESSEL_E_OK);
	printf("  Fast-forwarded channel %llu to live edge\n",
	    (unsigned long long)chan_id);

	/* Now append a record: this is the only one that should be delivered. */
	write_counter(chan, counter_id, 99);

	int saw = 0;
	for (int i = 0; i < 20 && !saw; i++) {
		RUSTY_VESSEL_Event *event = poll_for_event(session);
		AN(event);
		if (RUSTY_VESSEL_Event_kind(event) ==
		    RUSTY_VESSEL_EVENT_CHANNEL_READY) {
			RUSTY_VESSEL_RecordList *recs = NULL;
			assert(RUSTY_VESSEL_Event_records(event, &recs) ==
			    RUSTY_VESSEL_E_OK);
			assert(RUSTY_VESSEL_RecordList_count(recs) == 1);
			RUSTY_VESSEL_Record rec;
			AN(RUSTY_VESSEL_RecordList_get(recs, 0, &rec));
			uint16_t got = 0;
			assert(RUSTY_VESSEL_Record_read_u16(&rec, 0, &got) ==
			    RUSTY_VESSEL_E_OK);
			/* The backlog (1, 2) was skipped; 99 is first and only. */
			assert(got == 99);
			RUSTY_VESSEL_RecordList_destroy(&recs);
			saw = 1;
		}
		RUSTY_VESSEL_Event_destroy(&event);
	}
	AN(saw);
	printf("  Delivered only the post-fast-forward record (99)\n");

	RUSTY_VESSEL_Log_close(&chan);
	RUSTY_VESSEL_Session_close(&session);
	RUSTY_VESSEL_Server_destroy(&server);
	AZ(rmdir(tempdir));

	printf("test_channel_fast_forward: PASSED\n");
	return (0);
}
