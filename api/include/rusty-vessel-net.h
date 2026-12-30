/*-
 * Copyright (c) 2026 Varnish Software AS
 * SPDX-License-Identifier: MIT OR Apache-2.0
 *
 * Author: Martin Blix Grydeland <martin@varnish-software.com>
 *
 * Rusty Vessel C API - POSIX network helpers
 *
 * Companion to rusty-vessel.h. The `<sys/socket.h>` / `<netinet/in.h>` includes
 * are deliberately confined to this header.
 */
#ifndef RUSTY_VESSEL_NET_H
#define RUSTY_VESSEL_NET_H

#include "rusty-vessel.h"

#include <sys/socket.h>
#include <netinet/in.h>

#ifdef __cplusplus
extern "C" {
#endif

/*
 * Construct a RUSTY_VESSEL_Ip from a POSIX `struct sockaddr *` by dispatching
 * on `sa_family`. Supports AF_INET (sockaddr_in) and AF_INET6
 * (sockaddr_in6); all other families are rejected.
 *
 * Returns RUSTY_VESSEL_E_OK on success, writing the resulting RUSTY_VESSEL_Ip
 * through `out`. Returns RUSTY_VESSEL_E_INVALID_ARG on NULL inputs or
 * unsupported family, leaving `*out` untouched; initialize the destination with
 * RUSTY_VESSEL_IP_INIT if it is read on that path. The thread-local
 * RUSTY_VESSEL_last_error is not populated for this categorical failure mode.
 */
static inline enum RUSTY_VESSEL_Error
RUSTY_VESSEL_Ip_from_sockaddr(const struct sockaddr *sa, RUSTY_VESSEL_Ip *out)
{
	if (sa == NULL || out == NULL)
		return RUSTY_VESSEL_E_INVALID_ARG;
	if (sa->sa_family == AF_INET) {
		const struct sockaddr_in *sin =
		    (const struct sockaddr_in *)(const void *)sa;
		*out = RUSTY_VESSEL_Ip_from_v4_be(sin->sin_addr.s_addr);
		return RUSTY_VESSEL_E_OK;
	}
	if (sa->sa_family == AF_INET6) {
		const struct sockaddr_in6 *sin6 =
		    (const struct sockaddr_in6 *)(const void *)sa;
		*out = RUSTY_VESSEL_Ip_from_v6_bytes(sin6->sin6_addr.s6_addr);
		return RUSTY_VESSEL_E_OK;
	}
	return RUSTY_VESSEL_E_INVALID_ARG;
}

#ifdef __cplusplus
} /* extern "C" */
#endif

#endif /* RUSTY_VESSEL_NET_H */
