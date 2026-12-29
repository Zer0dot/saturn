use std::fs::{self, File, OpenOptions};
use std::io::{self, Seek, SeekFrom};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use anyhow::{bail, ensure, Context, Result};

pub const IMAGE: &str = "data-locked.img";
// Linux UAPI (x86_64/aarch64); libc omits this command on glibc.
const F_SETSIG: libc::c_int = 10;
const LEGACY: &str = "data.img";
const STAGE: &str = ".canvas-data-unpublished";
const ATTR: &std::ffi::CStr = c"user.saturn.canvas-volume";

pub struct Image {
    file: File,
    volume: String,
}

impl Image {
    pub fn attach_path(&self) -> PathBuf {
        fd_path(&self.file)
    }

    pub fn stage_path(&self, run: &Path) -> Result<PathBuf> {
        stage_path(run, &self.file, &self.volume)
    }

    pub fn boot_record(&self, boot: &str) -> String {
        format!("{}:{boot}", self.volume)
    }
}

pub fn nonce() -> Result<String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("OS randomness: {e}"))?;
    Ok(hex::encode(bytes))
}

fn stage_id(volume: &str) -> &str {
    volume.rsplit_once(':').unwrap().1
}

fn stage_path(run: &Path, file: &File, volume: &str) -> Result<PathBuf> {
    let metadata = file.metadata()?;
    Ok(run.join(format!(
        "boot-volume-{}-{:x}-{:x}",
        stage_id(volume),
        metadata.dev(),
        metadata.ino()
    )))
}

pub fn cleanup_for_removal(run: &Path, image: Option<&File>) -> Result<()> {
    if let Some(image) = image {
        let dir = stage_path(run, image, &volume(image)?)?;
        crate::bootenv::cleanup_custody(&dir)?;
    }
    Ok(())
}

fn fd_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

fn syscall(result: libc::c_int) -> io::Result<()> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn exclusive(file: &File) -> io::Result<()> {
    // The lock follows this open file description into the forked VM.
    syscall(unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) })
}

fn lock_dir(path: &Path) -> Result<File> {
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)?;
    let meta = dir.metadata()?;
    ensure!(
        meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o022 == 0,
        "data directory must be owned by the launcher user and not writable by others"
    );
    exclusive(&dir).context("another launcher is preparing this data directory")?;
    Ok(dir)
}

fn require_local(file: &File) -> Result<()> {
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    syscall(unsafe { libc::fstatfs(file.as_raw_fd(), &mut stat) })?;
    ensure!(
        matches!(stat.f_type as u32, 0xef53 | 0x58465342 | 0x9123683e),
        "data image requires a local ext4, XFS, or Btrfs filesystem"
    );
    Ok(())
}

fn open_image(path: &Path, write: bool) -> Result<File> {
    let image = OpenOptions::new()
        .read(true)
        .write(write)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = image.metadata()?;
    ensure!(
        meta.is_file()
            && meta.nlink() == 1
            && meta.uid() == unsafe { libc::geteuid() }
            && meta.mode() & 0o077 == 0,
        "data image must be a private, singly linked regular file"
    );
    require_local(&image)?;
    Ok(image)
}

fn volume(file: &File) -> Result<String> {
    let mut bytes = [0u8; 64];
    let size = unsafe {
        libc::fgetxattr(
            file.as_raw_fd(),
            ATTR.as_ptr(),
            bytes.as_mut_ptr().cast(),
            bytes.len(),
        )
    };
    if size < 0 {
        return Err(io::Error::last_os_error()).context("reading data image custody record");
    }
    let value = std::str::from_utf8(&bytes[..size as usize])?;
    let fields: Vec<_> = value.split(':').collect();
    ensure!(
        matches!(fields.as_slice(), ["v1", "fresh" | "legacy", id]
        if id.len() == 32 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))),
        "invalid data image custody record"
    );
    Ok(value.into())
}

fn initialize(dir: &File, legacy: Option<&File>, size_gib: Option<u64>) -> Result<()> {
    require_local(dir)?;
    let root = fd_path(dir);
    let stage = root.join(STAGE);
    if present(&stage)? {
        remove_unpublished(dir, &stage)?;
    }
    fs::DirBuilder::new().mode(0o700).create(&stage)?;
    let stage_fd = File::open(&stage)?;
    let image_path = fd_path(&stage_fd).join(IMAGE);
    let result = (|| -> Result<()> {
        if let Some(source) = legacy {
            let mut target = OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&image_path)?;
            copy_snapshot(source, &mut target)?;
        } else {
            crate::disk::ensure_ext4(&subprocess_path(&stage_fd).join(IMAGE), size_gib)?;
        }
        let image = open_image(&image_path, true)?;
        let kind = if legacy.is_some() { "legacy" } else { "fresh" };
        let value = format!("v1:{kind}:{}", nonce()?);
        syscall(unsafe {
            libc::fsetxattr(
                image.as_raw_fd(),
                ATTR.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                libc::XATTR_CREATE,
            )
        })
        .context("record data image custody")?;
        image.sync_all()?;
        stage_fd.sync_all()?;
        let staged = std::ffi::CString::new(image_path.as_os_str().as_encoded_bytes())?;
        syscall(unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                staged.as_ptr(),
                dir.as_raw_fd(),
                c"data-locked.img".as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        })?;
        dir.sync_all()?;
        Ok(())
    })();
    remove_unpublished(dir, &stage).and(result)
}

fn mount_id(file: &File) -> Result<u64> {
    let mut info: libc::statx = unsafe { std::mem::zeroed() };
    syscall(unsafe {
        libc::statx(
            file.as_raw_fd(),
            c"".as_ptr(),
            libc::AT_EMPTY_PATH,
            libc::STATX_MNT_ID,
            &mut info,
        )
    })?;
    ensure!(
        info.stx_mask & libc::STATX_MNT_ID != 0,
        "cannot identify staging mount"
    );
    Ok(info.stx_mnt_id)
}

fn remove_unpublished(dir: &File, stage: &Path) -> Result<()> {
    let stage_fd = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(stage)?;
    let meta = stage_fd.metadata()?;
    ensure!(
        meta.uid() == unsafe { libc::geteuid() }
            && meta.mode() & 0o777 == 0o700
            && mount_id(dir)? == mount_id(&stage_fd)?,
        "unsafe unpublished image directory"
    );
    let root = fd_path(&stage_fd);
    for entry in fs::read_dir(&root)? {
        ensure!(
            entry?.file_name() == IMAGE,
            "unexpected unpublished image directory contents"
        );
    }
    let image = root.join(IMAGE);
    if present(&image)? {
        let file = open_image(&image, true)?;
        ensure!(
            mount_id(&file)? == mount_id(&stage_fd)?,
            "unpublished image crosses a mount"
        );
        fs::remove_file(&image)?;
    }
    fs::remove_dir(stage)?;
    dir.sync_all()?;
    Ok(())
}

fn copy_snapshot(mut source: &File, target: &mut File) -> Result<()> {
    let fd = source.as_raw_fd();
    // A break request must not kill the launcher or go unnoticed.
    syscall(unsafe { libc::fcntl(fd, F_SETSIG, libc::SIGURG) })?;
    syscall(unsafe { libc::fcntl(fd, libc::F_SETLEASE, libc::F_RDLCK) })
        .context("legacy image cannot be leased; stop all old launchers and offline writers")?;
    let length = source.metadata()?.len();
    target.set_len(length)?;
    let mut next = 0;
    while next < length {
        let data = unsafe { libc::lseek(fd, next as libc::off_t, libc::SEEK_DATA) };
        if data < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ENXIO) {
                break;
            }
            return Err(err).context("finding data in the legacy image");
        }
        let end = unsafe { libc::lseek(fd, data, libc::SEEK_HOLE) };
        ensure!(
            end > data && end as u64 <= length,
            "legacy image changed during snapshot"
        );
        source.seek(SeekFrom::Start(data as u64))?;
        target.seek(SeekFrom::Start(data as u64))?;
        let bytes = (end - data) as u64;
        ensure!(
            io::copy(&mut io::Read::take(&mut source, bytes), target)? == bytes,
            "legacy image changed during snapshot"
        );
        next = end as u64;
    }
    ensure!(
        unsafe { libc::fcntl(fd, libc::F_GETLEASE) } == libc::F_RDLCK,
        "legacy image lease was broken; stop all old launchers and retry"
    );
    // Any late opener can now affect only the original, never the snapshot.
    syscall(unsafe { libc::fcntl(fd, libc::F_SETLEASE, libc::F_UNLCK) })?;
    Ok(())
}

pub fn adopt(path: &Path) -> Result<()> {
    let dir = lock_dir(path)?;
    let root = fd_path(&dir);
    ensure!(
        !present(&root.join(IMAGE))?,
        "a locked data image already exists"
    );
    let source = open_image(&root.join(LEGACY), false).context("opening the original data.img")?;
    initialize(&dir, Some(&source), None)
}

pub fn boot(path: &Path, size_gib: Option<u64>) -> Result<Image> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    let dir = lock_dir(path)?;
    let root = fd_path(&dir);
    let image = root.join(IMAGE);
    if !present(&image)? {
        if present(&root.join(LEGACY))? {
            bail!("legacy data.img found; stop the old launcher and run `saturn recover-canvas-data` before `saturn up`");
        }
        initialize(&dir, None, size_gib)?;
    }
    let file = open_image(&image, true)?;
    exclusive(&file).context("this data image is already in use by another VM or launcher")?;
    let volume = volume(&file)?;
    crate::disk::resize_locked(&file, size_gib)?;
    Ok(Image { file, volume })
}

fn present(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn subprocess_path(dir: &File) -> PathBuf {
    PathBuf::from(format!(
        "/proc/{}/fd/{}",
        std::process::id(),
        dir.as_raw_fd()
    ))
}

pub fn lock_for_removal(path: &Path) -> Result<Option<(File, Option<File>)>> {
    match path.symlink_metadata() {
        Ok(meta) if meta.is_symlink() => return Ok(None),
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let dir = lock_dir(path)?;
    let path = fd_path(&dir).join(IMAGE);
    if !present(&path)? {
        return Ok(Some((dir, None)));
    }
    let file = open_image(&path, true)?;
    exclusive(&file).context("cannot remove a data image still in use")?;
    Ok(Some((dir, Some(file))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::time::{Duration, Instant};

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            // Run against the checkout filesystem, not /tmp (often tmpfs).
            let path = std::env::current_dir()
                .unwrap()
                .join(format!(".custody-test-{}", nonce().unwrap()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn create_private(path: &Path) -> File {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .unwrap()
    }

    fn is_busy(error: &anyhow::Error) -> bool {
        error
            .downcast_ref::<io::Error>()
            .is_some_and(|e| e.kind() == io::ErrorKind::WouldBlock)
    }

    /// Retries a released lock or lease: a child forked by a parallel test
    /// holds copies of our descriptors until its exec closes them.
    fn once_released<T>(attempt: impl Fn() -> Result<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match attempt() {
                Err(error) if is_busy(&error) && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                result => return result.unwrap(),
            }
        }
    }

    #[test]
    fn fresh_image_is_formatted_then_reopened_under_custody() {
        let path = Scratch::new();
        let image = boot(&path.0, Some(1)).unwrap();
        assert!(image.volume.starts_with("v1:fresh:"));
        let mut file = File::open(image.attach_path()).unwrap();
        file.seek(SeekFrom::Start(1024 + 56)).unwrap();
        let mut magic = [0; 2];
        file.read_exact(&mut magic).unwrap();
        assert_eq!(magic, [0x53, 0xef]);
        drop(image);
        once_released(|| boot(&path.0, Some(1)));
    }

    #[test]
    fn offline_snapshot_rejects_legacy_writer_and_preserves_the_original() {
        let path = Scratch::new();
        let original = path.0.join(LEGACY);
        let mut writer = create_private(&original);
        writer.set_len(32 * 1024 * 1024).unwrap();
        writer.seek(SeekFrom::Start(4 * 1024 * 1024)).unwrap();
        writer.write_all(b"original").unwrap();
        writer.sync_all().unwrap();
        assert!(adopt(&path.0).is_err());
        assert!(!path.0.join(IMAGE).exists());
        drop(writer);
        once_released(|| adopt(&path.0));
        let snapshot = once_released(|| boot(&path.0, None));
        assert!(snapshot.volume.starts_with("v1:legacy:"));
        let mut copy = File::open(snapshot.attach_path()).unwrap();
        let old = fs::metadata(&original).unwrap();
        let new = copy.metadata().unwrap();
        assert_ne!(old.ino(), new.ino());
        assert_eq!(old.len(), new.len());
        assert!(new.blocks() * 512 < new.len());
        copy.seek(SeekFrom::Start(4 * 1024 * 1024)).unwrap();
        let mut bytes = [0; 8];
        copy.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"original");
        assert!(boot(&path.0, None).is_err());
        assert!(lock_for_removal(&path.0).is_err());
        drop(snapshot);
        once_released(|| boot(&path.0, None));
    }

    #[test]
    fn retry_reclaims_only_the_unpublished_image_after_an_interrupted_copy() {
        let path = Scratch::new();
        let original = path.0.join(LEGACY);
        create_private(&original)
            .write_all(b"original bytes")
            .unwrap();
        let abandoned = path.0.join(STAGE);
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&abandoned)
            .unwrap();
        create_private(&abandoned.join(IMAGE))
            .write_all(b"abandoned bytes")
            .unwrap();
        once_released(|| adopt(&path.0));
        assert!(!abandoned.exists());
        assert_eq!(fs::read(&original).unwrap(), b"original bytes");
        assert_eq!(fs::read(path.0.join(IMAGE)).unwrap(), b"original bytes");
        assert!(adopt(&path.0).is_err());
    }

    #[test]
    fn nuke_stage_cleanup_uses_only_the_locked_volumes_identity() {
        let path = Scratch::new();
        create_private(&path.0.join(LEGACY));
        once_released(|| adopt(&path.0));
        let image = once_released(|| boot(&path.0, None));
        let run = path.0.join("run");
        let own = image.stage_path(&run).unwrap();
        let sibling = run.join(format!("boot-volume-{}", nonce().unwrap()));
        for dir in [&own, &sibling] {
            crate::bootenv::stage_custody(dir, "fixture").unwrap();
            crate::bootenv::stage(dir, &[("KEY".into(), "private-test-data".into())]).unwrap();
        }
        drop(image);
        let (_dir, image) = once_released(|| lock_for_removal(&path.0)).unwrap();
        cleanup_for_removal(&run, image.as_ref()).unwrap();
        assert!(!own.exists());
        assert!(sibling.join("env.sh").is_file());
    }

    #[test]
    fn guest_attach_path_stays_on_the_locked_inode() {
        let path = Scratch::new();
        create_private(&path.0.join(LEGACY));
        once_released(|| adopt(&path.0));
        let image = once_released(|| boot(&path.0, None));
        image.file.set_len(1 << 30).unwrap();
        let attached = fs::metadata(image.attach_path()).unwrap();
        fs::rename(path.0.join(IMAGE), path.0.join("moved")).unwrap();
        fs::write(path.0.join(IMAGE), b"different inode").unwrap();
        crate::disk::resize_locked(&image.file, Some(1)).unwrap();
        assert_eq!(fs::read(path.0.join(IMAGE)).unwrap(), b"different inode");
        assert_eq!(
            fs::metadata(image.attach_path()).unwrap().ino(),
            attached.ino()
        );
        assert_ne!(
            fs::metadata(path.0.join(IMAGE)).unwrap().ino(),
            attached.ino()
        );
    }
}
