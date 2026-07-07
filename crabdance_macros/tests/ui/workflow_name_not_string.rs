use crabdance_macros::workflow;

// A non-string `name` value must be a compile error, not silently ignored.
#[workflow(name = 42)]
async fn my_workflow(ctx: Ctx, input: String) -> Result<(), Err> {
    Ok(())
}

fn main() {}
