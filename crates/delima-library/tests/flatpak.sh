#!/usr/bin/env bash
# No host remotes, network, session bus or writable host files in this test.
# Root inside a user namespace lets libflatpak write the isolated --system
# installation without a system bus or the host flatpak-system-helper.
set -euo pipefail
helper=$(realpath "$(dirname "$0")/../src/transaction.py")
exec bwrap --unshare-user --uid 0 --gid 0 --unshare-all --die-with-parent \
    --ro-bind /usr /usr --ro-bind /etc /etc \
    --symlink usr/bin /bin --symlink usr/lib /lib --symlink usr/lib /lib64 \
    --proc /proc --dev /dev --tmpfs /tmp --tmpfs /run --ro-bind "$helper" /transaction.py \
    --chdir /tmp --clearenv --setenv PATH /usr/bin --setenv HOME /tmp/home \
    --setenv FLATPAK_USER_DIR /tmp/user --setenv FLATPAK_SYSTEM_DIR /tmp/system \
    --setenv FLATPAK_CONFIG_DIR /tmp/config /bin/bash -eu -o pipefail <<'SANDBOX'
mkdir -p home config user system runtime/{usr/bin,files,export} \
    probe/{files/bin,export} other/{files/bin,export}
cat >runtime/metadata <<'META'
[Runtime]
name=org.delima.Platform
runtime=org.delima.Platform/x86_64/stable
sdk=org.delima.Platform/x86_64/stable
META
for name in Probe Other; do
    dir=$(echo "$name" | tr '[:upper:]' '[:lower:]')
    cat >"$dir/metadata" <<META
[Application]
name=org.delima.$name
runtime=org.delima.Platform/x86_64/stable
sdk=org.delima.Platform/x86_64/stable
command=$dir
META
    echo first >"$dir/files/bin/$dir"
done
echo runtime >runtime/usr/bin/test
flatpak build-export --runtime repo runtime stable
flatpak build-export repo probe stable
flatpak build-export repo other stable
flatpak remote-add --user --no-gpg-verify lab file:///tmp/repo
flatpak remote-add --system --no-gpg-verify lab file:///tmp/repo

probe=app/org.delima.Probe/x86_64/stable
other=app/org.delima.Other/x86_64/stable
runtime_ref=runtime/org.delima.Platform/x86_64/stable

run_transaction() {
    local input="$1"
    shift
    echo "$input" | python -I /transaction.py "$@" >result
    grep '^REVIEW ' result | cut -d' ' -f2 | base64 -d >review
}

# Cancel a multi-target user install: neither app may be installed.
run_transaction cancel --user install lab "$probe" install lab "$other"
grep -F "$probe" review
grep -F "$other" review
grep -F 'lab · For me' review
grep -F '2 selected changes' review
grep '^DONE ' result | cut -d' ' -f2 | base64 -d | grep Cancelled
test -z "$(flatpak list --user --columns=ref)"

# Approve both user installs in one transaction, including the runtime.
run_transaction approve --user install lab "$probe" install lab "$other"
grep -F "$runtime_ref" review
grep -F "$probe" review
grep -F "$other" review
grep -q '^PROGRESS ' result
flatpak list --user --columns=ref | grep -F 'org.delima.Probe/x86_64/stable'
flatpak list --user --columns=ref | grep -F 'org.delima.Other/x86_64/stable'
probe_first=$(flatpak info --user --show-commit "$probe")
other_first=$(flatpak info --user --show-commit "$other")

# Install both in the isolated system installation as a separate transaction.
run_transaction approve --system install lab "$probe" install lab "$other"
grep -F 'System-wide · 2 selected changes' review
flatpak list --system --columns=ref | grep -F 'org.delima.Probe/x86_64/stable'
flatpak list --system --columns=ref | grep -F 'org.delima.Other/x86_64/stable'
system_probe_first=$(flatpak info --system --show-commit "$probe")
system_other_first=$(flatpak info --system --show-commit "$other")

# Publish new commits, cancel the user multi-update, and confirm no change.
echo second >probe/files/bin/probe
echo second >other/files/bin/other
flatpak build-export repo probe stable
flatpak build-export repo other stable
run_transaction cancel --user update lab "$probe" update lab "$other"
grep -F "$probe" review
grep -F "$other" review
test "$probe_first" = "$(flatpak info --user --show-commit "$probe")"
test "$other_first" = "$(flatpak info --user --show-commit "$other")"

# Approve the user update; the system installation stays at its old commits.
run_transaction approve --user update lab "$probe" update lab "$other"
grep -F "$probe_first" review
grep -F "$other_first" review
probe_second=$(flatpak info --user --show-commit "$probe")
other_second=$(flatpak info --user --show-commit "$other")
test "$probe_second" != "$probe_first"
test "$other_second" != "$other_first"
test "$system_probe_first" = "$(flatpak info --system --show-commit "$probe")"
test "$system_other_first" = "$(flatpak info --system --show-commit "$other")"

# Cancel and then approve the system update separately.
run_transaction cancel --system update lab "$probe" update lab "$other"
test "$system_probe_first" = "$(flatpak info --system --show-commit "$probe")"
test "$system_other_first" = "$(flatpak info --system --show-commit "$other")"
run_transaction approve --system update lab "$probe" update lab "$other"
test "$system_probe_first" != "$(flatpak info --system --show-commit "$probe")"
test "$system_other_first" != "$(flatpak info --system --show-commit "$other")"
# The review must refer to the exact installation and retain data.
run_transaction cancel --user remove lab "$probe"
grep -F 'UNINSTALL' review
grep -F 'App data will be kept' review
test "$probe_second" = "$(flatpak info --user --show-commit "$probe")"
run_transaction approve --user remove lab "$probe"
if flatpak info --user "$probe" >/dev/null 2>&1; then exit 1; fi
flatpak info --system "$probe" >/dev/null
flatpak info --user "$other" >/dev/null
if echo approve | python -I /transaction.py --user remove lab "$runtime_ref" >result; then exit 1; fi
grep -q '^ERROR ' result
echo "Flatpak review, multi-target, scope separation and cancellation checks passed."
SANDBOX
