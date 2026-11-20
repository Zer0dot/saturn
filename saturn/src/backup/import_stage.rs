//! Private, same-volume scratch for one host import at a time. The caller
//! serializes publication/reconciliation with the shared registry write lock.

use serde::{Deserialize, Serialize};
use std::ffi::CString;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

const PRIVATE: u32 = 0o700;
// The agent must traverse a published root to reach its own workspace;
// state stays private and quarantine/import metadata are never traversable.
const TRAVERSE: u32 = 0o711;
const IMPORT_DIR: &str = ".import-as-new";
const WITNESS: &str = "publish.json";
const PROJECTION: &str = "canvas";

pub(super) struct Stage {
    base: PathBuf,
    scratch: PathBuf,
    _lock: File,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Witness {
    pub id: String,
    device: u64,
    inode: u64,
}

impl Stage {
    /// No symlink or writable ancestor can redirect either side of a rename.
    /// Sticky system ancestors are allowed for disposable local fixtures.
    pub fn lock(base: &Path) -> io::Result<Self> {
        let mut checked = PathBuf::new();
        let mut components = base.components().peekable();
        if components.next() != Some(Component::RootDir) || components.peek().is_none() {
            return Err(invalid("invalid canvas directory"));
        }
        checked.push("/");
        for part in components {
            let Component::Normal(part) = part else {
                return Err(invalid("invalid canvas directory"));
            };
            checked.push(part);
            // The last component can be absent before any child is created.
            if checked == base {
                mkdir(&checked, TRAVERSE)?;
                trusted_directory(&checked, false)?;
            } else {
                let m = fs::symlink_metadata(&checked)?;
                let sticky_root = m.uid() == 0 && m.mode() & 0o1000 != 0;
                if !m.is_dir()
                    || (m.uid() != euid() && m.uid() != 0)
                    || (m.mode() & 0o022 != 0 && !sticky_root)
                {
                    return Err(invalid("untrusted ancestor of canvas directory"));
                }
            }
        }
        let scratch = base.join(IMPORT_DIR);
        mkdir(&scratch, PRIVATE)?;
        let metadata = trusted_directory(&scratch, true)?;
        if metadata.dev() != fs::symlink_metadata(base)?.dev()
            || mount_id(&scratch)? != mount_id(base)?
        {
            return Err(invalid("import staging is on a different volume"));
        }
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(scratch.join(".lock"))?;
        trusted_record(&lock)?;
        lock.try_lock().map_err(|error| match error {
            fs::TryLockError::WouldBlock => io::ErrorKind::WouldBlock.into(),
            fs::TryLockError::Error(error) => error,
        })?;
        Ok(Self {
            base: base.to_owned(),
            scratch,
            _lock: lock,
        })
    }

    pub fn pending(&self) -> PathBuf {
        self.scratch.join("pending")
    }

    pub fn start(&self) -> io::Result<PathBuf> {
        let pending = self.pending();
        fs::DirBuilder::new().mode(PRIVATE).create(&pending)?;
        File::open(&self.scratch)?.sync_all()?;
        Ok(pending)
    }

    pub fn new_state(&self) -> io::Result<PathBuf> {
        let root = self.pending().join(PROJECTION);
        fs::DirBuilder::new().mode(PRIVATE).create(&root)?;
        let state = root.join("state");
        fs::DirBuilder::new().mode(PRIVATE).create(&state)?;
        Ok(state)
    }

    pub fn witness(&self) -> io::Result<Option<Witness>> {
        let pending = self.pending();
        match trusted_directory(&pending, true) {
            Ok(_) if mount_id(&pending)? != mount_id(&self.scratch)? => {
                return Err(invalid("import workspace is on a different volume"));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        }
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(pending.join(WITNESS))
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        trusted_record(&file)?;
        let mut bytes = Vec::new();
        file.take(513).read_to_end(&mut bytes)?;
        if bytes.len() > 512 {
            return Err(invalid("oversize import publication record"));
        }
        let witness: Witness = serde_json::from_slice(&bytes)?;
        check_id(&witness.id)?;
        Ok(Some(witness))
    }

    /// Finish the on-disk half only after allocating a never-before-used ID
    /// in the caller's uncommitted registry transaction. No other user's root
    /// can be overwritten. Do not clean `pending` after a lost commit reply;
    /// recovery must consult the registry first.
    pub fn publish(&self, id: &str) -> io::Result<()> {
        check_id(id)?;
        let pending = self.pending();
        let root = pending.join(PROJECTION);
        let state = root.join("state");
        let metadata = trusted_directory(&root, true)?;
        trusted_directory(&state, true)?;
        if mount_id(&state)? != mount_id(&self.base)? {
            return Err(invalid("import state is on a different mount"));
        }
        for entry in fs::read_dir(&state)? {
            let leaf = entry?.file_name();
            if leaf != super::RUNTIME_DB_MEMBER && leaf != super::VIZ_DB_MEMBER {
                return Err(invalid("unexpected projected database sidecar"));
            }
        }
        for leaf in [super::RUNTIME_DB_MEMBER, super::VIZ_DB_MEMBER] {
            // These are newly projected DBs, not the extracted source files.
            let path = state.join(leaf);
            if !fs::symlink_metadata(&path)?.is_file() {
                return Err(invalid("invalid projected database file"));
            }
            File::open(path)?.sync_all()?;
        }
        File::open(&state)?.sync_all()?;
        let root_fd = File::open(&root)?;
        root_fd.set_permissions(fs::Permissions::from_mode(TRAVERSE))?;
        root_fd.sync_all()?;
        let witness = Witness {
            id: id.to_owned(),
            device: metadata.dev(),
            inode: metadata.ino(),
        };
        let temp = pending.join("publish.tmp");
        let mut record = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        record.write_all(&serde_json::to_vec(&witness)?)?;
        record.sync_all()?;
        rename_new(&temp, &pending.join(WITNESS))?;
        File::open(&pending)?.sync_all()?;
        rename_new(&root, &self.base.join(id))?;
        File::open(&pending)?.sync_all()?;
        File::open(&self.base)?.sync_all()
    }

    /// Recover only the filesystem root this pending import created. A
    /// registered or retired ID (including completed-but-unacknowledged
    /// requests) belongs to the registry and must never be moved here.
    pub fn reconcile(&self, witness: Option<Witness>, committed: bool) -> io::Result<()> {
        let pending = self.pending();
        if let Some(witness) = witness.filter(|_| !committed) {
            let target = self.base.join(&witness.id);
            match trusted_directory(&target, false) {
                Ok(m)
                    if m.dev() == witness.device
                        && m.ino() == witness.inode
                        && mount_id(&target)? == mount_id(&self.base)? =>
                {
                    rename_new(&target, &pending.join(PROJECTION))?;
                    File::open(&pending)?.sync_all()?;
                    File::open(&self.base)?.sync_all()?;
                }
                Ok(_) => {
                    // A no-replace failure can leave an unrelated root at the
                    // destination and our original staged inode still here.
                    let original = trusted_directory(&pending.join(PROJECTION), false)?;
                    if original.dev() != witness.device || original.ino() != witness.inode {
                        return Err(invalid("import root does not match its publication record"));
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        match trusted_directory(&pending, true) {
            Ok(_) if mount_id(&pending)? == mount_id(&self.scratch)? => {
                // Only the locked private scratch path; no canvas or quarantine
                // listing participates in this cleanup. Symlinks aren't followed.
                fs::remove_dir_all(&pending)?;
                File::open(&self.scratch)?.sync_all()
            }
            Ok(_) => Err(invalid("import workspace is on a different mount")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
}

fn mount_id(path: &Path) -> io::Result<u64> {
    use std::os::fd::AsRawFd;
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)?;
    let mut stat = std::mem::MaybeUninit::<libc::statx>::zeroed();
    // SAFETY: AT_EMPTY_PATH selects the opened directory, and stat is a
    // writable output pointer of the expected type.
    let result = unsafe {
        libc::statx(
            dir.as_raw_fd(),
            c"".as_ptr(),
            libc::AT_EMPTY_PATH,
            libc::STATX_MNT_ID,
            stat.as_mut_ptr(),
        )
    };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    let stat = unsafe { stat.assume_init() };
    if stat.stx_mask & libc::STATX_MNT_ID == 0 {
        return Err(invalid("mount identity unavailable for import"));
    }
    Ok(stat.stx_mnt_id)
}

fn euid() -> u32 {
    // SAFETY: no arguments or memory access.
    unsafe { libc::geteuid() }
}

fn trusted_directory(path: &Path, private: bool) -> io::Result<Metadata> {
    let m = fs::symlink_metadata(path)?;
    if !m.is_dir()
        || m.uid() != euid()
        || m.mode() & 0o022 != 0
        || (private && m.mode() & 0o7777 != PRIVATE)
    {
        return Err(invalid("unsafe import directory"));
    }
    Ok(m)
}

fn trusted_record(file: &File) -> io::Result<()> {
    let m = file.metadata()?;
    if !m.is_file() || m.uid() != euid() || m.nlink() != 1 || m.mode() & 0o7777 != 0o600 {
        return Err(invalid("unsafe import record"));
    }
    Ok(())
}

fn mkdir(path: &Path, mode: u32) -> io::Result<()> {
    match fs::DirBuilder::new().mode(mode).create(path) {
        Ok(()) => {
            let dir = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(path)?;
            // Match the supervisor even when the inherited umask masks
            // traversal. Do not change a pre-existing operator directory.
            if dir.metadata()?.mode() & 0o7777 != mode {
                dir.set_permissions(fs::Permissions::from_mode(mode))?;
                dir.sync_all()?;
            }
            File::open(
                path.parent()
                    .ok_or_else(|| invalid("missing import parent"))?,
            )?
            .sync_all()
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

fn check_id(id: &str) -> io::Result<()> {
    if id.len() != 13
        || !id.starts_with('c')
        || !id[1..]
            .bytes()
            .all(|b| b.is_ascii_lowercase() || (b'2'..=b'7').contains(&b))
    {
        return Err(invalid("invalid allocated canvas id"));
    }
    Ok(())
}

fn rename_new(source: &Path, target: &Path) -> io::Result<()> {
    let source = CString::new(source.as_os_str().as_bytes()).map_err(io::Error::other)?;
    let target = CString::new(target.as_os_str().as_bytes()).map_err(io::Error::other)?;
    // SAFETY: both paths are terminated; parents are trusted, and the flag
    // makes replacing an unrelated root impossible even on a collision.
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            source.as_ptr(),
            libc::AT_FDCWD,
            target.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "c234567abcdef";

    fn stage() -> (tempfile::TempDir, Stage) {
        let temp = tempfile::tempdir().unwrap();
        let stage = Stage::lock(&temp.path().join("canvases")).unwrap();
        (temp, stage)
    }

    fn project(stage: &Stage) {
        stage.start().unwrap();
        let state = stage.new_state().unwrap();
        fs::write(state.join("saturn.db"), "db").unwrap();
        fs::write(state.join("viz.db"), "viz").unwrap();
    }

    #[test]
    fn lock_contends_and_unpublished_pending_is_discarded() {
        let (_temp, stage) = stage();
        let Err(error) = Stage::lock(&stage.base) else {
            panic!("lock bypassed")
        };
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        project(&stage);
        stage.reconcile(stage.witness().unwrap(), false).unwrap();
        assert!(!stage.pending().exists());
        assert!(!stage.base.join(ID).exists());
    }

    #[test]
    fn crash_after_rename_is_reconciled_according_to_registry_outcome() {
        for committed in [false, true] {
            let (_temp, stage) = stage();
            project(&stage);
            stage.publish(ID).unwrap();
            let mode = |path: &Path| fs::metadata(path).unwrap().mode() & 0o7777;
            assert_eq!(mode(&stage.base), TRAVERSE);
            assert_eq!(mode(&stage.base.join(ID)), TRAVERSE);
            assert_eq!(mode(&stage.base.join(ID).join("state")), PRIVATE);
            assert_eq!(mode(&stage.scratch), PRIVATE);
            let base = stage.base.clone();
            drop(stage);
            let next = Stage::lock(&base).unwrap();
            let witness = next.witness().unwrap().unwrap();
            assert_eq!(witness.id, ID);
            next.reconcile(Some(witness), committed).unwrap();
            assert!(!next.pending().exists());
            assert_eq!(base.join(ID).join("state/saturn.db").exists(), committed);
        }
    }

    #[test]
    fn existing_root_or_symlink_is_never_replaced_or_removed() {
        let (_temp, stage) = stage();
        let original = stage.base.join(ID);
        fs::DirBuilder::new()
            .mode(PRIVATE)
            .create(&original)
            .unwrap();
        fs::write(original.join("keep"), "original").unwrap();
        project(&stage);
        assert_eq!(
            stage.publish(ID).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        stage.reconcile(stage.witness().unwrap(), false).unwrap();
        assert!(!stage.pending().exists());
        assert_eq!(
            fs::read_to_string(original.join("keep")).unwrap(),
            "original"
        );
        let indirect = stage.base.join("indirect");
        std::os::unix::fs::symlink(&original, &indirect).unwrap();
        assert!(Stage::lock(&indirect).is_err());
    }
}
