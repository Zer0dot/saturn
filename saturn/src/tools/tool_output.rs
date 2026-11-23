use super::ToolContext;

pub(super) async fn validate_references(
    ctx: &ToolContext<'_>,
    files: &[&str],
) -> Result<(), String> {
    if files.is_empty() {
        return Ok(());
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = ctx;
        Err("workspace output references require the managed Linux filesystem boundary".into())
    }
    #[cfg(target_os = "linux")]
    {
        let root = ctx
            .workspace_dir
            .ok_or("workspace output references require a private workspace")?
            .to_owned();
        if files.len() > 64 || files.iter().any(|file| file.len() > 1024) {
            return Err("too many or oversized workspace output references".into());
        }
        let files: Vec<String> = files.iter().map(|value| (*value).to_owned()).collect();
        let sandbox = ctx.sandbox.clone();
        let protected = ctx.protected_paths.clone();
        super::agent_fs::with_agent_fs_config(&ctx.config.bash, move || {
            for value in files {
                let path = std::path::Path::new(&value);
                let resolved = root.join(path);
                super::protected::validate_tool_path(&sandbox, &protected, &resolved, "returned")?;
                reference(&root, path)?;
            }
            Ok(())
        })
        .await?
    }
}

#[cfg(target_os = "linux")]
fn reference(root: &std::path::Path, path: &std::path::Path) -> Result<(), String> {
    use rustix::fs::{openat2, Mode, OFlags, ResolveFlags, CWD};
    use std::path::Component;

    let relative = if path.is_absolute() {
        path.strip_prefix(root)
            .map_err(|_| "output file must be inside the caller's workspace")?
    } else {
        path
    };
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err("output file must be a regular path inside the caller's workspace".into());
    }
    let root = openat2(
        CWD,
        root,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )
    .map_err(|_| "could not open the caller's workspace")?;
    let file = openat2(
        root,
        relative,
        OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
    )
    .map_err(|_| "could not open the output file inside the caller's workspace")?;
    if !std::fs::File::from(file)
        .metadata()
        .is_ok_and(|metadata| metadata.is_file())
    {
        return Err("output reference must name a regular file".into());
    }
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    #[test]
    fn outputs_must_name_regular_files_in_the_callers_workspace() {
        use std::path::Path;
        let root = tempfile::tempdir().unwrap();
        let own = root.path().join("own");
        let peer = root.path().join("peer.txt");
        std::fs::create_dir(&own).unwrap();
        std::fs::write(own.join("valid.txt"), "valid").unwrap();
        std::fs::write(&peer, "peer").unwrap();
        std::os::unix::fs::symlink(&peer, own.join("peer-link")).unwrap();
        assert!(super::reference(&own, Path::new("valid.txt")).is_ok());
        assert!(super::reference(&own, &own.join("valid.txt")).is_ok());
        for invalid in ["../peer.txt", "missing.txt", "peer-link", "."] {
            assert!(super::reference(&own, Path::new(invalid)).is_err());
        }
        assert!(super::reference(&own, &peer).is_err());
    }
}
