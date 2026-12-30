/*
 * Timestamp-cell (RUSTY_VESSEL_LogTime) C integration test for Rusty Vessel.
 *
 * Exercises the emit-time timestamp amortisation contract across the C
 * ABI, via both the generated `_ts` emitters and the raw
 * RUSTY_VESSEL_Log_commit path:
 *   - an unset cell (RUSTY_VESSEL_LOGTIME_UNSET) is filled by the first commit,
 *   - a set cell is reused verbatim by later commits (not rewritten),
 *   - a caller-provided value is honoured and left unchanged,
 *   - NULL keeps the prior per-record behaviour.
 *
 * The clamp/reuse *math* is covered deterministically by the Rust unit
 * tests; here we verify the pointer plumbing and write-back semantics
 * that only exist at the FFI boundary.
 */

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <rusty-vessel/rusty-vessel.h>
#include "rusty-vessel-cgtest.h"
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

	AZ(RUSTY_VESSEL_register_cgtest(server));

	RUSTY_VESSEL_Log *log = NULL;
	assert(RUSTY_VESSEL_Log_new_channel(server, 1, 8, 0, &log) ==
	    RUSTY_VESSEL_E_OK);
	AN(log);

	/* An unset cell is filled by the first `_ts` emit. */
	RUSTY_VESSEL_LogTime ts = RUSTY_VESSEL_LOGTIME_UNSET;
	assert(ts == 0);
	assert(RUSTY_VESSEL_log_cgtest_temperature_ts(log, &ts, 1.0f, 0) ==
	    RUSTY_VESSEL_E_OK);
	AZ(RUSTY_VESSEL_last_error());
	AN(ts);
	printf("  unset cell filled by first _ts emit: ts=0x%llx\n",
	    (long long)ts);

	/* A set cell is reused verbatim by later commits in the burst. */
	RUSTY_VESSEL_LogTime first = ts;
	assert(RUSTY_VESSEL_log_cgtest_temperature_ts(log, &ts, 2.0f, 1) ==
	    RUSTY_VESSEL_E_OK);
	assert(RUSTY_VESSEL_log_cgtest_pressure_ts(log, &ts, 1013.0f) ==
	    RUSTY_VESSEL_E_OK);
	AZ(RUSTY_VESSEL_last_error());
	assert(ts == first);
	printf("  set cell reused unchanged across the burst\n");

	/* The plain emitter still exists and works (fresh time, no cell). */
	assert(RUSTY_VESSEL_log_cgtest_temperature(log, 3.0f, 0) ==
	    RUSTY_VESSEL_E_OK);
	AZ(RUSTY_VESSEL_last_error());
	printf("  plain emitter still works\n");

	/* A caller-provided value is honoured and left unchanged. */
	RUSTY_VESSEL_LogTime preset = 0x0123456789abcdefULL;
	assert(RUSTY_VESSEL_log_cgtest_temperature_ts(log, &preset, 4.0f, 0)
	    == RUSTY_VESSEL_E_OK);
	AZ(RUSTY_VESSEL_last_error());
	assert(preset == 0x0123456789abcdefULL);
	printf("  caller-provided cell honoured verbatim\n");

	/* NULL keeps the per-record behaviour via the `_ts` entry point. */
	assert(RUSTY_VESSEL_log_cgtest_temperature_ts(log, NULL, 5.0f, 0)
	    == RUSTY_VESSEL_E_OK);
	AZ(RUSTY_VESSEL_last_error());
	printf("  NULL cell accepted\n");

	/* The raw reserve/commit path threads the cell too. */
	RUSTY_VESSEL_LogTime raw = RUSTY_VESSEL_LOGTIME_UNSET;
	uint8_t *p;
	assert(RUSTY_VESSEL_Log_reserve(log, RUSTY_VESSEL_ID_CGTEST_PRESSURE, 4,
	    &p, NULL) == RUSTY_VESSEL_E_OK);
	AN(p);
	memset(p, 0, 4);
	RUSTY_VESSEL_Log_commit(log, 4, &raw);
	AN(raw);

	RUSTY_VESSEL_LogTime raw_first = raw;
	assert(RUSTY_VESSEL_Log_reserve(log, RUSTY_VESSEL_ID_CGTEST_PRESSURE, 4,
	    &p, NULL) == RUSTY_VESSEL_E_OK);
	AN(p);
	memset(p, 0, 4);
	RUSTY_VESSEL_Log_commit(log, 4, &raw);
	assert(raw == raw_first);
	printf("  raw RUSTY_VESSEL_Log_commit fills then reuses the cell\n");

	RUSTY_VESSEL_Log_close(&log);
	AZ(log);
	RUSTY_VESSEL_unbind_cgtest();
	RUSTY_VESSEL_Server_destroy(&server);
	AZ(server);
	AZ(rmdir(tempdir));

	printf("test_log_timestamp_cell: PASSED\n");
	return (0);
}
