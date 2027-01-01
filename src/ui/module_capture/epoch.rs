//! The fingerprint of the rewrites, by which a worker cache filled under other ones is found stale.

/// Names the rewrites this binary applies to the assets TIDAL's service worker precaches, which
/// keep the shape their fetching binary gave them. A change drops the worker (`worker_cache`
/// before CEF, `cache_heal.js` after); any edit to the sources below moves it, comments included.
pub(crate) const REWRITE_EPOCH: u64 = fnv1a64(&[
    include_str!("mod.rs"),
    include_str!("cursor.rs"),
    include_str!("exports.rs"),
    include_str!("player.rs"),
    include_str!("react.rs"),
    include_str!("saga.rs"),
    include_str!("../csp_filter.rs"),
]);

/// The epoch as both sides store it in localStorage: Rust before CEF starts, `cache_heal.js` after.
pub(crate) fn epoch_text(epoch: u64) -> String {
    format!("{epoch:016x}")
}

/// FNV-1a over the parts in order, as if they were one string.
const fn fnv1a64(parts: &[&str]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut p = 0;
    while p < parts.len() {
        let bytes = parts[p].as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            hash ^= bytes[i] as u64;
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            i += 1;
        }
        p += 1;
    }
    hash
}

#[cfg(test)]
#[path = "../../../tests/unit/ui/module_capture/epoch.rs"]
mod tests;
