//! The interface's words, from the C# app's `locales\<code>.json` files (`Localization.cs`):
//! the language the settings name, or Windows' display language for "system", with English
//! behind every missing label.

use std::path::PathBuf;
use std::sync::RwLock;

use wair_core::locale::{Locales, ResolvedLocale};

static LOCALES: RwLock<Option<Locales>> = RwLock::new(None);
static LOCALE: RwLock<Option<ResolvedLocale>> = RwLock::new(None);

/// `locales` next to the executable (installed), else the repository's (development).
fn locales_dir() -> Option<PathBuf> {
    let installed = std::env::current_exe().ok()?.parent()?.join("locales");
    if installed.is_dir() {
        return Some(installed);
    }
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("locales");
    repo.is_dir().then_some(repo)
}

/// Loads the locale files and picks `choice` ("system" or a code like "it-IT").
pub fn init(choice: &str) {
    let Some(dir) = locales_dir() else {
        log::warn!("i18n: no locales folder; labels show their keys");
        return;
    };
    let Some((locales, skipped)) = Locales::load(&dir) else {
        log::warn!("i18n: no readable locale in {}", dir.display());
        return;
    };
    for s in skipped {
        log::warn!("i18n: skipped {s}");
    }
    *LOCALES.write().unwrap_or_else(|e| e.into_inner()) = Some(locales);
    set(choice);
}

/// Switches to `choice` ("system" or a code); the next frame draws in it.
pub fn set(choice: &str) {
    let locales = LOCALES.read().unwrap_or_else(|e| e.into_inner());
    let Some(locales) = locales.as_ref() else { return };
    let resolved = locales.resolve(choice, &wair_win::language::user_ui_language());
    log::info!("i18n: {} ({} labels)", resolved.code, resolved.labels.len());
    *LOCALE.write().unwrap_or_else(|e| e.into_inner()) = Some(resolved);
}

/// A language the app has: its code, its own name and its English name.
pub struct Language {
    pub code: String,
    pub name: String,
    pub english: String,
}

/// Every language, sorted by code.
pub fn languages() -> Vec<Language> {
    LOCALES.read().unwrap_or_else(|e| e.into_inner()).as_ref().map_or_else(Vec::new, |l| {
        l.files()
            .map(|(code, f)| Language { code: code.to_string(), name: f.original_name.clone(), english: f.eng_name.clone() })
            .collect()
    })
}

/// The label for `key`, or the key itself when it has none.
pub fn t(key: &str) -> String {
    LOCALE.read().unwrap_or_else(|e| e.into_inner()).as_ref().map_or_else(|| key.to_string(), |l| l.text(key).to_string())
}

/// The label for `key` with `{name}` placeholders filled.
pub fn tf(key: &str, vars: &[(&str, &str)]) -> String {
    match LOCALE.read().unwrap_or_else(|e| e.into_inner()).as_ref() {
        Some(l) => l.format(key, vars),
        None => wair_core::locale::fill(key, vars),
    }
}

/// `items` joined as the interface language writes a list ("a, b e c"), as the TS interface's
/// `Intl.ListFormat` did.
pub fn list(items: &[String]) -> String {
    let code = LOCALE.read().unwrap_or_else(|e| e.into_inner()).as_ref().map(|l| l.code.clone()).unwrap_or_default();
    wair_win::language::join_list(if code.is_empty() { "en-US" } else { &code }, items)
}

/// The interface language writes decimals with a comma (its CLDR decimal mark), as the TS
/// interface's `Intl.NumberFormat` did.
pub fn decimal_comma() -> bool {
    let code = LOCALE.read().unwrap_or_else(|e| e.into_inner()).as_ref().map(|l| l.code.clone()).unwrap_or_default();
    if matches!(code.as_str(), "es-419" | "es-US") {
        return false;
    }
    let language = code.split('-').next().unwrap_or_default();
    matches!(
        language,
        "bg" | "ca" | "cs" | "da" | "de" | "el" | "es" | "fi" | "fr" | "hr" | "hu" | "id" | "it" | "kk" | "lt" | "nb" | "nl" | "pl" | "pt"
            | "ro" | "sk" | "sl" | "sv" | "tr" | "uk" | "vi"
    )
}
