use std::collections::BTreeMap;
use std::sync::Arc;

use super::{ClassDef, KEYWORDS, ServiceDef, Signature, TEXTS, Target, by_wit_name, text_kind};
use crate::catalog::Column;
use crate::value::Type;
use crate::{Result, invalid};

const TEMPLATE: &str = include_str!("trigger.wit.template");
const PACKAGE: &str = "package torva-db:trigger@1.0.0;\n";

pub fn kebab(name: &str) -> String {
    let characters: Vec<char> = name.chars().collect();
    let mut found = String::new();
    for (i, c) in characters.iter().enumerate() {
        let before = i.checked_sub(1).map(|i| characters[i]);
        let after = characters.get(i + 1);
        let starts = c.is_ascii_uppercase()
            && before.is_some_and(|before| {
                before.is_ascii_lowercase()
                    || before.is_ascii_digit()
                    || before.is_ascii_uppercase() && after.is_some_and(char::is_ascii_lowercase)
            });
        if starts {
            found.push('_');
        }
        found.push(*c);
    }
    let words = found.trim_matches('_').replace("__", "_");
    words.replace('_', "-").to_lowercase()
}

pub fn label(letter: char, name: &str) -> String {
    let label = kebab(name);
    if label.starts_with(|c: char| c.is_ascii_digit()) {
        format!("{letter}{label}")
    } else {
        label
    }
}

fn is_keyword(word: &str) -> bool {
    KEYWORDS.contains(&word)
}

pub fn escaped(name: &str) -> String {
    let (mut found, mut word) = (String::new(), String::new());
    for c in name.chars().map(Some).chain([None]) {
        match c {
            Some(c) if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' => word.push(c),
            _ => {
                if is_keyword(&word) {
                    found.push('%');
                }
                found.push_str(&word);
                word.clear();
                found.extend(c);
            }
        }
    }
    found
}

pub fn type_of(column: &Column, optional: bool, plain: bool) -> String {
    let kind = match column.field.ty {
        Type::Int { bytes, signed } => {
            format!("{}{}", if signed { "s" } else { "u" }, u32::from(bytes) * 8)
        }
        Type::Float32 => "f32".into(),
        Type::Float64 => "f64".into(),
        Type::Bytes => "list<u8>".into(),
        ty => match text_kind(ty) {
            Some(kind) if !plain => kind.into(),
            Some(_) => "string".into(),
            None => ty.to_string(),
        },
    };
    if optional {
        format!("option<{kind}>")
    } else {
        kind
    }
}

fn columns_wit(columns: &[Column], type_of: impl Fn(&Column) -> String) -> Result<String> {
    by_wit_name(columns)?;
    let mut lines = Vec::new();
    for column in columns {
        if column.name().contains("__") {
            lines.push(format!("    /// {}", column.name()));
        }
        let name = escaped(&label('c', column.name()));
        lines.push(format!("    {name}: {},", type_of(column)));
    }
    Ok(lines.join("\n"))
}

fn target_wit(target: &Target) -> Result<String> {
    let kinds = target.columns.iter().map(|c| text_kind(c.field.ty));
    let kinds: Vec<_> = kinds.flatten().collect();
    let used: Vec<_> = TEXTS.into_iter().filter(|k| kinds.contains(k)).collect();
    let interface = target.interface();
    let name = interface.rsplit('/').next().unwrap_or_default();
    let mut text = format!("\ninterface {} {{\n", escaped(name));
    if !used.is_empty() {
        if target.package().is_some() {
            for kind in used {
                text += &format!("  type {kind} = string;\n");
            }
        } else {
            text += &format!("  use types.{{{}}};\n", used.join(", "));
        }
        text += "\n";
    }
    let columns = columns_wit(&target.columns, |column| target.type_of(column, false))?;
    text += &format!("  record row {{\n{columns}\n  }}\n\n");
    text += "  insert: func(rows: list<row>) -> result<_, string>;\n}\n";
    Ok(text)
}

fn indented(text: &str) -> String {
    let line = |line: &str| match line.trim() {
        "" => line.to_string(),
        _ => format!("  {line}"),
    };
    text.split_inclusive('\n').map(line).collect()
}

fn packages_wit(targets: &[&Target]) -> Result<String> {
    let mut found: Vec<(String, String)> = Vec::new();
    for target in targets {
        let Some(package) = target.package() else {
            continue;
        };
        let table = target_wit(target)?;
        match found.iter_mut().find(|(name, _)| *name == package) {
            Some((_, tables)) => tables.push_str(&table),
            None => found.push((package, table)),
        }
    }
    let shown = found.iter().map(|(package, tables)| {
        let tables = indented(tables.strip_prefix('\n').unwrap_or(tables));
        format!("\npackage {} {{\n{tables}}}\n", escaped(package))
    });
    Ok(shown.collect())
}

fn is_word(text: &str, word: &str) -> bool {
    text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .any(|part| part == word)
}

fn interface_wit(interface: &str, functions: &[(String, Signature)]) -> String {
    let mut text = format!("\ninterface {interface} {{\n");
    for kind in TEXTS {
        let used = functions.iter().any(|(_, function)| {
            let given = function.parameters.iter().map(|(_, ty)| ty);
            given.chain(&function.result).any(|ty| is_word(ty, kind))
        });
        if used {
            text += &format!("  record {kind} {{\n    {kind}: string,\n  }}\n\n");
        }
    }
    for (name, function) in functions {
        text += &format!("  {}: {function};\n", escaped(name));
    }
    text + "}\n"
}

fn class_wit(class: &ClassDef) -> Result<String> {
    Ok(interface_wit(&class.interface(), &class.functions()?))
}

fn by_interface(classes: &[ClassDef]) -> Vec<&ClassDef> {
    let mut found: Vec<&ClassDef> = Vec::new();
    for class in classes {
        if found.iter().all(|c| c.interface() != class.interface()) {
            found.push(class);
        }
    }
    found
}

pub fn classes_wit(classes: &[ClassDef]) -> Result<String> {
    let mut text = PACKAGE.to_string();
    for class in by_interface(classes) {
        text += &class_wit(class)?;
    }
    Ok(text)
}

pub fn distinct_targets(targets: &[Target]) -> Result<Vec<&Target>> {
    let mut known: BTreeMap<String, &Target> = BTreeMap::new();
    let mut found = Vec::new();
    for target in targets {
        let interface = target.interface();
        match known.get(&interface) {
            Some(other) if other.id == target.id => {}
            Some(other) => {
                return invalid(format!(
                    "{} and {} have the same name in WIT: {interface}",
                    other.name, target.name
                ));
            }
            None => {
                known.insert(interface, target);
                found.push(target);
            }
        }
    }
    Ok(found)
}

pub fn table_wit(
    columns: &[Column],
    targets: &[Target],
    classes: &[ClassDef],
    services: &[Arc<ServiceDef>],
) -> Result<String> {
    let targets = distinct_targets(targets)?;
    let classes = by_interface(classes);
    let mut tables = String::new();
    for target in targets.iter().filter(|t| t.package().is_none()) {
        tables += &target_wit(target)?;
    }
    let mut shared = String::new();
    for class in &classes {
        shared += &class_wit(class)?;
    }
    for service in services {
        shared += &interface_wit(&service.interface(), &service.signatures());
    }
    let imports = targets.iter().map(|t| escaped(&t.interface()));
    let used = classes.iter().map(|c| c.interface());
    let used = used.chain(services.iter().map(|s| s.interface()));
    let listed = |names: &mut dyn Iterator<Item = String>| {
        let lines = names.map(|name| format!("  import {name};\n"));
        lines.collect::<String>()
    };
    let parts = [
        (
            "{columns}",
            columns_wit(columns, |c| type_of(c, c.field.nullable, false))?,
        ),
        ("{tables}", tables),
        ("{packages}", packages_wit(&targets)?),
        ("{imports}", listed(&mut { imports })),
        ("{classes}", shared),
        ("{used}", listed(&mut { used })),
    ];
    let mut wit = TEMPLATE.to_string();
    for (name, text) in parts {
        wit = wit.replace(name, &text);
    }
    Ok(wit)
}
