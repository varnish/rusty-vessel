/*
 * Behavioral test for rusty-vessel-codegen --legacy output.
 *
 * The generated cglegacy module (built from cglegacy.toml) forwards
 * to the RUSTY_VESSEL_LEGACY_LOG macro from the rusty-vessel-legacy.h
 * test shim, which capture the rendered text into legacy_out.
 * This test drives every presence combination of the optional-field
 * records and asserts the exact rendered output: values appear in
 * declaration order, present fields join with single spaces, and an
 * absent field contributes zero characters including its separator.
 * The handle arguments are never dereferenced by the shim, so no
 * server or channel setup is needed.
 */

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

char legacy_out[1024];
int legacy_tag;

#include "rusty-vessel-cglegacy.h"
#include "vas.h"

/* The generated selectors track the variant declaration order and the
 * __MAX sentinel is the variant count. */
_Static_assert(RUSTY_VESSEL_ENUM_CGLEGACY_EV_KIND_SESS == 0, "sess selector");
_Static_assert(RUSTY_VESSEL_ENUM_CGLEGACY_EV_KIND_REQ == 1, "req selector");
_Static_assert(RUSTY_VESSEL_ENUM_CGLEGACY_EV_KIND__MAX == 2,
    "kind variant count");
/* Selectors track the identifier even when the display text differs. */
_Static_assert(RUSTY_VESSEL_ENUM_CGLEGACY_ROUTE_DIR_INBOUND == 0,
    "inbound selector");
_Static_assert(RUSTY_VESSEL_ENUM_CGLEGACY_ROUTE_DIR_OUTBOUND == 1,
    "outbound selector");

#define CHECK(call, tag, want)						\
	do {								\
		memset(legacy_out, 0xff, sizeof legacy_out);		\
		legacy_tag = -1;					\
		assert((call) == RUSTY_VESSEL_E_OK);			\
		assert(legacy_tag == (tag));				\
		if (strcmp(legacy_out, (want)) != 0) {			\
			fprintf(stderr, "%s:%d: got \"%s\" want \"%s\"\n", \
			    __FILE__, __LINE__, legacy_out, (want));	\
			abort();					\
		}							\
	} while (0)

int main(void) {
	const RUSTY_VESSEL_Txt absent = RUSTY_VESSEL_Txt_from_str(NULL);
	uint16_t status = 200;
	/* Use the generated selector constants instead of magic indices;
	 * the values must match declaration order in cglegacy.toml. */
	uint8_t kind_req = RUSTY_VESSEL_ENUM_CGLEGACY_EV_KIND_REQ;
	uint8_t kind_bad = RUSTY_VESSEL_ENUM_CGLEGACY_EV_KIND__MAX + 7;
	uint16_t a = 5;
	double b = 1.5;
	/* The shim never dereferences the handle, but the generated wrappers
	 * now reject a NULL one, so pass a non-NULL sentinel. */
	int dummy;
	RUSTY_VESSEL_Log *h = (RUSTY_VESSEL_Log *)&dummy;

	/* ev: %u32:code %u16?:status %enum(sess,req)?:kind %s?:detail.
	 * All eight presence combinations. */
	CHECK(RUSTY_VESSEL_log_cglegacy_ev(h, 7, NULL, NULL, absent),
	    SLT_ev, "7");
	CHECK(RUSTY_VESSEL_log_cglegacy_ev(h, 7, &status, NULL, absent),
	    SLT_ev, "7 200");
	CHECK(RUSTY_VESSEL_log_cglegacy_ev(h, 7, NULL, &kind_req, absent),
	    SLT_ev, "7 req");
	CHECK(RUSTY_VESSEL_log_cglegacy_ev(h, 7, &status, &kind_req, absent),
	    SLT_ev, "7 200 req");
	CHECK(RUSTY_VESSEL_log_cglegacy_ev(h, 7, NULL, NULL,
	    RUSTY_VESSEL_Txt_from_str("ok")),
	    SLT_ev, "7 ok");
	CHECK(RUSTY_VESSEL_log_cglegacy_ev(h, 7, &status, NULL,
	    RUSTY_VESSEL_Txt_from_str("ok")),
	    SLT_ev, "7 200 ok");
	CHECK(RUSTY_VESSEL_log_cglegacy_ev(h, 7, NULL, &kind_req,
	    RUSTY_VESSEL_Txt_from_str("ok")),
	    SLT_ev, "7 req ok");
	CHECK(RUSTY_VESSEL_log_cglegacy_ev(h, 7, &status, &kind_req,
	    RUSTY_VESSEL_Txt_from_str("ok")),
	    SLT_ev, "7 200 req ok");
	printf("  ev: all 8 presence combinations render correctly\n");

	/* Out-of-range enum value renders the "?" fallback. */
	CHECK(RUSTY_VESSEL_log_cglegacy_ev(h, 7, NULL, &kind_bad, absent),
	    SLT_ev, "7 ?");

	/* Present-but-empty str is distinct from absent: it still
	 * claims its separator. */
	CHECK(RUSTY_VESSEL_log_cglegacy_ev(h, 7, NULL, NULL,
	    RUSTY_VESSEL_Txt_from_str("")),
	    SLT_ev, "7 ");

	printf("  ev: enum fallback, empty-vs-absent str\n");

	/* optonly: %u16?:a %f64?:b - the all-absent combination
	 * renders as the empty string. */
	CHECK(RUSTY_VESSEL_log_cglegacy_optonly(h, NULL, NULL),
	    SLT_optonly, "");
	CHECK(RUSTY_VESSEL_log_cglegacy_optonly(h, &a, NULL), SLT_optonly, "5");
	CHECK(RUSTY_VESSEL_log_cglegacy_optonly(h, NULL, &b),
	    SLT_optonly, "1.500000");
	CHECK(RUSTY_VESSEL_log_cglegacy_optonly(h, &a, &b),
	    SLT_optonly, "5 1.500000");
	printf("  optonly: all 4 combinations incl. empty rendering\n");

	/* plain: all-mandatory single-return body. */
	CHECK(RUSTY_VESSEL_log_cglegacy_plain(h, 42,
	    RUSTY_VESSEL_Txt_from_str("hello")), SLT_plain, "42 hello");

	/* http.req: a dotted record logs through the http_req symbol and
	 * lands on the SLT_http_req enumerator. */
	CHECK(RUSTY_VESSEL_log_cglegacy_http_req(h, 200), SLT_http_req, "200");

	/* temp: a per-field default precision renders the float as %.2f. */
	CHECK(RUSTY_VESSEL_log_cglegacy_temp(h, 3.14159f), SLT_temp, "3.14");

	/* kv: custom display "k={key} v={val}" with val optional. Unlike the
	 * default layout, the literal " v=" is kept when val is absent (no
	 * separator elision), matching the runtime renderer. */
	CHECK(RUSTY_VESSEL_log_cglegacy_kv(h, 42, &a), SLT_kv, "k=42 v=5");
	CHECK(RUSTY_VESSEL_log_cglegacy_kv(h, 42, NULL), SLT_kv, "k=42 v=");
	printf("  custom display keeps literals around absent optionals\n");

	/* via: a conditional group takes its literal " via " with it when
	 * proxy is absent, and the {!proxy: ...} group supplies the other
	 * branch. Both are resolved per presence combination at codegen
	 * time, so the emitted C tests nothing itself. */
	CHECK(RUSTY_VESSEL_log_cglegacy_via(h,
	    RUSTY_VESSEL_Txt_from_str("example.com"),
	    RUSTY_VESSEL_Txt_from_str("proxy.example.com")),
	    SLT_via, "example.com via proxy.example.com");
	CHECK(RUSTY_VESSEL_log_cglegacy_via(h,
	    RUSTY_VESSEL_Txt_from_str("example.com"), absent),
	    SLT_via, "example.com (direct)");
	printf("  conditional groups elide their own literals\n");

	/* conn: ip fields rendered via the consumer RUSTY_VESSEL_LEGACY_IP
	 * macro. IPv4-mapped addresses render as plain IPv4; the optional dst
	 * uses the pointer accessor and drops (with its separator) when
	 * absent. */
	RUSTY_VESSEL_Ip src =
	    {{0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 10, 0, 0, 1}};
	RUSTY_VESSEL_Ip dst =
	    {{0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 10, 0, 0, 2}};
	RUSTY_VESSEL_Ip v6 =
	    {{0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1}};
	CHECK(RUSTY_VESSEL_log_cglegacy_conn(h, src, NULL),
	    SLT_conn, "10.0.0.1");
	CHECK(RUSTY_VESSEL_log_cglegacy_conn(h, src, &dst),
	    SLT_conn, "10.0.0.1 10.0.0.2");
	CHECK(RUSTY_VESSEL_log_cglegacy_conn(h, v6, NULL),
	    SLT_conn, "2001:db8::1");
	printf("  ip fields render via the consumer shim macro\n");

	/* reqline: text record concatenates the three slices. */
	CHECK(RUSTY_VESSEL_log_cglegacy_reqline(h,
	    RUSTY_VESSEL_Txt_from_str("Host"),
	    RUSTY_VESSEL_Txt_from_str(": "),
	    RUSTY_VESSEL_Txt_from_str("example.com")),
	    SLT_reqline, "Host: example.com");

	/* bare: field-less record logs an empty payload. */
	CHECK(RUSTY_VESSEL_log_cglegacy_bare(h), SLT_bare, "");
	printf("  plain, reqline, bare render correctly\n");

	/* hdr: the prefix field's ':' belongs to the separator, so it
	 * appears only when a following field is rendered - an absent
	 * optional takes the colon away with it. */
	CHECK(RUSTY_VESSEL_log_cglegacy_hdr(h,
	    RUSTY_VESSEL_Txt_from_str("Host"),
	    RUSTY_VESSEL_Txt_from_str("example.com")),
	    SLT_hdr, "Host: example.com");
	CHECK(RUSTY_VESSEL_log_cglegacy_hdr(h,
	    RUSTY_VESSEL_Txt_from_str("Host"), absent), SLT_hdr, "Host");
	printf("  prefix field renders its colon only before a present field\n");

	/* leg: an enum prefix field renders its display text, then the
	 * colon - the separator rule is type-agnostic. */
	CHECK(RUSTY_VESSEL_log_cglegacy_leg(h,
	    RUSTY_VESSEL_ENUM_CGLEGACY_LEG_DIR_INBOUND,
	    RUSTY_VESSEL_Txt_from_str("/api")), SLT_leg, "in: /api");
	CHECK(RUSTY_VESSEL_log_cglegacy_leg(h,
	    RUSTY_VESSEL_ENUM_CGLEGACY_LEG_DIR_OUTBOUND,
	    RUSTY_VESSEL_Txt_from_str("/api")), SLT_leg, "out: /api");
	printf("  enum prefix field renders variant text before its colon\n");

	/* route: the enum's display text ("in"/"out") is rendered, while the
	 * generated selector constant tracks the identifier (Inbound -> 0). */
	CHECK(RUSTY_VESSEL_log_cglegacy_route(h,
	    RUSTY_VESSEL_ENUM_CGLEGACY_ROUTE_DIR_INBOUND), SLT_route, "in");
	CHECK(RUSTY_VESSEL_log_cglegacy_route(h,
	    RUSTY_VESSEL_ENUM_CGLEGACY_ROUTE_DIR_OUTBOUND), SLT_route, "out");
	printf("  enum variant display text renders distinct from identifier\n");

	/* error: one enum field rendered twice via the "({kind:i}) {kind}"
	 * display - the queryable identifier in parens, then its expanded
	 * text. The `i` specifier indexes the idents table, the bare
	 * reference the display-text table, both off the same stored value. */
	CHECK(RUSTY_VESSEL_log_cglegacy_error(h,
	    RUSTY_VESSEL_ENUM_CGLEGACY_ERROR_KIND_EOF),
	    SLT_error, "(EOF) Reached end-of-file");
	CHECK(RUSTY_VESSEL_log_cglegacy_error(h,
	    RUSTY_VESSEL_ENUM_CGLEGACY_ERROR_KIND_RESET),
	    SLT_error, "(Reset) Connection reset");
	printf("  same enum field renders as both identifier and text\n");

	/* gz: variant texts differing only in letter case. The display table
	 * is indexed by discriminant, so no case folding can reach it - "U"
	 * for a decompression whose output is kept stays distinct from "u"
	 * for one whose output is discarded. */
	CHECK(RUSTY_VESSEL_log_cglegacy_gz(h,
	    RUSTY_VESSEL_ENUM_CGLEGACY_GZ_OPERATION_GZIP), SLT_gz, "G");
	CHECK(RUSTY_VESSEL_log_cglegacy_gz(h,
	    RUSTY_VESSEL_ENUM_CGLEGACY_GZ_OPERATION_GUNZIP), SLT_gz, "U");
	CHECK(RUSTY_VESSEL_log_cglegacy_gz(h,
	    RUSTY_VESSEL_ENUM_CGLEGACY_GZ_OPERATION_TEST_GUNZIP), SLT_gz, "u");
	printf("  variant texts differing only in case render distinctly\n");

	/* blob, traw: a byte payload's produce-time form does not depend on
	 * its display specifier, so `x` and `a` build and put the bytes in
	 * the buffer - how they are shown is the reading library's business,
	 * decided from the tag's binary flag. */
	CHECK(RUSTY_VESSEL_log_cglegacy_blob(h,
	    RUSTY_VESSEL_Txt_from_str("AB")), SLT_blob, "AB");
	CHECK(RUSTY_VESSEL_log_cglegacy_traw(h,
	    RUSTY_VESSEL_Txt_from_str("Host"),
	    RUSTY_VESSEL_Txt_from_str(": "),
	    RUSTY_VESSEL_Txt_from_str("example.com")),
	    SLT_traw, "Host: example.com");
	printf("  byte-payload specifiers build and emit the bytes\n");

	/* A text record's formatted sibling hands the prefix, delimiter and
	 * the caller's format to the consumer's RUSTY_VESSEL_LEGACY_LOG_VFMT,
	 * which owns the buffer the value is rendered into. */
	CHECK(RUSTY_VESSEL_log_cglegacy_traw_fmt_ts(h, NULL,
	    RUSTY_VESSEL_Txt_from_str("Host"),
	    RUSTY_VESSEL_Txt_from_str(": "),
	    "%s:%d", "example.com", 8080),
	    SLT_traw, "Host: example.com:8080");
	printf("  formatted text payload routes through LEGACY_LOG_VFMT\n");

	/* The splitting sibling writes the text whole: the separator is
	 * ignored, and the prefix and delimiter are empty. */
	CHECK(RUSTY_VESSEL_log_cglegacy_traw_fmt_split_ts(h, NULL, ':',
	    "%s: %s:%d", "Host", "example.com", 8080),
	    SLT_traw, "Host: example.com:8080");
	printf("  split text payload routes through LEGACY_LOG_VFMT whole\n");

	/* A text record's strands sibling hands the parts over
	 * unconcatenated, with NULL parts contributing nothing. */
	static const char *const parts[] = {"example.com", NULL, ":", "8080"};
	CHECK(RUSTY_VESSEL_log_cglegacy_traw_strands_ts(h, NULL,
	    RUSTY_VESSEL_Txt_from_str("Host"),
	    RUSTY_VESSEL_Txt_from_str(": "),
	    parts, 4),
	    SLT_traw, "Host: example.com:8080");
	CHECK(RUSTY_VESSEL_log_cglegacy_traw_strands_ts(h, NULL,
	    RUSTY_VESSEL_Txt_from_str("Host"),
	    RUSTY_VESSEL_Txt_from_str(": "),
	    NULL, 0),
	    SLT_traw, "Host: ");
	/* A malformed array is refused before the consumer's primitive
	 * ever sees it, on this arm as on the binary one. */
	assert(RUSTY_VESSEL_log_cglegacy_traw_strands_ts(h, NULL,
	    RUSTY_VESSEL_Txt_from_str("Host"), RUSTY_VESSEL_Txt_from_str(": "),
	    NULL, 3)
	    == RUSTY_VESSEL_E_INVALID_ARG);
	printf("  strands text payload routes through LEGACY_LOG_STRANDS\n");

	/* The splitting strands sibling writes the text whole: the
	 * separator is ignored, and the prefix and delimiter are empty. */
	static const char *const split_parts[] =
	    {"Host", ": ", "example.com", NULL, ":8080"};
	CHECK(RUSTY_VESSEL_log_cglegacy_traw_strands_split_ts(h, NULL, ':',
	    split_parts, 5),
	    SLT_traw, "Host: example.com:8080");
	assert(RUSTY_VESSEL_log_cglegacy_traw_strands_split_ts(h, NULL, ':',
	    NULL, 3) == RUSTY_VESSEL_E_INVALID_ARG);
	printf("  split strands payload routes through LEGACY_LOG_STRANDS "
	    "whole\n");

	/* The public string accessors map a stored value to its display
	 * string (text-else-identifier) or its identifier, and return NULL
	 * out of range. */
	assert(strcmp(RUSTY_VESSEL_enum_cglegacy_error_kind_str(
	    RUSTY_VESSEL_ENUM_CGLEGACY_ERROR_KIND_EOF),
	    "Reached end-of-file") == 0);
	assert(strcmp(RUSTY_VESSEL_enum_cglegacy_error_kind_ident(
	    RUSTY_VESSEL_ENUM_CGLEGACY_ERROR_KIND_EOF), "EOF") == 0);
	assert(strcmp(RUSTY_VESSEL_enum_cglegacy_error_kind_ident(
	    RUSTY_VESSEL_ENUM_CGLEGACY_ERROR_KIND_RESET), "Reset") == 0);
	assert(RUSTY_VESSEL_enum_cglegacy_error_kind_str(2) == NULL);
	assert(RUSTY_VESSEL_enum_cglegacy_error_kind_ident(2) == NULL);
	printf("  enum string accessors map value to text/identifier\n");

	printf("test_codegen_legacy: PASSED\n");
	return (0);
}
