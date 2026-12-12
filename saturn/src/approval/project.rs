//! Local project evidence, not a permission tier. Only report fixed filenames;
//! the gate must not read manifests or hooks with the core process's privileges.
use super::rules::Roots;
use std::path::Path;

#[derive(Debug, PartialEq, Eq)]
enum Project {
    Cargo,
    Npm,
    Pytest,
}

impl Project {
    fn invocation(command: &str) -> Option<Self> {
        if command.len() > 256 || command.contains(['\n', '\r']) {
            return None;
        }
        let words: Vec<_> = command
            .split([' ', '\t'])
            .filter(|w| !w.is_empty())
            .collect();
        match words.as_slice() {
            ["cargo", "check" | "build" | "test", flags @ ..]
                if flags.iter().all(|flag| {
                    matches!(
                        *flag,
                        "--locked"
                            | "--offline"
                            | "--frozen"
                            | "--lib"
                            | "--release"
                            | "--workspace"
                            | "--all-targets"
                            | "--all-features"
                            | "--no-default-features"
                            | "-q"
                            | "--quiet"
                    )
                }) =>
            {
                Some(Self::Cargo)
            }
            ["npm", "test"] | ["npm", "run", "test" | "build"] => Some(Self::Npm),
            ["pytest"] | ["python" | "python3", "-m", "pytest"] => Some(Self::Pytest),
            _ => None,
        }
    }

    fn markers(&self) -> &'static [&'static str] {
        match self {
            Self::Cargo => &["Cargo.toml", "Cargo.lock", "build.rs"],
            Self::Npm => &["package.json", "package-lock.json", "npm-shrinkwrap.json"],
            Self::Pytest => &[
                "pytest.ini",
                "pyproject.toml",
                "setup.cfg",
                "tox.ini",
                "conftest.py",
            ],
        }
    }
}

fn private_cwd(cwd: &Path, workspace: &Path, roots: &Roots<'_>) -> bool {
    workspace.canonicalize().is_ok_and(|ws| cwd.starts_with(ws))
        && roots.contains(cwd)
        && !super::rules::is_credential_store(cwd)
}

fn markers(
    command: &str,
    cwd: &Path,
    workspace: &Path,
    roots: &Roots<'_>,
) -> Option<Vec<&'static str>> {
    use std::os::unix::fs::MetadataExt;
    let project = Project::invocation(command)?;
    if !private_cwd(cwd, workspace, roots) {
        return None;
    }
    let files: Vec<_> = project
        .markers()
        .iter()
        .copied()
        .filter(|name| {
            let path = cwd.join(name);
            roots.contains(&path)
                && path
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_file() && m.nlink() == 1)
        })
        .collect();
    (!files.is_empty()).then_some(files)
}

/// Recognize two literal print-mode layouts. No wrappers, expansions, other
/// flags or positional values. The prompt remains untrusted command text.
fn claude_auto(command: &str) -> bool {
    if command.len() > 1024 {
        return false;
    }
    let Some(prompt) = command
        .strip_prefix("claude --permission-mode auto -p ")
        .or_else(|| {
            command
                .strip_prefix("claude -p ")?
                .strip_suffix(" --permission-mode auto")
        })
    else {
        return false;
    };
    let Some(text) = prompt
        .strip_prefix('\'')
        .and_then(|p| p.strip_suffix('\''))
        .or_else(|| prompt.strip_prefix('"')?.strip_suffix('"'))
    else {
        return false;
    };
    text.starts_with(|c: char| c.is_ascii_alphabetic())
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" .,:?/_-".contains(&b))
}

pub(super) fn note(
    command: &str,
    cwd: &Path,
    workspace: &Path,
    roots: &Roots<'_>,
) -> Option<String> {
    if claude_auto(command) && private_cwd(cwd, workspace, roots) {
        return Some("Literal claude print invocation requests permission mode auto in the workspace. Only syntax is known, not the binary, configuration, isolation or resulting actions.".into());
    }
    let files = markers(command, cwd, workspace, roots)?;
    Some(format!("Workspace build/test invocation; observed regular files in its working directory: {}. This does not verify the executable, hooks or effects.", files.join(", ")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::protected::ProtectedPaths;
    use std::fs;

    #[test]
    fn project_evidence_stays_in_the_private_workspace_and_omits_links_and_state() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().canonicalize().unwrap();
        let shared = tempfile::tempdir().unwrap();
        let other = shared.path().canonicalize().unwrap();
        let protected = ProtectedPaths::from_config(&[ws.join("Cargo.lock").display().to_string()]);
        let roots = Roots::new([ws.clone(), other.clone()], Some(ws.clone()), &protected);
        let inspect = |command| markers(command, &ws, &ws, &roots);
        assert_eq!(inspect("cargo check"), None);
        for name in ["Cargo.toml", "Cargo.lock", "package.json", "pyproject.toml"] {
            fs::write(ws.join(name), "").unwrap();
        }
        fs::write(other.join("build.rs"), "").unwrap();
        std::os::unix::fs::symlink(other.join("build.rs"), ws.join("build.rs")).unwrap();
        fs::hard_link(ws.join("Cargo.lock"), ws.join("package-lock.json")).unwrap();
        assert_eq!(
            inspect("cargo test --lib --offline"),
            Some(vec!["Cargo.toml"])
        );
        assert_eq!(inspect("npm run build"), Some(vec!["package.json"]));
        assert_eq!(inspect("python3 -m pytest"), Some(vec!["pyproject.toml"]));
        assert_eq!(markers("cargo build", &other, &ws, &roots), None);
    }

    #[test]
    fn auto_mode_is_a_literal_flag_not_a_prompt_claim_or_permission_override() {
        for command in [
            "claude -p 'Review the tests' --permission-mode auto",
            "claude --permission-mode auto -p \"Run tests.\"",
        ] {
            assert!(claude_auto(command));
        }
        for command in [
            "claude -p 'Review --permission-mode auto'",
            "claude --permission-mode auto -p '--dangerously-skip-permissions'",
            "claude --permission-mode auto -p 'Review' --permission-mode bypassPermissions",
            "claude --dangerously-skip-permissions -p 'Review' --permission-mode auto",
            "claude --permission-mode auto -p \"Review $file\"",
            "env claude --permission-mode auto -p 'Review'",
            "claude --permission-mode auto -p 'Review' && echo done",
        ] {
            assert!(!claude_auto(command));
        }
        assert!(!claude_auto(&format!(
            "claude --permission-mode auto -p '{}'",
            "X".repeat(1024)
        )));
    }

    proptest::proptest! {
        #[test]
        fn shell_chains_never_get_single_project_evidence(
            join in proptest::sample::select(vec![";", "\n", "&&", "||", "|", "&"]),
            tail in "[a-z]{1,16}"
        ) {
            let command = format!("cargo test {join} {tail}");
            proptest::prop_assert_eq!(Project::invocation(&command), None);
            let command = format!("claude --permission-mode auto -p 'Review' {join} {tail}");
            proptest::prop_assert!(!claude_auto(&command));
        }
    }
}
