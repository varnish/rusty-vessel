/*
 * Auto-register-on-first-emit C integration test for rusty-vessel-codegen.
 *
 * Verifies that the codegen-generated RUSTY_VESSEL_log_cgtest_* functions
 * lazily register their record type with the server on the first
 * call (when the generated ID global is 0), populate the global,
 * and skip the register branch on subsequent calls.
 *
 * Lives in its own test binary because the generated ID globals
 * are file-scope: a sibling test that calls RUSTY_VESSEL_register_cgtest
 * first would populate the globals and prevent the auto-register
 * branch from firing.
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

	/* Pristine process state: generated globals are still 0 because
	 * we have *not* called RUSTY_VESSEL_register_cgtest(). */
	AZ(RUSTY_VESSEL_ID_CGTEST_TEMPERATURE);
	AZ(RUSTY_VESSEL_ID_CGTEST_PRESSURE);

	RUSTY_VESSEL_Log *log = NULL;
	assert(RUSTY_VESSEL_Log_new_channel(server, 1,
	    RUSTY_VESSEL_BACKLOG_UNBOUNDED, 0, &log) == RUSTY_VESSEL_E_OK);
	AN(log);
	AZ(RUSTY_VESSEL_last_error());

	/* First emit triggers the auto-register branch. */
	assert(RUSTY_VESSEL_log_cgtest_temperature(log, 21.0f, 0) ==
	    RUSTY_VESSEL_E_OK);
	AZ(RUSTY_VESSEL_last_error());
	AN(RUSTY_VESSEL_ID_CGTEST_TEMPERATURE);
	RUSTY_VESSEL_RecordId temp_id_after_emit =
	    RUSTY_VESSEL_ID_CGTEST_TEMPERATURE;
	printf("  auto-registered temperature on first emit, id=0x%llx\n",
	    (long long)temp_id_after_emit);

	/* Pressure global is still 0 because we have not emitted that
	 * record type yet. */
	AZ(RUSTY_VESSEL_ID_CGTEST_PRESSURE);

	/* First pressure emit triggers its own auto-register. */
	assert(RUSTY_VESSEL_log_cgtest_pressure(log, 1013.25f) ==
	    RUSTY_VESSEL_E_OK);
	AZ(RUSTY_VESSEL_last_error());
	AN(RUSTY_VESSEL_ID_CGTEST_PRESSURE);
	assert(RUSTY_VESSEL_ID_CGTEST_PRESSURE != temp_id_after_emit);
	printf("  auto-registered pressure on first emit, id=0x%llx\n",
	    (long long)RUSTY_VESSEL_ID_CGTEST_PRESSURE);

	/* Subsequent emits do not change the cached IDs. */
	assert(RUSTY_VESSEL_log_cgtest_temperature(log, 22.5f, 1) ==
	    RUSTY_VESSEL_E_OK);
	assert(RUSTY_VESSEL_log_cgtest_pressure(log, 1015.0f) ==
	    RUSTY_VESSEL_E_OK);
	AZ(RUSTY_VESSEL_last_error());
	assert(RUSTY_VESSEL_ID_CGTEST_TEMPERATURE == temp_id_after_emit);
	printf("  repeated emits use cached ids unchanged\n");

	/* Explicit RUSTY_VESSEL_register_cgtest *after* auto-register is
	 * idempotent: the per-record helpers see slot > 0 and short-
	 * circuit, leaving the globals untouched. */
	AZ(RUSTY_VESSEL_register_cgtest(server));
	AZ(RUSTY_VESSEL_last_error());
	assert(RUSTY_VESSEL_ID_CGTEST_TEMPERATURE == temp_id_after_emit);
	printf("  explicit register after auto-register is idempotent\n");

	RUSTY_VESSEL_Log_close(&log);
	AZ(log);
	RUSTY_VESSEL_Server_destroy(&server);
	AZ(server);
	AZ(rmdir(tempdir));

	printf("test_codegen_autoreg: PASSED\n");
	return (0);
}
