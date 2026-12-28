//! Only operate inside a private, versioned namespace. Session names never
//! come from the model, HTTP session ID, device, or an on-disk manifest.
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::{
    fs::{self, File, OpenOptions},
    io,
    path::{Path, PathBuf},
};

pub(crate) fn private_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        fs::DirBuilder::new().mode(0o700).create(path)
    }
    #[cfg(not(unix))]
    {
        fs::create_dir(path)
    }
}

pub(super) fn root(parent: &Path) -> io::Result<PathBuf> {
    #[cfg(unix)]
    let name = format!("omni-cua-memory-v1-{}", rustix::process::geteuid().as_raw());
    #[cfg(not(unix))]
    let name = "omni-cua-memory-v1";
    let path = parent.join(name);
    if let Err(e) = private_dir(&path)
        && e.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(e);
    }
    let meta = path.symlink_metadata()?;
    if !meta.is_dir() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    #[cfg(unix)]
    if meta.mode() & 0o077 != 0 || meta.uid() != rustix::process::geteuid().as_raw() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(path)
}

pub(crate) fn options() -> OpenOptions {
    #[cfg(unix)]
    {
        let mut options = OpenOptions::new();
        options
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
        options
    }
    #[cfg(not(unix))]
    {
        OpenOptions::new()
    }
}

fn regular(path: &Path) -> io::Result<fs::Metadata> {
    let meta = path.symlink_metadata()?;
    if !meta.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    #[cfg(unix)]
    if meta.nlink() != 1 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(meta)
}

pub(crate) fn reader(path: &Path) -> io::Result<File> {
    regular(path)?;
    options().read(true).open(path)
}

// A directory-wide lock serializes size checks and mutations across processes.
// Each live archive also holds an exclusive lease until cleanup or process exit.
pub(crate) fn lock(path: &Path, wait: bool, create: bool) -> io::Result<File> {
    let mut opts = options();
    opts.read(true).write(true).create(create);
    if path.try_exists()? {
        regular(path)?;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.share_mode(0);
        loop {
            match opts.open(path) {
                Err(e) if wait && e.raw_os_error() == Some(32) => {
                    std::thread::sleep(std::time::Duration::from_millis(5))
                }
                other => return other,
            }
        }
    }
    #[cfg(unix)]
    {
        use rustix::fs::{FlockOperation, flock};
        let f = opts.open(path)?;
        flock(
            &f,
            if wait {
                FlockOperation::LockExclusive
            } else {
                FlockOperation::NonBlockingLockExclusive
            },
        )?;
        Ok(f)
    }
}

pub(super) fn transaction(root: &Path) -> io::Result<File> {
    lock(&root.join(".gc.lock"), true, true)
}

pub(super) fn create(root: &Path) -> io::Result<(PathBuf, File)> {
    let mut nonce = [0u8; 10];
    getrandom::getrandom(&mut nonce).map_err(|_| io::Error::other("no session entropy"))?;
    let dir = root.join(format!("session-{}", hex::encode(nonce)));
    private_dir(&dir)?;
    let owner = lock(&dir.join("owner.lock"), false, true).inspect_err(|_| {
        let _ = fs::remove_dir(&dir);
    })?;
    if let Err(e) = options()
        .create_new(true)
        .write(true)
        .open(dir.join("history.jsonl"))
    {
        drop(owner);
        let _ = remove(&dir);
        return Err(e);
    }
    Ok((dir, owner))
}

fn owned(path: &Path) -> bool {
    path.file_name()
        .and_then(|s| s.to_str())
        .and_then(|s| s.strip_prefix("session-"))
        .is_some_and(|id| id.len() == 20 && id.bytes().all(|b| b.is_ascii_alphanumeric()))
        && path.symlink_metadata().is_ok_and(|m| m.is_dir())
        && regular(&path.join("owner.lock")).is_ok()
}

pub(super) fn remove(path: &Path) -> io::Result<()> {
    if !owned(path) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    // Never recursively remove user directories. Delete our lock last so
    // interrupted cleanup can be retried by a later sweep.
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let name = entry.file_name();
        let s = name.to_string_lossy();
        if s == "history.jsonl"
            || s.strip_suffix(".img")
                .is_some_and(|id| id.parse::<u64>().is_ok())
        {
            fs::remove_file(entry.path())?;
        }
    }
    fs::remove_file(path.join("owner.lock"))?;
    fs::remove_dir(path)
}

pub(super) fn usage(root: &Path, clean_orphans: bool) -> io::Result<u64> {
    let mut bytes = 0u64;
    for entry in fs::read_dir(root)? {
        let path = entry?.path();
        if !owned(&path) {
            continue;
        }
        if clean_orphans && let Ok(owner) = lock(&path.join("owner.lock"), false, false) {
            drop(owner);
            if remove(&path).is_ok() {
                continue;
            }
        }
        for file in fs::read_dir(&path)? {
            let file = file?;
            if file.file_type()?.is_file() {
                bytes = bytes.saturating_add(file.metadata()?.len());
            }
        }
    }
    Ok(bytes)
}
