//! Guest boot environment, delivered as a sourced file rather than argv/envp.
//!
//! libkrun serializes `krun_set_exec`'s argv AND envp onto the guest kernel
//! cmdline. `/proc/cmdline` is world-readable in the guest, so anything passed
//! that way — including `SATURN_SESSION__SECRET` and `SATURN_CREDENTIALS__KEY` —
//! is readable by the unprivileged agent user, defeating the `0700 /data/state`
//! design. Instead we stage the full guest env as an `export KEY=value` file on a
//! `0600` path inside a `0700` dir on the host (tmpfs run dir), hand it to the
//! guest over a dedicated virtio-fs share, and have the init preamble source then
//! unmount it before any Saturn process starts — so no secret ever touches the
//! cmdline and the file is gone from the guest before the agent can run.

use std::fs;
use std::path::Path;

use anyhow::{bail, Result};

/// Guest path the boot share mounts at; the init preamble sources `env.sh` from
/// here, then unmounts it before exec-ing the entrypoint.
pub const GUEST_BOOT_DIR: &str = "/run/saturn-boot";
/// The env file's basename inside [`GUEST_BOOT_DIR`].
pub const ENV_FILE_NAME: &str = "env.sh";

/// Render the guest env list as sourceable `export KEY=value` lines.
///
/// Bare shell words ride unquoted (hex secrets, absolute paths); anything with
/// whitespace or metacharacters is POSIX single-quoted so the guest dash sources
/// it verbatim. A double-quote is rejected outright: the file never emits one, so
/// no value can ever leak onto the kernel cmdline's `"`-splitting transport.
pub fn render_env_file(env: &[(String, String)]) -> Result<String> {
    let mut out = String::new();
    for (k, v) in env {
        if !is_shell_word_key(k) {
            bail!("boot env key {k:?} is not a bare shell identifier");
        }
        let rendered = render_value(v)
            .ok_or_else(|| anyhow::anyhow!("boot env value for {k} is not renderable"))?;
        out.push_str("export ");
        out.push_str(k);
        out.push('=');
        out.push_str(&rendered);
        out.push('\n');
    }
    Ok(out)
}

/// Render one value for `export KEY=<here>`. Bare shell words pass through; other
/// values are POSIX single-quoted (each embedded `'` becomes `'\''`). Returns
/// `None` for values that must never appear: empty, containing a NUL/newline, or
/// containing a double-quote (kept out so the file never emits one).
fn render_value(v: &str) -> Option<String> {
    if v.is_empty() || v.contains('"') || v.contains('\0') || v.contains('\n') {
        return None;
    }
    if is_shell_word_value(v) {
        return Some(v.to_string());
    }
    let mut out = String::with_capacity(v.len() + 2);
    out.push('\'');
    for c in v.chars() {
        if c == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    Some(out)
}

/// A key must be a POSIX-ish env identifier: `[A-Za-z_][A-Za-z0-9_]*`.
fn is_shell_word_key(k: &str) -> bool {
    let mut chars = k.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// A value safe to place after `=` unquoted: printable ASCII with no whitespace
/// and none of the shell metacharacters that would need quoting to stay inert.
fn is_shell_word_value(v: &str) -> bool {
    if v.is_empty() {
        return false;
    }
    v.chars().all(|c| {
        c.is_ascii_graphic()
            && !matches!(
                c,
                '"' | '\''
                    | '\\'
                    | '$'
                    | '`'
                    | '('
                    | ')'
                    | '<'
                    | '>'
                    | '|'
                    | '&'
                    | ';'
                    | '*'
                    | '?'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | '~'
                    | '#'
                    | '!'
            )
    })
}

/// Stage the env file for a boot: (re)create `dir` as `0700`, write `env.sh`
/// `0600` inside it (overwriting any prior staging), return the file path. The
/// dir is a virtio-fs share root, so it holds only this one file.
pub fn stage(dir: &Path, env: &[(String, String)]) -> Result<std::path::PathBuf> {
    let body = render_env_file(env)?;
    fs::create_dir_all(dir)?;
    set_mode(dir, 0o700)?;
    let path = dir.join(ENV_FILE_NAME);
    write_private(&path, body.as_bytes())?;
    Ok(path)
}

/// Stage the guest netcfg script on the boot share (it rides the same share as
/// `env.sh` but carries no secret). Written `0644` — the guest runs it as root
/// during init; there is nothing sensitive to hide from the agent, and the whole
/// share is unmounted before the agent can run anyway.
pub fn stage_netcfg(dir: &Path, script: &str) -> Result<std::path::PathBuf> {
    fs::create_dir_all(dir)?;
    set_mode(dir, 0o700)?;
    let path = dir.join(crate::netcfg::SCRIPT_NAME);
    fs::write(&path, script)?;
    Ok(path)
}

#[cfg(target_os = "linux")]
pub fn stage_custody(dir: &Path, record: &str) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let parent = dir
        .parent()
        .ok_or_else(|| anyhow::anyhow!("missing boot directory parent"))?;
    fs::create_dir_all(parent)?;
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            check_custody_dir(dir)?;
        }
        Err(error) => return Err(error.into()),
    }
    write_private(&dir.join("canvas-custody"), record.as_bytes())
}

#[cfg(target_os = "linux")]
fn check_custody_dir(dir: &Path) -> Result<bool> {
    use std::os::unix::fs::MetadataExt;

    match fs::symlink_metadata(dir) {
        Ok(meta)
            if meta.is_dir()
                && meta.uid() == unsafe { libc::geteuid() }
                && meta.mode() & 0o777 == 0o700 =>
        {
            Ok(true)
        }
        Ok(_) => bail!("unsafe boot custody staging directory"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

#[cfg(target_os = "linux")]
pub fn cleanup_custody(dir: &Path) -> Result<()> {
    if check_custody_dir(dir)? {
        for name in [ENV_FILE_NAME, crate::netcfg::SCRIPT_NAME, "canvas-custody"] {
            match fs::remove_file(dir.join(name)) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        fs::remove_dir(dir)?;
    }
    Ok(())
}

/// Delete the staged boot-share files once boot has reached health; best-effort —
/// a fresh `up` rewrites them, and the guest already unmounted its copy.
pub fn cleanup(dir: &Path) {
    let _ = fs::remove_file(dir.join(ENV_FILE_NAME));
    let _ = fs::remove_file(dir.join(crate::netcfg::SCRIPT_NAME));
    #[cfg(target_os = "linux")]
    if dir.join("canvas-custody").exists() {
        let _ = cleanup_custody(dir);
    }
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> Result<()> {
    Ok(())
}

/// Write `bytes` to `path` `0600` with no umask-readable window: truncate-create
/// at mode `0600`, or set the mode explicitly on a reused file.
#[cfg(unix)]
fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(path)?;
    // create() honors mode only on first creation; force it on a reused file.
    set_mode(path, 0o600)?;
    f.write_all(bytes)?;
    f.sync_all().ok();
    Ok(())
}

#[cfg(not(unix))]
fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    fs::write(path, bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn scratch() -> PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("saturn-bootenv-test-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn renders_exact_export_lines() {
        let body = render_env_file(&env(&[
            ("ROLE", "tenant"),
            ("SATURN_SESSION__SECRET", &"aa".repeat(32)),
            ("SATURN_DATABASE__PATH", "/data/state/saturn.db"),
        ]))
        .unwrap();
        assert_eq!(
            body,
            format!(
                "export ROLE=tenant\n\
                 export SATURN_SESSION__SECRET={}\n\
                 export SATURN_DATABASE__PATH=/data/state/saturn.db\n",
                "aa".repeat(32)
            )
        );
    }

    #[test]
    fn rejects_unrenderable_values() {
        for bad in [
            "a\"b",    // double quote — never emitted
            "",        // empty
            "a\nb",    // newline would break the line-per-export format
            "a\u{0}b", // NUL
        ] {
            let err = render_env_file(&env(&[("K", bad)])).unwrap_err();
            assert!(
                err.to_string().contains("not renderable"),
                "value {bad:?} must be rejected"
            );
        }
    }

    #[test]
    fn single_quotes_values_with_spaces_and_metachars() {
        let note = "Mounted at /data/workspace/docs (read-only), and /x (read-write).";
        let body = render_env_file(&env(&[("SATURN_WORKSPACE__MOUNTS_NOTE", note)])).unwrap();
        assert_eq!(
            body,
            format!("export SATURN_WORKSPACE__MOUNTS_NOTE='{note}'\n"),
            "spaces/parens/commas force POSIX single-quoting"
        );
        assert!(!body.contains('"'), "no value may ever emit a double-quote");
    }

    #[test]
    fn embedded_single_quote_is_posix_escaped() {
        let body = render_env_file(&env(&[("K", "it's a mount")])).unwrap();
        assert_eq!(body, "export K='it'\\''s a mount'\n");
        assert!(!body.contains('"'));
    }

    #[cfg(unix)]
    #[test]
    fn dash_sources_quoted_value_verbatim() {
        let note = "Mounted at /data/workspace/docs (read-only) — it's here.";
        let body = render_env_file(&env(&[("MOUNTS", note)])).unwrap();
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("{body}printf '%s' \"$MOUNTS\""))
            .output()
            .expect("sh must run");
        assert!(out.status.success());
        assert_eq!(String::from_utf8(out.stdout).unwrap(), note);
    }

    #[test]
    fn accepts_hex_and_absolute_paths() {
        assert!(render_env_file(&env(&[
            ("SATURN_CREDENTIALS__KEY", &"bb".repeat(32)),
            ("SATURN_WORKSPACE__ROOT", "/data/workspace"),
            ("VIZ_DB_PATH", "/data/state/viz.db"),
        ]))
        .is_ok());
    }

    #[test]
    fn rejects_non_identifier_keys() {
        for bad in ["1ROLE", "RO LE", "RO-LE", ""] {
            assert!(render_env_file(&env(&[(bad, "v")])).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn staged_file_is_0600_in_0700_dir() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch().join("boot");
        let path = stage(&dir, &env(&[("ROLE", "tenant")])).unwrap();
        let fmode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        let dmode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(fmode, 0o600, "env file must be owner-only");
        assert_eq!(dmode, 0o700, "boot dir must be owner-only");
        assert_eq!(path.file_name().unwrap(), ENV_FILE_NAME);
    }

    #[cfg(unix)]
    #[test]
    fn stage_overwrites_and_stays_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch().join("boot");
        stage(&dir, &env(&[("ROLE", "tenant")])).unwrap();
        let path = stage(
            &dir,
            &env(&[("ROLE", "tenant"), ("VIZ_DB_PATH", "/data/state/viz.db")]),
        )
        .unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "rewrite must keep owner-only perms");
        let body = fs::read_to_string(&path).unwrap();
        assert!(body.contains("VIZ_DB_PATH"));
    }

    #[test]
    fn cleanup_removes_the_env_file() {
        let dir = scratch().join("boot");
        stage(&dir, &env(&[("ROLE", "tenant")])).unwrap();
        cleanup(&dir);
        assert!(!dir.join(ENV_FILE_NAME).exists());
    }

    #[test]
    fn stage_netcfg_writes_the_script_and_cleanup_removes_it() {
        let dir = scratch().join("boot");
        let path = stage_netcfg(&dir, "print('hi')\n").unwrap();
        assert_eq!(path.file_name().unwrap(), crate::netcfg::SCRIPT_NAME);
        assert_eq!(fs::read_to_string(&path).unwrap(), "print('hi')\n");
        // cleanup removes both the env file and the netcfg script.
        stage(&dir, &env(&[("ROLE", "tenant")])).unwrap();
        cleanup(&dir);
        assert!(!path.exists());
        assert!(!dir.join(ENV_FILE_NAME).exists());
    }

    #[test]
    fn cleanup_leaves_no_secrets_after_a_boot_that_never_reached_health() {
        let dir = scratch().join("boot");
        let path = stage(
            &dir,
            &env(&[
                ("SATURN_SESSION__SECRET", &"aa".repeat(32)),
                ("SATURN_CREDENTIALS__KEY", &"bb".repeat(32)),
            ]),
        )
        .unwrap();
        cleanup(&dir);
        assert!(!path.exists(), "staged secrets must not linger past boot");
    }

    #[test]
    fn cleanup_is_idempotent_with_no_staged_file() {
        let dir = scratch().join("boot");
        cleanup(&dir);
        cleanup(&dir);
        assert!(!dir.join(ENV_FILE_NAME).exists());
    }
}
