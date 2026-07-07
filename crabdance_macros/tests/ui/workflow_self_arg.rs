use crabdance_macros::workflow;

struct Thing;

impl Thing {
    // A `self` receiver is not a typed argument; the macro must reject it.
    #[workflow]
    async fn my_workflow(self, input: String) -> Result<(), Err> {
        Ok(())
    }
}

fn main() {}
