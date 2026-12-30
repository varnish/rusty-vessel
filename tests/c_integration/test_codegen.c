/*
 * Integration test for rusty-vessel-codegen output.
 *
 * Verifies that the codegen-generated header/source pair built from
 * cgtest.toml correctly registers record types when its
 * RUSTY_VESSEL_register_cgtest() entry point is called, that the generated
 * ID globals are populated to nonzero distinct values, and that the
 * per-record RUSTY_VESSEL_log_cgtest_* functions write through a
 * RUSTY_VESSEL_Log without errors. The lazy auto-register path is
 * exercised by a separate test (test_codegen_autoreg.c) since the
 * generated ID globals are file-scope and persist across calls
 * within a single test binary.
 */

#include <arpa/inet.h>
#include <netinet/in.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>
#include <rusty-vessel/rusty-vessel.h>
#include <rusty-vessel/rusty-vessel-net.h>
#include "rusty-vessel-cgtest.h"
#include "vas.h"

/* Generated enum selectors track variant declaration order; the __MAX
 * sentinel is the variant count. */
_Static_assert(RUSTY_VESSEL_ENUM_CGTEST_START_KIND_SESS == 0, "sess selector");
_Static_assert(RUSTY_VESSEL_ENUM_CGTEST_START_KIND_REQ == 1, "req selector");
_Static_assert(RUSTY_VESSEL_ENUM_CGTEST_START_KIND_BEREQ == 2,
    "bereq selector");
_Static_assert(RUSTY_VESSEL_ENUM_CGTEST_START_KIND__MAX == 3,
    "kind variant count");
_Static_assert(RUSTY_VESSEL_ENUM_CGTEST_START_SIDE_CLIENT == 0,
    "client selector");
_Static_assert(RUSTY_VESSEL_ENUM_CGTEST_START_SIDE_BACKEND == 1,
    "backend selector");
_Static_assert(RUSTY_VESSEL_ENUM_CGTEST_START_SIDE__MAX == 2,
    "side variant count");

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

	/* Before register: generated globals are still at their 0 init value. */
	AZ(RUSTY_VESSEL_ID_CGTEST_TEMPERATURE);
	AZ(RUSTY_VESSEL_ID_CGTEST_PRESSURE);

	/* Drive the generated registration entry point. */
	AZ(RUSTY_VESSEL_register_cgtest(server));
	printf("  RUSTY_VESSEL_register_cgtest returned success\n");

	/* After register: IDs populated, nonzero, distinct. */
	AN(RUSTY_VESSEL_ID_CGTEST_TEMPERATURE);
	AN(RUSTY_VESSEL_ID_CGTEST_PRESSURE);
	assert(RUSTY_VESSEL_ID_CGTEST_TEMPERATURE !=
	    RUSTY_VESSEL_ID_CGTEST_PRESSURE);
	/* An unlisted record registers like any other; the generated
	 * RUSTY_VESSEL_RecordSpec_set_unlisted call is what this exercises. */
	AN(RUSTY_VESSEL_ID_CGTEST_DEBUGONLY);
	printf("  ids: temperature=0x%llx pressure=0x%llx\n",
	    (long long)RUSTY_VESSEL_ID_CGTEST_TEMPERATURE,
	    (long long)RUSTY_VESSEL_ID_CGTEST_PRESSURE);

	/* Re-registering with identical specs is idempotent: the call
	 * succeeds, the IDs stay the same, and no error is set. */
	RUSTY_VESSEL_RecordId temp_id = RUSTY_VESSEL_ID_CGTEST_TEMPERATURE;
	RUSTY_VESSEL_RecordId press_id = RUSTY_VESSEL_ID_CGTEST_PRESSURE;
	RUSTY_VESSEL_last_error_clear();
	AZ(RUSTY_VESSEL_register_cgtest(server));
	AZ(RUSTY_VESSEL_last_error());
	assert(RUSTY_VESSEL_ID_CGTEST_TEMPERATURE == temp_id);
	assert(RUSTY_VESSEL_ID_CGTEST_PRESSURE == press_id);
	printf("  second register idempotent: ids unchanged temperature=0x%llx pressure=0x%llx\n",
	    (long long)RUSTY_VESSEL_ID_CGTEST_TEMPERATURE,
	    (long long)RUSTY_VESSEL_ID_CGTEST_PRESSURE);

	/* A spec that collides on name but differs on format must be
	 * rejected with RUSTY_VESSEL_E_ALREADY_EXISTS. The variant alone
	 * identifies the failure; last_error is not populated. */
	RUSTY_VESSEL_RecordSpec *bad =
	    RUSTY_VESSEL_RecordSpec_new(RUSTY_VESSEL_FORMAT_VERSION,
	    "temperature");
	AN(bad);
	assert(RUSTY_VESSEL_RecordSpec_set_format(bad, "%u32:other") ==
	    RUSTY_VESSEL_E_OK);
	RUSTY_VESSEL_RecordId bad_id =
	    RUSTY_VESSEL_Server_register_record_type(server, bad);
	RUSTY_VESSEL_RecordSpec_destroy(&bad);
	assert(bad_id == RUSTY_VESSEL_E_ALREADY_EXISTS);
	AZ(RUSTY_VESSEL_last_error());
	printf("  mismatching re-registration rejected: ALREADY_EXISTS\n");

	/* Emit several records through a channel to exercise the
	 * generated RUSTY_VESSEL_log_cgtest_* functions end-to-end. The IDs are
	 * already populated from the explicit register call above, so
	 * the auto-register branch is *not* taken here; we just verify
	 * the reserve/memcpy/commit path runs cleanly. */
	RUSTY_VESSEL_Log *log = NULL;
	assert(RUSTY_VESSEL_Log_new_channel(server, 1, 8, 0, &log) ==
	    RUSTY_VESSEL_E_OK);
	AN(log);
	assert(RUSTY_VESSEL_Log_register_channel(log, "cgtest", NULL) ==
	    RUSTY_VESSEL_E_OK);
	AZ(RUSTY_VESSEL_last_error());

	assert(RUSTY_VESSEL_log_cgtest_temperature(log, 25.5f, 0) ==
	    RUSTY_VESSEL_E_OK);
	assert(RUSTY_VESSEL_log_cgtest_temperature(log, -10.0f, 1) ==
	    RUSTY_VESSEL_E_OK);
	assert(RUSTY_VESSEL_log_cgtest_pressure(log, 1013.25f) ==
	    RUSTY_VESSEL_E_OK);
	/* The dotted record "http.req" is reachable as http_req in C. */
	assert(RUSTY_VESSEL_log_cgtest_http_req(log, 200) == RUSTY_VESSEL_E_OK);
	AN(RUSTY_VESSEL_ID_CGTEST_HTTP_REQ);
	AZ(RUSTY_VESSEL_last_error());

	/* Repeated emits exercise tail rollover under the depth=8 cap. */
	for (int i = 0; i < 100; i++) {
		assert(RUSTY_VESSEL_log_cgtest_temperature(log, (float)i * 0.1f,
		    (uint8_t)(i & 0xff)) == RUSTY_VESSEL_E_OK);
	}
	AZ(RUSTY_VESSEL_last_error());
	printf("  emitted 103 records via RUSTY_VESSEL_log_cgtest_*\n");

	/* --- varlen records ---------------------------------------------
	 * Exercise the new RUSTY_VESSEL_Txt-bearing emit functions:
	 *   logentry: %u32:code %s:body (mixed fixed + variable)
	 *   kv:       %s:key %s:value   (multiple variable)
	 *   reqheader: %t (sole text field with prefix/delim/value)
	 *
	 * Common-case construction goes through the RUSTY_VESSEL_Txt_from_*
	 * helpers; the validation block below keeps raw struct
	 * construction because it deliberately builds degenerate Txt
	 * values the helpers cannot produce.
	 */
	const char *msg = "hello, world";
	assert(RUSTY_VESSEL_log_cgtest_logentry(log, 42,
	    RUSTY_VESSEL_Txt_from_str(msg)) == RUSTY_VESSEL_E_OK);
	AZ(RUSTY_VESSEL_last_error());

	/* NULL means absent, and `body` is mandatory -> drop. An empty
	 * body must be passed explicitly as a coherent zero-length Txt. */
	assert(RUSTY_VESSEL_log_cgtest_logentry(log, 0,
	    RUSTY_VESSEL_Txt_from_str(NULL)) == RUSTY_VESSEL_E_INVALID_ARG);
	AZ(RUSTY_VESSEL_last_error());
	assert(RUSTY_VESSEL_log_cgtest_logentry(log, 0,
	    RUSTY_VESSEL_Txt_from_bytes("", 0)) == RUSTY_VESSEL_E_OK);
	AZ(RUSTY_VESSEL_last_error());

	/* Odd-length body exercises the zero-pad branch. from_bytes
	 * carries the length explicitly (and would also handle embedded
	 * NULs). */
	assert(RUSTY_VESSEL_log_cgtest_logentry(log, 7,
	    RUSTY_VESSEL_Txt_from_bytes("abcde", 5)) == RUSTY_VESSEL_E_OK);
	AZ(RUSTY_VESSEL_last_error());

	/* Two variable-length fields in one record. */
	assert(RUSTY_VESSEL_log_cgtest_kv(log,
	    RUSTY_VESSEL_Txt_from_str("key"),
	    RUSTY_VESSEL_Txt_from_str("value")) == RUSTY_VESSEL_E_OK);
	AZ(RUSTY_VESSEL_last_error());

	/* NULL key is absent, and `key` is mandatory -> drop. */
	assert(RUSTY_VESSEL_log_cgtest_kv(log,
	    RUSTY_VESSEL_Txt_from_str(NULL),
	    RUSTY_VESSEL_Txt_from_str("value")) == RUSTY_VESSEL_E_INVALID_ARG);
	AZ(RUSTY_VESSEL_last_error());

	/* Explicit empty key + non-empty value. */
	assert(RUSTY_VESSEL_log_cgtest_kv(log,
	    RUSTY_VESSEL_Txt_from_bytes("", 0),
	    RUSTY_VESSEL_Txt_from_str("value")) == RUSTY_VESSEL_E_OK);
	AZ(RUSTY_VESSEL_last_error());

	/* Text record: assemble a Varnishlog-style header from parts. */
	assert(RUSTY_VESSEL_log_cgtest_reqheader(log,
	    RUSTY_VESSEL_Txt_from_str("Cookie"),
	    RUSTY_VESSEL_Txt_from_str(": "),
	    RUSTY_VESSEL_Txt_from_str("session=abc; theme=dark"))
	    == RUSTY_VESSEL_E_OK);
	AZ(RUSTY_VESSEL_last_error());

	/* All-empty text record. */
	assert(RUSTY_VESSEL_log_cgtest_reqheader(log,
	    RUSTY_VESSEL_Txt_from_str(NULL),
	    RUSTY_VESSEL_Txt_from_str(NULL),
	    RUSTY_VESSEL_Txt_from_str(NULL)) == RUSTY_VESSEL_E_OK);
	AZ(RUSTY_VESSEL_last_error());

	printf("  emitted varlen records (logentry, kv, reqheader)\n");

	/* --- optional fields --------------------------------------------
	 * conn: %u32:code %u16?:status %ip?:peer %s?:detail
	 * optfixed: %u8?:a %u64?:b
	 * Optional scalars/ips pass by pointer (NULL = absent); an
	 * optional str is absent when its Txt is {NULL, NULL}.
	 */
	uint16_t status = 200;
	RUSTY_VESSEL_Ip peer;
	struct sockaddr_in sin;
	memset(&sin, 0, sizeof sin);
	sin.sin_family = AF_INET;
	sin.sin_port = htons(8080);
	sin.sin_addr.s_addr = htonl(0x7f000001); /* 127.0.0.1 */
	AZ(RUSTY_VESSEL_Ip_from_sockaddr((const struct sockaddr *)&sin, &peer));

	/* All present. */
	assert(RUSTY_VESSEL_log_cgtest_conn(log, 1, &status, &peer,
	    RUSTY_VESSEL_Txt_from_str("handshake ok")) == RUSTY_VESSEL_E_OK);
	AZ(RUSTY_VESSEL_last_error());

	/* All absent. */
	assert(RUSTY_VESSEL_log_cgtest_conn(log, 2, NULL, NULL,
	    RUSTY_VESSEL_Txt_from_str(NULL)) == RUSTY_VESSEL_E_OK);
	AZ(RUSTY_VESSEL_last_error());

	/* Mixed: status present, peer and detail absent. */
	assert(RUSTY_VESSEL_log_cgtest_conn(log, 3, &status, NULL,
	    RUSTY_VESSEL_Txt_from_str(NULL)) == RUSTY_VESSEL_E_OK);
	AZ(RUSTY_VESSEL_last_error());

	/* Present-but-empty optional str is distinct from absent. */
	assert(RUSTY_VESSEL_log_cgtest_conn(log, 4, NULL, NULL,
	    RUSTY_VESSEL_Txt_from_bytes("", 0)) == RUSTY_VESSEL_E_OK);
	AZ(RUSTY_VESSEL_last_error());

	/* Asymmetric Txt on an optional str is still invalid. */
	RUSTY_VESSEL_Txt opt_asym = { .b = msg, .e = NULL };
	assert(RUSTY_VESSEL_log_cgtest_conn(log, 5, NULL, NULL, opt_asym)
	    == RUSTY_VESSEL_E_INVALID_ARG);
	AZ(RUSTY_VESSEL_last_error());

	/* Fixed shape with only optional fields. */
	uint8_t opt_a = 7;
	uint64_t opt_b = 0x0123456789abcdefULL;
	assert(RUSTY_VESSEL_log_cgtest_optfixed(log, &opt_a, &opt_b) ==
	    RUSTY_VESSEL_E_OK);
	assert(RUSTY_VESSEL_log_cgtest_optfixed(log, NULL, &opt_b) ==
	    RUSTY_VESSEL_E_OK);
	assert(RUSTY_VESSEL_log_cgtest_optfixed(log, NULL, NULL) ==
	    RUSTY_VESSEL_E_OK);
	AZ(RUSTY_VESSEL_last_error());

	printf("  emitted optional-field records (conn, optfixed)\n");

	/* start: enum field passed by named selector, not a magic index.
	 * The mandatory enum takes the selector directly; the optional one
	 * takes its address (NULL = absent). */
	uint8_t side_backend = RUSTY_VESSEL_ENUM_CGTEST_START_SIDE_BACKEND;
	assert(RUSTY_VESSEL_log_cgtest_start(log, 10,
	    RUSTY_VESSEL_ENUM_CGTEST_START_KIND_SESS, NULL) ==
	    RUSTY_VESSEL_E_OK);
	assert(RUSTY_VESSEL_log_cgtest_start(log, 11,
	    RUSTY_VESSEL_ENUM_CGTEST_START_KIND_BEREQ, &side_backend) ==
	    RUSTY_VESSEL_E_OK);
	AZ(RUSTY_VESSEL_last_error());

	printf("  emitted enum record (start) via variant selectors\n");

	/* The enum string accessors are emitted in binary mode too: `side`
	 * carries display text distinct from its identifier; `kind` declares
	 * none, so its text and identifier coincide. Out-of-range -> NULL. */
	assert(strcmp(RUSTY_VESSEL_enum_cgtest_start_side_str(
	    RUSTY_VESSEL_ENUM_CGTEST_START_SIDE_CLIENT), "client-side") == 0);
	assert(strcmp(RUSTY_VESSEL_enum_cgtest_start_side_ident(
	    RUSTY_VESSEL_ENUM_CGTEST_START_SIDE_CLIENT), "Client") == 0);
	assert(strcmp(RUSTY_VESSEL_enum_cgtest_start_kind_str(
	    RUSTY_VESSEL_ENUM_CGTEST_START_KIND_REQ), "req") == 0);
	assert(strcmp(RUSTY_VESSEL_enum_cgtest_start_kind_ident(
	    RUSTY_VESSEL_ENUM_CGTEST_START_KIND_REQ), "req") == 0);
	assert(RUSTY_VESSEL_enum_cgtest_start_side_str(
	    RUSTY_VESSEL_ENUM_CGTEST_START_SIDE__MAX) == NULL);
	printf("  enum string accessors map value to text/identifier\n");

	/* --- Txt validation paths (record must be dropped with
	 * RUSTY_VESSEL_E_INVALID_ARG) -----------------------------------------
	 * The emit functions promise to never set last_error on bad Txt
	 * input; they return RUSTY_VESSEL_E_INVALID_ARG without writing.
	 * Verify both halves of that contract.
	 *
	 * These tests use raw struct construction precisely because the
	 * RUSTY_VESSEL_Txt_from_* helpers cannot produce degenerate Txts:
	 * from_str/from_bytes always return either a coherent (b, e)
	 * pair with e >= b, or the canonical {NULL, NULL} for a NULL
	 * input. Exercising the rejection paths requires hand-built
	 * Txt values.
	 */
	RUSTY_VESSEL_last_error_clear();

	/* b != NULL with e == NULL is asymmetric -> drop. */
	RUSTY_VESSEL_Txt asym = { .b = msg, .e = NULL };
	assert(RUSTY_VESSEL_log_cgtest_logentry(log, 1, asym) ==
	    RUSTY_VESSEL_E_INVALID_ARG);
	AZ(RUSTY_VESSEL_last_error());

	/* e < b -> drop. */
	RUSTY_VESSEL_Txt backwards = { .b = msg + 4, .e = msg };
	assert(RUSTY_VESSEL_log_cgtest_logentry(log, 2, backwards)
	    == RUSTY_VESSEL_E_INVALID_ARG);
	AZ(RUSTY_VESSEL_last_error());

	/* str over UINT16_MAX bytes -> drop. We don't need a real
	 * 65537-byte buffer to test this: a fake pointer pair with the
	 * right delta is rejected purely on the (e - b) length check
	 * before any bytes get read. */
	RUSTY_VESSEL_Txt oversized;
	oversized.b = msg;
	oversized.e = msg + 65537; /* 65537 > UINT16_MAX */
	assert(RUSTY_VESSEL_log_cgtest_logentry(log, 3, oversized)
	    == RUSTY_VESSEL_E_INVALID_ARG);
	AZ(RUSTY_VESSEL_last_error());

	/* For text: prefix over 255 bytes -> drop (u8 storage cap). */
	RUSTY_VESSEL_Txt overlong_prefix;
	overlong_prefix.b = msg;
	overlong_prefix.e = msg + 256;
	assert(RUSTY_VESSEL_log_cgtest_reqheader(log, overlong_prefix,
	    RUSTY_VESSEL_Txt_from_str(": "),
	    RUSTY_VESSEL_Txt_from_str("v")) == RUSTY_VESSEL_E_INVALID_ARG);
	AZ(RUSTY_VESSEL_last_error());

	printf("  invalid Txt inputs return INVALID_ARG (no last_error)\n");

	/* --- module-to-server marriage ---------------------------------
	 * The codegen module bound to `server` on first register. A second
	 * server attempting to register or emit must fail; the bound
	 * server must keep working unaffected.
	 */
	char socket_path_b[1024];
	assert(snprintf(socket_path_b, sizeof socket_path_b, "%s/listen-b",
	    tempdir) < (int)sizeof socket_path_b);
	RUSTY_VESSEL_Server *server_b =
	    RUSTY_VESSEL_Server_new(socket_path_b, NULL, NULL);
	AN(server_b);
	assert(RUSTY_VESSEL_Server_get_id(server) !=
	    RUSTY_VESSEL_Server_get_id(server_b));

	/* (1) Explicit cross-server register: rejected, slots untouched. */
	RUSTY_VESSEL_last_error_clear();
	int rc = RUSTY_VESSEL_register_cgtest(server_b);
	assert(rc != RUSTY_VESSEL_E_OK);
	assert(RUSTY_VESSEL_ID_CGTEST_TEMPERATURE == temp_id);
	assert(RUSTY_VESSEL_ID_CGTEST_PRESSURE == press_id);
	printf("  cross-server register rejected, slots unchanged\n");

	/* (2) Cross-server emit via cached slot: caught at FFI level by
	 * RUSTY_VESSEL_Log_reserve. The codegen-emitted log body propagates
	 * the reserve error directly, so RUSTY_VESSEL_E_WRONG_INSTANCE bubbles
	 * up as the log-call return code; last_error is not populated. */
	RUSTY_VESSEL_Log *log_b = NULL;
	assert(RUSTY_VESSEL_Log_new_channel(server_b, 99,
	    RUSTY_VESSEL_BACKLOG_UNBOUNDED, 0, &log_b) == RUSTY_VESSEL_E_OK);
	AN(log_b);
	int emit_rc = RUSTY_VESSEL_log_cgtest_temperature(log_b, 25.0f, 0);
	assert(emit_rc == RUSTY_VESSEL_E_WRONG_INSTANCE);
	AZ(RUSTY_VESSEL_last_error());
	printf("  cross-instance emit rejected via cached slot: WRONG_INSTANCE\n");
	RUSTY_VESSEL_Log_close(&log_b);
	AZ(log_b);

	/* (3) Bound server can still register idempotently after the
	 * failed cross-server attempts. */
	AZ(RUSTY_VESSEL_register_cgtest(server));
	AZ(RUSTY_VESSEL_last_error());
	assert(RUSTY_VESSEL_ID_CGTEST_TEMPERATURE == temp_id);
	assert(RUSTY_VESSEL_ID_CGTEST_PRESSURE == press_id);
	printf("  bound server still idempotent after cross-server attempts\n");

	/* --- module unbind ---------------------------------------------
	 * RUSTY_VESSEL_unbind_cgtest() releases the marriage and clears the
	 * cached slots so the module can be re-used against a different
	 * server. The contract is "no concurrent register/emit"; here
	 * we destroy the channel tied to the original server first so
	 * the precondition is unambiguous.
	 */
	RUSTY_VESSEL_Log_close(&log);
	AZ(log);

	RUSTY_VESSEL_unbind_cgtest();
	AZ(RUSTY_VESSEL_ID_CGTEST_TEMPERATURE);
	AZ(RUSTY_VESSEL_ID_CGTEST_PRESSURE);
	printf("  unbind cleared all cached slots\n");

	/* Re-register against server_b now succeeds and slots are
	 * repopulated with server_b's identity in the high bits. */
	AZ(RUSTY_VESSEL_register_cgtest(server_b));
	AN(RUSTY_VESSEL_ID_CGTEST_TEMPERATURE);
	AN(RUSTY_VESSEL_ID_CGTEST_PRESSURE);
	uint32_t sid_b = RUSTY_VESSEL_Server_get_id(server_b);
	assert((uint32_t)(RUSTY_VESSEL_ID_CGTEST_TEMPERATURE >> 16) == sid_b);
	assert((uint32_t)(RUSTY_VESSEL_ID_CGTEST_PRESSURE >> 16) == sid_b);
	printf("  re-bind against server_b succeeded; slots carry sid_b\n");

	RUSTY_VESSEL_Server_destroy(&server_b);
	AZ(server_b);

	RUSTY_VESSEL_Server_destroy(&server);
	AZ(server);
	AZ(rmdir(tempdir));

	printf("test_codegen: PASSED\n");
	return (0);
}
