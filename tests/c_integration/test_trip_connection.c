/*
 * trip_connection C integration test for Rusty Vessel
 *
 * Only input-validation and not-found paths are exercised here.
 * A client registered for the tripwire abort()s on a successful
 * trip, so any future test exercising the full delivery flow must
 * run the client under fork()-style process isolation.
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

	/* Not-found path with NULL message: NotFound, no last_error. */
	RUSTY_VESSEL_last_error_clear();
	assert(RUSTY_VESSEL_Server_trip_connection(server, 42, NULL)
	    == RUSTY_VESSEL_E_NOT_FOUND);
	AZ(RUSTY_VESSEL_last_error());
	printf("  trip(nonexistent, NULL): NOT_FOUND, no last_error\n");

	/* Not-found path with valid UTF-8 message: NotFound, no last_error. */
	assert(RUSTY_VESSEL_Server_trip_connection(server, 42, "shutting down")
	    == RUSTY_VESSEL_E_NOT_FOUND);
	AZ(RUSTY_VESSEL_last_error());
	printf("  trip(nonexistent, utf-8 msg): NOT_FOUND, no last_error\n");

	/* Non-UTF-8 message: InvalidArg, no last_error (variant alone
	 * identifies the failure; message is the only sub-cause). */
	const char bad[] = { (char)0xff, (char)0xfe, 0 };
	assert(RUSTY_VESSEL_Server_trip_connection(server, 42, bad)
	    == RUSTY_VESSEL_E_INVALID_ARG);
	AZ(RUSTY_VESSEL_last_error());
	printf("  trip(_, non-utf-8): INVALID_ARG, no last_error\n");

	/* shutdown_connection: not-found path, NotFound, no last_error. */
	assert(RUSTY_VESSEL_Server_shutdown_connection(server, 42)
	    == RUSTY_VESSEL_E_NOT_FOUND);
	AZ(RUSTY_VESSEL_last_error());
	printf("  shutdown(nonexistent): NOT_FOUND, no last_error\n");

	RUSTY_VESSEL_Server_destroy(&server);
	AZ(rmdir(tempdir));

	printf("test_trip_connection: PASSED\n");
	return (0);
}
