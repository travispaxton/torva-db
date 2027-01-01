use super::access::{int, number, text};
use super::database::Database;
use super::hosting::refused;
use super::lock::{CALLOUTS_LOCK, FileLock, wrong};
use super::scan::Request;
use super::table::Table;
use crate::errors::{Failure, Kind, Outcome};
use crate::sql::expression::Datum;
use crate::system::CALLOUTS;
use crate::trigger::{Argument, HostError, Hosted, ServiceDef, ServiceFunction};
use crate::value::Value;

pub struct Delivered {
    pub id: i64,
    pub service: String,
    pub function: String,
    pub error: Option<String>,
}

struct Callout {
    id: i64,
    service: String,
    function: String,
    arguments: String,
    attempts: i64,
}

struct Line(FileLock);

impl Drop for Line {
    fn drop(&mut self) {
        let _ = self.0.free();
    }
}

fn string(text: &str) -> Datum {
    Value::String(text.to_string().into())
}

impl Database {
    pub(super) fn queue_callout(
        &self,
        service: &ServiceDef,
        function: &ServiceFunction,
        given: &[Argument],
        now: i64,
    ) -> Outcome<()> {
        let values = vec![
            None,
            Some(string(&service.name)),
            Some(string(&function.name)),
            Some(string(&function.saved(given))),
            Some(Value::Timestamp(now)),
            Some(int(0)),
            None,
        ];
        self.undo_on_error(|| self.add_row(*CALLOUTS, values))?;
        Ok(())
    }

    fn waiting(&self) -> Outcome<Vec<i64>> {
        self.managed(|| {
            let request = Request {
                columns: vec!["id".into()],
                ..Request::default()
            };
            let rows = Table::owned(self, *CALLOUTS).scan(request)?;
            rows.map(|row| Ok(number(&row?[0]))).collect()
        })
    }

    fn callout(&self, id: i64) -> Outcome<Option<Callout>> {
        self.managed(|| {
            let state = Table::owned(self, *CALLOUTS).state()?;
            let Some(entry) = state.find(&state.key_of(&[int(id)])?)? else {
                return Ok(None);
            };
            let row = state.decode(&entry)?;
            Ok(Some(Callout {
                id,
                service: text(&row[1]),
                function: text(&row[2]),
                arguments: text(&row[3]),
                attempts: number(&row[5]),
            }))
        })
    }

    fn deliver(&self, callout: &Callout) -> Hosted<()> {
        let (name, called) = (&callout.service, &callout.function);
        let missing = |what: String| Err(HostError::Statement(what));
        let services = self.services();
        let found = services.iter().find(|s| s.name == *name);
        let Some((service, object)) = found.and_then(|s| Some((s, s.service.as_ref()?))) else {
            return missing(format!(
                "The database was opened without the service {name}"
            ));
        };
        let Some(function) = service.function(called).filter(|f| f.after_commit) else {
            return missing(format!("{name} has no {called} that runs after the commit"));
        };
        let given = function.restored(&callout.arguments);
        let given = given.map_err(|e| refused(e.into()))?;
        object.call(function, given).map(|_| ())
    }

    pub fn run_callouts(&self) -> Outcome<Vec<Delivered>> {
        {
            let _held = self.held()?;
            self.check(false)?;
            if self.is_busy() {
                return wrong("Callouts cannot run inside a transaction");
            }
        }
        self.managed(|| Ok(()))?;
        let line = Line(FileLock::acquire(self.path(), CALLOUTS_LOCK)?);
        line.0.hold()?;
        let mut delivered = Vec::new();
        for id in self.waiting()? {
            let Some(callout) = self.callout(id)? else {
                continue;
            };
            let error = match self.deliver(&callout) {
                Ok(()) => None,
                Err(HostError::Statement(message)) => Some(message),
                Err(HostError::Stopped(e)) => return Err(e),
            };
            self.managed(|| match &error {
                None => self.remove_row(*CALLOUTS, id).map(|_| ()),
                Some(message) => {
                    let mut values = vec![None; 7];
                    values[5] = Some(int(callout.attempts + 1));
                    values[6] = Some(string(message));
                    self.change_row(*CALLOUTS, id, values)
                }
            })?;
            delivered.push(Delivered {
                id: callout.id,
                service: callout.service,
                function: callout.function,
                error,
            });
        }
        Ok(delivered)
    }

    pub fn drop_callout(&self, id: i64) -> Outcome<()> {
        self.managed(|| match self.remove_row(*CALLOUTS, id)? {
            0 => Err(Failure::new(Kind::CalloutNotFound, id.to_string())),
            _ => Ok(()),
        })
    }
}
