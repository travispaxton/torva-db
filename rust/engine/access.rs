use std::collections::BTreeSet;

use super::database::Database;
use super::scan::{KeyRange, Request};
use super::state::{Given, Record};
use super::table::Table;
use crate::catalog::repr;
use crate::errors::{Failure, Kind, Outcome};
use crate::sql::expression::Datum;
use crate::system::{GROUP_MEMBERS, GROUPS, USERS};
use crate::text::{ZERO_WIDTH_SPACE, fold};
use crate::value::Value;

const LONGEST_NAME: usize = 255;

#[derive(Clone, PartialEq, Debug)]
pub struct User {
    pub id: i64,
    pub name: String,
    pub disabled: bool,
}

#[derive(Clone, PartialEq, Debug)]
pub struct Group {
    pub id: i64,
    pub name: String,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Member {
    User(i64),
    Group(i64),
}

impl Member {
    fn place(self) -> (&'static str, &'static str, i64) {
        match self {
            Member::User(id) => ("by_user", "user_id", id),
            Member::Group(id) => ("by_member_group", "member_group_id", id),
        }
    }
}

pub fn int(value: i64) -> Datum {
    Value::Int(value.into())
}

pub fn number(value: &Datum) -> i64 {
    match value {
        Value::Int(value) => *value as i64,
        _ => 0,
    }
}

pub(super) fn text(value: &Datum) -> String {
    match value {
        Value::String(text) => text.to_string(),
        _ => String::new(),
    }
}

fn folded(name: &str) -> String {
    fold(name).replace(ZERO_WIDTH_SPACE, "")
}

fn unique_name(name: &str) -> Outcome<String> {
    let refused = |why: &str| Err(Failure::Value(format!("{why}: {}", repr(name))));
    if name.chars().count() > LONGEST_NAME {
        return refused("A name can have up to 255 characters");
    }
    if name.trim() != name || name.chars().any(char::is_control) {
        return refused("A name cannot have control characters, or spaces at either end");
    }
    let unique = folded(name);
    if unique.is_empty() {
        return refused("A name needs at least one visible character");
    }
    Ok(unique)
}

#[derive(Clone, Copy)]
struct Named {
    table: u32,
    exists: Kind,
    missing: Kind,
}

fn users() -> Named {
    Named {
        table: *USERS,
        exists: Kind::UserExists,
        missing: Kind::UserNotFound,
    }
}

fn groups() -> Named {
    Named {
        table: *GROUPS,
        exists: Kind::GroupExists,
        missing: Kind::GroupNotFound,
    }
}

impl Named {
    fn missing(self, id: i64) -> Failure {
        Failure::new(self.missing, id.to_string())
    }
}

impl Database {
    pub(super) fn managed<R>(&self, action: impl FnOnce() -> Outcome<R>) -> Outcome<R> {
        self.exclusive(|| {
            self.check_full()?;
            action()
        })
    }

    fn owned(&self, table: u32) -> Table {
        Table::owned(self, table)
    }

    fn rows_by(&self, table: u32, index: &str, key: &[Datum]) -> Outcome<Vec<Record>> {
        let table = self.owned(table);
        let columns = table.state()?.stored.clone();
        let request = Request {
            range: Some(KeyRange::prefix(key.to_vec())),
            columns: columns.iter().map(|c| c.name().to_string()).collect(),
            index: Some(index.into()),
            ..Request::default()
        };
        table.scan(request)?.collect()
    }

    fn row_of(&self, named: Named, id: i64) -> Outcome<Record> {
        let table = self.owned(named.table);
        let state = table.state()?;
        match state.find(&state.key_of(&[int(id)])?)? {
            Some(entry) => state.decode(&entry),
            None => Err(named.missing(id)),
        }
    }

    fn named(&self, named: Named, name: &str) -> Outcome<Option<Record>> {
        let key = [Value::String(folded(name).into())];
        Ok(self.rows_by(named.table, "by_unique_name", &key)?.pop())
    }

    fn check_free(&self, named: Named, name: &str, id: Option<i64>) -> Outcome<String> {
        let unique = unique_name(name)?;
        match self.named(named, name)? {
            Some(row) if Some(number(&row[0])) != id => Err(Failure::new(named.exists, name)),
            _ => Ok(unique),
        }
    }

    pub(super) fn add_row(&self, table: u32, values: Vec<Option<Datum>>) -> Outcome<i64> {
        let row = Given {
            slots: values.into_iter().map(|value| value.map(Ok)).collect(),
            ..Given::default()
        };
        let read = |keys: &super::Keys| {
            let key = keys.values().next().and_then(|key| key.first());
            Ok(key.map_or(0, number))
        };
        self.owned(table).put_and_read(vec![row], false, read)
    }

    pub(super) fn change_row(
        &self,
        table: u32,
        id: i64,
        values: Vec<Option<Datum>>,
    ) -> Outcome<()> {
        let row = Given {
            slots: values.into_iter().map(|value| value.map(Ok)).collect(),
            ..Given::default()
        };
        self.owned(table).update(vec![(Ok(vec![int(id)]), row)])?;
        Ok(())
    }

    pub(super) fn remove_row(&self, table: u32, id: i64) -> Outcome<usize> {
        self.owned(table).delete(vec![Ok(vec![int(id)])])
    }

    fn remove(&self, named: Named, id: i64) -> Outcome<()> {
        self.managed(|| match self.remove_row(named.table, id)? {
            0 => Err(named.missing(id)),
            _ => Ok(()),
        })
    }

    fn rename(&self, named: Named, id: i64, name: &str) -> Outcome<()> {
        self.managed(|| {
            let mut slots: Vec<_> = self.row_of(named, id)?.into_iter().map(Some).collect();
            let unique = self.check_free(named, name, Some(id))?;
            slots[1] = Some(Value::String(name.to_string().into()));
            slots[2] = Some(Value::String(unique.into()));
            self.change_row(named.table, id, slots)
        })
    }

    pub fn create_user(&self, name: &str, disabled: bool) -> Outcome<i64> {
        self.managed(|| {
            let unique = self.check_free(users(), name, None)?;
            let name = Value::String(name.to_string().into());
            let unique = Value::String(unique.into());
            let values = [None, Some(name), Some(unique), Some(Value::Bool(disabled))];
            self.add_row(*USERS, values.into())
        })
    }

    pub(super) fn user_row(&self, id: i64) -> Outcome<User> {
        Ok(shown_user(&self.row_of(users(), id)?))
    }

    pub fn user(&self, id: i64) -> Outcome<User> {
        self.managed(|| self.user_row(id))
    }

    pub fn find_user(&self, name: &str) -> Outcome<Option<User>> {
        self.managed(|| Ok(self.named(users(), name)?.as_deref().map(shown_user)))
    }

    pub fn rename_user(&self, id: i64, name: &str) -> Outcome<()> {
        self.rename(users(), id, name)
    }

    pub fn set_disabled(&self, id: i64, disabled: bool) -> Outcome<()> {
        self.managed(|| {
            self.row_of(users(), id)?;
            let values = vec![None, None, None, Some(Value::Bool(disabled))];
            self.change_row(*USERS, id, values)
        })
    }

    pub fn drop_user(&self, id: i64) -> Outcome<()> {
        self.remove(users(), id)
    }

    pub fn create_group(&self, name: &str) -> Outcome<i64> {
        self.managed(|| {
            let unique = self.check_free(groups(), name, None)?;
            let name = Value::String(name.to_string().into());
            let values = vec![None, Some(name), Some(Value::String(unique.into()))];
            self.add_row(*GROUPS, values)
        })
    }

    pub fn group(&self, id: i64) -> Outcome<Group> {
        self.managed(|| Ok(shown_group(&self.row_of(groups(), id)?)))
    }

    pub fn find_group(&self, name: &str) -> Outcome<Option<Group>> {
        self.managed(|| Ok(self.named(groups(), name)?.as_deref().map(shown_group)))
    }

    pub fn rename_group(&self, id: i64, name: &str) -> Outcome<()> {
        self.rename(groups(), id, name)
    }

    pub fn drop_group(&self, id: i64) -> Outcome<()> {
        self.remove(groups(), id)
    }

    fn membership(&self, group: i64, member: Member) -> Outcome<Option<i64>> {
        let (index, _, id) = member.place();
        let found = self.rows_by(*GROUP_MEMBERS, index, &[int(group), int(id)])?;
        Ok(found.first().map(|row| number(&row[0])))
    }

    fn check_member(&self, group: i64, member: Member) -> Outcome<()> {
        self.row_of(groups(), group)?;
        self.check_known(member)
    }

    pub(super) fn check_known(&self, member: Member) -> Outcome<()> {
        match member {
            Member::User(id) => self.row_of(users(), id).map(|_| ()),
            Member::Group(id) => self.row_of(groups(), id).map(|_| ()),
        }
    }

    pub fn add_member(&self, group: i64, member: Member) -> Outcome<bool> {
        self.managed(|| {
            self.check_member(group, member)?;
            if self.membership(group, member)?.is_some() {
                return Ok(false);
            }
            if let Member::Group(id) = member
                && (id == group || self.groups_over(Member::Group(group))?.contains(&id))
            {
                let message = format!("Group {id} already contains group {group}");
                return Err(Failure::Value(if id == group {
                    format!("A group cannot contain itself: {id}")
                } else {
                    message
                }));
            }
            let (user, inner) = match member {
                Member::User(id) => (int(id), Value::Null),
                Member::Group(id) => (Value::Null, int(id)),
            };
            let values = vec![None, Some(int(group)), Some(user), Some(inner)];
            self.add_row(*GROUP_MEMBERS, values)?;
            Ok(true)
        })
    }

    pub fn remove_member(&self, group: i64, member: Member) -> Outcome<bool> {
        self.managed(|| {
            self.check_member(group, member)?;
            let Some(id) = self.membership(group, member)? else {
                return Ok(false);
            };
            let gone = self.owned(*GROUP_MEMBERS).delete(vec![Ok(vec![int(id)])])?;
            Ok(gone == 1)
        })
    }

    pub fn members(&self, group: i64) -> Outcome<Vec<Member>> {
        self.managed(|| {
            self.row_of(groups(), group)?;
            let rows = self.rows_by(*GROUP_MEMBERS, "by_user", &[int(group)])?;
            let members = rows.iter().map(|row| match &row[2] {
                Value::Null => Member::Group(number(&row[3])),
                user => Member::User(number(user)),
            });
            Ok(members.collect())
        })
    }

    pub fn groups_of(&self, member: Member) -> Outcome<BTreeSet<i64>> {
        self.managed(|| self.groups_over(member))
    }

    pub(super) fn groups_over(&self, member: Member) -> Outcome<BTreeSet<i64>> {
        match member {
            Member::User(id) => self.row_of(users(), id)?,
            Member::Group(id) => self.row_of(groups(), id)?,
        };
        let mut found = BTreeSet::new();
        let mut left = vec![member];
        while let Some(member) = left.pop() {
            let (_, column, id) = member.place();
            let index = format!("{}_fkey", column.trim_end_matches("_id"));
            for row in self.rows_by(*GROUP_MEMBERS, &index, &[int(id)])? {
                let group = number(&row[1]);
                if found.insert(group) {
                    left.push(Member::Group(group));
                }
            }
        }
        Ok(found)
    }
}

fn shown_user(row: &[Datum]) -> User {
    User {
        id: number(&row[0]),
        name: text(&row[1]),
        disabled: row[3] == Value::Bool(true),
    }
}

fn shown_group(row: &[Datum]) -> Group {
    Group {
        id: number(&row[0]),
        name: text(&row[1]),
    }
}
