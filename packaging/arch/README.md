# DELIMA — Arch package

`PKGBUILD` is the AUR package and builds the tagged GitHub release tarball.
`PKGBUILD.local` packages the uncommitted checkout in this tree instead and
never touches the running system: `makepkg` builds into `packaging/arch/`, and
only `pacman -U` (as root) installs.

## Build

```sh
cd packaging/arch
makepkg -f                      # AUR release tarball
makepkg -p PKGBUILD.local -f    # local checkout
```

Produces `delima-desktop-1.1.0-2-x86_64.pkg.tar.zst` here.

`makepkg -fc` additionally runs `check()` (the workspace test suite, muted via
`DELIMA_DISABLE_SOUNDS=1`).

## Upgrade from CHERRY

The DELIMA package advertises that it replaces `cherry-desktop`. Log out of
the old session before installing, then choose DELIMA in the login manager.
The DELIMA session imports missing CHERRY preferences, Notes drafts, and
archive history on first launch. It updates known CHERRY desktop IDs in the
user's associations and keeps the previous association files alongside them
with a `.pre-delima` suffix. The original CHERRY configuration directories
remain available for rollback. Legacy commands and icon names are temporary
aliases. The installed greetd example uses `delima-greeter-session`.

`PKGBUILD.local` builds the checkout two directories above `packaging/arch`;
set `DELIMA_SRC_ROOT` to override it. The Sleepy Fox sound theme is vendored at
`assets/sounds/sleepy-fox/` in the repository, so both PKGBUILDs install it
without an external path.

## Install / remove

```sh
sudo pacman -U delima-desktop-1.1.0-2-x86_64.pkg.tar.zst
sudo pacman -R delima-desktop
```

`delima-desktop` 1.1.0-2 bundles Library (`delima-library`). It replaces
the separately packaged `delima-library-preview`; upgrading with that package
installed removes the preview and takes over its binary, desktop entry and
icon without `--overwrite`. Library uses Flatpak when available and keeps its
pacman catalog read-only; native package writes and AppImage registration are
not part of this release. Flatpak is an optional dependency; without it
Library still reads the local pacman catalog and reports the missing backend.

The package does not own, replace, or rewrite
`/usr/share/dbus-1/services/org.freedesktop.FileManager1.service`; on an Arch
system with Nautilus that path belongs to the `nautilus` package. `delima-files`
claims `org.freedesktop.FileManager1` at runtime only when the name is unowned
and never replaces an existing owner. DELIMA's own Open Folder / Reveal paths
use `delima-files --select` or the unique `io.delima.DelimaFiles` instance, so
they keep working while another file manager owns the well-known name.

DELIMA Files is not installed as a generic `x-scheme-handler/file` handler.
Folder handling is scoped to `~/.config/delima-mimeapps.list`
(`inode/directory=delima-files.desktop`); other desktops keep their own
`mimeapps.list` choice. On first launch the session adds that scoped fallback
only when neither `delima-mimeapps.list` nor the generic `mimeapps.list`
provides a folder default, so explicit generic and DELIMA-specific choices
win. Settings → Default Apps reports the same choice GIO resolves. Legacy
cleanup removes only identifiable DELIMA-generated entries (the old paired
`inode/directory`/`x-scheme-handler/file` generic defaults and leading
file-manager handlers in `Added Associations`); lone generic directory
defaults, ambiguous additions, and unrelated associations are preserved.

### Recovering an older install that rewrote Nautilus's service

Older DELIMA packages edited the Nautilus-owned service in place and left
`/usr/share/dbus-1/services/org.freedesktop.FileManager1.service.cherry-backup`.
The current package no longer creates or restores that backup. On an affected
system, reinstall the owning package so pacman restores its file:

```sh
sudo pacman -S nautilus
```

If Nautilus is not installed, remove the DELIMA-created file and backup instead
of editing a package-owned path:

```sh
sudo rm -f /usr/share/dbus-1/services/org.freedesktop.FileManager1.service \
  /usr/share/dbus-1/services/org.freedesktop.FileManager1.service.cherry-backup
```

### Cold activation limitation

Because DELIMA does not ship a `FileManager1` D-Bus service file, calling
`org.freedesktop.FileManager1` while `delima-files` is not already running does
not cold-activate it. Once a `delima-files` window or service instance is
running it answers `ShowItems`/`ShowFolders`/`ShowItemProperties` when it owns
the name. DELIMA's own applications avoid this limitation by launching
`delima-files --select` (or the unique application instance) directly.

## Windows applications and desktop integration

The package ships `delima-win` (`Windows Apps`) as the handler for
`application/x-ms-dos-executable`, `application/x-msdownload` (including the
`application/x-ms-dos-executable` alias),
`application/vnd.microsoft.portable-executable`, and `application/x-msi`.
`delima-files` launches `.exe` and `.msi` files through `delima-win.desktop`
(falling back to the `delima-win` binary in a development checkout), and the
same desktop entry is listed by Open With… and works as the default MIME
handler when selected.

Install `wine` (or a Proton build in `compatibilitytools.d`) to run Windows
programs; `winetricks` and `protontricks` are optional component frontends.
`delima-calendar` handles `text/calendar` files, and `delima-crash-reporter`
opens local crash diagnostics without uploading anything. The install script
refreshes desktop, MIME, and icon caches after install and upgrade.

## Run

```sh
delima-session                       # nested compositor + shell
delima-session --wallpaper ~/w.jpg   # extra flags reach delima-compositor
```

`delima-session` exports `XDG_CURRENT_DESKTOP=delima` and
`XDG_SESSION_DESKTOP=delima` so `delima-portals.conf` and
`delima.portal` (`UseIn=delima;`) select this backend, starts
`delima-keyringd --production --start-locked --init-if-missing` (PAM unlocks
it over `$XDG_RUNTIME_DIR/delima-keyring/control.sock`; the unlock dialog runs
on demand) and `delima-polkit-agent`, then execs `delima-compositor --with-shell`.

`delima-keyring-prompt` is the native Tupai unlock dialog. The packaged PAM
sample `/usr/share/doc/delima-desktop/pam-delima-keyring.conf` documents the
optional `auth`/`password`/`session` lines for `/etc/pam.d/greetd`; every
module call returns `PAM_IGNORE` rather than blocking login when the vault or
daemon is unavailable.

The bundled `tupaicons` theme is installed under
`/usr/share/icons/tupaicons/` and is the session default via
`gtk-icon-theme-name` in GTK settings; `delima-icons` and its `cherry-icons`
alias remain as legacy application-icon compatibility.

## Installed layout

| Path | Content |
| --- | --- |
| `/usr/bin/delima-{compositor,shell,capture,greeter,lock,settings,files,system-monitor,viewer,notes,archive,terminal,paint,reader,calc,library,media,calendar,crash-reporter,win,gtk-unity,polkit-agent,session,greeter-session}` | Programs |
| `/usr/lib/delima/migrate-cherry` | CHERRY migration helper |
| `/usr/lib/xdg-desktop-portal-delima` | Portal backend |
| `/usr/lib/systemd/user/xdg-desktop-portal-delima.service` | User unit |
| `/usr/share/dbus-1/services/org.freedesktop.impl.portal.desktop.delima.service` | D-Bus activation |
| `/usr/share/xdg-desktop-portal/portals/delima.portal` | Portal descriptor |
| `/usr/share/xdg-desktop-portal/delima-portals.conf` | Portal backend preference |
| `/usr/share/wayland-sessions/delima.desktop` | Wayland session entry |
| `/usr/share/applications/delima-*.desktop` | Application entries |
| `/usr/bin/delima-keyring{,-d,-prompt}` | Secret Service CLI, daemon, and Tupai unlock dialog |
| `/usr/lib/security/pam_delima_keyring.so` | PAM session unlock module |
| `/usr/lib/systemd/user/delima-keyringd.service` | User service |
| `/usr/share/dbus-1/services/org.freedesktop.secrets.service` | D-Bus activation |
| `/usr/share/xdg-desktop-portal/portals/delima-keyring.portal` | Secret portal descriptor |
| `/usr/share/doc/delima-desktop/pam-delima-keyring.conf` | PAM integration sample |
| `/usr/share/icons/tupaicons/` | Bundled Tupaicons icon theme |
| `/usr/share/icons/delima-icons/` | DELIMA application icons (also installed to `hicolor`) |
| `/usr/share/sounds/sleepy-fox/` | Vendored sound theme |
| `/usr/share/licenses/delima-desktop/` | MIT and Apache-2.0 licenses |
