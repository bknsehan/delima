#!/usr/bin/env bash
# Exercise the real transaction engine using only a private local database
# and a file:// sync repository in an isolated mount and network namespace.
set -euo pipefail
engine=$(realpath "$(dirname "$0")/../../delima-library-tx")
exec bwrap --unshare-all --uid 0 --gid 0 --die-with-parent \
    --ro-bind /usr /usr --symlink usr/bin /bin --symlink usr/lib /lib --symlink usr/lib /lib64 \
    --ro-bind "$engine" /src --proc /proc --dev /dev --tmpfs /tmp --tmpfs /etc \
    --chdir /tmp --clearenv --setenv PATH /usr/bin --setenv HOME /tmp /bin/bash -eu -o pipefail <<'SANDBOX'
mkdir -p db/{local,sync} repo/conflicting-1-1 /etc/pacman.d/gnupg
cat >/etc/pacman.conf <<'CONF'
[options]
RootDir = /tmp/
DBPath = /tmp/db/
LogFile = /tmp/pacman.log
Architecture = x86_64
HoldPkg = protected
SigLevel = Never
[lab]
Server = file:///tmp/
CONF
echo 9 > db/local/ALPM_DB_VERSION
for name in required optional consumer protected standalone delima-desktop; do
    dir=db/local/$name-1-1
    mkdir "$dir"
    printf '%%NAME%%\n%s\n\n%%VERSION%%\n1-1\n\n%%ARCH%%\nx86_64\n\n' "$name" >"$dir/desc"
    touch "$dir/files"
done
printf '%%DEPENDS%%\nrequired\n\n%%OPTDEPENDS%%\noptional: example\n\n' >>db/local/consumer-1-1/desc
printf '%%NAME%%\nconflicting\n\n%%VERSION%%\n1-1\n\n%%FILENAME%%\nconflicting.pkg.tar.zst\n\n%%ARCH%%\nx86_64\n\n%%CONFLICTS%%\nconsumer\n\n' >repo/conflicting-1-1/desc
bsdtar -cf lab.db -C repo conflicting-1-1
cat >check.c <<'C'
#include "tx.h"
#include <assert.h>
#include <stdio.h>
#include <string.h>
static void check(const char *mode, const char *name, int expected, const char *detail) {
    char err[4096] = "";
    int rc = tx_session_open(mode, &name, 1, err, sizeof err);
    const char *msg = rc == TX_OK ? tx_plan_text() : err;
    fprintf(stderr, "%s %s -> %s\n", mode, name, msg);
    assert(rc == expected && strstr(msg, detail));
    assert(rc != TX_OK || tx_operation_count() == 1);
    tx_session_close();
}
int main(void) {
    check("remove", "protected", TX_ERROR, "protected against removal");
    check("remove", "delima-desktop", TX_ERROR, "protected against removal");
    check("remove", "required", TX_ERROR, "consumer requires required");
    check("remove", "optional", TX_OK, "consumer");
    check("remove", "standalone", TX_OK, "remove\tstandalone");
    check("remove", "missing", TX_ERROR, "no longer installed");
    check("install", "conflicting", TX_ERROR, "conflicts with");
    // Only this disposable namespace contains the synthetic package.
    char err[4096] = "";
    const char *name = "standalone";
    assert(tx_session_open("remove", &name, 1, err, sizeof err) == TX_OK);
    assert(tx_commit_session(err, sizeof err) == TX_OK);
    tx_session_close();
}
C
cc -Wno-deprecated-declarations -I/src /src/tx.c check.c -o check -lalpm -lcrypto
./check
test ! -e db/db.lck
test ! -e db/local/standalone-1-1/desc
test -f db/local/optional-1-1/desc
SANDBOX
