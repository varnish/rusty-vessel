/*
 * Test shim for --legacy codegen output.
 *
 * A real consumer supplies this header to map the generated wrappers
 * onto its own logging primitives (e.g. VSL/VSLb in varnishd); the
 * handle is never dereferenced by generated code, so what the
 * RUSTY_VESSEL_Log pointer really refers to - and any kind dispatch - is
 * the consumer's business. The test variant captures the printf
 * rendering into a global buffer so test_codegen_legacy.c can assert
 * the exact output text. Routing the format string through snprintf
 * also makes the compiler format-check every generated combination.
 */

#ifndef RUSTY_VESSEL_LEGACY_H
#define RUSTY_VESSEL_LEGACY_H

#include <arpa/inet.h>
#include <stdarg.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <rusty-vessel/rusty-vessel.h>

enum legacy_test_tag {
	SLT_ev = 1,
	SLT_optonly,
	SLT_plain,
	SLT_temp,
	SLT_kv,
	SLT_via,
	SLT_conn,
	SLT_reqline,
	SLT_bare,
	SLT_route,
	SLT_error,
	SLT_hdr,
	SLT_leg,
	SLT_gz,
	SLT_blob,
	SLT_traw,
	SLT_http_req,
};

/*
 * IP rendering primitive. The generated legacy code declares a scratch
 * buffer of size RUSTY_VESSEL_LEGACY_IP_BUFSZ and passes it to this macro;
 * the consumer formats the 16 ip bytes into it however it likes. This
 * test variant matches the binary renderer: an IPv4-mapped address
 * (::ffff:a.b.c.d) is un-mapped to a plain IPv4 string.
 */
#define RUSTY_VESSEL_LEGACY_IP_BUFSZ INET6_ADDRSTRLEN

static inline const char *
legacy_ip(char *buf, size_t n, const uint8_t b[16])
{
	static const uint8_t v4map[12] =
	    {0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff};
	const char *r = (memcmp(b, v4map, 12) == 0)
	    ? inet_ntop(AF_INET, b + 12, buf, (socklen_t)n)
	    : inet_ntop(AF_INET6, b, buf, (socklen_t)n);
	return r ? r : (buf[0] = '\0', buf);
}

#define RUSTY_VESSEL_LEGACY_IP(buf, n, bytes) legacy_ip((buf), (n), (bytes))

extern char legacy_out[1024];
extern int legacy_tag;

#define RUSTY_VESSEL_TXT_ARG(t) (int)((t).e - (t).b), (t).b

#define RUSTY_VESSEL_LEGACY_LOG(log, tag, ...)				\
	((void)(log), legacy_tag = (tag),				\
	    snprintf(legacy_out, sizeof legacy_out, __VA_ARGS__),	\
	    RUSTY_VESSEL_E_OK)

/*
 * Formatted-payload primitive for %t records. The generated code hands
 * over the prefix and delimiter alongside the caller's format and
 * argument list, because only the consumer knows what buffer its
 * logging primitive can render into - here, the same capture buffer,
 * with the prefix and delimiter laid down first.
 */
static inline RUSTY_VESSEL_Error
legacy_log_vfmt(int tag, RUSTY_VESSEL_Txt prefix,
    RUSTY_VESSEL_Txt delimiter, const char *fmt, va_list ap)
    __attribute__((format(printf, 4, 0)));

static inline RUSTY_VESSEL_Error
legacy_log_vfmt(int tag, RUSTY_VESSEL_Txt prefix,
    RUSTY_VESSEL_Txt delimiter, const char *fmt, va_list ap)
{
	int n;

	legacy_tag = tag;
	n = snprintf(legacy_out, sizeof legacy_out, "%.*s%.*s",
	    RUSTY_VESSEL_TXT_ARG(prefix), RUSTY_VESSEL_TXT_ARG(delimiter));
	if (n < 0 || (size_t)n >= sizeof legacy_out)
		return RUSTY_VESSEL_E_OK;
	(void)vsnprintf(legacy_out + n, sizeof legacy_out - (size_t)n,
	    fmt, ap);
	return RUSTY_VESSEL_E_OK;
}

#define RUSTY_VESSEL_LEGACY_LOG_VFMT(log, tag, prefix, delimiter, fmt, ap) \
	((void)(log), legacy_log_vfmt((tag), (prefix), (delimiter),	\
	    (fmt), (ap)))

/*
 * Fragmented-payload primitive for %t records. The parts arrive
 * unconcatenated for the same reason the format does: joining them
 * needs a buffer, and the consumer owns it. NULL parts contribute
 * nothing, which is what makes this concatenation rather than a join.
 */
static inline RUSTY_VESSEL_Error
legacy_log_strands(int tag, RUSTY_VESSEL_Txt prefix,
    RUSTY_VESSEL_Txt delimiter, const char *const *value, int n)
{
	size_t off, len;
	int i, hdr;

	legacy_tag = tag;
	hdr = snprintf(legacy_out, sizeof legacy_out, "%.*s%.*s",
	    RUSTY_VESSEL_TXT_ARG(prefix), RUSTY_VESSEL_TXT_ARG(delimiter));
	if (hdr < 0 || (size_t)hdr >= sizeof legacy_out)
		return RUSTY_VESSEL_E_OK;
	off = (size_t)hdr;
	for (i = 0; i < n && off < sizeof legacy_out - 1; i++) {
		if (value[i] == NULL)
			continue;
		len = strlen(value[i]);
		if (len > sizeof legacy_out - 1 - off)
			len = sizeof legacy_out - 1 - off;
		memcpy(legacy_out + off, value[i], len);
		off += len;
	}
	legacy_out[off] = '\0';
	return RUSTY_VESSEL_E_OK;
}

#define RUSTY_VESSEL_LEGACY_LOG_STRANDS(log, tag, prefix, delimiter, value, n) \
	((void)(log), legacy_log_strands((tag), (prefix),		\
	    (delimiter), (value), (n)))

#endif /* RUSTY_VESSEL_LEGACY_H */
