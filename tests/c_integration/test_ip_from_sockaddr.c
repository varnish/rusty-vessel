/*
 * Companion-header test for RUSTY_VESSEL_Ip_from_sockaddr.
 *
 * Exercises the v4, v6, unsupported-family, and NULL-input paths
 * and pins the resulting wire bytes against hand-computed
 * v6-mapped layouts.
 */

#include <arpa/inet.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <netinet/in.h>

#include <rusty-vessel/rusty-vessel.h>
#include <rusty-vessel/rusty-vessel-net.h>
#include "vas.h"

static void
test_v4(void)
{
	struct sockaddr_in sin;
	memset(&sin, 0, sizeof sin);
	sin.sin_family = AF_INET;
	sin.sin_addr.s_addr = htonl(0xC0A80101U); /* 192.168.1.1 */

	RUSTY_VESSEL_Ip out;
	memset(&out, 0xAA, sizeof out);
	assert(RUSTY_VESSEL_Ip_from_sockaddr((const struct sockaddr *)&sin,
	    &out) == RUSTY_VESSEL_E_OK);

	static const uint8_t expected[16] = {
		0, 0, 0, 0, 0, 0, 0, 0,
		0, 0, 0xFF, 0xFF, 0xC0, 0xA8, 0x01, 0x01
	};
	assert(memcmp(out.bytes, expected, 16) == 0);
	printf("  v4 ok\n");
}

static void
test_v6(void)
{
	struct sockaddr_in6 sin6;
	memset(&sin6, 0, sizeof sin6);
	sin6.sin6_family = AF_INET6;
	/* 2001:db8::1 */
	sin6.sin6_addr.s6_addr[0] = 0x20;
	sin6.sin6_addr.s6_addr[1] = 0x01;
	sin6.sin6_addr.s6_addr[2] = 0x0d;
	sin6.sin6_addr.s6_addr[3] = 0xb8;
	sin6.sin6_addr.s6_addr[15] = 0x01;

	RUSTY_VESSEL_Ip out;
	memset(&out, 0xAA, sizeof out);
	AZ(RUSTY_VESSEL_Ip_from_sockaddr((const struct sockaddr *)&sin6, &out));

	static const uint8_t expected[16] = {
		0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0,
		0, 0, 0, 0, 0, 0, 0, 0x01
	};
	assert(memcmp(out.bytes, expected, 16) == 0);
	printf("  v6 ok\n");
}

static void
test_unsupported_family_rejected(void)
{
	struct sockaddr_un sun;
	memset(&sun, 0, sizeof sun);
	sun.sun_family = AF_UNIX;

	RUSTY_VESSEL_Ip out;
	uint8_t sentinel[16];
	memset(sentinel, 0xCD, sizeof sentinel);
	memcpy(out.bytes, sentinel, 16);

	assert(RUSTY_VESSEL_Ip_from_sockaddr((const struct sockaddr *)&sun,
	    &out) == RUSTY_VESSEL_E_INVALID_ARG);
	/* out must be untouched on rejection. */
	assert(memcmp(out.bytes, sentinel, 16) == 0);
	printf("  AF_UNIX rejected, out untouched\n");
}

static void
test_null_inputs_rejected(void)
{
	RUSTY_VESSEL_Ip out;
	struct sockaddr_in sin;
	memset(&sin, 0, sizeof sin);
	sin.sin_family = AF_INET;
	sin.sin_addr.s_addr = htonl(0x01020304U);

	assert(RUSTY_VESSEL_Ip_from_sockaddr(NULL, &out) ==
	    RUSTY_VESSEL_E_INVALID_ARG);
	assert(RUSTY_VESSEL_Ip_from_sockaddr((const struct sockaddr *)&sin,
	    NULL) == RUSTY_VESSEL_E_INVALID_ARG);
	printf("  NULL inputs rejected\n");
}

int
main(void)
{
	test_v4();
	test_v6();
	test_unsupported_family_rejected();
	test_null_inputs_rejected();

	printf("test_ip_from_sockaddr: PASSED\n");
	return (0);
}
