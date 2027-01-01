use std::cell::RefCell;
use std::sync::{Arc, OnceLock};

use super::database::Database;
use crate::catalog::check_name;
use crate::errors::{Failure, Outcome};
use crate::trigger::{
    Argument, Budget, CLOCK, CLOCK_NAME, Caller, HostError, Hosted, ServiceDef, ServiceFunction,
};
use crate::value::Value;
use crate::{Result, invalid};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Limits {
    pub memory_bytes: usize,
    pub fuel: u64,
    pub fuel_per_row: u64,
    pub depth: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            memory_bytes: 256 * 1024 * 1024,
            fuel: 100_000_000,
            fuel_per_row: 100_000,
            depth: 16,
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct GivenLimits {
    pub memory_bytes: Option<usize>,
    pub fuel: Option<u64>,
    pub fuel_per_row: Option<u64>,
    pub depth: Option<usize>,
}

impl Limits {
    pub fn changed(self, given: GivenLimits) -> Self {
        Limits {
            memory_bytes: given.memory_bytes.unwrap_or(self.memory_bytes),
            fuel: given.fuel.unwrap_or(self.fuel),
            fuel_per_row: given.fuel_per_row.unwrap_or(self.fuel_per_row),
            depth: given.depth.unwrap_or(self.depth),
        }
    }
}

#[derive(Clone)]
pub struct Execution {
    pub limits: Limits,
    pub budget: Arc<Budget>,
}

impl Execution {
    pub fn new(limits: Limits) -> Self {
        Execution {
            limits,
            budget: Arc::new(Budget::new(limits.fuel, limits.memory_bytes)),
        }
    }
}

thread_local! {
    static LIMITED: RefCell<Vec<(usize, Limits)>> = const { RefCell::new(Vec::new()) };
}

impl Database {
    pub fn current_limits(&self) -> Limits {
        let id = self.id();
        LIMITED.with_borrow(|known| {
            let found = known.iter().rfind(|(database, _)| *database == id);
            found.map_or(self.default_limits(), |(_, limits)| *limits)
        })
    }

    pub fn push_limits(&self, given: GivenLimits) {
        let limits = self.current_limits().changed(given);
        LIMITED.with_borrow_mut(|known| known.push((self.id(), limits)));
    }

    pub fn pop_limits(&self) {
        let id = self.id();
        LIMITED.with_borrow_mut(|known| {
            if let Some(at) = known.iter().rposition(|(database, _)| *database == id) {
                known.remove(at);
            }
        });
    }
}

pub type Clock = Arc<dyn Fn() -> Outcome<i64> + Send + Sync>;

pub fn check_services(services: &[Arc<ServiceDef>]) -> Result<()> {
    for (at, service) in services.iter().enumerate() {
        let name = &service.name;
        check_name("service", name)?;
        if service.interface() == CLOCK.interface() {
            return invalid(format!("{name} is built in: use the clock option instead"));
        }
        let mut others = services[..at].iter();
        if let Some(other) = others.find(|other| other.interface() == service.interface()) {
            return invalid(format!(
                "{} and {name} have the same name in WIT: {}",
                other.name,
                service.interface()
            ));
        }
    }
    Ok(())
}

pub struct Serving {
    database: Database,
    started: OnceLock<i64>,
}

impl Serving {
    pub fn new(database: &Database) -> Self {
        Serving {
            database: database.clone(),
            started: OnceLock::new(),
        }
    }

    fn now(&self) -> Outcome<i64> {
        if let Some(now) = self.started.get() {
            return Ok(*now);
        }
        let now = self.database.now()?;
        Ok(*self.started.get_or_init(|| now))
    }
}

pub(super) fn refused(e: Failure) -> HostError {
    if e.is_exception() {
        HostError::Statement(e.to_string())
    } else {
        HostError::Stopped(e)
    }
}

impl Caller for Serving {
    fn call(
        &self,
        service: &ServiceDef,
        function: &ServiceFunction,
        given: Vec<Argument>,
    ) -> Hosted<Option<Argument>> {
        if function.after_commit {
            let now = self.now().map_err(refused)?;
            let queued = self.database.queue_callout(service, function, &given, now);
            return queued.map(|()| None).map_err(HostError::Stopped);
        }
        match &service.service {
            Some(object) => self
                .database
                .outside(|| object.call(function, given))
                .map_err(HostError::Stopped)?,
            None if service.name == CLOCK_NAME => {
                let now = self.now().map_err(refused)?;
                Ok(Some(Argument::One(Value::Timestamp(now))))
            }
            None => Ok(None),
        }
    }
}
