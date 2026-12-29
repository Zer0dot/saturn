//! Pipes selfhost/package/install.sh into bash with a private HOME, a `curl`
//! that serves local files, and a PATH holding only the tools a platform ships.
//! On a Mac the macOS cases run the real system tools and /bin/bash.

use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::OnceLock;

use sha2::{Digest, Sha256};

const SCRIPT: &str = include_str!("../../../selfhost/package/install.sh");
const MAC_APPRUN: &[u8] = include_bytes!("../../../selfhost/package/AppRun-macos");
const MAC_PLIST: &[u8] = include_bytes!("../../../selfhost/package/mac-window/Info.plist");
const MAC_ASSET: &str = "saturn-aarch64-apple.tar.gz";
const BAD_CHECKSUM: &str = "does not match its published checksum";
const LATEST: &str = "https://github.com/Zer0dot/saturn-selfhost/releases/latest/download";
const APP: &str = ".local/share/saturn-selfhost/app";
const ON_MAC: bool = cfg!(target_os = "macos");

/// Shims shared by every test, written once: an executable still open for
/// writing in a concurrently forked child cannot be run.
fn shims() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = scratch("shims");
        let shim = |path: &str, body: &str| {
            let path = dir.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            chmod(&path, 0o755);
        };
        // Like curl, it follows a redirect to plain http unless --proto forbids it.
        shim(
            "curl/curl",
            r#"args="$*"; while [ $# -gt 1 ]; do [ "$1" = -o ] && out=$2; shift; done
case "$HTTP_REDIRECT $args" in "${1##*/} "*"--proto =https "*) exit 1 ;; esac
echo "$1" >>"$DOWNLOADS"; exec cp "$DIST/${1##*/}" "$out""#,
        );
        shim(
            "machine/uname",
            r#"[ "$1" = -s ] && echo "$FAKE_OS" || echo "$FAKE_ARCH""#,
        );
        shim(
            "machine/sysctl",
            r#"[ "$*" = "-n hw.optional.arm64" ] && [ -n "$FAKE_ARM64" ] && echo "$FAKE_ARM64""#,
        );
        shim("machine/sw_vers", r#"echo "$FAKE_MACOS""#);
        shim("machine/id", r#"[ "$*" = -u ] && echo "${FAKE_UID:-501}""#);
        shim(
            "stuck-swap/mv",
            r#"case "$1" in *"$STUCK") exit 1 ;; esac; PATH=${PATH#*:} exec mv "$@""#,
        );
        shim(
            "full-disk/cp",
            r#"case $1 in -R) mkdir -p "$3/Contents/MacOS"; exit 1 ;; esac; PATH=${PATH#*:} exec cp "$@""#,
        );
        if !ON_MAC {
            // Each tool re-enters the host PATH, which may wrap it.
            let host = std::env::var("PATH").unwrap();
            let run = |tool: &str| format!("PATH='{host}' exec {tool}");
            // No sha256sum and no GNU install: a stock Mac may lack both.
            for tool in "chmod cp dirname find grep ln mkdir mktemp mv readlink rm tar".split(' ') {
                shim(&format!("tools/{tool}"), &format!(r#"{} "$@""#, run(tool)));
            }
            for tool in ["sha256sum", "install"] {
                shim(&format!("gnu/{tool}"), &format!(r#"{} "$@""#, run(tool)));
            }
            shim(
                "shasum/shasum",
                &format!(
                    r#"PATH='{host}'; command -v shasum >/dev/null && exec shasum "$@"
[ "$*" = "-a 256" ] || exit 90; exec sha256sum"#
                ),
            );
            shim("fuse/fusermount3", "exit 1");
        }
        dir
    })
}

/// What `| bash` starts: Apple's 3.2 on a Mac.
fn bash() -> PathBuf {
    if ON_MAC {
        return "/bin/bash".into();
    }
    std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join("bash"))
        .find(|path| path.is_file())
        .expect("bash is required on PATH")
}

/// Canonical, because a Mac's temp dir is a symlink and AppRun resolves it.
fn scratch(name: &str) -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    // Not the temp dir: raw tar headers cap a hostile entry's path at 100 bytes.
    let dir = PathBuf::from(format!(
        "/tmp/saturn-install-{}-{n}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

struct Sandbox {
    root: PathBuf,
    /// Shim groups in PATH order.
    path: Vec<PathBuf>,
    env: Vec<(&'static str, String)>,
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Sandbox {
    fn new(groups: &[&str]) -> Self {
        let root = scratch("run");
        for dir in ["home dir", "dist", "tmp"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        Self {
            path: groups.iter().map(|group| shims().join(group)).collect(),
            root,
            env: vec![("SHELL", "/bin/zsh".into())],
        }
    }

    /// The real machine on a Mac, an arm64 macOS 15 look-alike elsewhere.
    fn mac() -> Self {
        if ON_MAC {
            return Self::new(&["curl"]);
        }
        Self::fake_mac("arm64", "1", "15.1")
    }

    fn fake_mac(arch: &str, arm64: &str, macos: &str) -> Self {
        let mut sandbox = Self::new(&["curl", "machine", "shasum", "tools"]);
        sandbox.set("FAKE_OS", "Darwin");
        sandbox.set("FAKE_ARCH", arch);
        sandbox.set("FAKE_ARM64", arm64);
        sandbox.set("FAKE_MACOS", macos);
        sandbox
    }

    #[cfg(target_os = "linux")]
    fn linux(groups: &[&str]) -> Self {
        let mut sandbox = Self::new(&[&["curl", "machine", "gnu", "tools"], groups].concat());
        sandbox.set("FAKE_OS", "Linux");
        sandbox.set("FAKE_ARCH", "x86_64");
        sandbox
    }

    fn set(&mut self, key: &'static str, value: impl Into<String>) {
        self.env.push((key, value.into()));
    }

    fn home(&self) -> PathBuf {
        self.root.join("home dir")
    }

    fn command(&self) -> PathBuf {
        self.home().join(".local/bin/saturn")
    }

    fn publish(&self, asset: &str, bytes: &[u8]) {
        fs::write(self.root.join("dist").join(asset), bytes).unwrap();
        let sums = format!(
            "{}  other.tar.gz\n{}  {asset}\n",
            "0".repeat(64),
            hex::encode(Sha256::digest(bytes))
        );
        fs::write(self.root.join("dist/SHA256SUMS"), sums).unwrap();
    }

    fn run(&self) -> Output {
        self.run_script(SCRIPT)
    }

    fn run_script(&self, script: &str) -> Output {
        let mut path = self.path.clone();
        if ON_MAC {
            path.extend(["/usr/bin", "/bin", "/usr/sbin", "/sbin"].map(PathBuf::from));
        }
        let mut child = Command::new(bash())
            .env_clear()
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .env("HOME", self.home())
            .env("TMPDIR", self.root.join("tmp"))
            .env("DIST", self.root.join("dist"))
            .env("DOWNLOADS", self.root.join("downloads"))
            .env("PATH", std::env::join_paths(path).unwrap())
            .current_dir(&self.root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // A refusal may exit before it has read the whole script.
        let _ = child.stdin.take().unwrap().write_all(script.as_bytes());
        child.wait_with_output().unwrap()
    }

    fn install(&self) -> String {
        let out = self.run();
        assert!(out.status.success(), "{}", transcript(&out));
        String::from_utf8(out.stdout).unwrap()
    }

    fn refuse(&self) -> String {
        let out = self.run();
        assert!(!out.status.success(), "{}", transcript(&out));
        String::from_utf8(out.stderr).unwrap()
    }

    fn downloads(&self) -> String {
        fs::read_to_string(self.root.join("downloads")).unwrap_or_default()
    }

    /// Replaces the published checksums with one line for `asset`.
    fn publish_digest(&self, digest: &str, asset: &str) {
        let sums = self.root.join("dist/SHA256SUMS");
        fs::write(sums, format!("{digest}  {asset}\n")).unwrap();
    }

    /// What the installed command prints for `args`.
    fn saturn(&self, args: &[&str]) -> String {
        let out = Command::new(self.command()).args(args).output().unwrap();
        assert!(out.status.success(), "{}", transcript(&out));
        String::from_utf8(out.stdout).unwrap()
    }

    /// Nothing staged, stranded or left in the temp dir.
    fn assert_clean(&self) {
        let data = self.home().join(APP);
        assert_eq!(names(data.parent().unwrap()), ["app"]);
        assert!(names(&self.root.join("tmp")).is_empty());
    }
}

fn transcript(out: &Output) -> String {
    format!(
        "{}\n{}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .map(|entries| {
            entries
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

/// Every path under `dir` with this file name, not following links.
fn find(dir: &Path, name: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).unwrap().map(Result::unwrap) {
        if entry.file_name() == OsStr::new(name) {
            found.push(entry.path());
        }
        if entry.file_type().unwrap().is_dir() {
            found.extend(find(&entry.path(), name));
        }
    }
    found
}

type Tar = tar::Builder<flate2::write::GzEncoder<Vec<u8>>>;

/// The entry name goes in raw: the tar crate refuses to write a hostile one.
fn add(tar: &mut Tar, kind: tar::EntryType, name: &str, link: &str, data: &[u8], mode: u32) {
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(kind);
    header.set_size(data.len() as u64);
    header.set_mode(mode);
    let old = header.as_old_mut();
    old.name[..name.len()].copy_from_slice(name.as_bytes());
    old.linkname[..link.len()].copy_from_slice(link.as_bytes());
    header.set_cksum();
    tar.append(&header, data).unwrap();
}

fn file(tar: &mut Tar, name: &str, data: &[u8], mode: u32) {
    add(tar, tar::EntryType::Regular, name, "", data, mode);
}

fn link(tar: &mut Tar, name: &str, target: &str) {
    add(tar, tar::EntryType::Symlink, name, target, b"", 0o777);
}

fn archive(build: impl FnOnce(&mut Tar)) -> Vec<u8> {
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut tar = tar::Builder::new(gz);
    build(&mut tar);
    tar.into_inner().unwrap().finish().unwrap()
}

/// A launcher that names its version, or echoes its own path and arguments.
fn launcher(version: &str) -> Vec<u8> {
    format!(
        "#!/bin/sh\n[ \"$*\" = --version ] && echo 'saturn-selfhost {version}' && exit\n\
         printf '%s|' \"$0\" \"$@\"\n"
    )
    .into_bytes()
}

fn mac_tree(tar: &mut Tar, version: &str) {
    file(tar, "saturn/AppRun", MAC_APPRUN, 0o755);
    file(tar, "saturn/bin/saturn", &launcher(version), 0o755);
    file(tar, "saturn/lib/libkrun.1.dylib", b"dylib", 0o755);
    link(tar, "saturn/lib/libkrun.dylib", "libkrun.1.dylib");
    let app = "saturn/libexec/Saturn.app/Contents";
    file(tar, &format!("{app}/Info.plist"), MAC_PLIST, 0o644);
    file(tar, &format!("{app}/MacOS/Saturn"), b"window", 0o755);
}

fn mac_archive(version: &str) -> Vec<u8> {
    archive(|tar| mac_tree(tar, version))
}

#[test]
fn mac_fresh_install_runs_from_the_path_and_from_applications() {
    let mut mac = Sandbox::mac();
    // The window helper has the default location compiled in.
    mac.set("XDG_DATA_HOME", mac.root.join("xdg").to_str().unwrap());
    mac.publish(MAC_ASSET, &mac_archive("1.0.0"));
    let out = mac.install();

    assert_eq!(
        mac.downloads(),
        format!("{LATEST}/{MAC_ASSET}\n{LATEST}/SHA256SUMS\n")
    );
    assert_eq!(mac.saturn(&["--version"]), "saturn-selfhost 1.0.0\n");
    let real = mac.home().join(APP).join("bin/saturn");
    assert_eq!(
        mac.saturn(&["up", "a b"]),
        format!("{}|up|a b|", real.display())
    );
    assert!(!mac.root.join("xdg").exists());
    mac.assert_clean();

    let window = mac.home().join("Applications/Saturn.app");
    assert!(
        out.contains(&format!("→ added {}\n", window.display())),
        "{out}"
    );
    let contents = window.join("Contents");
    assert_eq!(fs::read(contents.join("Info.plist")).unwrap(), MAC_PLIST);
    let helper = fs::metadata(contents.join("MacOS/Saturn")).unwrap();
    assert_ne!(helper.permissions().mode() & 0o111, 0);

    let bin = mac.home().join(".local/bin");
    let bin = bin.display();
    assert!(
        out.contains(&format!(
            "\n  echo 'export PATH=\"{bin}:$PATH\"' >> ~/.zshrc && source ~/.zshrc\n"
        )),
        "{out}"
    );
    let saturn = format!("{bin}/saturn").replace("home dir", "home\\ dir");
    assert!(
        out.contains(&format!("Start Saturn with:  {saturn} up\n")),
        "{out}"
    );
    assert!(out.contains(&format!("'{saturn} --vm up'")), "{out}");
}

/// The NOTE lines about PATH, if any.
fn path_note(out: &str) -> Vec<&str> {
    out.lines()
        .skip_while(|line| !line.contains("not on your PATH"))
        .take_while(|line| !line.is_empty())
        .collect()
}

#[test]
fn mac_path_line_works_when_pasted_into_the_users_shell() {
    for (shell, rc) in [("/bin/zsh", ".zshrc"), ("/bin/bash", ".bash_profile")] {
        let mut mac = Sandbox::mac();
        mac.publish(MAC_ASSET, &mac_archive("1.0.0"));
        mac.set("SHELL", shell);
        mac.set("SATURN_INSTALL_DIR", "own bin");
        mac.set("CDPATH", ".");
        let out = mac.install();
        let note = path_note(&out);
        assert_eq!(note.len(), 2, "{out}");
        let pasted = format!("cd /\n{}\ncommand -v saturn\n", note[1]);
        let pasted = mac.run_script(&pasted);
        let saturn = mac.root.join("own bin/saturn");
        assert_eq!(
            String::from_utf8_lossy(&pasted.stdout),
            format!("{}\n", saturn.display()),
            "{}",
            transcript(&pasted)
        );
        assert!(mac.home().join(rc).exists());
        let start = saturn.display().to_string().replace(' ', "\\ ");
        assert!(out.contains(&format!("with:  {start} up\n")), "{out}");
    }
}

#[test]
fn mac_other_shells_get_no_zsh_or_bash_line() {
    let mut mac = Sandbox::mac();
    mac.publish(MAC_ASSET, &mac_archive("1.0.0"));
    mac.set("SHELL", "/opt/homebrew/bin/fish");
    let out = mac.install();
    let bin = mac.home().join(".local/bin");
    assert_eq!(
        path_note(&out),
        [format!(
            "NOTE: {} is not on your PATH. Add it in your shell's settings.",
            bin.display()
        )]
    );
}

#[test]
fn mac_upgrade_replaces_the_whole_tree_and_stays_quiet_about_path() {
    let mut mac = Sandbox::mac();
    mac.publish(
        MAC_ASSET,
        &archive(|tar| {
            mac_tree(tar, "1.0.0");
            file(tar, "saturn/lib/retired", b"old", 0o644);
            let window = "saturn/libexec/Saturn.app/Contents/retired";
            file(tar, window, b"old", 0o644);
        }),
    );
    mac.set("SHELL", "/bin/bash");
    assert!(mac
        .install()
        .contains(">> ~/.bash_profile && source ~/.bash_profile\n"));
    assert_eq!(find(&mac.home(), "retired").len(), 3);
    // A run killed while unpacking leaves part of another version staged.
    let staged = mac.home().join(APP).with_extension("new").join("lib");
    fs::create_dir_all(&staged).unwrap();
    fs::write(staged.join("retired"), b"older").unwrap();

    mac.publish(MAC_ASSET, &mac_archive("2.0.0"));
    mac.set("SATURN_VERSION", "2.0.0");
    mac.path.push(mac.home().join(".local/bin"));
    let out = mac.install();
    assert!(
        out.ends_with("boots the isolated microVM instead)\n"),
        "{out}"
    );
    assert!(!out.contains("NOTE"), "{out}");
    assert!(out.contains("Start Saturn with:  saturn up\n"), "{out}");
    assert!(
        mac.downloads()
            .contains(&format!("/releases/download/selfhost-v2.0.0/{MAC_ASSET}\n")),
        "{}",
        mac.downloads()
    );
    assert_eq!(mac.saturn(&["--version"]), "saturn-selfhost 2.0.0\n");
    assert!(find(&mac.home(), "retired").is_empty());
    mac.assert_clean();
    let apps = mac.home().join("Applications");
    assert_eq!(names(&apps), ["Saturn.app"]);
    let window = apps.join("Saturn.app");
    assert!(fs::symlink_metadata(&window).unwrap().is_dir());
    assert_eq!(names(&window), ["Contents"]);
}

#[test]
fn mac_leftovers_that_cannot_be_deleted_do_not_block_an_upgrade() {
    let mac = Sandbox::mac();
    mac.publish(MAC_ASSET, &mac_archive("1.0.0"));
    mac.install();
    let app = mac.home().join(APP);
    for leftover in ["new", "old"] {
        let locked = app.with_extension(leftover).join("locked");
        fs::create_dir_all(&locked).unwrap();
        fs::write(locked.join("file"), b"x").unwrap();
        chmod(&locked, 0o555);
    }
    for version in ["2.0.0", "3.0.0"] {
        mac.publish(MAC_ASSET, &mac_archive(version));
        mac.install();
        let installed = mac.saturn(&["--version"]);
        assert_eq!(installed, format!("saturn-selfhost {version}\n"));
        assert!(find(&app, "locked").is_empty());
    }

    for locked in find(app.parent().unwrap(), "locked") {
        chmod(&locked, 0o755);
    }
    mac.install();
    mac.assert_clean();
}

#[test]
fn mac_app_copy_cut_short_is_repaired_by_the_next_run() {
    let mut mac = Sandbox::mac();
    mac.publish(MAC_ASSET, &mac_archive("1.0.0"));
    let apps = mac.home().join("Applications");
    for installed_before in [false, true] {
        mac.path.insert(0, shims().join("full-disk"));
        let out = mac.run();
        assert!(out.status.success(), "{}", transcript(&out));
        assert!(transcript(&out).contains("use the saturn command"));
        // The app from the last good install stays whole.
        assert_eq!(
            names(&apps),
            ["Saturn.app"][..usize::from(installed_before)]
        );
        mac.path.remove(0);
        assert!(mac.install().contains("→ added "));
        assert_eq!(names(&apps), ["Saturn.app"]);
        let plist = apps.join("Saturn.app/Contents/Info.plist");
        assert_eq!(fs::read(plist).unwrap(), MAC_PLIST);
    }
}

#[test]
fn mac_refusals_keep_the_working_install() {
    let outside = "../../../../../../evil-dir";
    let bad: [(&str, &str, Vec<u8>); 7] = [
        (
            "no AppRun (0.3.7 and older)",
            "ERROR: the newest Saturn release came out before this installer and",
            archive(|tar| file(tar, "saturn/bin/saturn", &launcher("2.0.0"), 0o755)),
        ),
        (
            "launcher does not start",
            "does not run on this machine",
            archive(|tar| {
                file(tar, "saturn/AppRun", MAC_APPRUN, 0o755);
                file(tar, "saturn/bin/saturn", b"#!/bin/sh\nexit 3\n", 0o755);
            }),
        ),
        (
            "absolute link",
            "links outside",
            archive(|tar| {
                mac_tree(tar, "2.0.0");
                link(tar, "saturn/lib/x", "/etc/passwd");
            }),
        ),
        (
            "climbing link",
            "links outside",
            archive(|tar| {
                mac_tree(tar, "2.0.0");
                link(tar, "saturn/lib/x", "a/../../../../outside");
            }),
        ),
        (
            "file written through a link",
            "",
            archive(|tar| {
                mac_tree(tar, "2.0.0");
                link(tar, "saturn/lib/x", outside);
                file(tar, "saturn/lib/x/evil", b"x", 0o644);
            }),
        ),
        (
            "launcher replaced by a link",
            "",
            archive(|tar| {
                mac_tree(tar, "2.0.0");
                link(tar, "saturn/bin/saturn", outside);
            }),
        ),
        ("not an archive", "", b"<html>rate limited</html>".to_vec()),
    ];
    let mut mac = Sandbox::mac();
    fs::create_dir(mac.root.join("evil-dir")).unwrap();
    mac.publish(MAC_ASSET, &mac_archive("1.0.0"));
    mac.install();
    let kept = |mac: &Sandbox, case: &str| {
        assert_eq!(
            mac.saturn(&["--version"]),
            "saturn-selfhost 1.0.0\n",
            "{case}"
        );
        assert!(find(&mac.root, "evil").is_empty(), "{case}");
        mac.assert_clean();
    };
    for (case, message, bytes) in &bad {
        mac.publish(MAC_ASSET, bytes);
        let err = mac.refuse();
        assert!(err.contains(message), "{case}: {err}");
        kept(&mac, case);
    }
    mac.publish(MAC_ASSET, &bad[0].2);
    mac.set("SATURN_VERSION", "0.3.7");
    let err = mac.refuse();
    assert!(err.contains("ERROR: Saturn 0.3.7 was released before this installer"));
    assert!(
        err.contains("Set SATURN_VERSION to a newer release"),
        "{err}"
    );
    assert!(!err.contains("newest Saturn release"), "{err}");
    kept(&mac, "a pinned old release");

    let bytes = b"abc";
    mac.publish(MAC_ASSET, bytes);
    let digest = hex::encode(Sha256::digest(bytes));
    let sha1 = "a9993e364706816aba3e25717850c26c9cd0d89d";
    for (case, digest, asset) in [
        ("mismatch", "0".repeat(64).as_str(), MAC_ASSET),
        ("a SHA-1 digest", sha1, MAC_ASSET),
        ("a cut digest", &digest[..60], MAC_ASSET),
        ("another file", &digest, "saturn-aarch64-apple-tar.gz"),
        ("a longer name", &digest, "old saturn-aarch64-apple.tar.gz"),
        (
            "a suffixed name",
            &digest,
            "saturn-aarch64-apple.tar.gz.sig",
        ),
    ] {
        mac.publish_digest(digest, asset);
        let err = mac.refuse();
        assert!(err.contains(BAD_CHECKSUM), "{case}: {err}");
        kept(&mac, case);
    }
}

#[test]
fn mac_failed_step_is_named() {
    let mac = Sandbox::mac();
    let err = mac.refuse();
    let named = "ERROR: install.sh failed (exit 1): curl ";
    assert!(err.contains(named), "{err}");
    assert!(names(&mac.home()).is_empty());
}

#[test]
fn mac_download_redirected_to_plain_http_is_refused() {
    for redirected in [MAC_ASSET, "SHA256SUMS"] {
        let mut mac = Sandbox::mac();
        mac.publish(MAC_ASSET, &mac_archive("1.0.0"));
        mac.set("HTTP_REDIRECT", redirected);
        mac.refuse();
        assert!(!mac.downloads().contains(redirected));
        assert!(!mac.command().exists());
    }
}

#[test]
fn a_version_that_is_not_a_release_number_downloads_nothing() {
    for version in [
        "1/../../../../../evil/repo/releases/download/x",
        "v1.0.0",
        "1.0",
        "1.0.0\nx",
    ] {
        let mut mac = Sandbox::mac();
        mac.publish(MAC_ASSET, &mac_archive("1.0.0"));
        mac.set("SATURN_VERSION", version);
        let err = mac.refuse();
        assert!(err.contains("SATURN_VERSION must look like"), "{err}");
        assert_eq!(mac.downloads(), "");
    }
}

#[test]
fn mac_entries_outside_the_archive_root_never_land_outside() {
    let hostile = |mac: &Sandbox, name: &str| {
        let bytes = archive(|tar| {
            mac_tree(tar, "1.0.0");
            file(tar, name, b"x", 0o644);
        });
        mac.publish(MAC_ASSET, &bytes);
    };
    for name in ["saturn/../evil", "saturn/../../../../../../evil"] {
        let mac = Sandbox::mac();
        hostile(&mac, name);
        mac.refuse();
        assert!(find(&mac.root, "evil").is_empty(), "{name}");
        assert!(!mac.command().exists(), "{name}");
    }
    // Every tar strips the leading slash and keeps the entry inside.
    let mac = Sandbox::mac();
    hostile(&mac, mac.root.join("evil").to_str().unwrap());
    mac.install();
    for path in find(&mac.root, "evil") {
        assert!(path.starts_with(mac.home().join(APP)), "{}", path.display());
    }
}

#[test]
fn mac_interrupted_swap_is_undone_now_or_by_the_next_run() {
    let mut mac = Sandbox::mac();
    mac.publish(MAC_ASSET, &mac_archive("1.0.0"));
    mac.install();
    mac.publish(MAC_ASSET, &mac_archive("2.0.0"));
    mac.path.insert(0, shims().join("stuck-swap"));
    let app = mac.home().join(APP);
    for stuck in ["/app", "/app.new"] {
        // What an earlier run left behind is not what gets restored.
        fs::create_dir_all(app.with_extension("old").join("stale")).unwrap();
        mac.set("STUCK", stuck);
        mac.refuse();
        assert_eq!(mac.saturn(&["--version"]), "saturn-selfhost 1.0.0\n");
        mac.assert_clean();
    }

    mac.path.remove(0);
    fs::rename(&app, app.with_extension("old")).unwrap();
    mac.publish(MAC_ASSET, b"not an archive");
    mac.refuse();
    assert_eq!(mac.saturn(&["--version"]), "saturn-selfhost 1.0.0\n");
    mac.assert_clean();
}

#[test]
fn mac_unsupported_machines_are_refused_before_any_download() {
    for (arch, arm64, macos, message) in [
        ("x86_64", "", "15.1", "needs an Apple Silicon Mac"),
        ("x86_64", "0", "15.1", "needs an Apple Silicon Mac"),
        (
            "arm64",
            "1",
            "13.7.2",
            "needs macOS 14 or later (this is 13.7.2)",
        ),
    ] {
        let mac = Sandbox::fake_mac(arch, arm64, macos);
        let err = mac.refuse();
        assert!(err.contains(message), "{err}");
        assert_eq!(mac.downloads(), "");
        assert!(names(&mac.home()).is_empty());
    }
    let mut root = Sandbox::fake_mac("arm64", "1", "15.1");
    root.publish(MAC_ASSET, &mac_archive("1.0.0"));
    root.set("FAKE_UID", "0");
    let err = root.refuse();
    assert!(err.contains("run this without sudo"), "{err}");
    assert_eq!(root.downloads(), "");
    assert!(names(&root.home()).is_empty());
    // A Rosetta shell on Apple Silicon reports x86_64.
    let rosetta = Sandbox::fake_mac("x86_64", "1", "14.0");
    rosetta.publish(MAC_ASSET, &mac_archive("1.0.0"));
    rosetta.install();
    assert_eq!(rosetta.saturn(&["--version"]), "saturn-selfhost 1.0.0\n");
}

#[test]
#[cfg(not(target_os = "macos"))]
fn mac_missing_tool_is_named_before_any_download() {
    for (group, tool) in [("shasum", "shasum"), ("curl", "curl")] {
        let mut mac = Sandbox::mac();
        mac.path.retain(|dir| !dir.ends_with(group));
        let err = mac.refuse();
        assert!(
            err.contains(&format!("ERROR: {tool} is not on your PATH")),
            "{err}"
        );
        assert_eq!(mac.downloads(), "");
        assert!(names(&mac.home()).is_empty());
    }
}

#[test]
fn mac_reports_another_saturn_on_the_path_and_removes_nothing() {
    for (dir, brew) in [("opt/homebrew/bin", true), ("usr/local/bin", false)] {
        let mut mac = Sandbox::mac();
        let other = mac.root.join(dir).join("saturn");
        fs::create_dir_all(other.parent().unwrap()).unwrap();
        fs::write(&other, "#!/bin/sh\n").unwrap();
        chmod(&other, 0o755);
        mac.path.insert(0, other.parent().unwrap().to_path_buf());
        mac.path.push(mac.home().join(".local/bin"));
        mac.publish(MAC_ASSET, &mac_archive("1.0.0"));
        let out = mac.install();
        assert!(
            out.contains(&format!(
                "another saturn is on your PATH: {}\n",
                other.display()
            )),
            "{out}"
        );
        assert_eq!(out.contains("brew uninstall saturn"), brew, "{out}");
        // The bare name would start the other copy.
        let start = mac.command().display().to_string().replace(' ', "\\ ");
        let start = format!("Start Saturn with:  {start} up\n");
        assert!(out.contains(&start), "{out}");
        assert!(other.exists());
    }
}

#[test]
fn mac_leaves_a_foreign_saturn_app_alone() {
    let mac = Sandbox::mac();
    let plist = mac
        .home()
        .join("Applications/Saturn.app/Contents/Info.plist");
    fs::create_dir_all(plist.parent().unwrap()).unwrap();
    fs::write(&plist, "<string>com.example.saturn</string>").unwrap();
    mac.publish(MAC_ASSET, &mac_archive("1.0.0"));
    let out = mac.run();
    assert!(out.status.success(), "{}", transcript(&out));
    assert!(transcript(&out).contains("different app"));
    assert!(!transcript(&out).contains("→ added"));
    assert_eq!(names(plist.parent().unwrap()), ["Info.plist"]);
    assert_eq!(mac.saturn(&["--version"]), "saturn-selfhost 1.0.0\n");
}

#[test]
fn mac_replaces_a_link_at_the_app_without_following_it() {
    for target in ["gone/Saturn.app", "keg/Saturn.app"] {
        let mac = Sandbox::mac();
        let foreign = mac.root.join("keg/Saturn.app/Contents/Info.plist");
        fs::create_dir_all(foreign.parent().unwrap()).unwrap();
        fs::write(&foreign, "<string>com.example.saturn</string>").unwrap();
        let window = mac.home().join("Applications/Saturn.app");
        // What a killed run leaves behind.
        let staged = window.with_file_name(".saturn-install/Saturn.app/partial");
        fs::create_dir_all(staged).unwrap();
        std::os::unix::fs::symlink(mac.root.join(target), &window).unwrap();
        mac.publish(MAC_ASSET, &mac_archive("1.0.0"));
        assert!(mac.install().contains("→ added "), "{target}");
        assert!(fs::symlink_metadata(&window).unwrap().is_dir(), "{target}");
        let plist = fs::read(window.join("Contents/Info.plist")).unwrap();
        assert_eq!(plist, MAC_PLIST);
        assert_eq!(names(window.parent().unwrap()), ["Saturn.app"]);
        assert_eq!(names(foreign.parent().unwrap()), ["Info.plist"]);
        assert!(!mac.root.join("gone").exists());
    }
}

#[test]
fn a_truncated_download_runs_nothing() {
    let mac = Sandbox::mac();
    mac.publish(MAC_ASSET, &mac_archive("1.0.0"));
    let body = SCRIPT.trim_end();
    assert!(body.ends_with("\n}"));
    for (cut, _) in body.match_indices('\n') {
        mac.run_script(&body[..cut]);
    }
    assert_eq!(mac.downloads(), "");
    assert!(names(&mac.home()).is_empty());
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;

    const ENTRY: &str = include_str!("../../../selfhost/package/saturn.desktop");
    const TARBALL: &str = "saturn-x86_64.tar.gz";
    const APPIMAGE: &str = "saturn-x86_64.AppImage";

    fn tree(tar: &mut Tar, version: &str) {
        let apprun = include_bytes!("../../../selfhost/package/AppRun");
        file(tar, "saturn/AppRun", apprun, 0o755);
        let bin = "saturn/usr/bin/saturn-selfhost";
        file(tar, bin, &launcher(version), 0o755);
        file(tar, "saturn/saturn.svg", b"<svg/>", 0o644);
        file(tar, "saturn/saturn.desktop", ENTRY.as_bytes(), 0o644);
    }

    fn assert_menu_entry(linux: &Sandbox, share: &Path) {
        let entry = fs::read_to_string(share.join("applications/saturn.desktop")).unwrap();
        let exec = format!("Exec=\"{}\"\n", linux.command().display());
        assert!(entry.contains(&exec), "{entry}");
        let icon = share.join("icons/hicolor/scalable/apps/saturn.svg");
        assert_eq!(fs::read(icon).unwrap(), b"<svg/>");
    }

    /// The transcript after the download line, for one install to `bin`.
    fn closing(bin: &Path, place: &str) -> String {
        let bin = bin.display();
        format!(
            "→ installing {place}\n→ verifying\nsaturn-selfhost 1.0.0\n\n\
             NOTE: {bin} is not on your PATH. Add it:\n  export PATH=\"{bin}:$PATH\"\n\n\
             ✓ installed. Start Saturn with:  saturn up\n  \
             (runs natively and downloads its runtime bundle on first start;\n   \
             'saturn --vm up' boots the isolated microVM instead)\n"
        )
    }

    #[test]
    fn tarball_install_and_upgrade() {
        let mut linux = Sandbox::linux(&["fuse"]);
        linux.set("SATURN_FORCE_TARBALL", "1");
        linux.set("XDG_DATA_HOME", linux.root.join("xdg").to_str().unwrap());
        let asset = TARBALL;
        linux.publish(
            asset,
            &archive(|tar| {
                tree(tar, "0.9.0");
                file(tar, "saturn/usr/lib/retired.so", b"old", 0o644);
            }),
        );
        linux.install();
        linux.publish(asset, &archive(|tar| tree(tar, "1.0.0")));
        let out = linux.install();
        let data = linux.root.join("xdg/saturn-selfhost");
        assert_eq!(
            out,
            format!("→ downloading {asset}\n{asset}: OK\n")
                + &closing(
                    linux.command().parent().unwrap(),
                    &format!("tarball layout to {}", data.display())
                )
        );
        let real = data.join("app/usr/bin/saturn-selfhost");
        assert_eq!(linux.saturn(&["up"]), format!("{}|up|", real.display()));
        assert_eq!(names(&data), ["app"]);
        assert!(find(&linux.root.join("xdg"), "retired.so").is_empty());
        assert!(names(&linux.root.join("tmp")).is_empty());
        assert_menu_entry(&linux, &linux.root.join("xdg"));
    }

    fn appimage(version: &str) -> Vec<u8> {
        let extract = format!(
            "#!/bin/sh\nif [ \"$1\" = --appimage-extract ]; then mkdir -p squashfs-root\n\
             case $2 in *.svg) printf '<svg/>' ;; *) printf '%s\\n' '{}' ;; esac \
             >squashfs-root/$2; exit; fi\n",
            ENTRY.trim_end()
        );
        let script = String::from_utf8(launcher(version)).unwrap();
        script.replace("#!/bin/sh\n", &extract).into_bytes()
    }

    #[test]
    fn unverified_download_keeps_the_working_command() {
        for tarball in [true, false] {
            if !tarball && !Path::new("/dev/fuse").exists() {
                eprintln!("skipped: the installer picks the tarball without /dev/fuse");
                continue;
            }
            let mut linux = Sandbox::linux(&["fuse"]);
            let (asset, bytes): (_, fn(&str) -> Vec<u8>) = if tarball {
                linux.set("SATURN_FORCE_TARBALL", "1");
                (TARBALL, |version| archive(|tar| tree(tar, version)))
            } else {
                (APPIMAGE, appimage)
            };
            linux.publish(asset, &bytes("1.0.0"));
            linux.install();
            linux.publish(asset, &bytes("2.0.0"));
            linux.publish_digest(&"0".repeat(64), asset);
            let err = linux.refuse();
            assert!(err.contains(BAD_CHECKSUM), "{err}");
            fs::remove_file(linux.root.join("dist").join(asset)).unwrap();
            let err = linux.refuse();
            assert!(err.contains("install.sh failed (exit 1): curl "), "{err}");
            linux.publish(asset, &bytes("2.0.0"));
            linux.set("HTTP_REDIRECT", "SHA256SUMS");
            linux.refuse();
            assert_eq!(linux.saturn(&["--version"]), "saturn-selfhost 1.0.0\n");
            assert!(names(&linux.root.join("tmp")).is_empty());
        }
    }

    #[test]
    fn root_without_fuse_installs_the_tarball_where_asked() {
        let mut linux = Sandbox::linux(&[]);
        linux.set("FAKE_UID", "0");
        let bin = linux.root.join("own bin");
        linux.set("SATURN_INSTALL_DIR", bin.to_str().unwrap());
        linux.publish(TARBALL, &archive(|tar| tree(tar, "1.0.0")));
        linux.install();
        assert!(linux.downloads().contains(TARBALL));
        assert_eq!(names(&bin), ["saturn"]);
        assert!(!linux.command().exists());
    }

    #[test]
    fn install_from_another_appimages_terminal_ignores_its_appdir() {
        let mut linux = Sandbox::linux(&["fuse"]);
        linux.set("SATURN_FORCE_TARBALL", "1");
        linux.set("APPDIR", "/nonexistent");
        linux.publish(TARBALL, &archive(|tar| tree(tar, "1.0.0")));
        assert!(linux.install().contains("✓ installed."));
        assert_menu_entry(&linux, &linux.home().join(".local/share"));
    }

    #[test]
    fn appimage_install() {
        if !Path::new("/dev/fuse").exists() {
            eprintln!("skipped: the installer picks the tarball without /dev/fuse");
            return;
        }
        let linux = Sandbox::linux(&["fuse"]);
        let asset = APPIMAGE;
        linux.publish(asset, &appimage("1.0.0"));
        let out = linux.install();
        assert_eq!(
            out,
            format!("→ downloading {asset}\n{asset}: OK\n")
                + &closing(
                    linux.command().parent().unwrap(),
                    &format!("AppImage to {}", linux.command().display())
                )
        );
        assert_menu_entry(&linux, &linux.home().join(".local/share"));
        assert!(!linux.home().join(".local/share/saturn-selfhost").exists());

        // Written over, a running command would be corrupted or refuse.
        let running = linux.root.join("running");
        fs::hard_link(linux.command(), &running).unwrap();
        linux.publish(asset, &appimage("2.0.0"));
        linux.install();
        assert_eq!(fs::read(running).unwrap(), appimage("1.0.0"));
        assert_eq!(linux.saturn(&["--version"]), "saturn-selfhost 2.0.0\n");
    }

    #[test]
    fn other_platforms_are_refused_before_any_download() {
        for (os, arch, message) in [
            ("Linux", "aarch64", "aarch64 is not supported yet"),
            (
                "FreeBSD",
                "x86_64",
                "Linux and macOS only (this is FreeBSD)",
            ),
        ] {
            let mut linux = Sandbox::linux(&[]);
            linux.set("FAKE_OS", os);
            linux.set("FAKE_ARCH", arch);
            let err = linux.refuse();
            assert!(err.contains(message), "{err}");
            assert_eq!(linux.downloads(), "");
        }
    }
}
