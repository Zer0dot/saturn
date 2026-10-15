use super::oneshot::{run_oneshot, OneshotOpts, OneshotOutput};
use super::ToolContext;
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::Deserialize;
use serde_json::json;
use std::path::Path;
use std::time::{Duration, Instant};

pub(super) const MAX_STREAM_BYTES: usize = 10 * 1024 * 1024;
const FILTER_BUDGET: Duration = Duration::from_secs(2);

pub(super) fn stats_env(workspace: Option<&Path>) -> Vec<(String, String)> {
    let mut env = vec![
        ("RTK_TELEMETRY_DISABLED".into(), "1".into()),
        ("RTK_SUPPRESS_HOOK_WARNING".into(), "1".into()),
    ];
    if let Some(workspace) = workspace {
        env.push((
            "RTK_DB_PATH".into(),
            workspace
                .join(".saturn-rtk/history.db")
                .display()
                .to_string(),
        ));
    }
    env
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn simple_words(command: &str) -> Option<Vec<&str>> {
    if command.contains(['\n', '\r'])
        || !command
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c.is_ascii_whitespace() || "_./:-=".contains(c))
    {
        return None;
    }
    Some(command.split_ascii_whitespace().collect())
}

fn filter_for(command: &str, stdout: &str) -> Option<&'static str> {
    let words = simple_words(command)?;
    match words.as_slice() {
        ["find", args @ ..] => {
            let paths = match args.split_last() {
                Some((&"f", before)) if before.last() == Some(&"-type") => {
                    &before[..before.len() - 1]
                }
                _ => return None,
            };
            if paths.is_empty() || paths.iter().any(|p| p.starts_with('-')) {
                return None;
            }
            if stdout.lines().all(|line| {
                paths.iter().any(|path| {
                    line == *path || line.starts_with(&format!("{}/", path.trim_end_matches('/')))
                })
            }) {
                Some("find")
            } else {
                None
            }
        }
        ["cargo", "test", args @ ..] => {
            let mut args = args.iter();
            while let Some(arg) = args.next() {
                match *arg {
                    "--lib"
                    | "--doc"
                    | "--tests"
                    | "--workspace"
                    | "--all-targets"
                    | "--locked"
                    | "--offline"
                    | "--release"
                    | "--no-default-features" => {}
                    "--test" | "--package" | "-p" | "--features" => {
                        if args.next().is_none_or(|value| value.starts_with('-')) {
                            return None;
                        }
                    }
                    value if !value.starts_with('-') => {}
                    _ => return None,
                }
            }
            if stdout.contains("test result: ok.")
                && stdout.lines().all(|line| {
                    line.is_empty()
                        || line.starts_with("running ")
                        || line.starts_with("test result: ok.")
                        || (line.starts_with("test ")
                            && (line.ends_with("... ok") || line.ends_with("... ignored")))
                })
            {
                Some("cargo-test")
            } else {
                None
            }
        }
        ["git", "status", "--porcelain=v1", "-b"] | ["git", "status", "--short", "--branch"] => {
            if stdout.starts_with("## ")
                && stdout.lines().skip(1).all(|line| {
                    line.len() >= 3
                        && line.as_bytes()[2] == b' '
                        && line.as_bytes()[..2]
                            .iter()
                            .all(|c| b" MADRCU?!".contains(c))
                })
            {
                Some("git-status")
            } else {
                None
            }
        }
        ["git", "diff", args @ ..] => {
            if args
                .iter()
                .any(|arg| arg.starts_with('-') && !matches!(*arg, "--cached" | "--staged" | "--"))
            {
                return None;
            }
            if stdout.starts_with("diff --git ")
                && stdout.lines().all(|line| {
                    line.is_empty()
                        || line.starts_with([' ', '+', '-', '@', '\\'])
                        || [
                            "diff --git ",
                            "index ",
                            "old mode ",
                            "new mode ",
                            "new file mode ",
                            "deleted file mode ",
                            "similarity index ",
                            "rename from ",
                            "rename to ",
                            "Binary files ",
                        ]
                        .iter()
                        .any(|prefix| line.starts_with(prefix))
                })
            {
                Some("git-diff")
            } else {
                None
            }
        }
        _ => None,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FilterResponse {
    filtered: bool,
    stdout: Option<String>,
    key: Option<String>,
    input_bytes: Option<usize>,
    output_bytes: Option<usize>,
    estimated_input_tokens: Option<usize>,
    estimated_output_tokens: Option<usize>,
    estimated_saved_tokens: Option<usize>,
}

pub(super) async fn compact(
    ctx: &ToolContext<'_>,
    command: &str,
    bypass_rtk: bool,
    output: &mut OneshotOutput,
    working_dir: Option<&Path>,
    started: Instant,
    timeout: Duration,
) -> Option<crate::db::RtkObservation> {
    if bypass_rtk {
        return None;
    }
    if !ctx.config.bash.rtk.enabled {
        return None;
    }
    if output.exit_code != 0 {
        return None;
    }
    let workspace = ctx.workspace_dir?;
    if output.stdout.len() > MAX_STREAM_BYTES || output.stderr.len() > MAX_STREAM_BYTES {
        return None;
    }
    let Ok(stdout) = std::str::from_utf8(&output.stdout) else {
        return None;
    };
    let filter = filter_for(command, stdout)?;
    let config = &ctx.config.bash.rtk;
    if !Path::new(&config.executable).is_absolute() || !Path::new(&config.helper).is_absolute() {
        return None;
    }
    let helper_command = format!(
        "/usr/bin/python3 {} {} {} {}",
        shell_quote(&config.helper),
        shell_quote(&config.executable),
        shell_quote(filter),
        shell_quote(&workspace.display().to_string()),
    );
    let input = json!({
        "stdout": STANDARD.encode(&output.stdout),
        "stderr": STANDARD.encode(&output.stderr),
        "elapsed_ms": started.elapsed().as_millis().min(u64::MAX as u128) as u64,
        "command": command,
        "working_dir": working_dir.unwrap_or(workspace),
    })
    .to_string();
    let remaining = timeout.saturating_sub(started.elapsed()).min(FILTER_BUDGET);
    if remaining < Duration::from_millis(10) {
        return None;
    }
    let env_owned = stats_env(Some(workspace));
    let env: Vec<_> = env_owned
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let namespace = super::agent_ns::try_from_bash_config(&ctx.config.bash).ok()?;
    let result = run_oneshot(OneshotOpts {
        command: &helper_command,
        timeout: remaining,
        working_dir,
        sandbox: ctx.sandbox,
        run_as_user: ctx.config.bash.user.as_deref(),
        agent_ns: namespace.as_ref(),
        user_path_additions: &ctx.config.bash.user_path_additions,
        extra_env: &env,
        stdin: Some(input.as_bytes()),
    })
    .await;
    let Ok(result) = result else {
        return None;
    };
    if result.exit_code != 0 || !result.stderr.is_empty() {
        return None;
    }
    let Ok(response) = serde_json::from_slice::<FilterResponse>(&result.stdout) else {
        return None;
    };
    if !response.filtered {
        return None;
    }
    let (Some(filtered), Some(key)) = (response.stdout, response.key) else {
        return None;
    };
    if key.len() != 32
        || !key.bytes().all(|c| c.is_ascii_hexdigit())
        || response.input_bytes != Some(output.stdout.len())
        || response.output_bytes != Some(filtered.len())
        || filtered.is_empty()
        || filtered.len() >= output.stdout.len()
        || response.estimated_input_tokens != Some(output.stdout.len().div_ceil(4))
        || response.estimated_output_tokens != Some(filtered.len().div_ceil(4))
        || response.estimated_saved_tokens
            != Some(output.stdout.len().div_ceil(4) - filtered.len().div_ceil(4))
    {
        return None;
    }
    let observation = crate::db::RtkObservation {
        id: uuid::Uuid::new_v4().to_string(),
        filter,
        input_bytes: output.stdout.len(),
        output_bytes: filtered.len(),
    };
    output.stdout = filtered.into_bytes();
    Some(observation)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifier_requires_simple_shell_and_known_output_shape() {
        let raw = "./a\n./b\n./c\n";
        assert_eq!(filter_for("find . -type f", raw), Some("find"));
        for command in [
            "find . -type f; touch marker",
            "find . -type f | cat",
            "find . -print0",
            "find . -printf x",
            "find . -exec echo x",
            "X=1 find . -type f",
            "find $(pwd) -type f",
            "find . -type f > out",
            "find . -type f\ntrue",
            "'find' . -type f",
            "/tmp/find . -type f",
            "find . -type f &",
        ] {
            assert_eq!(filter_for(command, raw), None, "{command}");
        }
        assert_eq!(filter_for("find . -type f", "not a path\n"), None);
        let tests = "running 1 test\ntest example ... ok\ntest result: ok. 1 passed\n";
        assert_eq!(filter_for("cargo test --lib", tests), Some("cargo-test"));
        for command in [
            "cargo test -- --nocapture",
            "cargo test --message-format=json",
            "cargo test -- --show-output",
        ] {
            assert_eq!(filter_for(command, tests), None);
        }
        assert_eq!(
            filter_for(
                "cargo test",
                &(tests.to_string() + "important custom output\n")
            ),
            None
        );
        assert_eq!(filter_for("git status", "On branch main\n"), None);
        assert_eq!(
            filter_for("git status --porcelain=v1 -b", "## main\n M src/lib.rs\n"),
            Some("git-status")
        );
        assert_eq!(
            filter_for("git status --porcelain=v2 -b", "## main\n"),
            None
        );
        assert_eq!(filter_for("git diff --stat", "diff --git a/f b/f\n"), None);
    }

    #[test]
    fn helper_arguments_cannot_become_shell_syntax() {
        assert_eq!(shell_quote("a'b;$(touch x)"), "'a'\\''b;$(touch x)'");
        let env = stats_env(Some(Path::new("/workspace/agents/a")));
        assert!(env
            .iter()
            .any(|(k, v)| k == "RTK_DB_PATH" && v == "/workspace/agents/a/.saturn-rtk/history.db"));
        assert!(!env.iter().any(|(k, _)| k.contains("TOKEN")));
    }
}
