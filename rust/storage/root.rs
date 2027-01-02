use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::ser::{PrettyFormatter, Serializer};

use super::disk::{Access, disk, sync_directory, write_all};
use super::{Error, Result, corrupt};

pub const FORMAT: u32 = 1;

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Root {
    format: u32,
    pub wal: u64,
    pub next_file_id: u64,
    pub segments: BTreeMap<u32, Vec<u64>>,
}

#[derive(Deserialize)]
struct Format {
    format: serde_json::Value,
}

impl Root {
    pub fn new(wal: u64, next_file_id: u64, segments: BTreeMap<u32, Vec<u64>>) -> Self {
        Root {
            format: FORMAT,
            wal,
            next_file_id,
            segments,
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let mut data = Vec::new();
        let layout = PrettyFormatter::with_indent(b" ");
        let written = self.serialize(&mut Serializer::with_formatter(&mut data, layout));
        written.map_err(|e| Error::Stopped(e.into()))?;
        let (disk, temporary) = (disk(), path.with_extension("tmp"));
        let directory = path.parent().unwrap_or(Path::new("."));
        let file = disk.open(&temporary, Access::Replace)?;
        write_all(&file, &data, 0)?;
        disk.sync(&file)?;
        drop(file);
        sync_directory(directory)?;
        disk.rename(&temporary, path)
            .and_then(|()| sync_directory(directory))
            .map_err(|e| e.unsure("The change may or may not be saved"))
    }

    pub fn load(path: &Path) -> Result<Self> {
        let data = std::fs::read(path).map_err(Error::at(path))?;
        let invalid = |_| Error::Corrupt(format!("Invalid root file: {}", path.display()));
        let Format { format } = serde_json::from_slice(&data).map_err(invalid)?;
        if format != FORMAT {
            return corrupt(format!("Unsupported format: {format}"));
        }
        serde_json::from_slice(&data).map_err(invalid)
    }
}
