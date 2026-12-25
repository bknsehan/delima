//! Process-localisation catalog and lookup for Tupai applications.
//!
//! Catalogs are plain-text `key = value` files, one per language, loaded from
//! `$XDG_DATA_HOME/delima/locale/<lang>.cat` and a small fallback search path.
//! English is compiled in as the default, so a missing catalog, a missing key
//! or a malformed file still renders English text rather than an empty string
//! or a raw key.
//!
//! The catalog itself is an explicit [`Catalog`] value. A process-wide default
//! (initialised lazily from `locale.conf` / `LC_MESSAGES` / `LANG`) backs the
//! convenience [`tr`] / [`tr_args`] lookups and can be replaced at runtime with
//! [`set_default_catalog`] or refreshed with [`reload`].

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock, RwLock};

/// Built-in English catalog; always available regardless of installed files.
const BUILTIN_ENGLISH: &str = include_str!("../../../assets/locale/en.cat");

/// Text returned when a key exists in neither the active catalog nor English.
const UNKNOWN_TEXT: &str = "Untranslated";

/// Locale catalog directory override, mostly useful for tests and staging.
const LOCALE_DIR_ENV: &str = "DELIMA_LOCALE_DIR";

/// One language's translations.
///
/// Entries only override keys known to the built-in English catalog; unknown
/// keys in a file are skipped. Lookups fall back to English and finally to a
/// non-empty, non-key placeholder.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Catalog {
    language: String,
    entries: HashMap<String, String>,
}

impl Default for Catalog {
    fn default() -> Self {
        Self::english()
    }
}

impl Catalog {
    /// The built-in English catalog.
    #[must_use]
    pub fn english() -> Self {
        Self {
            language: "en".to_string(),
            entries: HashMap::new(),
        }
    }

    /// Parses catalog text for `language`.
    ///
    /// Comments start with `#`; malformed lines, empty keys/values and keys
    /// not present in the built-in English catalog are skipped.
    #[must_use]
    pub fn parse(language: &str, text: &str) -> Self {
        let language = normalize_language(language).unwrap_or_else(|| "en".to_string());
        let mut entries = HashMap::new();
        let known = english_map();
        // A UTF-8 BOM on the first line would otherwise make the first key
        // unknown and silently drop that translation.
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim();
            let value = value.trim();
            if key.is_empty() || value.is_empty() || !known.contains_key(key) {
                continue;
            }
            entries.insert(key.to_string(), value.to_string());
        }
        Self { language, entries }
    }

    /// Loads `<lang>.cat` from the standard search path.
    #[must_use]
    pub fn load(language: &str) -> Self {
        Self::load_from_dirs(language, &locale_dirs())
    }

    /// Loads `<lang>.cat` from an explicit directory list, first match wins.
    ///
    /// A missing or unreadable file yields a catalog with no overrides, so
    /// every lookup still resolves to English.
    #[must_use]
    pub fn load_from_dirs(language: &str, dirs: &[PathBuf]) -> Self {
        let language = normalize_language(language).unwrap_or_else(|| "en".to_string());
        for dir in dirs {
            let path = dir.join(format!("{language}.cat"));
            if let Ok(text) = fs::read_to_string(&path) {
                return Self::parse(&language, &text);
            }
        }
        Self {
            language,
            entries: HashMap::new(),
        }
    }

    /// Active language code of this catalog.
    #[must_use]
    pub fn language(&self) -> &str {
        &self.language
    }

    /// Looks up `key`, falling back to English and then a safe placeholder.
    #[must_use]
    pub fn lookup(&self, key: &str) -> String {
        if let Some(value) = self.entries.get(key) {
            if !value.is_empty() {
                return value.clone();
            }
        }
        if let Some(value) = english(key) {
            return value.to_string();
        }
        self.entries
            .get("i18n.missing")
            .cloned()
            .or_else(|| english("i18n.missing").map(str::to_string))
            .unwrap_or_else(|| UNKNOWN_TEXT.to_string())
    }

    /// Looks up `key` and substitutes `{name}` placeholders from `args`.
    #[must_use]
    pub fn lookup_args(&self, key: &str, args: &[(&str, &str)]) -> String {
        substitute(&self.lookup(key), args)
    }
}

fn english_map() -> &'static HashMap<String, String> {
    static ENGLISH: LazyLock<HashMap<String, String>> = LazyLock::new(|| {
        let mut entries = HashMap::new();
        for raw in BUILTIN_ENGLISH.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim();
            let value = value.trim();
            if key.is_empty() || value.is_empty() {
                continue;
            }
            entries.insert(key.to_string(), value.to_string());
        }
        entries
    });
    &ENGLISH
}

/// Built-in English text for `key`, if the key is known.
#[must_use]
pub fn english(key: &str) -> Option<&'static str> {
    english_map().get(key).map(String::as_str)
}

/// Replaces `{name}` placeholders in `template` with values from `args`.
///
/// Unknown placeholders are left untouched; an empty argument list returns the
/// template unchanged.
#[must_use]
pub fn substitute(template: &str, args: &[(&str, &str)]) -> String {
    if args.is_empty() {
        return template.to_string();
    }
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let Some(close) = after.find('}') else {
            out.push('{');
            rest = after;
            continue;
        };
        let name = &after[..close];
        if let Some((_, value)) = args.iter().find(|(key, _)| *key == name) {
            out.push_str(value);
        } else {
            out.push('{');
            out.push_str(name);
            out.push('}');
        }
        rest = &after[close + 1..];
    }
    out.push_str(rest);
    out
}

fn default_lock() -> &'static RwLock<Catalog> {
    static DEFAULT: LazyLock<RwLock<Catalog>> =
        LazyLock::new(|| RwLock::new(Catalog::load(&resolve_language())));
    &DEFAULT
}

/// Replaces the process-wide default catalog.
///
/// Intended for tests and for applying a freshly loaded language without a
/// restart. The previous default is dropped.
pub fn set_default_catalog(catalog: Catalog) {
    let lock = default_lock();
    *lock.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = catalog;
}

/// Clones the process-wide default catalog.
#[must_use]
pub fn default_catalog() -> Catalog {
    default_lock()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// Active language code of the process-wide default catalog.
#[must_use]
pub fn current_language() -> String {
    default_lock()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .language()
        .to_string()
}

/// Looks up `key` in the process-wide default catalog.
#[must_use]
pub fn tr(key: &str) -> String {
    default_lock()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .lookup(key)
}

/// Looks up `key` and substitutes named `{name}` arguments.
#[must_use]
pub fn tr_args(key: &str, args: &[(&str, &str)]) -> String {
    default_lock()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .lookup_args(key, args)
}

/// Like [`tr`], but returns a `&'static str` so legacy APIs can keep their
/// signatures.
///
/// Results are interned into a fixed static slot table (page titles per loaded
/// language are far below its capacity); the pool is bounded and never leaks
/// per call.
#[must_use]
pub fn tr_static(key: &str) -> &'static str {
    // 156 built-in keys x a handful of languages plus page titles stays well
    // below this; the old 512-slot pool overflowed after ~3 languages and
    // silently fell back to English for later translations.
    const SLOT_COUNT: usize = 2048;
    static SLOTS: [OnceLock<String>; SLOT_COUNT] = [const { OnceLock::new() }; SLOT_COUNT];
    static INTERN_LOCK: Mutex<()> = Mutex::new(());
    let text = tr(key);
    let _guard = INTERN_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for slot in &SLOTS {
        if let Some(existing) = slot.get() {
            if existing == &text {
                return existing.as_str();
            }
        } else {
            let _ = slot.set(text);
            return slot.get().map_or(UNKNOWN_TEXT, String::as_str);
        }
    }
    // Only reachable if a custom catalog exceeds the fixed pool.
    english(key).unwrap_or(UNKNOWN_TEXT)
}

/// Normalises a locale/language value to a bare lowercase language code.
///
/// `id_ID.UTF-8` → `id`, `es_ES@euro` → `es`, `C.UTF-8`/`POSIX` → `en`.
/// Returns `None` for an empty value.
#[must_use]
pub fn normalize_language(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let base = trimmed.split('@').next().unwrap_or(trimmed);
    let base = base.split('.').next().unwrap_or(base);
    let primary = base
        .split(['_', '-'])
        .next()
        .unwrap_or(base)
        .trim()
        .to_ascii_lowercase();
    if primary.is_empty() {
        return None;
    }
    if primary == "c" || primary == "posix" {
        return Some("en".to_string());
    }
    Some(primary)
}

fn language_from_conf_text(text: &str) -> Option<String> {
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        if !matches!(key.as_str(), "language" | "lang" | "lc_messages") {
            continue;
        }
        if let Some(language) = normalize_language(value) {
            return Some(language);
        }
    }
    None
}

/// Resolves a language from explicit values in priority order:
/// `locale.conf` → `LC_MESSAGES` → `LANG` → `en`.
#[must_use]
pub fn resolve_language_from(
    conf_text: Option<&str>,
    lc_messages: Option<&str>,
    lang: Option<&str>,
) -> String {
    if let Some(text) = conf_text {
        if let Some(language) = language_from_conf_text(text) {
            return language;
        }
    }
    if let Some(language) = lc_messages.and_then(normalize_language) {
        return language;
    }
    if let Some(language) = lang.and_then(normalize_language) {
        return language;
    }
    "en".to_string()
}

/// Path of `locale.conf`: `$XDG_CONFIG_HOME/delima/locale.conf`, else
/// `$HOME/.config/delima/locale.conf`.
#[must_use]
pub fn locale_conf_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".config"))
        })
        .unwrap_or_else(|| PathBuf::from(".config"));
    base.join("delima").join("locale.conf")
}

/// Reads the language from an explicit `locale.conf` path.
#[must_use]
pub fn read_locale_conf(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    language_from_conf_text(&text)
}

/// Writes the selected language to the standard `locale.conf` path.
pub fn write_locale_conf(language: &str) -> std::io::Result<PathBuf> {
    let path = locale_conf_path();
    write_locale_conf_to(&path, language)?;
    Ok(path)
}

/// Writes the selected language to an explicit `locale.conf` path atomically.
pub fn write_locale_conf_to(path: &Path, language: &str) -> std::io::Result<()> {
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    let language = normalize_language(language).unwrap_or_else(|| "en".to_string());
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "locale.conf".to_string());
    let temporary = path.with_file_name(format!(".{name}.{}.{serial}.tmp", std::process::id()));
    {
        let mut file = fs::File::create(&temporary)?;
        file.write_all(format!("# DELIMA display language\nlanguage = {language}\n").as_bytes())?;
        file.sync_all()?;
    }
    fs::rename(&temporary, path)?;
    Ok(())
}

fn data_home() -> Option<PathBuf> {
    std::env::var_os("XDG_DATA_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".local/share"))
        })
}

fn data_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("XDG_DATA_DIRS")
        .filter(|value| !value.is_empty())
        .map(|value| {
            std::env::split_paths(&value)
                .filter(|dir| !dir.as_os_str().is_empty())
                .collect()
        })
        .filter(|dirs: &Vec<PathBuf>| !dirs.is_empty())
        .unwrap_or_else(|| {
            vec![
                PathBuf::from("/usr/local/share"),
                PathBuf::from("/usr/share"),
            ]
        });
    for fallback in ["/usr/local/share", "/usr/share"] {
        let path = PathBuf::from(fallback);
        if !dirs.contains(&path) {
            dirs.push(path);
        }
    }
    dirs
}

/// Directories searched for `<lang>.cat`, in priority order:
/// `$DELIMA_LOCALE_DIR`, `$XDG_DATA_HOME/delima/locale`,
/// `$XDG_DATA_DIRS/*/delima/locale`, then the checkout's `assets/locale`.
#[must_use]
pub fn locale_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(dir) = std::env::var_os(LOCALE_DIR_ENV).filter(|value| !value.is_empty()) {
        dirs.push(PathBuf::from(dir));
    }
    if let Some(home) = data_home() {
        dirs.push(home.join("delima").join("locale"));
    }
    for base in data_dirs() {
        dirs.push(base.join("delima").join("locale"));
    }
    dirs.push(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("assets")
            .join("locale"),
    );
    dirs
}

/// Resolves the active language from disk/environment without changing the
/// process-wide default.
#[must_use]
pub fn resolve_language() -> String {
    let conf = fs::read_to_string(locale_conf_path()).ok();
    let lc_messages = std::env::var("LC_MESSAGES").ok();
    let lang = std::env::var("LANG").ok();
    resolve_language_from(conf.as_deref(), lc_messages.as_deref(), lang.as_deref())
}

/// Re-reads the resolved language and catalog, replaces the process-wide
/// default, and returns the active language code.
pub fn reload() -> String {
    let conf_path = locale_conf_path();
    let conf = fs::read_to_string(&conf_path).ok();
    let lc_messages = std::env::var("LC_MESSAGES").ok();
    let lang = std::env::var("LANG").ok();
    reload_with(
        conf.as_deref(),
        lc_messages.as_deref(),
        lang.as_deref(),
        &locale_dirs(),
    )
}

/// [`reload`] with explicit configuration text, environment values and catalog
/// directories. Used by tests and by callers that resolve values themselves.
pub fn reload_with(
    conf_text: Option<&str>,
    lc_messages: Option<&str>,
    lang: Option<&str>,
    dirs: &[PathBuf],
) -> String {
    let language = resolve_language_from(conf_text, lc_messages, lang);
    set_default_catalog(Catalog::load_from_dirs(&language, dirs));
    language
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::MutexGuard;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn lock() -> MutexGuard<'static, ()> {
        TEST_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn temp_dir(name: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!(
            "delima-i18n-{name}-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_valid_catalog_ignores_comments_malformed_and_unknown_keys() {
        let catalog = Catalog::parse(
            "id",
            "\
# komentar
settings.page.input = Bahasa & Keyboard
no_equals_line
= no_key
settings.page.audio =
settings.page.power = Daya
unknown.key = Harus diabaikan
",
        );
        assert_eq!(catalog.language(), "id");
        assert_eq!(catalog.lookup("settings.page.input"), "Bahasa & Keyboard");
        assert_eq!(catalog.lookup("settings.page.power"), "Daya");
        // Unknown key was ignored and still resolves to the safe fallback.
        let unknown = catalog.lookup("unknown.key");
        assert!(!unknown.is_empty());
        assert_ne!(unknown, "unknown.key");
        assert_ne!(unknown, "Harus diabaikan");
    }

    #[test]
    fn missing_catalog_file_falls_back_to_english() {
        let dir = temp_dir("missing");
        let catalog = Catalog::load_from_dirs("zz", std::slice::from_ref(&dir));
        assert_eq!(
            catalog.lookup("settings.page.input"),
            "Language & Keyboard"
        );
        assert_eq!(catalog.lookup("input.clock_24h"), "24-Hour Clock");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_key_falls_back_to_english_not_empty_or_raw_key() {
        let catalog = Catalog::parse("id", "settings.page.input = Bahasa & Keyboard\n");
        assert_eq!(catalog.lookup("settings.page.display"), "Display");
        let unknown = catalog.lookup("definitely.not.a.key");
        assert!(!unknown.is_empty());
        assert_ne!(unknown, "definitely.not.a.key");
    }

    #[test]
    fn substitutes_named_arguments_and_leaves_unknown_placeholders() {
        let catalog = Catalog::parse(
            "id",
            "input.active_layout_status = Tata letak aktif: {name} ({code})\n",
        );
        let rendered = catalog.lookup_args(
            "input.active_layout_status",
            &[("name", "English (US)"), ("code", "us")],
        );
        assert_eq!(rendered, "Tata letak aktif: English (US) (us)");

        let missing = catalog.lookup_args("input.active_layout_status", &[("name", "US")]);
        assert_eq!(missing, "Tata letak aktif: US ({code})");

        // Multiple and repeated placeholders.
        assert_eq!(
            substitute("{a}-{b}-{a}", &[("a", "x"), ("b", "y")]),
            "x-y-x"
        );
        assert_eq!(substitute("plain", &[("a", "x")]), "plain");
    }

    #[test]
    fn resolution_order_is_locale_conf_then_lc_messages_then_lang_then_english() {
        assert_eq!(
            resolve_language_from(Some("language = id\n"), Some("es_ES.UTF-8"), Some("en_US")),
            "id"
        );
        assert_eq!(
            resolve_language_from(Some("# empty\n"), Some("es_ES.UTF-8"), Some("en_US")),
            "es"
        );
        assert_eq!(
            resolve_language_from(None, None, Some("id_ID.UTF-8")),
            "id"
        );
        assert_eq!(resolve_language_from(None, None, None), "en");
        assert_eq!(resolve_language_from(None, Some("C.UTF-8"), Some("id")), "en");
        assert_eq!(
            resolve_language_from(Some("LANG=es_ES.UTF-8\n"), Some("id"), Some("en")),
            "es"
        );
        assert_eq!(normalize_language("es_ES@euro"), Some("es".to_string()));
        assert_eq!(normalize_language("C.UTF-8"), Some("en".to_string()));
        assert_eq!(normalize_language("  "), None);
    }

    #[test]
    fn writes_and_reads_locale_conf_atomically() {
        let dir = temp_dir("conf");
        let path = dir.join("locale.conf");
        write_locale_conf_to(&path, "id").unwrap();
        assert_eq!(read_locale_conf(&path), Some("id".to_string()));
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("language = id"));
        write_locale_conf_to(&path, "es").unwrap();
        assert_eq!(read_locale_conf(&path), Some("es".to_string()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn catalog_parse_accepts_a_leading_utf8_bom() {
        let with_bom = format!("\u{feff}settings.page.input = Bahasa & Keyboard\n");
        let catalog = Catalog::parse("id", &with_bom);
        assert_eq!(catalog.lookup("settings.page.input"), "Bahasa & Keyboard");
        let plain = Catalog::parse("id", "settings.page.input = Plain\n");
        assert_eq!(plain.lookup("settings.page.input"), "Plain");
    }

    #[test]
    fn runtime_reload_applies_catalog_changes_without_restart() {
        let _guard = lock();
        let dir = temp_dir("reload");
        let locale_dir = dir.join("locale");
        fs::create_dir_all(&locale_dir).unwrap();
        fs::write(
            locale_dir.join("id.cat"),
            "settings.page.input = Bahasa & Keyboard\n",
        )
        .unwrap();
        fs::write(
            locale_dir.join("es.cat"),
            "settings.page.input = Idioma y teclado\n",
        )
        .unwrap();
        let dirs = vec![locale_dir];

        let conf = "language = id\n";
        assert_eq!(
            reload_with(Some(conf), None, Some("en_US"), &dirs),
            "id"
        );
        assert_eq!(tr("settings.page.input"), "Bahasa & Keyboard");

        assert_eq!(
            reload_with(Some("language = es\n"), None, Some("en_US"), &dirs),
            "es"
        );
        assert_eq!(tr("settings.page.input"), "Idioma y teclado");

        assert_eq!(
            reload_with(Some("language = en\n"), None, Some("id_ID"), &dirs),
            "en"
        );
        assert_eq!(tr("settings.page.input"), "Language & Keyboard");

        // Restore English for any later test in this binary.
        set_default_catalog(Catalog::english());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn shipped_catalogs_cover_every_english_key_with_placeholders_intact() {
        let dirs = vec![Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("assets")
            .join("locale")];
        for language in ["id", "es"] {
            let catalog = Catalog::load_from_dirs(language, &dirs);
            assert_eq!(catalog.language(), language);
            assert_ne!(
                catalog.lookup("settings.page.input"),
                "Language & Keyboard",
                "{language} should translate the pilot title"
            );
            for raw in BUILTIN_ENGLISH.lines() {
                let line = raw.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                let Some((key, english_value)) = line.split_once('=') else {
                    continue;
                };
                let key = key.trim();
                let english_value = english_value.trim();
                let translated = catalog.lookup(key);
                assert!(!translated.is_empty(), "{language}:{key} is empty");
                for placeholder in placeholders(english_value) {
                    assert!(
                        translated.contains(&placeholder),
                        "{language}:{key} lost placeholder {placeholder}"
                    );
                }
            }
        }
    }

    fn placeholders(template: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut rest = template;
        while let Some(open) = rest.find('{') {
            let after = &rest[open + 1..];
            let Some(close) = after.find('}') else {
                break;
            };
            out.push(after[..close].to_string());
            rest = &after[close + 1..];
        }
        out
    }
}
