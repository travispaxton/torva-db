use crate::value::Value;

#[derive(Clone, PartialEq, Debug)]
pub enum Literal {
    Value(Value<'static>),
    Invalid(String),
}

#[derive(Clone, PartialEq, Debug)]
pub struct Node {
    pub position: usize,
    pub height: usize,
    pub kind: Kind,
}

#[derive(Clone, PartialEq, Debug)]
pub enum Kind {
    Literal(Literal),
    Parameter(usize),
    Name(Vec<String>),
    Star(String),
    Default,
    Not(Box<Node>),
    Negate(Box<Node>),
    Binary {
        operator: &'static str,
        left: Box<Node>,
        right: Box<Node>,
    },
    IsNull(Box<Node>),
    In(Box<Node>, Vec<Node>),
    Like {
        operand: Box<Node>,
        pattern: Box<Node>,
        caseless: bool,
    },
    Case {
        operand: Option<Box<Node>>,
        branches: Vec<(Node, Node)>,
        otherwise: Option<Box<Node>>,
    },
    Cast(Box<Node>, String),
    Call {
        name: String,
        arguments: Vec<Node>,
        distinct: bool,
    },
}

impl Node {
    pub fn parts(&self) -> Vec<&Node> {
        match &self.kind {
            Kind::Literal(_)
            | Kind::Parameter(_)
            | Kind::Name(_)
            | Kind::Star(_)
            | Kind::Default => vec![],
            Kind::Not(e) | Kind::Negate(e) | Kind::IsNull(e) | Kind::Cast(e, _) => vec![e],
            Kind::Binary { left, right, .. } => vec![left, right],
            Kind::In(operand, items) => [&**operand].into_iter().chain(items).collect(),
            Kind::Like {
                operand, pattern, ..
            } => vec![operand, pattern],
            Kind::Case {
                operand,
                branches,
                otherwise,
            } => {
                let inner = branches.iter().flat_map(|(when, then)| [when, then]);
                let first = operand.iter().map(|e| &**e);
                let last = otherwise.iter().map(|e| &**e);
                first.chain(inner).chain(last).collect()
            }
            Kind::Call { arguments, .. } => arguments.iter().collect(),
        }
    }

    pub fn walk<'a>(&'a self, visit: &mut dyn FnMut(&'a Node)) {
        visit(self);
        for part in self.parts() {
            part.walk(visit);
        }
    }

    pub fn any(&self, test: &dyn Fn(&Node) -> bool) -> bool {
        test(self) || self.parts().into_iter().any(|part| part.any(test))
    }
}

#[derive(Clone, Debug)]
pub struct TableName {
    pub position: usize,
    pub name: String,
    pub alias: String,
}

#[derive(Clone, Debug)]
pub struct Join {
    pub table: TableName,
    pub condition: Node,
    pub outer: bool,
}

#[derive(Clone, Debug)]
pub struct Item {
    pub position: usize,
    pub expression: Node,
    pub alias: String,
}

#[derive(Clone, Debug)]
pub struct Order {
    pub expression: Node,
    pub descending: bool,
}

#[derive(Clone, Debug)]
pub struct Select {
    pub position: usize,
    pub items: Vec<Item>,
    pub distinct: bool,
    pub table: Option<TableName>,
    pub joins: Vec<Join>,
    pub filter: Option<Node>,
    pub group: Vec<Node>,
    pub having: Option<Node>,
    pub order: Vec<Order>,
    pub limit: Option<Node>,
    pub offset: Option<Node>,
}

#[derive(Clone, Debug)]
pub struct Insert {
    pub position: usize,
    pub table: TableName,
    pub columns: Option<Vec<String>>,
    pub rows: Vec<Vec<Node>>,
    pub select: Option<Select>,
    pub returning: Vec<Item>,
}

#[derive(Clone, Debug)]
pub struct Assignment {
    pub position: usize,
    pub name: String,
    pub value: Node,
}

#[derive(Clone, Debug)]
pub struct Update {
    pub table: TableName,
    pub assignments: Vec<Assignment>,
    pub filter: Option<Node>,
}

#[derive(Clone, Debug)]
pub struct Delete {
    pub table: TableName,
    pub filter: Option<Node>,
}

#[derive(Clone, Debug)]
pub struct Reference {
    pub position: usize,
    pub name: String,
    pub columns: Vec<String>,
    pub table: String,
    pub references: Vec<String>,
    pub on_delete: &'static str,
}

#[derive(Clone, Debug)]
pub struct Index {
    pub position: usize,
    pub name: String,
    pub columns: Vec<String>,
    pub unique: bool,
    pub text: bool,
}

#[derive(Clone, Debug)]
pub struct Ttl {
    pub position: usize,
    pub column: String,
    pub microseconds: i128,
}

#[derive(Clone, Debug)]
pub struct ColumnDefinition {
    pub position: usize,
    pub name: String,
    pub ty: String,
    pub nullable: bool,
    pub default: Option<Node>,
    pub auto: bool,
    pub mask: String,
    pub computed: String,
}

#[derive(Clone, Debug)]
pub struct CreateTable {
    pub name: String,
    pub columns: Vec<ColumnDefinition>,
    pub primary_key: Vec<String>,
    pub references: Vec<Reference>,
    pub indexes: Vec<Index>,
    pub ttl: Option<Ttl>,
}

#[derive(Clone, Debug)]
pub enum Change {
    Add(ColumnDefinition),
    Drop(String),
    Rename { old: String, new: String },
    SetNullable { name: String, nullable: bool },
}

#[derive(Clone, Debug)]
pub struct CreateTrigger {
    pub name: String,
    pub timing: &'static str,
    pub events: Vec<&'static str>,
    pub update_of: Vec<String>,
    pub table: String,
    pub wasm: Node,
}

#[derive(Clone, Debug)]
pub enum Statement {
    Select(Select),
    Insert(Insert),
    Update(Update),
    Delete(Delete),
    Explain(Box<Statement>),
    CreateTable(CreateTable),
    DropTable(String),
    RenameTable {
        name: String,
        new: String,
    },
    AlterColumns {
        name: String,
        changes: Vec<Change>,
    },
    AddReference {
        name: String,
        reference: Reference,
    },
    DropReference {
        name: String,
        constraint: String,
    },
    CreateTrigger(CreateTrigger),
    DropTrigger {
        name: String,
        table: String,
    },
    CreateClass {
        name: String,
        wasm: Node,
        replaces: bool,
    },
    DropClass(String),
    SetTtl {
        name: String,
        ttl: Ttl,
    },
    DropTtl(String),
    CreateIndex {
        table: String,
        index: Index,
    },
    DropIndex {
        name: String,
        table: String,
    },
    CreateSchema(String),
    DropSchema(String),
    Begin,
    Commit,
    Rollback,
    Savepoint(String),
    RollbackTo(String),
    Release(String),
}
