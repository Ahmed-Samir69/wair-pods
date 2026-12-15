//! The user's Windows display language, as the C# `NativeUi.UserUiLanguage` reads it, and lists
//! joined as a language writes them.

use std::ffi::{CString, c_void};
use std::sync::OnceLock;

use windows_sys::Win32::Globalization::{GetUserDefaultLocaleName, GetUserPreferredUILanguages, MUI_LANGUAGE_NAME};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};

/// The first preferred display language ("it-IT"), else the user's locale; empty if neither.
pub fn user_ui_language() -> String {
    let mut buffer = [0u16; 256];
    let mut count = 0u32;
    let mut len = buffer.len() as u32;
    // SAFETY: the buffer holds `len` wide characters.
    let ok = unsafe { GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, buffer.as_mut_ptr(), &mut len) };
    if ok != 0 && len > 1 {
        return first(&buffer);
    }
    // SAFETY: LOCALE_NAME_MAX_LENGTH is 85.
    let n = unsafe { GetUserDefaultLocaleName(buffer.as_mut_ptr(), 85) };
    if n > 1 { first(&buffer) } else { String::new() }
}

/// The first string of a NUL-separated list.
fn first(buffer: &[u16]) -> String {
    let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..end])
}

/// Joins `items` as `language` ("it-IT") writes a list: "a, b e c", "a, b, and c". Windows' ICU
/// does it, as `Intl.ListFormat` did in the TS interface; commas alone where ICU is missing.
pub fn join_list(language: &str, items: &[String]) -> String {
    if items.len() < 2 {
        return items.concat();
    }
    icu().and_then(|icu| icu.join(language, items)).unwrap_or_else(|| items.join(", "))
}

type ListOpen = unsafe extern "C" fn(locale: *const u8, status: *mut i32) -> *mut c_void;
type ListFormat = unsafe extern "C" fn(
    formatter: *const c_void,
    strings: *const *const u16,
    lengths: *const i32,
    count: i32,
    result: *mut u16,
    capacity: i32,
    status: *mut i32,
) -> i32;
type ListClose = unsafe extern "C" fn(formatter: *mut c_void);

/// `ulistfmt_*` from icu.dll (Windows 10 1903 and later).
struct Icu {
    open: ListOpen,
    format: ListFormat,
    close: ListClose,
}

/// ICU's U_BUFFER_OVERFLOW_ERROR; errors are positive, warnings negative.
const BUFFER_OVERFLOW: i32 = 15;

fn icu() -> Option<&'static Icu> {
    static ICU: OnceLock<Option<Icu>> = OnceLock::new();
    ICU.get_or_init(|| {
        let name: Vec<u16> = "icu.dll\0".encode_utf16().collect();
        // SAFETY: a NUL-terminated name; System32 only. The library stays loaded for the process.
        let lib = unsafe { LoadLibraryExW(name.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
        if lib.is_null() {
            log::warn!("language: icu.dll not loaded; lists use commas");
            return None;
        }
        // SAFETY: the names are NUL-terminated; the functions have ICU's C signatures above.
        unsafe {
            let open = GetProcAddress(lib, c"ulistfmt_open".as_ptr().cast())?;
            let format = GetProcAddress(lib, c"ulistfmt_format".as_ptr().cast())?;
            let close = GetProcAddress(lib, c"ulistfmt_close".as_ptr().cast())?;
            Some(Icu {
                open: std::mem::transmute::<unsafe extern "system" fn() -> isize, ListOpen>(open),
                format: std::mem::transmute::<unsafe extern "system" fn() -> isize, ListFormat>(format),
                close: std::mem::transmute::<unsafe extern "system" fn() -> isize, ListClose>(close),
            })
        }
    })
    .as_ref()
}

impl Icu {
    fn join(&self, language: &str, items: &[String]) -> Option<String> {
        // ICU's locale ids use underscores.
        let locale = CString::new(language.replace('-', "_")).ok()?;
        let wide: Vec<Vec<u16>> = items.iter().map(|s| s.encode_utf16().collect()).collect();
        let pointers: Vec<*const u16> = wide.iter().map(|w| w.as_ptr()).collect();
        let lengths: Vec<i32> = wide.iter().map(|w| i32::try_from(w.len()).unwrap_or(i32::MAX)).collect();
        let count = i32::try_from(items.len()).ok()?;
        let mut status = 0;
        // SAFETY: a NUL-terminated locale id; the formatter is closed below.
        let formatter = unsafe { (self.open)(locale.as_ptr().cast(), &mut status) };
        if formatter.is_null() || status > 0 {
            return None;
        }
        let mut out = vec![0u16; 256];
        let mut joined = None;
        for _ in 0..2 {
            status = 0;
            let capacity = i32::try_from(out.len()).ok()?;
            // SAFETY: `count` strings with their lengths; `out` holds `capacity` code units.
            let n = unsafe { (self.format)(formatter, pointers.as_ptr(), lengths.as_ptr(), count, out.as_mut_ptr(), capacity, &mut status) };
            let n = usize::try_from(n).unwrap_or(0);
            if status == BUFFER_OVERFLOW {
                out = vec![0u16; n + 1];
                continue;
            }
            if status <= 0 {
                joined = Some(String::from_utf16_lossy(&out[..n.min(out.len())]));
            }
            break;
        }
        // SAFETY: opened above, closed once.
        unsafe { (self.close)(formatter) };
        joined
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn joins_lists_as_the_language_writes_them() {
        let items = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(super::join_list("it-IT", &items(&["a", "b", "c"])), "a, b e c");
        assert_eq!(super::join_list("en-US", &items(&["a", "b", "c"])), "a, b, and c");
        assert_eq!(super::join_list("de-DE", &items(&["a", "b"])), "a und b");
        assert_eq!(super::join_list("es-419", &items(&["a", "b"])), "a y b");
        assert_eq!(super::join_list("it-IT", &items(&["a"])), "a");
        assert_eq!(super::join_list("it-IT", &[]), "");
    }

    #[test]
    fn reads_a_language_tag() {
        let tag = super::user_ui_language();
        assert!(tag.len() >= 2 && tag.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'), "{tag:?}");
    }
}
