use crabdance_macros::activity;

// A non-string `name` value must be a compile error, not silently ignored.
#[activity(name = 42)]
async fn my_activity(ctx: Ctx, input: String) -> Result<(), Err> {
    Ok(())
}

fn main() {}
