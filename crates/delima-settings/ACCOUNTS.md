# Accounts integration notes

The Settings Accounts page supports full local account management through
AccountsService (`org.freedesktop.Accounts`) on the system bus using GIO's
D-Bus API, with a read-only `/etc/passwd` fallback when the service is absent,
denies access, or returns an incomplete list.

## Runtime dependencies and decisions

- Runtime package: `accountsservice` (provides `org.freedesktop.Accounts` on the
  system bus and `/usr/lib/accounts-daemon`).
- Authorization agent: a PolicyKit agent must run in the desktop session for any
  privileged call. `delima-session` starts the native `delima-polkit-agent`
  first and keeps `polkit-gnome` only as a manual fallback if it is installed.
- Password hashing uses the local `openssl` binary (`openssl passwd -6 -stdin`,
  SHA-512 crypt `$6$`). The plaintext password is written only to the child's
  stdin pipe; it never appears in argv, the environment, or logs.
- Ordinary users can read the account list and properties without administrator
  access. Writes need the `org.freedesktop.accounts.user-administration` polkit
  action (default `auth_admin` / `auth_admin_keep` for active sessions).
- No changes to `/etc/passwd`, `/etc/shadow`, PAM configuration, or polkit rules
  are needed or made by this page. All writes go through AccountsService.
- Mutations run off the GTK thread and use a longer D-Bus timeout
  (`ACCOUNTS_MUTATION_TIMEOUT_MS = 120000`) so the polkit prompt through
  `delima-polkit-agent` can be answered without freezing the window.
- In mock/preview runs (`DELIMA_MOCK_BACKENDS=1`, test harnesses), the page
  renders fixture data and every mutation returns `MockReadOnly`; no D-Bus
  writes, password hashing, or profile-file changes happen.

## Implemented management flows

### Profile photo (current account)

- **Change Photo…** opens `TupaiFilePicker` (`OpenFiles`) filtered to
  `*.png *.jpg *.jpeg *.webp`.
- The selected image is center-cropped to a square, scaled to `256×256`, and
  staged atomically as PNG into `~/.config/delima/avatar.png` and `~/.face`.
- `org.freedesktop.Accounts.User.SetIconFile(path)` is called with the staged
  cache path when AccountsService is available. If the service is absent,
  denies authorization, or fails, the photo remains in `~/.face` /
  `~/.config/delima/avatar.png` and the UI reports the fallback inline.
- **Remove Photo** deletes both local files and calls `SetIconFile("")` when
  AccountsService is reachable, again falling back cleanly.
- The Settings preview and the `Super` Start Sheet both render the avatar in a
  rounded-square (`border-radius: 8px`) frame; the shell watches `~/.face` and
  `~/.config/delima/avatar.png`, reloads when the Start Sheet opens, and merges
  an optional non-blocking AccountsService lookup.

### Edit display name (current account)

- **Edit Name…** validates and trims the name, then calls
  `org.freedesktop.Accounts.User.SetRealName(name)` on the current user's
  object path.
- Empty/control-character names are rejected in the dialog. Service absence,
  permission denial, and `Failed` replies appear as explicit inline banners and
  the account list refreshes immediately afterwards.

### Create a local account

1. **Create Account…** opens a `TupaiDialog` asking for username, display name,
   account type (`Standard = 0`, `Administrator = 1`), and password choice.
2. Username is validated against POSIX lowercase
   `[a-z_][a-z0-9_-]*`; display name must be non-empty and free of control
   characters.
3. Calls `org.freedesktop.Accounts.CreateUser(username, fullname, accountType)`
   on `/org/freedesktop/Accounts`, which returns the new user object path.
4. Initial credentials:
   - **Set password now** uses a masked `PasswordEntry` (`show_peek_icon =
     false`); the entry is cleared before the background call, the plaintext
     vector is zeroed after hashing, hashing runs locally via
     `openssl passwd -6 -stdin`, and `SetPassword(hash, "")` receives only the
     crypt hash. The hash buffer is zeroed after the call returns.
   - **Set password at next login** calls `SetPasswordMode(1)`.
5. Errors are classified explicitly:
   - `org.freedesktop.Accounts.Error.PermissionDenied` (or bus `AccessDenied`)
     → authorization denied/dismissed banner.
   - `org.freedesktop.Accounts.Error.Failed` → failure detail banner.
   - `org.freedesktop.DBus.Error.ServiceUnknown` / `NameHasNoOwner` /
     `NoServer` → AccountsService unavailable banner.
6. The accounts list refreshes immediately after every attempted mutation.

### Manage account type

- Every account row has a `Standard` / `Administrator` selector backed by
  `org.freedesktop.Accounts.User.SetAccountType(0 | 1)` on that user's object
  path.
- Permission denial and `Failed` replies are shown inline and the list re-reads
  the user record after the operation, so a rejected change reverts visually.

## Out of scope for this page

Account deletion (`DeleteUser`), password reset on existing accounts
(`SetPassword` after creation), and live session switching remain intentionally
not implemented.
