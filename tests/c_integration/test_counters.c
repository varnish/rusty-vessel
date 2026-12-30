/*
 * Counters C integration test for Rusty Vessel: JSON description, table
 * size, and placing the table in caller memory.
 */

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/un.h>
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

	/* The description: NUL-terminated JSON at a stable address. */
	size_t json_len = 0;
	const unsigned char *json = RUSTY_VESSEL_Counters_json(&json_len);
	AN(json);
	assert(json_len == strlen((const char *)json) + 1);
	assert(json == RUSTY_VESSEL_Counters_json(NULL));
	AN(strstr((const char *)json, "\"version\":\"1\""));
	AN(strstr((const char *)json, "\"name\":\"rusty_vessel\""));
	AN(strstr((const char *)json, "\"c_conn_accepted\":{\"type\":\"counter\""));
	AN(strstr((const char *)json, "\"index\":0,\"name\":\"c_conn_accepted\""));
	printf("  JSON description: %zu bytes\n", json_len);

	size_t size = RUSTY_VESSEL_Counters_size();
	AN(size);
	AZ(size % sizeof(uint64_t));
	printf("  Table size: %zu bytes\n", size);

	/* One slot of slack so we can check the surplus is untouched. */
	size_t slots = size / sizeof(uint64_t);
	uint64_t *table = malloc(size + sizeof(uint64_t));
	AN(table);
	memset(table, 0xff, size + sizeof(uint64_t));

	RUSTY_VESSEL_ServerSettings *settings =
	    RUSTY_VESSEL_ServerSettings_new();
	AN(settings);

	/* Rejections are categorical: no last_error. */
	RUSTY_VESSEL_last_error_clear();
	assert(RUSTY_VESSEL_ServerSettings_set_counter_area(settings, NULL,
	    size) == RUSTY_VESSEL_E_INVALID_ARG);
	assert(RUSTY_VESSEL_ServerSettings_set_counter_area(settings, table,
	    size - 1) == RUSTY_VESSEL_E_INVALID_ARG);
	assert(RUSTY_VESSEL_ServerSettings_set_counter_area(settings,
	    (char *)table + 4, size) == RUSTY_VESSEL_E_INVALID_ARG);
	AZ(RUSTY_VESSEL_last_error());
	printf("  Rejected NULL, short and misaligned areas: INVALID_ARG\n");

	assert(RUSTY_VESSEL_ServerSettings_set_counter_area(settings, table,
	    size) == RUSTY_VESSEL_E_OK);

	RUSTY_VESSEL_Server *server =
	    RUSTY_VESSEL_Server_new(socket_path, NULL, settings);
	AN(server);
	RUSTY_VESSEL_Server_start_accepting(server);
	RUSTY_VESSEL_ServerSettings_destroy(&settings);
	printf("  Created server on the external table\n");

	/* Attach zeroed the table and left the surplus alone. */
	for (size_t i = 0; i < slots; i++)
		AZ(table[i]);
	assert(table[slots] == UINT64_MAX);
	printf("  Table zeroed, surplus untouched\n");

	/* A bare connect is an accepted connection; hanging up without a
	 * greeting is a failed handshake. c_conn_accepted is slot 0. */
	int fd = socket(AF_UNIX, SOCK_STREAM, 0);
	assert(fd >= 0);
	struct sockaddr_un sun;
	memset(&sun, 0, sizeof sun);
	sun.sun_family = AF_UNIX;
	assert(strlen(socket_path) < sizeof sun.sun_path);
	strcpy(sun.sun_path, socket_path);
	AZ(connect(fd, (struct sockaddr *)&sun, sizeof sun));
	AZ(close(fd));

	for (int i = 0; i < 500 && table[0] == 0; i++)
		usleep(10000);
	assert(table[0] == 1);
	printf("  c_conn_accepted became 1 in the caller's table\n");

	/* A writer's truncation report lands in the slot the JSON names.
	 * Each element carries `"index":N` right before its `"name"`. */
	const char *tag = ",\"name\":\"c_records_truncated\"";
	const char *at = strstr((const char *)json, tag);
	AN(at);
	while (at > (const char *)json && *(at - 1) != ':')
		at--;
	unsigned truncated_index = 0;
	assert(sscanf(at, "%u", &truncated_index) == 1);
	AZ(truncated_index % sizeof(uint64_t));
	size_t truncated_slot = truncated_index / sizeof(uint64_t);
	assert(truncated_slot < slots);

	RUSTY_VESSEL_Log *chan = NULL;
	assert(RUSTY_VESSEL_Log_new_channel(server, 7,
	    RUSTY_VESSEL_BACKLOG_UNBOUNDED, 0, &chan) == RUSTY_VESSEL_E_OK);
	AN(chan);
	AZ(table[truncated_slot]);
	RUSTY_VESSEL_Log_note_truncated(chan);
	RUSTY_VESSEL_Log_note_truncated(chan);
	assert(table[truncated_slot] == 2);
	RUSTY_VESSEL_Log_close(&chan);
	printf("  c_records_truncated at index %u became 2\n", truncated_index);

	RUSTY_VESSEL_Server_destroy(&server);
	AZ(server);
	assert(table[0] == 1);
	free(table);

	/* NULL with length 0 reverts to a private table. */
	settings = RUSTY_VESSEL_ServerSettings_new();
	AN(settings);
	assert(RUSTY_VESSEL_ServerSettings_set_counter_area(settings, NULL, 0)
	    == RUSTY_VESSEL_E_OK);
	RUSTY_VESSEL_ServerSettings_destroy(&settings);

	AZ(rmdir(tempdir));

	printf("test_counters: PASSED\n");
	return (0);
}
