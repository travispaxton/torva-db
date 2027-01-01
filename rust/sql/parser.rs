use super::syntax::{
    Assignment, Change, ColumnDefinition, CreateTable, CreateTrigger, Delete, Index, Insert, Item,
    Join, Kind, Literal, Node, Order, Reference, Select, Statement, TableName, Ttl, Update,
};
use crate::errors::{Failure, Outcome, Sql};
use crate::moment::{self, Read};
use crate::text::{is_word, is_word_start};
use crate::value::{DAY, TIMESTAMPS, Value};

const RESERVED: [&str; 49] = [
    "and",
    "as",
    "asc",
    "between",
    "by",
    "case",
    "cast",
    "create",
    "default",
    "delete",
    "desc",
    "distinct",
    "drop",
    "else",
    "end",
    "explain",
    "false",
    "from",
    "group",
    "having",
    "ilike",
    "in",
    "inner",
    "insert",
    "into",
    "is",
    "join",
    "left",
    "like",
    "limit",
    "not",
    "null",
    "offset",
    "on",
    "or",
    "order",
    "outer",
    "primary",
    "references",
    "returning",
    "select",
    "set",
    "table",
    "then",
    "true",
    "union",
    "unique",
    "update",
    "values",
];
const ALSO_RESERVED: [&str; 3] = ["when", "where", "with"];
const EVENTS: [&str; 3] = ["insert", "update", "delete"];
const TIMINGS: [&str; 2] = ["before", "after"];
const UNITS: [(&str, &str, i128); 4] = [
    ("second", "seconds", moment::SECOND as i128),
    ("minute", "minutes", moment::MINUTE as i128),
    ("hour", "hours", moment::HOUR as i128),
    ("day", "days", DAY as i128),
];
const MOST_DAYS: i128 = 999_999_999;
const DEEPEST: usize = 50;
const TALLEST: usize = 500;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Sort {
    Space,
    Number,
    Bytes,
    String,
    Quoted,
    Word,
    Symbol,
    End,
}

#[derive(Clone, Debug)]
struct Token {
    sort: Sort,
    text: String,
    keyword: String,
    position: usize,
    end: usize,
}

impl Token {
    fn is_name(&self) -> bool {
        self.sort == Sort::Quoted || self.sort == Sort::Word && !is_reserved(&self.keyword)
    }

    fn is(&self, text: &str) -> bool {
        match self.sort {
            Sort::Word => self.keyword == text,
            Sort::Symbol => self.text == text,
            _ => false,
        }
    }
}

fn is_reserved(word: &str) -> bool {
    RESERVED.contains(&word) || ALSO_RESERVED.contains(&word)
}

fn repr(text: &str) -> String {
    Value::String(text.into()).repr()
}

pub fn located(sql: &str, position: usize, message: &str) -> Failure {
    let before = &sql[..position];
    let line = before.matches('\n').count() + 1;
    let start = before.rfind('\n').map_or(0, |at| at + 1);
    let column = before[start..].chars().count() + 1;
    Failure::programming(format!("{message} (line {line}, column {column})"))
}

pub fn too_complex() -> Failure {
    Failure::Sql(
        Sql::NotSupported,
        "The statement is too complex".into(),
        None,
    )
}

fn digits(bytes: &[u8]) -> usize {
    bytes.iter().take_while(|b| b.is_ascii_digit()).count()
}

fn number_end(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let whole = digits(bytes);
    let mut ends = Vec::new();
    let mut with_exponent = |end: usize| {
        if let Some(b'e' | b'E') = bytes.get(end) {
            let signed = matches!(bytes.get(end + 1), Some(b'+' | b'-'));
            let start = end + 1 + usize::from(signed);
            let count = digits(bytes.get(start..).unwrap_or_default());
            if count > 0 {
                ends.push(start + count);
            }
        }
        ends.push(end);
    };
    if bytes.get(whole) == Some(&b'.') {
        let part = digits(&bytes[whole + 1..]);
        if whole + part > 0 {
            with_exponent(whole + 1 + part);
        }
    }
    if whole > 0 {
        with_exponent(whole);
    }
    let free = |end: &usize| !text[*end..].starts_with(is_word);
    ends.into_iter().find(free)
}

fn quoted_end(text: &str, quote: char, least: usize) -> Option<usize> {
    let mut last = None;
    let mut found = 0;
    let mut characters = text.char_indices().skip(1).peekable();
    while let Some((at, c)) = characters.next() {
        if c != quote {
            found += 1;
            continue;
        }
        if characters.next_if(|(_, next)| *next == quote).is_none() {
            return (found >= least).then_some(at + 1);
        }
        if found >= least {
            last = Some(at + 1);
        }
        found += 1;
    }
    last
}

fn space_end(text: &str) -> Option<usize> {
    let space = text.len() - text.trim_start_matches(torva_base::text::is_space).len();
    if space > 0 {
        return Some(space);
    }
    if text.starts_with("--") {
        return Some(text.find('\n').unwrap_or(text.len()));
    }
    let comment = text.strip_prefix("/*")?;
    comment.find("*/").map(|at| at + 4)
}

fn next_token(text: &str) -> Option<(Sort, usize, String)> {
    let plain = |sort, end: usize| (sort, end, text[..end].to_string());
    if let Some(end) = space_end(text) {
        return Some((Sort::Space, end, String::new()));
    }
    if let Some(end) = number_end(text) {
        return Some(plain(Sort::Number, end));
    }
    if text.starts_with(['x', 'X'])
        && text[1..].starts_with('\'')
        && let Some(size) = text[2..].find('\'')
    {
        return Some((Sort::Bytes, size + 3, text[2..size + 2].into()));
    }
    for (quote, least, sort) in [('\'', 0, Sort::String), ('"', 1, Sort::Quoted)] {
        if text.starts_with(quote)
            && let Some(end) = quoted_end(text, quote, least)
        {
            let (pair, one) = (format!("{quote}{quote}"), quote.to_string());
            return Some((sort, end, text[1..end - 1].replace(&pair, &one)));
        }
    }
    if text.starts_with(is_word_start) {
        let end = text.find(|c| !is_word(c)).unwrap_or(text.len());
        return Some(plain(Sort::Word, end));
    }
    for symbol in ["<>", "!=", "<=", ">=", "||"] {
        if text.starts_with(symbol) {
            let shown = if symbol == "!=" { "<>" } else { symbol };
            return Some((Sort::Symbol, 2, shown.into()));
        }
    }
    let symbol = text.starts_with(|c| "-+*/%(),.;<>=?".contains(c));
    symbol.then(|| plain(Sort::Symbol, 1))
}

fn tokenize(sql: &str) -> Outcome<Vec<Token>> {
    let (mut tokens, mut position) = (Vec::new(), 0);
    while let Some(c) = sql[position..].chars().next() {
        let Some((sort, size, text)) = next_token(&sql[position..]) else {
            let shown = repr(c.encode_utf8(&mut [0; 4]));
            let message = format!("Unexpected character: {shown}");
            return Err(located(sql, position, &message));
        };
        let end = position + size;
        if sort != Sort::Space {
            let keyword = if sort == Sort::Word {
                text.to_lowercase()
            } else {
                String::new()
            };
            tokens.push(Token {
                sort,
                text,
                keyword,
                position,
                end,
            });
        }
        position = end;
    }
    tokens.push(Token {
        sort: Sort::End,
        text: String::new(),
        keyword: String::new(),
        position,
        end: position,
    });
    Ok(tokens)
}

pub fn parse(sql: &str) -> Outcome<(Statement, usize)> {
    let mut parser = Parser::new(sql)?;
    let statement = parser.statement()?;
    parser.accept(";");
    parser.ended("the end of the statement")?;
    Ok((statement, parser.parameters))
}

pub fn parse_expression(sql: &str) -> Outcome<Node> {
    let mut parser = Parser::new(sql)?;
    let expression = parser.expression()?;
    parser.ended("the end of the expression")?;
    Ok(expression)
}

pub fn uses_column(sql: &str, parts: &[&str]) -> Outcome<bool> {
    let node = parse_expression(sql)?;
    Ok(node.any(&|node| matches!(&node.kind, Kind::Name(name) if name == parts)))
}

pub fn rename_column(sql: &str, new: &str, parts: &[&str]) -> Outcome<String> {
    let tokens = tokenize(sql)?;
    let mut used = Vec::new();
    parse_expression(sql)?.walk(&mut |node| {
        if matches!(&node.kind, Kind::Name(name) if name == parts) {
            let first = tokens.iter().position(|t| t.position == node.position);
            used.extend(first.map(|first| first + 2 * (parts.len() - 1)));
        }
    });
    let word = new.starts_with(is_word_start) && new.chars().all(is_word);
    let quoted = if word && !is_reserved(&new.to_lowercase()) {
        new.to_string()
    } else {
        format!("\"{}\"", new.replace('"', "\"\""))
    };
    used.sort_unstable();
    used.dedup();
    let mut renamed = sql.to_string();
    for token in used.into_iter().rev().filter_map(|at| tokens.get(at)) {
        renamed.replace_range(token.position..token.end, &quoted);
    }
    Ok(renamed)
}

type Built<'a> = fn(&mut Parser<'a>) -> Outcome<Node>;

struct Parser<'a> {
    sql: &'a str,
    tokens: Vec<Token>,
    next: usize,
    parameters: usize,
    depth: usize,
}

struct Definitions {
    columns: Vec<ColumnDefinition>,
    keys: Vec<Vec<String>>,
    references: Vec<Reference>,
    indexes: Vec<Index>,
}

impl<'a> Parser<'a> {
    fn new(sql: &'a str) -> Outcome<Self> {
        Ok(Parser {
            sql,
            tokens: tokenize(sql)?,
            next: 0,
            parameters: 0,
            depth: 0,
        })
    }

    fn after(&self, count: usize) -> &Token {
        let last = self.tokens.len() - 1;
        &self.tokens[(self.next + count).min(last)]
    }

    fn token(&self) -> &Token {
        self.after(0)
    }

    fn position(&self) -> usize {
        self.token().position
    }

    fn node(&self, position: usize, kind: Kind) -> Outcome<Node> {
        let mut node = Node {
            position,
            height: 1,
            kind,
        };
        let below = node.parts().iter().map(|part| part.height).max();
        node.height += below.unwrap_or(0);
        if node.height > TALLEST {
            return Err(too_complex());
        }
        Ok(node)
    }

    fn fail_at<T>(&self, position: usize, message: &str) -> Outcome<T> {
        Err(located(self.sql, position, message))
    }

    fn fail<T>(&self, message: &str) -> Outcome<T> {
        self.fail_at(self.position(), message)
    }

    fn unexpected<T>(&self, wanted: &str) -> Outcome<T> {
        let token = self.token();
        let found = if token.sort == Sort::End {
            "the end".into()
        } else {
            repr(&token.text)
        };
        self.fail(&format!("Expected {wanted}, found {found}"))
    }

    fn ended(&self, wanted: &str) -> Outcome<()> {
        if self.token().sort == Sort::End {
            return Ok(());
        }
        self.unexpected(wanted)
    }

    fn peek(&self, text: &str) -> bool {
        self.token().is(text)
    }

    fn peek_all(&self, texts: &[&str]) -> bool {
        let mut texts = texts.iter().enumerate();
        texts.all(|(i, text)| self.after(i).is(text))
    }

    fn accept(&mut self, text: &str) -> bool {
        self.accept_all(&[text])
    }

    fn accept_all(&mut self, texts: &[&str]) -> bool {
        let found = self.peek_all(texts);
        if found {
            self.next += texts.len();
        }
        found
    }

    fn expect(&mut self, text: &str) -> Outcome<()> {
        if self.accept(text) {
            return Ok(());
        }
        self.unexpected(&text.to_uppercase())
    }

    fn take(&mut self) -> Token {
        let token = self.token().clone();
        self.next += 1;
        token
    }

    fn identifier(&mut self, wanted: &str) -> Outcome<String> {
        if self.token().is_name() {
            return Ok(self.take().text);
        }
        self.unexpected(wanted)
    }

    fn name(&mut self) -> Outcome<String> {
        self.identifier("a name")
    }

    fn listed<T>(&mut self, parse: fn(&mut Self) -> Outcome<T>) -> Outcome<Vec<T>> {
        let mut found = vec![parse(self)?];
        while self.accept(",") {
            found.push(parse(self)?);
        }
        Ok(found)
    }

    fn names(&mut self) -> Outcome<Vec<String>> {
        self.expect("(")?;
        let names = self.listed(Self::name)?;
        self.expect(")")?;
        Ok(names)
    }

    fn table_name(&mut self) -> Outcome<String> {
        let mut name = self.identifier("a table name")?;
        if self.accept(".") {
            name = format!("{name}.{}", self.identifier("a table name")?);
        }
        Ok(name)
    }

    fn table(&mut self) -> Outcome<TableName> {
        let mut table = self.plain_table()?;
        if self.accept("as") || self.token().is_name() {
            table.alias = self.identifier("an alias")?;
        }
        Ok(table)
    }

    fn plain_table(&mut self) -> Outcome<TableName> {
        let (position, name) = (self.position(), self.table_name()?);
        let alias = name.rsplit('.').next().unwrap_or(&name).to_string();
        Ok(TableName {
            position,
            name,
            alias,
        })
    }

    fn statement(&mut self) -> Outcome<Statement> {
        let position = self.position();
        if self.peek("select") {
            return self.select().map(Statement::Select);
        }
        if self.accept_all(&["insert", "into"]) {
            return self.insert(position).map(Statement::Insert);
        }
        if self.accept("update") {
            return self.update().map(Statement::Update);
        }
        if self.accept_all(&["delete", "from"]) {
            let table = self.table()?;
            let filter = self.filter()?;
            return Ok(Statement::Delete(Delete { table, filter }));
        }
        if self.accept("explain") {
            self.depth += 1;
            if self.depth > DEEPEST {
                return Err(too_complex());
            }
            let statement = self.statement()?;
            return match statement {
                Statement::Select(_) | Statement::Update(_) | Statement::Delete(_) => {
                    Ok(Statement::Explain(Box::new(statement)))
                }
                _ => self.fail_at(position, "EXPLAIN requires a SELECT, UPDATE or DELETE"),
            };
        }
        if self.accept("create") {
            return self.create(position);
        }
        if self.accept("drop") {
            return self.dropped();
        }
        if self.accept_all(&["alter", "table"]) {
            return self.alter();
        }
        if self.accept("savepoint") {
            return self.savepoint().map(Statement::Savepoint);
        }
        if self.accept("release") {
            self.accept("savepoint");
            return self.savepoint().map(Statement::Release);
        }
        if self.accept("begin") {
            self.accept("transaction");
            return Ok(Statement::Begin);
        }
        if self.accept("commit") {
            self.accept("transaction");
            return Ok(Statement::Commit);
        }
        if self.accept("rollback") {
            self.accept("transaction");
            if self.accept("to") {
                self.accept("savepoint");
                return self.savepoint().map(Statement::RollbackTo);
            }
            return Ok(Statement::Rollback);
        }
        self.unexpected("a statement")
    }

    fn savepoint(&mut self) -> Outcome<String> {
        self.identifier("a savepoint name")
    }

    fn select(&mut self) -> Outcome<Select> {
        let position = self.position();
        self.expect("select")?;
        let distinct = self.accept("distinct");
        let items = self.listed(Self::item)?;
        let (mut table, mut joins) = (None, Vec::new());
        if self.accept("from") {
            table = Some(self.table()?);
            while let Some(join) = self.join()? {
                joins.push(join);
            }
            if self.peek(",") {
                return self.fail("Tables must be joined with JOIN ... ON");
            }
        }
        let filter = self.filter()?;
        let (mut group, mut order) = (Vec::new(), Vec::new());
        if self.accept("group") {
            self.expect("by")?;
            group = self.listed(Self::expression)?;
        }
        let having = self.clause("having")?;
        if self.accept("order") {
            self.expect("by")?;
            order = self.listed(Self::ordering)?;
        }
        let limit = self.clause("limit")?;
        let offset = self.clause("offset")?;
        if self.peek("union") {
            return self.fail("UNION is not supported");
        }
        Ok(Select {
            position,
            items,
            distinct,
            table,
            joins,
            filter,
            group,
            having,
            order,
            limit,
            offset,
        })
    }

    fn clause(&mut self, word: &str) -> Outcome<Option<Node>> {
        if !self.accept(word) {
            return Ok(None);
        }
        self.expression().map(Some)
    }

    fn filter(&mut self) -> Outcome<Option<Node>> {
        self.clause("where")
    }

    fn item(&mut self) -> Outcome<Item> {
        let position = self.position();
        let star = |table| Kind::Star(table);
        let mut alias = String::new();
        let expression = if self.accept("*") {
            self.node(position, star(String::new()))?
        } else if matches!(self.token().sort, Sort::Word | Sort::Quoted)
            && self.after(1).text == "."
            && self.after(2).text == "*"
        {
            let table = self.name()?;
            self.expect(".")?;
            self.expect("*")?;
            self.node(position, star(table))?
        } else {
            let expression = self.expression()?;
            if self.accept("as") || self.token().is_name() {
                alias = self.identifier("an alias")?;
            }
            expression
        };
        Ok(Item {
            position,
            expression,
            alias,
        })
    }

    fn join(&mut self) -> Outcome<Option<Join>> {
        let outer = self.accept("left");
        if outer {
            self.accept("outer");
        }
        let inner = !outer && self.accept("inner");
        if !self.accept("join") {
            if outer || inner {
                return self.unexpected("JOIN");
            }
            let token = self.token();
            if ["right", "full", "cross", "natural"].contains(&&*token.keyword) {
                let word = token.text.to_uppercase();
                return self.fail(&format!("{word} JOIN is not supported"));
            }
            return Ok(None);
        }
        let table = self.table()?;
        self.expect("on")?;
        let condition = self.expression()?;
        Ok(Some(Join {
            table,
            condition,
            outer,
        }))
    }

    fn ordering(&mut self) -> Outcome<Order> {
        let expression = self.expression()?;
        let descending = self.accept("desc");
        if !descending {
            self.accept("asc");
        }
        Ok(Order {
            expression,
            descending,
        })
    }

    fn insert(&mut self, position: usize) -> Outcome<Insert> {
        let table = self.plain_table()?;
        let (mut columns, mut rows, mut select) = (None, Vec::new(), None);
        if self.peek("(") {
            columns = Some(self.names()?);
        }
        if self.peek("select") {
            select = Some(self.select()?);
        } else if columns.is_none() && self.accept("default") {
            self.expect("values")?;
            columns = Some(Vec::new());
            rows = vec![Vec::new()];
        } else {
            self.expect("values")?;
            rows = self.listed(Self::row)?;
        }
        let returning = if self.accept("returning") {
            self.listed(Self::item)?
        } else {
            Vec::new()
        };
        Ok(Insert {
            position,
            table,
            columns,
            rows,
            select,
            returning,
        })
    }

    fn row(&mut self) -> Outcome<Vec<Node>> {
        self.expect("(")?;
        let values = self.listed(Self::value)?;
        self.expect(")")?;
        Ok(values)
    }

    fn value(&mut self) -> Outcome<Node> {
        let position = self.position();
        if self.accept("default") {
            return self.node(position, Kind::Default);
        }
        self.expression()
    }

    fn update(&mut self) -> Outcome<Update> {
        let table = self.table()?;
        self.expect("set")?;
        let assignments = self.listed(Self::assignment)?;
        let filter = self.filter()?;
        Ok(Update {
            table,
            assignments,
            filter,
        })
    }

    fn assignment(&mut self) -> Outcome<Assignment> {
        let position = self.position();
        let name = self.identifier("a column name")?;
        self.expect("=")?;
        let value = self.value()?;
        Ok(Assignment {
            position,
            name,
            value,
        })
    }

    fn create(&mut self, position: usize) -> Outcome<Statement> {
        if self.accept("schema") {
            return self.name().map(Statement::CreateSchema);
        }
        if self.accept("table") {
            return self.create_table(position).map(Statement::CreateTable);
        }
        if self.accept("trigger") {
            return self.create_trigger().map(Statement::CreateTrigger);
        }
        let replaces = self.accept_all(&["or", "replace"]);
        if replaces {
            self.expect("class")?;
        }
        if replaces || self.accept("class") {
            let name = self.identifier("a class name")?;
            self.expect("as")?;
            let wasm = self.expression()?;
            return Ok(Statement::CreateClass {
                name,
                wasm,
                replaces,
            });
        }
        let unique = self.accept("unique");
        let text = !unique && self.accept("text");
        if !self.accept("index") {
            return self.unexpected(if unique || text {
                "INDEX"
            } else {
                "TABLE, INDEX, CLASS or SCHEMA"
            });
        }
        let name = self.identifier("an index name")?;
        self.expect("on")?;
        let table = self.table_name()?;
        let columns = self.names()?;
        let index = Index {
            position,
            name,
            columns,
            unique,
            text,
        };
        Ok(Statement::CreateIndex { table, index })
    }

    fn create_trigger(&mut self) -> Outcome<CreateTrigger> {
        let name = self.identifier("a trigger name")?;
        let Some(timing) = TIMINGS.into_iter().find(|timing| self.accept(timing)) else {
            return self.unexpected("BEFORE or AFTER");
        };
        let (mut events, mut update_of) = (Vec::new(), Vec::new());
        while events.is_empty() || self.accept("or") {
            let Some(event) = EVENTS.into_iter().find(|event| self.accept(event)) else {
                return self.unexpected("INSERT, UPDATE or DELETE");
            };
            events.push(event);
            if event == "update" && self.accept("of") {
                update_of.extend(self.listed(|p| p.identifier("a column name"))?);
            }
        }
        self.expect("on")?;
        let table = self.table_name()?;
        self.expect("as")?;
        let wasm = self.expression()?;
        Ok(CreateTrigger {
            name,
            timing,
            events,
            update_of,
            table,
            wasm,
        })
    }

    fn create_table(&mut self, position: usize) -> Outcome<CreateTable> {
        let name = self.table_name()?;
        let mut found = Definitions {
            columns: Vec::new(),
            keys: Vec::new(),
            references: Vec::new(),
            indexes: Vec::new(),
        };
        let mut ttl = None;
        self.expect("(")?;
        loop {
            if self.accept_all(&["primary", "key"]) {
                found.keys.push(self.names()?);
            } else if self.peek_index() {
                found.indexes.push(self.index()?);
            } else if self.peek("ttl") && self.after(1).sort == Sort::Number {
                if ttl.is_some() {
                    return self.fail(&format!("{name} can have only one TTL"));
                }
                ttl = Some(self.ttl()?);
            } else if self.peek("unique") || self.peek_all(&["foreign", "key"]) {
                return self.unnamed();
            } else if self.peek("constraint") {
                let (start, constraint) = (self.position(), self.constraint()?);
                if self.accept("unique") {
                    let columns = self.names()?;
                    found.indexes.push(unique(start, constraint, columns));
                } else {
                    let reference = self.foreign_key(constraint, start)?;
                    found.references.push(reference);
                }
            } else {
                self.column(&mut found, true)?;
            }
            if !self.accept(",") {
                break;
            }
        }
        self.expect(")")?;
        let Definitions {
            columns,
            mut keys,
            references,
            indexes,
        } = found;
        let (Some(primary_key), true) = (keys.pop(), keys.is_empty()) else {
            return self.fail_at(position, &format!("{name} requires one primary key"));
        };
        Ok(CreateTable {
            name,
            columns,
            primary_key,
            references,
            indexes,
            ttl,
        })
    }

    fn column(&mut self, found: &mut Definitions, new_table: bool) -> Outcome<()> {
        let position = self.position();
        let name = self.identifier("a column name")?;
        let mut column = ColumnDefinition {
            position,
            ty: self.ty()?,
            name,
            nullable: true,
            default: None,
            auto: false,
            mask: String::new(),
            computed: String::new(),
        };
        loop {
            let start = self.position();
            if self.accept_all(&["not", "null"]) {
                column.nullable = false;
            } else if self.accept("null") {
                column.nullable = true;
            } else if self.accept("default") {
                column.default = Some(self.expression()?);
            } else if self.accept("auto") {
                column.auto = true;
                column.nullable = false;
            } else if self.accept_all(&["generated", "always"]) || self.peek("as") {
                column.computed = self.computed()?;
            } else if self.accept("mask") {
                if self.token().sort != Sort::String {
                    return self.unexpected("a mask");
                }
                column.mask = self.take().text;
            } else if new_table && self.accept_all(&["primary", "key"]) {
                found.keys.push(vec![column.name.clone()]);
                column.nullable = false;
            } else if self.peek("unique") || self.peek("references") {
                return self.unnamed();
            } else if new_table && self.peek("constraint") {
                let constraint = self.constraint()?;
                let columns = vec![column.name.clone()];
                if self.accept("unique") {
                    found.indexes.push(unique(start, constraint, columns));
                } else if self.accept("references") {
                    let reference = self.reference(constraint, columns, start)?;
                    found.references.push(reference);
                } else {
                    return self.unexpected("UNIQUE or REFERENCES");
                }
            } else {
                break;
            }
        }
        found.columns.push(column);
        Ok(())
    }

    fn computed(&mut self) -> Outcome<String> {
        self.expect("as")?;
        self.expect("(")?;
        let start = self.position();
        self.expression()?;
        let text = self.sql[start..self.position()].trim_matches(torva_base::text::is_space);
        self.expect(")")?;
        if self.peek("stored") {
            return self.fail("A computed column is not stored; leave out STORED");
        }
        self.accept("virtual");
        Ok(text.into())
    }

    fn peek_index(&self) -> bool {
        if self.peek_all(&["unique", "index"]) || self.peek_all(&["text", "index"]) {
            return true;
        }
        if !self.peek("index") {
            return false;
        }
        self.after(1).text == "("
            || self.next + 3 < self.tokens.len()
                && self.after(2).text == "("
                && self.after(3).sort != Sort::Number
    }

    fn index(&mut self) -> Outcome<Index> {
        let position = self.position();
        let unique = self.accept("unique");
        let text = !unique && self.accept("text");
        self.expect("index")?;
        let name = self.identifier("an index name")?;
        let columns = self.names()?;
        Ok(Index {
            position,
            name,
            columns,
            unique,
            text,
        })
    }

    fn unnamed<T>(&self) -> Outcome<T> {
        let kind = if self.peek("unique") {
            "UNIQUE"
        } else {
            "A foreign key"
        };
        self.fail(&format!(
            "{kind} needs a name: put CONSTRAINT and the name before it"
        ))
    }

    fn constraint(&mut self) -> Outcome<String> {
        self.expect("constraint")?;
        self.identifier("a constraint name")
    }

    fn foreign_key(&mut self, name: String, position: usize) -> Outcome<Reference> {
        self.expect("foreign")?;
        self.expect("key")?;
        let columns = self.names()?;
        self.expect("references")?;
        self.reference(name, columns, position)
    }

    fn reference(
        &mut self,
        name: String,
        columns: Vec<String>,
        position: usize,
    ) -> Outcome<Reference> {
        let table = self.table_name()?;
        let references = if self.peek("(") {
            self.names()?
        } else {
            Vec::new()
        };
        let mut on_delete = "restrict";
        if self.accept("on") {
            self.expect("delete")?;
            if self.accept("cascade") {
                on_delete = "cascade";
            } else if self.accept("set") {
                self.expect("null")?;
                on_delete = "set null";
            } else if !self.accept("restrict") {
                return self.unexpected("CASCADE, SET NULL or RESTRICT");
            }
        }
        Ok(Reference {
            position,
            name,
            columns,
            table,
            references,
            on_delete,
        })
    }

    fn ty(&mut self) -> Outcome<String> {
        let name = self.identifier("a type")?.to_lowercase();
        if name == "double" {
            self.accept("precision");
        }
        if name == "decimal" || name == "numeric" {
            self.expect("(")?;
            let (precision, mut scale) = (self.digits()?, "0".to_string());
            if self.accept(",") {
                scale = self.digits()?;
            }
            self.expect(")")?;
            return Ok(format!("decimal({precision},{scale})"));
        }
        Ok(match &*name {
            "bigint" => "int64".into(),
            "blob" | "bytea" => "bytes".into(),
            "boolean" => "bool".into(),
            "double" => "float64".into(),
            "int" | "integer" => "int32".into(),
            "real" => "float32".into(),
            "smallint" => "int16".into(),
            "text" | "varchar" => "string".into(),
            _ => name,
        })
    }

    fn digits(&mut self) -> Outcome<String> {
        let token = self.token();
        let whole = token.text.bytes().all(|b| b.is_ascii_digit());
        if token.sort != Sort::Number || !whole {
            return self.unexpected("a whole number");
        }
        Ok(self.take().text)
    }

    fn dropped(&mut self) -> Outcome<Statement> {
        if self.accept("table") {
            return self.table_name().map(Statement::DropTable);
        }
        if self.accept("schema") {
            return self.name().map(Statement::DropSchema);
        }
        if self.accept("trigger") {
            let name = self.identifier("a trigger name")?;
            self.expect("on")?;
            let table = self.table_name()?;
            return Ok(Statement::DropTrigger { name, table });
        }
        if self.accept("class") {
            return self.identifier("a class name").map(Statement::DropClass);
        }
        self.expect("index")?;
        let name = self.identifier("an index name")?;
        self.expect("on")?;
        let table = self.table_name()?;
        Ok(Statement::DropIndex { name, table })
    }

    fn alter(&mut self) -> Outcome<Statement> {
        let name = self.table_name()?;
        if self.accept_all(&["rename", "to"]) {
            let new = self.table_name()?;
            return Ok(Statement::RenameTable { name, new });
        }
        if self.accept_all(&["drop", "constraint"]) {
            let constraint = self.identifier("a constraint name")?;
            return Ok(Statement::DropReference { name, constraint });
        }
        if self.accept("set") {
            if self.accept_all(&["ttl", "off"]) {
                return Ok(Statement::DropTtl(name));
            }
            let ttl = self.ttl()?;
            return Ok(Statement::SetTtl { name, ttl });
        }
        if self.accept_all(&["add", "foreign"]) {
            return self.fail("A foreign key needs a name: ADD CONSTRAINT name FOREIGN KEY");
        }
        if self.accept_all(&["add", "constraint"]) {
            let start = self.position();
            let constraint = self.identifier("a constraint name")?;
            let reference = self.foreign_key(constraint, start)?;
            return Ok(Statement::AddReference { name, reference });
        }
        let changes = self.listed(Self::change)?;
        Ok(Statement::AlterColumns { name, changes })
    }

    fn ttl(&mut self) -> Outcome<Ttl> {
        self.expect("ttl")?;
        let (position, count) = (self.position(), self.digits()?);
        let mut units = UNITS.iter();
        let unit = units.find(|(one, many, _)| self.accept(one) || self.accept(many));
        let Some((_, _, size)) = unit else {
            return self.unexpected("SECONDS, MINUTES, HOURS or DAYS");
        };
        self.expect("on")?;
        let column = self.identifier("a column name")?;
        let after = count.parse().ok();
        let after = after.and_then(|count: i128| count.checked_mul(*size));
        let longest = (MOST_DAYS + 1) * i128::from(DAY);
        let Some(microseconds) = after.filter(|after| *after < longest) else {
            return self.fail_at(position, "The TTL is too long");
        };
        Ok(Ttl {
            position,
            column,
            microseconds,
        })
    }

    fn change(&mut self) -> Outcome<Change> {
        if self.accept("add") {
            self.accept("column");
            let mut found = Definitions {
                columns: Vec::new(),
                keys: Vec::new(),
                references: Vec::new(),
                indexes: Vec::new(),
            };
            self.column(&mut found, false)?;
            return Ok(Change::Add(found.columns.remove(0)));
        }
        if self.accept("drop") {
            self.accept("column");
            return self.name().map(Change::Drop);
        }
        if self.accept("alter") {
            self.accept("column");
            let name = self.name()?;
            let nullable = self.accept("drop");
            if !nullable {
                self.expect("set")?;
            }
            self.expect("not")?;
            self.expect("null")?;
            return Ok(Change::SetNullable { name, nullable });
        }
        self.expect("rename")?;
        self.accept("column");
        let old = self.name()?;
        self.expect("to")?;
        let new = self.name()?;
        Ok(Change::Rename { old, new })
    }

    fn expression(&mut self) -> Outcome<Node> {
        self.depth += 1;
        if self.depth > DEEPEST {
            return self.fail("The expression is nested too deeply");
        }
        let found = self.chain(Self::conjunction, &["or"])?;
        self.depth -= 1;
        Ok(found)
    }

    fn chain(&mut self, operand: Built<'a>, operators: &[&'static str]) -> Outcome<Node> {
        let mut left = operand(self)?;
        while let Some(operator) = operators.iter().find(|text| self.peek(text)) {
            let position = self.take().position;
            let right = operand(self)?;
            left = self.binary(position, operator, left, right)?;
        }
        Ok(left)
    }

    fn binary(
        &self,
        position: usize,
        operator: &'static str,
        left: Node,
        right: Node,
    ) -> Outcome<Node> {
        let (left, right) = (Box::new(left), Box::new(right));
        let kind = Kind::Binary {
            operator,
            left,
            right,
        };
        self.node(position, kind)
    }

    fn conjunction(&mut self) -> Outcome<Node> {
        self.chain(Self::negation, &["and"])
    }

    fn negation(&mut self) -> Outcome<Node> {
        let (position, mut count) = (self.position(), 0);
        while self.accept("not") {
            count += 1;
        }
        let mut found = self.predicate()?;
        let kept = match count {
            0 => 0,
            count => 2 - count % 2,
        };
        for _ in 0..kept {
            found = self.node(position, Kind::Not(Box::new(found)))?;
        }
        Ok(found)
    }

    fn predicate(&mut self) -> Outcome<Node> {
        const COMPARISONS: [&str; 6] = ["=", "<>", "<", "<=", ">", ">="];
        let mut left = self.sum()?;
        loop {
            let position = self.position();
            if let Some(operator) = COMPARISONS.into_iter().find(|text| self.peek(text)) {
                self.next += 1;
                let right = self.sum()?;
                left = self.binary(position, operator, left, right)?;
                continue;
            }
            let negated;
            if self.accept("is") {
                negated = self.accept("not");
                self.expect("null")?;
                left = self.node(position, Kind::IsNull(Box::new(left)))?;
            } else {
                negated = self.accept("not");
                if self.accept("in") {
                    self.expect("(")?;
                    if self.peek("select") {
                        return self.fail("Subqueries are not supported");
                    }
                    let items = self.listed(Self::expression)?;
                    self.expect(")")?;
                    left = self.node(position, Kind::In(Box::new(left), items))?;
                } else if self.peek("like") || self.peek("ilike") {
                    let caseless = self.take().keyword == "ilike";
                    let (operand, pattern) = (Box::new(left), Box::new(self.sum()?));
                    let kind = Kind::Like {
                        operand,
                        pattern,
                        caseless,
                    };
                    left = self.node(position, kind)?;
                } else if self.accept("between") {
                    let low = self.sum()?;
                    self.expect("and")?;
                    let high = self.sum()?;
                    let above = self.binary(position, ">=", left.clone(), low)?;
                    let below = self.binary(position, "<=", left, high)?;
                    left = self.binary(position, "and", above, below)?;
                } else if negated {
                    return self.unexpected("IN, LIKE, ILIKE or BETWEEN");
                } else {
                    return Ok(left);
                }
            }
            if negated {
                left = self.node(position, Kind::Not(Box::new(left)))?;
            }
        }
    }

    fn sum(&mut self) -> Outcome<Node> {
        self.chain(Self::product, &["+", "-", "||"])
    }

    fn product(&mut self) -> Outcome<Node> {
        self.chain(Self::factor, &["*", "/", "%"])
    }

    fn factor(&mut self) -> Outcome<Node> {
        let (position, mut negative) = (self.position(), false);
        while self.peek("+") || self.peek("-") {
            negative ^= self.take().text == "-";
        }
        let found = self.primary()?;
        if negative {
            return self.node(position, Kind::Negate(Box::new(found)));
        }
        Ok(found)
    }

    fn literal(&self, position: usize, value: Value<'static>) -> Outcome<Node> {
        self.node(position, Kind::Literal(Literal::Value(value)))
    }

    fn primary(&mut self) -> Outcome<Node> {
        let position = self.position();
        match self.token().sort {
            Sort::Number => {
                let text = self.take().text;
                let literal = self.number(&text)?;
                return self.node(position, Kind::Literal(literal));
            }
            Sort::String => {
                let text = self.take().text;
                return self.literal(position, Value::String(text.into()));
            }
            Sort::Bytes => {
                let text = self.take().text;
                let Ok(bytes) = torva_base::text::from_hex(&text) else {
                    return self.fail_at(position, "Invalid bytes");
                };
                return self.literal(position, Value::Bytes(bytes.into()));
            }
            _ => {}
        }
        if self.accept("?") {
            self.parameters += 1;
            return self.node(position, Kind::Parameter(self.parameters - 1));
        }
        if self.accept("(") {
            if self.peek("select") {
                return self.fail("Subqueries are not supported");
            }
            let found = self.expression()?;
            self.expect(")")?;
            return Ok(found);
        }
        for (word, value) in [
            ("null", Value::Null),
            ("true", Value::Bool(true)),
            ("false", Value::Bool(false)),
        ] {
            if self.accept(word) {
                return self.literal(position, value);
            }
        }
        if self.accept("case") {
            return self.case(position);
        }
        if self.accept("cast") {
            self.expect("(")?;
            let operand = Box::new(self.expression()?);
            self.expect("as")?;
            let ty = self.ty()?;
            self.expect(")")?;
            return self.node(position, Kind::Cast(operand, ty));
        }
        let keyword = self.token().keyword.clone();
        if ["date", "time", "timestamp"].contains(&&*keyword) && self.after(1).sort == Sort::String
        {
            let text = self.after(1).text.clone();
            self.next += 2;
            let Some(literal) = moment_literal(&keyword, &text) else {
                let message = format!("Invalid {keyword}: {}", repr(&text));
                return self.fail_at(position, &message);
            };
            return self.node(position, Kind::Literal(literal));
        }
        let word = self.token().sort == Sort::Word;
        let name = self.identifier("an expression")?;
        if word && self.accept("(") {
            return self.call(name.to_lowercase(), position);
        }
        let mut parts = vec![name];
        while self.accept(".") {
            parts.push(self.name()?);
        }
        self.node(position, Kind::Name(parts))
    }

    fn number(&self, text: &str) -> Outcome<Literal> {
        if text.len() > 1000 {
            return self.fail("The number has too many digits");
        }
        if text.contains(['e', 'E']) {
            let value: f64 = text.parse().unwrap_or(f64::INFINITY);
            if value.is_infinite() {
                return self.fail("The number is out of range");
            }
            return Ok(Literal::Value(Value::Float(value)));
        }
        if text.contains('.') {
            let value = text.parse().map(Value::Decimal);
            return Ok(value.map_or_else(|()| Literal::Invalid(text.into()), Literal::Value));
        }
        let big = text.parse::<num_bigint::BigInt>().unwrap_or_default();
        Ok(match super::functions::big_in_range(&big) {
            Ok(value) => Literal::Value(Value::Int(value)),
            Err(e) => Literal::Invalid(e.to_string()),
        })
    }

    fn call(&mut self, name: String, position: usize) -> Outcome<Node> {
        let (start, mut distinct) = (self.position(), false);
        let arguments = if self.accept("*") {
            vec![self.node(start, Kind::Star(String::new()))?]
        } else if self.peek(")") {
            Vec::new()
        } else {
            distinct = self.accept("distinct");
            self.listed(Self::expression)?
        };
        self.expect(")")?;
        let kind = Kind::Call {
            name,
            arguments,
            distinct,
        };
        self.node(position, kind)
    }

    fn case(&mut self, position: usize) -> Outcome<Node> {
        let operand = if self.peek("when") {
            None
        } else {
            Some(Box::new(self.expression()?))
        };
        let mut branches = Vec::new();
        while self.accept("when") {
            let condition = self.expression()?;
            self.expect("then")?;
            branches.push((condition, self.expression()?));
        }
        if branches.is_empty() {
            return self.unexpected("WHEN");
        }
        let otherwise = self.clause("else")?.map(Box::new);
        self.expect("end")?;
        let kind = Kind::Case {
            operand,
            branches,
            otherwise,
        };
        self.node(position, kind)
    }
}

fn unique(position: usize, name: String, columns: Vec<String>) -> Index {
    Index {
        position,
        name,
        columns,
        unique: true,
        text: false,
    }
}

fn moment_literal(kind: &str, text: &str) -> Option<Literal> {
    let invalid = |message: String| Literal::Invalid(message);
    Some(match kind {
        "date" => Literal::Value(Value::Date(moment::read_date(text)?)),
        "time" => match moment::read_time(text)? {
            (time, false) => Literal::Value(Value::Time(time)),
            (_, true) => invalid("A time cannot have a time zone".into()),
        },
        _ => match moment::read_timestamp(text)? {
            Read::Aware(at) if TIMESTAMPS.contains(&at) => Literal::Value(Value::Timestamp(at)),
            Read::Aware(_) => invalid(format!("The timestamp is out of range: {text}")),
            Read::Naive(at) => invalid(format!(
                "A timestamp requires a time zone, such as {}",
                moment::timestamp_text(at)
            )),
        },
    })
}
