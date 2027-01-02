wit_bindgen::generate!({
    path: "items.wit",
    world: "after-trigger",
});

use torva_db::trigger::database::{execute, execute_many, Output, Value};
use torva_db::trigger::types::{Change, Event, Row};

struct Trigger;

fn text(value: &str) -> Value {
    Value::Text(value.to_string())
}

fn read(value: &Value) -> &str {
    match value {
        Value::Text(text) => text,
        _ => "",
    }
}

fn is_true(value: &Value) -> bool {
    matches!(value, Value::Boolean(true))
}

fn event_name(event: Event) -> &'static str {
    match event {
        Event::Insert => "insert",
        Event::Update => "update",
        Event::Delete => "delete",
    }
}

fn number(value: Option<i32>) -> Value {
    value.map_or(Value::Null, |n| Value::Signed(n as i64))
}

fn field(row: &Row, column: &str) -> Value {
    match column {
        "id" => number(Some(row.id)),
        "name" => text(&row.name),
        "n" => number(row.n),
        "user_id" => number(row.user_id),
        "seen" => Value::Timestamp(row.seen.clone()),
        _ => panic!(),
    }
}

fn parameters(names: &str, batch: &Batch, change: &Change) -> Vec<Value> {
    let mut found = Vec::new();
    for name in names.split_whitespace() {
        let (side, column) = name.split_once('.').unwrap_or((name, ""));
        let row = match side {
            "old" => &change.old,
            "new" => &change.new,
            "table" => {
                found.push(text(&batch.table));
                continue;
            }
            "event" => {
                found.push(text(event_name(batch.event)));
                continue;
            }
            "count" => {
                found.push(Value::Unsigned(batch.changes.len() as u64));
                continue;
            }
            "bad" => {
                found.push(Value::Date("soon".to_string()));
                continue;
            }
            _ => panic!(),
        };
        found.push(row.as_ref().map_or(Value::Null, |row| field(row, column)));
    }
    found
}

fn recurse(depth: u64) -> u64 {
    if std::hint::black_box(true) {
        recurse(depth + 1) ^ depth
    } else {
        depth
    }
}

fn reject(message: String) -> Vec<RowError> {
    vec![RowError {
        change: None,
        message,
    }]
}

fn log(line: String) -> Result<(), Vec<RowError>> {
    execute("insert into log (line) values (?)", &[Value::Text(line)]).map_err(reject)?;
    Ok(())
}

impl Guest for Trigger {
    fn run(batch: Batch) -> Result<(), Vec<RowError>> {
        let steps = execute(
            "select sql, parameters, many, logged from steps
             where on_table = ? and event = ? order by id",
            &[text(&batch.table), text(event_name(batch.event))],
        )
        .map_err(reject)?;
        for step in &steps.rows {
            let (sql, names) = (read(&step[0]), read(&step[1]));
            let (many, logged) = (is_true(&step[2]), is_true(&step[3]));
            match sql {
                "panic" => panic!(),
                "loop" => loop {
                    std::hint::black_box(0);
                },
                "recurse" => {
                    std::hint::black_box(recurse(0));
                }
                "memory" => {
                    std::hint::black_box(vec![1u8; 1 << 30]);
                }
                "reject" => {
                    let changes: Vec<_> = names.split_whitespace().collect();
                    let found = changes.iter().map(|change| RowError {
                        change: change.parse().ok(),
                        message: "not today".to_string(),
                    });
                    return Err(found.collect());
                }
                _ => {}
            }
            if let Some(query) = names.strip_prefix("from ") {
                let rows = execute(query, &[]).map_err(reject)?.rows;
                execute_many(sql, &rows).map_err(reject)?;
                continue;
            }
            let each = names.contains('.');
            let count = if each { batch.changes.len() } else { 1 };
            let rows: Vec<_> = batch.changes[..count]
                .iter()
                .map(|change| parameters(names, &batch, change))
                .collect();
            let results: Vec<Result<Output, String>> = if many {
                vec![execute_many(sql, &rows).map(|count| Output {
                    columns: vec![],
                    rows: vec![],
                    count,
                })]
            } else {
                rows.iter().map(|row| execute(sql, row)).collect()
            };
            for result in results {
                match result {
                    Ok(output) if logged => log(format!(
                        "{} {} {:?}",
                        output.count,
                        output.columns.join(","),
                        output.rows
                    ))?,
                    Err(message) if logged => log(format!("error: {message}"))?,
                    Err(message) => return Err(reject(message)),
                    Ok(_) => {}
                }
            }
        }
        Ok(())
    }
}

export!(Trigger);
