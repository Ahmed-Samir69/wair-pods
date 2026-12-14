//! The interface's words, from the C# app's `locales\<code>.json` files (`Localization.cs`):
//! the language the settings name, or Windows' display language for "system", with English
//! behind every missing label.

use std::path::PathBuf;
use std::sync::RwLock;

use wair_core::locale::{Locales, ResolvedLocale};

static LOCALE: RwLock<Option<ResolvedLocale>> = RwLock::new(None);

/// `locales` next to the executable (installed), else the repository's (development).
fn locales_dir() -> Option<PathBuf> {
    let installed = std::env::current_exe().ok()?.parent()?.join("locales");
    if installed.is_dir() {
        return Some(installed);
    }
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../src/WPods/locales");
    repo.is_dir().then_some(repo)
}

/// Loads the translation for `choice` ("system" or a code like "it-IT").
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
    let resolved = locales.resolve(choice, &wair_win::language::user_ui_language());
    log::info!("i18n: {} ({} labels)", resolved.code, resolved.labels.len());
    *LOCALE.write().unwrap_or_else(|e| e.into_inner()) = Some(resolved);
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
