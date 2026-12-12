use super::Kind;
use crate::{approval::redact, tools::protected::ProtectedPaths};
use rustix::fs::{Dir, Mode, OFlags};
use std::{
    collections::HashSet,
    fs::File,
    io::Read,
    os::unix::fs::MetadataExt,
    path::{Component, Path},
};

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use rustix::fs::{openat2, ResolveFlags, CWD};
    use std::os::fd::AsRawFd;

    pub(super) fn root(workspace: &Path) -> rustix::io::Result<File> {
        openat2(
            CWD,
            workspace,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::NO_SYMLINKS,
        )
        .map(File::from)
    }

    pub(super) fn pin(root: &File, path: &Path) -> rustix::io::Result<File> {
        openat2(
            root,
            path,
            OFlags::PATH | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::NO_XDEV | ResolveFlags::NO_SYMLINKS | ResolveFlags::BENEATH,
        )
        .map(File::from)
    }

    fn fd(pin: &File) -> String {
        format!("/proc/self/fd/{}", pin.as_raw_fd())
    }

    pub(super) fn matches_path(pin: &File, expected: &Path) -> bool {
        std::fs::read_link(fd(pin)).is_ok_and(|p| p == expected)
    }

    pub(super) fn reader(pin: &File) -> std::io::Result<File> {
        File::open(fd(pin))
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use rustix::fs::{fstat, getpath, openat, statat, AtFlags, FileType, CWD};
    use rustix::io::{Errno, Result};
    use std::os::unix::ffi::OsStrExt;

    pub(super) fn root(workspace: &Path) -> Result<File> {
        // Walk one component at a time so NOFOLLOW covers the entire path.
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut dir = openat(CWD, "/", flags, Mode::empty())?;
        for component in workspace.components() {
            if let Component::Normal(part) = component {
                dir = openat(&dir, part, flags, Mode::empty())?;
            }
        }
        Ok(File::from(dir))
    }

    pub(super) fn pin(root: &File, path: &Path) -> Result<File> {
        // Darwin has no openat2. Keep each parent pinned; check the device
        // and inode before and after each single-component, no-follow open.
        let dev = fstat(root)?.st_dev;
        let mut dir = openat(
            root,
            ".",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        for component in path.components() {
            let Component::Normal(part) = component else {
                if component == Component::CurDir {
                    continue;
                }
                return Err(Errno::INVAL);
            };
            let before = statat(&dir, part, AtFlags::SYMLINK_NOFOLLOW)?;
            if before.st_dev != dev {
                return Err(Errno::XDEV);
            }
            let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
            let flags = match FileType::from_raw_mode(before.st_mode) {
                FileType::Directory => flags | OFlags::DIRECTORY,
                FileType::RegularFile if before.st_nlink == 1 => flags,
                _ => return Err(Errno::INVAL),
            };
            dir = openat(&dir, part, flags, Mode::empty())?;
            let after = fstat(&dir)?;
            if after.st_dev != dev
                || after.st_ino != before.st_ino
                || after.st_mode != before.st_mode
            {
                return Err(Errno::INVAL);
            }
        }
        Ok(File::from(dir))
    }

    pub(super) fn matches_path(pin: &File, expected: &Path) -> bool {
        getpath(pin)
            .is_ok_and(|path| Path::new(std::ffi::OsStr::from_bytes(path.as_bytes())) == expected)
    }

    pub(super) fn reader(pin: &File) -> std::io::Result<File> {
        pin.try_clone()
    }
}

const INVALID: &str = "unsupported or inaccessible build inputs";
const LIMIT: &str = "build input limits exceeded";
const MANIFEST: &str = "only standalone Cargo packages without dependencies are supported";
const MAX_FILE: u64 = 512 * 1024;
const MAX_DEPTH: usize = 12;

#[derive(Debug)]
pub(super) struct Inputs {
    pub(super) archive: Vec<u8>,
    root_files: HashSet<String>,
}

impl Inputs {
    pub(super) fn has_file(&self, name: &str) -> bool {
        self.root_files.contains(name)
    }
}

struct Snapshot<'a> {
    archive: tar::Builder<Vec<u8>>,
    paths: HashSet<std::path::PathBuf>,
    root_files: HashSet<String>,
    workspace: &'a Path,
    root: File,
    protected: &'a ProtectedPaths,
    kind: Kind,
    entries: usize,
    files: usize,
    bytes: u64,
}

fn excluded(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    name.starts_with('.')
        || name.chars().any(char::is_control)
        || matches!(
            lower.as_str(),
            "target"
                | "node_modules"
                | "venv"
                | "__pycache__"
                | "env"
                | "env.rs"
                | "env.py"
                | "keys.py"
                | "keys.rs"
        )
        || [
            "config",
            "settings",
            "credential",
            "secret",
            "password",
            "passwd",
            "token",
            "private_key",
            "api_key",
            "apikey",
            "id_rsa",
            "id_ed25519",
            "keyring",
            "auth",
        ]
        .iter()
        .any(|part| lower.contains(part))
        || redact::text(name) != name
}

fn standalone(body: &str) -> bool {
    let Ok(manifest) = body.parse::<toml::Table>() else {
        return false;
    };
    // Positive list excludes workspace inheritance, target-specific dependencies,
    // patches, replacements and unstable manifest features.
    manifest.keys().all(|key| {
        matches!(
            key.as_str(),
            "package"
                | "lib"
                | "bin"
                | "example"
                | "test"
                | "bench"
                | "features"
                | "profile"
                | "lints"
        ) || matches!(
            key.as_str(),
            "dependencies" | "dev-dependencies" | "build-dependencies"
        ) && manifest[key].as_table().is_some_and(toml::Table::is_empty)
    }) && manifest
        .get("package")
        .and_then(toml::Value::as_table)
        .is_some_and(|package| {
            package.get("name").is_some_and(toml::Value::is_str)
                && !package.contains_key("workspace")
                && !package.values().any(toml::Value::is_table)
        })
}

pub(super) fn stage(
    workspace: &Path,
    relative: &Path,
    protected: &ProtectedPaths,
    kind: Kind,
) -> Result<Inputs, &'static str> {
    if !workspace.is_absolute()
        || workspace
            .components()
            .any(|part| part == Component::ParentDir)
        || relative.components().count() > MAX_DEPTH
        || relative.components().any(|part| match part {
            Component::Normal(name) => name.to_str().is_none_or(excluded),
            Component::CurDir => false,
            _ => true,
        })
    {
        return Err(INVALID);
    }
    let root = platform::root(workspace).map_err(|_| INVALID)?;
    let mut snapshot = Snapshot {
        archive: tar::Builder::new(Vec::new()),
        paths: HashSet::new(),
        root_files: HashSet::new(),
        workspace,
        root,
        protected,
        kind,
        entries: 4096,
        files: 512,
        bytes: 8 * 1024 * 1024,
    };
    // Cargo searches ancestors for workspace manifests and build configuration.
    if matches!(kind, Kind::Cargo) {
        let mut ancestor = std::path::PathBuf::new();
        for component in relative.components() {
            let Component::Normal(part) = component else {
                continue;
            };
            for name in ["Cargo.toml", ".cargo"] {
                let candidate = ancestor.join(name);
                if protected.is_protected_canonical(&workspace.join(&candidate))
                    || !matches!(
                        platform::pin(&snapshot.root, &candidate),
                        Err(rustix::io::Errno::NOENT)
                    )
                {
                    return Err(INVALID);
                }
            }
            ancestor.push(part);
        }
    }
    snapshot.visit(relative, Path::new(""), 0)?;
    let out = Inputs {
        archive: snapshot.archive.into_inner().map_err(|_| INVALID)?,
        root_files: snapshot.root_files,
    };
    if matches!(kind, Kind::Cargo) && !out.has_file("Cargo.toml") {
        return Err(MANIFEST);
    }
    Ok(out)
}

impl Snapshot<'_> {
    fn append(&mut self, path: &Path, contents: Option<&[u8]>) -> Result<(), &'static str> {
        // Fixed ustar headers reject overlong names rather than creating extra
        // extension records. With the entry, file and byte limits this is <11 MiB.
        let mut header = tar::Header::new_ustar();
        header.set_uid(0);
        header.set_gid(0);
        header.set_path(path).map_err(|_| INVALID)?;
        if !self.paths.insert(path.to_owned()) {
            return Err(INVALID);
        }
        if contents.is_some() {
            header.set_entry_type(tar::EntryType::Regular);
            header.set_mode(0o644);
            if path.components().count() == 1 {
                self.root_files
                    .insert(path.to_str().ok_or(INVALID)?.to_owned());
            }
        } else {
            header.set_entry_type(tar::EntryType::Directory);
            header.set_mode(0o755);
        }
        let data = contents.unwrap_or_default();
        header.set_size(data.len() as u64);
        header.set_cksum();
        self.archive.append(&header, data).map_err(|_| INVALID)
    }

    // Ignore only inert metadata and outputs. Nested tests/target isn't Cargo's target.
    fn ignorable(&self, name: &str, ty: rustix::fs::FileType, depth: usize) -> bool {
        use rustix::fs::FileType::{Directory, RegularFile};
        match (name, ty) {
            (".gitignore", RegularFile) => true,
            (".git", Directory | RegularFile) | (".saturn-rtk", Directory) => depth == 0,
            ("target", Directory) => depth == 0 && matches!(self.kind, Kind::Cargo),
            ("__pycache__", Directory) => matches!(self.kind, Kind::Python),
            _ => false,
        }
    }

    fn visit(&mut self, relative: &Path, dest: &Path, depth: usize) -> Result<(), &'static str> {
        let expected = self.workspace.join(relative);
        if self.protected.is_protected_canonical(&expected) {
            return Err(INVALID);
        }
        // Start every lookup at the workspace, even after a directory rename.
        // Recheck the pinned absolute path before reading and before staging.
        let path = if relative.as_os_str().is_empty() {
            Path::new(".")
        } else {
            relative
        };
        let pin = platform::pin(&self.root, path).map_err(|_| INVALID)?;
        let meta = pin.metadata().map_err(|_| INVALID)?;
        if !platform::matches_path(&pin, &expected) {
            return Err(INVALID);
        }
        if meta.is_dir() {
            if depth > MAX_DEPTH {
                return Err(LIMIT);
            }
            if depth > 0 {
                self.append(dest, None)?;
            }
            let dir =
                Dir::new(platform::reader(&pin).map_err(|_| INVALID)?).map_err(|_| INVALID)?;
            for entry in dir {
                let entry = entry.map_err(|_| INVALID)?;
                let name = entry.file_name().to_str().map_err(|_| INVALID)?;
                self.entries = self.entries.checked_sub(1).ok_or(LIMIT)?;
                if matches!(name, "." | "..") || self.ignorable(name, entry.file_type(), depth) {
                    continue;
                }
                if excluded(name) || name.contains(['\\', ':']) {
                    return Err(INVALID);
                }
                self.visit(&relative.join(name), &dest.join(name), depth + 1)?;
            }
            return Ok(());
        }
        if depth == 0 || !meta.is_file() || meta.nlink() != 1 {
            return Err(INVALID);
        }
        let name = relative
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(INVALID)?;
        let selected = match self.kind {
            Kind::Python => name.ends_with(".py"),
            Kind::Cargo => {
                name.ends_with(".rs") || depth == 1 && matches!(name, "Cargo.toml" | "Cargo.lock")
            }
        };
        if !selected {
            return Err(INVALID);
        }
        self.files = self.files.checked_sub(1).ok_or(LIMIT)?;
        let limit = self.bytes.min(MAX_FILE);
        if meta.len() > limit {
            return Err(LIMIT);
        }
        let mut body = String::new();
        platform::reader(&pin)
            .map_err(|_| INVALID)?
            .take(limit + 1)
            .read_to_string(&mut body)
            .map_err(|_| INVALID)?;
        if body.len() as u64 > limit {
            return Err(LIMIT);
        }
        self.bytes -= body.len() as u64;
        if !platform::matches_path(&pin, &expected)
            || pin.metadata().map_err(|_| INVALID)?.nlink() != 1
            || body.contains('\0')
            || redact::text(&body) != body
        {
            return Err(INVALID);
        }
        if name == "Cargo.toml" && !standalone(&body) {
            return Err(MANIFEST);
        }
        self.append(dest, Some(body.as_bytes()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::{fs::symlink, net::UnixListener};

    const PACKAGE: &str = "[package]\nname='demo'\nversion='0.1.0'\n";
    fn workspace() -> tempfile::TempDir {
        tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap()
    }

    #[test]
    fn intermediate_links_and_moved_pins_are_not_accepted() {
        let ws = workspace();
        let dir = ws.path().join("nested");
        fs::create_dir(&dir).unwrap();
        let test = dir.join("test.py");
        fs::write(&test, "pass").unwrap();
        symlink(&dir, ws.path().join("alias")).unwrap();
        assert!(stage(
            ws.path(),
            Path::new("alias"),
            &ProtectedPaths::default(),
            Kind::Python
        )
        .is_err());
        let root = platform::root(ws.path()).unwrap();
        let pin = platform::pin(&root, Path::new("nested/test.py")).unwrap();
        assert!(platform::matches_path(&pin, &test));
        fs::rename(&test, dir.join("renamed.py")).unwrap();
        fs::write(&test, "pass").unwrap();
        assert!(!platform::matches_path(&pin, &test));
    }

    #[test]
    fn python_copies_only_permitted_sources_and_is_disposable() {
        let ws = workspace();
        let root = ws.path();
        fs::write(root.join("test_me.py"), "pass").unwrap();
        for cache in ["__pycache__", ".saturn-rtk"] {
            fs::create_dir(root.join(cache)).unwrap();
            fs::write(root.join(cache).join("output"), "cache").unwrap();
        }
        let protected = ProtectedPaths::default();
        let snapshot = stage(root, Path::new(""), &protected, Kind::Python).unwrap();
        fs::write(root.join("test_me.py"), "changed").unwrap();
        assert!(snapshot.has_file("test_me.py"));
        assert!(!snapshot.has_file("./test_me.py"));
        let mut archive = tar::Archive::new(snapshot.archive.as_slice());
        let mut entries = archive.entries().unwrap();
        let mut file = entries.next().unwrap().unwrap();
        assert_eq!(file.path().unwrap().as_ref(), Path::new("test_me.py"));
        assert!(file.header().entry_type().is_file());
        let mut text = String::new();
        file.read_to_string(&mut text).unwrap();
        assert_eq!(text, "pass");
        assert!(entries.next().is_none());
    }

    #[test]
    fn archive_preserves_empty_dirs_and_rejects_ambiguous_or_overlong_paths() {
        let ws = workspace();
        fs::create_dir(ws.path().join("empty")).unwrap();
        let snapshot = || {
            stage(
                ws.path(),
                Path::new(""),
                &ProtectedPaths::default(),
                Kind::Python,
            )
        };
        let inputs = snapshot().unwrap();
        assert!(!inputs.has_file("empty"));
        let mut archive = tar::Archive::new(inputs.archive.as_slice());
        let mut entries = archive.entries().unwrap();
        let entry = entries.next().unwrap().unwrap();
        assert_eq!(entry.path().unwrap().as_ref(), Path::new("empty"));
        assert!(entry.header().entry_type().is_dir());
        assert!(entries.next().is_none());
        for name in [
            "folder\\file.py".to_string(),
            format!("{}.py", "a".repeat(101)),
        ] {
            let file = ws.path().join(name);
            fs::write(&file, "pass").unwrap();
            assert_eq!(snapshot().unwrap_err(), INVALID);
            fs::remove_file(file).unwrap();
        }
    }

    #[test]
    fn passing_python_tests_cannot_mask_omitted_sources_or_fixtures() {
        let ws = workspace();
        let root = ws.path();
        fs::write(
            root.join("test_ok.py"),
            "import unittest\nclass Suite(unittest.TestCase):\n    def test_ok(self): pass",
        )
        .unwrap();
        for name in [
            "test_private.py",
            "test_auth.py",
            ".private.py",
            "credentials.py",
            "fixture.json",
            "pyproject.toml",
        ] {
            let input = root.join(name);
            fs::write(&input, "raise AssertionError").unwrap();
            let protected =
                ProtectedPaths::from_config(&[root.join("test_private.py").display().to_string()]);
            assert_eq!(
                stage(root, Path::new(""), &protected, Kind::Python).unwrap_err(),
                INVALID,
                "{name}"
            );
            fs::remove_file(input).unwrap();
        }
    }

    #[test]
    fn cargo_refuses_missing_test_inputs_and_inherited_configuration() {
        let ws = workspace();
        let project = ws.path().join("one");
        fs::create_dir_all(project.join("tests")).unwrap();
        fs::write(project.join("Cargo.toml"), PACKAGE).unwrap();
        fs::write(project.join("tests/pass.rs"), "#[test] fn passes() {}").unwrap();
        let snapshot = || {
            stage(
                ws.path(),
                Path::new("one"),
                &ProtectedPaths::default(),
                Kind::Cargo,
            )
        };
        assert!(snapshot().is_ok());
        for name in [
            "one/tests/config.rs",
            "one/tests/fixture.csv",
            "one/tests/target/fail.rs",
            "one/.cargo/config.toml",
            ".cargo/config.toml",
            "Cargo.toml",
        ] {
            let input = ws.path().join(name);
            let dir = input.parent().unwrap();
            let new_dir = !dir.exists();
            fs::create_dir_all(dir).unwrap();
            fs::write(&input, "#[test] fn fails() { panic!() }").unwrap();
            assert_eq!(snapshot().unwrap_err(), INVALID, "{name}");
            fs::remove_file(&input).unwrap();
            if new_dir {
                fs::remove_dir(dir).unwrap()
            }
        }
    }

    #[test]
    fn cargo_copies_a_nested_package_without_ancestor_or_sibling_inputs() {
        let ws = workspace();
        let project = ws.path().join("one");
        fs::create_dir_all(project.join("src")).unwrap();
        fs::create_dir(project.join(".git")).unwrap();
        fs::write(project.join(".gitignore"), "/target").unwrap();
        fs::create_dir(project.join("target")).unwrap();
        fs::write(project.join("target/cache"), "").unwrap();
        fs::write(ws.path().join("other.rs"), "").unwrap();
        fs::write(
            project.join("Cargo.toml"),
            format!("{PACKAGE}[dependencies]\n"),
        )
        .unwrap();
        for file in ["src/lib.rs", "build.rs", "Cargo.lock"] {
            fs::write(project.join(file), "").unwrap();
        }
        let snapshot = stage(
            ws.path(),
            Path::new("one"),
            &ProtectedPaths::default(),
            Kind::Cargo,
        )
        .unwrap();
        assert!(snapshot.has_file("Cargo.lock"));
        assert!(!snapshot.has_file("lib.rs"));
        assert!(!snapshot.has_file("src/lib.rs"));
        let mut archive = tar::Archive::new(snapshot.archive.as_slice());
        let mut entries = Vec::new();
        for entry in archive.entries().unwrap() {
            let file = entry.unwrap();
            let path = file.path().unwrap().into_owned();
            assert_eq!(
                file.header().entry_type().is_dir(),
                path == Path::new("src")
            );
            entries.push(path);
        }
        entries.sort();
        assert_eq!(
            entries,
            ["Cargo.lock", "Cargo.toml", "build.rs", "src", "src/lib.rs"]
                .map(std::path::PathBuf::from)
        );
        for extra in [
            "[workspace]",
            "[target.'cfg(unix)'.dependencies]\na='1'",
            "[build-dependencies.a]\npath='../outside'",
            "[dependencies]\na='1'",
        ] {
            fs::write(project.join("Cargo.toml"), format!("{PACKAGE}{extra}")).unwrap();
            assert_eq!(
                stage(
                    ws.path(),
                    Path::new("one"),
                    &ProtectedPaths::default(),
                    Kind::Cargo
                )
                .unwrap_err(),
                MANIFEST
            );
        }
    }

    #[test]
    fn links_special_files_and_oversized_or_sensitive_sources_fail_closed() {
        let ws = workspace();
        let src = ws.path().join("src");
        fs::create_dir(&src).unwrap();
        let file = src.join("test.py");
        let outside = ws.path().join("outside");
        fs::write(&outside, "pass").unwrap();
        let stage_src = || {
            stage(
                ws.path(),
                Path::new("src"),
                &ProtectedPaths::default(),
                Kind::Python,
            )
        };
        symlink(&outside, &file).unwrap();
        assert!(stage_src().is_err());
        fs::remove_file(&file).unwrap();
        fs::hard_link(&outside, &file).unwrap();
        assert!(stage_src().is_err());
        fs::remove_file(&file).unwrap();
        let _socket = UnixListener::bind(&file).unwrap();
        assert!(stage_src().is_err());
        fs::remove_file(&file).unwrap();
        fs::write(&file, "# Authorization: Bearer example1234567890").unwrap();
        assert!(stage_src().is_err());
        File::create(file).unwrap().set_len(MAX_FILE + 1).unwrap();
        assert_eq!(stage_src().unwrap_err(), LIMIT);
    }

    proptest::proptest! {
        #[test]
        fn relative_project_cannot_traverse_or_use_hidden_components(name in "[a-z]{1,12}") {
            let ws = workspace();
            fs::create_dir(ws.path().join(&name)).unwrap();
            fs::create_dir(ws.path().join(format!(".{name}"))).unwrap();
            for project in [format!("{name}/.."), format!(".{name}"), ws.path().join(&name).display().to_string()] {
                proptest::prop_assert!(stage(ws.path(),Path::new(&project),&ProtectedPaths::default(),Kind::Python).is_err());
            }
        }
    }
}
