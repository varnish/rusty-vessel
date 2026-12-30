/*
 * Consumer fixture header for the --log-include override path.
 *
 * rusty-vessel-codegen is run with `--log-include cgadapter_log.h`, so the
 * generated rusty-vessel-cgadapter.h pulls this in (after
 * <rusty-vessel/rusty-vessel.h>, so RUSTY_VESSEL_Log is in scope) before its
 * own #ifndef defaults. It stands in for a consumer's own per-task log wrapper
 * plus the accessor that maps it to the runtime handle -- yielding NULL when
 * the task is not currently logging.
 */
#ifndef CGADAPTER_LOG_H
#define CGADAPTER_LOG_H

struct my_log {
	RUSTY_VESSEL_Log *handle;
};

#define RUSTY_VESSEL_LOGARG        struct my_log *
#define RUSTY_VESSEL_LOG_HANDLE(h)					\
	((h) != NULL ? (h)->handle : (RUSTY_VESSEL_Log *)0)

/* Per-record enable gate: a consumer bitmask indexed by a tag enum the
 * record's symbol fragment is token-pasted onto, the same shape
 * varnishd's vsl_mask binding uses. A set bit masks the record off. The
 * enum spans the module by expanding the generated union record table,
 * and the bit constants exercise the table's uppercase column. The
 * table's third column is the record name as a string, which is the
 * dotted form where the schema uses one; only the symbol columns are
 * pasteable. */
enum cga_tag {
#define RUSTY_VESSEL_RECORD(sym, SYM, name, doc) CGA_TAG_##sym,
#include "rusty-vessel-cgadapter-tbl.h"
	CGA_TAG_COUNT,
};
enum cga_bit {
#define RUSTY_VESSEL_RECORD(sym, SYM, name, doc)			\
	CGA_BIT_##SYM = 1 << CGA_TAG_##sym,
#include "rusty-vessel-cgadapter-tbl.h"
};
extern unsigned cga_log_mask;
#define RUSTY_VESSEL_LOG_ENABLED(h, sym)				\
	(!(cga_log_mask & (1u << CGA_TAG_##sym)))

/* Counting hooks: a masked record must never enter the critical section,
 * so the enter count doubles as proof of the early-out. */
extern unsigned cga_hook_enters;
extern unsigned cga_hook_leaves;
#define RUSTY_VESSEL_LOG_HOOK_ENTER(h) ((void)cga_hook_enters++)
#define RUSTY_VESSEL_LOG_HOOK_LEAVE(h) ((void)cga_hook_leaves++)

#endif /* CGADAPTER_LOG_H */
