wit_bindgen::generate!({ path: "items.wit", world: "before-trigger" });

use torva_db::trigger::class_text::{is_free, tidied, words, Decimal};

struct Trigger;

impl Guest for Trigger {
    fn run(batch: Batch) -> Result<Vec<Row>, Vec<RowError>> {
        let mut rows = Vec::new();
        let mut errors = Vec::new();
        for (index, change) in batch.changes.into_iter().enumerate() {
            let Some(mut row) = change.new else { continue };
            if is_free(&Decimal { decimal: row.price.clone() }) {
                errors.push(RowError {
                    change: Some(index as u32),
                    message: "free".to_string(),
                });
            }
            row.name = format!("{} ({})", tidied(&row.name), words(Some(&row.name)).len());
            rows.push(row);
        }
        if errors.is_empty() { Ok(rows) } else { Err(errors) }
    }
}

export!(Trigger);
