use crabdance_macros::activity;

// An activity function must accept a context argument.
#[activity]
async fn my_activity() -> Result<(), Err> {
    Ok(())
}

fn main() {}
