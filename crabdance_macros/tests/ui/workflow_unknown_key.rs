use crabdance_macros::workflow;

// A typo'd / unrecognized attribute key must name the offending key, not be
// silently ignored (which would register under the fn identifier).
#[workflow(nmae = "welcome")]
async fn my_workflow(ctx: Ctx, input: String) -> Result<(), Err> {
    Ok(())
}

fn main() {}
