//! Reads CEF string collections without the leaks of cef 158.1.0: its readers never free the copy
//! CEF hands out for each string, and its multimap `Drop` clears the map instead of freeing it.
//! Remove once a published `cef` carries https://github.com/tauri-apps/cef-rs/pull/516.

use cef::{CefString, CefStringMultimap, sys};

/// A string CEF copied into our `cef_string_t`: ours to free.
struct CopiedString(sys::_cef_string_utf16_t);

impl CopiedString {
    fn new() -> Self {
        // SAFETY: a `cef_string_utf16_t` is a pointer, a length and an optional destructor; all
        // zero is the empty string CEF's getters fill in.
        Self(unsafe { std::mem::zeroed() })
    }

    fn as_mut_ptr(&mut self) -> *mut sys::_cef_string_utf16_t {
        &mut self.0
    }

    fn text(&self) -> String {
        CefString::from(std::ptr::from_ref(&self.0)).to_string()
    }
}

impl Drop for CopiedString {
    fn drop(&mut self) {
        // SAFETY: `self.0` is still zeroed or holds a copy CEF made with its own destructor, which
        // clear runs once before zeroing the struct.
        unsafe { sys::cef_string_utf16_clear(&mut self.0) }
    }
}

/// The strings of a list CEF lent us; empty for a null list.
pub(crate) fn string_list_values(list: *mut sys::_cef_string_list_t) -> Vec<String> {
    if list.is_null() {
        return Vec::new();
    }
    // SAFETY: `list` is non-null and lent by CEF for the callback this runs in.
    let size = unsafe { sys::cef_string_list_size(list) };
    let mut values = Vec::with_capacity(size);
    for index in 0..size {
        let mut value = CopiedString::new();
        // SAFETY: `index` is below the list's size, and `value` is a zeroed string we own.
        if unsafe { sys::cef_string_list_value(list, index, value.as_mut_ptr()) } > 0 {
            values.push(value.text());
        }
    }
    values
}

/// A header multimap allocated by us and freed by us.
pub(crate) struct HeaderMap {
    raw: *mut sys::_cef_string_multimap_t,
}

impl HeaderMap {
    pub(crate) fn new() -> Option<Self> {
        // SAFETY: allocation takes no argument; a null result is refused here.
        let raw = unsafe { sys::cef_string_multimap_alloc() };
        (!raw.is_null()).then_some(Self { raw })
    }

    /// Every entry in the map's order, or `None` when one cannot be read: a caller rewriting the
    /// map would otherwise drop it unnoticed.
    pub(crate) fn entries(&self) -> Option<Vec<(String, String)>> {
        // SAFETY: `self.raw` is the live map allocated in `new`, freed only by `Drop`.
        let size = unsafe { sys::cef_string_multimap_size(self.raw) };
        let mut entries = Vec::with_capacity(size);
        for index in 0..size {
            let (mut key, mut value) = (CopiedString::new(), CopiedString::new());
            // SAFETY: as above, `index` is below the map's size and both strings are zeroed ones
            // we own.
            let read = unsafe {
                sys::cef_string_multimap_key(self.raw, index, key.as_mut_ptr()) > 0
                    && sys::cef_string_multimap_value(self.raw, index, value.as_mut_ptr()) > 0
            };
            if !read {
                return None;
            }
            entries.push((key.text(), value.text()));
        }
        Some(entries)
    }

    pub(crate) fn append(&mut self, key: &str, value: &str) -> bool {
        let (key, value) = (CefString::from(key), CefString::from(value));
        // SAFETY: `self.raw` is the live map; CEF copies both strings, which outlive the call.
        unsafe { sys::cef_string_multimap_append(self.raw, (&key).into(), (&value).into()) != 0 }
    }

    /// Lends the map to a cef-rs call through a borrowing view, whose `Drop` frees nothing.
    pub(crate) fn with_cef<R>(&mut self, f: impl FnOnce(&mut CefStringMultimap) -> R) -> R {
        f(&mut CefStringMultimap::from(self.raw))
    }
}

impl Drop for HeaderMap {
    fn drop(&mut self) {
        // SAFETY: `self.raw` came from `cef_string_multimap_alloc` and is freed only here.
        unsafe { sys::cef_string_multimap_free(self.raw) }
    }
}
