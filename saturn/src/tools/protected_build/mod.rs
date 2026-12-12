//! Native-only offline checks. Admission owns its inputs and argv; there is no
//! ordinary shell continuation after this invocation has been selected.
mod container;
mod snapshot;

use super::{bash, ToolResult};
use crate::approval::{self, rules, ApprovalCtx};
use serde_json::{json, Value};
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Cargo,
    Python,
}

pub(crate) struct Build {
    inputs: snapshot::Inputs,
    runtime: container::Runtime,
    argv: Vec<String>,
    timeout_ms: u64,
    permit: tokio::sync::SemaphorePermit<'static>,
}

fn invocation(command: &str) -> Option<(Kind, Vec<String>)> {
    if command.len() > 160 || command.contains(['\r', '\n']) {
        return None;
    }
    let words: Vec<_> = command
        .split([' ', '\t'])
        .filter(|s| !s.is_empty())
        .collect();
    let kind = match words.as_slice() {
        ["cargo", "check" | "test", "--offline"]
        | ["cargo", "check" | "test", "--locked", "--offline"] => Kind::Cargo,
        ["python3", "-m", "unittest"] | ["python3", "-m", "unittest", "discover"] => Kind::Python,
        ["python3", file]
            if file.starts_with("test_")
                && file.ends_with(".py")
                && file
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')) =>
        {
            Kind::Python
        }
        _ => return None,
    };
    Some((kind, words.into_iter().map(str::to_owned).collect()))
}

pub(crate) async fn prepare(
    gate: &ApprovalCtx<'_>,
    config: &crate::config::BashConfig,
    sandbox: &super::sandbox::SandboxPolicy,
    args: &Value,
) -> Option<Build> {
    static CAPACITY: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
    let (kind, argv) = invocation(args.get("command")?.as_str()?)?;
    if !gate.native_default
        || config.user.is_some()
        || args.as_object()?.keys().any(|k| {
            !matches!(
                k.as_str(),
                "working_dir" | "command" | "timeout_ms" | "bypass_rtk"
            )
        })
        || args
            .get("bypass_rtk")
            .is_some_and(|v| !v.is_boolean() && !v.is_null())
        || approval::mode_for(gate.pool, true).await != approval::Mode::Auto
    {
        return None;
    }
    let timeout_ms =
        bash::validate_timeout(args, config.default_timeout_ms, config.max_timeout_ms).ok()?;
    let rules = approval::load_rules(gate.pool).await.ok()?;
    let roots = approval::roots(gate);
    if !matches!(
        rules::evaluate("bash", args, &rules, &roots),
        rules::Verdict::Judge(_)
    ) {
        return None;
    }
    let workspace = gate.workspace_dir?.to_owned();
    let relative = match args.get("working_dir") {
        None => Path::new(""),
        Some(value) => Path::new(value.as_str()?),
    };
    let relative = if relative.is_absolute() {
        relative.strip_prefix(&workspace).ok()?
    } else {
        relative
    }
    .to_owned();
    let cwd = workspace.join(&relative);
    if rules::command_cwd("bash", args, &roots)? != cwd
        || super::protected::validate_tool_path(
            sandbox,
            gate.protected_paths,
            &cwd,
            "used as working_dir",
        )
        .is_err()
    {
        return None;
    }
    let permit = CAPACITY.try_acquire().ok()?;
    let runtime = container::Runtime::detect().await?;
    let protected = gate.protected_paths.clone();
    let inputs = tokio::task::spawn_blocking(move || {
        snapshot::stage(&workspace, &relative, &protected, kind)
    })
    .await
    .ok()?
    .ok()?;
    if kind == Kind::Cargo && !inputs.has_file("Cargo.lock") {
        return None;
    }
    if kind == Kind::Python && argv.len() == 2 && !inputs.has_file(&argv[1]) {
        return None;
    }
    Some(Build {
        runtime,
        inputs,
        argv,
        timeout_ms,
        permit,
    })
}

impl Build {
    pub(crate) async fn run(self) -> ToolResult {
        match self
            .runtime
            .run(self.inputs.archive, self.argv, self.timeout_ms, self.permit)
            .await
        {
            Ok(output) => {
                let mut response = bash::completed_payload(
                    output.status.code().unwrap_or(-1),
                    &String::from_utf8_lossy(&output.stdout),
                    &String::from_utf8_lossy(&output.stderr),
                );
                response["execution"] =
                    json!("offline source snapshot; scratch and outputs discarded");
                ToolResult::Success(response)
            }
            Err(reason) => ToolResult::Error(reason.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn offline_checks_only_accept_exact_argv() {
        for command in [
            "cargo test --offline",
            "cargo check --locked --offline",
            "python3 -m unittest discover",
            "python3 test_api.py",
        ] {
            assert!(invocation(command).is_some());
        }
        for command in [
            "cargo test",
            "cargo check --offline; ls",
            "cargo test --offline\npwd",
            "./cargo test --offline",
            "python3 ../test_api.py",
            "python3 test_$(pwd).py",
            "env python3 -m unittest",
        ] {
            assert!(invocation(command).is_none());
        }
    }
}
