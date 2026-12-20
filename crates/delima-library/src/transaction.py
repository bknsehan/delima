"""Run one libflatpak transaction. The parent owns the review dialog."""
import base64
import subprocess
import sys

import gi

gi.require_version("Flatpak", "1.0")
from gi.repository import Flatpak as F


def emit(tag, text):
    print(tag, base64.b64encode(text.encode()).decode(), flush=True)


def installation(scope):
    if scope == "--user":
        return F.Installation.new_user(None), "For me"
    if scope == "--system":
        return F.Installation.new_system(None), "System-wide"
    if scope.startswith("--installation="):
        name = scope.split("=", 1)[1]
        return F.Installation.new_system_with_id(name, None), f"System-wide ({name})"
    raise ValueError("Unknown installation")


def versions(scope, remote):
    # Only use a display version when the catalog matches the resolved commit.
    try:
        result = subprocess.run(
            ["flatpak", "remote-ls", scope, "--cached", "--columns=ref,version,commit",
             "--", remote], capture_output=True, text=True, timeout=15, check=True)
    except subprocess.SubprocessError:
        return {}
    return {parts[0]: parts[1:] for row in result.stdout.splitlines()
            if len(parts := row.split("\t")) == 3}


def snapshot(inst):
    return {r.format_ref(): (r.get_commit(), r.get_appdata_version(), r.get_origin())
            for r in inst.list_installed_refs(None)}


def transact(scope, action, remote, ref):
    inst, label = installation(scope)
    before = snapshot(inst)
    tx = F.Transaction.new_for_installation(inst, None)
    tx.add_default_dependency_sources()
    if inst.get_remote_by_name(remote, None).get_disabled():
        raise ValueError("Source disabled. Refresh Library.")
    if action == "install" and ref.startswith("app/") and ref not in before:
        tx.add_install(remote, ref, None)
    elif action == "update" and ref in before and before[ref][2] == remote:
        tx.add_update(ref, None, None)
    else:
        raise ValueError("Installation changed. Refresh Library and review again.")

    approved = False
    cancelled = False
    errors = []
    catalogs = {}

    def ready(transaction):
        nonlocal approved, cancelled
        lines = [label, ""]
        total = 0
        count = 0
        for op in transaction.get_operations():
            if op.get_is_skipped():
                continue
            count += 1
            key = op.get_ref()
            kind = op.get_operation_type().value_nick
            old, version, origin = before.get(key, (None, None, None))
            new = op.get_commit() if kind != "uninstall" else None
            source = op.get_remote() or origin
            if source and source not in catalogs:
                catalogs[source] = versions(scope, source)
            display, prefix = catalogs.get(source, {}).get(key, ("", ""))
            if not prefix or not new or not new.startswith(prefix):
                display = ""
            size = op.get_download_size()
            total += size
            lines.extend([f"{kind.upper()} · {source} · {label}", key,
                          f"From  {version or ''} {old or '—'}",
                          f"To      {display} {new or '—'}",
                          f"Download  {size:,} bytes" if size else "Download  cached or unknown", ""])
        if not count:
            errors.append("No pending changes. Refresh Library.")
            return False
        lines.append(f"Known download total  {total:,} bytes")
        lines.append("All resolved operations are listed, including any runtime changes and removals.")
        emit("REVIEW", "\n".join(lines))
        if sys.stdin.readline() != "approve\n":
            cancelled = True
            return False
        if snapshot(inst) != before:
            errors.append("Installation changed during review. Resolve and review again.")
            return False
        approved = True
        return True

    def started(transaction, op, progress):
        def changed(p):
            emit("PROGRESS", f"{op.get_ref()} · {p.get_status()} · {p.get_progress()}%")
        progress.connect("changed", changed)
        changed(progress)

    def failed(transaction, op, error, details):
        errors.append(f"{op.get_ref()} · {error.message}")
        return False

    tx.connect("ready", ready)
    tx.connect("new-operation", started)
    tx.connect("operation-error", failed)
    tx.connect("add-new-remote", lambda *_: False)
    tx.connect("choose-remote-for-ref", lambda *args: 0)
    try:
        tx.run(None)
    except Exception:
        if cancelled:
            emit("DONE", "Cancelled")
            return
        if errors:
            raise ValueError("\n".join(errors))
        raise
    if not approved or errors:
        raise ValueError("\n".join(errors) or "No operation approved")
    emit("DONE", "Flatpak transaction completed.")


if __name__ == "__main__":
    try:
        transact(*sys.argv[1:])
    except Exception as error:
        emit("ERROR", str(error))
        sys.exit(1)
