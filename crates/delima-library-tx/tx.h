/*
 * Native package transaction engine for DELIMA Library.
 *
 * One libalpm handle resolves, prepares and holds a transaction for review,
 * then verifies that the held transaction still matches the reviewed plan
 * before committing it. The digest binds the resolved operations, the
 * installed package snapshot and the on-disk sync databases.
 *
 * Distro configuration is read from pacman.conf only; the file is never
 * written. Signature levels, NoUpgrade/NoExtract, IgnorePkg/IgnoreGroup, the
 * hook directories and the local cache are all honoured.
 */
#ifndef DELIMA_LIBRARY_TX_H
#define DELIMA_LIBRARY_TX_H

#include <stddef.h>

/* Return codes shared with the daemon. */
enum {
	TX_OK = 0,
	TX_ERROR = 1,
	TX_CHANGED = 2,
	TX_EMPTY = 3,
	TX_INTERRUPTED = 4,
};

/*
 * Resolve `mode` ("upgrade", "remove" or "install" with validated package names),
 * prepare the transaction and hold it. "upgrade" first refreshes every live
 * sync database and then resolves a full system upgrade, so the refresh can
 * never be split from the upgrade that consumes it.
 *
 * On TX_OK, tx_plan_text()/tx_digest()/tx_state() describe the reviewed plan.
 */
int tx_session_open(const char *mode, const char *const *packages, int count,
		    char *err, size_t errlen);

/* Reviewed plan, one tab-separated operation per line. Owned by the session. */
const char *tx_plan_text(void);
const char *tx_digest(void);
const char *tx_state(void);
size_t tx_operation_count(void);

/*
 * Re-hash the installed snapshot and sync databases and rebuild the operation
 * list from the held transaction. Any difference returns TX_CHANGED without
 * writing anything. Otherwise commit, running scriptlets and hooks.
 */
int tx_commit_session(char *err, size_t errlen);

/* Release the held transaction (no writes). Safe when no session is open. */
void tx_session_close(void);

int tx_session_open_state(void);

/* Read-only diagnostic: load pacman-conf settings and print a summary. */
int tx_check_config(void);

#endif
