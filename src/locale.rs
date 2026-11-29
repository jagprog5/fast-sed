//! Locale setup through the C library. glibc's regex engine depends on the
//! locale set here; the replacement case conversions (\U \L \u \l) use the
//! C library's towupper/towlower like GNU sed.
//!
//! In a UTF-8 locale text is decoded as UTF-8 for `y` and case conversion;
//! in any other locale every byte is one character.

use std::os::raw::{c_char, c_int};
use std::sync::atomic::{AtomicBool, Ordering};

extern "C" {
    fn setlocale(category: c_int, locale: *const c_char) -> *mut c_char;
    fn nl_langinfo(item: c_int) -> *const c_char;
    fn towlower(wc: u32) -> u32;
    fn towupper(wc: u32) -> u32;
    fn btowc(c: c_int) -> u32;
    fn wctob(c: u32) -> c_int;
}

const LC_ALL: c_int = 6;
const CODESET: c_int = 14;

static UTF8: AtomicBool = AtomicBool::new(true);

/// Initialise the locale from the environment (LC_ALL, LC_CTYPE, LANG).
pub fn init() {
    unsafe {
        let empty = b"\0";
        let r = setlocale(LC_ALL, empty.as_ptr() as *const c_char);
        let utf8 = if r.is_null() {
            // Invalid locale settings: glibc stays in the C locale.
            false
        } else {
            let cs = nl_langinfo(CODESET);
            if cs.is_null() {
                false
            } else {
                let s = std::ffi::CStr::from_ptr(cs).to_bytes();
                s.eq_ignore_ascii_case(b"UTF-8") || s.eq_ignore_ascii_case(b"utf8")
            }
        };
        UTF8.store(utf8, Ordering::Relaxed);
    }
}

#[inline]
pub fn utf8() -> bool {
    UTF8.load(Ordering::Relaxed)
}

/// Case conversion for \U \L \u \l in replacements. In single-byte
/// locales GNU sed goes through btowc()/wctob(), which turns bytes that are
/// not characters of the locale into 0xFF; this is reproduced here.
pub fn repl_case(c: u32, upper: bool) -> u32 {
    if utf8() {
        return unsafe { if upper { towupper(c) } else { towlower(c) } };
    }
    unsafe {
        let wc = btowc(c as c_int);
        if wc == u32::MAX {
            return 0xFF;
        }
        let r = wctob(if upper { towupper(wc) } else { towlower(wc) });
        if r < 0 {
            0xFF
        } else {
            (r & 0xFF) as u32
        }
    }
}
