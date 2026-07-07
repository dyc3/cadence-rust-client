use crabdance_macros::call_activity;

// `call_activity!` requires `ctx, activity_fn, payload, options`; too few
// arguments must be a parse error.
fn main() {
    let _ = call_activity!(ctx);
}
