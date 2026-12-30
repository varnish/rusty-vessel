/*
 * Past-replay C integration test for the Rusty Vessel API.
 *
 * Exercises both sides of the replay surface: the embedder configures
 * the retention wheels (depth, externally driven clock) and drives
 * them via RUSTY_VESSEL_Server_history_tick/advance with occupancy
 * observable through RUSTY_VESSEL_Server_history_counts; the consumer opens
 * queries in the PAST_THEN_LIVE and PAST_ONLY replay modes and
 * receives replayed matches followed by a PAST_COMPLETE event carrying
 * the oldest replayed timestamp.
 */

#include <stdbool.h>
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

static void
write_status_txn(RUSTY_VESSEL_Server *server, RUSTY_VESSEL_RecordId status_id,
    uint64_t xid, uint16_t code)
{
	RUSTY_VESSEL_Log *txn = NULL;
	uint8_t *p;

	assert(RUSTY_VESSEL_Log_open_root(server, xid, 1, &txn) ==
	    RUSTY_VESSEL_E_OK);
	assert(RUSTY_VESSEL_Log_reserve(txn, status_id, 2, &p, NULL) ==
	    RUSTY_VESSEL_E_OK);
	memcpy(p, &code, 2);
	RUSTY_VESSEL_Log_commit(txn, 2, NULL);
	RUSTY_VESSEL_Log_close(&txn);
}

/* Expect a QUERY_READY for `query_id` matching `xid`, from the past or
 * not as `past` says. */
static void
expect_ready(RUSTY_VESSEL_Session *session, uint64_t query_id, uint64_t xid,
    bool past)
{
	RUSTY_VESSEL_Event *event = poll_for_event(session);
	AN(event);
	assert(RUSTY_VESSEL_Event_kind(event) ==
	    RUSTY_VESSEL_EVENT_QUERY_READY);
	assert(RUSTY_VESSEL_Event_source_id(event) == query_id);
	assert(RUSTY_VESSEL_Event_xid(event) == xid);
	assert(RUSTY_VESSEL_Event_past(event) == past);
	RUSTY_VESSEL_Event_destroy(&event);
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

	/* Externally driven retention clock and no retention floor:
	 * lane content stays deterministic under test. */
	RUSTY_VESSEL_ServerSettings *settings =
	    RUSTY_VESSEL_ServerSettings_new();
	AN(settings);
	RUSTY_VESSEL_ServerSettings_set_history_depth(settings, 4);
	RUSTY_VESSEL_ServerSettings_set_history_tick_interval_ms(settings, 0);
	RUSTY_VESSEL_ServerSettings_set_history_min_retain(settings, 0);
	RUSTY_VESSEL_Server *server =
	    RUSTY_VESSEL_Server_new(socket_path, NULL, settings);
	AN(server);
	RUSTY_VESSEL_Server_start_accepting(server);
	RUSTY_VESSEL_ServerSettings_destroy(&settings);
	AZ(settings);

	RUSTY_VESSEL_RecordSpec *spec =
	    RUSTY_VESSEL_RecordSpec_new(RUSTY_VESSEL_FORMAT_VERSION, "status");
	AN(spec);
	assert(RUSTY_VESSEL_RecordSpec_set_format(spec, "%u16:code") ==
	    RUSTY_VESSEL_E_OK);
	RUSTY_VESSEL_RecordId status_id =
	    RUSTY_VESSEL_Server_register_record_type(server, spec);
	assert(status_id > 0);
	RUSTY_VESSEL_RecordSpec_destroy(&spec);

	assert(RUSTY_VESSEL_Server_node_capacity(server) > 0);

	/* Two transactions finalize before any query opens. */
	write_status_txn(server, status_id, 100, 200);
	write_status_txn(server, status_id, 101, 404);

	uint64_t singles = 0, trees = 0;
	RUSTY_VESSEL_Server_history_counts(server, &singles, &trees);
	assert(singles == 2);
	assert(trees == 2);
	printf("  Retained 2 transactions on both wheels\n");

	RUSTY_VESSEL_Session *session = NULL;
	assert(RUSTY_VESSEL_Session_connect(socket_path, "test-client", 5000,
	    &session) == RUSTY_VESSEL_E_OK);
	AN(session);

	/* --- PAST_THEN_LIVE: replay, marker, then live. --- */
	uint64_t query_id = 0;
	{
		RUSTY_VESSEL_QueryOptions *qo = RUSTY_VESSEL_QueryOptions_new();
		AN(qo);
		RUSTY_VESSEL_QueryOptions_set_replay(qo,
		    RUSTY_VESSEL_REPLAY_PAST_THEN_LIVE);
		assert(RUSTY_VESSEL_Session_add_query(session, "*", qo,
		    &query_id) == RUSTY_VESSEL_E_OK);
		RUSTY_VESSEL_QueryOptions_destroy(&qo);
		AZ(qo);
	}

	expect_ready(session, query_id, 100, true);
	expect_ready(session, query_id, 101, true);

	RUSTY_VESSEL_Event *event = poll_for_event(session);
	AN(event);
	assert(RUSTY_VESSEL_Event_kind(event) ==
	    RUSTY_VESSEL_EVENT_PAST_COMPLETE);
	assert(RUSTY_VESSEL_Event_source_id(event) == query_id);
	AN(RUSTY_VESSEL_Event_past_oldest(event));
	AZ(RUSTY_VESSEL_Event_past_cut_short(event));
	printf("  PAST_THEN_LIVE: replayed 100, 101, then PAST_COMPLETE "
	    "(oldest=%llu)\n",
	    (unsigned long long)RUSTY_VESSEL_Event_past_oldest(event));
	RUSTY_VESSEL_Event_destroy(&event);

	/* Live continues after the marker. */
	write_status_txn(server, status_id, 102, 500);
	expect_ready(session, query_id, 102, false);
	printf("  PAST_THEN_LIVE: live match followed the marker\n");

	/* --- PAST_ONLY: replay all three, marker, then retired. --- */
	uint64_t past_query = 0;
	{
		RUSTY_VESSEL_QueryOptions *qo = RUSTY_VESSEL_QueryOptions_new();
		AN(qo);
		RUSTY_VESSEL_QueryOptions_set_replay(qo,
		    RUSTY_VESSEL_REPLAY_PAST_ONLY);
		assert(RUSTY_VESSEL_Session_add_query(session, "*", qo,
		    &past_query) == RUSTY_VESSEL_E_OK);
		RUSTY_VESSEL_QueryOptions_destroy(&qo);
		AZ(qo);
	}
	expect_ready(session, past_query, 100, true);
	expect_ready(session, past_query, 101, true);
	expect_ready(session, past_query, 102, true);
	event = poll_for_event(session);
	AN(event);
	assert(RUSTY_VESSEL_Event_kind(event) ==
	    RUSTY_VESSEL_EVENT_PAST_COMPLETE);
	assert(RUSTY_VESSEL_Event_source_id(event) == past_query);
	AN(RUSTY_VESSEL_Event_past_oldest(event));
	AZ(RUSTY_VESSEL_Event_past_cut_short(event));
	RUSTY_VESSEL_Event_destroy(&event);
	printf("  PAST_ONLY: replayed all three, then PAST_COMPLETE\n");

	/* --- Fast-forward releases the retained past. --- */
	RUSTY_VESSEL_Server_history_counts(server, &singles, &trees);
	assert(singles == 3);
	uint64_t released = RUSTY_VESSEL_Server_history_advance(server, 4);
	AN(released);
	RUSTY_VESSEL_Server_history_counts(server, &singles, &trees);
	AZ(singles);
	AZ(trees);
	assert(RUSTY_VESSEL_Server_history_tick(server) == 0);
	printf("  Fast-forward released %llu entries\n",
	    (unsigned long long)released);

	/* An emptied wheel replays nothing: immediate empty marker. */
	uint64_t empty_query = 0;
	{
		RUSTY_VESSEL_QueryOptions *qo = RUSTY_VESSEL_QueryOptions_new();
		AN(qo);
		RUSTY_VESSEL_QueryOptions_set_replay(qo,
		    RUSTY_VESSEL_REPLAY_PAST_ONLY);
		assert(RUSTY_VESSEL_Session_add_query(session, "*", qo,
		    &empty_query) == RUSTY_VESSEL_E_OK);
		RUSTY_VESSEL_QueryOptions_destroy(&qo);
		AZ(qo);
	}
	event = poll_for_event(session);
	AN(event);
	assert(RUSTY_VESSEL_Event_kind(event) ==
	    RUSTY_VESSEL_EVENT_PAST_COMPLETE);
	assert(RUSTY_VESSEL_Event_source_id(event) == empty_query);
	AZ(RUSTY_VESSEL_Event_past_oldest(event));
	AZ(RUSTY_VESSEL_Event_past_cut_short(event));
	RUSTY_VESSEL_Event_destroy(&event);
	printf("  Emptied wheel: PAST_COMPLETE with oldest=0\n");

	RUSTY_VESSEL_Session_close(&session);
	RUSTY_VESSEL_Server_destroy(&server);
	AZ(rmdir(tempdir));

	printf("test_past_replay: PASSED\n");
	return (0);
}
