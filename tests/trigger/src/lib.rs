wit_bindgen::generate!({
    path: "items.wit",
    world: "before-trigger",
});

use torva_db::trigger::types::Event;

struct Trigger;

fn reject(change: usize, message: &str) -> RowError {
    RowError {
        change: Some(change as u32),
        message: message.to_string(),
    }
}

impl Guest for Trigger {
    fn run(batch: Batch) -> Result<Vec<Row>, Vec<RowError>> {
        let count = batch.changes.len();
        let event = match batch.event {
            Event::Insert => "insert",
            Event::Update => "update",
            Event::Delete => "delete",
        };
        let mut rows = Vec::with_capacity(count);
        let mut errors = Vec::new();
        for (i, change) in batch.changes.into_iter().enumerate() {
            let Some(mut row) = change.new else {
                if change.old.unwrap().locked {
                    errors.push(reject(i, "the row is locked"));
                }
                continue;
            };
            if row.price < 0 {
                errors.push(reject(i, "price is below zero"));
            }
            row.name = row.name.trim().to_lowercase();
            row.size = Some(count as i32);
            let log = row.log.unwrap_or_default();
            row.log = Some(format!("{log}{event} {};", batch.table));
            row.was = change.old.map(|old| old.name);
            match row.fault.as_deref() {
                Some("panic") => panic!(),
                Some("loop") => loop {
                    std::hint::black_box(0);
                },
                Some("memory") => {
                    std::hint::black_box(vec![1u8; 1 << 30]);
                }
                Some("missing row") => continue,
                Some("extra row") => rows.push(row.clone()),
                Some("bad date") => row.day = Some("soon".to_string()),
                Some("new key") => row.id += 100,
                Some("no change") => {
                    errors.push(RowError {
                        change: None,
                        message: "not today".to_string(),
                    });
                }
                Some("no message") => return Err(Vec::new()),
                _ => {}
            }
            rows.push(row);
        }
        if errors.is_empty() {
            Ok(rows)
        } else {
            Err(errors)
        }
    }
}

export!(Trigger);
