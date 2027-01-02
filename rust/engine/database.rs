use std::collections::{BTreeMap, BTreeSet};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::time::{SystemTime, UNIX_EPOCH};

use super::fire::run_trigger;
use super::guard::{Actor, denied};
use super::hosting::{Clock, Execution, Limits};
use super::keys::KeyMap;
use super::lock::{FileLock, Gate, LOCK, wrong};
use super::plan::{Fired, Plan};
use super::report::Report;
use super::state::{PRESENT, Record, States, TableState, Trees, World, deleted, keys_of};
use super::table::Table;
use super::writing::Writing;
use crate::catalog::Catalog;
use crate::errors::{Failure, Kind, Outcome};
use crate::settings::{Step, reached, settings};
use crate::sql::nested::Nested;
use crate::storage::{
    self, DELETED, Entry, Key, Log, Range, Root, Segment, Tree, Writer, sections, sync_directory,
};
use crate::system::{CHANGES, Rows, SEQUENCES, SYSTEM, dump, load, sequence_row};
use crate::trigger::{CLOCK, Inserting, ServiceDef};

pub const ROOT: &str = "root.json";
pub const FLUSH_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Clone)]
pub struct Options {
    pub sync: bool,
    pub flush_bytes: u64,
    pub limits: Limits,
    pub clock: Clock,
    pub services: Vec<Arc<ServiceDef>>,
}

fn system_time() -> Outcome<i64> {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    Ok(since.map_or(0, |since| since.as_micros() as i64))
}

impl Default for Options {
    fn default() -> Self {
        Options {
            sync: true,
            flush_bytes: FLUSH_BYTES,
            limits: Limits::default(),
            clock: Arc::new(system_time),
            services: Vec::new(),
        }
    }
}

type Changes = Vec<(u32, Vec<Entry>)>;
pub type Generated = BTreeMap<(u32, u64), u64>;

pub struct Inner {
    closed: bool,
    pub failed: bool,
    pub loaded: bool,
    depth: usize,
    transaction: bool,
    firing: usize,
    serving: bool,
    execution: Execution,
    pending: Changes,
    pub generated: Generated,
    defined: bool,
    needs_files: bool,
    root: Root,
    log: Option<Arc<Log>>,
    trees: Trees,
    catalog: Arc<Catalog>,
    states: Arc<States>,
    lock: Option<Arc<FileLock>>,
    edition: u64,
}

pub struct Shared {
    path: PathBuf,
    process: u32,
    options: Options,
    gate: Gate,
    inner: Mutex<Inner>,
}

#[derive(Clone)]
pub struct Database {
    shared: Arc<Shared>,
    actor: Actor,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
    Done,
    Failed,
    Interrupted,
}

#[derive(Clone, Copy, Debug)]
pub struct Mark {
    pending: usize,
    defined: bool,
    needs_files: bool,
}

pub(super) struct Held<'a>(&'a Gate);

impl Drop for Held<'_> {
    fn drop(&mut self) {
        self.0.release();
    }
}

struct Outside<'a>(&'a Database, bool);

impl Drop for Outside<'_> {
    fn drop(&mut self) {
        self.0.inner().serving = self.1;
    }
}

fn status_of(e: &Failure) -> Status {
    if e.is_exception() {
        Status::Failed
    } else {
        Status::Interrupted
    }
}

fn ignore_io(done: storage::Result<()>) -> Outcome<()> {
    match done {
        Err(e @ storage::Error::Stopped(_)) => Err(e.into()),
        _ => Ok(()),
    }
}

fn listed(path: &Path) -> Outcome<Vec<PathBuf>> {
    let shown = |e| Failure::Io(e, Some(path.into()));
    let entries = std::fs::read_dir(path).map_err(shown)?;
    let paths = entries.map(|entry| Ok(entry.map_err(shown)?.path()));
    let mut paths = paths.collect::<Outcome<Vec<_>>>()?;
    paths.sort();
    Ok(paths)
}

fn has_extension(path: &Path, extension: &str) -> bool {
    path.extension().is_some_and(|found| found == extension)
}

fn file_id(path: &Path) -> u64 {
    let stem = path.file_stem().and_then(|stem| stem.to_str());
    let id = stem.and_then(|stem| stem.rsplit('-').next()?.parse().ok());
    id.unwrap_or_default()
}

fn file_ids(segments: &[Arc<Segment>]) -> Vec<u64> {
    segments.iter().map(|s| file_id(s.path())).collect()
}

fn next_ids(catalog: &Catalog) -> (u32, u64) {
    (catalog.next_id, catalog.next_column_id)
}

impl Database {
    fn new(path: &Path, lock: FileLock, options: Options) -> Outcome<Self> {
        let root = Root::load(&path.join(ROOT))?;
        sync_directory(path)?;
        let log = Log::open(&log_path(path, root.wal))?;
        let execution = Execution::new(options.limits);
        let shared = Arc::new(Shared {
            path: path.into(),
            process: std::process::id(),
            options,
            gate: Gate::default(),
            inner: Mutex::new(Inner {
                closed: false,
                failed: false,
                loaded: false,
                depth: 0,
                transaction: false,
                firing: 0,
                serving: false,
                execution,
                pending: Vec::new(),
                generated: Generated::new(),
                defined: false,
                needs_files: false,
                root,
                log: Some(Arc::new(log)),
                trees: Trees::new(),
                catalog: Arc::default(),
                states: Arc::default(),
                lock: Some(Arc::new(lock)),
                edition: 0,
            }),
        });
        let actor = Actor::Unset;
        let database = Database { shared, actor };
        database.exclusive(|| Ok(()))?;
        Ok(database)
    }

    pub fn create(path: &Path, options: Options) -> Outcome<Self> {
        create_directory(path)?;
        let lock = FileLock::acquire(path, LOCK)?;
        if path.join(ROOT).exists() {
            let shown = path.display().to_string();
            return Err(Failure::new(Kind::DatabaseExists, shown));
        }
        for other in listed(path)? {
            let name = other.file_name().unwrap_or_default();
            if name != LOCK && name != "root.tmp" {
                let message = format!("Directory is not empty: {}", path.display());
                return Err(Failure::Value(message));
            }
        }
        Root::new(1, 2, BTreeMap::new()).save(&path.join(ROOT))?;
        Self::new(path, lock, options).map_err(|e| match e {
            Failure::Io(..) => {
                let message = "The database was saved but not opened";
                let shown = Failure::new(Kind::OutcomeUnknown, message);
                Failure::Caused(Box::new(shown), Box::new(e))
            }
            e => e,
        })
    }

    pub fn open(path: &Path, options: Options) -> Outcome<Self> {
        let check = || {
            if path.join(ROOT).exists() {
                return Ok(());
            }
            let shown = path.display().to_string();
            Err(Failure::new(Kind::DatabaseNotFound, shown))
        };
        check()?;
        let lock = FileLock::acquire(path, LOCK)?;
        check()?;
        Self::new(path, lock, options)
    }

    pub fn with_actor(&self, actor: Actor) -> Self {
        Database {
            shared: self.shared.clone(),
            actor,
        }
    }

    pub fn with_full_access(&self) -> Self {
        self.with_actor(Actor::Full)
    }

    pub fn full_access(&self) -> Outcome<Self> {
        match &self.actor {
            Actor::User(_) => Err(denied("A user cannot ask for full access")),
            _ => Ok(self.with_full_access()),
        }
    }

    pub fn as_user(&self, id: i64) -> Outcome<Self> {
        self.exclusive(|| {
            if let Actor::User(session) = &self.actor
                && session.user != id
            {
                return Err(denied("A user cannot act as another user"));
            }
            self.user_row(id)?;
            Ok(self.with_actor(Actor::user(id)))
        })
    }

    pub(super) fn actor(&self) -> &Actor {
        &self.actor
    }

    pub(super) fn edition(&self) -> u64 {
        self.inner().edition
    }

    pub fn path(&self) -> &Path {
        &self.shared.path
    }

    pub(super) fn inner(&self) -> MutexGuard<'_, Inner> {
        match self.shared.inner.try_lock() {
            Ok(inner) => inner,
            Err(TryLockError::Poisoned(inner)) => inner.into_inner(),
            Err(TryLockError::WouldBlock) => panic!("The state of the database is in use"),
        }
    }

    fn is_foreign(&self) -> bool {
        std::process::id() != self.shared.process
    }

    fn check_process(&self) -> Outcome<()> {
        if self.is_foreign() {
            return wrong("The database was opened by another process; reopen it");
        }
        Ok(())
    }

    pub(super) fn held(&self) -> Outcome<Held<'_>> {
        self.shared.gate.acquire()?;
        Ok(Held(&self.shared.gate))
    }

    pub(super) fn id(&self) -> usize {
        Arc::as_ptr(&self.shared).addr()
    }

    pub(super) fn default_limits(&self) -> Limits {
        self.shared.options.limits
    }

    fn start_execution(&self, limits: Limits) {
        self.inner().execution = Execution::new(limits);
    }

    pub(super) fn execution(&self) -> Execution {
        self.inner().execution.clone()
    }

    pub(super) fn firing(&self) -> usize {
        self.inner().firing
    }

    pub fn services(&self) -> Vec<Arc<ServiceDef>> {
        let given = self.shared.options.services.iter();
        given.chain([&*CLOCK]).cloned().collect()
    }

    pub fn now(&self) -> Outcome<i64> {
        self.outside(|| (self.shared.options.clock)())?
    }

    pub(super) fn outside<R>(&self, action: impl FnOnce() -> R) -> Outcome<R> {
        let _held = self.held()?;
        let before = std::mem::replace(&mut self.inner().serving, true);
        let _outside = Outside(self, before);
        Ok(action())
    }

    pub(super) fn is_busy(&self) -> bool {
        self.inner().depth > 0
    }

    fn check_outside(&self) -> Outcome<()> {
        if self.inner().serving {
            return wrong("A service or a clock cannot use the database that called it");
        }
        Ok(())
    }

    pub(super) fn check(&self, write: bool) -> Outcome<()> {
        self.check_outside()?;
        let (closed, failed, transaction) = {
            let inner = self.inner();
            (inner.closed, inner.failed, inner.transaction)
        };
        if closed {
            let shown = self.shared.path.display().to_string();
            return Err(Failure::new(Kind::DatabaseClosed, shown));
        }
        if transaction {
            self.check_loaded()?;
        }
        if write && failed {
            return wrong("An earlier write failed; reopen the database");
        }
        Ok(())
    }

    fn check_loaded(&self) -> Outcome<()> {
        if self.inner().loaded {
            return Ok(());
        }
        wrong("The transaction was interrupted and cannot continue")
    }

    pub fn close(&self) -> Outcome<()> {
        if self.is_foreign() {
            if let Ok(mut inner) = self.shared.inner.try_lock() {
                Self::shut(&mut inner);
            }
            return Ok(());
        }
        let _held = self.held()?;
        if self.inner().depth > 0 {
            return wrong("A transaction cannot close the database");
        }
        Self::shut(&mut self.inner());
        Ok(())
    }

    fn shut(inner: &mut Inner) {
        inner.closed = true;
        inner.states = Arc::default();
        inner.trees.clear();
        if let Some(log) = inner.log.take() {
            log.close();
        }
        inner.lock = None;
    }

    pub fn begin(&self) -> Outcome<()> {
        self.check_process()?;
        let _held = self.held()?;
        if self.inner().depth > 0 {
            return wrong("A transaction cannot contain another transaction");
        }
        self.enter()?;
        self.inner().transaction = true;
        Ok(())
    }

    pub fn in_transaction(&self) -> bool {
        !self.is_foreign() && self.shared.gate.is_mine() && self.inner().transaction
    }

    pub fn end(&self, status: Status) -> Outcome<()> {
        if self.is_foreign() {
            return self.leave(status);
        }
        if !self.shared.gate.is_mine() {
            return wrong("A transaction must end in the thread that began it");
        }
        self.check_outside()?;
        self.inner().transaction = false;
        self.leave(status)
    }

    fn enter(&self) -> Outcome<()> {
        self.check_process()?;
        self.shared.gate.acquire()?;
        let entered = self.entered();
        if entered.is_err() {
            self.shared.gate.release();
        }
        entered
    }

    fn entered(&self) -> Outcome<()> {
        self.check(false)?;
        let lock = {
            let mut inner = self.inner();
            if inner.depth > 0 {
                let is_call = inner.transaction && inner.depth == 1;
                inner.depth += 1;
                drop(inner);
                if is_call {
                    self.start_execution(self.current_limits());
                }
                return Ok(());
            }
            inner.lock.clone()
        };
        let Some(lock) = lock else {
            return self.check(false);
        };
        lock.hold()?;
        self.inner().depth = 1;
        let opened = self.refresh().and_then(|()| {
            self.reset();
            self.start_execution(self.default_limits());
            let expired = self.expire();
            expired.or_else(|e| self.rollback(e.is_exception()).and(Err(e)))?;
            self.start_execution(self.current_limits());
            Ok(())
        });
        if opened.is_err() {
            self.free(&lock);
        }
        opened
    }

    fn free(&self, lock: &FileLock) {
        self.inner().depth = 0;
        let _ = lock.free();
    }

    fn leave(&self, status: Status) -> Outcome<()> {
        if self.is_foreign() {
            return match status {
                Status::Done => self.check_process(),
                _ => Ok(()),
            };
        }
        let _held = Held(&self.shared.gate);
        let lock = {
            let mut inner = self.inner();
            if inner.depth > 1 {
                inner.loaded &= status != Status::Interrupted;
                inner.depth -= 1;
                return Ok(());
            }
            inner.lock.clone()
        };
        let work = || match status {
            Status::Done => {
                let saved = self.check_loaded().and_then(|()| self.commit());
                saved.or_else(|e| self.rollback(e.is_exception()).and(Err(e)))
            }
            status => self.rollback(status == Status::Failed),
        };
        let done = catch_unwind(AssertUnwindSafe(work));
        if let Some(lock) = lock {
            self.free(&lock);
        }
        done.unwrap_or_else(|panic| {
            self.inner().loaded = false;
            resume_unwind(panic)
        })
    }

    pub fn exclusive<R>(&self, action: impl FnOnce() -> Outcome<R>) -> Outcome<R> {
        self.enter()?;
        match catch_unwind(AssertUnwindSafe(action)) {
            Ok(Ok(made)) => self.leave(Status::Done).map(|()| made),
            Ok(Err(e)) => self.leave(status_of(&e)).and(Err(e)),
            Err(panic) => {
                let _ = self.leave(Status::Interrupted);
                resume_unwind(panic)
            }
        }
    }

    pub fn mark(&self) -> Outcome<Mark> {
        self.check_process()?;
        let _held = self.held()?;
        self.check(false)?;
        if !self.inner().transaction {
            return wrong("A savepoint needs a transaction");
        }
        Ok(self.position())
    }

    pub fn undo(&self, mark: Mark) -> Outcome<()> {
        self.check_process()?;
        let _held = self.held()?;
        self.check_outside()?;
        let usable = {
            let inner = self.inner();
            inner.transaction && inner.loaded
        };
        if usable { self.return_to(mark) } else { Ok(()) }
    }

    fn position(&self) -> Mark {
        let inner = self.inner();
        Mark {
            pending: inner.pending.len(),
            defined: inner.defined,
            needs_files: inner.needs_files,
        }
    }

    pub fn undo_on_error<R>(&self, action: impl FnOnce() -> Outcome<R>) -> Outcome<R> {
        let mark = self.position();
        action().or_else(|e| {
            let loaded = self.inner().loaded;
            if e.is_exception() && loaded {
                self.return_to(mark)?;
            }
            Err(e)
        })
    }

    pub fn return_to(&self, mark: Mark) -> Outcome<()> {
        self.check_process()?;
        let _held = self.held()?;
        self.check(false)?;
        let (pending, generated, next, transaction) = {
            let mut inner = self.inner();
            if inner.pending.len() <= mark.pending {
                return Ok(());
            }
            let mut pending = std::mem::take(&mut inner.pending);
            pending.truncate(mark.pending);
            let generated = std::mem::take(&mut inner.generated);
            inner.loaded = false;
            let transaction = std::mem::replace(&mut inner.transaction, false);
            (pending, generated, next_ids(&inner.catalog), transaction)
        };
        let done = self.reload_on_error(|| {
            self.refresh()?;
            self.put_back(&pending, &SYSTEM.tree_ids())?;
            self.adopt(self.load_catalog()?)?;
            self.put_back(&pending, &self.world().catalog.tree_ids())?;
            let mut inner = self.inner();
            inner.pending = pending;
            inner.generated = generated;
            (inner.defined, inner.needs_files) = (mark.defined, mark.needs_files);
            drop(inner);
            self.keep_ids(next)
        });
        self.inner().transaction = transaction;
        done
    }

    fn keep_ids(&self, (id, column): (u32, u64)) -> Outcome<()> {
        let catalog = self.world().catalog;
        if id > catalog.next_id || column > catalog.next_column_id {
            let mut catalog = Catalog::clone(&catalog);
            catalog.next_id = catalog.next_id.max(id);
            catalog.next_column_id = catalog.next_column_id.max(column);
            self.define(catalog, None)?;
        }
        Ok(())
    }

    fn put_back(&self, pending: &Changes, trees: &BTreeSet<u32>) -> Outcome<()> {
        for (id, section) in pending.iter().filter(|(id, _)| trees.contains(id)) {
            self.put(*id, section)?;
        }
        Ok(())
    }

    fn reset(&self) {
        let mut inner = self.inner();
        inner.pending = Vec::new();
        inner.generated = Generated::new();
        (inner.defined, inner.needs_files) = (false, false);
    }

    fn expire(&self) -> Outcome<()> {
        let (states, full) = (self.world().states, self.with_full_access());
        let tables = states.values().filter(|s| s.table.ttl.is_some());
        let tables: Vec<_> = tables.map(|s| Table::new(&full, s.id())).collect();
        if self.inner().failed || tables.is_empty() {
            return Ok(());
        }
        let now = self.now()?;
        let mut due = Vec::new();
        for table in tables {
            let keys = table.expired(now)?;
            due.push((table, keys));
        }
        loop {
            let mut progress = false;
            for (table, keys) in &mut due {
                progress |= table.expire(now, keys)?;
            }
            if !progress {
                return self.commit();
            }
        }
    }

    pub(super) fn pending_trees(&self) -> (BTreeSet<u32>, bool) {
        let inner = self.inner();
        let trees = inner.pending.iter().map(|(id, _)| *id).collect();
        (trees, inner.defined)
    }

    fn commit(&self) -> Outcome<()> {
        self.stage_numbers()?;
        let numbers = self.number_changes()?;
        if !numbers.is_empty() {
            self.stage(vec![(*CHANGES, numbers)])?;
        }
        let (needs_files, defined, empty) = {
            let inner = self.inner();
            (inner.needs_files, inner.defined, inner.pending.is_empty())
        };
        if needs_files {
            self.checkpoint()?;
        } else if !empty {
            self.append(self.shared.options.sync || defined)?;
        }
        self.reset();
        Ok(())
    }

    fn rollback(&self, intact: bool) -> Outcome<()> {
        let (generated, next, defined, failed) = {
            let mut inner = self.inner();
            if !inner.pending.is_empty() || !intact {
                inner.loaded = false;
            }
            let generated = std::mem::take(&mut inner.generated);
            let next = next_ids(&inner.catalog);
            (generated, next, inner.defined, inner.failed)
        };
        self.reset();
        if failed || !(defined || !generated.is_empty()) {
            return Ok(());
        }
        self.refresh()?;
        self.keep_ids(next)?;
        self.inner().generated = generated;
        self.commit()
    }

    fn log(&self) -> Outcome<Arc<Log>> {
        let log = self.inner().log.clone();
        match log {
            Some(log) => Ok(log),
            None => {
                let shown = self.shared.path.display().to_string();
                Err(Failure::new(Kind::DatabaseClosed, shown))
            }
        }
    }

    fn refresh(&self) -> Outcome<()> {
        let path = &self.shared.path;
        let lock = self.inner().lock.clone();
        let current = match lock {
            Some(lock) => lock.is_current()?,
            None => false,
        };
        if !current {
            let message = format!("The database was deleted or replaced: {}", path.display());
            return Err(Failure::new(Kind::DatabaseNotFound, message));
        }
        let root = Root::load(&path.join(ROOT))?;
        let (same, log) = {
            let inner = self.inner();
            (inner.loaded && inner.root == root, inner.log.clone())
        };
        let Some(log) = log.filter(|_| same) else {
            return self.load(root);
        };
        if log.grown()? {
            self.inner().loaded = false;
            self.catch_up(&log.replay()?)?;
            self.inner().loaded = true;
        }
        Ok(())
    }

    fn load(&self, root: Root) -> Outcome<()> {
        let path = &self.shared.path;
        self.inner().loaded = false;
        self.reset();
        sync_directory(path)?;
        let log = Arc::new(Log::open(&log_path(path, root.wal))?);
        let old = {
            let mut inner = self.inner();
            inner.root = root.clone();
            inner.trees = Trees::new();
            inner.states = Arc::default();
            inner.log.replace(log.clone())
        };
        if let Some(old) = old {
            old.close();
        }
        self.open_tables(&SYSTEM)?;
        sync_directory(path)?;
        self.catch_up(&log.replay()?)?;
        let known = {
            let inner = self.inner();
            root.segments.keys().all(|id| inner.trees.contains_key(id))
        };
        if !known {
            let message = "Files belong to an undefined table or index";
            return Err(Failure::new(Kind::CorruptionError, message));
        }
        for stale in self.stale_files()? {
            storage::remove(&stale)?;
        }
        self.remove_empty_directories()?;
        if self.stored_rows()?.values().all(Vec::is_empty) {
            let changes = self.changed(&Rows::new(), &dump(&self.world().catalog)?)?;
            self.stage(changes)?;
            self.inner().defined = true;
            self.commit()?;
        }
        self.inner().loaded = true;
        Ok(())
    }

    fn catch_up(&self, payloads: &[Vec<u8>]) -> Outcome<()> {
        let system = SYSTEM.tree_ids();
        for payload in payloads {
            self.replay(payload, &system)?;
        }
        self.adopt(self.load_catalog()?)?;
        let known = self.world().catalog.tree_ids();
        for payload in payloads {
            self.replay(payload, &known)?;
        }
        Ok(())
    }

    fn replay(&self, payload: &[u8], trees: &BTreeSet<u32>) -> Outcome<()> {
        self.inner().edition += 1;
        for (id, rows) in sections(payload)? {
            if trees.contains(&id)
                && let Some(tree) = self.tree(id)
            {
                tree.put(tree.unpack(rows)?);
            }
        }
        Ok(())
    }

    fn adopt(&self, catalog: Catalog) -> Outcome<()> {
        let (trees, system) = (catalog.tree_ids(), SYSTEM.tree_ids());
        let catalog = Arc::new(catalog);
        {
            let mut inner = self.inner();
            inner
                .trees
                .retain(|id, _| trees.contains(id) || system.contains(id));
            let kept = |id: &u32| catalog.tables.contains_key(id) || SYSTEM.tables.contains_key(id);
            Arc::make_mut(&mut inner.states).retain(|id, _| kept(id));
            inner.catalog = catalog.clone();
            inner.edition += 1;
        }
        self.open_tables(&catalog)
    }

    fn open_tables(&self, catalog: &Catalog) -> Outcome<()> {
        let (mut trees, root, mut states) = {
            let inner = self.inner();
            (
                inner.trees.clone(),
                inner.root.clone(),
                States::clone(&inner.states),
            )
        };
        for table in catalog.tables.values() {
            let schema = table.schema();
            let namespace = catalog.namespaces.get(&table.namespace);
            let directory = self.shared.path.join(namespace.map_or("", String::as_str));
            let key = schema.key_columns().into_iter().map(|c| c.stored());
            let mut wanted = vec![(table.id, key.collect())];
            for index in &table.indexes {
                wanted.push((index.id, super::index::tree_fields(index, schema)));
            }
            for (id, fields) in wanted {
                if let std::collections::btree_map::Entry::Vacant(place) = trees.entry(id) {
                    let files = root.segments.get(&id).map(Vec::as_slice);
                    let tree = Tree::open(id, fields, &directory, files.unwrap_or_default())?;
                    place.insert(Arc::new(tree));
                }
            }
            for segment in trees[&table.id].snapshot().segments() {
                if !(1..=schema.id).contains(&segment.version()) {
                    let shown = segment.path().display();
                    let message = format!("Unknown schema version: {shown}");
                    return Err(Failure::new(Kind::CorruptionError, message));
                }
            }
            let state = TableState::new(table, &trees, catalog)?;
            states.insert(table.id, Arc::new(state));
        }
        let mut inner = self.inner();
        (inner.trees, inner.states) = (trees, Arc::new(states));
        Ok(())
    }

    pub fn world(&self) -> World {
        let database = self.with_full_access();
        let inner = self.inner();
        World {
            database,
            catalog: inner.catalog.clone(),
            states: inner.states.clone(),
        }
    }

    pub fn trees(&self) -> Trees {
        self.inner().trees.clone()
    }

    fn tree(&self, id: u32) -> Option<Arc<Tree>> {
        self.inner().trees.get(&id).cloned()
    }

    pub fn load_catalog(&self) -> Outcome<Catalog> {
        load(&self.stored_rows()?)
    }

    fn stored_rows(&self) -> Outcome<Rows> {
        let world = self.world();
        let mut found = Rows::new();
        for id in SYSTEM.tables.keys() {
            let state = world.state(*id)?;
            let entries = state.tree.snapshot().scan(Range::default());
            let rows = entries.map(|entry| state.decode(&entry?));
            found.insert(*id, rows.collect::<Outcome<Vec<Record>>>()?);
        }
        Ok(found)
    }

    fn stale_files(&self) -> Outcome<Vec<PathBuf>> {
        let mut used: BTreeSet<PathBuf> = BTreeSet::new();
        {
            let inner = self.inner();
            for tree in inner.trees.values() {
                let snapshot = tree.snapshot();
                used.extend(snapshot.segments().iter().map(|s| s.path().to_path_buf()));
            }
            used.extend(inner.log.iter().map(|log| log.path().to_path_buf()));
        }
        let mut found = Vec::new();
        for path in listed(&self.shared.path)? {
            if has_extension(&path, "wal") {
                found.push(path);
            } else if path.is_dir() {
                let files = listed(&path)?.into_iter();
                found.extend(files.filter(|file| has_extension(file, "vst")));
            }
        }
        found.retain(|path| !used.contains(path));
        Ok(found)
    }

    fn remove_empty_directories(&self) -> Outcome<()> {
        for path in listed(&self.shared.path)? {
            if path.is_dir() {
                ignore_io(storage::remove_directory(&path))?;
            }
        }
        Ok(())
    }

    fn reload_on_error<R>(&self, action: impl FnOnce() -> Outcome<R>) -> Outcome<R> {
        action().inspect_err(|_| self.inner().loaded = false)
    }

    fn fail_on_error<R>(&self, action: impl FnOnce() -> Outcome<R>) -> Outcome<R> {
        action().inspect_err(|_| {
            let mut inner = self.inner();
            (inner.failed, inner.loaded) = (true, false);
        })
    }

    fn changed(&self, before: &Rows, after: &Rows) -> Outcome<Changes> {
        let world = self.world();
        let (mut rows, mut indexed) = (Changes::new(), Changes::new());
        for id in SYSTEM.tables.keys() {
            let state = world.state(*id)?;
            let entries = |rows: &Rows| -> Outcome<KeyMap<Entry>> {
                let rows = rows.get(id).into_iter().flatten();
                let entries = rows.map(|row| {
                    let entry = state.encode(&row.clone().into())?;
                    Ok((entry.key.clone(), entry))
                });
                entries
                    .collect::<Outcome<Vec<_>>>()
                    .map(|e| e.into_iter().collect())
            };
            let (old, new) = (entries(before)?, entries(after)?);
            let gone = old.keys().filter(|key| !new.contains(key)).cloned();
            let mut changes: Vec<_> = gone.map(deleted).collect();
            let made = new
                .iter()
                .filter(|(key, entry)| old.get(key) != Some(entry));
            changes.extend(made.map(|(_, entry)| entry.clone()));
            let given: Vec<_> = changes.iter().collect();
            let live = |table, key: &Key| world.live(table, key);
            let found = world.index_changes(state, &given, &live, &mut |_, e, _| Err(e))?;
            rows.push((*id, changes));
            indexed.extend(found);
        }
        rows.extend(indexed);
        Ok(rows)
    }

    pub(super) fn define(&self, catalog: Catalog, built: Option<Changes>) -> Outcome<()> {
        for table in catalog.tables.values() {
            catalog.computed(table)?;
        }
        catalog.check_access()?;
        let before = self.world().catalog;
        let changes = self.changed(&dump(&before)?, &dump(&catalog)?)?;
        let kept = catalog.tree_ids();
        let dropped: Vec<_> = before.tree_ids().difference(&kept).copied().collect();
        let builds = built
            .iter()
            .flatten()
            .any(|(_, entries)| !entries.is_empty());
        let needs_files = self.reload_on_error(|| {
            self.stage(changes)?;
            let trees = dropped.into_iter().filter_map(|id| self.tree(id));
            let trees: Vec<_> = trees.collect();
            let stored = |tree: &Arc<Tree>| !tree.snapshot().segments().is_empty();
            let needs_files = trees.iter().any(stored);
            self.adopt(catalog)?;
            if let Some(built) = built {
                self.stage(built)?;
            }
            Ok(needs_files)
        })?;
        let mut inner = self.inner();
        inner.defined = true;
        inner.needs_files |= needs_files || builds;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn apply<R>(
        &self,
        table: u32,
        entries: Vec<Entry>,
        last: &BTreeMap<u64, i128>,
        read: impl FnOnce() -> Outcome<R>,
        cascades: bool,
        moved: &KeyMap<Key>,
        rows: &KeyMap<Vec<usize>>,
        report: &mut Report,
        writing: Option<&Writing>,
    ) -> Outcome<R> {
        if entries.is_empty() {
            return read();
        }
        let keys: Vec<_> = keys_of(&entries).keys().cloned().collect();
        let mut plan = Plan::new(self.world(), report);
        (plan.writing, plan.moved) = (writing, moved);
        plan.put(table, entries);
        for (key, causes) in rows.iter() {
            plan.caused(table, key, causes);
        }
        if cascades {
            plan.cascade(table, keys)?;
        }
        plan.check()?;
        plan.check_access()?;
        let events = plan.events()?;
        plan.change_grants(table)?;
        self.undo_on_error(|| {
            self.write_numbered(table, last, &mut plan)?;
            let made = read()?;
            if !events.is_empty() {
                self.fire_after(&events, &plan)?;
            }
            Ok(made)
        })
    }

    fn fire_after(&self, events: &[Fired], plan: &Plan) -> Outcome<()> {
        let limit = self.execution().limits.depth;
        if self.inner().firing >= limit {
            let name = self.world().state(events[0].table)?.full_name.clone();
            return Err(Failure::new(
                Kind::TriggerTooDeep,
                format!("{name}: triggers are nested more than {limit} deep"),
            ));
        }
        self.inner().firing += 1;
        let done = self.fire_each(events, plan);
        self.inner().firing -= 1;
        done
    }

    fn fire_each(&self, events: &[Fired], plan: &Plan) -> Outcome<()> {
        for fired in events {
            let world = self.world();
            let mut inserts = Vec::new();
            for insert in &fired.trigger.inserts {
                let target = world.catalog.target(world.catalog.table(insert.table)?);
                inserts.push(Inserting::new(&target, &insert.fields));
            }
            let state = world.state(fired.table)?;
            let host = Arc::new(Nested::new(&self.with_full_access()));
            let (trigger, changes) = (&fired.trigger, &fired.changes);
            let host = Some((host as Arc<_>, inserts));
            if let Err(e) = run_trigger(&world, state, trigger, fired.event, changes, host) {
                let records = changes
                    .iter()
                    .filter_map(|(old, new)| new.as_ref().or(old.as_ref()));
                let keys = records.map(|record| state.row_key(record));
                plan.rejected(fired.table, &keys.collect::<crate::Result<Vec<_>>>()?, e)?;
            }
        }
        plan.check_report(true)
    }

    fn stage_numbers(&self) -> Outcome<()> {
        let generated = std::mem::take(&mut self.inner().generated);
        for ((table, id), value) in generated {
            let world = self.world();
            if world.catalog.last_values.contains_key(&(table, id)) {
                let mut report = Report::Strict;
                let mut plan = Plan::new(world, &mut report);
                let last = BTreeMap::from([(id, i128::from(value))]);
                self.write_numbered(table, &last, &mut plan)?;
            }
        }
        Ok(())
    }

    fn write_numbered(
        &self,
        table: u32,
        last: &BTreeMap<u64, i128>,
        plan: &mut Plan,
    ) -> Outcome<()> {
        let world = self.world();
        let state = world.state(table)?;
        reached(Step::Write {
            table: &state.full_name,
        })?;
        let mut catalog = Catalog::clone(&world.catalog);
        let sequences = world.state(*SEQUENCES)?;
        let mut moved = Vec::new();
        for (id, value) in last {
            let known = catalog.last_values.entry((table, *id)).or_insert(0);
            if let Ok(value) = u64::try_from(*value)
                && value > *known
            {
                *known = value;
                let row = sequence_row(table, *id, value);
                moved.push(sequences.encode(&row.into())?);
            }
        }
        if !moved.is_empty() {
            plan.put(*SEQUENCES, moved);
        }
        let mut changes = plan.rows();
        changes.extend(plan.index_changes()?);
        plan.check_report(false)?;
        self.reload_on_error(|| {
            self.stage(changes)?;
            self.inner().catalog = Arc::new(catalog);
            Ok(())
        })
    }

    fn stage(&self, changes: Changes) -> Outcome<()> {
        let empty = self.inner().pending.is_empty();
        if empty && self.log()?.end() >= self.shared.options.flush_bytes {
            self.checkpoint()?;
        }
        for (id, section) in changes {
            self.put(id, &section)?;
            if !section.is_empty() {
                self.inner().pending.push((id, section));
            }
        }
        Ok(())
    }

    fn put(&self, id: u32, section: &[Entry]) -> Outcome<()> {
        reached(Step::Put)?;
        self.inner().edition += 1;
        match self.tree(id) {
            Some(tree) => tree.put(section.iter().cloned()),
            None => return wrong("A table has no files"),
        }
        Ok(())
    }

    fn append(&self, sync: bool) -> Outcome<()> {
        let (payload, log) = {
            let (mut payload, inner) = (Vec::new(), self.inner());
            for (id, section) in &inner.pending {
                if let Some(tree) = inner.trees.get(id) {
                    payload.extend(tree.pack(section)?);
                }
            }
            (payload, inner.log.clone())
        };
        let Some(log) = log else {
            return self.check(false);
        };
        self.fail_on_error(|| Ok(log.append(&payload, sync)?))
    }

    pub fn flush(&self) -> Outcome<()> {
        self.exclusive(|| {
            self.check(true)?;
            if self.inner().transaction {
                return wrong("A transaction cannot flush the database");
            }
            self.checkpoint()
        })
    }

    fn checkpoint(&self) -> Outcome<()> {
        let (path, settings) = (&self.shared.path, settings());
        let (trees, states, root) = {
            let inner = self.inner();
            (
                inner.trees.clone(),
                inner.states.clone(),
                inner.root.clone(),
            )
        };
        let mut next_file = root.next_file_id;
        let mut flushed: Vec<(Arc<Tree>, Vec<Arc<Segment>>)> = Vec::new();
        let mut directories: BTreeSet<PathBuf> = BTreeSet::new();
        for (id, tree) in &trees {
            let snapshot = tree.snapshot();
            let mut segments = snapshot.segments().to_vec();
            if snapshot.changes() == 0 {
                flushed.push((tree.clone(), segments));
                continue;
            }
            let compact = segments.is_empty() || segments.len() >= settings.max_segments;
            let state = states.get(id);
            let version = state.map_or(PRESENT, |state| state.schema().id);
            let file = tree.file(next_file);
            storage::create_directory(tree.directory())?;
            let fields = tree.fields().to_vec();
            let mut writer = Writer::create(&file, fields.clone(), version, settings.block_bytes)?;
            let entries = if compact {
                snapshot.scan(Range::default())
            } else {
                snapshot.changed()
            };
            for entry in entries {
                let entry = entry?;
                writer.push(match state {
                    Some(state) => state.upgrade(entry)?,
                    None => entry,
                })?;
            }
            if compact {
                segments.clear();
            }
            if writer.finish()? > 0 {
                segments.push(Arc::new(Segment::open(&file, fields)?));
                directories.insert(tree.directory().into());
                next_file += 1;
            } else {
                storage::remove(&file)?;
            }
            flushed.push((tree.clone(), segments));
        }
        let log = Arc::new(Log::open(&log_path(path, next_file))?);
        let kept = flushed.iter().filter(|(_, segments)| !segments.is_empty());
        let files = kept.map(|(tree, segments)| (tree.id(), file_ids(segments)));
        let root = Root::new(next_file, next_file + 1, files.collect());
        let old = self.log()?;
        self.fail_on_error(|| {
            old.sync()?;
            for directory in &directories {
                sync_directory(directory)?;
            }
            Ok(root.save(&path.join(ROOT))?)
        })?;
        {
            let mut inner = self.inner();
            (inner.log, inner.root) = (Some(log), root);
        }
        for (tree, segments) in flushed {
            tree.flushed(segments);
        }
        old.close();
        let Ok(stale) = self.stale_files() else {
            return Ok(());
        };
        for path in stale {
            ignore_io(storage::remove(&path))?;
        }
        match self.remove_empty_directories() {
            Err(e) if !e.is_exception() => Err(e),
            _ => Ok(()),
        }
    }

    pub fn is_broken(&self) -> bool {
        let inner = self.inner();
        inner.failed || !inner.loaded
    }

    pub fn log_path(&self) -> Outcome<PathBuf> {
        let _held = self.held()?;
        Ok(self.log()?.path().into())
    }

    pub fn root(&self) -> Outcome<Root> {
        let _held = self.held()?;
        Ok(self.inner().root.clone())
    }

    pub fn entries_of(&self, tree: u32) -> Outcome<Vec<Entry>> {
        let _held = self.held()?;
        let Some(tree) = self.tree(tree) else {
            return wrong("No such files");
        };
        let found = tree.snapshot().scan(Range::default());
        let found = found.filter(|e| e.as_ref().map_or(true, |e| e.version != DELETED));
        Ok(found.collect::<storage::Result<_>>()?)
    }
}

fn log_path(path: &Path, id: u64) -> PathBuf {
    path.join(format!("{id:08}.wal"))
}

fn create_directory(path: &Path) -> Outcome<()> {
    let shown = |e| Failure::Io(e, Some(path.into()));
    let path = std::path::absolute(path).map_err(shown)?;
    let missing = path.ancestors().take_while(|p| !p.exists()).count();
    let existing = path.ancestors().nth(missing).unwrap_or(Path::new("/"));
    let existing = existing.canonicalize().map_err(shown)?;
    let parent = existing.parent().unwrap_or(&existing);
    if rustix::fs::access(parent, rustix::fs::Access::WRITE_OK).is_ok() {
        sync_directory(parent)?;
    }
    let mut directory = existing.clone();
    let names: Vec<_> = path.components().collect();
    for name in &names[names.len() - missing..] {
        let above = directory.clone();
        directory.push(name);
        storage::create_directory(&directory)?;
        sync_directory(&above)?;
    }
    Ok(())
}
