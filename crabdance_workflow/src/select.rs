//! Deterministic multi-branch waiting: the [`workflow_select!`](crate::workflow_select)
//! macro (ADR 0005).
//!
//! Bare `tokio::select!` picks the branch it starts polling from **at random**.
//! When two branches are ready in the same dispatcher pump pass — routine during
//! replay, where recorded results resolve many futures at once — the original
//! execution and a replay can pick different winners, silently corrupting the
//! decision stream. `workflow_select!` is `tokio::select!` with `biased;` forced:
//! branch priority is fixed top-to-bottom, so the winner is a pure function of
//! workflow state and replay always agrees with the original.
//!
//! Use it for every select in workflow code; see the macro docs for the trailing
//! `default => expr` arm (Go's `Selector.AddDefault`) and the cancellation
//! caveats. Enforce it mechanically with clippy — disallow `thread_rng_n`, the
//! RNG hook that only an *unbiased* `tokio::select!` expands, so the lint flags
//! exactly the randomized selects while `workflow_select!` (always `biased;`)
//! stays clean:
//!
//! ```toml
//! # clippy.toml in your workflow crate
//! disallowed-methods = [
//!     { path = "tokio::macros::support::thread_rng_n", reason = "this is an unbiased (randomized) tokio::select!, which silently breaks workflow replay determinism; use crabdance_workflow::workflow_select! in workflow code" },
//! ]
//! ```
//!
//! (Disallowing the `tokio::select` *macro* instead would also fire through
//! `workflow_select!`'s own expansion at every call site: clippy pierces macro
//! expansions and, as of clippy 1.96, honors only crate-level `#[allow]`s
//! around them. The RNG-hook path is a tokio implementation detail, so
//! re-check the lint still fires after major tokio upgrades.)

// `workflow_select!` expands to `tokio::select!` through this alias so user
// crates need no direct tokio dependency.
#[doc(hidden)]
pub use tokio::select as __tokio_select;

/// Wait on multiple workflow futures, deterministically (Go's `Selector`).
///
/// This is [`tokio::select!`] with `biased;` forced: branches are polled in the
/// order written, top to bottom, and the **first ready branch wins**. Bare
/// `tokio::select!` instead picks its poll-start branch at random — when two
/// branches are ready in the same dispatcher pump pass (routine during replay),
/// original execution and replay can silently pick different winners. Always
/// use `workflow_select!` in workflow code; `tokio::select!` remains fine in
/// activities, workers and other non-workflow async code.
///
/// The syntax is exactly tokio's — patterns, `if` guards and `else` all work —
/// except:
///
/// - writing `biased;` yourself is a compile error (there is nothing to
///   configure; the macro always inserts it);
/// - a trailing `default => expr` arm is supported (see below), and is
///   incompatible with `else`.
///
/// ```rust,ignore
/// let mut approved = ctx.get_signal_channel("approved");
/// workflow_select! {
///     _ = approved.recv() => { /* approval arrived first */ }
///     _ = ctx.sleep(Duration::from_secs(24 * 60 * 60)) => { /* timed out */ }
/// }
/// ```
///
/// # `default => expr` (non-blocking select)
///
/// A trailing `default` arm reproduces Go's `Selector.AddDefault`: it is taken
/// exactly when no earlier branch is ready at the first poll, making the whole
/// select non-blocking. It must be the **last** arm and cannot be combined with
/// `else` (the default arm is always ready, so `else` would be unreachable).
///
/// ```rust,ignore
/// let mut signals = ctx.get_signal_channel("orders");
/// workflow_select! {
///     Some(order) = signals.recv() => process(order),
///     default => { /* no order queued right now */ }
/// }
/// ```
///
/// One documented quirk, same as Go: a *fresh* activity (or timer / child
/// workflow) future submits its schedule decision on its first poll before
/// returning `Pending`, so a default-armed select over it both schedules the
/// operation **and** takes the default branch — in Go, scheduling likewise
/// happens at the `ExecuteActivity` call, before the selector runs.
///
/// # Losing branches are not cancelled
///
/// Dropping a future never talks to the server (ADR 0004), so a losing
/// branch's in-flight operation keeps running server-side. Races that must
/// reclaim their losers wrap the select in
/// [`ctx.scoped(...)`](crate::WorkflowContext::scoped), which cancels whatever
/// is left in-flight on every exit path:
///
/// ```rust,ignore
/// let winner = ctx
///     .scoped(|scope| async move {
///         workflow_select! {
///             r = scope.execute_activity("fast", None, opts.clone()) => r,
///             r = scope.execute_activity("slow", None, opts) => r,
///         }
///     })
///     .await?; // the losing activity receives a real cancel request here
/// ```
///
/// # Compile-time rejections
///
/// A user-written `biased;` fails to compile:
///
/// ```compile_fail
/// async fn demo() {
///     crabdance_workflow::workflow_select! {
///         biased;
///         _ = async {} => {}
///     }
/// }
/// ```
///
/// A `default` arm that is not last fails to compile:
///
/// ```compile_fail
/// async fn demo() {
///     crabdance_workflow::workflow_select! {
///         default => {},
///         _ = async {} => {}
///     }
/// }
/// ```
///
/// Combining `else` with `default` fails to compile:
///
/// ```compile_fail
/// async fn demo() {
///     crabdance_workflow::workflow_select! {
///         _ = async {} => {}
///         else => {},
///         default => {}
///     }
/// }
/// ```
#[macro_export]
macro_rules! workflow_select {
    // `biased;` is forced by this macro; a user-written one is a misuse worth a
    // hard error rather than a silent double-accept.
    (biased; $($rest:tt)*) => {
        compile_error!(
            "workflow_select! is always biased (fixed top-to-bottom branch priority for replay determinism); remove `biased;`"
        )
    };
    ($($tokens:tt)*) => {
        $crate::__workflow_select_impl!(@munch [] $($tokens)*)
    };
}

/// Implementation detail of [`workflow_select!`]: a tt-muncher that scans the
/// arm tokens for a trailing `default => expr` arm (and for an `else` arm, which
/// is incompatible with `default`), then expands to `tokio::select!` with
/// `biased;` inserted. Not public API.
#[doc(hidden)]
#[macro_export]
macro_rules! __workflow_select_impl {
    // ---- normal state ------------------------------------------------------
    // Trailing `default => expr` arm: expand to a final always-ready branch.
    // Under biased ordering it is taken exactly when no earlier branch is ready
    // at first poll — Go's `AddDefault` non-blocking semantics.
    (@munch [$($arms:tt)*] default => $body:expr $(,)?) => {{
        // The allow shields callers who disallow the `tokio::select` macro
        // outright (the ADR 0005 lint targets the unbiased-select RNG hook
        // instead, but the macro-level disallow is a plausible user choice):
        // clippy reports disallowed macros through expansions, and honoring
        // this allow only needs clippy to resolve levels at the expansion.
        #[allow(clippy::disallowed_macros)]
        let __workflow_select_output = $crate::select::__tokio_select! {
            biased;
            $($arms)*
            // The captured body is re-braced: an already-parsed `expr` fragment
            // is opaque to tokio::select!'s own arm parser.
            _ = async {} => { $body },
        };
        __workflow_select_output
    }};
    // `default` arm followed by more arms: reject.
    (@munch [$($arms:tt)*] default => $body:expr, $($rest:tt)+) => {
        compile_error!("the `default` arm of workflow_select! must be the last arm")
    };
    // Same, for a block body without the optional comma (`default => { .. } _ = ...`).
    (@munch [$($arms:tt)*] default => $body:block $($rest:tt)+) => {
        compile_error!("the `default` arm of workflow_select! must be the last arm")
    };
    // Tokens exhausted, no default arm: plain biased select.
    (@munch [$($arms:tt)*]) => {{
        // See the default-arm rule for why the allow is part of the expansion.
        #[allow(clippy::disallowed_macros)]
        let __workflow_select_output = $crate::select::__tokio_select! { biased; $($arms)* };
        __workflow_select_output
    }};
    // An `else` arm: switch to the saw-else state so a later `default` errors.
    (@munch [$($arms:tt)*] else => $($rest:tt)*) => {
        $crate::__workflow_select_impl!(@munch_else [$($arms)* else =>] $($rest)*)
    };
    // Munch one ordinary token into the accumulator.
    (@munch [$($arms:tt)*] $head:tt $($rest:tt)*) => {
        $crate::__workflow_select_impl!(@munch [$($arms)* $head] $($rest)*)
    };

    // ---- saw-else state: identical, except `default` is now an error --------
    (@munch_else [$($arms:tt)*] default => $($rest:tt)*) => {
        compile_error!(
            "workflow_select! cannot combine `else` with a `default` arm: the default arm is always ready, so `else` would be unreachable"
        )
    };
    (@munch_else [$($arms:tt)*]) => {{
        // See the default-arm rule for why the allow is part of the expansion.
        #[allow(clippy::disallowed_macros)]
        let __workflow_select_output = $crate::select::__tokio_select! { biased; $($arms)* };
        __workflow_select_output
    }};
    (@munch_else [$($arms:tt)*] $head:tt $($rest:tt)*) => {
        $crate::__workflow_select_impl!(@munch_else [$($arms)* $head] $($rest)*)
    };
}

#[cfg(test)]
mod tests {
    // The macro forces `biased;`, so these selects poll top-to-bottom; the
    // tests pin the observable consequences (winner choice, default arm) on
    // plain futures. Dispatcher-level determinism is covered by the driver
    // tests in `crabdance_workflow/tests/`.

    /// With two ready branches, the first listed wins — every time.
    #[tokio::test]
    async fn test_first_listed_ready_branch_wins() {
        for _ in 0..64 {
            let winner = crate::workflow_select! {
                v = async { 1 } => v,
                v = async { 2 } => v,
            };
            assert_eq!(winner, 1, "biased select must always pick the top branch");
        }
    }

    /// A pending earlier branch defers to a ready later branch.
    #[tokio::test]
    async fn test_pending_branch_defers_to_ready_branch() {
        let winner = crate::workflow_select! {
            v = std::future::pending::<u32>() => v,
            v = async { 2 } => v,
        };
        assert_eq!(winner, 2);
    }

    /// The default arm is taken exactly when no earlier branch is ready.
    #[tokio::test]
    async fn test_default_arm_taken_when_nothing_ready() {
        let outcome = crate::workflow_select! {
            v = std::future::pending::<u32>() => v,
            default => 99,
        };
        assert_eq!(outcome, 99);
    }

    /// The default arm loses to a ready branch above it.
    #[tokio::test]
    async fn test_default_arm_loses_to_ready_branch() {
        let outcome = crate::workflow_select! {
            v = async { 7 } => v,
            default => 99,
        };
        assert_eq!(outcome, 7);
    }

    /// The default arm's trailing comma is optional (`$(,)?` in the muncher):
    /// this exercises the no-comma spelling; the tests above cover the comma.
    #[tokio::test]
    async fn test_default_arm_without_trailing_comma() {
        let outcome = crate::workflow_select! {
            v = std::future::pending::<u32>() => v,
            default => 99
        };
        assert_eq!(outcome, 99);
    }

    /// Tokio's own syntax passes through: patterns, `if` guards and `else`.
    #[tokio::test]
    async fn test_tokio_syntax_passthrough() {
        let outcome = crate::workflow_select! {
            Some(v) = async { None::<u32> } => v,
            v = async { 5u32 }, if false => v,
            else => 42,
        };
        assert_eq!(outcome, 42);
    }

    /// Handler expressions containing `if`/`else` do not confuse the muncher's
    /// else-arm detection (it only reacts to `else =>`).
    #[tokio::test]
    async fn test_if_else_in_handler_body() {
        let outcome = crate::workflow_select! {
            v = async { 3u32 } => if v > 2 { "big" } else { "small" },
            default => "none",
        };
        assert_eq!(outcome, "big");
    }
}
