/*
 * ServerSettings C integration test for Rusty Vessel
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

	RUSTY_VESSEL_ServerSettings *settings =
	    RUSTY_VESSEL_ServerSettings_new();
	AN(settings);
	printf("  Created settings\n");

	assert(RUSTY_VESSEL_ServerSettings_set_name(settings, "test-server")
	    == RUSTY_VESSEL_E_OK);
	RUSTY_VESSEL_ServerSettings_set_buffer_size(settings, 8192);
	RUSTY_VESSEL_ServerSettings_set_map_size(settings, 8 * 1024 * 1024);
	RUSTY_VESSEL_ServerSettings_set_handshake_timeout(settings, 10.0);
	RUSTY_VESSEL_ServerSettings_set_handshake_max_length(settings, 2048);
	RUSTY_VESSEL_ServerSettings_set_query_buffer_capacity(settings, 2048);
	RUSTY_VESSEL_ServerSettings_set_history_depth(settings, 8);
	RUSTY_VESSEL_ServerSettings_set_history_tick_interval_ms(settings,
	    1000);
	RUSTY_VESSEL_ServerSettings_set_history_emergency_release(settings,
	    true);
	RUSTY_VESSEL_ServerSettings_set_history_release_slab(settings, 32);
	RUSTY_VESSEL_ServerSettings_set_history_min_retain(settings, 100);
	RUSTY_VESSEL_ServerSettings_set_max_record_size(settings, 512);
	printf("  Applied settings\n");

	/* Failure path: NULL name returns InvalidArg, no last_error
	 * (caller-bug path on an Error-returning function). */
	RUSTY_VESSEL_last_error_clear();
	assert(RUSTY_VESSEL_ServerSettings_set_name(settings, NULL)
	    == RUSTY_VESSEL_E_INVALID_ARG);
	AZ(RUSTY_VESSEL_last_error());
	printf("  Rejected NULL name: INVALID_ARG\n");

	/* An empty name, one with a space and one with a non-ASCII
	 * character return InvalidArg, no last_error. */
	assert(RUSTY_VESSEL_ServerSettings_set_name(settings, "")
	    == RUSTY_VESSEL_E_INVALID_ARG);
	assert(RUSTY_VESSEL_ServerSettings_set_name(settings, "two words")
	    == RUSTY_VESSEL_E_INVALID_ARG);
	assert(RUSTY_VESSEL_ServerSettings_set_name(settings, "na\xc3\xafve")
	    == RUSTY_VESSEL_E_INVALID_ARG);
	char too_long[258];
	memset(too_long, 'x', sizeof too_long - 1);
	too_long[65] = '\0';
	assert(RUSTY_VESSEL_ServerSettings_set_name(settings, too_long)
	    == RUSTY_VESSEL_E_INVALID_ARG);
	AZ(RUSTY_VESSEL_last_error());
	printf("  Rejected invalid names: INVALID_ARG\n");

	assert(RUSTY_VESSEL_ServerSettings_set_info(settings,
	    "version 1.0 (test)") == RUSTY_VESSEL_E_OK);
	assert(RUSTY_VESSEL_ServerSettings_set_info(settings, NULL) ==
	    RUSTY_VESSEL_E_OK);
	printf("  Set and cleared info\n");

	/* An info that is empty, longer than 256 bytes, starts or ends
	 * with a space or holds a non-ASCII character returns InvalidArg,
	 * no last_error. */
	assert(RUSTY_VESSEL_ServerSettings_set_info(settings, "")
	    == RUSTY_VESSEL_E_INVALID_ARG);
	too_long[65] = 'x';
	too_long[257] = '\0';
	assert(RUSTY_VESSEL_ServerSettings_set_info(settings, too_long)
	    == RUSTY_VESSEL_E_INVALID_ARG);
	assert(RUSTY_VESSEL_ServerSettings_set_info(settings, " first")
	    == RUSTY_VESSEL_E_INVALID_ARG);
	assert(RUSTY_VESSEL_ServerSettings_set_info(settings, "last ")
	    == RUSTY_VESSEL_E_INVALID_ARG);
	assert(RUSTY_VESSEL_ServerSettings_set_info(settings, "na\xc3\xafve")
	    == RUSTY_VESSEL_E_INVALID_ARG);
	AZ(RUSTY_VESSEL_last_error());
	printf("  Rejected invalid infos: INVALID_ARG\n");

	RUSTY_VESSEL_Server *server =
	    RUSTY_VESSEL_Server_new(socket_path, NULL, settings);
	AN(server);
	printf("  Created server with custom settings\n");

	assert(RUSTY_VESSEL_Server_max_record_size(server) == 512);
	printf("  max_record_size honoured: 512\n");

	/* Cloned semantics: settings can be destroyed before the server. */
	RUSTY_VESSEL_ServerSettings_destroy(&settings);
	AZ(settings);
	printf("  Destroyed settings (server still live)\n");

	/* A limit above what the node geometry allows clamps down to it,
	 * never up. */
	char socket2[1024];
	assert(snprintf(socket2, sizeof socket2, "%s/listen2", tempdir)
	    < (int)sizeof socket2);
	RUSTY_VESSEL_ServerSettings *greedy = RUSTY_VESSEL_ServerSettings_new();
	AN(greedy);
	RUSTY_VESSEL_ServerSettings_set_buffer_size(greedy, 8192);
	RUSTY_VESSEL_ServerSettings_set_map_size(greedy, 8 * 1024 * 1024);
	RUSTY_VESSEL_ServerSettings_set_max_record_size(greedy, SIZE_MAX);
	RUSTY_VESSEL_Server *server2 =
	    RUSTY_VESSEL_Server_new(socket2, NULL, greedy);
	AN(server2);
	size_t clamped = RUSTY_VESSEL_Server_max_record_size(server2);
	AN(clamped);
	assert(clamped < 8192);
	printf("  SIZE_MAX clamped down to %zu\n", clamped);
	RUSTY_VESSEL_ServerSettings_destroy(&greedy);
	RUSTY_VESSEL_Server_destroy(&server2);

	RUSTY_VESSEL_Txt txt = RUSTY_VESSEL_Server_ping(server);
	printf("  Got '" PRItxt "' in ping response\n", PRItxtARG(txt));

	RUSTY_VESSEL_Server_destroy(&server);
	AZ(server);
	printf("  Destroyed server\n");

	/* Server::Drop unlinks the listen socket and lock file. */
	AZ(rmdir(tempdir));

	printf("test_server_settings: PASSED\n");
	return (0);
}
