/*
 * new_from_socket C integration test for Rusty Vessel
 *
 * Verifies that a caller-bound, listening Unix socket fd can be handed
 * off to the server, that a socket not listening is refused (except on
 * macOS, which cannot tell), and that the caller still owns the bound
 * path afterwards (Server::Drop must NOT unlink it).
 */

#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <rusty-vessel/rusty-vessel.h>
#include "vas.h"

static int
bind_socket(const char *path)
{
	int fd = socket(AF_UNIX, SOCK_STREAM, 0);
	assert(fd >= 0);

	struct sockaddr_un addr;
	memset(&addr, 0, sizeof addr);
	addr.sun_family = AF_UNIX;
	assert(strlen(path) < sizeof addr.sun_path);
	strncpy(addr.sun_path, path, sizeof addr.sun_path - 1);
	AZ(bind(fd, (struct sockaddr *)&addr, sizeof addr));
	return (fd);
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

	/* Failure path: invalid fd returns NULL and sets last_error. */
	RUSTY_VESSEL_last_error_clear();
	AZ(RUSTY_VESSEL_Server_new_from_socket(-1, NULL));
	AN(RUSTY_VESSEL_last_error());
	printf("  new_from_socket(-1): NULL, last_error = %s\n",
	    RUSTY_VESSEL_last_error());
	RUSTY_VESSEL_last_error_clear();

#ifndef __APPLE__
	/*
	 * Failure path: a bound socket that is not listening is refused.
	 * macOS cannot tell, so it is not checked there.
	 */
	AZ(RUSTY_VESSEL_Server_new_from_socket(bind_socket(socket_path), NULL));
	AN(strstr(RUSTY_VESSEL_last_error(), "not listening"));
	printf("  new_from_socket(not listening): NULL, last_error = %s\n",
	    RUSTY_VESSEL_last_error());
	RUSTY_VESSEL_last_error_clear();
	AZ(unlink(socket_path));
#endif

	/* Happy path: socket, bind and listen in caller, hand fd off. */
	int fd = bind_socket(socket_path);
	AZ(listen(fd, 16));
	printf("  Caller bound and listened on socket at %s\n", socket_path);

	RUSTY_VESSEL_Server *server =
	    RUSTY_VESSEL_Server_new_from_socket(fd, NULL);
	AN(server);
	printf("  Created server from caller-bound fd\n");

	RUSTY_VESSEL_Txt txt = RUSTY_VESSEL_Server_ping(server);
	printf("  Got '" PRItxt "' in ping response\n", PRItxtARG(txt));

	RUSTY_VESSEL_Server_destroy(&server);
	printf("  Destroyed server\n");

	/* Caller owns the path: Drop must NOT have unlinked it. */
	struct stat st;
	AZ(stat(socket_path, &st));
	printf("  Verified socket path survives Drop\n");

	AZ(unlink(socket_path));
	AZ(rmdir(tempdir));

	printf("test_new_from_socket: PASSED\n");
	return (0);
}
