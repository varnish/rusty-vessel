/*
 * Transaction-kind log reserve/commit C integration test for Rusty Vessel.
 *
 * Exercises the RUSTY_VESSEL_Log write-side surface for transaction-kind
 * logs: lifecycle (open_root, open_child, close), the two-step
 * reserve/commit pattern with full, partial, and zero-length
 * commits, repeated reserve/commit loops, server/xid introspection,
 * child-before-root and root-before-child close orderings, and the
 * relevant input-validation rejection paths (xid==0 on open,
 * malformed packed_id and wrong-instance rejection on reserve).
 *
 * Panic-on-misuse contracts (close with in-flight reservation,
 * open_child with parent in-flight reservation or a channel-kind
 * parent, double-reserve, commit-without-reserve) are documented on
 * the function doc-comments and enforced by assert!() inside each
 * entry point; they are not exercised here because extern "C" is
 * nounwind, so triggering them would abort the test process. A
 * future fork()-isolated harness could cover them.
 */

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <rusty-vessel/rusty-vessel.h>
#include "vas.h"

/* Build a server bound to a fresh listen socket under `tempdir`. */
static RUSTY_VESSEL_Server *
make_server(const char *tempdir, const char *suffix)
{
	char socket_path[1024];
	assert(snprintf(socket_path, sizeof socket_path, "%s/%s",
	    tempdir, suffix) < (int)sizeof socket_path);
	RUSTY_VESSEL_Server *server =
	    RUSTY_VESSEL_Server_new(socket_path, NULL, NULL);
	AN(server);
	return server;
}

/* Register a 1-byte "event" record type on `server` and return the
 * packed id. */
static RUSTY_VESSEL_RecordId
register_event(RUSTY_VESSEL_Server *server)
{
	RUSTY_VESSEL_RecordSpec *spec =
	    RUSTY_VESSEL_RecordSpec_new(RUSTY_VESSEL_FORMAT_VERSION, "event");
	AN(spec);
	assert(RUSTY_VESSEL_RecordSpec_set_format(spec, "%u8:flag") ==
	    RUSTY_VESSEL_E_OK);
	RUSTY_VESSEL_RecordId id =
	    RUSTY_VESSEL_Server_register_record_type(server, spec);
	assert(id > 0);
	RUSTY_VESSEL_RecordSpec_destroy(&spec);
	AZ(spec);
	return id;
}

int main(void) {
	const char *tmp = getenv("TMPDIR");
	if (tmp == NULL || *tmp == '\0')
		tmp = "/tmp";

	char tempdir[1024];
	assert(snprintf(tempdir, sizeof tempdir, "%s/rusty-vessel-XXXXXX", tmp)
	    < (int)sizeof tempdir);
	AN(mkdtemp(tempdir));

	RUSTY_VESSEL_Server *server = make_server(tempdir, "listen");
	RUSTY_VESSEL_RecordId event_id = register_event(server);
	printf("  Created server, registered event id=0x%llx\n",
	    (long long)event_id);

	/* xid=0 on open_root -> INVALID_ARG, no last_error (categorical
	 * Error-returner contract). */
	RUSTY_VESSEL_last_error_clear();
	RUSTY_VESSEL_Log *txn = NULL;
	assert(RUSTY_VESSEL_Log_open_root(server, 0, 1, &txn) ==
	    RUSTY_VESSEL_E_INVALID_ARG);
	AZ(txn);
	AZ(RUSTY_VESSEL_last_error());
	printf("  open_root(xid=0): INVALID_ARG, no last_error\n");

	/* Happy path: open root, introspect, close. */
	assert(RUSTY_VESSEL_Log_open_root(server, 42, 1, &txn) ==
	    RUSTY_VESSEL_E_OK);
	AN(txn);
	AZ(RUSTY_VESSEL_last_error());
	assert(RUSTY_VESSEL_Log_xid(txn) == 42);
	assert(RUSTY_VESSEL_Log_server(txn) == server);
	assert(RUSTY_VESSEL_Log_kind(txn) == RUSTY_VESSEL_LOG_KIND_TXN);
	printf("  open_root(xid=42): OK; xid/server/kind accessors match\n");

	/* Reserve N bytes, fill, commit full N. */
	uint8_t *p;
	assert(RUSTY_VESSEL_Log_reserve(txn, event_id, 1, &p, NULL) ==
	    RUSTY_VESSEL_E_OK);
	AN(p);
	AZ(RUSTY_VESSEL_last_error());
	*p = 0xAB;
	RUSTY_VESSEL_Log_commit(txn, 1, NULL);
	printf("  reserve(1) + commit(1) ok\n");

	/* Reserve, commit less (under-commit). */
	assert(RUSTY_VESSEL_Log_reserve(txn, event_id, 1, &p, NULL) ==
	    RUSTY_VESSEL_E_OK);
	AN(p);
	RUSTY_VESSEL_Log_commit(txn, 0, NULL);
	printf("  reserve(1) + commit(0) ok\n");

	/* packed_id=0 -> INVALID_ARG, no last_error. */
	assert(RUSTY_VESSEL_Log_reserve(txn, 0, 1, &p, NULL) ==
	    RUSTY_VESSEL_E_INVALID_ARG);
	AZ(RUSTY_VESSEL_last_error());
	printf("  reserve(packed_id=0): INVALID_ARG, no last_error\n");

	/* Repeated reserve/commit to exercise multi-node behaviour. */
	for (int i = 0; i < 200; i++) {
		assert(RUSTY_VESSEL_Log_reserve(txn, event_id, 1, &p, NULL) ==
		    RUSTY_VESSEL_E_OK);
		AN(p);
		*p = (uint8_t)i;
		RUSTY_VESSEL_Log_commit(txn, 1, NULL);
	}
	AZ(RUSTY_VESSEL_last_error());
	printf("  200 reserve/commit iterations ok\n");

	/* Spawn a child; introspect; close child first, then root. */
	RUSTY_VESSEL_Log *child = NULL;
	assert(RUSTY_VESSEL_Log_open_child(txn, 43,
	    RUSTY_VESSEL_Log_level(txn) + 1, &child) == RUSTY_VESSEL_E_OK);
	AN(child);
	assert(RUSTY_VESSEL_Log_xid(child) == 43);
	assert(RUSTY_VESSEL_Log_server(child) == server);
	assert(RUSTY_VESSEL_Log_kind(child) == RUSTY_VESSEL_LOG_KIND_TXN);
	printf("  open_child(xid=43): OK; inherits parent's server\n");

	/* xid=0 on open_child -> INVALID_ARG. */
	RUSTY_VESSEL_Log *bad_child = NULL;
	assert(RUSTY_VESSEL_Log_open_child(txn, 0,
	    RUSTY_VESSEL_Log_level(txn) + 1, &bad_child) ==
	    RUSTY_VESSEL_E_INVALID_ARG);
	AZ(bad_child);
	AZ(RUSTY_VESSEL_last_error());
	printf("  open_child(xid=0): INVALID_ARG, no last_error\n");

	/* Child can write records of its own. */
	assert(RUSTY_VESSEL_Log_reserve(child, event_id, 1, &p, NULL) ==
	    RUSTY_VESSEL_E_OK);
	*p = 0xCD;
	RUSTY_VESSEL_Log_commit(child, 1, NULL);
	printf("  child reserve/commit ok\n");

	/* Close child first. */
	RUSTY_VESSEL_Log_close(&child);
	AZ(child);
	/* Then root. */
	RUSTY_VESSEL_Log_close(&txn);
	AZ(txn);
	printf("  Closed child-before-root cleanly\n");

	/* Root-before-child ordering: open root + child, drop root, then
	 * keep using child, then drop child. The transaction group is
	 * kept alive by the child's Arc until both close. */
	assert(RUSTY_VESSEL_Log_open_root(server, 100, 1, &txn) ==
	    RUSTY_VESSEL_E_OK);
	assert(RUSTY_VESSEL_Log_open_child(txn, 101,
	    RUSTY_VESSEL_Log_level(txn) + 1, &child) == RUSTY_VESSEL_E_OK);
	RUSTY_VESSEL_Log_close(&txn);
	AZ(txn);
	assert(RUSTY_VESSEL_Log_reserve(child, event_id, 1, &p, NULL) ==
	    RUSTY_VESSEL_E_OK);
	*p = 0xEF;
	RUSTY_VESSEL_Log_commit(child, 1, NULL);
	RUSTY_VESSEL_Log_close(&child);
	AZ(child);
	printf("  Closed root-before-child cleanly\n");

	/* Wrong instance: open a second server, mint a record id under it,
	 * try to reserve on the first server's txn. WRONG_INSTANCE. */
	RUSTY_VESSEL_Server *server_b = make_server(tempdir, "listen2");
	RUSTY_VESSEL_RecordId event_id_b = register_event(server_b);
	assert(event_id_b > 0);

	assert(RUSTY_VESSEL_Log_open_root(server, 200, 1, &txn) ==
	    RUSTY_VESSEL_E_OK);
	assert(RUSTY_VESSEL_Log_reserve(txn, event_id_b, 1, &p, NULL) ==
	    RUSTY_VESSEL_E_WRONG_INSTANCE);
	AZ(RUSTY_VESSEL_last_error());
	RUSTY_VESSEL_Log_close(&txn);
	AZ(txn);
	printf("  reserve with another instance's packed_id: WRONG_INSTANCE, no last_error\n");

	RUSTY_VESSEL_Server_destroy(&server_b);
	RUSTY_VESSEL_Server_destroy(&server);
	AZ(server);
	AZ(rmdir(tempdir));

	printf("test_txn_reserve: PASSED\n");
	return (0);
}
