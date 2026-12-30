/*
 * Dropped-transaction (data-loss visibility) C integration test.
 *
 * Opens a query with a 1-deep server buffer, then writes a burst of
 * transactions before polling. The server sends at most two batches
 * that the client has not acked, so with no acks the third match
 * waits in the buffer and everything past it is dropped. Confirms the
 * loss surfaces on the main event stream as a RUSTY_VESSEL_EVENT_DROPPED
 * event carrying a non-zero count, attributed to the right query, and
 * that it renders.
 *
 * The poll loop is deadline-bounded and accumulates drop counts until
 * one appears, since the dropped count rides on the next batch with
 * matches rather than on an event of its own.
 */

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <rusty-vessel/rusty-vessel.h>
#include "vas.h"

/* Write + finalize one root transaction carrying a single status
 * record. Returns 0 on success, -1 if the server is out of node space
 * (heavy backpressure - which is itself the drop condition we want). */
static int
write_txn(RUSTY_VESSEL_Server *server, RUSTY_VESSEL_RecordId status_id,
    uint64_t xid, uint16_t code)
{
	RUSTY_VESSEL_Log *txn = NULL;
	if (RUSTY_VESSEL_Log_open_root(server, xid, 1, &txn) !=
	    RUSTY_VESSEL_E_OK)
		return -1;
	uint8_t *p;
	if (RUSTY_VESSEL_Log_reserve(txn, status_id, 2, &p, NULL) !=
	    RUSTY_VESSEL_E_OK) {
		RUSTY_VESSEL_Log_close(&txn);
		return -1;
	}
	memcpy(p, &code, 2);
	RUSTY_VESSEL_Log_commit(txn, 2, NULL);
	RUSTY_VESSEL_Log_close(&txn);
	return 0;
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
	    RUSTY_VESSEL_RecordSpec_new(RUSTY_VESSEL_FORMAT_VERSION, "status");
	AN(spec);
	assert(RUSTY_VESSEL_RecordSpec_set_format(spec, "%u16:code") ==
	    RUSTY_VESSEL_E_OK);
	RUSTY_VESSEL_RecordId status_id =
	    RUSTY_VESSEL_Server_register_record_type(server, spec);
	assert(status_id > 0);
	RUSTY_VESSEL_RecordSpec_destroy(&spec);

	RUSTY_VESSEL_Session *session = NULL;
	assert(RUSTY_VESSEL_Session_connect(socket_path, "drop-client", 5000,
	    &session) == RUSTY_VESSEL_E_OK);
	AN(session);

	/* buffer_capacity = 1: the server keeps at most one undrained
	 * match per query, so a burst overflows and drops the rest. */
	uint64_t query_id = 0;
	{
		RUSTY_VESSEL_QueryOptions *qo = RUSTY_VESSEL_QueryOptions_new();
		AN(qo);
		RUSTY_VESSEL_QueryOptions_set_buffer_capacity(qo, 1);
		assert(RUSTY_VESSEL_Session_add_query(session, "*", qo,
		    &query_id) == RUSTY_VESSEL_E_OK);
		RUSTY_VESSEL_QueryOptions_destroy(&qo);
		AZ(qo);
	}

	/* Burst: write a large number of transactions before the first
	 * poll. The client never acks during the burst, so after two
	 * batches the server stops sending, its capacity-1 buffer holds
	 * one match, and the rest are dropped. Stop early if the node pool
	 * is exhausted by retention. */
	uint64_t written = 0;
	for (uint64_t xid = 1; xid <= 100000; xid++) {
		if (write_txn(server, status_id, xid, (uint16_t)xid) != 0)
			break;
		written++;
	}
	printf("  Wrote %llu transactions against a capacity-1 query\n",
	    (unsigned long long)written);

	/* Poll, tolerant of timing, accumulating drop counts. */
	uint64_t total_dropped = 0;
	int matches = 0;
	int rendered_drop = 0;
	for (int i = 0; i < 40 && total_dropped == 0; i++) {
		RUSTY_VESSEL_Event *event = NULL;
		assert(RUSTY_VESSEL_Session_poll(session, 200, &event) ==
		    RUSTY_VESSEL_E_OK);
		if (event == NULL)
			continue;
		switch (RUSTY_VESSEL_Event_kind(event)) {
		case RUSTY_VESSEL_EVENT_QUERY_READY:
			matches++;
			break;
		case RUSTY_VESSEL_EVENT_DROPPED:
			assert(RUSTY_VESSEL_Event_source_id(event) == query_id);
			uint64_t n = RUSTY_VESSEL_Event_dropped_count(event);
			AN(n);
			total_dropped += n;
			/* Non-data events still render (as a notice line). */
			RUSTY_VESSEL_Text *text = NULL;
			assert(RUSTY_VESSEL_Event_render(event, NULL, NULL,
			    &text) == RUSTY_VESSEL_E_OK);
			RUSTY_VESSEL_Txt b = RUSTY_VESSEL_Text_bytes(text);
			assert(b.e > b.b);
			printf("  DROPPED: count=%llu rendered: %.*s",
			    (unsigned long long)n, (int)(b.e - b.b), b.b);
			RUSTY_VESSEL_Text_destroy(&text);
			/* Dropped events carry no records. */
			RUSTY_VESSEL_RecordList *recs = NULL;
			assert(RUSTY_VESSEL_Event_records(event, &recs) ==
			    RUSTY_VESSEL_E_OK);
			assert(RUSTY_VESSEL_RecordList_count(recs) == 0);
			RUSTY_VESSEL_RecordList_destroy(&recs);
			rendered_drop = 1;
			break;
		default:
			break;
		}
		RUSTY_VESSEL_Event_destroy(&event);
	}

	printf("  Observed %d match(es), %llu dropped\n", matches,
	    (unsigned long long)total_dropped);
	AN(total_dropped);
	AN(rendered_drop);

	RUSTY_VESSEL_Session_close(&session);
	RUSTY_VESSEL_Server_destroy(&server);
	AZ(rmdir(tempdir));

	printf("test_client_dropped: PASSED\n");
	return (0);
}
