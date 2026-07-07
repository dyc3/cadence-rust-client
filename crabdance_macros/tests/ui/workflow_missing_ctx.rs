use crabdance_macros::workflow;

// A workflow function must accept a context argument.
#[workflow]
async fn my_workflow() -> Result<(), Err> {
    Ok(())
}

fn main() {}
