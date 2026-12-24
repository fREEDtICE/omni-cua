use super::{Job, MIB, Policy, Read, disk};
use omni_cua_model::{ModelImage, ModelMessage};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File},
    io::{self, Read as _, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::mpsc,
    time::{Duration, Instant},
};

struct Picture {
    mime: String,
    bytes: u64,
    caption: String,
}

struct Session {
    path: PathBuf,
    lease: File,
    idle: Option<Instant>,
    pictures: BTreeMap<u64, Picture>,
    used: u64,
    protected_from: Option<u64>,
}

impl Session {
    fn read(&self, op: Read) -> io::Result<ModelMessage> {
        let (content, image) = match op {
            Read::History | Read::Earlier(_) => {
                let mut f = disk::reader(&self.path.join("history.jsonl"))?;
                let len = f.metadata()?.len();
                let end = match op {
                    Read::Earlier(cursor) if cursor <= len => cursor,
                    Read::Earlier(_) => return Err(io::ErrorKind::InvalidInput.into()),
                    _ => len,
                };
                let start = end.saturating_sub(8192);
                f.seek(SeekFrom::Start(start))?;
                let mut page = String::new();
                f.take(end - start).read_to_string(&mut page)?;
                let skip = if start == 0 {
                    0
                } else {
                    page.find('\n').map_or(page.len(), |i| i + 1)
                };
                let mut out = String::from("History (recall by id)");
                if start > 0 && skip < page.len() {
                    out.push_str(&format!("; earlier: #history {}", start + skip as u64));
                }
                out.push('\n');
                for line in page[skip..].lines() {
                    let mut event: Value = serde_json::from_str(line)?;
                    if let Some(id) = event["id"].as_u64() {
                        event["available"] = json!(self.pictures.contains_key(&id));
                    }
                    out.push_str(&event.to_string());
                    out.push('\n');
                }
                (out, None)
            }
            Read::Recall(id) => {
                let pic = self.pictures.get(&id).ok_or(io::ErrorKind::NotFound)?;
                let mut bytes = Vec::new();
                disk::reader(&self.path.join(format!("{id}.img")))?
                    .take(pic.bytes + 1)
                    .read_to_end(&mut bytes)?;
                if bytes.len() as u64 != pic.bytes {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                (
                    format!(
                        "Historical observation only (never the current screen): {}",
                        pic.caption
                    ),
                    Some(ModelImage {
                        mime_type: pic.mime.clone(),
                        bytes: bytes.into(),
                    }),
                )
            }
        };
        Ok(ModelMessage {
            role: "user".into(),
            content,
            image,
        })
    }

    // Protect the initial and most recent observation, plus the active
    // correction interval. In-flight reads own their returned bytes.
    fn reserve(&mut self, need: u64, limit: u64, replacing: bool) -> io::Result<bool> {
        if need > limit {
            return Ok(false);
        }
        let last = self.pictures.last_key_value().map(|(key, _)| *key);
        let mut candidates = Vec::new();
        let mut free = limit.saturating_sub(self.used);
        for (&id, pic) in self.pictures.iter().skip(1) {
            if free >= need {
                break;
            }
            if (!replacing && Some(id) == last) || self.protected_from.is_some_and(|n| id >= n) {
                break;
            }
            candidates.push(id);
            free += pic.bytes;
        }
        if free < need {
            return Ok(false);
        }
        for id in candidates {
            fs::remove_file(self.path.join(format!("{id}.img")))?;
            if let Some(evicted) = self.pictures.remove(&id) {
                self.used -= evicted.bytes;
            }
        }
        Ok(true)
    }

    fn record(&mut self, event: Value, image: Option<ModelImage>, limit: u64) -> io::Result<()> {
        match event["event"].as_str() {
            Some("correction") if self.protected_from.is_none() => {
                self.protected_from = self.pictures.last_key_value().map(|(id, _)| *id);
            }
            Some("resumed" | "finished") => self.protected_from = None,
            _ => {}
        }
        let line = format!("{event}\n");
        let bytes = line.len() as u64;
        let image_bytes = image.as_ref().map_or(0, |i| i.bytes.len() as u64);
        let save = image.is_some() && self.reserve(bytes + image_bytes, limit, true)?;
        if !save && !self.reserve(bytes, limit, false)? {
            return Err(io::Error::other("memory quota reached"));
        }
        let log = self.path.join("history.jsonl");
        let mut out = disk::options().append(true).open(&log)?;
        let before = out.metadata()?.len();
        if let Err(err) = out.write_all(line.as_bytes()) {
            out.set_len(before)?;
            return Err(err);
        }
        self.used += bytes;
        if save && let (Some(id), Some(img)) = (event["id"].as_u64(), image) {
            let path = self.path.join(format!("{id}.img"));
            let mut file = disk::options().create_new(true).write(true).open(&path)?;
            if let Err(err) = file.write_all(&img.bytes) {
                drop(file);
                let _ = fs::remove_file(&path);
                return Err(err);
            }
            self.used += image_bytes;
            self.pictures.insert(
                id,
                Picture {
                    mime: img.mime_type,
                    bytes: image_bytes,
                    caption: line,
                },
            );
        }
        Ok(())
    }
}

pub(super) struct Store {
    root: PathBuf,
    policy: Policy,
    sessions: HashMap<u64, Session>,
}

impl Store {
    pub(super) fn open(base: &Path, policy: Policy) -> io::Result<Self> {
        let root = disk::root(base)?;
        let _guard = disk::transaction(&root)?;
        if policy.cleanup_on_startup {
            disk::usage(&root, true)?;
        }
        Ok(Self {
            root,
            policy,
            sessions: HashMap::new(),
        })
    }

    fn purge(&mut self, id: u64) -> io::Result<()> {
        if let Some(session) = self.sessions.remove(&id) {
            drop(session.lease);
            disk::remove(&session.path)?;
        }
        Ok(())
    }

    fn sweep(&mut self, required: u64, periodic: bool) -> io::Result<u64> {
        let total = self.policy.max_total_size_mb.saturating_mul(MIB);
        let mut used = disk::usage(&self.root, periodic)?;
        if !periodic && used.saturating_add(required) > total {
            used = disk::usage(&self.root, true)?;
        }
        let ttl = Duration::from_secs(self.policy.idle_ttl_minutes.saturating_mul(60));
        let mut idle: Vec<_> = self
            .sessions
            .iter()
            .filter_map(|(id, s)| Some((s.idle?, *id, s.used)))
            .collect();
        idle.sort_unstable();
        for (since, id, size) in idle {
            if since.elapsed() < ttl && used.saturating_add(required) <= total {
                break;
            }
            self.purge(id)?;
            used = used.saturating_sub(size);
        }
        Ok(total.saturating_sub(used))
    }

    fn apply(&mut self, id: u64, job: Job) -> io::Result<()> {
        if let Job::Barrier(done) = job {
            let _ = done.send(());
            return Ok(());
        }
        if let Job::Read(op, reply) = job {
            let value = self
                .sessions
                .get(&id)
                .and_then(|s| s.read(op).ok())
                .unwrap_or_else(|| op.unavailable());
            let _ = reply.send(value);
            return Ok(());
        }
        let _guard = disk::transaction(&self.root)?;
        match job {
            Job::Begin => {
                let ttl = Duration::from_secs(self.policy.idle_ttl_minutes.saturating_mul(60));
                if self
                    .sessions
                    .get(&id)
                    .and_then(|s| s.idle)
                    .is_some_and(|since| since.elapsed() >= ttl)
                {
                    self.purge(id)?;
                }
                if let Some(session) = self.sessions.get_mut(&id) {
                    session.idle = None;
                } else {
                    let (path, lease) = disk::create(&self.root)?;
                    self.sessions.insert(
                        id,
                        Session {
                            path,
                            lease,
                            idle: None,
                            used: 0,
                            pictures: BTreeMap::new(),
                            protected_from: None,
                        },
                    );
                }
            }
            Job::Reset => self.purge(id)?,
            Job::Close if self.policy.cleanup_on_close => self.purge(id)?,
            Job::Close | Job::Idle => {
                if let Some(s) = self.sessions.get_mut(&id) {
                    s.idle = Some(Instant::now());
                }
            }
            Job::Record(event, image, _permit) => {
                let per_session = self.policy.max_session_size_mb.saturating_mul(MIB);
                let need = event.to_string().len() as u64
                    + 1
                    + image.as_ref().map_or(0, |v| v.bytes.len() as u64);
                let free = self.sweep(need.min(per_session), false)?;
                if let Some(session) = self.sessions.get_mut(&id) {
                    let limit = per_session.min(session.used.saturating_add(free));
                    session.record(event, image, limit)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn run(&mut self, rx: mpsc::Receiver<(u64, Job)>) {
        let interval = Duration::from_secs(
            self.policy
                .gc_interval_minutes
                .saturating_mul(60)
                .min(86_400),
        );
        let mut last = Instant::now();
        loop {
            if last.elapsed() >= interval {
                if disk::transaction(&self.root)
                    .and_then(|_lock| self.sweep(0, true))
                    .is_err()
                {
                    eprintln!("omni-cua: memory cleanup deferred");
                }
                last = Instant::now();
            }
            match rx.recv_timeout(interval.saturating_sub(last.elapsed())) {
                Ok((id, job)) => {
                    if self.apply(id, job).is_err() {
                        eprintln!("omni-cua: archive operation unavailable");
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tempfile::{TempDir, tempdir};
    use tokio::sync::Semaphore;

    fn store(policy: Policy) -> (TempDir, Store) {
        let parent = tempdir().unwrap();
        let store = Store::open(parent.path(), policy).unwrap();
        (parent, store)
    }
    fn frame(id: u64, size: usize) -> Job {
        let img = ModelImage {
            mime_type: "image/jpeg".into(),
            bytes: vec![id as u8; size].into(),
        };
        let permit = Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap();
        Job::Record(
            json!({"id":id,"frame_seq":id,"ts_ms":id*20}),
            Some(img),
            permit,
        )
    }
    #[test]
    fn paged_index_recovers_the_first_observation_without_overlap() {
        let (_parent, mut store) = store(Policy::default());
        store.apply(1, Job::Begin).unwrap();
        let s = store.sessions.get_mut(&1).unwrap();
        for n in 1..=300 {
            s.record(json!({"sample":n,"event":"command","step":n}), None, MIB)
                .unwrap();
        }
        let page = s.read(Read::History).unwrap().content;
        let cursor = page
            .lines()
            .next()
            .unwrap()
            .split_once("earlier: ")
            .unwrap()
            .1;
        let earlier = s.read(Read::parse(cursor).unwrap()).unwrap().content;
        let ids: Vec<u64> = earlier
            .lines()
            .skip(1)
            .chain(page.lines().skip(1))
            .map(|l| {
                serde_json::from_str::<Value>(l).unwrap()["sample"]
                    .as_u64()
                    .unwrap()
            })
            .collect();
        assert_eq!(ids, (1..=300).collect::<Vec<_>>());
    }

    #[test]
    fn quota_evicts_middle_frame_keeps_index_and_pinned_images() {
        let (_parent, mut store) = store(Policy {
            max_session_size_mb: 1,
            ..Policy::default()
        });
        store.apply(3, Job::Begin).unwrap();
        for id in 1..=3 {
            store.apply(3, frame(id, 400_000)).unwrap();
        }
        let s = &store.sessions[&3];
        assert!(s.used <= MIB);
        assert_eq!(s.used, disk::usage(&store.root, false).unwrap());
        assert_eq!(s.read(Read::Recall(1)).unwrap().image.unwrap().bytes[0], 1);
        assert!(s.read(Read::Recall(2)).is_err());
        let index = s.read(Read::History).unwrap().content;
        assert!(index.contains("\"available\":false"));
        assert_eq!(s.read(Read::Recall(3)).unwrap().image.unwrap().bytes[0], 3);
        assert!(!s.path.join("2.img").exists());
        store.apply(3, frame(4, 1_200_000)).unwrap();
        assert!(store.sessions[&3].read(Read::Recall(4)).is_err());
        assert!(store.sessions[&3].read(Read::Recall(3)).is_ok());
    }

    #[test]
    fn quota_protects_correction_and_in_flight_read() {
        let (_parent, mut store) = store(Policy {
            max_session_size_mb: 1,
            ..Policy::default()
        });
        store.apply(1, Job::Begin).unwrap();
        store.apply(1, frame(1, 400_000)).unwrap();
        store.apply(1, frame(2, 400_000)).unwrap();
        let s = store.sessions.get_mut(&1).unwrap();
        s.record(json!({"event":"correction"}), None, MIB).unwrap();
        let held = s.read(Read::Recall(2)).unwrap();
        store.apply(1, frame(3, 400_000)).unwrap();
        assert!(!store.sessions[&1].pictures.contains_key(&3));
        store
            .sessions
            .get_mut(&1)
            .unwrap()
            .record(json!({"event":"resumed"}), None, MIB)
            .unwrap();
        store.apply(1, frame(4, 400_000)).unwrap();
        assert!(store.sessions[&1].read(Read::Recall(2)).is_err());
        assert_eq!(held.image.unwrap().bytes[0], 2);
    }

    #[test]
    fn global_limit_prefers_oldest_idle_session_and_never_active() {
        let (_parent, mut store) = store(Policy {
            max_total_size_mb: 1,
            ..Policy::default()
        });
        for id in 1..=3 {
            store.apply(id, Job::Begin).unwrap();
            store.apply(id, frame(id, 320_000)).unwrap();
        }
        store.apply(2, Job::Idle).unwrap();
        store.apply(3, Job::Idle).unwrap();
        store.sessions.get_mut(&2).unwrap().idle = Some(Instant::now() - Duration::from_secs(1));
        store.apply(1, frame(4, 320_000)).unwrap();
        assert!(!store.sessions.contains_key(&2));
        assert!(store.sessions.contains_key(&3));
        assert!(store.sessions[&1].read(Read::Recall(1)).is_ok());
        assert!(disk::usage(&store.root, false).unwrap() <= MIB);
    }

    #[test]
    fn startup_sweep_skips_live_leases_and_unrelated_files() {
        let (parent, mut owner) = store(Policy::default());
        owner.apply(1, Job::Begin).unwrap();
        owner.apply(1, frame(1, 500)).unwrap();
        let path = owner.sessions[&1].path.clone();
        let unrelated = owner.root.join("session-12345678901234567890");
        fs::create_dir(&unrelated).unwrap();
        fs::write(unrelated.join("1.img"), b"unrelated").unwrap();
        let other = Store::open(parent.path(), Policy::default()).unwrap();
        assert!(path.join("1.img").exists());
        drop(owner);
        let _restart = Store::open(parent.path(), Policy::default()).unwrap();
        assert!(!path.exists());
        assert!(other.root.is_dir());
        assert!(unrelated.join("1.img").exists());
    }

    #[test]
    fn ttl_close_and_reset_are_independent() {
        let (_parent, mut store) = store(Policy {
            cleanup_on_close: false,
            ..Policy::default()
        });
        for id in 1..=3 {
            store.apply(id, Job::Begin).unwrap();
        }
        store.apply(1, Job::Reset).unwrap();
        store.apply(2, Job::Close).unwrap();
        assert!(!store.sessions.contains_key(&1));
        assert!(store.sessions.contains_key(&2));
        store.sessions.get_mut(&2).unwrap().idle = Some(Instant::now() - Duration::from_secs(1801));
        store.sweep(0, true).unwrap();
        assert_eq!(store.sessions.len(), 1);
        assert!(store.sessions.contains_key(&3));
    }

    #[test]
    fn recall_rejects_paths_zero_overflow_and_extra_arguments() {
        for line in [
            "#history foo",
            "#recall -1",
            "#recall 0",
            "#recall 2 3",
            "#recall ../1",
            "#recall +1",
            "#recall 18446744073709551616",
        ] {
            assert!(Read::parse(line).is_none());
        }
    }
    #[cfg(unix)]
    #[test]
    fn private_permissions_and_symlinks_do_not_escape() {
        use std::os::unix::fs::{MetadataExt, symlink};
        let (parent, mut store) = store(Policy::default());
        store.apply(1, Job::Begin).unwrap();
        store.apply(1, frame(2, 5)).unwrap();
        let session = &store.sessions[&1];
        for path in [
            &store.root,
            &session.path,
            &session.path.join("2.img"),
            &session.path.join("history.jsonl"),
        ] {
            assert_eq!(path.metadata().unwrap().mode() & 0o077, 0);
        }
        let outside = parent.path().join("outside");
        fs::write(&outside, b"other").unwrap();
        let img = session.path.join("2.img");
        fs::remove_file(&img).unwrap();
        symlink(&outside, &img).unwrap();
        assert!(session.read(Read::Recall(2)).is_err());
        store.apply(1, Job::Close).unwrap();
        assert_eq!(fs::read(outside).unwrap(), b"other");
    }
}
