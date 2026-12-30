/*
 * flag_shutdown C integration test for Rusty Vessel
 *
 * Exercises the FFI input-validation contract only. The end-to-end
 * behaviour (a client observing the server-wide Shutdown reason after
 * the process exits) is covered by a fork-based Rust test, since it
 * needs a real process boundary.
 */

#include <stdio.h>
#include <stdlib.h>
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

	/* NULL message: OK, no last_error. */
	RUSTY_VESSEL_last_error_clear();
	assert(RUSTY_VESSEL_Server_flag_shutdown(server, NULL) ==
	    RUSTY_VESSEL_E_OK);
	AZ(RUSTY_VESSEL_last_error());
	printf("  flag_shutdown(NULL): OK, no last_error\n");

	/* Valid UTF-8 message: OK, no last_error. Idempotent re-flag. */
	assert(RUSTY_VESSEL_Server_flag_shutdown(server, "maintenance")
	    == RUSTY_VESSEL_E_OK);
	AZ(RUSTY_VESSEL_last_error());
	printf("  flag_shutdown(utf-8 msg): OK, no last_error\n");

	/* Non-UTF-8 message: InvalidArg, no last_error (variant alone
	 * identifies the failure; message is the only sub-cause). */
	const char bad[] = { (char)0xff, (char)0xfe, 0 };
	assert(RUSTY_VESSEL_Server_flag_shutdown(server, bad)
	    == RUSTY_VESSEL_E_INVALID_ARG);
	AZ(RUSTY_VESSEL_last_error());
	printf("  flag_shutdown(non-utf-8): INVALID_ARG, no last_error\n");

	RUSTY_VESSEL_Server_destroy(&server);
	AZ(rmdir(tempdir));

	printf("test_flag_shutdown: PASSED\n");
	return (0);
}
