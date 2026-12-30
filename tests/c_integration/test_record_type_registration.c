/*
 * Record-type registration C integration test for Rusty Vessel.
 *
 * Exercises the RUSTY_VESSEL_RecordSpec builder, version-mismatch
 * detection at RUSTY_VESSEL_RecordSpec_new, and the
 * RUSTY_VESSEL_Server_register_record_type happy and failure paths.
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

	RUSTY_VESSEL_Server *server =
	    RUSTY_VESSEL_Server_new(socket_path, NULL, NULL);
	AN(server);
	printf("  Created server\n");

	/* Happy path: full builder usage and successful registration. */
	RUSTY_VESSEL_RecordSpec *spec =
	    RUSTY_VESSEL_RecordSpec_new(RUSTY_VESSEL_FORMAT_VERSION,
	    "temperature");
	AN(spec);
	assert(RUSTY_VESSEL_RecordSpec_set_format(spec,
	    "%f32:value %u8:unit %s:msg") == RUSTY_VESSEL_E_OK);
	assert(RUSTY_VESSEL_RecordSpec_set_display(spec, "{value:.1}C") ==
	    RUSTY_VESSEL_E_OK);
	assert(RUSTY_VESSEL_RecordSpec_set_doc(spec, "Sensor reading") ==
	    RUSTY_VESSEL_E_OK);
	RUSTY_VESSEL_RecordSpec_set_once(spec, false);
	assert(RUSTY_VESSEL_RecordSpec_add_field_doc(spec, "value",
	    "Reading in degrees Celsius") == RUSTY_VESSEL_E_OK);

	RUSTY_VESSEL_RecordId id =
	    RUSTY_VESSEL_Server_register_record_type(server, spec);
	assert(id > 0);
	printf("  Registered \"temperature\" with id=0x%llx\n", (long long)id);

	RUSTY_VESSEL_RecordSpec_destroy(&spec);
	AZ(spec);
	printf("  Destroyed spec after registration\n");

	/* Version-mismatch path: _new returns NULL, last_error populated. */
	RUSTY_VESSEL_last_error_clear();
	RUSTY_VESSEL_RecordSpec *bad =
	    RUSTY_VESSEL_RecordSpec_new(RUSTY_VESSEL_FORMAT_VERSION + 1,
	    "future");
	AZ(bad);
	const char *err = RUSTY_VESSEL_last_error();
	AN(err);
	AN(strstr(err, "format version mismatch") != NULL);
	printf("  Rejected wrong-version spec: %s\n", err);
	RUSTY_VESSEL_last_error_clear();

	/* NULL name path: _new returns NULL with last_error. */
	bad = RUSTY_VESSEL_RecordSpec_new(RUSTY_VESSEL_FORMAT_VERSION, NULL);
	AZ(bad);
	AN(RUSTY_VESSEL_last_error());
	RUSTY_VESSEL_last_error_clear();

	/* Non-UTF-8 setter path: returns InvalidArg, no last_error
	 * (caller-bug path on an Error-returning function). */
	spec =
	    RUSTY_VESSEL_RecordSpec_new(RUSTY_VESSEL_FORMAT_VERSION, "second");
	AN(spec);
	const char bad_utf8[] = { (char)0xff, (char)0xfe, 0 };
	assert(RUSTY_VESSEL_RecordSpec_set_format(spec, bad_utf8)
	    == RUSTY_VESSEL_E_INVALID_ARG);
	AZ(RUSTY_VESSEL_last_error());
	printf("  Rejected non-UTF-8 format: INVALID_ARG\n");

	/* The spec is still usable after a failed setter; registration
	 * proceeds with the unset format. */
	id = RUSTY_VESSEL_Server_register_record_type(server, spec);
	assert(id > 0);
	printf("  Registered \"second\" (no format) with id=0x%llx\n", (long long)id);
	RUSTY_VESSEL_RecordSpec_destroy(&spec);

	/* Duplicate name with different contract: register returns
	 * RUSTY_VESSEL_E_ALREADY_EXISTS, no last_error (variant alone
	 * identifies the failure). */
	spec = RUSTY_VESSEL_RecordSpec_new(RUSTY_VESSEL_FORMAT_VERSION,
	    "temperature");
	AN(spec);
	RUSTY_VESSEL_RecordId dup =
	    RUSTY_VESSEL_Server_register_record_type(server, spec);
	assert(dup == RUSTY_VESSEL_E_ALREADY_EXISTS);
	AZ(RUSTY_VESSEL_last_error());
	printf("  Rejected duplicate-name registration: ALREADY_EXISTS\n");
	RUSTY_VESSEL_RecordSpec_destroy(&spec);

	RUSTY_VESSEL_Server_destroy(&server);
	AZ(server);
	AZ(rmdir(tempdir));

	printf("test_record_type_registration: PASSED\n");
	return (0);
}
