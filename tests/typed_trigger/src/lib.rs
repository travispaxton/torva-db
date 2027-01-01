wit_bindgen::generate!({
    path: "typed.wit",
    world: "before-trigger",
});

struct Trigger;

impl Guest for Trigger {
    fn run(batch: Batch) -> Result<Vec<Row>, Vec<RowError>> {
        Ok(batch.changes.into_iter().filter_map(|c| c.new).collect())
    }
}

export!(Trigger);
