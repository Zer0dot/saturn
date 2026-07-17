//! Parsing + validation for opt-in `--mount HOST[:GUEST][:ro]` local shares.
//!
//! A share exposes a real host directory inside the guest via virtio-fs so agents
//! work on actual files. Parsing is manual (not clap's `value_delimiter`) because
//! the `:ro` suffix collides with the `HOST:GUEST` separator. Guest paths flow
//! into the guest `/bin/sh -c` init line, so they are single-quote-escaped there;
//! here we reject only what can't be made safe (non-UTF-8, reserved targets).

use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Context, Result};

use crate::runtime::Mount;

/// Where a mount lands when GUEST is omitted: alongside the bash tool's cwd.
const DEFAULT_GUEST_ROOT: &str = "/data/workspace";

/// Guest paths a share must never target: mounting there would hide the `/data`
/// block disk, the root-only state dir, or a kernel/pseudo filesystem. `/data`
/// itself is allowed as an *ancestor* (that's where `/data/workspace` lives), so
/// its interior is not blanket-forbidden — only the sensitive subtrees below are.
const RESERVED_GUEST: &[&str] = &["/", "/data", "/data/state", "/dev", "/proc", "/sys", "/tmp"];

/// Reserved trees whose interior is also off-limits (writing *into* them). `/data`
/// is deliberately excluded — `/data/workspace/...` is the intended home.
const RESERVED_GUEST_TREES: &[&str] = &["/data/state", "/dev", "/proc", "/sys", "/tmp"];

/// Parse one `HOST[:GUEST][:ro]` spec into a validated [`Mount`].
///
/// HOST must exist and be a directory (canonicalized). GUEST, if given, must be
/// absolute; otherwise it defaults to `/data/workspace/<basename-of-HOST>`. A
/// trailing `:ro` segment marks the share read-only. Paths containing `:` are
/// unsupported (like `docker -v`).
pub fn parse_spec(spec: &str) -> Result<Mount> {
    let mut parts: Vec<&str> = spec.split(':').collect();
    let writable = if parts.len() >= 2 && *parts.last().unwrap() == "ro" {
        parts.pop();
        false
    } else {
        true
    };

    let (host_raw, guest_raw) = match parts.as_slice() {
        [h] => (*h, None),
        [h, g] => (*h, Some(*g)),
        _ => bail!(
            "invalid --mount {spec:?}: expected HOST[:GUEST][:ro] \
             (paths containing ':' are unsupported)"
        ),
    };

    if host_raw.is_empty() {
        bail!("invalid --mount {spec:?}: empty host path");
    }
    let host = PathBuf::from(host_raw)
        .canonicalize()
        .with_context(|| format!("--mount host {host_raw:?} does not exist or is unreadable"))?;
    if !host.is_dir() {
        bail!("--mount host {} is not a directory", host.display());
    }

    let guest = match guest_raw {
        Some(g) => {
            let gp = PathBuf::from(g);
            if !gp.is_absolute() {
                bail!("--mount guest path {g:?} must be absolute");
            }
            gp
        }
        None => {
            let base = host.file_name().with_context(|| {
                format!("cannot derive a guest path from host {}", host.display())
            })?;
            Path::new(DEFAULT_GUEST_ROOT).join(base)
        }
    };

    // Interpolated into the guest /bin/sh init line; require UTF-8 so it can be
    // single-quote-escaped safely.
    let Some(guest_str) = guest.to_str() else {
        bail!("--mount guest path {} is not valid UTF-8", guest.display());
    };
    // libkrun ships the init line over the kernel cmdline, whose parser re-splits
    // on double quotes — a literal '"' in a guest path would truncate guest init.
    if guest_str.contains('"') {
        bail!(
            "--mount guest path {} must not contain '\"'",
            guest.display()
        );
    }
    // The guest path is not host-canonicalizable (it doesn't exist yet), and a `..`
    // component would slip past the lexical reserved-path guard below only for the
    // guest kernel to resolve it at mount time — e.g. `/data/x/../state` shadowing
    // the root-only DB dir. Reject it so the guard holds and duplicate detection
    // compares already-normal paths. (`.` is normalized away by `components()`.)
    if guest.components().any(|c| c == Component::ParentDir) {
        bail!(
            "--mount guest path {} must not contain '..' components",
            guest.display()
        );
    }
    if let Some(reason) = reserved_guest_reason(&guest) {
        bail!("--mount guest path {}: {reason}", guest.display());
    }

    Ok(Mount {
        host,
        guest,
        writable,
    })
}

/// Parse the comma-separated `SATURN_MOUNTS` env list. Entries containing `,` are
/// unsupported (use the flag). Empty entries are skipped.
pub fn parse_env_list(raw: &str) -> Result<Vec<Mount>> {
    let mut out = Vec::new();
    for entry in raw.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        out.push(parse_spec(entry)?);
    }
    check_no_duplicate_guests(&out)?;
    Ok(out)
}

/// Reject two shares landing on the same guest path (incl. defaulting collisions).
pub fn check_no_duplicate_guests(mounts: &[Mount]) -> Result<()> {
    let mut seen = std::collections::HashSet::new();
    for m in mounts {
        if !seen.insert(m.guest.as_path()) {
            bail!(
                "duplicate --mount guest path {} (each mount needs a distinct guest path)",
                m.guest.display()
            );
        }
    }
    Ok(())
}

/// POSIX single-quote escaping: wrap in `'…'`, rendering embedded `'` as `'\''`.
/// Neutralizes every shell metacharacter so a host-derived guest path can't inject
/// commands into the guest init line.
pub fn sh_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if c == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

/// Why `guest` may not be a share target, or `None` if it's fine.
fn reserved_guest_reason(guest: &Path) -> Option<String> {
    for f in RESERVED_GUEST {
        let fp = Path::new(f);
        if guest == fp {
            return Some(format!("{f} is a reserved guest path"));
        }
        // GUEST is an ancestor of a reserved path → mounting there would hide it.
        if fp.starts_with(guest) {
            return Some(format!("would shadow the reserved guest path {f}"));
        }
    }
    for f in RESERVED_GUEST_TREES {
        if guest.starts_with(f) {
            return Some(format!("is inside the reserved guest tree {f}"));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    fn scratch() -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("saturn-mounts-test-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    #[test]
    fn host_only_defaults_guest_to_workspace_basename() {
        let root = scratch();
        let host = root.join("myproj");
        std::fs::create_dir_all(&host).unwrap();
        let m = parse_spec(host.to_str().unwrap()).unwrap();
        assert_eq!(m.host, host.canonicalize().unwrap());
        assert_eq!(m.guest, PathBuf::from("/data/workspace/myproj"));
        assert!(m.writable);
    }

    #[test]
    fn host_and_guest_form() {
        let host = scratch();
        let spec = format!("{}:/data/workspace/code", host.to_str().unwrap());
        let m = parse_spec(&spec).unwrap();
        assert_eq!(m.guest, PathBuf::from("/data/workspace/code"));
        assert!(m.writable);
    }

    #[test]
    fn ro_suffix_on_host_only() {
        let root = scratch();
        let host = root.join("docs");
        std::fs::create_dir_all(&host).unwrap();
        let spec = format!("{}:ro", host.to_str().unwrap());
        let m = parse_spec(&spec).unwrap();
        assert_eq!(m.guest, PathBuf::from("/data/workspace/docs"));
        assert!(!m.writable, ":ro must mark the share read-only");
    }

    #[test]
    fn ro_suffix_on_host_and_guest() {
        let host = scratch();
        let spec = format!("{}:/data/workspace/code:ro", host.to_str().unwrap());
        let m = parse_spec(&spec).unwrap();
        assert_eq!(m.guest, PathBuf::from("/data/workspace/code"));
        assert!(!m.writable);
    }

    #[test]
    fn missing_host_is_an_error() {
        let err = parse_spec("/no/such/dir/anywhere-xyz").unwrap_err();
        assert!(err.to_string().contains("does not exist"));
    }

    #[test]
    fn host_must_be_a_directory() {
        let root = scratch();
        let file = root.join("f");
        std::fs::write(&file, b"x").unwrap();
        let err = parse_spec(file.to_str().unwrap()).unwrap_err();
        assert!(err.to_string().contains("not a directory"));
    }

    #[test]
    fn guest_must_be_absolute() {
        let host = scratch();
        let spec = format!("{}:relative/guest", host.to_str().unwrap());
        let err = parse_spec(&spec).unwrap_err();
        assert!(err.to_string().contains("must be absolute"));
    }

    #[test]
    fn three_or_more_colon_segments_rejected() {
        let host = scratch();
        // A path containing ':' produces > 2 segments and is unsupported.
        let spec = format!("{}:/data/workspace/a:b", host.to_str().unwrap());
        let err = parse_spec(&spec).unwrap_err();
        assert!(err.to_string().contains("HOST[:GUEST][:ro]"));
    }

    #[test]
    fn reserved_guest_paths_rejected() {
        let host = scratch();
        for g in ["/", "/data", "/data/state", "/dev", "/proc", "/sys", "/tmp"] {
            let spec = format!("{}:{g}", host.to_str().unwrap());
            assert!(
                parse_spec(&spec).is_err(),
                "guest {g} must be rejected as reserved"
            );
        }
    }

    #[test]
    fn guest_shadowing_reserved_ancestor_rejected() {
        let host = scratch();
        // /data is an ancestor of the reserved /data/state → shadowing.
        let spec = format!("{}:/data", host.to_str().unwrap());
        let err = parse_spec(&spec).unwrap_err().to_string();
        assert!(err.to_lowercase().contains("shadow") || err.contains("reserved"));
    }

    #[test]
    fn guest_inside_reserved_tree_rejected() {
        let host = scratch();
        let spec = format!("{}:/data/state/leak", host.to_str().unwrap());
        let err = parse_spec(&spec).unwrap_err();
        assert!(err.to_string().contains("reserved guest tree"));
    }

    #[test]
    fn guest_with_parent_dir_component_rejected() {
        let host = scratch();
        // A `..` component resolves past the lexical reserved guard at mount time —
        // /data/workspace/../state would land the share on the root-only /data/state.
        for g in [
            "/data/workspace/../state",
            "/data/workspace/../../data/state",
            "/data/x/..",
        ] {
            let spec = format!("{}:{g}", host.to_str().unwrap());
            let err = parse_spec(&spec).unwrap_err().to_string();
            assert!(err.contains("'..'"), "guest {g} must be rejected");
        }
    }

    #[test]
    fn guest_path_with_double_quote_rejected() {
        // A literal '"' would be re-split by the guest kernel cmdline parser,
        // truncating the init script — must be rejected at parse time.
        let host = scratch();
        let spec = format!("{}:/data/workspace/we\"ird", host.to_str().unwrap());
        let err = parse_spec(&spec).unwrap_err();
        assert!(err.to_string().contains('"'));
    }

    #[test]
    fn guest_with_cur_dir_component_is_normalized_and_allowed() {
        let host = scratch();
        // `components()` drops mid-path `.`, so `/data/workspace/./x` is just
        // `/data/workspace/x` — safe, and dedup compares the normal form.
        let spec = format!("{}:/data/workspace/./x", host.to_str().unwrap());
        let m = parse_spec(&spec).unwrap();
        assert_eq!(m.guest, PathBuf::from("/data/workspace/x"));
    }

    #[test]
    fn parent_dir_cannot_shadow_reserved_state_dir() {
        let host = scratch();
        // Regression: this normalizes to /data/state (the DB dir) but is not an
        // exact/ancestor match, so it once slipped past reserved_guest_reason.
        let spec = format!("{}:/data/workspace/../state", host.to_str().unwrap());
        assert!(parse_spec(&spec).is_err());
    }

    #[test]
    fn workspace_subdir_is_allowed() {
        let host = scratch();
        let spec = format!("{}:/data/workspace/ok", host.to_str().unwrap());
        assert!(parse_spec(&spec).is_ok());
    }

    #[test]
    fn env_list_parses_and_rejects_duplicate_guests() {
        let a = scratch();
        let b = scratch();
        let raw = format!(
            "{}:/data/workspace/x, {}:/data/workspace/y",
            a.to_str().unwrap(),
            b.to_str().unwrap()
        );
        assert_eq!(parse_env_list(&raw).unwrap().len(), 2);

        let dup = format!(
            "{}:/data/workspace/same, {}:/data/workspace/same",
            a.to_str().unwrap(),
            b.to_str().unwrap()
        );
        let err = parse_env_list(&dup).unwrap_err();
        assert!(err.to_string().contains("duplicate"));
    }

    #[test]
    fn default_guest_collision_is_a_duplicate() {
        // Two different hosts with the same basename default to the same guest.
        let root_a = scratch();
        let root_b = scratch();
        let ha = root_a.join("proj");
        let hb = root_b.join("proj");
        std::fs::create_dir_all(&ha).unwrap();
        std::fs::create_dir_all(&hb).unwrap();
        let raw = format!("{}, {}", ha.to_str().unwrap(), hb.to_str().unwrap());
        let err = parse_env_list(&raw).unwrap_err();
        assert!(err.to_string().contains("duplicate"));
    }

    #[test]
    fn sh_quote_neutralizes_metacharacters() {
        assert_eq!(sh_quote("/data/workspace/x"), "'/data/workspace/x'");
        assert_eq!(
            sh_quote("/data/workspace/evil;rm -rf $HOME"),
            "'/data/workspace/evil;rm -rf $HOME'"
        );
        // Embedded single quote breaks out and re-enters the quoted run.
        assert_eq!(sh_quote("a'b"), "'a'\\''b'");
    }

    #[test]
    fn hostile_guest_path_parses_but_is_inert_after_quoting() {
        // A path can legally contain shell metacharacters; parsing accepts it and
        // relies on sh_quote at emit time to keep it inert.
        let host = scratch();
        let spec = format!("{}:/data/workspace/x;touch /pwned", host.to_str().unwrap());
        let m = parse_spec(&spec).unwrap();
        let quoted = sh_quote(m.guest.to_str().unwrap());
        assert_eq!(quoted, "'/data/workspace/x;touch /pwned'");
    }
}
