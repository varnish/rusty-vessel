/*
 * Channel static-context C integration test.
 *
 * Verifies RUSTY_VESSEL_Session_channel_info: a channel's (xid, level) are
 * fixed at creation and read once from the subscription, not off each
 * event. Covers a plain channel (level 0), a channel opened at a child
 * transaction node (non-zero level - the case that showed
 * RUSTY_VESSEL_Event_level returning a misleading 0), and the NOT_FOUND path.
 */

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <rusty-vessel/rusty-vessel.h>
#include "vas.h"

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

	/* A plain channel at xid=7, at level 0. */
	RUSTY_VESSEL_Log *chan = NULL;
	assert(RUSTY_VESSEL_Log_new_channel(server, 7,
	    RUSTY_VESSEL_BACKLOG_UNBOUNDED, 0, &chan) == RUSTY_VESSEL_E_OK);
	AN(chan);
	assert(RUSTY_VESSEL_Log_level(chan) == 0);
	assert(RUSTY_VESSEL_Log_register_channel(chan, "events", NULL) ==
	    RUSTY_VESSEL_E_OK);

	RUSTY_VESSEL_Session *session = NULL;
	assert(RUSTY_VESSEL_Session_connect(socket_path, "test-client", 5000,
	    &session) == RUSTY_VESSEL_E_OK);
	AN(session);

	uint64_t chan_id = 0;
	assert(RUSTY_VESSEL_Session_subscribe_channel(session, "events",
	    RUSTY_VESSEL_REPLAY_PAST_THEN_LIVE, &chan_id)
	    == RUSTY_VESSEL_E_OK);

	/* Plain channel: xid as created, level 0. */
	uint64_t xid = 0;
	uint8_t level = 0xFF;
	assert(RUSTY_VESSEL_Session_channel_info(session, chan_id, 0, &xid,
	    &level) == RUSTY_VESSEL_E_OK);
	assert(xid == 7);
	assert(level == 0);
	printf("  Plain channel: xid=7 level=0\n");

	/* The subscription covers one channel, so index 1 is past the end. */
	assert(RUSTY_VESSEL_Session_channel_info(session, chan_id, 1, &xid,
	    &level) == RUSTY_VESSEL_E_NOT_FOUND);

	/* An unknown id is reported, not silently answered. */
	assert(RUSTY_VESSEL_Session_channel_info(session, chan_id + 1000, 0,
	    &xid, &level) == RUSTY_VESSEL_E_NOT_FOUND);

	/* A channel opened at a child transaction node carries that node's
	 * xid and the level it was opened at. */
	RUSTY_VESSEL_Log *root = NULL, *child = NULL;
	assert(RUSTY_VESSEL_Log_open_root(server, 100, 1, &root) ==
	    RUSTY_VESSEL_E_OK);
	assert(RUSTY_VESSEL_Log_level(root) == 1);
	assert(RUSTY_VESSEL_Log_open_child(root, 101, 2, &child) ==
	    RUSTY_VESSEL_E_OK);
	assert(RUSTY_VESSEL_Log_level(child) == 2);
	uint32_t child_idx = RUSTY_VESSEL_Log_idx(child);
	uint64_t child_xid = RUSTY_VESSEL_Log_xid(child);
	assert(child_xid == 101);

	uint64_t txn_chan_id = 0;
	assert(RUSTY_VESSEL_Session_add_channel_view(session, child_idx,
	    child_xid, &txn_chan_id) == RUSTY_VESSEL_E_OK);

	uint64_t txn_xid = 0;
	uint8_t txn_level = 0xFF;
	assert(RUSTY_VESSEL_Session_channel_info(session, txn_chan_id, 0,
	    &txn_xid, &txn_level) == RUSTY_VESSEL_E_OK);
	assert(txn_xid == 101);
	assert(txn_level == 2);
	printf("  Transaction-anchored channel: xid=101 level=2\n");

	RUSTY_VESSEL_Log_close(&child);
	RUSTY_VESSEL_Log_close(&root);
	RUSTY_VESSEL_Log_close(&chan);
	RUSTY_VESSEL_Session_close(&session);
	RUSTY_VESSEL_Server_destroy(&server);
	AZ(rmdir(tempdir));

	printf("test_channel_info: PASSED\n");
	return (0);
}
