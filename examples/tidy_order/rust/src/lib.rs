wit_bindgen::generate!({
    path: "../../orders.wit",
    world: "before-trigger",
});

struct TidyOrder;

fn tidy(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl Guest for TidyOrder {
    fn run(batch: Batch) -> Result<Vec<Row>, Vec<RowError>> {
        let mut rows = Vec::new();
        let mut errors = Vec::new();
        for (i, change) in batch.changes.into_iter().enumerate() {
            let Some(mut row) = change.new else {
                continue;
            };
            if !row.price.parse::<f64>().is_ok_and(|price| price > 0.0) {
                errors.push(RowError {
                    change: Some(i as u32),
                    message: "the price must be above zero".to_string(),
                });
            }
            row.product = tidy(&row.product);
            row.note = row.note.map(|note| tidy(&note)).filter(|n| !n.is_empty());
            rows.push(row);
        }
        if errors.is_empty() {
            Ok(rows)
        } else {
            Err(errors)
        }
    }
}

export!(TidyOrder);
