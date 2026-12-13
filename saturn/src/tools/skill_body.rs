//! Body selection and contained file loading for skill authoring tools.

use super::agent_fs::with_agent_fs;
use serde_json::Value;
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};

pub(crate) const MAX_BODY_FILE_BYTES: u64 = 1024 * 1024;

#[derive(Debug)]
pub(crate) enum BodySource<'a> {
    Unchanged,
    Literal(&'a str),
    File(&'a str),
}

pub(crate) fn select_body_source<'a>(
    args: &'a Value,
    required: bool,
) -> Result<(BodySource<'a>, bool), String> {
    let body = string_arg(args, "body")?;
    let body_file = string_arg(args, "body_file")?;
    if body.is_some() && body_file.is_some() {
        return Err("'body' and 'body_file' are mutually exclusive; provide only one.".into());
    }

    let strip = match args.get("strip_yaml_frontmatter") {
        Some(Value::Bool(v)) => *v,
        Some(Value::Null) | None => false,
        Some(_) => return Err("'strip_yaml_frontmatter' must be a boolean.".into()),
    };

    let source = match (body, body_file) {
        (Some(body), None) => BodySource::Literal(body),
        (None, Some(path)) => BodySource::File(path),
        (None, None) if required => {
            return Err("Exactly one of 'body' or 'body_file' is required.".into())
        }
        (None, None) => BodySource::Unchanged,
        (Some(_), Some(_)) => unreachable!(),
    };
    Ok((source, strip))
}

fn string_arg<'a>(args: &'a Value, name: &str) -> Result<Option<&'a str>, String> {
    match args.get(name) {
        Some(Value::String(v)) => Ok(Some(v)),
        Some(Value::Null) | None => Ok(None),
        Some(_) => Err(format!("'{name}' must be a string.")),
    }
}

pub(crate) async fn resolve_body(
    source: BodySource<'_>,
    strip_yaml_frontmatter: bool,
    workspace_dir: Option<&Path>,
    shared_dir: Option<&Path>,
    fs_user: Option<&str>,
) -> Result<Option<String>, String> {
    let body = match source {
        BodySource::Unchanged => return Ok(None),
        BodySource::Literal(body) => body.to_string(),
        BodySource::File(path) => read_body_file(path, workspace_dir, shared_dir, fs_user).await?,
    };

    if strip_yaml_frontmatter {
        strip_frontmatter(body).map(Some)
    } else {
        Ok(Some(body))
    }
}

pub(super) async fn read_body_file(
    path: &str,
    workspace_dir: Option<&Path>,
    shared_dir: Option<&Path>,
    fs_user: Option<&str>,
) -> Result<String, String> {
    let workspace = workspace_dir.ok_or_else(|| {
        "'body_file' requires an enabled private workspace for the calling agent.".to_string()
    })?;
    let path = path.to_string();
    let workspace = workspace.to_path_buf();
    let shared = shared_dir.map(Path::to_path_buf);
    let display_path = path.clone();
    let read_path = path.clone();
    let result = with_agent_fs(fs_user, move || {
        read_body_file_blocking(&read_path, &workspace, shared.as_deref(), |_| {})
    })
    .await;
    let bytes = result.map_err(|e| format!("Failed to read body file '{display_path}': {e}"))??;
    String::from_utf8(bytes).map_err(|_| format!("Body file '{}' is not valid UTF-8.", path))
}

#[derive(Debug)]
struct BodyRoot {
    path: PathBuf,
    #[cfg(unix)]
    directory: std::fs::File,
}

#[derive(Debug)]
struct BodyRoots {
    workspace: BodyRoot,
    canvas_skills: Option<BodyRoot>,
}

struct RequestedPath<'a> {
    root: &'a BodyRoot,
    components: Vec<OsString>,
    display: PathBuf,
}

impl BodyRoots {
    fn new(workspace: &Path, shared: Option<&Path>) -> Result<Self, String> {
        let workspace = open_body_root(workspace, "calling agent workspace")?;
        let canvas_skills = shared.and_then(|shared| {
            open_body_root(&shared.join("canvas-skills"), "shared canvas-skills root").ok()
        });
        Ok(Self {
            workspace,
            canvas_skills,
        })
    }
}

/// Resolves, opens, validates, and reads a body file under one fs identity.
fn read_body_file_blocking(
    path: &str,
    workspace_dir: &Path,
    shared_dir: Option<&Path>,
    before_open: impl FnOnce(&Path),
) -> Result<Vec<u8>, String> {
    let roots = BodyRoots::new(workspace_dir, shared_dir)?;
    let requested = requested_path(path, &roots)?;
    before_open(&requested.display);
    read_regular_file(&requested, path)
}

pub(super) fn read_contained_file(base: &Path, rel: &Path) -> Result<Vec<u8>, String> {
    let root = open_body_root(base, "include root")?;
    let request = requested_under_root(&root, rel, rel)?;
    read_regular_file(&request, &rel.display().to_string())
}

fn requested_path<'a>(path: &str, roots: &'a BodyRoots) -> Result<RequestedPath<'a>, String> {
    let path = Path::new(path);
    if path.is_absolute() {
        if let Ok(suffix) = path.strip_prefix(&roots.workspace.path) {
            return requested_under_root(&roots.workspace, suffix, path);
        }
        if let Some(root) = roots.canvas_skills.as_ref() {
            if let Ok(suffix) = path.strip_prefix(&root.path) {
                return requested_under_root(root, suffix, path);
            }
        }
    } else {
        return requested_under_root(&roots.workspace, path, path);
    }
    Err(outside_error(&path.display().to_string()))
}

fn requested_under_root<'a>(
    root: &'a BodyRoot,
    suffix: &Path,
    original: &Path,
) -> Result<RequestedPath<'a>, String> {
    let components = normal_suffix_components(suffix)
        .map_err(|_| outside_error(&original.display().to_string()))?;
    Ok(RequestedPath {
        root,
        display: root.path.join(suffix),
        components,
    })
}

fn outside_error(path: &str) -> String {
    format!(
        "Body file '{}' is outside the calling agent workspace and shared canvas-skills tree.",
        path
    )
}

fn normal_suffix_components(path: &Path) -> Result<Vec<OsString>, String> {
    let mut components = Vec::new();
    for component in path.components() {
        match component {
            std::path::Component::Normal(name) => components.push(name.to_os_string()),
            std::path::Component::CurDir => {}
            _ => return Err("path escaped its permitted root".to_string()),
        }
    }
    Ok(components)
}

/// Bind a trusted root before deriving any path from it. The descriptor, not a
/// later pathname lookup, remains the authority for all descendant opens.
#[cfg(unix)]
fn open_body_root(root: &Path, label: &str) -> Result<BodyRoot, String> {
    use std::os::unix::fs::OpenOptionsExt;

    let directory = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(root)
        .map_err(|e| format!("Cannot resolve {label} '{}': {e}", root.display()))?;
    if !directory
        .metadata()
        .map_err(|e| format!("Cannot inspect {label} '{}': {e}", root.display()))?
        .is_dir()
    {
        return Err(format!(
            "Cannot resolve {label} '{}': not a directory",
            root.display()
        ));
    }
    let path = fd_real_path(&directory, root)
        .map_err(|e| format!("Cannot resolve {label} '{}': {e}", root.display()))?;
    Ok(BodyRoot { path, directory })
}

#[cfg(not(unix))]
fn open_body_root(root: &Path, label: &str) -> Result<BodyRoot, String> {
    let path = std::fs::canonicalize(root)
        .map_err(|e| format!("Cannot resolve {label} '{}': {e}", root.display()))?;
    Ok(BodyRoot { path })
}

fn file_error(path: &str, action: &str, error: &std::io::Error) -> String {
    match error.kind() {
        std::io::ErrorKind::NotFound => format!("Body file '{}' does not exist.", path),
        std::io::ErrorKind::PermissionDenied => {
            format!("Body file '{}' is not accessible: permission denied.", path)
        }
        _ => format!("Failed to {action} body file '{}': {error}", path),
    }
}

fn read_regular_file(requested: &RequestedPath<'_>, display_path: &str) -> Result<Vec<u8>, String> {
    #[cfg(unix)]
    {
        let mut directory = requested
            .root
            .directory
            .try_clone()
            .map_err(|_| outside_error(display_path))?;
        let Some((last, parents)) = requested.components.split_last() else {
            return read_open_regular_file(directory, display_path);
        };
        for component in parents {
            directory = open_child_directory(&directory, component)
                .map_err(|_| outside_error(display_path))?;
        }
        let file = open_child_file(&directory, last).map_err(|e| {
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
            ) {
                file_error(display_path, "open", &e)
            } else {
                outside_error(display_path)
            }
        })?;
        read_open_regular_file(file, display_path)
    }

    #[cfg(not(unix))]
    {
        let file = std::fs::File::open(&requested.display)
            .map_err(|e| file_error(display_path, "open", &e))?;
        read_open_regular_file(file, display_path)
    }
}

#[cfg(unix)]
fn open_child_directory(
    parent: &std::fs::File,
    name: &std::ffi::OsStr,
) -> std::io::Result<std::fs::File> {
    open_at(
        parent,
        name,
        libc::O_RDONLY | libc::O_CLOEXEC | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
    )
}

#[cfg(unix)]
fn open_child_file(
    parent: &std::fs::File,
    name: &std::ffi::OsStr,
) -> std::io::Result<std::fs::File> {
    open_at(
        parent,
        name,
        libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
    )
}

#[cfg(unix)]
fn open_at(
    parent: &std::fs::File,
    name: &std::ffi::OsStr,
    flags: libc::c_int,
) -> std::io::Result<std::fs::File> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::{AsRawFd, FromRawFd};

    let name = std::ffi::CString::new(name.as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL path component"))?;
    let fd = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { std::fs::File::from_raw_fd(fd) })
}

fn read_open_regular_file(file: std::fs::File, display_path: &str) -> Result<Vec<u8>, String> {
    let opened_metadata = file
        .metadata()
        .map_err(|e| file_error(display_path, "inspect", &e))?;
    validate_regular_size(Path::new(display_path), &opened_metadata)?;

    let mut bytes = Vec::with_capacity(opened_metadata.len() as usize);
    file.take(MAX_BODY_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| file_error(display_path, "read", &e))?;
    if bytes.len() as u64 > MAX_BODY_FILE_BYTES {
        return Err(format!(
            "Body file '{}' exceeds the {}-byte raw file size limit.",
            display_path, MAX_BODY_FILE_BYTES
        ));
    }
    Ok(bytes)
}

#[cfg(target_os = "linux")]
fn fd_real_path(file: &std::fs::File, _fallback: &Path) -> std::io::Result<PathBuf> {
    use std::os::unix::io::AsRawFd;

    if super::agent_ns::managed_config().is_some() {
        // The core thread has no PID in the private worker procfs. Descendant
        // access is descriptor-relative with NOFOLLOW; only the root label needs a path.
        _fallback.canonicalize()
    } else {
        std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
    }
}

#[cfg(any(target_os = "macos", target_os = "netbsd", target_os = "dragonfly"))]
fn fd_real_path(file: &std::fs::File, _fallback: &Path) -> std::io::Result<PathBuf> {
    use std::ffi::CStr;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::AsRawFd;

    let mut path = [0 as libc::c_char; libc::PATH_MAX as usize];
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, path.as_mut_ptr()) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    let path = unsafe { CStr::from_ptr(path.as_ptr()) }.to_bytes();
    Ok(PathBuf::from(std::ffi::OsStr::from_bytes(path)))
}

#[cfg(all(
    not(target_os = "linux"),
    not(target_os = "macos"),
    not(target_os = "netbsd"),
    not(target_os = "dragonfly")
))]
fn fd_real_path(_file: &std::fs::File, _fallback: &Path) -> std::io::Result<PathBuf> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "descriptor path inspection is unavailable on this platform",
    ))
}

fn validate_regular_size(path: &Path, metadata: &std::fs::Metadata) -> Result<(), String> {
    if !metadata.file_type().is_file() {
        return Err(format!(
            "Body file '{}' is not a regular file.",
            path.display()
        ));
    }
    if metadata.len() > MAX_BODY_FILE_BYTES {
        return Err(format!(
            "Body file '{}' exceeds the {}-byte raw file size limit ({} bytes).",
            path.display(),
            MAX_BODY_FILE_BYTES,
            metadata.len()
        ));
    }
    Ok(())
}

fn strip_frontmatter(body: String) -> Result<String, String> {
    let bytes = body.as_bytes();
    let Some((first, mut offset)) = next_line(bytes, 0) else {
        return Ok(body);
    };
    if first != b"---" {
        return Ok(body);
    }

    while let Some((line, next)) = next_line(bytes, offset) {
        if line == b"---" || line == b"..." {
            return Ok(body[next..].to_string());
        }
        offset = next;
    }
    Err(
        "Body starts with YAML frontmatter ('---') but has no closing '---' or '...' delimiter."
            .into(),
    )
}

fn next_line(bytes: &[u8], start: usize) -> Option<(&[u8], usize)> {
    if start >= bytes.len() {
        return None;
    }
    let relative_end = bytes[start..].iter().position(|b| *b == b'\n');
    let (end, next) = match relative_end {
        Some(i) => (start + i, start + i + 1),
        None => (bytes.len(), bytes.len()),
    };
    let mut line = &bytes[start..end];
    if line.ends_with(b"\r") {
        line = &line[..line.len() - 1];
    }
    Some((line, next))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    #[test]
    fn selection_enforces_create_and_update_contracts() {
        assert!(matches!(
            select_body_source(&json!({"body": "x"}), true).unwrap().0,
            BodySource::Literal("x")
        ));
        assert!(matches!(
            select_body_source(&json!({"body_file": "x"}), true)
                .unwrap()
                .0,
            BodySource::File("x")
        ));
        assert!(select_body_source(&json!({}), true)
            .unwrap_err()
            .contains("Exactly one"));
        assert!(
            select_body_source(&json!({"body": "x", "body_file": "y"}), true)
                .unwrap_err()
                .contains("mutually exclusive")
        );
        assert!(matches!(
            select_body_source(&json!({}), false).unwrap().0,
            BodySource::Unchanged
        ));
        assert!(select_body_source(&json!({"body": 1}), false)
            .unwrap_err()
            .contains("must be a string"));
        assert!(
            select_body_source(&json!({"strip_yaml_frontmatter": "yes"}), false)
                .unwrap_err()
                .contains("must be a boolean")
        );
    }

    #[test]
    fn stripping_preserves_exact_remaining_text_and_newlines() {
        let cases = [
            ("---\na: b\n---\n# Body\n", "# Body\n"),
            ("---\r\na: b\r\n...\r\n# Body\r\n", "# Body\r\n"),
            ("---\na: b\n---", ""),
            ("---\n---\n\nbody", "\nbody"),
            ("not frontmatter\n---\nbody", "not frontmatter\n---\nbody"),
            (" ---\na: b\n---\nbody", " ---\na: b\n---\nbody"),
            ("", ""),
        ];
        for (input, expected) in cases {
            assert_eq!(strip_frontmatter(input.to_string()).unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn stripping_applies_to_literal_source_and_unchanged_stays_none() {
        let body = resolve_body(
            BodySource::Literal("---\na: b\n---\nbody\n"),
            true,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(body.as_deref(), Some("body\n"));
        assert!(resolve_body(BodySource::Unchanged, true, None, None, None)
            .await
            .unwrap()
            .is_none());
    }

    #[test]
    fn stripping_rejects_unclosed_leading_frontmatter() {
        for input in ["---", "---\n", "---\na: b", "---\r\na: b\r\n"] {
            assert!(strip_frontmatter(input.to_string())
                .unwrap_err()
                .contains("no closing"));
        }
    }

    #[tokio::test]
    async fn relative_and_contained_absolute_files_load() {
        let ws = TempDir::new().unwrap();
        std::fs::write(ws.path().join("body.md"), b"literal\nbytes\n").unwrap();
        for path in [
            "body.md".to_string(),
            ws.path().join("body.md").display().to_string(),
        ] {
            let body = read_body_file(&path, Some(ws.path()), None, None)
                .await
                .unwrap();
            assert_eq!(body.as_bytes(), b"literal\nbytes\n");
        }
    }

    #[tokio::test]
    async fn shared_canvas_skills_is_the_only_shared_source_root() {
        let ws = TempDir::new().unwrap();
        let shared = TempDir::new().unwrap();
        let allowed = shared.path().join("canvas-skills/skills/a/SKILL.md");
        std::fs::create_dir_all(allowed.parent().unwrap()).unwrap();
        std::fs::write(&allowed, "shared").unwrap();
        let other = shared.path().join("private.txt");
        std::fs::write(&other, "secret").unwrap();

        assert_eq!(
            read_body_file(
                &allowed.display().to_string(),
                Some(ws.path()),
                Some(shared.path()),
                None
            )
            .await
            .unwrap(),
            "shared"
        );
        assert!(read_body_file(
            &other.display().to_string(),
            Some(ws.path()),
            Some(shared.path()),
            None
        )
        .await
        .unwrap_err()
        .contains("outside"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinked_shared_source_root_is_rejected() {
        use std::os::unix::fs::symlink;

        let ws = TempDir::new().unwrap();
        let shared = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let source = outside.path().join("SKILL.md");
        std::fs::write(&source, "outside").unwrap();
        symlink(outside.path(), shared.path().join("canvas-skills")).unwrap();

        assert!(read_body_file(
            &source.display().to_string(),
            Some(ws.path()),
            Some(shared.path()),
            None
        )
        .await
        .unwrap_err()
        .contains("outside"));
    }

    #[tokio::test]
    async fn external_existing_and_missing_absolute_paths_are_equally_rejected() {
        let ws = TempDir::new().unwrap();
        let external = TempDir::new().unwrap();
        let existing = external.path().join("existing.md");
        let missing = external.path().join("missing.md");
        std::fs::write(&existing, "outside").unwrap();

        for path in [&existing, &missing] {
            let error = read_body_file(&path.display().to_string(), Some(ws.path()), None, None)
                .await
                .unwrap_err();
            assert!(error.contains("outside"), "{error}");
            assert!(!error.contains("does not exist"), "{error}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn intermediate_symlink_replays_escaping_suffix_without_target_oracle() {
        use std::os::unix::fs::symlink;

        let parent = TempDir::new().unwrap();
        let ws = parent.path().join("ws");
        let outside = parent.path().join("outside");
        std::fs::create_dir(&ws).unwrap();
        std::fs::create_dir_all(ws.join("inner")).unwrap();
        std::fs::create_dir(&outside).unwrap();
        symlink("inner", ws.join("alias")).unwrap();
        symlink("../../outside", ws.join("inner/leak")).unwrap();
        std::fs::write(outside.join("existing.md"), "outside").unwrap();

        for path in ["alias/leak/existing.md", "alias/leak/missing.md"] {
            let error = read_body_file(path, Some(&ws), None, None)
                .await
                .unwrap_err();
            assert_eq!(error, outside_error(path));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn external_relative_symlink_targets_do_not_reveal_target_existence() {
        use std::os::unix::fs::symlink;

        let parent = TempDir::new().unwrap();
        let ws = parent.path().join("ws");
        let outside = parent.path().join("outside");
        std::fs::create_dir(&ws).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("existing.md"), "outside").unwrap();
        let link = ws.join("link.md");

        for target in ["../outside/existing.md", "../outside/missing.md"] {
            symlink(target, &link).unwrap();
            let error = read_body_file("link.md", Some(&ws), None, None)
                .await
                .unwrap_err();
            assert_eq!(error, outside_error("link.md"));
            std::fs::remove_file(&link).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn descriptor_bound_root_survives_a_root_swap() {
        use std::os::unix::fs::symlink;

        let parent = TempDir::new().unwrap();
        let workspace = parent.path().join("workspace");
        let shared = parent.path().join("shared");
        let outside = parent.path().join("outside");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::create_dir_all(shared.join("canvas-skills/skills/inside")).unwrap();
        std::fs::create_dir_all(outside.join("skills/inside")).unwrap();
        std::fs::write(shared.join("canvas-skills/skills/inside/body.md"), "inside").unwrap();
        std::fs::write(outside.join("skills/inside/body.md"), "outside").unwrap();
        let source = shared.join("canvas-skills/skills/inside/body.md");
        let canvas = shared.join("canvas-skills");
        let old_canvas = shared.join("canvas-skills-original");

        let body = read_body_file_blocking(
            &source.display().to_string(),
            &workspace,
            Some(&shared),
            |_| {
                std::fs::rename(&canvas, &old_canvas).unwrap();
                symlink(&outside, &canvas).unwrap();
            },
        )
        .unwrap();
        assert_eq!(body, b"inside", "the swapped external root was not trusted");
    }

    #[cfg(unix)]
    #[test]
    fn swapped_intermediate_external_existing_and_dangling_are_indistinguishable() {
        use std::os::unix::fs::symlink;

        let parent = TempDir::new().unwrap();
        let workspace = parent.path().join("workspace");
        let outside = parent.path().join("outside");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("existing.md"), "outside").unwrap();

        let mut errors = Vec::new();
        for name in ["existing.md", "missing.md"] {
            std::fs::create_dir(workspace.join("middle")).unwrap();
            let path = format!("middle/{name}");
            let error = read_body_file_blocking(&path, &workspace, None, |_| {
                std::fs::remove_dir(workspace.join("middle")).unwrap();
                symlink(&outside, workspace.join("middle")).unwrap();
            })
            .unwrap_err();
            errors.push(error);
            std::fs::remove_file(workspace.join("middle")).unwrap();
        }
        assert!(errors.iter().all(|error| error.contains("outside")));
        assert!(errors.iter().all(|error| !error.contains("does not exist")));
    }

    #[cfg(unix)]
    #[test]
    fn fifo_open_is_nonblocking_and_rejected_as_nonregular() {
        use std::ffi::CString;
        use std::os::unix::fs::OpenOptionsExt;

        let ws = TempDir::new().unwrap();
        let fifo = ws.path().join("body.md");
        let fifo_c = CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);

        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(&fifo)
            .unwrap();
        let metadata = file.metadata().unwrap();
        let error = validate_regular_size(&fifo, &metadata).unwrap_err();
        assert!(error.contains("not a regular file"), "{error}");
    }

    #[cfg(all(target_os = "linux", unix))]
    #[tokio::test]
    async fn blocking_body_resolution_uses_the_agent_filesystem_identity() {
        if unsafe { libc::geteuid() } != 0 {
            return;
        }

        let ws = TempDir::new().unwrap();
        let path = ws.path().join("body.md");
        std::fs::write(&path, "body").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(ws.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let workspace = ws.path().to_path_buf();

        let body = with_agent_fs(Some("nobody"), move || {
            let fsuid = unsafe { libc::setfsuid(u32::MAX) } as u32;
            unsafe { libc::setfsuid(fsuid) };
            assert_ne!(fsuid, 0, "body resolution must run after fsuid switch");
            read_body_file_blocking("body.md", &workspace, None, |_| {})
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(body, b"body");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn traversal_and_symlink_escapes_are_rejected() {
        use std::os::unix::fs::symlink;

        let parent = TempDir::new().unwrap();
        let ws_path = parent.path().join("ws");
        std::fs::create_dir(&ws_path).unwrap();
        let outside = parent.path().join("outside.md");
        std::fs::write(&outside, "outside").unwrap();
        symlink(&outside, ws_path.join("escape.md")).unwrap();

        for path in ["../outside.md", "escape.md"] {
            assert!(read_body_file(path, Some(&ws_path), None, None)
                .await
                .unwrap_err()
                .contains("outside"));
        }
    }

    #[tokio::test]
    async fn missing_directory_invalid_utf8_and_oversize_are_clear() {
        let ws = TempDir::new().unwrap();
        assert!(read_body_file("missing.md", Some(ws.path()), None, None)
            .await
            .unwrap_err()
            .contains("does not exist"));
        assert!(read_body_file(".", Some(ws.path()), None, None)
            .await
            .unwrap_err()
            .contains("not a regular file"));

        std::fs::write(ws.path().join("binary.md"), [0xff, 0xfe]).unwrap();
        assert!(read_body_file("binary.md", Some(ws.path()), None, None)
            .await
            .unwrap_err()
            .contains("not valid UTF-8"));

        std::fs::write(
            ws.path().join("limit.md"),
            vec![b'x'; MAX_BODY_FILE_BYTES as usize],
        )
        .unwrap();
        assert_eq!(
            read_body_file("limit.md", Some(ws.path()), None, None)
                .await
                .unwrap()
                .len(),
            MAX_BODY_FILE_BYTES as usize
        );

        std::fs::write(
            ws.path().join("large.md"),
            vec![b'x'; MAX_BODY_FILE_BYTES as usize + 1],
        )
        .unwrap();
        assert!(read_body_file("large.md", Some(ws.path()), None, None)
            .await
            .unwrap_err()
            .contains("raw file size limit"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn inaccessible_file_is_rejected() {
        use std::os::unix::fs::PermissionsExt;

        let ws = TempDir::new().unwrap();
        let path = ws.path().join("denied.md");
        std::fs::write(&path, "denied").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        if unsafe { libc::geteuid() } == 0 {
            let error = read_body_file("denied.md", Some(ws.path()), None, Some("nobody"))
                .await
                .unwrap_err();
            assert!(error.contains("permission denied"), "{error}");
        } else {
            let error = read_body_file("denied.md", Some(ws.path()), None, None)
                .await
                .unwrap_err();
            assert!(error.contains("permission denied"), "{error}");
        }
    }
}
