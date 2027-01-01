wit_bindgen::generate!({
    path: "typed.wit",
    world: "after-trigger",
});

use torva_db::trigger::table_copies::{self, Row as Copy};
use torva_db::trigger::table_other_marks::{self, Row as Mark};
use torva_db::trigger::types::Event;

struct Trigger;

macro_rules! copied {
    ($row:ident, $($column:ident)*) => {
        Copy { $($column: $row.$column.clone().into(),)* }
    };
}

macro_rules! blank {
    ($($column:ident)*) => {
        Copy { $($column: None,)* }
    };
}

macro_rules! every_column {
    ($name:ident! $($given:tt)*) => {
        $name!($($given)* id
            n0 n1 n2 n3 n4 n5 n6 n7 n8 n9 n10 n11 n12 n13 n14 n15 n16 n17
            r0 r1 r2 r3 r4 r5 r6 r7 r8 r9 r10 r11 r12 r13 r14 r15 r16 r17
            type_ from c2x line_2 end a_b_c row date string)
    };
}

fn mark(line: String) -> Result<(), Vec<RowError>> {
    let mark = Mark {
        id: None,
        line,
        extra: None,
    };
    table_other_marks::insert(&[mark]).map_err(reject)
}

fn reject(message: String) -> Vec<RowError> {
    vec![RowError {
        change: None,
        message,
    }]
}

impl Guest for Trigger {
    fn run(batch: Batch) -> Result<(), Vec<RowError>> {
        let event = match batch.event {
            Event::Insert => "insert",
            Event::Update => "update",
            Event::Delete => "delete",
        };
        mark(format!("{event} {}", batch.changes.len()))?;
        let mut handled = false;
        let mut copies = Vec::new();
        for change in &batch.changes {
            let row = change.new.as_ref().or(change.old.as_ref()).unwrap();
            let mut copy = every_column!(copied! row,);
            match row.type_ {
                1 => copy = every_column!(blank!),
                2 => copy.n15 = Some("soon".to_string()),
                3 => handled = true,
                _ => {}
            }
            copies.push(copy);
        }
        match table_copies::insert(&copies) {
            Err(message) if handled => mark(message),
            result => result.map_err(reject),
        }
    }
}

export!(Trigger);
