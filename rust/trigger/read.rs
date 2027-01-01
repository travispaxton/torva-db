use wit_parser::{Resolve, Type, TypeDefKind};

use crate::{Error, Result};

pub struct Field {
    pub name: String,
    pub ty: String,
    pub docs: String,
}

pub struct Interface {
    pub name: String,
    pub row: Option<Vec<Field>>,
}

fn shown(wit: &Resolve, ty: &Type) -> String {
    let id = match ty {
        Type::Id(id) => *id,
        Type::ErrorContext => return "error-context".into(),
        ty => return format!("{ty:?}").to_lowercase(),
    };
    let found = &wit.types[id];
    match (&found.name, &found.kind) {
        (Some(name), _) => name.clone(),
        (None, TypeDefKind::Option(inner)) => format!("option<{}>", shown(wit, inner)),
        (None, TypeDefKind::List(inner)) => format!("list<{}>", shown(wit, inner)),
        (None, kind) => kind.as_str().into(),
    }
}

pub fn interfaces(text: &str) -> Result<Vec<Interface>> {
    let mut wit = Resolve::default();
    let own = wit
        .push_str("trigger.wit", text)
        .map_err(|e| Error::Value(format!("{e:#}")))?;
    let (mut found, mut others) = (Vec::new(), Vec::new());
    for (id, interface) in wit.interfaces.iter() {
        let Some(short) = &interface.name else {
            continue;
        };
        let row = interface.types.get("row").map(|ty| &wit.types[*ty].kind);
        let row = match row {
            Some(TypeDefKind::Record(row)) => Some(row.fields.iter().map(|field| Field {
                name: field.name.clone(),
                ty: shown(&wit, &field.ty),
                docs: field.docs.contents.clone().unwrap_or_default(),
            })),
            _ => None,
        };
        let row = row.map(Iterator::collect);
        if interface.package == Some(own) {
            let name = short.clone();
            found.push(Interface { name, row });
        } else {
            let name = wit.id_of(id).unwrap_or_else(|| short.clone());
            others.push(Interface { name, row });
        }
    }
    found.append(&mut others);
    Ok(found)
}
