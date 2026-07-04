//! Process-level worker configuration.
//!
//! Mirrors Go's package-level worker globals (`stickyCacheSize`,
//! `binaryChecksum`) that are configured once per process and consumed by every
//! worker started afterwards. The public setters live on the `worker` module for
//! API parity (`worker::set_sticky_workflow_cache_size` /
//! `worker::set_binary_checksum`); this module owns the backing state and the
//! resolution logic.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use md5::{Digest, Md5};

/// Default sticky workflow cache size when nothing overrides it (Go's
/// `defaultStickyCacheSize`).
pub const DEFAULT_STICKY_CACHE_SIZE: usize = 10_000;

/// `0` is the "unset" sentinel: no process-wide override has been installed, so
/// each worker uses its own `WorkerOptions::max_cached_workflows`.
static STICKY_CACHE_SIZE: AtomicUsize = AtomicUsize::new(0);

/// Install a process-wide sticky workflow cache size. Consumed by workers started
/// afterwards (see [`sticky_workflow_cache_size`]); already-running workers keep
/// the cache they built. Mirrors Go's `SetStickyWorkflowCacheSize`.
pub fn set_sticky_workflow_cache_size(cache_size: usize) {
    STICKY_CACHE_SIZE.store(cache_size, Ordering::SeqCst);
}

/// The process-wide sticky cache size, or `None` when no override was installed.
pub fn sticky_workflow_cache_size() -> Option<usize> {
    match STICKY_CACHE_SIZE.load(Ordering::SeqCst) {
        0 => None,
        n => Some(n),
    }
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

    #[test]
    fn test_set_sticky_cache_size_is_readable() {
        // Sentinel default is "unset".
        assert_eq!(sticky_workflow_cache_size(), None);
        set_sticky_workflow_cache_size(42);
        assert_eq!(sticky_workflow_cache_size(), Some(42));
        // Reset so we do not leak state into other tests in this binary.
        set_sticky_workflow_cache_size(0);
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
        assert_eq!(binary_checksum_override(), None);
        set_binary_checksum("my-custom-checksum");
        assert_eq!(
            binary_checksum_override(),
            Some("my-custom-checksum".to_string())
        );
        assert_eq!(binary_checksum(), "my-custom-checksum");
    }
}
