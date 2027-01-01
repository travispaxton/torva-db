use super::access::{Member, number};
use super::database::Database;
use super::guard::{At, Checker, Guard, denied, grant_key};
use super::state::{Record, TableState};
use super::table::{GivenKey, Table};
use super::writing::{found_grants, grants_on, relation_of};
use crate::access::{AccessDef, EDIT, NewAccess, VIEW, unknown};
use crate::catalog::TableDef;
use crate::errors::{Failure, Kind, Outcome};
use crate::sql::expression::Datum;
use crate::storage::{Entry, Key};
use crate::system::{GROUP_GRANTS, USER_GRANTS, USERS};
use crate::value::{Value, shown_key};

#[derive(Clone, PartialEq, Debug)]
pub struct Grant {
    pub relation: String,
    pub member: Member,
}

impl Member {
    fn grants(self) -> (u32, i64) {
        match self {
            Member::User(id) => (*USER_GRANTS, id),
            Member::Group(id) => (*GROUP_GRANTS, id),
        }
    }
}

impl Database {
    pub fn set_access(&self, table: &str, new: &NewAccess) -> Outcome<()> {
        self.managed(|| {
            let current = self.definition(table)?;
            let mut altered = TableDef::clone(&current);
            altered.access = Some(AccessDef::new(&current, new)?);
            self.redefine_access(altered)
        })
    }

    pub fn drop_access(&self, table: &str) -> Outcome<()> {
        self.managed(|| {
            let mut altered = TableDef::clone(&*self.definition(table)?);
            altered.access = None;
            self.redefine_access(altered)
        })
    }

    fn redefine_access(&self, altered: TableDef) -> Outcome<()> {
        let (id, access) = (altered.id, altered.access.clone().unwrap_or_default());
        self.undo_on_error(|| {
            self.define(self.world().catalog.with_table(altered)?, None)?;
            self.drop_grants(id, |relation| access.relation(relation).is_none())
        })
    }

    pub(super) fn drop_grants(&self, table: u32, gone: impl Fn(&str) -> bool) -> Outcome<()> {
        let found = found_grants(&self.world(), &[Value::Int(table.into())])?;
        for grants in [*USER_GRANTS, *GROUP_GRANTS] {
            let keys = found.iter().filter(|(id, _)| *id == grants);
            let keys = keys.filter(|(_, key)| gone(&relation_of(key)));
            let keys: Vec<GivenKey> = keys.map(|(_, key)| Ok(key.to_vec())).collect();
            if !keys.is_empty() {
                Table::owned(self, grants).delete(keys)?;
            }
        }
        Ok(())
    }
}

fn no_row(state: &TableState, key: &Key) -> Failure {
    let shown = shown_key(&state.shown_key(key));
    Failure::new(Kind::RowNotFound, format!("{}: {shown}", state.full_name))
}

struct Shared {
    guard: Option<Guard>,
    entry: Option<Entry>,
}

impl Table {
    fn shared(&self, state: &TableState, key: Option<&[Datum]>) -> Outcome<Shared> {
        let guard = self.guard()?;
        let Some(key) = key else {
            return match guard {
                Some(_) => Err(denied("Only full access can share a whole table")),
                None => Ok(Shared { guard, entry: None }),
            };
        };
        let key = state.key_of(key)?;
        let mut entry = state.find(&key)?;
        if let (Some(found), Some(guard)) = (&entry, &guard) {
            let world = self.database.world();
            let find = |table, key: &Key| world.live(table, key);
            if !guard.sees(&At::new(&find), found)? {
                entry = None;
            }
        }
        match entry {
            Some(_) => Ok(Shared { guard, entry }),
            None => Err(no_row(state, &key)),
        }
    }

    fn may_share(&self, shared: &Shared, relation: &str) -> Outcome<bool> {
        let (Some(guard), Some(entry)) = (&shared.guard, &shared.entry) else {
            return Ok(true);
        };
        let world = self.database.world();
        let find = |table, key: &Key| world.live(table, key);
        let rules = guard.state.rules.as_ref();
        match rules.and_then(|rules| rules.granted_by.get(relation)) {
            Some(rule) => guard.allows(&At::new(&find), entry, rule),
            None => Ok(false),
        }
    }

    fn change_grant(
        &self,
        key: Option<&[Datum]>,
        relation: &str,
        member: Member,
        added: bool,
    ) -> Outcome<bool> {
        self.database.exclusive(|| {
            self.check_writable()?;
            let state = self.state()?;
            let shared = self.shared(&state, key)?;
            let access = state.table.access.as_ref();
            if access.is_none_or(|access| access.relation(relation).is_none()) {
                return Err(unknown(&state.full_name, relation));
            }
            if !self.may_share(&shared, relation)? {
                let key = shared
                    .entry
                    .as_ref()
                    .map(|entry| state.shown_key(&entry.key));
                let shown = shown_key(&key.unwrap_or_default());
                let name = &state.full_name;
                let message = format!("{name} {shown}: sharing {relation} is not allowed");
                return Err(denied(message));
            }
            self.database.check_known(member)?;
            let object = match &shared.entry {
                Some(entry) => state.packed_key(&entry.key)?,
                None => Vec::new(),
            };
            let (grants, subject) = member.grants();
            let wanted = grant_key(subject, state.id(), relation, &object);
            let known = self.database.world().live(grants, &wanted)?.is_some();
            if known == added {
                return Ok(false);
            }
            let grants = Table::owned(&self.database, grants);
            if added {
                grants.put_and_read(vec![wanted.to_vec().into()], false, |_| Ok(()))?;
            } else {
                grants.delete(vec![Ok(wanted.to_vec())])?;
            }
            Ok(true)
        })
    }

    pub fn grant(&self, key: Option<&[Datum]>, relation: &str, member: Member) -> Outcome<bool> {
        self.change_grant(key, relation, member, true)
    }

    pub fn revoke(&self, key: Option<&[Datum]>, relation: &str, member: Member) -> Outcome<bool> {
        self.change_grant(key, relation, member, false)
    }

    pub fn grants(&self, key: Option<&[Datum]>) -> Outcome<Vec<Grant>> {
        self.database.exclusive(|| {
            let state = self.state()?;
            let shared = self.shared(&state, key)?;
            let relations = state
                .table
                .access
                .iter()
                .flat_map(|access| &access.relations);
            let mut allowed = shared.guard.is_none();
            for relation in relations {
                allowed = allowed || self.may_share(&shared, &relation.name)?;
            }
            if !allowed {
                let message = "Only someone who can share a row can list who has it";
                return Err(denied(message));
            }
            let key = shared.entry.as_ref().map(|entry| &entry.key);
            let found = grants_on(&self.database.world(), &state, key)?;
            let found = found.into_iter().map(|(grants, key)| Grant {
                relation: relation_of(&key),
                member: if grants == *USER_GRANTS {
                    Member::User(number(&key[0]))
                } else {
                    Member::Group(number(&key[0]))
                },
            });
            Ok(found.collect())
        })
    }

    fn holds(
        &self,
        checker: &Checker,
        key: &[Datum],
        action: &str,
        field: Option<&str>,
        hidden: bool,
    ) -> Outcome<bool> {
        let state = self.state()?;
        let mut needed = vec![Checker::named_rule(&state, action)?];
        if hidden {
            needed.push(Checker::named_rule(&state, VIEW)?);
        }
        if let (Some(name), Some(rules)) = (field, &state.rules) {
            let known = state.schema().named(name);
            let rules = match action {
                VIEW => &rules.views,
                EDIT => &rules.edits,
                _ => {
                    return Err(Failure::Value(
                        "A field can only be checked for view or edit".into(),
                    ));
                }
            };
            match known {
                None => return Err(Failure::Value(format!("Unknown column: {name}"))),
                Some(column) if column.is_computed() && action == EDIT => return Ok(false),
                Some(_) => needed.extend(rules.get(name).cloned()),
            }
        }
        let Some(entry) = state.find(&state.key_of(key)?)? else {
            return Ok(false);
        };
        let world = self.database.world();
        let find = |table, key: &Key| world.live(table, key);
        for rule in &needed {
            if !checker.allows(&At::new(&find), &state, &entry, rule)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub fn allows(
        &self,
        key: &[Datum],
        action: &str,
        field: Option<&str>,
        user: Option<i64>,
    ) -> Outcome<bool> {
        self.database.exclusive(|| match (self.guard()?, user) {
            (Some(guard), user) if user.is_none_or(|user| user == guard.checker.user) => {
                self.holds(&guard.checker, key, action, field, true)
            }
            (Some(_), _) => Err(denied("A user can only check their own access")),
            (None, Some(user)) => {
                let checker = Checker::new(&self.database, user)?;
                self.holds(&checker, key, action, field, false)
            }
            (None, None) => Err(Failure::Value("Name the user to check".into())),
        })
    }

    pub fn allowed_users(
        &self,
        key: &[Datum],
        action: &str,
        field: Option<&str>,
    ) -> Outcome<Vec<i64>> {
        self.database.managed(|| {
            let world = self.database.world();
            let users = world.state(*USERS)?.tree.snapshot();
            let mut found = Vec::new();
            for entry in users.scan(crate::storage::Range::default()) {
                let user = number(&entry?.key[0]);
                let checker = Checker::new(&self.database, user)?;
                if self.holds(&checker, key, action, field, false)? {
                    found.push(user);
                }
            }
            Ok(found)
        })
    }

    pub fn guarded(&self) -> Outcome<Option<Vec<String>>> {
        self.database.exclusive(|| {
            let guard = self.guard()?;
            Ok(guard.map(|guard| {
                let rules = guard.state.rules.iter();
                rules
                    .flat_map(|rules| rules.views.keys().cloned())
                    .collect()
            }))
        })
    }

    pub fn reachable(&self, most: usize) -> Outcome<Option<Vec<Record>>> {
        self.database.exclusive(|| {
            let Some(guard) = self.guard()? else {
                return Ok(None);
            };
            let found = guard.reachable(most)?;
            Ok(found.map(|keys| keys.iter().map(|key| key.to_vec()).collect()))
        })
    }
}
