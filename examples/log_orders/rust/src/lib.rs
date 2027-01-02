wit_bindgen::generate!({
    path: "../../orders.wit",
    world: "after-trigger",
});

use torva_db::trigger::table_order_log::{insert, Row as Line};
use torva_db::trigger::types::Event;

struct LogOrders;

impl Guest for LogOrders {
    fn run(batch: Batch) -> Result<(), Vec<RowError>> {
        let event = match batch.event {
            Event::Insert => "insert",
            Event::Update => "update",
            Event::Delete => "delete",
        };
        let mut lines = Vec::new();
        for change in batch.changes {
            let Some(order) = change.new.as_ref().or(change.old.as_ref()) else {
                continue;
            };
            lines.push(Line {
                id: None,
                order_id: order.id.clone(),
                event: event.to_string(),
                old_price: change.old.as_ref().map(|row| row.price.clone()),
                new_price: change.new.as_ref().map(|row| row.price.clone()),
            });
        }
        insert(&lines).map_err(|message| {
            vec![RowError {
                change: None,
                message,
            }]
        })
    }
}

export!(LogOrders);
