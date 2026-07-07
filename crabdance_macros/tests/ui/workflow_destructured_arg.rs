use crabdance_macros::workflow;

// A destructured (non-identifier) argument pattern must be rejected.
#[workflow]
async fn my_workflow((a, b): (u8, u8)) -> Result<(), Err> {
    Ok(())
}

fn main() {}
