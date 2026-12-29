//! One OS account and one writer per state directory. The operation journal
//! never contains user instructions, action arguments or image data.
use super::{control::Snapshot, id};
use crate::archive::disk;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, Weak},
    time::{SystemTime, UNIX_EPOCH},
};

pub(super) fn digest(input: &str) -> String {
    hex::encode(Sha256::digest(input.as_bytes()))
}
pub(super) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Pending,
    Unknown,
    Confirmed,
    NotApplied,
    NotExecuted,
}

impl Outcome {
    pub(super) fn unresolved(self) -> bool {
        matches!(self, Self::Pending | Self::Unknown)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Operation {
    pub operation_id: String,
    pub device: String,
    pub object: String,
    #[serde(default)]
    pub semantic: bool,
    #[serde(default)]
    pub intent: String,
    /// Narrow, locally classified scope. Missing/legacy data is unbounded.
    #[serde(default)]
    pub message_only: bool,
    #[serde(default)]
    pub application: Option<String>,
    pub at_ms: u64,
    pub generation: String,
    pub baseline: u64,
    pub submitted: usize,
    pub executed: usize,
    pub state: Outcome,
    pub business: bool,
    pub confirmations: Vec<(String, u64, Outcome)>,
    pub observations: Vec<(String, Outcome)>,
}

impl Operation {
    pub(super) fn blocks(&self, app: Option<&String>) -> bool {
        self.state.unresolved()
            && (app.is_none() || self.application.is_none() || self.application.as_ref() == app)
    }
    pub(super) fn evidence(&mut self, reference: String, conclusion: Outcome) {
        if !self.observations.iter().any(|(r, _)| r == &reference) {
            self.observations.push((reference, conclusion));
            self.reconcile();
        }
    }
    fn reconcile(&mut self) {
        let mut facts = self
            .observations
            .iter()
            .map(|(_, o)| *o)
            .chain(self.confirmations.iter().map(|(_, _, o)| *o));
        if let Some(first) = facts.next() {
            self.state = if facts.all(|o| o == first) {
                first
            } else {
                Outcome::Unknown
            };
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Journal {
    operations: BTreeMap<String, Operation>,
    #[serde(default)]
    disable_recovery: bool,
    #[serde(default)]
    pub preference: super::access::Preference,
}

#[derive(Default)]
struct Data {
    journal: Journal,
    versions: HashMap<String, u64>,
    available: BTreeMap<String, Snapshot>,
}

pub(super) struct Store {
    root: PathBuf,
    lease: Option<File>,
    data: Mutex<Data>,
}

fn private_root(root: &Path) -> io::Result<()> {
    if let Err(e) = disk::private_dir(root)
        && e.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(e);
    }
    let metadata = root.symlink_metadata()?;
    if !metadata.is_dir() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.uid() != rustix::process::geteuid().as_raw() || metadata.mode() & 0o077 != 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    Ok(())
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn desktop_identity(home: &Path) -> io::Result<String> {
    let root = home.join(".omni-cua-device");
    private_root(&root)?;
    let path = root.join("identity");
    let mut file = match disk::options().create_new(true).write(true).open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let s = std::io::read_to_string(disk::reader(&path)?)?;
            return if s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
                Ok(s)
            } else {
                Err(io::ErrorKind::InvalidData.into())
            };
        }
        Err(e) => return Err(e),
    };
    let mut random = [0u8; 32];
    getrandom::getrandom(&mut random)
        .map_err(|_| io::Error::other("device identity unavailable"))?;
    let token = hex::encode(random);
    file.write_all(token.as_bytes())?;
    file.sync_all()?;
    Ok(token)
}

fn write(root: &Path, name: &str, value: &impl Serialize) -> io::Result<()> {
    let tmp = root.join(format!(".{}.tmp", id()));
    let mut f = disk::options().create_new(true).write(true).open(&tmp)?;
    let result = (|| {
        serde_json::to_writer(&f, value)?;
        f.flush()?;
        f.sync_all()?;
        fs::rename(&tmp, root.join(name))?;
        #[cfg(unix)]
        File::open(root)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

const UNAVAILABLE: &str = "runtime journal unavailable";
type Stores = Mutex<HashMap<PathBuf, Weak<Store>>>;

impl Store {
    // Failure to obtain the writer lease must never lead to a second
    // writer, a fabricated empty journal, or silent recreation of lost data.
    pub fn for_session(root: &Path) -> Arc<Self> {
        Self::open(root).unwrap_or_else(|_| {
            Arc::new(Self {
                root: root.to_owned(),
                lease: None,
                data: Mutex::default(),
            })
        })
    }
    pub fn writable(&self) -> bool {
        self.lease.is_some()
    }

    pub fn open(root: &Path) -> Result<Arc<Self>, &'static str> {
        static STORES: OnceLock<Stores> = OnceLock::new();
        let mut stores = STORES
            .get_or_init(Default::default)
            .lock()
            .map_err(|_| UNAVAILABLE)?;
        if let Some(store) = stores.get(root).and_then(Weak::upgrade) {
            return Ok(store);
        }
        let store = Arc::new(Self::load(root).map_err(|_| UNAVAILABLE)?);
        stores.insert(root.into(), Arc::downgrade(&store));
        Ok(store)
    }
    fn load(root: &Path) -> io::Result<Self> {
        private_root(root)?;
        let path = root.join("operations.json");
        let lock = root.join(".lock");
        let existing = lock.try_exists()?;
        let lease = disk::lock(&lock, false, true)?;
        let mut data = Data::default();
        if existing || path.try_exists()? {
            data.journal = serde_json::from_reader(disk::reader(&path)?)?;
            for op in data.journal.operations.values_mut() {
                if op.state == Outcome::Pending {
                    op.state = Outcome::Unknown;
                }
            }
        }
        write(root, "operations.json", &data.journal)?;
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("crash-") && !data.journal.disable_recovery {
                let snapshot: Snapshot = serde_json::from_reader(disk::reader(&entry.path())?)?;
                if name == format!("crash-{}", snapshot.run_id) {
                    data.available.insert(snapshot.run_id.clone(), snapshot);
                }
            } else if name.starts_with("active-")
                || name.starts_with("crash-")
                || name.ends_with(".tmp")
            {
                // An abandoned file alone proves neither a crash nor non-execution.
                fs::remove_file(entry.path())?;
            }
        }
        Ok(Self {
            root: root.into(),
            lease: Some(lease),
            data: Mutex::new(data),
        })
    }

    pub fn save(&self, s: &Snapshot, active: bool) -> Result<(), &'static str> {
        let mut data = self.data.lock().map_err(|_| UNAVAILABLE)?;
        if data
            .versions
            .get(&s.run_id)
            .is_some_and(|v| *v >= s.version)
        {
            return Ok(());
        }
        let name = format!("active-{}", s.run_id);
        if active && !data.journal.disable_recovery {
            write(&self.root, &name, s).map_err(|_| UNAVAILABLE)?;
        } else {
            remove(&self.root.join(name))?;
        }
        data.versions.insert(s.run_id.clone(), s.version);
        Ok(())
    }
    pub fn crash(&self, run: &str) -> Result<(), &'static str> {
        if !self.writable() {
            return Err(UNAVAILABLE);
        }
        let mut data = self.data.lock().map_err(|_| UNAVAILABLE)?;
        if data.journal.disable_recovery {
            return Ok(());
        }
        data.versions.insert(run.into(), u64::MAX);
        let source = self.root.join(format!("active-{run}"));
        let s: Snapshot = serde_json::from_reader(disk::reader(&source).map_err(|_| UNAVAILABLE)?)
            .map_err(|_| UNAVAILABLE)?;
        fs::rename(source, self.root.join(format!("crash-{run}"))).map_err(|_| UNAVAILABLE)?;
        data.available.insert(run.into(), s);
        Ok(())
    }
    pub fn recoveries(&self, device: &str) -> Result<Vec<Snapshot>, &'static str> {
        if !self.writable() {
            return Err(UNAVAILABLE);
        }
        let data = self.data.lock().map_err(|_| UNAVAILABLE)?;
        Ok(data
            .available
            .values()
            .filter(|s| s.device == device)
            .cloned()
            .collect())
    }
    fn clear_snapshots(&self, data: &mut Data) -> Result<(), &'static str> {
        for key in data.available.keys() {
            remove(&self.root.join(format!("crash-{key}")))?;
        }
        data.available.clear();
        for key in data.versions.keys() {
            remove(&self.root.join(format!("active-{key}")))?;
        }
        Ok(())
    }
    pub fn take(
        &self,
        device: &str,
        run: &str,
        version: u64,
        disable: bool,
    ) -> Result<Snapshot, &'static str> {
        if !self.writable() {
            return Err(UNAVAILABLE);
        }
        let mut data = self.data.lock().map_err(|_| UNAVAILABLE)?;
        let mut s = data
            .available
            .get(run)
            .filter(|s| s.device == device && s.version == version)
            .ok_or("invalid recovery")?
            .clone();
        if disable {
            data.journal.disable_recovery = true;
            write(&self.root, "operations.json", &data.journal).map_err(|_| UNAVAILABLE)?;
            self.clear_snapshots(&mut data)?;
        } else {
            remove(&self.root.join(format!("crash-{run}")))?;
            data.available.remove(run);
        }
        s.run_id = id();
        s.task.initiated = false;
        Ok(s)
    }
    pub fn preferences(
        &self,
        changes: Option<(bool, super::access::Preference)>,
    ) -> Result<(bool, super::access::Preference), &'static str> {
        if !self.writable() {
            return Err(UNAVAILABLE);
        }
        let mut data = self.data.lock().map_err(|_| UNAVAILABLE)?;
        if let Some((enabled, policy)) = changes {
            data.journal.disable_recovery = !enabled;
            data.journal.preference = policy;
            write(&self.root, "operations.json", &data.journal).map_err(|_| UNAVAILABLE)?;
            if !enabled {
                self.clear_snapshots(&mut data)?;
            }
        }
        Ok((!data.journal.disable_recovery, data.journal.preference))
    }
    pub fn operations(&self, device: &str) -> Result<Vec<Operation>, &'static str> {
        if !self.writable() {
            return Err(UNAVAILABLE);
        }
        Ok(self
            .data
            .lock()
            .map_err(|_| UNAVAILABLE)?
            .journal
            .operations
            .values()
            .filter(|op| op.device == device)
            .cloned()
            .collect())
    }
    pub fn register(&self, operation: Operation) -> Result<(), &'static str> {
        if !self.writable() {
            return Err(UNAVAILABLE);
        }
        let mut data = self.data.lock().map_err(|_| UNAVAILABLE)?;
        if data.journal.operations.values().any(|o| {
            let same_target = o.business && o.object == operation.object;
            o.operation_id == operation.operation_id
                || o.device == operation.device
                    && (same_target && (o.state.unresolved() || o.state == Outcome::Confirmed)
                        || o.blocks(operation.application.as_ref())
                            && (!operation.business || !o.business))
        }) {
            return Err("operation conflicts with previous submission");
        }
        let key = operation.operation_id.clone();
        data.journal.operations.insert(key.clone(), operation);
        if write(&self.root, "operations.json", &data.journal).is_err() {
            data.journal.operations.remove(&key);
            return Err(UNAVAILABLE);
        }
        Ok(())
    }
    pub fn update(
        &self,
        device: &str,
        id: &str,
        edit: impl FnOnce(&mut Operation) -> Result<(), &'static str>,
    ) -> Result<Operation, &'static str> {
        if !self.writable() {
            return Err(UNAVAILABLE);
        }
        let mut data = self.data.lock().map_err(|_| UNAVAILABLE)?;
        let slot = data
            .journal
            .operations
            .get_mut(id)
            .filter(|o| o.device == device)
            .ok_or("unknown operation")?;
        let old = slot.clone();
        let mut next = old.clone();
        edit(&mut next)?;
        *slot = next.clone();
        if write(&self.root, "operations.json", &data.journal).is_err() {
            data.journal.operations.insert(id.to_string(), old);
            return Err(UNAVAILABLE);
        }
        Ok(next)
    }
    pub fn confirm(
        &self,
        device: &str,
        id: &str,
        result: Outcome,
    ) -> Result<Operation, &'static str> {
        self.update(device, id, |o| {
            if !matches!(
                result,
                Outcome::Confirmed | Outcome::NotApplied | Outcome::Unknown
            ) {
                return Err("invalid confirmation");
            }
            if o.confirmations.iter().any(|(_, _, r)| *r == result) {
                return Ok(());
            }
            if o.state != Outcome::Unknown {
                return Err("operation not awaiting confirmation");
            }
            if result != Outcome::Unknown {
                o.confirmations.push((owner(), now(), result));
                o.reconcile();
            }
            Ok(())
        })
    }
}

fn owner() -> String {
    #[cfg(unix)]
    {
        rustix::process::geteuid().as_raw().to_string()
    }
    #[cfg(not(unix))]
    {
        digest(&std::env::var("USERPROFILE").unwrap_or_default())
    }
}

fn remove(path: &Path) -> Result<(), &'static str> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(UNAVAILABLE),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn desktop_identity_persists_across_reopens_and_rejects_corrupt_state() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let id = desktop_identity(a.path()).unwrap();
        assert_eq!(desktop_identity(a.path()).unwrap(), id);
        assert_ne!(desktop_identity(b.path()).unwrap(), id);
        fs::write(a.path().join(".omni-cua-device/identity"), "").unwrap();
        assert!(desktop_identity(a.path()).is_err());
    }
}
