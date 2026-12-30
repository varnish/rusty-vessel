/*
 * Channel-kind log reserve/commit C integration test for Rusty Vessel.
 *
 * Exercises the RUSTY_VESSEL_Log write-side surface for channel-kind
 * logs: lifecycle (new_channel, register_channel, close), the two-step
 * reserve/commit pattern with full, partial, and zero-length
 * commits, repeated reserve/commit loops, xid/server introspection,
 * and the relevant input-validation rejection paths.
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
	printf("  Created server\n");

	/* Register a record type to emit through the channel. */
	RUSTY_VESSEL_RecordSpec *spec =
	    RUSTY_VESSEL_RecordSpec_new(RUSTY_VESSEL_FORMAT_VERSION, "event");
	AN(spec);
	assert(RUSTY_VESSEL_RecordSpec_set_format(spec, "%u32:value") ==
	    RUSTY_VESSEL_E_OK);
	RUSTY_VESSEL_RecordId event_id =
	    RUSTY_VESSEL_Server_register_record_type(server, spec);
	assert(event_id > 0);
	RUSTY_VESSEL_RecordSpec_destroy(&spec);
	AZ(spec);
	printf("  Registered event id=0x%llx\n", (long long)event_id);

	/* xid=0 -> INVALID_ARG, no last_error (categorical
	 * Error-returner contract). */
	RUSTY_VESSEL_last_error_clear();
	RUSTY_VESSEL_Log *log = NULL;
	assert(RUSTY_VESSEL_Log_new_channel(server, 0,
	    RUSTY_VESSEL_BACKLOG_UNBOUNDED, 0, &log) ==
	    RUSTY_VESSEL_E_INVALID_ARG);
	AZ(log);
	AZ(RUSTY_VESSEL_last_error());
	printf("  Rejected xid=0: INVALID_ARG, no last_error\n");

	/* backlog_depth=0 -> INVALID_ARG. */
	assert(RUSTY_VESSEL_Log_new_channel(server, 42, 0, 0, &log) ==
	    RUSTY_VESSEL_E_INVALID_ARG);
	AZ(log);
	AZ(RUSTY_VESSEL_last_error());
	printf("  Rejected backlog_depth=0: INVALID_ARG\n");

	/* Unknown flags bits -> INVALID_ARG (none are defined yet). */
	assert(RUSTY_VESSEL_Log_new_channel(server, 42,
	    RUSTY_VESSEL_BACKLOG_UNBOUNDED, 1, &log) ==
	    RUSTY_VESSEL_E_INVALID_ARG);
	AZ(log);
	AZ(RUSTY_VESSEL_last_error());
	printf("  Rejected unknown flags: INVALID_ARG\n");

	/* Happy path: bounded channel (depth=4), registered under a name. */
	assert(RUSTY_VESSEL_Log_new_channel(server, 42, 4, 0, &log) ==
	    RUSTY_VESSEL_E_OK);
	AN(log);
	AZ(RUSTY_VESSEL_last_error());
	assert(RUSTY_VESSEL_Log_xid(log) == 42);
	assert(RUSTY_VESSEL_Log_server(log) == server);
	assert(RUSTY_VESSEL_Log_kind(log) == RUSTY_VESSEL_LOG_KIND_CHANNEL);
	assert(RUSTY_VESSEL_Log_register_channel(log, "events", NULL) ==
	    RUSTY_VESSEL_E_OK);
	AZ(RUSTY_VESSEL_last_error());
	printf("  Created bounded channel xid=42 depth=4 name=\"events\"\n");

	/* Reserve N bytes, fill, commit full N. */
	uint8_t *p;
	assert(RUSTY_VESSEL_Log_reserve(log, event_id, 4, &p, NULL) ==
	    RUSTY_VESSEL_E_OK);
	AN(p);
	AZ(RUSTY_VESSEL_last_error());
	p[0] = 0xde; p[1] = 0xad; p[2] = 0xbe; p[3] = 0xef;
	RUSTY_VESSEL_Log_commit(log, 4, NULL);
	printf("  reserve(4) + commit(4) ok\n");

	/* Reserve, commit less (under-commit). */
	assert(RUSTY_VESSEL_Log_reserve(log, event_id, 4, &p, NULL) ==
	    RUSTY_VESSEL_E_OK);
	AN(p);
	p[0] = 0x55; p[1] = 0xaa;
	RUSTY_VESSEL_Log_commit(log, 2, NULL);
	printf("  reserve(4) + commit(2) ok\n");

	/* Reserve, commit zero (wire-legal record-id-only emit). */
	assert(RUSTY_VESSEL_Log_reserve(log, event_id, 4, &p, NULL) ==
	    RUSTY_VESSEL_E_OK);
	AN(p);
	RUSTY_VESSEL_Log_commit(log, 0, NULL);
	printf("  reserve(4) + commit(0) ok\n");

	/* packed_id=0 -> INVALID_ARG, no last_error (categorical failure,
	 * Error-returner contract). */
	assert(RUSTY_VESSEL_Log_reserve(log, 0, 4, &p, NULL) ==
	    RUSTY_VESSEL_E_INVALID_ARG);
	AZ(RUSTY_VESSEL_last_error());
	printf("  Rejected packed_id=0: INVALID_ARG\n");

	/* register_channel with a NULL category -> RUSTY_VESSEL_E_INVALID_ARG,
	 * no last_error (caller-bug path on an Error-returning function). */
	assert(RUSTY_VESSEL_Log_register_channel(log, NULL, NULL) ==
	    RUSTY_VESSEL_E_INVALID_ARG);
	AZ(RUSTY_VESSEL_last_error());
	printf("  Rejected NULL category: INVALID_ARG\n");

	/* register_channel with a category or label outside its character
	 * rule or length -> RUSTY_VESSEL_E_INVALID_ARG, no last_error. */
	assert(RUSTY_VESSEL_Log_register_channel(log, "ev*nts", NULL) ==
	    RUSTY_VESSEL_E_INVALID_ARG);
	assert(RUSTY_VESSEL_Log_register_channel(log, "", NULL) ==
	    RUSTY_VESSEL_E_INVALID_ARG);
	assert(RUSTY_VESSEL_Log_register_channel(log, "events", "a b") ==
	    RUSTY_VESSEL_E_INVALID_ARG);
	assert(RUSTY_VESSEL_Log_register_channel(log, "events", "") ==
	    RUSTY_VESSEL_E_INVALID_ARG);
	char too_long[257];
	memset(too_long, 'n', 256);
	too_long[256] = '\0';
	assert(RUSTY_VESSEL_Log_register_channel(log, too_long, NULL) ==
	    RUSTY_VESSEL_E_INVALID_ARG);
	assert(RUSTY_VESSEL_Log_register_channel(log, "events", too_long) ==
	    RUSTY_VESSEL_E_INVALID_ARG);
	AZ(RUSTY_VESSEL_last_error());
	printf("  Rejected invalid category or label: INVALID_ARG\n");

	/* register the log again under the name it has ->
	 * RUSTY_VESSEL_E_ALREADY_EXISTS, no last_error (variant alone
	 * identifies the failure). */
	assert(RUSTY_VESSEL_Log_register_channel(log, "events", NULL) ==
	    RUSTY_VESSEL_E_ALREADY_EXISTS);
	assert(RUSTY_VESSEL_Log_register_channel(log, "EVENTS", NULL) ==
	    RUSTY_VESSEL_E_ALREADY_EXISTS);
	AZ(RUSTY_VESSEL_last_error());
	printf("  Rejected re-registration: ALREADY_EXISTS\n");

	/* a second name for a log that has one ->
	 * RUSTY_VESSEL_E_ALREADY_EXISTS, no last_error. */
	assert(RUSTY_VESSEL_Log_register_channel(log, "other", "x") ==
	    RUSTY_VESSEL_E_ALREADY_EXISTS);
	AZ(RUSTY_VESSEL_last_error());
	printf("  Rejected second name: ALREADY_EXISTS\n");

	/* Reserve/commit loop to exercise repeated emits (and likely
	 * tail rollover under the depth=4 cap). */
	for (int i = 0; i < 200; i++) {
		assert(RUSTY_VESSEL_Log_reserve(log, event_id, 4, &p, NULL) ==
		    RUSTY_VESSEL_E_OK);
		AN(p);
		memcpy(p, &i, sizeof i);
		RUSTY_VESSEL_Log_commit(log, 4, NULL);
	}
	AZ(RUSTY_VESSEL_last_error());
	printf("  200 reserve/commit iterations ok\n");

	RUSTY_VESSEL_Log_close(&log);
	AZ(log);
	printf("  Closed bounded channel cleanly\n");

	/* Unbounded unregistered channel, single emit, close. */
	assert(RUSTY_VESSEL_Log_new_channel(server, 43,
	    RUSTY_VESSEL_BACKLOG_UNBOUNDED, 0, &log) == RUSTY_VESSEL_E_OK);
	AN(log);
	AZ(RUSTY_VESSEL_last_error());
	assert(RUSTY_VESSEL_Log_reserve(log, event_id, 4, &p, NULL) ==
	    RUSTY_VESSEL_E_OK);
	AN(p);
	memset(p, 0, 4);
	RUSTY_VESSEL_Log_commit(log, 4, NULL);
	RUSTY_VESSEL_Log_close(&log);
	AZ(log);
	printf("  Unbounded unregistered channel roundtrip ok\n");

	RUSTY_VESSEL_Server_destroy(&server);
	AZ(server);
	AZ(rmdir(tempdir));

	printf("test_channel_reserve: PASSED\n");
	return (0);
}
