#!/usr/bin/env bash
# No host remotes, network, session bus or writable host files in this test.
set -euo pipefail
helper=$(realpath "$(dirname "$0")/../src/transaction.py")
exec bwrap --unshare-all --die-with-parent --ro-bind /usr /usr --ro-bind /etc /etc \
    --symlink usr/bin /bin --symlink usr/lib /lib --symlink usr/lib /lib64 \
    --proc /proc --dev /dev --tmpfs /tmp --tmpfs /run --ro-bind "$helper" /transaction.py \
    --chdir /tmp --clearenv --setenv PATH /usr/bin --setenv HOME /tmp/home \
    --setenv FLATPAK_USER_DIR /tmp/user --setenv FLATPAK_SYSTEM_DIR /tmp/system \
    --setenv FLATPAK_CONFIG_DIR /tmp/config /bin/bash -eu -o pipefail <<'SANDBOX'
mkdir -p home config system runtime/{usr/bin,files,export} app/{files/bin,export}
cat >runtime/metadata <<'META'
[Runtime]
name=org.delima.Platform
runtime=org.delima.Platform/x86_64/stable
sdk=org.delima.Platform/x86_64/stable
META
cat >app/metadata <<'META'
[Application]
name=org.delima.Probe
runtime=org.delima.Platform/x86_64/stable
sdk=org.delima.Platform/x86_64/stable
command=probe
META
echo runtime >runtime/usr/bin/test
echo first >app/files/bin/probe
flatpak build-export --runtime repo runtime stable
flatpak build-export repo app stable
flatpak remote-add --user --no-gpg-verify lab file:///tmp/repo
reference=app/org.delima.Probe/x86_64/stable

transaction() {
    echo "$2" | python -I /transaction.py --user "$1" lab "$reference" >result
    grep '^REVIEW ' result | cut -d' ' -f2 | base64 -d >review
    grep -F "$reference" review
    grep -F 'lab · For me' review
    if [[ $2 = approve ]]; then
        grep -q '^PROGRESS ' result
    else
        grep '^DONE ' result | cut -d' ' -f2 | base64 -d | grep Cancelled
    fi
}

transaction install cancel
grep 'runtime/org.delima.Platform' review
test -z "$(flatpak list --user --columns=ref)"
transaction install approve
first=$(flatpak info --user --show-commit "$reference")
grep "$first" review
echo second >app/files/bin/probe
flatpak build-export repo app stable
transaction update cancel
test "$first" = "$(flatpak info --user --show-commit "$reference")"
transaction update approve
second=$(flatpak info --user --show-commit "$reference")
test "$second" != "$first"
grep "$first" review
grep "$second" review
echo "Flatpak review, cancellation and deployment checks passed."
SANDBOX
