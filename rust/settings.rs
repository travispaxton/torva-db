use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError, RwLock};

use crate::errors::Outcome;
use crate::text::UNICODE;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Step<'a> {
    Put,
    Write {
        table: &'a str,
    },
    Run {
        table: &'a str,
        event: &'a str,
        changes: usize,
    },
    Statement,
    Index,
    Entry,
    Fetch,
    Reference,
    Compute,
}

pub trait Probe: Send + Sync {
    fn reached(&self, step: Step) -> Outcome<()>;
}

#[derive(Clone)]
pub struct Settings {
    pub block_bytes: usize,
    pub max_segments: usize,
    pub unicode: String,
    pub probe: Option<Arc<dyn Probe>>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            block_bytes: 16 * 1024,
            max_segments: 8,
            unicode: UNICODE.into(),
            probe: None,
        }
    }
}

impl Settings {
    pub fn tokenizer(&self) -> String {
        format!("words-1/unicode-{}", self.unicode)
    }
}

static PROBED: AtomicBool = AtomicBool::new(false);
static SETTINGS: RwLock<Option<Arc<Settings>>> = RwLock::new(None);

pub fn set_settings(settings: Option<Settings>) {
    let mut current = SETTINGS.write().unwrap_or_else(PoisonError::into_inner);
    let probed = settings.as_ref().is_some_and(|s| s.probe.is_some());
    PROBED.store(probed, Ordering::Release);
    *current = settings.map(Arc::new);
}

pub fn settings() -> Arc<Settings> {
    let found = SETTINGS.read().unwrap_or_else(PoisonError::into_inner);
    found.clone().unwrap_or_default()
}

pub fn reached(step: Step) -> Outcome<()> {
    if !PROBED.load(Ordering::Acquire) {
        return Ok(());
    }
    match &settings().probe {
        Some(probe) => probe.reached(step),
        None => Ok(()),
    }
}

type Interrupt = fn() -> Outcome<()>;

static INTERRUPT: RwLock<Option<Interrupt>> = RwLock::new(None);

pub fn set_interrupt(check: Interrupt) {
    *INTERRUPT.write().unwrap_or_else(PoisonError::into_inner) = Some(check);
}

pub fn interrupted() -> Outcome<()> {
    let check = *INTERRUPT.read().unwrap_or_else(PoisonError::into_inner);
    check.map_or(Ok(()), |check| check())
}
