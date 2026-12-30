//! Guest boot environment, delivered as a sourced file rather than argv/envp.
//!
//! libkrun puts `krun_set_exec`'s argv AND envp on the guest kernel cmdline,
//! which the unprivileged agent can read. So the guest env (secrets included)
//! is staged as a `0600` `export KEY=value` file in a `0700` host dir, and the
//! init preamble sources then unmounts it before any Saturn process starts.

use std::fs;
use std::path::Path;

use anyhow::{bail, Result};

/// Guest path the boot share mounts at; the init preamble sources `env.sh` from
/// here, then unmounts it before exec-ing the entrypoint.
pub const GUEST_BOOT_DIR: &str = "/run/saturn-boot";
/// The env file's basename inside [`GUEST_BOOT_DIR`].
pub const ENV_FILE_NAME: &str = "env.sh";
pub const CLOCK_SYNC_NAME: &str = "clock_sync.py";
/// The Linux data-custody record's basename inside the boot dir.
pub const CUSTODY_FILE: &str = "canvas-custody";
/// Every boot-share file a cleanup must remove.
const STAGED: [&str; 3] = [ENV_FILE_NAME, crate::netcfg::SCRIPT_NAME, CLOCK_SYNC_NAME];
/// Values containing any of these are single-quoted to stay inert.
const SHELL_META: &str = "\"'\\$`()<>|&;*?[]{}~#!";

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
    Some(format!("'{}'", v.replace('\'', "'\\''")))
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
    !v.is_empty()
        && v.chars()
            .all(|c| c.is_ascii_graphic() && !SHELL_META.contains(c))
}

/// Stage the env file for a boot: (re)create `dir` as `0700`, write `env.sh`
/// `0600` inside it (overwriting any prior staging), return the file path. The
/// directory is private on the host and unmounted before guest services start.
pub fn stage(dir: &Path, env: &[(String, String)]) -> Result<std::path::PathBuf> {
    let body = render_env_file(env)?;
    crate::fsutil::ensure_private_dir(dir)?;
    let path = dir.join(ENV_FILE_NAME);
    crate::fsutil::write_private_atomic(&path, body.as_bytes())?;
    Ok(path)
}

/// Stage the guest netcfg script on the boot share (it rides the same share as
/// `env.sh` but carries no secret). Written `0644` — the guest runs it as root
/// during init; there is nothing sensitive to hide from the agent, and the whole
/// share is unmounted before the agent can run anyway.
pub fn stage_netcfg(dir: &Path, script: &str) -> Result<std::path::PathBuf> {
    crate::fsutil::ensure_private_dir(dir)?;
    let path = dir.join(crate::netcfg::SCRIPT_NAME);
    fs::write(&path, script)?;
    Ok(path)
}

pub fn stage_clock_sync(dir: &Path) -> Result<()> {
    crate::fsutil::write_private_atomic(&dir.join(CLOCK_SYNC_NAME), include_bytes!("clock_sync.py"))
}

#[cfg(target_os = "linux")]
pub fn stage_custody(dir: &Path, record: &str) -> Result<()> {
    let parent = dir
        .parent()
        .ok_or_else(|| anyhow::anyhow!("missing boot directory parent"))?;
    fs::create_dir_all(parent)?;
    crate::fsutil::ensure_owner_dir(dir)?;
    crate::fsutil::write_private_atomic(&dir.join(CUSTODY_FILE), record.as_bytes())
}

#[cfg(target_os = "linux")]
pub fn cleanup_custody(dir: &Path) -> Result<()> {
    if crate::fsutil::check_owner_dir(dir)? {
        for name in STAGED.into_iter().chain([CUSTODY_FILE]) {
            let path = dir.join(name);
            for path in [crate::fsutil::temp_path(&path), path] {
                crate::fsutil::remove_if_exists(&path)?;
            }
        }
        fs::remove_dir(dir)?;
    }
    Ok(())
}

/// Delete the staged boot-share files once boot has reached health; best-effort —
/// a fresh `up` rewrites them, and the guest already unmounted its copy.
pub fn cleanup(dir: &Path) {
    for name in STAGED {
        let _ = fs::remove_file(dir.join(name));
    }
    #[cfg(target_os = "linux")]
    if dir.join(CUSTODY_FILE).exists() {
        let _ = cleanup_custody(dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fsutil::scratch;

    fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn renders_exact_export_lines() {
        let body = render_env_file(&env(&[
            ("SATURN_SELFHOST__MANAGED_VM", "true"),
            ("SATURN_SESSION__SECRET", &"aa".repeat(32)),
            ("SATURN_DATABASE__PATH", "/data/state/saturn.db"),
        ]))
        .unwrap();
        assert_eq!(
            body,
            format!(
                "export SATURN_SELFHOST__MANAGED_VM=true\n\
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

    #[test]
    fn dash_sources_quoted_value_verbatim() {
        let note = "Mounted at /data/workspace/docs (read-only) — it's here.".to_string();
        // A literal copy: dropping a char from SHELL_META must fail here.
        let metachars = "'\\$`()<>|&;*?[]{}~#!".chars().map(|c| format!("a{c}b"));
        let values: Vec<String> = std::iter::once(note).chain(metachars).collect();
        let mut pairs = Vec::new();
        let mut printf = String::from("printf '%s\\n'");
        for (i, value) in values.iter().enumerate() {
            pairs.push((format!("K{i}"), value.clone()));
            printf.push_str(&format!(" \"$K{i}\""));
        }
        let body = render_env_file(&pairs).unwrap();
        for (line, (key, _)) in body.lines().zip(&pairs) {
            assert!(line.starts_with(&format!("export {key}='")), "{line}");
        }
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("{body}{printf}"))
            .output()
            .expect("sh must run");
        assert!(out.status.success());
        let printed: Vec<&str> = std::str::from_utf8(&out.stdout).unwrap().lines().collect();
        assert_eq!(printed, values);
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

    #[test]
    fn staged_file_is_0600_in_0700_dir_across_rewrites() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let dir = scratch().join("boot");
        let path = stage(&dir, &env(&[("SATURN_SELFHOST__MANAGED_VM", "true")])).unwrap();
        assert_eq!(mode(&path), 0o600, "env file must be owner-only");
        assert_eq!(mode(&dir), 0o700, "boot dir must be owner-only");
        assert_eq!(path.file_name().unwrap(), ENV_FILE_NAME);
        let path = stage(
            &dir,
            &env(&[
                ("SATURN_SELFHOST__MANAGED_VM", "true"),
                ("VIZ_DB_PATH", "/data/state/viz.db"),
            ]),
        )
        .unwrap();
        assert_eq!(mode(&path), 0o600, "rewrite must keep owner-only perms");
        assert!(fs::read_to_string(&path).unwrap().contains("VIZ_DB_PATH"));
    }

    #[test]
    fn cleanup_removes_every_staged_file_and_is_idempotent() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch().join("boot");
        cleanup(&dir);
        // A boot that never reached health must not leave secrets behind.
        let secrets = env(&[
            ("SATURN_SESSION__SECRET", &"aa".repeat(32)),
            ("SATURN_CREDENTIALS__KEY", &"bb".repeat(32)),
        ]);
        let env_file = stage(&dir, &secrets).unwrap();
        let netcfg = stage_netcfg(&dir, "print('hi')\n").unwrap();
        assert_eq!(netcfg.file_name().unwrap(), crate::netcfg::SCRIPT_NAME);
        assert_eq!(fs::read_to_string(&netcfg).unwrap(), "print('hi')\n");
        stage_clock_sync(&dir).unwrap();
        let clock = dir.join(CLOCK_SYNC_NAME);
        let mode = fs::metadata(&clock).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        cleanup(&dir);
        for path in [env_file, netcfg, clock] {
            assert!(
                !path.exists(),
                "{} must not linger past boot",
                path.display()
            );
        }
        cleanup(&dir);
    }
}
