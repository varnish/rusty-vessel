/*
 * Test for the RUSTY_VESSEL_TXT_INIT / RUSTY_VESSEL_IP_INIT static
 * initializers.
 *
 * Pins the initialized values, that both work in static-storage
 * initializer position, and that an initialized out-parameter keeps
 * its value across a failing fill.
 */

#include <stdint.h>
#include <stdio.h>
#include <string.h>

#include <rusty-vessel/rusty-vessel.h>
#include "vas.h"

/*
 * Static storage duration requires a constant expression, so these
 * definitions fail to compile if the macros are ever changed into
 * something call-based.
 */
static RUSTY_VESSEL_Txt static_txt = RUSTY_VESSEL_TXT_INIT;
static RUSTY_VESSEL_Ip static_ip = RUSTY_VESSEL_IP_INIT;

static void
test_txt_init(void)
{
	RUSTY_VESSEL_Txt txt = RUSTY_VESSEL_TXT_INIT;

	assert(txt.b == NULL);
	assert(txt.e == NULL);
	assert(txt.e - txt.b == 0);

	assert(static_txt.b == NULL);
	assert(static_txt.e == NULL);
	printf("  RUSTY_VESSEL_TXT_INIT is the empty range\n");
}

static void
test_ip_init(void)
{
	static const uint8_t zeros[16] = { 0 };
	RUSTY_VESSEL_Ip ip = RUSTY_VESSEL_IP_INIT;

	AZ(memcmp(ip.bytes, zeros, sizeof zeros));
	AZ(memcmp(static_ip.bytes, zeros, sizeof zeros));
	printf("  RUSTY_VESSEL_IP_INIT is all zero bytes\n");
}

static void
test_ip_init_is_unspecified(void)
{
	RUSTY_VESSEL_Ip ip = RUSTY_VESSEL_IP_INIT;
	RUSTY_VESSEL_Ip parsed;

	AZ(RUSTY_VESSEL_Ip_from_str("::", &parsed));
	AZ(memcmp(ip.bytes, parsed.bytes, sizeof ip.bytes));
	printf("  RUSTY_VESSEL_IP_INIT equals the unspecified address ::\n");
}

static void
test_init_survives_failed_fill(void)
{
	RUSTY_VESSEL_Ip ip = RUSTY_VESSEL_IP_INIT;
	RUSTY_VESSEL_Txt txt = RUSTY_VESSEL_TXT_INIT;
	static const uint8_t zeros[16] = { 0 };

	/* *out is untouched on failure, leaving the initialized value. */
	assert(RUSTY_VESSEL_Ip_from_str("not an address", &ip)
	    == RUSTY_VESSEL_E_INVALID_ARG);
	AZ(memcmp(ip.bytes, zeros, sizeof zeros));

	assert(txt.b == NULL && txt.e == NULL);
	printf("  initialized value survives a failing fill\n");
}

int
main(void)
{
	test_txt_init();
	test_ip_init();
	test_ip_init_is_unspecified();
	test_init_survives_failed_fill();

	printf("test_struct_initializers: PASSED\n");
	return (0);
}
