//! Compile-fail UI tests for the `#[workflow]` / `#[activity]` / `call_activity!`
//! diagnostics.
//!
//! Each `tests/ui/*.rs` fixture is expected to fail to compile with the paired
//! `*.stderr` output. These fixtures pin the macro's error diagnostics — regenerate
//! the `.stderr` files with `TRYBUILD=overwrite cargo test -p crabdance_macros`
//! after intentionally changing a message.
//!
//! Every fixture here exercises a path where the macro emits *only* a
//! `compile_error!` (replacing the annotated item), so the fixtures do not need
//! the `crabdance` runtime crate in scope.

#[test]
fn ui() {
    let t = trybuild::TestCases::new();
    t.compile_fail("tests/ui/*.rs");
}
