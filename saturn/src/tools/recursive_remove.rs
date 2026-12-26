//! Linux-only: no-follow, no-mount lookups plus kernel containment at unlink.
use super::{agent_fs, protected::ProtectedPaths, ToolContext, ToolOut};
use crate::{approval::rules, db, workspace};
use genai::chat::Tool;
use landlock::{
    AccessFs, CompatLevel, Compatible, PathBeneath, Ruleset, RulesetAttr, RulesetCreatedAttr,
    RulesetStatus,
};
use rustix::fs::{openat2, unlinkat, AtFlags, Dir, Mode, OFlags, ResolveFlags, CWD};
use serde_json::{json, Value};
use std::{
    fs::File,
    io::{self, Error, ErrorKind},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

pub(super) fn tool() -> Tool {
    Tool::new("recursive_remove")
        .with_description("Delete one literal $WS-relative file, symlink or tree. No .. or mounts. Missing OK; errors may leave partial cleanup.")
        .with_schema(json!({"type":"object", "additionalProperties":false,
            "properties":{"path":{"type":"string","minLength":1}}, "required":["path"]}))
}

fn ruleset() -> Result<landlock::RulesetCreated, landlock::RulesetError> {
    Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(AccessFs::RemoveDir | AccessFs::RemoveFile)?
        .create()
}

/// Whether `probe` ever passed. A failure may be brief, so it is not kept.
fn ever_passed(once: &AtomicBool, probe: impl FnOnce() -> bool) -> bool {
    let ok = once.load(Ordering::Relaxed) || probe();
    if ok {
        once.store(true, Ordering::Relaxed);
    }
    ok
}

pub(super) fn available() -> bool {
    static SUPPORTED: AtomicBool = AtomicBool::new(false);
    let probe = || ruleset().is_ok() && base(Path::new("/")).is_ok();
    // SAFETY: geteuid always succeeds and does not modify credentials.
    (super::agent_ns::managed_config().is_some() || unsafe { libc::geteuid() } != 0)
        && ever_passed(&SUPPORTED, probe)
}

fn target(args: &Value) -> Option<PathBuf> {
    if args.as_object()?.len() != 1 {
        return None;
    }
    let raw = args.get("path")?.as_str()?;
    let path = Path::new(raw);
    if raw.contains('\0')
        || path.file_name().is_none()
        || path
            .components()
            .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
    {
        return None;
    }
    Some(path.to_owned())
}

pub(super) async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolOut {
    let relative = target(args).ok_or("Expected one relative path below $WS without '..'")?;
    let id = ctx.agent_id;
    let root = Path::new(&ctx.workspace.root);
    let leaf = Path::new("agents").join(id);
    let ws = root.join(&leaf);
    if !ctx.workspace.enabled
        || ctx.ephemeral_parent_id.is_some()
        || !uuid::Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == id)
        || ctx.workspace_dir != Some(&ws)
        || ctx.shared_dir != Some(&root.join("shared"))
        || root.as_os_str().is_empty()
        || root.components().any(|c| c == Component::ParentDir)
    {
        return Err("Private workspace required".into());
    }
    let guard = workspace::lock_agent_workspace(id).await;
    if !matches!(db::get_agent(ctx.pool, id).await, Ok(Some(a)) if a.status != db::AgentStatus::Terminated && a.ephemeral_parent_id.is_none())
    {
        return Err("Live persistent agent required".into());
    }
    let protected = ctx.protected_paths.clone();
    let sandbox = ctx.sandbox.clone();
    if super::agent_ns::managed_config().is_none()
        && (ctx.config.bash.user.is_some()
            || ctx.config.bash.namespace_pid_file.is_some()
            || ctx.config.bash.namespace_root.is_some())
    {
        return Err("Missing managed filesystem domain".into());
    }
    let root = root.to_owned();
    let (tx, rx) = tokio::sync::oneshot::channel();
    // Landlock is irreversible; never restrict a pooled thread. Keep the
    // lifecycle fence with the worker even if the caller is interrupted.
    let worker = std::thread::Builder::new().spawn(move || {
        let _guard = guard;
        let result = Walk::start(root, leaf, protected, sandbox, &relative);
        let _ = tx.send(result);
    });
    if worker.is_err() {
        return Err("Cannot start cleanup worker".into());
    }
    match rx.await {
        Ok(Ok(())) => Ok(json!({"absent":true})),
        Ok(Err(e)) => Err(format!("Cleanup failed: {e}").into()),
        Err(_) => Err("Cleanup worker failed".into()),
    }
}

fn denied() -> Error {
    Error::new(
        ErrorKind::PermissionDenied,
        "protected or changed workspace path",
    )
}

fn confine(pin: &File) -> io::Result<()> {
    let status = ruleset()
        .and_then(|r| {
            r.add_rule(PathBeneath::new(
                pin,
                AccessFs::RemoveFile | AccessFs::RemoveDir,
            ))
        })
        .and_then(|r| r.restrict_self())
        .map_err(Error::other)?;
    if status.ruleset != RulesetStatus::FullyEnforced {
        return Err(denied());
    }
    Ok(())
}

const SAFE: ResolveFlags = ResolveFlags::NO_XDEV
    .union(ResolveFlags::NO_SYMLINKS)
    .union(ResolveFlags::BENEATH);
const DIR: OFlags = OFlags::DIRECTORY.union(OFlags::CLOEXEC);

fn base(path: &Path) -> io::Result<File> {
    Ok(openat2(
        CWD,
        path,
        DIR | OFlags::PATH,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )?
    .into())
}

fn directory(parent: &File, path: &Path) -> io::Result<File> {
    let path = if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    };
    Ok(openat2(parent, path, DIR | OFlags::PATH, Mode::empty(), SAFE)?.into())
}

fn entry(parent: &File, name: &std::ffi::OsStr) -> io::Result<File> {
    Ok(openat2(
        parent,
        name,
        OFlags::PATH | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
        SAFE,
    )?
    .into())
}

fn verify(pin: &File, current: &File) -> io::Result<()> {
    let a = pin.metadata()?;
    let b = current.metadata()?;
    if (a.dev(), a.ino()) != (b.dev(), b.ino()) {
        return Err(denied());
    }
    Ok(())
}

struct Walk {
    root: PathBuf,
    leaf: PathBuf,
    anchor: File,
    agents: File,
    pin: File,
    protected: ProtectedPaths,
    home: Option<PathBuf>,
}

impl Walk {
    fn start(
        root: PathBuf,
        leaf: PathBuf,
        protected: ProtectedPaths,
        sandbox: super::sandbox::SandboxPolicy,
        relative: &Path,
    ) -> io::Result<()> {
        // The worker overlay above the workspace bind is agent-owned. Pin only
        // the configured root and DB-derived workspace in the trusted core.
        let root = std::path::absolute(root)?;
        let ws = root.join(&leaf);
        if !workspace::protected_ancestry(&root.join("agents"))
            || (sandbox.enabled && !sandbox.allowed_roots.iter().any(|r| ws.starts_with(r)))
            || protected.is_protected_canonical(&ws)
            || protected
                .paths()
                .iter()
                .chain(super::shell_sessions::private_artifact_roots().iter())
                .any(|p| p.starts_with(&ws) || ws.starts_with(p))
        {
            return Err(denied());
        }
        let trusted = base(&root)?;
        let owner = directory(&trusted, &leaf)?;
        agent_fs::with_agent_fs_blocking(None, || {
            let anchor = base(&root)?;
            verify(&trusted, &anchor)?;
            let agents = directory(&anchor, Path::new("agents"))?;
            let pin = directory(&anchor, &leaf)?;
            verify(&owner, &pin)?;
            // SAFETY: -1 queries the calling thread's fsuid without changing it.
            let uid = unsafe { libc::setfsuid(u32::MAX) } as u32;
            if uid == 0 || pin.metadata()?.uid() != uid {
                return Err(denied());
            }
            // Separate layers intersect; rules in one layer would be additive.
            confine(&agents)?;
            confine(&pin)?;
            let walk = Walk {
                root,
                leaf,
                anchor,
                agents,
                pin,
                protected,
                home: std::env::var_os("HOME").map(PathBuf::from),
            };
            walk.remove(relative, None, 0)
        })
        .map_err(Error::other)?
    }

    fn verify_parent(&self, dir: &File, parent: &Path) -> io::Result<()> {
        verify(&self.anchor, &base(&self.root)?)?;
        verify(&self.agents, &directory(&self.anchor, Path::new("agents"))?)?;
        verify(&self.pin, &directory(&self.anchor, &self.leaf)?)?;
        verify(dir, &directory(&self.pin, parent)?)
    }

    fn remove(&self, path: &Path, expected: Option<&File>, depth: usize) -> io::Result<()> {
        let full = self.root.join(&self.leaf).join(path);
        if depth > 128
            || rules::is_state_path(&full, &self.protected, self.home.as_deref())
            || rules::is_credential_store(path)
            || super::shell_sessions::private_artifact_roots()
                .iter()
                .any(|p| p.starts_with(&full))
        {
            return Err(denied());
        }
        let name = path.file_name().ok_or_else(denied)?;
        let parent = path.parent().ok_or_else(denied)?;
        let lookup = || -> io::Result<_> {
            let dir = directory(&self.pin, parent)?;
            if let Some(expected) = expected {
                verify(expected, &dir)?;
            }
            let node = entry(&dir, name)?;
            Ok((dir, node))
        };
        let (dir, node) = match lookup() {
            Err(e) if e.kind() == ErrorKind::NotFound && depth == 0 => return Ok(()),
            other => other?,
        };
        let is_dir = node.metadata()?.is_dir();
        if is_dir {
            let reader = openat2(&node, ".", DIR | OFlags::RDONLY, Mode::empty(), SAFE)?;
            for item in Dir::new(reader)? {
                let item = item?;
                let child = item.file_name().to_bytes();
                if !matches!(child, b"." | b"..") {
                    self.remove(
                        &path.join(std::ffi::OsStr::from_bytes(child)),
                        Some(&node),
                        depth + 1,
                    )?;
                }
            }
        }
        self.verify_parent(&dir, parent)?;
        verify(&node, &entry(&dir, name)?)?;
        let flags = if is_dir {
            AtFlags::REMOVEDIR
        } else {
            AtFlags::empty()
        };
        #[cfg(test)]
        agent_fs::seam::run("before_unlink", &full);
        unlinkat(&dir, name, flags)?;
        self.verify_parent(&dir, parent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_successful_probe_is_remembered() {
        let once = AtomicBool::new(false);
        let answers = [false, false, true, false].map(|now| ever_passed(&once, || now));
        assert_eq!(answers, [false, false, true, true]);
    }

    proptest::proptest! {
        #[test]
        fn private_cleanup_never_accepts_parent_components(a in ".{0,25}", b in ".{0,25}") {
            let path = format!("{a}/../{b}");
            let args = json!({"path":path});
            proptest::prop_assert!(target(&args).is_none());
        }
    }
}
