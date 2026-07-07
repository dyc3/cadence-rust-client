use crabdance_macros::activity;

// A typo'd / unrecognized attribute key must name the offending key, not be
// silently ignored (which would register under the fn identifier).
#[activity(nmae = "send")]
async fn my_activity(ctx: Ctx, input: String) -> Result<(), Err> {
    Ok(())
}

fn main() {}
