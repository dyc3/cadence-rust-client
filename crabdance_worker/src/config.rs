//! Process-level worker configuration.
//!
//! Mirrors Go's package-level worker globals (`stickyCacheSize`,
//! `binaryChecksum`) that are configured once per process and consumed by every
//! worker started afterwards. The public setters live on the `worker` module for
//! API parity (`worker::set_sticky_workflow_cache_size` /
//! `worker::set_binary_checksum`); this module owns the backing state and the
//! resolution logic.

use std::sync::{Mutex, OnceLock};

use md5::{Digest, Md5};

/// Default sticky workflow cache size when nothing overrides it (Go's
/// `defaultStickyCacheSize`).
pub const DEFAULT_STICKY_CACHE_SIZE: usize = 10_000;

fn sticky_cache_size_cell() -> &'static Mutex<Option<usize>> {
    static CELL: OnceLock<Mutex<Option<usize>>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(None))
}

/// Install a process-wide sticky workflow cache size. Consumed by workers started
/// afterwards (see [`sticky_workflow_cache_size`]); already-running workers keep
/// the cache they built. An explicit `0` is preserved (it disables caching) and
/// is distinct from "never set". Mirrors Go's `SetStickyWorkflowCacheSize`.
pub fn set_sticky_workflow_cache_size(cache_size: usize) {
    *sticky_cache_size_cell().lock().unwrap() = Some(cache_size);
}

/// The process-wide sticky cache size, or `None` when no override was installed.
pub fn sticky_workflow_cache_size() -> Option<usize> {
    *sticky_cache_size_cell().lock().unwrap()
}

fn binary_checksum_override_cell() -> &'static Mutex<Option<String>> {
    static CELL: OnceLock<Mutex<Option<String>>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(None))
}

/// Install a process-wide binary checksum sent on decision-task responses.
/// Mirrors Go's `SetBinaryChecksum`.
pub fn set_binary_checksum(checksum: impl Into<String>) {
    *binary_checksum_override_cell().lock().unwrap() = Some(checksum.into());
}

/// The explicitly-set process-wide binary checksum, or `None` when unset.
pub fn binary_checksum_override() -> Option<String> {
    binary_checksum_override_cell().lock().unwrap().clone()
}

/// The default binary checksum: a hex-encoded md5 of the running executable,
/// computed once and cached. Mirrors Go's `getBinaryChecksum` fallback. Returns
/// an empty string if the executable cannot be read.
pub fn default_binary_checksum() -> String {
    static DEFAULT: OnceLock<String> = OnceLock::new();
    DEFAULT
        .get_or_init(|| compute_binary_checksum().unwrap_or_default())
        .clone()
}

/// Resolve the effective binary checksum: the explicit override if set, else the
/// computed default. Mirrors Go's `getBinaryChecksum`.
pub fn binary_checksum() -> String {
    binary_checksum_override().unwrap_or_else(default_binary_checksum)
}

fn compute_binary_checksum() -> std::io::Result<String> {
    let exe = std::env::current_exe()?;
    let bytes = std::fs::read(exe)?;
    let mut hasher = Md5::new();
    hasher.update(&bytes);
    Ok(hex::encode(hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clear_sticky_workflow_cache_size_for_tests() {
        *sticky_cache_size_cell().lock().unwrap() = None;
    }

    fn clear_binary_checksum_override_for_tests() {
        *binary_checksum_override_cell().lock().unwrap() = None;
    }

    #[test]
    fn test_set_sticky_cache_size_is_readable() {
        clear_sticky_workflow_cache_size_for_tests();
        assert_eq!(sticky_workflow_cache_size(), None);
        set_sticky_workflow_cache_size(42);
        assert_eq!(sticky_workflow_cache_size(), Some(42));
        // An explicit 0 disables caching and must survive, unlike "never set".
        set_sticky_workflow_cache_size(0);
        assert_eq!(sticky_workflow_cache_size(), Some(0));
        // Reset so we do not leak state into other tests in this binary.
        clear_sticky_workflow_cache_size_for_tests();
        assert_eq!(sticky_workflow_cache_size(), None);
    }

    #[test]
    fn test_default_binary_checksum_is_nonempty_md5_hex() {
        let checksum = default_binary_checksum();
        // md5 hex is 32 lowercase hex chars; the test binary is always readable.
        assert_eq!(checksum.len(), 32);
        assert!(checksum.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn test_binary_checksum_override_takes_precedence() {
        clear_binary_checksum_override_for_tests();
        assert_eq!(binary_checksum_override(), None);
        set_binary_checksum("my-custom-checksum");
        assert_eq!(
            binary_checksum_override(),
            Some("my-custom-checksum".to_string())
        );
        assert_eq!(binary_checksum(), "my-custom-checksum");
        // Reset so we do not leak state into other tests in this binary.
        clear_binary_checksum_override_for_tests();
        assert_eq!(binary_checksum_override(), None);
    }
}
