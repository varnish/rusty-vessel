/*
 * Diagnostics callback C integration test.
 *
 * Registers a diagnostics callback, then provokes a server-side warning
 * by connecting a raw socket and sending a garbage handshake line. The
 * server logs the abnormal connection close, which must reach the
 * callback at warn level with the message text. Then checks that a
 * stricter level filters the same warning out, and that a NULL
 * callback turns diagnostics off.
 */
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

#include <rusty-vessel/rusty-vessel.h>
#include "vas.h"

struct capture {
	pthread_mutex_t	mtx;
	int		warnings;
	int		total;
	char		last[256];
};

static void
diag_cb(RUSTY_VESSEL_DiagLevel level, RUSTY_VESSEL_Txt target,
    RUSTY_VESSEL_Txt msg, void *priv)
{
	struct capture *c = priv;

	AN(c);
	assert(target.e > target.b);
	assert(msg.e > msg.b);
	AZ(pthread_mutex_lock(&c->mtx));
	c->total++;
	if (level == RUSTY_VESSEL_DIAG_WARN)
		c->warnings++;
	snprintf(c->last, sizeof c->last, PRItxt ": " PRItxt,
	    PRItxtARG(target), PRItxtARG(msg));
	AZ(pthread_mutex_unlock(&c->mtx));
	printf("  diag level=%d " PRItxt ": " PRItxt "\n", (int)level,
	    PRItxtARG(target), PRItxtARG(msg));
}

static int
warnings(struct capture *c)
{
	int n;

	AZ(pthread_mutex_lock(&c->mtx));
	n = c->warnings;
	AZ(pthread_mutex_unlock(&c->mtx));
	return (n);
}

/* Connect to the server and send a line that is not a handshake. */
static void
bad_handshake(const char *socket_path)
{
	struct sockaddr_un addr;
	int fd;

	fd = socket(AF_UNIX, SOCK_STREAM, 0);
	assert(fd >= 0);
	memset(&addr, 0, sizeof addr);
	addr.sun_family = AF_UNIX;
	assert(strlen(socket_path) < sizeof addr.sun_path);
	strcpy(addr.sun_path, socket_path);
	AZ(connect(fd, (struct sockaddr *)&addr, sizeof addr));
	assert(write(fd, "garbage\n", 8) == 8);
	AZ(close(fd));
}

/* Wait up to two seconds for the warning count to exceed `before`. */
static int
wait_for_warning(struct capture *c, int before)
{
	for (int i = 0; i < 200; i++) {
		if (warnings(c) > before)
			return (1);
		usleep(10000);
	}
	return (0);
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

	struct capture cap;
	memset(&cap, 0, sizeof cap);
	AZ(pthread_mutex_init(&cap.mtx, NULL));

	RUSTY_VESSEL_set_diag_callback(diag_cb, &cap, RUSTY_VESSEL_DIAG_WARN);

	RUSTY_VESSEL_Server *server =
	    RUSTY_VESSEL_Server_new(socket_path, NULL, NULL);
	AN(server);
	RUSTY_VESSEL_Server_start_accepting(server);

	/* A garbage handshake makes the server log the abnormal close. */
	bad_handshake(socket_path);
	AN(wait_for_warning(&cap, 0));
	AZ(pthread_mutex_lock(&cap.mtx));
	AN(strstr(cap.last, "Abnormal close of connection"));
	AZ(pthread_mutex_unlock(&cap.mtx));

	/* Warnings fall below an error-only threshold. */
	RUSTY_VESSEL_set_diag_callback(diag_cb, &cap, RUSTY_VESSEL_DIAG_ERROR);
	int before = warnings(&cap);
	bad_handshake(socket_path);
	AZ(wait_for_warning(&cap, before));

	/* A NULL callback turns diagnostics off entirely. */
	RUSTY_VESSEL_set_diag_callback(NULL, NULL, RUSTY_VESSEL_DIAG_TRACE);
	bad_handshake(socket_path);
	AZ(wait_for_warning(&cap, before));

	/* Re-arming after a NULL callback works. */
	RUSTY_VESSEL_set_diag_callback(diag_cb, &cap, RUSTY_VESSEL_DIAG_WARN);
	bad_handshake(socket_path);
	AN(wait_for_warning(&cap, before));

	RUSTY_VESSEL_set_diag_callback(NULL, NULL, RUSTY_VESSEL_DIAG_WARN);
	RUSTY_VESSEL_Server_destroy(&server);
	AZ(rmdir(tempdir));
	AZ(pthread_mutex_destroy(&cap.mtx));

	printf("test_diag_callback: PASSED\n");
	return (0);
}
