/*
 * Server C integration test for Rusty Vessel
 */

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

	/* Failure path: a listen path under a missing directory fails at
	 * the lock file, and last_error carries the whole cause chain, not
	 * just the outermost context. */
	char bad_path[1024];
	assert(snprintf(bad_path, sizeof bad_path, "%s/missing/listen", tempdir)
	    < (int)sizeof bad_path);
	RUSTY_VESSEL_last_error_clear();
	AZ(RUSTY_VESSEL_Server_new(bad_path, NULL, NULL));
	AN(RUSTY_VESSEL_last_error());
	AN(strstr(RUSTY_VESSEL_last_error(), "Failed to open lock file"));
	AN(strstr(RUSTY_VESSEL_last_error(), "No such file or directory"));
	printf("  Server_new(missing dir): NULL, last_error = %s\n",
	    RUSTY_VESSEL_last_error());
	RUSTY_VESSEL_last_error_clear();

	RUSTY_VESSEL_Server *server =
	    RUSTY_VESSEL_Server_new(socket_path, NULL, NULL);
	AN(server);
	printf("  Created server\n");

	RUSTY_VESSEL_Txt txt = RUSTY_VESSEL_Server_ping(server);
	printf("  Got '" PRItxt "' in ping response\n", PRItxtARG(txt));

	RUSTY_VESSEL_Server_destroy(&server);
	printf("  Destroyed server\n");

	/* Server::Drop unlinks the listen socket and lock file. */
	AZ(rmdir(tempdir));

	printf("test_server: PASSED\n");
	return (0);
}
