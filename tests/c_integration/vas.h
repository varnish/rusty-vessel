/*
 * Assertions for the C integration tests, in the shape of Varnish's
 * vas.h.
 */

#ifndef RUSTY_VESSEL_TEST_VAS_H
#define RUSTY_VESSEL_TEST_VAS_H

#include <stdio.h>
#include <stdlib.h>
#include <rusty-vessel/rusty-vessel.h>

#ifdef assert
# undef assert
#endif

static void __attribute__((noreturn, unused))
vas_fail(const char *func, const char *file, int line, const char *cond)
{
	const char *last_error;

	fflush(stdout);
	fprintf(stderr, "Assert error in %s(), %s line %d:\n"
	    "  Condition(%s) not true.\n", func, file, line, cond);
	last_error = RUSTY_VESSEL_last_error();
	if (last_error != NULL)
		fprintf(stderr, "  last_error = %s\n", last_error);
	abort();
}

static void __attribute__((constructor, unused))
vas_init(void)
{
	setvbuf(stdout, NULL, _IOLBF, 0);
}

#define assert(e)							\
	do {								\
		if (!(e))						\
			vas_fail(__func__, __FILE__, __LINE__, #e);	\
	} while (0)
#define AZ(e)								\
	do {								\
		if ((e) != 0)						\
			vas_fail(__func__, __FILE__, __LINE__,		\
			    "(" #e ") == 0");				\
	} while (0)
#define AN(e)								\
	do {								\
		if ((e) == 0)						\
			vas_fail(__func__, __FILE__, __LINE__,		\
			    "(" #e ") != 0");				\
	} while (0)
#define WRONG(msg)	vas_fail(__func__, __FILE__, __LINE__, (msg))

#endif /* RUSTY_VESSEL_TEST_VAS_H */
