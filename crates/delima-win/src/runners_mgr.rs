//! GitHub Releases manager for user-installed Proton builds.
//!
//! Fetches release metadata and downloads/extracts builds using the host's
//! `curl` and `tar` binaries so `delima-win` needs zero extra HTTP/TLS crates.
//! Builds install into `~/.local/share/Steam/compatibilitytools.d/`, so
//! `delima-win`, `delima-settings`, and Steam all discover them automatically.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use delima_system::Command;
use delima_system::win::ProtonBuild;

/// Supported upstream Proton release sources on GitHub.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunnerSource {
    /// GloriousEggroll's GE-Proton builds (v9, v10, latest).
    GeProton,
    /// CachyOS's proton-cachyos builds (including older versions absent in AUR/repos).
    ProtonCachyOs,
    /// Dawn-Winery's DW-Proton builds (popular for modern gacha/DXVK compatibility).
    DwProton,
}

impl RunnerSource {
    /// All sources in display order.
    pub const ALL: [Self; 3] = [Self::GeProton, Self::ProtonCachyOs, Self::DwProton];

    /// Display label for the UI dropdown.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::GeProton => "GE-Proton (GloriousEggroll)",
            Self::ProtonCachyOs => "Proton-CachyOS",
            Self::DwProton => "DW-Proton (Dawn-Winery)",
        }
    }

    /// GitHub Releases API URL for this source.
    #[must_use]
    pub fn api_url(self) -> &'static str {
        match self {
            Self::GeProton => {
                "https://api.github.com/repos/GloriousEggroll/proton-ge-custom/releases?per_page=40"
            }
            Self::ProtonCachyOs => {
                "https://api.github.com/repos/CachyOS/proton-cachyos/releases?per_page=40"
            }
            Self::DwProton => {
                "https://api.github.com/repos/dawn-winery/dwproton-mirror/releases?per_page=40"
            }
        }
    }
}

/// One downloadable Proton release archive discovered from GitHub.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseAsset {
    /// Release tag (e.g. `GE-Proton10-1`).
    pub tag: String,
    /// Asset filename (e.g. `GE-Proton10-1.tar.gz`).
    pub asset_name: String,
    /// Direct download URL.
    pub download_url: String,
    /// Optional checksum file URL (`.sha512sum` or `.sha256sum`).
    pub checksum_url: Option<String>,
    /// Archive size in bytes, if reported.
    pub size_bytes: u64,
}

impl ReleaseAsset {
    /// Human-readable label shown in the release dropdown.
    #[must_use]
    pub fn label(&self) -> String {
        if self.size_bytes > 0 {
            let mib = self.size_bytes as f64 / (1024.0 * 1024.0);
            format!("{}  ({mib:.0} MiB)", self.tag)
        } else {
            self.tag.clone()
        }
    }
}

/// User-writable Steam compatibility tools directory (`~/.local/share/Steam/compatibilitytools.d`).
#[must_use]
pub fn install_root(home: &Path) -> PathBuf {
    home.join(".local/share/Steam/compatibilitytools.d")
}

/// Command that fetches GitHub releases JSON for `source`.
#[must_use]
pub fn fetch_releases_command(source: RunnerSource) -> Command {
    Command::new(
        "curl",
        vec![
            OsString::from("-fsSL"),
            OsString::from("-H"),
            OsString::from("Accept: application/vnd.github+json"),
            OsString::from("-H"),
            OsString::from("User-Agent: delima-win"),
            OsString::from(source.api_url()),
        ],
    )
}

/// Command that downloads, optionally verifies, extracts, and installs one
/// Proton release archive into `dest_dir`.
///
/// Arguments are passed positionally (`$1`..`$4`) so untrusted filenames or
/// URLs are never interpolated into shell syntax.
#[must_use]
pub fn install_command(release: &ReleaseAsset, dest_dir: &Path) -> Command {
    let script = r#"set -eu
url="$1"
dest="$2"
asset="$3"
checksum_url="$4"
mkdir -p "$dest"
tmp="$(mktemp -d "$dest/.delima-tmp-XXXXXX")"
cleanup() { rm -rf "$tmp"; }
trap cleanup EXIT
echo "Downloading $asset..."
curl -fL --progress-bar "$url" -o "$tmp/$asset"
if [ -n "$checksum_url" ]; then
    sum_file="$tmp/checksum"
    echo "Verifying checksum..."
    if curl -fsSL "$checksum_url" -o "$sum_file"; then
        expected="$(awk '{print $1; exit}' "$sum_file")"
        if [ "${#expected}" -eq 128 ] && command -v sha512sum >/dev/null 2>&1; then
            echo "$expected  $tmp/$asset" | sha512sum -c -
        elif [ "${#expected}" -eq 64 ] && command -v sha256sum >/dev/null 2>&1; then
            echo "$expected  $tmp/$asset" | sha256sum -c -
        else
            echo "Skipping unrecognized checksum format."
        fi
    else
        echo "Checksum unavailable; continuing."
    fi
fi
echo "Extracting $asset..."
mkdir -p "$tmp/out"
tar -xf "$tmp/$asset" -C "$tmp/out"
found=""
for dir in "$tmp/out"/*; do
    if [ -d "$dir" ] && { [ -f "$dir/proton" ] || [ -f "$dir/Proton" ]; }; then
        found="$dir"
        break
    fi
done
if [ -z "$found" ]; then
    echo "Error: archive did not contain a Proton build directory." >&2
    exit 1
fi
name="$(basename "$found")"
target="$dest/$name"
if [ -e "$target" ]; then
    rm -rf "$target"
fi
mv "$found" "$target"
echo "Installed $name to $target"
"#;
    Command::new(
        "sh",
        vec![
            OsString::from("-c"),
            OsString::from(script),
            OsString::from("delima-win-install"),
            OsString::from(&release.download_url),
            dest_dir.as_os_str().to_os_string(),
            OsString::from(&release.asset_name),
            OsString::from(release.checksum_url.as_deref().unwrap_or("")),
        ],
    )
}

/// Whether `build` lives directly under the user-writable `root`.
#[must_use]
pub fn is_removable_build(build: &ProtonBuild, root: &Path) -> bool {
    let Ok(canon_root) = fs::canonicalize(root) else {
        return false;
    };
    let Ok(canon_build) = fs::canonicalize(&build.path) else {
        return false;
    };
    canon_build.parent() == Some(canon_root.as_path()) && canon_build.is_dir()
}

/// Removes a user-installed Proton build inside `root`.
///
/// Refuses to remove anything outside `root` (such as system builds under
/// `/usr/share/steam/compatibilitytools.d`).
pub fn remove_installed_build(build: &ProtonBuild, root: &Path) -> Result<(), String> {
    if !is_removable_build(build, root) {
        return Err(format!(
            "Refusing to remove \"{}\": it is not a user-installed build in {}.",
            build.name,
            root.display()
        ));
    }
    fs::remove_dir_all(&build.path)
        .map_err(|error| format!("Could not remove {}: {error}", build.path.display()))
}

fn is_archive_asset(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    (lower.ends_with(".tar.gz") || lower.ends_with(".tar.xz") || lower.ends_with(".tar.zst"))
        && !lower.contains("source")
        && !lower.contains("arm64")
        && !lower.contains("aarch64")
}

/// Parses GitHub Releases API JSON into downloadable Proton archive entries.
pub fn parse_releases_json(json: &str) -> Result<Vec<ReleaseAsset>, String> {
    let value = JsonParser::new(json).parse()?;
    let JsonValue::Array(releases) = value else {
        return Err("Unexpected GitHub releases response.".to_string());
    };
    let mut out = Vec::new();
    for release in releases {
        let Some(obj) = release.as_object() else {
            continue;
        };
        if obj.get("draft").and_then(JsonValue::as_bool) == Some(true) {
            continue;
        }
        let Some(tag) = obj.get("tag_name").and_then(JsonValue::as_str) else {
            continue;
        };
        let Some(assets) = obj.get("assets").and_then(JsonValue::as_array) else {
            continue;
        };
        let mut archive: Option<(String, String, u64)> = None;
        let mut checksums: Vec<(String, String)> = Vec::new();
        for asset in assets {
            let Some(aobj) = asset.as_object() else {
                continue;
            };
            let Some(name) = aobj.get("name").and_then(JsonValue::as_str) else {
                continue;
            };
            let Some(url) = aobj
                .get("browser_download_url")
                .and_then(JsonValue::as_str)
            else {
                continue;
            };
            if !url.starts_with("https://") {
                continue;
            }
            let size = aobj.get("size").and_then(JsonValue::as_u64).unwrap_or(0);
            let lower = name.to_ascii_lowercase();
            if lower.ends_with(".sha512sum") || lower.ends_with(".sha256sum") {
                checksums.push((name.to_string(), url.to_string()));
            } else if archive.is_none() && is_archive_asset(name) {
                archive = Some((name.to_string(), url.to_string(), size));
            }
        }
        let Some((asset_name, download_url, size_bytes)) = archive else {
            continue;
        };
        let stem = asset_name
            .strip_suffix(".tar.gz")
            .or_else(|| asset_name.strip_suffix(".tar.xz"))
            .or_else(|| asset_name.strip_suffix(".tar.zst"))
            .unwrap_or(&asset_name);
        let checksum_url = checksums
            .into_iter()
            .find(|(name, _)| name.starts_with(stem))
            .map(|(_, url)| url);
        out.push(ReleaseAsset {
            tag: tag.to_string(),
            asset_name,
            download_url,
            checksum_url,
            size_bytes,
        });
    }
    Ok(out)
}

// --- Minimal pure-Rust JSON parser (no external crate dependency) ----------

#[derive(Debug)]
enum JsonValue {
    Null,
    Bool(bool),
    Number(u64),
    String(String),
    Array(Vec<JsonValue>),
    Object(BTreeMap<String, JsonValue>),
}

impl JsonValue {
    fn as_object(&self) -> Option<&BTreeMap<String, JsonValue>> {
        match self {
            Self::Object(map) => Some(map),
            _ => None,
        }
    }

    fn as_array(&self) -> Option<&[JsonValue]> {
        match self {
            Self::Array(items) => Some(items),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(text) => Some(text),
            _ => None,
        }
    }

    fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(value) => Some(*value),
            _ => None,
        }
    }

    fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Number(value) => Some(*value),
            _ => None,
        }
    }
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse(&mut self) -> Result<JsonValue, String> {
        self.skip_ws();
        match self.peek() {
            Some(b'{') => self.parse_object(),
            Some(b'[') => self.parse_array(),
            Some(b'"') => self.parse_string().map(JsonValue::String),
            Some(b't') => self.expect_literal(b"true").map(|()| JsonValue::Bool(true)),
            Some(b'f') => self
                .expect_literal(b"false")
                .map(|()| JsonValue::Bool(false)),
            Some(b'n') => self.expect_literal(b"null").map(|()| JsonValue::Null),
            Some(b'-' | b'0'..=b'9') => self.parse_number().map(JsonValue::Number),
            other => Err(format!("Unexpected JSON token at {}: {other:?}", self.pos)),
        }
    }

    fn expect_literal(&mut self, lit: &[u8]) -> Result<(), String> {
        if self.bytes.get(self.pos..self.pos + lit.len()) == Some(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err(format!("Invalid JSON literal at {}", self.pos))
        }
    }

    fn parse_number(&mut self) -> Result<u64, String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        while let Some(b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-') = self.peek() {
            self.pos += 1;
        }
        let text = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| "Invalid UTF-8 in number".to_string())?;
        Ok(text.parse::<u64>().unwrap_or(0))
    }

    fn parse_string(&mut self) -> Result<String, String> {
        if self.peek() != Some(b'"') {
            return Err(format!("Expected '\"' at {}", self.pos));
        }
        self.pos += 1;
        let mut out = String::new();
        while let Some(&b) = self.bytes.get(self.pos) {
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    let Some(&esc) = self.bytes.get(self.pos) else {
                        return Err("Truncated JSON escape".to_string());
                    };
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let Some(hex) = self.bytes.get(self.pos..self.pos + 4) else {
                                return Err("Truncated \\u escape".to_string());
                            };
                            self.pos += 4;
                            let code = std::str::from_utf8(hex)
                                .ok()
                                .and_then(|s| u32::from_str_radix(s, 16).ok())
                                .unwrap_or(u32::from('?'));
                            out.push(char::from_u32(code).unwrap_or('?'));
                        }
                        _ => return Err(format!("Unknown JSON escape at {}", self.pos)),
                    }
                }
                _ => {
                    // Decode UTF-8 multi-byte sequences cleanly.
                    let start = self.pos - 1;
                    while self.pos < self.bytes.len() && (self.bytes[self.pos] & 0xc0) == 0x80 {
                        self.pos += 1;
                    }
                    let ch = std::str::from_utf8(&self.bytes[start..self.pos])
                        .map_err(|_| "Invalid UTF-8 in JSON string".to_string())?;
                    out.push_str(ch);
                }
            }
        }
        Err("Unterminated JSON string".to_string())
    }

    fn parse_array(&mut self) -> Result<JsonValue, String> {
        self.pos += 1;
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonValue::Array(items));
        }
        loop {
            items.push(self.parse()?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonValue::Array(items));
                }
                _ => return Err(format!("Expected ',' or ']' at {}", self.pos)),
            }
        }
    }

    fn parse_object(&mut self) -> Result<JsonValue, String> {
        self.pos += 1;
        let mut map = BTreeMap::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonValue::Object(map));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(format!("Expected ':' at {}", self.pos));
            }
            self.pos += 1;
            let val = self.parse()?;
            map.insert(key, val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonValue::Object(map));
                }
                _ => return Err(format!("Expected ',' or '}}' at {}", self.pos)),
            }
        }
    }
}

/// Data directory used by `umu-run` (`$XDG_DATA_HOME/umu` or `~/.local/share/umu`).
#[must_use]
pub fn umu_data_dir(home: &Path) -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
        let path = PathBuf::from(xdg);
        if path.is_absolute() {
            return path.join("umu");
        }
    }
    home.join(".local/share/umu")
}

/// Reads the `steamrt4` version string from `VERSIONS.txt` inside a runtime dir.
#[must_use]
pub fn steamrt4_version(runtime_dir: &Path) -> Option<String> {
    let text = fs::read_to_string(runtime_dir.join("VERSIONS.txt")).ok()?;
    for line in text.lines() {
        let mut cols = line.split_whitespace();
        let name = cols.next()?;
        let version = cols.next()?;
        if name == "steamrt4" && !version.is_empty() {
            return Some(version.to_string());
        }
    }
    None
}

/// Detects whether a valid `steamrt4` runtime is installed in `runtime_dir`.
#[must_use]
pub fn has_valid_steamrt4(runtime_dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(runtime_dir) else {
        return false;
    };
    entries
        .filter_map(Result::ok)
        .any(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("steamrt4_platform_"))
                && entry.path().is_dir()
        })
}

/// Looks for an already-downloaded `steamrt4` runtime in Nadare's Flatpak data
/// or Steam's `SteamLinuxRuntime_4` directory so users can import it locally
/// without re-downloading ~700 MB.
#[must_use]
pub fn discover_external_steamrt4(home: &Path) -> Option<(&'static str, PathBuf)> {
    let candidates = [
        (
            "Nadare",
            home.join(".var/app/io.github.frostlinuxdev.Nadare/data/nadare/umu-runtime/umu/steamrt4"),
        ),
        (
            "Steam",
            home.join(".local/share/Steam/steamapps/common/SteamLinuxRuntime_4"),
        ),
    ];
    for (label, path) in candidates {
        if has_valid_steamrt4(&path) {
            return Some((label, path));
        }
    }
    None
}

/// Builds a streaming command that downloads or updates `umu-run`'s `steamrt4`
/// runtime into `$XDG_DATA_HOME/umu/steamrt4`.
#[must_use]
pub fn umu_update_command(umu_run: &Path, proton_dir: &Path, temp_prefix: &Path) -> Command {
    Command::new(
        "env",
        vec![
            OsString::from("UMU_RUNTIME_UPDATE=1"),
            OsString::from("GAMEID=umu-default"),
            OsString::from(format!("WINEPREFIX={}", temp_prefix.display())),
            OsString::from(format!("PROTONPATH={}", proton_dir.display())),
            OsString::from("PROTON_VERB=waitforexitandrun"),
            umu_run.as_os_str().to_os_string(),
            OsString::from("cmd.exe"),
            OsString::from("/c"),
            OsString::from("exit"),
            OsString::from("0"),
        ],
    )
}

/// Builds a streaming command that copies an existing `steamrt4` directory into
/// `umu`'s cache directory.
#[must_use]
pub fn import_steamrt4_command(source: &Path, dest: &Path) -> Command {
    let parent = dest
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| dest.to_path_buf());
    Command::new(
        "sh",
        vec![
            OsString::from("-c"),
            OsString::from(
                "set -e; src=\"$1\"; dst=\"$2\"; parent=\"$3\"; \
                 echo \"Importing steamrt4 from $src ...\"; \
                 mkdir -p \"$parent\"; \
                 rm -rf \"$dst\"; \
                 cp -a \"$src\" \"$dst\"; \
                 echo \"Imported steamrt4 to $dst\"",
            ),
            OsString::from("delima-win-umu-import"),
            source.as_os_str().to_os_string(),
            dest.as_os_str().to_os_string(),
            parent.into_os_string(),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_github_releases_and_pairs_checksum() {
        let json = r#"[
            {
                "tag_name": "GE-Proton10-4",
                "draft": false,
                "assets": [
                    {
                        "name": "GE-Proton10-4.sha512sum",
                        "browser_download_url": "https://github.com/test/GE-Proton10-4.sha512sum",
                        "size": 148
                    },
                    {
                        "name": "GE-Proton10-4.tar.gz",
                        "browser_download_url": "https://github.com/test/GE-Proton10-4.tar.gz",
                        "size": 524288000
                    }
                ]
            },
            {
                "tag_name": "draft-1",
                "draft": true,
                "assets": [
                    {
                        "name": "draft-1.tar.gz",
                        "browser_download_url": "https://github.com/test/draft-1.tar.gz",
                        "size": 10
                    }
                ]
            },
            {
                "tag_name": "GE-Proton9-27",
                "draft": false,
                "assets": [
                    {
                        "name": "GE-Proton9-27-aarch64.tar.gz",
                        "browser_download_url": "https://github.com/test/arm.tar.gz",
                        "size": 100
                    },
                    {
                        "name": "GE-Proton9-27.tar.gz",
                        "browser_download_url": "https://github.com/test/GE-Proton9-27.tar.gz",
                        "size": 400000000
                    }
                ]
            }
        ]"#;
        let releases = parse_releases_json(json).expect("valid releases json");
        assert_eq!(releases.len(), 2);
        assert_eq!(releases[0].tag, "GE-Proton10-4");
        assert_eq!(
            releases[0].checksum_url.as_deref(),
            Some("https://github.com/test/GE-Proton10-4.sha512sum")
        );
        assert_eq!(releases[1].tag, "GE-Proton9-27");
        assert_eq!(releases[1].asset_name, "GE-Proton9-27.tar.gz");
        assert_eq!(releases[1].checksum_url, None);
    }

    #[test]
    fn install_command_passes_arguments_positionally() {
        let release = ReleaseAsset {
            tag: "GE-Proton10-4".into(),
            asset_name: "GE-Proton10-4.tar.gz".into(),
            download_url: "https://example.com/a.tar.gz".into(),
            checksum_url: Some("https://example.com/a.sha512sum".into()),
            size_bytes: 1234,
        };
        let cmd = install_command(&release, Path::new("/tmp/compat"));
        assert_eq!(cmd.program, "sh");
        assert_eq!(cmd.args.last().unwrap(), "https://example.com/a.sha512sum");
    }

    #[test]
    fn dw_proton_uses_accessible_github_mirror() {
        assert!(
            RunnerSource::DwProton
                .api_url()
                .contains("dawn-winery/dwproton-mirror/releases")
        );
        assert!(RunnerSource::GeProton.api_url().starts_with("https://api.github.com/"));
        assert!(RunnerSource::ProtonCachyOs.api_url().starts_with("https://api.github.com/"));
    }

    #[test]
    fn remove_refuses_builds_outside_install_root() {
        let root = std::env::temp_dir().join(format!("delima-rm-test-{}", std::process::id()));
        let inside = root.join("GE-Proton10-4");
        let outside = std::env::temp_dir().join(format!("delima-rm-out-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
        fs::create_dir_all(&inside).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let outside_build = ProtonBuild {
            name: "sys".into(),
            path: outside.clone(),
        };
        assert!(!is_removable_build(&outside_build, &root));
        assert!(remove_installed_build(&outside_build, &root).is_err());
        assert!(outside.is_dir());

        let inside_build = ProtonBuild {
            name: "GE-Proton10-4".into(),
            path: inside.clone(),
        };
        assert!(is_removable_build(&inside_build, &root));
        remove_installed_build(&inside_build, &root).unwrap();
        assert!(!inside.exists());

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    }
}
