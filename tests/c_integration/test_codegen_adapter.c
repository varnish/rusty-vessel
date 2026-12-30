/*
 * Integration test for the --log-include override path of
 * rusty-vessel-codegen.
 *
 * The cgadapter module is generated from cgtest.toml with
 * `--log-include cgadapter_log.h`, so its emit functions take the
 * consumer's `struct my_log *` (via the RUSTY_VESSEL_LOGARG macro) and
 * convert it to a runtime RUSTY_VESSEL_Log * with the consumer-defined
 * RUSTY_VESSEL_LOG_HANDLE accessor. This proves the override output compiles
 * against a consumer type, that a present handle writes the record, that
 * a handle resolving to NULL is dropped with RUSTY_VESSEL_E_INVALID_ARG
 * without touching the log, and that a record masked off through
 * RUSTY_VESSEL_LOG_ENABLED is dropped as a successful no-op before the
 * critical-section hooks.
 */

#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <rusty-vessel/rusty-vessel.h>
#include "rusty-vessel-cgadapter.h"
#include "vas.h"

/* Backing for the fixture header's enable gate and counting hooks. */
unsigned cga_log_mask;
unsigned cga_hook_enters;
unsigned cga_hook_leaves;

/* Name and doc lookups built from the per-source record table. The
 * fixture's enum comes from the union table, so a full pair of entries
 * for every tag proves the two tables span the same records. The name
 * column is the table's string argument, not a stringized token, so a
 * dotted record reads back as registered. */
static const char *cga_tag_name[] = {
#define RUSTY_VESSEL_RECORD(sym, SYM, name, doc) [CGA_TAG_##sym] = name,
#include "rusty-vessel-cgadapter-tbl-cgtest.h"
};
static const char *cga_tag_doc[] = {
#define RUSTY_VESSEL_RECORD(sym, SYM, name, doc) [CGA_TAG_##sym] = doc,
#include "rusty-vessel-cgadapter-tbl-cgtest.h"
};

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

	RUSTY_VESSEL_Log *log = NULL;
	assert(RUSTY_VESSEL_Log_new_channel(server, 1, 8, 0, &log) ==
	    RUSTY_VESSEL_E_OK);
	AN(log);
	assert(RUSTY_VESSEL_Log_register_channel(log, "cgadapter", NULL) ==
	    RUSTY_VESSEL_E_OK);

	AZ(RUSTY_VESSEL_register_cgadapter(server));
	printf("  registered cgadapter module via consumer arg type\n");

	/* Present handle: the accessor yields the runtime log, so the
	 * record is written through the consumer's wrapper type. Exercise
	 * a fixed, a varlen, and an enum record. */
	struct my_log live = { .handle = log };
	assert(RUSTY_VESSEL_log_cgadapter_temperature(&live, 25.5f, 0) ==
	    RUSTY_VESSEL_E_OK);
	assert(RUSTY_VESSEL_log_cgadapter_logentry(&live, 42,
	    RUSTY_VESSEL_Txt_from_str("hello")) == RUSTY_VESSEL_E_OK);
	uint8_t side_client = RUSTY_VESSEL_ENUM_CGADAPTER_START_SIDE_CLIENT;
	assert(RUSTY_VESSEL_log_cgadapter_start(&live, 10,
	    RUSTY_VESSEL_ENUM_CGADAPTER_START_KIND_SESS,
	    &side_client) == RUSTY_VESSEL_E_OK);
	printf("  present handle: records written\n");
	assert(cga_hook_enters == 3);
	assert(cga_hook_leaves == 3);

	/* Record tables: every tag has a name and a doc row, and the name
	 * column round-trips through the stringized token. */
	for (int i = 0; i < CGA_TAG_COUNT; i++) {
		AN(cga_tag_name[i]);
		AN(cga_tag_doc[i]);
	}
	assert(strcmp(cga_tag_name[CGA_TAG_temperature], "temperature") == 0);
	assert(strcmp(cga_tag_doc[CGA_TAG_temperature], "Temperature reading") == 0);
	/* A dotted record: the symbol column pastes as http_req while the
	 * name column carries the dotted registry name. */
	assert(strcmp(cga_tag_name[CGA_TAG_http_req], "http.req") == 0);
	printf("  record tables: union enum + per-source name/doc rows agree\n");

	/* The dotted record logs and gates through its symbol fragment. */
	assert(RUSTY_VESSEL_log_cgadapter_http_req(&live, 200) ==
	    RUSTY_VESSEL_E_OK);
	assert(cga_hook_enters == 4);
	cga_log_mask = CGA_BIT_HTTP_REQ;
	assert(RUSTY_VESSEL_log_cgadapter_http_req(&live, 404) ==
	    RUSTY_VESSEL_E_OK);
	assert(cga_hook_enters == 4);
	cga_log_mask = 0;
	printf("  dotted record: written and masked via http_req symbol\n");

	/* Masked record: the enable gate drops it as a successful no-op
	 * without entering the hook, while unmasked records still write. */
	cga_log_mask = CGA_BIT_TEMPERATURE;
	assert(RUSTY_VESSEL_log_cgadapter_temperature(&live, 30.0f, 0) ==
	    RUSTY_VESSEL_E_OK);
	assert(cga_hook_enters == 4);
	assert(RUSTY_VESSEL_log_cgadapter_logentry(&live, 7,
	    RUSTY_VESSEL_Txt_from_str("pass")) == RUSTY_VESSEL_E_OK);
	assert(cga_hook_enters == 5);
	cga_log_mask = 0;
	assert(RUSTY_VESSEL_log_cgadapter_temperature(&live, 30.0f, 0) ==
	    RUSTY_VESSEL_E_OK);
	assert(cga_hook_enters == 6);
	assert(cga_hook_leaves == 6);
	printf("  masked record: dropped as no-op before the hook\n");

	/* Dormant handle: accessor yields NULL, so the emit function drops
	 * the record and reports INVALID_ARG without reserving anything. */
	struct my_log dormant = { .handle = NULL };
	assert(RUSTY_VESSEL_log_cgadapter_temperature(&dormant, 1.0f, 0)
	    == RUSTY_VESSEL_E_INVALID_ARG);
	assert(RUSTY_VESSEL_log_cgadapter_logentry(&dormant, 1,
	    RUSTY_VESSEL_Txt_from_str("x")) == RUSTY_VESSEL_E_INVALID_ARG);

	/* NULL arg: the accessor's own NULL guard yields NULL -> same drop. */
	assert(RUSTY_VESSEL_log_cgadapter_temperature(NULL, 1.0f, 0)
	    == RUSTY_VESSEL_E_INVALID_ARG);

	/* The gate sits after the handle check, so a masked record on a
	 * dormant handle still reports the bad handle. */
	cga_log_mask = CGA_BIT_TEMPERATURE;
	assert(RUSTY_VESSEL_log_cgadapter_temperature(&dormant, 1.0f, 0)
	    == RUSTY_VESSEL_E_INVALID_ARG);
	cga_log_mask = 0;
	printf("  dormant/NULL handle: dropped with INVALID_ARG\n");

	printf("test_codegen_adapter: PASSED\n");
	return 0;
}
