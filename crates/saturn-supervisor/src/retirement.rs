//! Durable filesystem side of retirement. An unresolved launch remains fenced
//! until its manager or keeper proves extinction, or the packaged launcher
//! passes custody of an exclusively held disk to a new Linux VM. A local
//! process scan cannot see peers in PID namespaces sharing the volume.

use std::ffi::{CStr, CString};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path};

use crate::registry::{valid_id, DEFAULT_ID};

const DIRECTORY: libc::c_int = libc::O_DIRECTORY | libc::O_RDONLY;
const PRIVATE: u32 = 0o700;
const CANVAS_BASE_MODE: u32 = 0o755;
const MANAGED: &str = "managed-v1:";
const MANAGED_DISK: &str = "managed-v2:";
const DISK_GENERATION: &str = "canvas-manager-generation-v2:";
const SNAPSHOT_ADOPTED: &CStr = c".legacy-snapshot-adopted";

#[derive(Debug, PartialEq, Eq)]
struct BootProof {
    volume: String,
    boot: String,
    legacy: bool,
}

fn nonce(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

impl BootProof {
    #[cfg(target_os = "linux")]
    fn load(base: &Path, canvas: &File) -> io::Result<Option<Self>> {
        use std::os::unix::fs::FileTypeExt;

        if base != Path::new("/data/canvases") {
            return Ok(None);
        }
        let run = File::open("/run")?;
        let Some(file) = optional(open_at(&run, c"saturn-canvas-custody", libc::O_RDONLY, 0))?
        else {
            return Ok(None);
        };
        check_record(&file)?;
        let data = File::open("/data")?;
        let disk = fs::symlink_metadata("/dev/vda")?;
        if euid() != 0
            || !disk.file_type().is_block_device()
            || data.metadata()?.dev() != disk.rdev()
            || mount_id(canvas)? != mount_id(&data)?
            || mount_id(&file)? != mount_id(&run)?
        {
            return Err(invalid("canvas custody is not on the packaged boot disk"));
        }
        let mut value = String::new();
        file.take(90).read_to_string(&mut value)?;
        Self::parse(&value).map(Some)
    }

    #[cfg(target_os = "linux")]
    fn parse(value: &str) -> io::Result<Self> {
        let mut fields = value.split(':');
        match (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) {
            (Some("v1"), Some(kind @ ("fresh" | "legacy")), Some(volume), Some(boot), None)
                if nonce(volume) && nonce(boot) =>
            {
                Ok(Self {
                    volume: volume.into(),
                    boot: boot.into(),
                    legacy: kind == "legacy",
                })
            }
            _ => Err(invalid("invalid canvas boot custody record")),
        }
    }

    #[cfg(target_os = "linux")]
    fn generation_record(&self) -> String {
        format!("{DISK_GENERATION}{}:{}", self.volume, self.boot)
    }

    fn matches_generation(&self, record: &str, different_boot: bool) -> bool {
        let Some((volume, boot)) = record
            .strip_prefix(DISK_GENERATION)
            .and_then(|v| v.split_once(':'))
        else {
            return false;
        };
        self.volume == volume && nonce(boot) && (!different_boot || self.boot != boot)
    }
}

const GENERATION_RECORD: &str = "canvas-manager-generation-v1";

fn generation_name(generation: &str, state: &str) -> io::Result<CString> {
    if !nonce(generation) {
        return Err(invalid("invalid canvas manager generation"));
    }
    CString::new(format!(".generation-{generation}.{state}")).map_err(io::Error::other)
}

pub(crate) struct Retirement {
    base: File,
    records: File,
    _owner: File,
    generation: Option<String>,
    boot: Option<BootProof>,
}

impl Retirement {
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        let base = open_base(path)?;
        let records = private_dir(&base, c".supervisor")?;
        let owner = open_at(&records, c".owner", libc::O_RDWR | libc::O_CREAT, 0o600)?;
        check_record(&owner)?;
        // SAFETY: this descriptor is open and retained for the manager's lifetime.
        check(unsafe { libc::flock(owner.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) })?;
        verify_proc_scope()?;
        Ok(Self {
            base,
            records,
            _owner: owner,
            generation: None,
            boot: None,
        })
    }

    pub(crate) fn begin(&self, id: &str) -> io::Result<()> {
        let id = canvas_id(id)?;
        self.require_stopped(&id)?;
        let value = self.generation.as_ref().map(|generation| {
            let prefix = if self.boot.is_some() {
                MANAGED_DISK
            } else {
                MANAGED
            };
            format!("{prefix}{generation}")
        });
        self.record(&id, value.as_deref().unwrap_or("active").as_bytes())
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn managed(&mut self, generation: String) {
        self.generation = Some(generation);
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn open_managed(path: &Path) -> io::Result<Self> {
        let mut ownership = Self::open(path)?;
        ownership.boot = BootProof::load(path, &ownership.base)?;
        ownership.recover_legacy_once()?;
        Ok(ownership)
    }

    #[cfg(target_os = "linux")]
    fn recover_legacy_once(&self) -> io::Result<()> {
        let Some(boot) = self.boot.as_ref().filter(|b| b.legacy) else {
            return Ok(());
        };
        if let Some(existing) = self.read_record(SNAPSHOT_ADOPTED)? {
            return if existing == boot.volume {
                Ok(())
            } else {
                Err(invalid("legacy canvas snapshot belongs to another image"))
            };
        }
        // Only the offline v1 snapshot can supply the old running records.
        for entry in fs::read_dir(format!("/proc/self/fd/{}", self.records.as_raw_fd()))? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(generation) = name
                .to_str()
                .and_then(|s| s.strip_prefix(".generation-"))
                .and_then(|s| s.strip_suffix(".running"))
                .filter(|id| nonce(id))
            else {
                continue;
            };
            let running = generation_name(generation, "running")?;
            let drained = generation_name(generation, "drained")?;
            if matches!(self.read_record(&running), Ok(Some(value)) if value == GENERATION_RECORD)
                && matches!(self.read_record(&drained), Ok(None))
            {
                let snapshot = generation_name(generation, "snapshot")?;
                match self.read_record(&snapshot) {
                    Ok(None) => self.record(&snapshot, boot.volume.as_bytes())?,
                    Ok(Some(volume)) if volume == boot.volume => {}
                    _ => continue,
                }
            }
        }
        self.records.sync_all()?;
        self.record(SNAPSHOT_ADOPTED, boot.volume.as_bytes())
    }

    #[cfg(target_os = "linux")]
    fn generation_record(&self) -> String {
        self.boot
            .as_ref()
            .map_or_else(|| GENERATION_RECORD.into(), BootProof::generation_record)
    }

    /// Reserve the generation durably before it can publish launch markers.
    /// A collision with an unresolved or drained generation fails closed.
    #[cfg(target_os = "linux")]
    pub(crate) fn reserve_generation(&self, generation: &str) -> io::Result<()> {
        let drained = generation_name(generation, "drained")?;
        if self.read_record(&drained)?.is_some() {
            return Err(invalid("canvas manager generation already drained"));
        }
        self.record(
            &generation_name(generation, "running")?,
            self.generation_record().as_bytes(),
        )
    }

    /// Only the keeper may promote its own reservation, after the kernel has
    /// proved its subtree extinct. Its volume lock spans proof and handoff.
    #[cfg(target_os = "linux")]
    pub(crate) fn record_drained(&self, generation: &str) -> io::Result<()> {
        let running = generation_name(generation, "running")?;
        let drained = generation_name(generation, "drained")?;
        if self.read_record(&running)?.as_deref() != Some(&self.generation_record()) {
            return Err(invalid("canvas manager generation reservation not found"));
        }
        rename_noreplace(&self.records, &running, &self.records, &drained)?;
        self.records.sync_all()
    }

    fn record(&self, name: &CStr, value: &[u8]) -> io::Result<()> {
        // Publish with one atomic rename. A crash before publication leaves
        // only a retryable temp file and has authorized no side effect.
        let mut temp = name.to_bytes().to_vec();
        temp.extend_from_slice(b".tmp");
        let temp = CString::new(temp).map_err(io::Error::other)?;
        if let Some(stale) = optional(open_at(&self.records, &temp, libc::O_RDONLY, 0))? {
            check_record(&stale)?;
            unlink(&self.records, &temp)?;
        }
        let mut file = open_at(
            &self.records,
            &temp,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
            0o600,
        )?;
        file.write_all(value)?;
        file.sync_all()?;
        rename_noreplace(&self.records, &temp, &self.records, name)?;
        self.records.sync_all()
    }

    fn read_record(&self, name: &CStr) -> io::Result<Option<String>> {
        let Some(record) = optional(open_at(&self.records, name, libc::O_RDONLY, 0))? else {
            return Ok(None);
        };
        check_record(&record)?;
        let mut value = String::new();
        record.take(161).read_to_string(&mut value)?;
        if value.len() > 160 {
            return Err(invalid("invalid canvas supervisor record"));
        }
        Ok(Some(value))
    }

    pub(crate) fn stopped(&self, id: &str) -> io::Result<()> {
        self.finish_stop(id, no_live_owner)
    }

    fn finish_stop(
        &self,
        id: &str,
        verify: impl FnOnce(&Path, &Path) -> io::Result<()>,
    ) -> io::Result<()> {
        let id = canvas_id(id)?;
        // Owning and draining both process groups is necessary but not enough:
        // detached workers must also have released the root before we publish
        // durable stop. Only the supervisor that launched this canvas calls it.
        let (original, archived) = self.paths(&id)?;
        verify(&original, &archived)?;
        unlink(&self.records, &id)
    }

    fn require_stopped(&self, id: &CStr) -> io::Result<()> {
        let Some(record) = self.read_record(id)? else {
            return Ok(());
        };
        let verified = if let Some(generation) = record.strip_prefix(MANAGED) {
            if self.generation.as_deref() == Some(generation) {
                false
            } else {
                let running = self.read_record(&generation_name(generation, "running")?)?;
                let drained = self.read_record(&generation_name(generation, "drained")?)?;
                match (running.as_deref(), drained.as_deref()) {
                    (None, Some(GENERATION_RECORD)) => true,
                    (Some(GENERATION_RECORD), None) => self.snapshot_stopped(generation)?,
                    _ => false,
                }
            }
        } else if let (Some(boot), Some(generation)) =
            (&self.boot, record.strip_prefix(MANAGED_DISK))
        {
            if self.generation.as_deref() == Some(generation) {
                false
            } else {
                let running = self.read_record(&generation_name(generation, "running")?)?;
                let drained = self.read_record(&generation_name(generation, "drained")?)?;
                match (running, drained) {
                    (Some(record), None) => boot.matches_generation(&record, true),
                    (None, Some(record)) => boot.matches_generation(&record, false),
                    _ => false,
                }
            }
        } else {
            false
        };
        if verified {
            return unlink(&self.records, id);
        }
        Err(invalid("previous canvas launch has no verified stop"))
    }

    fn snapshot_stopped(&self, generation: &str) -> io::Result<bool> {
        let Some(boot) = self.boot.as_ref().filter(|boot| boot.legacy) else {
            return Ok(false);
        };
        let volume = Some(boot.volume.as_str());
        Ok(self.read_record(SNAPSHOT_ADOPTED)?.as_deref() == volume
            && self
                .read_record(&generation_name(generation, "snapshot")?)?
                .as_deref()
                == volume)
    }

    fn paths(&self, id: &CStr) -> io::Result<(std::path::PathBuf, std::path::PathBuf)> {
        let base = fd_path(&self.base)?;
        let name = std::ffi::OsStr::from_bytes(id.to_bytes());
        Ok((base.join(name), base.join(".retired").join(name)))
    }

    pub(crate) fn quarantine(&self, id: &str) -> io::Result<()> {
        self.quarantine_after_check(id, no_live_owner)
    }

    fn quarantine_after_check(
        &self,
        id: &str,
        verify: impl FnOnce(&Path, &Path) -> io::Result<()>,
    ) -> io::Result<()> {
        let witness = CString::new(format!(".{id}.move")).map_err(io::Error::other)?;
        let id = canvas_id(id)?;
        self.require_stopped(&id)?;
        let retired = private_dir(&self.base, c".retired")?;
        let source = open_child(&self.base, &id)?;
        let target = open_child(&retired, &id)?;
        let previous = self.read_record(&witness)?;
        let (original, archived) = self.paths(&id)?;
        match (source, target) {
            (Some(_), Some(_)) => return Err(invalid("both canvas paths exist")),
            (Some(source), None) => {
                verify(&original, &archived)?;
                let inode = source.metadata()?.ino().to_string();
                match previous {
                    Some(old) if old == inode => {}
                    Some(_) => return Err(invalid("canvas source does not match its move record")),
                    None => self.record(&witness, inode.as_bytes())?,
                }
                rename_noreplace(&self.base, &id, &retired, &id)?;
                source.sync_all()?;
            }
            (None, Some(target)) => {
                // Authenticate recovery after rename, before the DB completion.
                if previous.as_deref() != Some(&target.metadata()?.ino().to_string()) {
                    return Err(invalid("quarantine target does not match its move record"));
                }
                verify(&original, &archived)?;
                target.sync_all()?;
            }
            (None, None) => {
                if previous.is_some() {
                    return Err(invalid("neither canvas path matches its move record"));
                }
                // An intent can precede the very first launch and data root.
                verify(&original, &archived)?;
            }
        }
        retired.sync_all()?;
        self.base.sync_all()
    }
}

fn canvas_id(id: &str) -> io::Result<CString> {
    if !valid_id(id) || id == DEFAULT_ID {
        return Err(invalid("invalid retired canvas id"));
    }
    CString::new(id).map_err(io::Error::other)
}

fn invalid(message: &str) -> io::Error {
    io::Error::other(message)
}

fn check(result: libc::c_int) -> io::Result<()> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn optional<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        result => result.map(Some),
    }
}

fn open_at(parent: &File, name: &CStr, flags: libc::c_int, mode: libc::mode_t) -> io::Result<File> {
    // SAFETY: a valid directory descriptor and terminated path; ownership of
    // the newly opened fd moves into File only on success.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
            mode as libc::c_uint,
        )
    };
    check(fd)?;
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn mkdir(parent: &File, name: &CStr, mode: libc::mode_t) -> io::Result<bool> {
    // SAFETY: the directory descriptor and terminated path are valid.
    match check(unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), mode) }) {
        Ok(()) => parent.sync_all().map(|()| true),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error),
    }
}

fn unlink(parent: &File, name: &CStr) -> io::Result<()> {
    // SAFETY: the directory descriptor and terminated path are valid.
    check(unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), 0) })?;
    parent.sync_all()
}

fn check_record(file: &File) -> io::Result<()> {
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != euid()
        || metadata.nlink() != 1
        || metadata.mode() & 0o7777 != 0o600
    {
        return Err(invalid("unsafe canvas supervisor record"));
    }
    Ok(())
}

fn euid() -> u32 {
    // SAFETY: geteuid takes no arguments.
    unsafe { libc::geteuid() }
}

fn open_base(path: &Path) -> io::Result<File> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut parts = absolute.components().peekable();
    if !matches!(parts.next(), Some(Component::RootDir)) || parts.peek().is_none() {
        return Err(invalid("unsafe canvas base path"));
    }
    let mut parent = File::open("/")?;
    while let Some(Component::Normal(part)) = parts.next() {
        let name = CString::new(part.as_bytes()).map_err(io::Error::other)?;
        let is_base = parts.peek().is_none();
        let created = is_base && mkdir(&parent, &name, CANVAS_BASE_MODE as libc::mode_t)?;
        let child = open_at(&parent, &name, DIRECTORY, 0)?;
        let metadata = child.metadata()?;
        if is_base {
            check_dir(&child, &parent, false)?;
            // The agent user seeds git in its own workspace beneath this base.
            // Set traversal on a newly created base even under a strict umask;
            // an existing operator directory is validated, never chmodded.
            if created && metadata.mode() & 0o7777 != CANVAS_BASE_MODE {
                child.set_permissions(fs::Permissions::from_mode(CANVAS_BASE_MODE))?;
                child.sync_all()?;
            }
            return Ok(child);
        }
        // Root-owned sticky system directories (e.g. /tmp for test/local
        // deployments) cannot have a protected child replaced by other users.
        let mode = metadata.mode();
        if (metadata.uid() != 0 && metadata.uid() != euid())
            || (mode & 0o022 != 0 && !(metadata.uid() == 0 && mode & 0o1000 != 0))
        {
            return Err(invalid("unsafe ancestor of canvas base"));
        }
        parent = child;
    }
    Err(invalid("unsafe canvas base component"))
}

fn private_dir(parent: &File, name: &CStr) -> io::Result<File> {
    mkdir(parent, name, PRIVATE as libc::mode_t)?;
    let dir = open_at(parent, name, DIRECTORY, 0)?;
    check_dir(&dir, parent, true)?;
    Ok(dir)
}

fn open_child(parent: &File, name: &CStr) -> io::Result<Option<File>> {
    let child = optional(open_at(parent, name, DIRECTORY, 0))?;
    if let Some(child) = &child {
        check_dir(child, parent, false)?;
    }
    Ok(child)
}

fn check_dir(dir: &File, parent: &File, private: bool) -> io::Result<()> {
    let metadata = dir.metadata()?;
    if metadata.uid() != euid()
        || metadata.mode() & 0o022 != 0
        || (private && metadata.mode() & 0o7777 != PRIVATE)
        || mount_id(dir)? != mount_id(parent)?
    {
        return Err(invalid(
            "unsafe canvas directory ownership, permissions or mount",
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn rename_noreplace(source: &File, from: &CStr, target: &File, to: &CStr) -> io::Result<()> {
    // SAFETY: both parents are pinned, trusted directories, and names are
    // literal, validated path components. Never replace an existing entry.
    check(unsafe {
        libc::renameat2(
            source.as_raw_fd(),
            from.as_ptr(),
            target.as_raw_fd(),
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    })
}

#[cfg(not(target_os = "linux"))]
fn rename_noreplace(_: &File, _: &CStr, _: &File, _: &CStr) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(not(target_os = "linux"))]
fn mount_id(_: &File) -> io::Result<u64> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(target_os = "linux")]
fn mount_id(dir: &File) -> io::Result<u64> {
    let mut info = std::mem::MaybeUninit::<libc::statx>::zeroed();
    // SAFETY: AT_EMPTY_PATH selects the open descriptor; statx fills info.
    check(unsafe {
        libc::statx(
            dir.as_raw_fd(),
            c"".as_ptr(),
            libc::AT_EMPTY_PATH,
            libc::STATX_MNT_ID,
            info.as_mut_ptr(),
        )
    })?;
    let info = unsafe { info.assume_init() };
    if info.stx_mask & libc::STATX_MNT_ID == 0 {
        return Err(invalid("filesystem mount identity unavailable"));
    }
    Ok(info.stx_mnt_id)
}

fn fd_path(dir: &File) -> io::Result<std::path::PathBuf> {
    fs::read_link(format!("/proc/self/fd/{}", dir.as_raw_fd()))
}

fn verify_proc_scope() -> io::Result<()> {
    let status = fs::read_to_string("/proc/self/status")?;
    let pid = std::process::id().to_string();
    let scoped = status
        .lines()
        .find_map(|line| line.strip_prefix("NSpid:"))
        .is_some_and(|ids| ids.split_whitespace().eq([pid.as_str()]));
    if !scoped {
        return Err(invalid(
            "proc does not describe the supervisor PID namespace",
        ));
    }
    let proc_id = mount_id(&File::open("/proc")?)?.to_string();
    let mounts = fs::read_to_string("/proc/self/mountinfo")?;
    let unrestricted = mounts
        .lines()
        .find_map(|line| {
            let (location, filesystem) = line.split_once(" - ")?;
            if location.split_whitespace().next()? != proc_id {
                return None;
            }
            let mut fs = filesystem.split_whitespace();
            let is_proc = fs.next()? == "proc";
            let visible = fs.nth(1)?.split(',').all(|option| {
                !option.starts_with("hidepid=") || matches!(option, "hidepid=0" | "hidepid=off")
            });
            Some(is_proc && visible)
        })
        .unwrap_or(false);
    if !unrestricted {
        return Err(invalid("proc may hide supervised processes"));
    }
    Ok(())
}

fn no_live_owner(original: &Path, archived: &Path) -> io::Result<()> {
    no_live_owner_in(Path::new("/proc"), original, archived)
}

fn no_live_owner_in(proc: &Path, original: &Path, archived: &Path) -> io::Result<()> {
    let paths = [
        original.as_os_str().as_bytes(),
        archived.as_os_str().as_bytes(),
    ];
    for process in fs::read_dir(proc)? {
        let process = process?;
        let name = process.file_name();
        if !name.as_bytes().iter().all(u8::is_ascii_digit) {
            continue;
        }
        let proc = process.path();
        let Some(status) = proc_read(proc.join("status"))? else {
            continue;
        };
        let field = |name: &str| {
            status
                .split(|byte| *byte == b'\n')
                .find_map(|line| line.strip_prefix(name.as_bytes()))
                .and_then(|data| {
                    data.split(u8::is_ascii_whitespace)
                        .find(|field| !field.is_empty())
                })
        };
        if matches!(field("State:"), Some(b"Z" | b"X")) {
            continue;
        }
        if proc_read(proc.join("mountinfo"))?
            .is_some_and(|mounts| has_canvas_mount(&mounts, &paths))
        {
            return Err(invalid("canvas has a live mount"));
        }
        // The runtime/viz of a pre-ledger standalone supervisor can still be
        // alive without a launch record. Check their actual inherited root
        // paths (never signal based on the contents of /proc).
        let uid = field("Uid:")
            .and_then(|uid| std::str::from_utf8(uid).ok())
            .and_then(|uid| uid.parse::<u32>().ok())
            .ok_or_else(|| invalid("process owner unavailable"))?;
        if name == "1" || uid != euid() {
            continue;
        }
        if let Some(env) = proc_read(proc.join("environ"))? {
            for item in env.split(|byte| *byte == 0) {
                if let Some(value) = item.strip_prefix(b"SATURN_PATHS__DATA_ROOT=") {
                    if paths.contains(&value) {
                        return Err(invalid("canvas runtime still exists"));
                    }
                }
                if let Some(value) = item.strip_prefix(b"VIZ_DB_PATH=") {
                    if paths.iter().any(|path| {
                        value
                            .strip_prefix(*path)
                            .is_some_and(|rest| rest == b"/state/viz.db")
                    }) {
                        return Err(invalid("canvas visualizer still exists"));
                    }
                }
            }
        }
    }
    Ok(())
}

fn proc_read(path: std::path::PathBuf) -> io::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Err(error) if matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) => Ok(None),
        result => result.map(Some),
    }
}

fn has_canvas_mount(mounts: &[u8], paths: &[&[u8]]) -> bool {
    fn below(point: &[u8], path: &[u8]) -> bool {
        point == path
            || point
                .strip_prefix(path)
                .is_some_and(|suffix| suffix.starts_with(b"/"))
    }
    // mountinfo escapes space, tabs, newlines and backslashes in names. Match
    // the same escaped representation rather than accepting a prefix alias.
    let paths: Vec<Vec<u8>> = paths
        .iter()
        .map(|path| {
            let mut encoded = Vec::new();
            for &byte in *path {
                encoded.extend_from_slice(match byte {
                    b' ' => b"\\040",
                    b'\t' => b"\\011",
                    b'\n' => b"\\012",
                    b'\\' => b"\\134",
                    _ => std::slice::from_ref(&byte),
                });
            }
            encoded
        })
        .collect();
    for line in mounts
        .split(|&byte| byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        let Some(separator) = line.windows(3).position(|window| window == b" - ") else {
            return true;
        };
        let (locations, fs_info) = (&line[..separator], &line[separator + 3..]);
        let mut fields = locations.split(|&byte| byte == b' ').skip(3);
        let (Some(root), Some(point)) = (fields.next(), fields.next()) else {
            return true;
        };
        let options = fs_info
            .split(|&byte| byte == b' ')
            .nth(2)
            .unwrap_or_default();
        for path in &paths {
            if below(root, path) || below(point, path) {
                return true;
            }
            // A detached/pivoted overlay may have no visible mountpoint
            // beneath the original path, but still holds the canvas layers.
            if options.split(|&byte| byte == b',').any(|field| {
                [b"upperdir=".as_slice(), b"workdir=".as_slice()]
                    .iter()
                    .any(|prefix| {
                        field
                            .strip_prefix(*prefix)
                            .is_some_and(|directory| below(directory, path))
                    })
            }) {
                return true;
            }
        }
    }
    false
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "supervisor-move-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn reopen(base: &Path) -> Retirement {
        let start = std::time::Instant::now();
        loop {
            match Retirement::open(base) {
                // Other unit tests can fork before the lock is closed; their
                // child releases its transient CLOEXEC copy at exec.
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock
                        && start.elapsed() < std::time::Duration::from_secs(5) =>
                {
                    std::thread::yield_now()
                }
                result => return result.unwrap(),
            }
        }
    }

    // Filesystem crash tests run without authority to read unrelated process
    // environments. The real inspector is exercised against controlled PIDs
    // below and in the privileged process integration test.
    fn stopped_fixture(_: &Path, _: &Path) -> io::Result<()> {
        Ok(())
    }

    #[test]
    fn new_canvas_base_allows_workspace_traversal_but_protects_control_dirs() {
        let fixture = Fixture::new();
        let base = fixture.0.join("canvases");
        let supervisor = Retirement::open(&base).unwrap();
        supervisor
            .quarantine_after_check("unused", stopped_fixture)
            .unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().mode() & 0o7777;
        assert_eq!(mode(&base), 0o755);
        assert_eq!(mode(&base.join(".supervisor")), 0o700);
        assert_eq!(mode(&base.join(".retired")), 0o700);
        let operator_base = fixture.0.join("operator");
        fs::create_dir(&operator_base).unwrap();
        fs::set_permissions(&operator_base, fs::Permissions::from_mode(0o710)).unwrap();
        let _other = Retirement::open(&operator_base).unwrap();
        assert_eq!(mode(&operator_base), 0o710);
    }

    #[test]
    fn interrupted_launch_remains_fenced_when_storage_reopens() {
        let fixture = Fixture::new();
        let base = fixture.0.join("canvases");
        let supervisor = Retirement::open(&base).unwrap();
        supervisor.begin("canvas").unwrap();
        let legacy = b"tenant:00000000-0000-0000-0000-000000000000:2:2";
        supervisor.record(c"legacy", legacy).unwrap();
        for id in ["canvas", "legacy", "clean"] {
            fs::create_dir(base.join(id)).unwrap();
        }
        supervisor.begin("clean").unwrap();
        supervisor.finish_stop("clean", stopped_fixture).unwrap();
        drop(supervisor); // The lock releases; the pending launches do not.
        let supervisor = reopen(&base);
        for id in ["canvas", "legacy"] {
            assert!(supervisor.begin(id).is_err());
            assert!(supervisor.quarantine(id).is_err());
            assert!(base.join(id).is_dir());
            assert!(!base.join(".retired").join(id).exists());
        }
        assert_eq!(fs::read(base.join(".supervisor/legacy")).unwrap(), legacy);
        supervisor
            .quarantine_after_check("clean", stopped_fixture)
            .unwrap();
        assert!(base.join(".retired/clean").is_dir());
    }

    fn boot(volume: char, boot: char, legacy: bool) -> BootProof {
        BootProof::parse(&format!(
            "v1:{}:{}:{}",
            if legacy { "legacy" } else { "fresh" },
            volume.to_string().repeat(32),
            boot.to_string().repeat(32)
        ))
        .unwrap()
    }

    #[test]
    fn only_another_locked_vm_boot_for_the_same_image_recovers_undrained_launches() {
        let fixture = Fixture::new();
        let base = fixture.0.join("canvases");
        let generation = "0123456789abcdef0123456789abcdef";
        let mut initial = reopen(&base);
        initial.boot = Some(boot('a', 'b', false));
        initial.reserve_generation(generation).unwrap();
        initial.managed(generation.into());
        initial.begin("child").unwrap();
        initial.begin("retiring").unwrap();
        fs::create_dir(base.join("retiring")).unwrap();
        fs::write(base.join("retiring/sentinel"), b"saved").unwrap();
        drop(initial);

        for witness in [
            None,
            Some(boot('a', 'b', false)),
            Some(boot('c', 'd', false)),
        ] {
            let mut replacement = reopen(&base);
            replacement.boot = witness;
            assert!(replacement.begin("child").is_err());
            assert!(replacement
                .quarantine_after_check("retiring", stopped_fixture)
                .is_err());
        }
        let mut next = reopen(&base);
        next.boot = Some(boot('a', 'd', false));
        next.begin("child").unwrap();
        next.quarantine_after_check("retiring", stopped_fixture)
            .unwrap();
        assert_eq!(
            fs::read(base.join(".retired/retiring/sentinel")).unwrap(),
            b"saved"
        );
    }

    #[test]
    fn legacy_snapshot_attests_only_exact_v1_reservations_once() {
        let fixture = Fixture::new();
        let base = fixture.0.join("canvases");
        let mut old = reopen(&base);
        let generation = "0123456789abcdef0123456789abcdef";
        old.reserve_generation(generation).unwrap();
        old.managed(generation.into());
        old.begin("valid").unwrap();
        old.record(c"malformed", b"managed-v1:???").unwrap();
        old.record(c"unknown", b"active").unwrap();
        drop(old);
        let mut adopted = reopen(&base);
        adopted.boot = Some(boot('a', 'b', true));
        adopted.recover_legacy_once().unwrap();
        assert!(adopted
            .read_record(&generation_name(generation, "running").unwrap())
            .unwrap()
            .is_some());
        assert!(adopted
            .read_record(&generation_name(generation, "drained").unwrap())
            .unwrap()
            .is_none());
        drop(adopted);
        let mut other_boot = reopen(&base);
        assert!(other_boot.begin("valid").is_err());
        other_boot.boot = Some(boot('c', 'd', true));
        assert!(other_boot.begin("valid").is_err());
        drop(other_boot);
        let mut adopted = reopen(&base);
        adopted.boot = Some(boot('a', 'd', true));
        adopted.begin("valid").unwrap();
        assert!(adopted.begin("malformed").is_err());
        assert!(adopted.begin("unknown").is_err());
        let later = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        adopted
            .record(
                &generation_name(later, "running").unwrap(),
                GENERATION_RECORD.as_bytes(),
            )
            .unwrap();
        adopted
            .record(c"later", format!("{MANAGED}{later}").as_bytes())
            .unwrap();
        adopted.recover_legacy_once().unwrap();
        assert!(adopted.begin("later").is_err());
    }

    #[tokio::test]
    async fn surviving_writer_prevents_publication_of_durable_stop() {
        let fixture = Fixture::new();
        let base = fixture.0.join("canvases");
        let supervisor = Retirement::open(&base).unwrap();
        supervisor.begin("canvas").unwrap();
        let dir = base.join("canvas");
        fs::create_dir(&dir).unwrap();
        let mut writer = tokio::process::Command::new("sleep")
            .arg("600")
            .env("SATURN_PATHS__DATA_ROOT", &dir)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        // Only inspect the owned writer, not arbitrary PIDs on the test host.
        let proc = fixture.0.join("proc-fixture");
        fs::create_dir(&proc).unwrap();
        let pid = writer.id().unwrap().to_string();
        std::os::unix::fs::symlink(Path::new("/proc").join(&pid), proc.join(pid)).unwrap();
        let error = supervisor
            .finish_stop("canvas", |original, archived| {
                no_live_owner_in(&proc, original, archived)
            })
            .unwrap_err();
        assert_eq!(error.to_string(), "canvas runtime still exists");
        drop(supervisor);
        writer.kill().await.unwrap();
        let replacement = reopen(&base);
        assert!(replacement.quarantine("canvas").is_err());
        assert!(dir.is_dir());
    }

    #[test]
    fn unreadable_process_ownership_leaves_the_original_root_pending() {
        let fixture = Fixture::new();
        let base = fixture.0.join("canvases");
        let supervisor = Retirement::open(&base).unwrap();
        let dir = base.join("canvas");
        fs::create_dir(&dir).unwrap();
        let error = supervisor
            .quarantine_after_check("canvas", |_, _| Err(io::ErrorKind::PermissionDenied.into()))
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(dir.is_dir());
        assert!(!base.join(".retired/canvas").exists());
    }

    #[test]
    fn rename_without_database_completion_is_recoverable_not_overwritten() {
        let fixture = Fixture::new();
        let base = fixture.0.join("canvases");
        let supervisor = Retirement::open(&base).unwrap();
        fs::create_dir(base.join("canvas")).unwrap();
        fs::write(base.join("canvas/marker"), b"before retire").unwrap();
        let store = fixture.0.join("user.db");
        let db = rusqlite::Connection::open(&store).unwrap();
        db.execute_batch(
            "CREATE TABLE retired_canvases (id TEXT PRIMARY KEY, quarantined_at INTEGER);
            INSERT INTO retired_canvases VALUES ('canvas', NULL);",
        )
        .unwrap();
        supervisor
            .quarantine_after_check("canvas", stopped_fixture)
            .unwrap();
        let complete = || {
            db.query_row(
                "SELECT quarantined_at IS NOT NULL FROM retired_canvases",
                [],
                |row| row.get::<_, bool>(0),
            )
            .unwrap()
        };
        assert!(!complete());
        drop(supervisor); // interrupted after rename, before SQLite
        let supervisor = reopen(&base);
        fs::create_dir(base.join("canvas")).unwrap();
        assert!(supervisor.quarantine("canvas").is_err());
        assert!(!complete());
        assert_eq!(
            fs::read(base.join(".retired/canvas/marker")).unwrap(),
            b"before retire"
        );
        fs::remove_dir(base.join("canvas")).unwrap();
        supervisor
            .quarantine_after_check("canvas", stopped_fixture)
            .unwrap();
        crate::registry::mark_quarantined(&store, "canvas").unwrap();
        assert!(complete());
    }

    #[test]
    fn refuses_unsafe_private_parents_and_unwitnessed_targets() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let fixture = Fixture::new();
        let base = fixture.0.join("canvases");
        let supervisor = Retirement::open(&base).unwrap();
        fs::create_dir(base.join("canvas")).unwrap();
        let outside = fixture.0.join("outside");
        fs::create_dir(&outside).unwrap();
        let archive = base.join(".retired");
        symlink(&outside, &archive).unwrap();
        assert!(supervisor.quarantine("canvas").is_err());
        assert!(base.join("canvas").is_dir() && fs::read_dir(&outside).unwrap().count() == 0);
        fs::remove_file(&archive).unwrap();
        fs::create_dir(&archive).unwrap();
        fs::set_permissions(&archive, fs::Permissions::from_mode(0o750)).unwrap();
        assert!(supervisor.quarantine("canvas").is_err());
        fs::set_permissions(&archive, fs::Permissions::from_mode(0o700)).unwrap();
        fs::create_dir(archive.join("foreign")).unwrap();
        assert!(supervisor.quarantine("foreign").is_err());
        assert!(archive.join("foreign").is_dir());
    }

    #[test]
    fn detects_bind_mounts_and_detached_overlay_backing_without_matching_siblings() {
        let paths = [b"/data/space x/canvas".as_slice()];
        assert!(has_canvas_mount(
            b"1 2 0:1 / /data/space\\040x/canvas/workspace rw - tmpfs tmpfs rw
",
            &paths
        ));
        assert!(has_canvas_mount(
            b"1 2 0:1 / / rw - overlay overlay rw,workdir=/data/space\\040x/canvas/agentroot/work
",
            &paths
        ));
        assert!(!has_canvas_mount(
            b"1 2 0:1 / /data/space\\040x/canvas-other/workspace rw - tmpfs tmpfs rw
",
            &paths
        ));
    }
}
