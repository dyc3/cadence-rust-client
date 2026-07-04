//! Capture the backtrace of a panicking activity so it can be threaded into the
//! `cadenceInternal:Panic` wire encoding, matching the Go client's
//! `getStackTraceRaw` + `newPanicError(value, stackTrace)` at the activity
//! recover site (`internal/activity_task_handler.go`).
//!
//! Rust's [`catch_unwind`](std::panic::catch_unwind) hands back the panic
//! *payload* (the value passed to `panic!`) but not a backtrace. The backtrace
//! is only observable from a panic *hook*, which runs on the panicking thread
//! during unwinding — before `catch_unwind` returns. This module installs (once,
//! process-wide) a hook that stashes the backtrace in a thread-local slot, so the
//! `catch_unwind` site can pick it up on the same thread immediately after the
//! panic is caught.
//!
//! The hook chains to whatever hook was previously installed (typically the
//! default one that prints the panic), so normal panic reporting is preserved.
//! The thread-local keying makes it safe under the concurrent activity execution
//! the worker performs: each worker thread records only its own most-recent
//! panic, and the catch site reads (and clears) that same thread's slot.

use std::any::Any;
use std::backtrace::Backtrace;
use std::cell::RefCell;
use std::panic;
use std::sync::Once;

thread_local! {
    /// The backtrace captured by the most recent panic on this thread, waiting to
    /// be taken by the `catch_unwind` site. Cleared on take.
    static LAST_PANIC_BACKTRACE: RefCell<Option<String>> = const { RefCell::new(None) };
}

static INSTALL: Once = Once::new();

/// Install (exactly once, process-wide) a panic hook that records the backtrace
/// of each panic into a thread-local slot, chaining to the previously installed
/// hook so default panic output is preserved.
///
/// Idempotent and thread-safe: repeated calls after the first are no-ops. Call
/// it before a [`catch_unwind`](std::panic::catch_unwind) around activity code so
/// [`take_captured_backtrace`] can recover the stack after a panic is caught.
pub fn install_panic_backtrace_hook() {
    INSTALL.call_once(|| {
        let previous = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            // `force_capture` ignores the `RUST_BACKTRACE` env gate so the stack is
            // always available for the wire encoding, mirroring Go always emitting
            // a stack in the panic error.
            let backtrace = Backtrace::force_capture().to_string();
            LAST_PANIC_BACKTRACE.with(|slot| {
                *slot.borrow_mut() = Some(backtrace);
            });
            previous(info);
        }));
    });
}

/// Take the backtrace captured for the *current* thread by the most recent panic,
/// clearing the slot. Returns `None` if the hook was not installed or no panic
/// occurred on this thread since the last take.
///
/// Must be called on the thread that ran the panicking code, right after
/// `catch_unwind` returns `Err` — the panic hook and the `catch_unwind` return
/// happen on the same thread within the same poll.
pub fn take_captured_backtrace() -> Option<String> {
    LAST_PANIC_BACKTRACE.with(|slot| slot.borrow_mut().take())
}

/// Extract a human-readable message from a [`catch_unwind`](std::panic::catch_unwind)
/// panic payload, handling the common `String` and `&str` payload types (the value
/// passed to `panic!`). Falls back to `"Unknown panic"` for other payload types.
///
/// Shared by the regular- and local-activity recover sites so both encode the same
/// panic message alongside the captured backtrace.
pub fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else if let Some(s) = payload.downcast_ref::<&str>() {
        s.to_string()
    } else {
        "Unknown panic".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hook_captures_backtrace_for_caught_panic() {
        install_panic_backtrace_hook();
        // Clear any residue from earlier panics on this thread.
        let _ = take_captured_backtrace();

        let result = panic::catch_unwind(|| {
            panic!("boom in test");
        });
        assert!(result.is_err());

        let captured = take_captured_backtrace().expect("a backtrace should be captured");
        assert!(!captured.is_empty());
        // Slot is cleared after taking.
        assert!(take_captured_backtrace().is_none());
    }

    #[test]
    fn test_take_without_panic_is_none() {
        install_panic_backtrace_hook();
        let _ = take_captured_backtrace();
        assert!(take_captured_backtrace().is_none());
    }
}
