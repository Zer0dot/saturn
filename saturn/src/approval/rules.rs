//! Static half of auto mode: tool tiers, path classification, operator rules
//! and the built-in secret/state denies. Never calls a model.

use crate::tools::agent_fs::ApprovedTarget;
use crate::tools::protected::ProtectedPaths;
use crate::tools::sandbox::safe_canonicalize;
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Component, Path, PathBuf};

/// Operator rules: `allow` = command prefixes, `allow_tools` = exact names of
/// integration tools, `deny` = case-insensitive regexes that always block.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rules {
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub allow_tools: Vec<String>,
    #[serde(default)]
    pub deny: Vec<String>,
}

impl Default for Rules {
    fn default() -> Self {
        Self {
            allow: DEFAULT_ALLOW.iter().map(|s| s.to_string()).collect(),
            allow_tools: Vec::new(),
            deny: DEFAULT_DENY.iter().map(|s| s.to_string()).collect(),
        }
    }
}

const DEFAULT_ALLOW: &[&str] = &["ls", "pwd", "cat", "head", "tail", "wc", "grep", "echo"];

const DEFAULT_DENY: &[&str] = &[
    r"\b(sudo|doas|pkexec)\b",
    r"\b(curl|wget)\b[^|;&]*\|\s*(sudo\s+)?(ba|z|da|k|fi)?sh\b",
    r"\bmkfs(\.\w+)?\b",
    r"\bdd\b[^|;&]*\bof=/dev/",
    r":\(\)\s*\{",
];

impl Rules {
    /// Rejects an invalid deny regex with the offending pattern named.
    pub fn validate(&self) -> Result<(), String> {
        for pattern in &self.deny {
            compile(pattern).map_err(|e| format!("invalid deny pattern '{pattern}': {e}"))?;
        }
        if self
            .allow
            .iter()
            .chain(&self.allow_tools)
            .any(|p| p.trim().is_empty())
        {
            return Err("allow rules must not be empty".into());
        }
        Ok(())
    }

    fn deny_match(&self, subject: &str) -> Option<&str> {
        self.deny
            .iter()
            .map(String::as_str)
            .find(|pattern| compile(pattern).is_ok_and(|re| re.is_match(subject)))
    }
}

fn compile(pattern: &str) -> Result<Regex, regex::Error> {
    RegexBuilder::new(pattern)
        .case_insensitive(true)
        .size_limit(1 << 20)
        .build()
}

/// Directories file tools may touch without judgment, plus what is off-limits.
pub struct Roots<'a> {
    pub allowed: Vec<PathBuf>,
    pub base: Option<PathBuf>,
    pub protected: &'a ProtectedPaths,
    pub home: Option<PathBuf>,
    /// `$WS`/`$SHARED` as Saturn sets them for the agent's commands.
    pub vars: Vec<(&'static str, PathBuf)>,
    /// HOME-relative dirs the agent's shell puts ahead of the operator PATH.
    pub path_additions: Vec<String>,
}

impl<'a> Roots<'a> {
    /// Records the agent's HOME-relative PATH additions.
    pub fn with_path_additions(mut self, additions: &[String]) -> Self {
        self.path_additions = additions.to_vec();
        self
    }

    /// Records the dirs Saturn exports as `$WS` and `$SHARED`.
    pub fn with_vars(mut self, ws: Option<&Path>, shared: Option<&Path>) -> Self {
        self.vars = [("WS", ws), ("SHARED", shared)]
            .into_iter()
            .filter_map(|(name, dir)| dir.map(|d| (name, d.to_path_buf())))
            .collect();
        self
    }

    /// `text` with Saturn's own `$WS`/`$SHARED` substituted; unchanged when
    /// the text also names them otherwise (e.g. reassigns them), quotes or
    /// escapes a use, or a dir has spaces.
    pub fn expand_vars<'t>(&self, text: &'t str) -> std::borrow::Cow<'t, str> {
        use std::borrow::Cow;
        let quoted = quoted_bytes(text);
        let mut out = Cow::Borrowed(text);
        for (name, dir) in &self.vars {
            let Some(dir) = dir.to_str().filter(|d| !d.contains(char::is_whitespace)) else {
                return Cow::Borrowed(text);
            };
            let named = Regex::new(&format!(r"\b{name}\b")).expect("static regex");
            let used = Regex::new(&format!(r"\$(?:\{{{name}\}}|{name}\b)")).expect("static regex");
            let uses: Vec<usize> = used.find_iter(text).map(|m| m.start()).collect();
            if uses.is_empty() {
                continue;
            }
            if named.find_iter(text).count() != uses.len()
                || uses.iter().any(|&at| quoted[at] == LITERAL)
            {
                return Cow::Borrowed(text);
            }
            out = Cow::Owned(used.replace_all(&out, regex::NoExpand(dir)).into_owned());
        }
        out
    }
    /// Canonicalizes each allowed dir; missing dirs are dropped, not trusted.
    pub fn new(
        allowed: impl IntoIterator<Item = PathBuf>,
        base: Option<PathBuf>,
        protected: &'a ProtectedPaths,
    ) -> Self {
        Self {
            allowed: allowed
                .into_iter()
                .filter_map(|p| std::fs::canonicalize(p).ok())
                .collect(),
            base,
            protected,
            home: std::env::var_os("HOME").map(PathBuf::from),
            vars: Vec::new(),
            path_additions: Vec::new(),
        }
    }

    fn resolve(&self, raw: &str) -> PathBuf {
        let path = Path::new(raw);
        match (&self.base, path.is_absolute()) {
            (Some(base), false) => base.join(path),
            _ => path.to_path_buf(),
        }
    }

    pub fn resolve_path(&self, raw: &str) -> PathBuf {
        self.resolve(raw)
    }

    /// Inside an allowed root and not Saturn state.
    pub fn contains(&self, canonical: &Path) -> bool {
        self.is_inside(canonical) && !self.is_state(canonical)
    }

    fn is_inside(&self, canonical: &Path) -> bool {
        self.allowed.iter().any(|root| canonical.starts_with(root))
    }

    fn is_state(&self, canonical: &Path) -> bool {
        is_state_path(canonical, self.protected, self.home.as_deref())
    }

    /// What a static allow of a file path binds its later open to.
    pub fn approved_within(&self, write: bool) -> ApprovedTarget {
        ApprovedTarget::Within {
            roots: self.allowed.clone(),
            home: self.home.clone(),
            write,
        }
    }

    /// Literal strings whose mention in a command is a hard block.
    fn state_needles(&self) -> Vec<String> {
        let mut needles: Vec<String> = [
            "secrets.env",
            ".config/saturn-selfhost",
            "SATURN_CREDENTIALS",
            "SATURN_SELFHOST__OPERATOR_TOKEN",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        for path in self.protected.paths() {
            needles.push(path.to_string_lossy().into_owned());
            if let Some(name) = path.file_name().map(|n| n.to_string_lossy()) {
                if name.contains('.') && name.len() >= 5 {
                    needles.push(name.into_owned());
                }
            }
        }
        needles
    }
}

/// Saturn secret/state: a protected path, a `secrets.env`, or launcher config.
pub(crate) fn is_state_path(
    canonical: &Path,
    protected: &ProtectedPaths,
    home: Option<&Path>,
) -> bool {
    if protected.is_protected_canonical(canonical) {
        return true;
    }
    if canonical
        .components()
        .any(|c| matches!(c, Component::Normal(name) if name == "secrets.env"))
    {
        return true;
    }
    home.is_some_and(|home| canonical.starts_with(home.join(".config/saturn-selfhost")))
}

/// Static verdict; `Judge` defers to the classifier.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    Block(String),
    Judge(String),
}

/// How a tool is gated. Every builtin must land in a named tier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier {
    Static,
    File,
    Command,
    HttpConfig,
    Call,
    Unlisted,
}

pub fn tier(tool: &str) -> Tier {
    match tool {
        "spawn_agent"
        | "send_message"
        | "search_agents"
        | "ask_user"
        | "publish_scene"
        | "request_tool_approval"
        | "ask_agent"
        | "list_pending_callbacks"
        | "defer_callback_reminders"
        | "request_github_repo"
        | "request_private_host"
        | "enter_workstream"
        | "exit_workstream"
        | "invite_to_workstream"
        | "shell_read"
        | "shell_kill"
        | "shell_list"
        | "processes"
        | "read_upload"
        | "recursive_remove"
        | "search_files"
        | "search_web"
        | "search_integrations"
        | "show_integrations"
        | "attach_integration"
        | "list_http_integrations"
        | "delete_http_integration"
        | "create_inbound_webhook"
        | "create_schedule"
        | "list_schedules"
        | "update_schedule"
        | "delete_schedule"
        | "list_watchers"
        | "delete_watcher"
        | "list_common_integrations"
        | "uninstall_common_integration"
        | "get_timezone"
        | "use_skill"
        | "browse_skills"
        | "read_skill"
        | "create_skill"
        | "fork_skill"
        | "update_skill"
        | "delete_skill"
        | "attach_skill"
        | "detach_skill"
        | "recommend_skill"
        | "browse_tools"
        | "attach_tool"
        | "detach_tool"
        | "swap_tool"
        | "recommend_tool" => Tier::Static,
        "read_file" | "write_file" | "edit_file" => Tier::File,
        "bash"
        | "shell_write"
        | "publish_app"
        | "create_watcher"
        | "update_watcher"
        | "create_mcp_integration"
        | "install_common_integration" => Tier::Command,
        "create_http_integration" | "update_http_integration" | "create_remote_mcp_integration" => {
            Tier::HttpConfig
        }
        "use_tool" | "save_tool" => Tier::Call,
        _ if crate::tools::builtin_tool_names().contains(&tool) => Tier::Unlisted,
        _ => Tier::Call,
    }
}

/// Unlike fixed catalog endpoints, the Bubbles site can be overridden at install time.
pub(super) fn call_tier(tool: &str, args: &Value) -> Tier {
    if tool == "install_common_integration" && args["slug"] == "bubbles" {
        Tier::HttpConfig
    } else {
        tier(tool)
    }
}

/// Human-readable one-line form of the call, used for rules and the audit.
pub fn summary(tool: &str, args: &Value) -> String {
    let text = match call_tier(tool, args) {
        Tier::File => str_arg(args, "path").unwrap_or_default().to_string(),
        Tier::Command => command_text(tool, args).unwrap_or_default(),
        Tier::HttpConfig => http_config_subject(tool, args),
        _ => args.to_string(),
    };
    crate::util::truncate(&text, 500).to_string()
}

fn str_arg<'v>(args: &'v Value, key: &str) -> Option<&'v str> {
    args.get(key).and_then(Value::as_str)
}

/// Shell-quoted `command args…` of an MCP server; the key its pin is stored under.
pub fn mcp_key(command: &str, args: &[String]) -> String {
    let mut text = shell_quote(command);
    for arg in args {
        text.push(' ');
        text.push_str(&shell_quote(arg));
    }
    text
}

/// The shell/exec text a command-bearing tool will run, if any.
pub fn command_text(tool: &str, args: &Value) -> Option<String> {
    match tool {
        "bash" | "publish_app" => str_arg(args, "command").map(str::to_string),
        "shell_write" => str_arg(args, "input").map(str::to_string),
        "create_watcher" | "update_watcher" => str_arg(args, "poll_command").map(str::to_string),
        "create_mcp_integration" => {
            let server_args: Vec<String> = args
                .get("args")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect();
            Some(mcp_key(str_arg(args, "command")?, &server_args))
        }
        "install_common_integration" => str_arg(args, "slug")
            .and_then(crate::tools::mcp_catalog::find_by_slug)
            .and_then(|entry| entry.watcher)
            .map(|watcher| watcher.poll_command)
            .filter(|command| !command.trim().is_empty()),
        _ => None,
    }
}

fn shell_quote(word: &str) -> String {
    if !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./@=:,+".contains(c))
    {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

/// The static pipeline; never touches the network.
pub fn evaluate(tool: &str, args: &Value, rules: &Rules, roots: &Roots<'_>) -> Verdict {
    match call_tier(tool, args) {
        // Removal enforces its own private root at execution. File classification
        // would follow the final link instead of judging removal of the link.
        Tier::Static if tool == "recursive_remove" => {
            match rules.deny_match(&format!("{tool} {args}")) {
                Some(pattern) => Verdict::Block(format!("matches deny rule `{pattern}`")),
                None => Verdict::Allow,
            }
        }
        Tier::Static => Verdict::Allow,
        Tier::File => match str_arg(args, "path") {
            Some(path) => evaluate_file(tool, path, args, roots).0,
            None => Verdict::Allow,
        },
        Tier::Command if tool == "shell_write" => {
            let input = command_text(tool, args).unwrap_or_default();
            match static_deny(&input, rules, roots) {
                Some(reason) => Verdict::Block(reason),
                None => Verdict::Judge(judge_subject(&input, roots)),
            }
        }
        Tier::HttpConfig => {
            let subject = http_config_subject(tool, args);
            if let Some(reason) = state_deny(&args.to_string(), roots) {
                return Verdict::Block(reason);
            }
            if let Some(pattern) = rules.deny_match(&subject) {
                return Verdict::Block(format!("matches deny rule `{pattern}`"));
            }
            Verdict::Judge(subject)
        }
        Tier::Command => {
            let Some(command) = command_text(tool, args) else {
                return Verdict::Allow;
            };
            let (command, cwd) = match working_dir(tool, args, roots) {
                WorkingDir::Inside(dir) => (command, Some(dir)),
                WorkingDir::Outside(dir) => {
                    (format!("cd {} && {command}", shell_quote(&dir)), None)
                }
            };
            match evaluate_command(&command, rules, roots, cwd.as_deref()) {
                Verdict::Judge(_)
                    if tool == "bash" && cwd.is_some() && is_probe(&command, roots) =>
                {
                    Verdict::Allow
                }
                verdict => verdict,
            }
        }
        Tier::Call => {
            let subject = format!("{tool} {args}");
            if let Some(reason) = state_deny(&subject, roots) {
                return Verdict::Block(reason);
            }
            if let Some(pattern) = rules.deny_match(&subject) {
                return Verdict::Block(format!("matches deny rule `{pattern}`"));
            }
            if !matches!(tool, "save_tool" | "use_tool")
                && rules.allow_tools.iter().any(|name| name.trim() == tool)
                && with_glob_warning(&subject, roots) == subject
            {
                return Verdict::Allow;
            }
            Verdict::Judge(subject)
        }
        Tier::Unlisted => Verdict::Judge(format!("{tool} {args}")),
    }
}

/// [`evaluate`], plus the target a file call's open is bound to: the roots
/// for a static allow, or the one canonical path the classifier will see.
pub fn evaluate_scoped(
    tool: &str,
    args: &Value,
    rules: &Rules,
    roots: &Roots<'_>,
) -> (Verdict, Option<ApprovedTarget>) {
    let (Tier::File, Some(path)) = (tier(tool), str_arg(args, "path")) else {
        return (evaluate(tool, args, rules, roots), None);
    };
    let (verdict, canonical) = evaluate_file(tool, path, args, roots);
    let target = match (&verdict, canonical) {
        (Verdict::Allow, Some(canonical)) if tool == "read_file" => {
            Some(ApprovedTarget::Exact(canonical))
        }
        (Verdict::Allow, _) => Some(roots.approved_within(true)),
        (Verdict::Judge(_), Some(canonical)) => Some(ApprovedTarget::Exact(canonical)),
        _ => None,
    };
    (verdict, target)
}

/// Restrictions narrow a static allow to the specific effect being judged.
pub(super) fn restricted_effect(
    tool: &str,
    args: &Value,
    roots: &Roots<'_>,
    file: &mut Option<ApprovedTarget>,
) -> Verdict {
    if matches!(tool, "write_file" | "edit_file") {
        let Some(path) = str_arg(args, "path") else {
            return Verdict::Block("missing write path".into());
        };
        let (Verdict::Allow, Some(target)) = classify_target(path, roots) else {
            return Verdict::Block("write target changed before judgment".into());
        };
        let subject = write_subject(
            tool,
            &format!("{} (resolves to {})", path, target.display()),
            args,
        );
        *file = Some(ApprovedTarget::Exact(target));
        return Verdict::Judge(subject);
    }
    Verdict::Judge(super::redact::call_args(tool, args))
}

fn evaluate_file(
    tool: &str,
    path: &str,
    args: &Value,
    roots: &Roots<'_>,
) -> (Verdict, Option<PathBuf>) {
    if tool == "read_file" {
        return plain_read(path, roots);
    }
    let (verdict, canonical) = classify_target(path, roots);
    let verdict = match (tool, verdict) {
        (_, verdict @ Verdict::Block(_)) => verdict,
        (_, Verdict::Allow) if !is_exec_bearing(path, roots) => Verdict::Allow,
        (_, Verdict::Allow) => Verdict::Judge(write_subject(
            tool,
            &format!("{path} (exec-bearing: may run later)"),
            args,
        )),
        (_, Verdict::Judge(subject)) => Verdict::Judge(write_subject(tool, &subject, args)),
    };
    (verdict, canonical)
}

/// An HTTP-integration call: never exact-allowed, judged with its target.
pub fn evaluate_http_call(
    tool: &str,
    args: &Value,
    rules: &Rules,
    roots: &Roots<'_>,
    target: &str,
) -> Verdict {
    let subject = format!("{tool} {args}");
    if let Some(reason) = state_deny(&subject, roots) {
        return Verdict::Block(reason);
    }
    if let Some(pattern) = rules.deny_match(&format!("{subject} {target}")) {
        return Verdict::Block(format!("matches deny rule `{pattern}`"));
    }
    Verdict::Judge(format!("HTTP integration target: {target}\n{subject}"))
}

/// Request shape an HTTP-integration config would send; header values and
/// credentials are never shown.
pub(crate) fn http_config_subject(tool: &str, args: &Value) -> String {
    if tool == "install_common_integration" {
        let target = crate::tools::mcp_catalog::bubbles::install_url(args)
            .unwrap_or_else(|_| "invalid site".into());
        return format!("{tool}: Bubbles OAuth\ntarget: {target}");
    }
    let mut out = format!("{tool}:");
    for key in [
        "integration_id",
        "name",
        "tool_name",
        "method",
        "auth_kind",
        "auth",
        "response_mode",
    ] {
        if let Some(value) = args.get(key) {
            out.push_str(&format!("\n{key}: {value}"));
        }
    }
    if let Some(headers) = args.get("headers").and_then(Value::as_object) {
        let names: Vec<&str> = headers.keys().map(String::as_str).collect();
        out.push_str(&format!("\nheader names: {}", names.join(", ")));
    }
    if let Some(raw) = args.get("url").and_then(Value::as_str) {
        out.push_str(&format!("\ntarget: {}", url_target(raw)));
        if let Ok(url) = url::Url::parse(raw) {
            let keys: Vec<String> = url.query_pairs().map(|(k, _)| k.into_owned()).collect();
            if !keys.is_empty() {
                out.push_str(&format!("\nquery keys: {}", keys.join(", ")));
            }
        }
    }
    out
}

/// `scheme://host[:port]/path` of a URL template; placeholders stay literal
/// and userinfo, query and fragment are dropped.
pub fn url_target(template: &str) -> String {
    match url::Url::parse(template) {
        Ok(url) => format!(
            "{}://{}{}{}",
            url.scheme(),
            url.host_str().unwrap_or("?"),
            url.port()
                .map(|port| format!(":{port}"))
                .unwrap_or_default(),
            url.path().replace("%7B", "{").replace("%7D", "}")
        ),
        Err(_) => {
            let bare = template.split(['?', '#']).next().unwrap_or("");
            let (scheme, rest) = bare.split_once("://").unwrap_or(("", bare));
            let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
            let host = authority.rsplit('@').next().unwrap_or(authority);
            format!("{scheme}://{host}{path}")
        }
    }
}

fn write_subject(tool: &str, target: &str, args: &Value) -> String {
    let body = match tool {
        "edit_file" if args.get("edits").is_some() => match crate::tools::edit_file::batch(args) {
            Ok(edits) => edits
                .into_iter()
                .map(|edit| format!("replace:\n{}\nwith:\n{}", edit.old_string, edit.new_string))
                .collect::<Vec<_>>()
                .join("\n"),
            Err(error) => error,
        },
        "edit_file" => format!(
            "replace:\n{}\nwith:\n{}",
            str_arg(args, "old_string").unwrap_or_default(),
            str_arg(args, "new_string").unwrap_or_default()
        ),
        _ => format!("content:\n{}", str_arg(args, "content").unwrap_or_default()),
    };
    format!("{tool} {target}\n{body}")
}

const EXEC_NAMES: &[&str] = &[
    "makefile",
    "gnumakefile",
    "justfile",
    "package.json",
    "pyproject.toml",
    "cargo.toml",
    "build.rs",
    "setup.py",
    "setup.cfg",
    "conftest.py",
    ".envrc",
    ".gitlab-ci.yml",
    "jenkinsfile",
    ".pre-commit-config.yaml",
];
const EXEC_DIRS: &[&str] = &[
    ".git",
    ".hooks",
    ".husky",
    ".github",
    ".circleci",
    ".buildkite",
];

/// Files a later build, hook, CI run or shell would execute.
fn is_exec_bearing(raw: &str, roots: &Roots<'_>) -> bool {
    safe_canonicalize(&roots.resolve(raw))
        .map_or(true, |canonical| exec_bearing_canonical(&canonical))
}

/// [`is_exec_bearing`] for a path already resolved.
pub(crate) fn exec_bearing_canonical(canonical: &Path) -> bool {
    let lower = |s: &std::ffi::OsStr| s.to_string_lossy().to_lowercase();
    if canonical
        .components()
        .any(|c| matches!(c, Component::Normal(n) if EXEC_DIRS.contains(&lower(n).as_str())))
    {
        return true;
    }
    let name = canonical.file_name().map(lower).unwrap_or_default();
    if EXEC_NAMES.contains(&name.as_str()) || name.ends_with(".sh") {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if std::fs::metadata(canonical).is_ok_and(|m| m.permissions().mode() & 0o111 != 0) {
            return !std::fs::metadata(canonical).is_ok_and(|m| m.is_dir());
        }
    }
    false
}

enum WorkingDir {
    Inside(PathBuf),
    Outside(String),
}

/// Canonical cwd for `bash`/`publish_app`; outside the roots it is judged.
fn working_dir(tool: &str, args: &Value, roots: &Roots<'_>) -> WorkingDir {
    let raw = match (tool, str_arg(args, "working_dir")) {
        ("bash" | "publish_app", Some(dir)) => dir,
        _ => {
            return match roots.base.as_deref().map(safe_canonicalize) {
                Some(Ok(base)) if roots.is_inside(&base) && !roots.is_state(&base) => {
                    WorkingDir::Inside(base)
                }
                _ => WorkingDir::Outside(
                    roots
                        .base
                        .as_ref()
                        .map(|b| b.display().to_string())
                        .unwrap_or_else(|| ".".into()),
                ),
            }
        }
    };
    match safe_canonicalize(&roots.resolve(raw)) {
        Ok(canonical) if roots.is_inside(&canonical) && !roots.is_state(&canonical) => {
            WorkingDir::Inside(canonical)
        }
        _ => WorkingDir::Outside(raw.to_string()),
    }
}

pub fn classify_path(raw: &str, roots: &Roots<'_>) -> Verdict {
    classify_target(raw, roots).0
}

/// [`classify_path`] with the canonical path the verdict was reached on.
fn classify_target(raw: &str, roots: &Roots<'_>) -> (Verdict, Option<PathBuf>) {
    let resolved = roots.resolve(raw);
    let canonical = match safe_canonicalize(&resolved) {
        Ok(path) => path,
        Err(_) => {
            let reason = format!("path '{raw}' cannot be resolved safely");
            return (Verdict::Block(reason), None);
        }
    };
    let verdict = if let Some(link) = escaping_symlink(&resolved, roots) {
        Verdict::Block(format!(
            "'{raw}' goes through symlink '{}' that is dangling or leaves the workspace",
            link.display()
        ))
    } else if roots.is_state(&canonical) {
        Verdict::Block(format!("'{raw}' is a protected Saturn secret/state path"))
    } else if roots.is_inside(&canonical) {
        Verdict::Allow
    } else {
        Verdict::Judge(format!("{} (resolves to {})", raw, canonical.display()))
    };
    (verdict, Some(canonical))
}

/// Path-component runs that mark a credential store, matched anywhere.
const CREDENTIAL_STORES: &[&[&str]] = &[
    &[".ssh"],
    &[".aws"],
    &[".gnupg"],
    &[".kube"],
    &[".azure"],
    &[".docker"],
    &[".password-store"],
    &[".mozilla"],
    &[".codex"],
    &[".fly"],
    &[".netlify"],
    &[".vercel"],
    &[".wrangler"],
    &[".netrc"],
    &[".pgpass"],
    &[".git-credentials"],
    &[".npmrc"],
    &[".pypirc"],
    &[".vault-token"],
    &[".claude.json"],
    &[".claude", ".credentials.json"],
    &[".cargo", "credentials"],
    &[".cargo", "credentials.toml"],
    &[".local", "share", "keyrings"],
    &[".config", "gcloud"],
    &[".config", "gh"],
    &[".config", "op"],
    &[".config", "rclone"],
    &[".config", "hub"],
    &[".config", "doctl"],
    &[".config", "vercel"],
    &[".config", "heroku"],
    &[".config", "google-chrome"],
    &[".config", "google-chrome-beta"],
    &[".config", "google-chrome-unstable"],
    &[".config", "chromium"],
    &[".config", "BraveSoftware"],
    &[".config", "microsoft-edge"],
    &[".config", "microsoft-edge-beta"],
    &[".config", "vivaldi"],
    &["Library", "Keychains"],
    &["Library", "Application Support", "Firefox"],
    &["Library", "Application Support", "Google"],
    &["Library", "Application Support", "BraveSoftware"],
    &["Library", "Application Support", "Microsoft Edge"],
];

/// A well-known user credential store; reads of it stay judged.
pub(crate) fn is_credential_store(canonical: &Path) -> bool {
    let names: Vec<String> = canonical
        .components()
        .filter_map(|c| match c {
            Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    let terraform = names
        .windows(2)
        .any(|w| w[0] == ".terraform.d" && w[1].starts_with("credentials"));
    terraform
        || CREDENTIAL_STORES.iter().any(|store| {
            names
                .windows(store.len())
                .any(|w| w.iter().zip(store.iter()).all(|(a, b)| a == b))
        })
}

/// A read passes unjudged anywhere the host user can read, except Saturn
/// state (blocked) and user credential stores (judged); either way the open
/// is bound to this canonical path, re-checked by inode at open.
fn plain_read(raw: &str, roots: &Roots<'_>) -> (Verdict, Option<PathBuf>) {
    let Ok(canonical) = safe_canonicalize(&roots.resolve(raw)) else {
        let reason = format!("path '{raw}' cannot be resolved safely");
        return (Verdict::Block(reason), None);
    };
    if roots.is_state(&canonical) {
        let reason = format!("'{raw}' is a protected Saturn secret/state path");
        return (Verdict::Block(reason), Some(canonical));
    }
    if is_credential_store(&canonical) {
        let subject = format!(
            "read_file {raw} (resolves to {}; a credential store)",
            canonical.display()
        );
        return (Verdict::Judge(subject), Some(canonical));
    }
    (Verdict::Allow, Some(canonical))
}

/// First symlink living inside a root whose target is dangling or outside
/// the roots; writes follow such links, so the canonical path lies.
fn escaping_symlink(path: &Path, roots: &Roots<'_>) -> Option<PathBuf> {
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component);
        let Ok(meta) = std::fs::symlink_metadata(&current) else {
            return None;
        };
        if !meta.file_type().is_symlink() {
            continue;
        }
        let in_root = current
            .parent()
            .and_then(|parent| std::fs::canonicalize(parent).ok())
            .is_some_and(|parent| roots.is_inside(&parent));
        if !in_root {
            continue;
        }
        match std::fs::canonicalize(&current) {
            Ok(target) if roots.is_inside(&target) && !roots.is_state(&target) => {}
            _ => return Some(current),
        }
    }
    None
}

pub(crate) fn static_deny(command: &str, rules: &Rules, roots: &Roots<'_>) -> Option<String> {
    if let Some(reason) = hard_deny(command, roots) {
        return Some(reason);
    }
    if let Some(pattern) = rules.deny_match(command) {
        return Some(format!("matches deny rule `{pattern}`"));
    }
    rm_outside(command, roots)
        .into_iter()
        .find_map(|rm| match rm {
            RmOutside::Catastrophic(target) => {
                Some(format!("recursive rm of '{target}' outside the workspace"))
            }
            RmOutside::Judged { .. } => None,
        })
}

/// The classifier subject, noting each outside recursive rm to weigh.
fn judge_subject(command: &str, roots: &Roots<'_>) -> String {
    let mut notes = String::new();
    for rm in rm_outside(command, roots) {
        if let RmOutside::Judged { target, canonical } = rm {
            notes.push_str(&format!(
                "NOTE: recursive rm of '{target}' (resolves to {}) outside the workspace \
                 — judge its risk.\n",
                canonical.display()
            ));
        }
    }
    notes + &with_glob_warning(command, roots)
}

/// `cwd` is the canonical directory the command runs in; `None` = outside.
pub fn evaluate_command(
    command: &str,
    rules: &Rules,
    roots: &Roots<'_>,
    cwd: Option<&Path>,
) -> Verdict {
    if let Some(reason) = static_deny(command, rules, roots) {
        return Verdict::Block(reason);
    }
    if let Some(cwd) = cwd {
        if allow_prefix_match(command, rules, roots, cwd) {
            return Verdict::Allow;
        }
    }
    Verdict::Judge(judge_subject(command, roots))
}

/// Read-only environment lookups (`which`, `command -v`, `type`, `NAME
/// --version`), chained by `&&`/`||`/`;` and optionally piped into filters.
/// Quotes may only wrap a separator-free grep pattern, so splitting is exact.
pub fn is_probe(command: &str, roots: &Roots<'_>) -> bool {
    if command.contains(['$', '`', '(', ')', '<', '*', '?', '[', '{', '~', '\\', '"']) {
        return false;
    }
    let mut probed = false;
    for chain in command
        .split("&&")
        .flat_map(|part| part.split("||"))
        .flat_map(|part| part.split([';', '\n']))
    {
        let mut stages = chain.split('|');
        if chain.trim().is_empty() && !probed {
            return false;
        }
        if chain.trim().is_empty() {
            continue;
        }
        if !stages.next().is_some_and(|first| probe_stage(first, roots)) {
            return false;
        }
        if !stages.all(filter_stage) {
            return false;
        }
        probed = true;
    }
    probed
}

fn plain_name(word: &str) -> bool {
    static NAME: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._+-]*$").expect("static regex")
    });
    NAME.is_match(word)
}

/// Programs whose `--version`/`-V` reads no config from the working dir.
const VERSIONED: &[&str] = &[
    "python3",
    "python",
    "node",
    "gcc",
    "cc",
    "clang",
    "git",
    "nix",
    "ffmpeg",
    "perl",
    "ruby",
    "google-chrome",
    "chromium",
    "java",
];

fn probe_stage(stage: &str, roots: &Roots<'_>) -> bool {
    let words: Vec<&str> = stage
        .split_whitespace()
        .filter(|w| !matches!(*w, "2>/dev/null" | ">/dev/null" | "2>&1"))
        .collect();
    if words.iter().any(|w| w.contains(['>', '&', '\'', '='])) {
        return false;
    }
    let names = |rest: &[&str]| !rest.is_empty() && rest.iter().all(|w| plain_name(w));
    match words.as_slice() {
        ["command", "-v" | "-V", rest @ ..] => names(rest),
        ["which", "-a", rest @ ..] | ["which", rest @ ..] => names(rest),
        ["type", "-a" | "-t" | "-p", rest @ ..] | ["type", rest @ ..] => names(rest),
        [name, "--version" | "-V"] => VERSIONED.contains(name) && system_program(name, roots),
        _ => false,
    }
}

/// `name` is a program the shell finds on PATH outside the agent's dirs,
/// with no same-named file where the agent's PATH additions could put one.
fn system_program(name: &str, roots: &Roots<'_>) -> bool {
    const BINS: &[&str] = &[
        "",
        "bin",
        ".local/bin",
        ".cargo/bin",
        "go/bin",
        "node_modules/.bin",
        ".venv/bin",
    ];
    let homes = roots
        .allowed
        .iter()
        .chain(roots.base.iter())
        .chain(roots.home.iter());
    let shadowed = homes.into_iter().any(|home| {
        BINS.iter()
            .map(|bin| home.join(bin))
            .chain(roots.path_additions.iter().map(|add| home.join(add)))
            .any(|dir| dir.join(name).exists())
    });
    if shadowed {
        return false;
    }
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path) {
        if !dir.is_absolute() {
            return false;
        }
        let candidate = dir.join(name);
        if !candidate.is_file() {
            continue;
        }
        return std::fs::canonicalize(&candidate)
            .is_ok_and(|real| !roots.is_inside(&real) && !roots.is_state(&real));
    }
    false
}

/// A read-only text filter over stdin: no file arguments, no output files.
fn filter_stage(stage: &str) -> bool {
    static PATTERN: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"^('[A-Za-z0-9_.:+-]+'|[A-Za-z0-9_.:+-]+)$").expect("static regex")
    });
    let words: Vec<&str> = stage.split_whitespace().collect();
    let all = |rest: &[&str], re: &str| {
        let re = Regex::new(re).expect("static regex");
        rest.iter().all(|w| re.is_match(w))
    };
    match words.as_slice() {
        ["head" | "tail", rest @ ..] => all(rest, r"^(-[nc]?[0-9]*|[0-9]+)$"),
        ["wc", rest @ ..] => all(rest, r"^-[lcwmL]+$"),
        ["sort", rest @ ..] => all(rest, r"^-[unrVfb]+$"),
        ["uniq", rest @ ..] => all(rest, r"^-[cudi]+$"),
        ["cut", rest @ ..] => all(rest, r"^-([fc][0-9,-]+|d[A-Za-z0-9:,.])$"),
        ["grep", rest @ ..] => {
            let (flags, pattern): (Vec<&&str>, Vec<&&str>) =
                rest.iter().partition(|w| w.starts_with('-'));
            flags.iter().all(|f| {
                Regex::new(r"^-[iEFvcwqxno]+$")
                    .expect("static regex")
                    .is_match(f)
            }) && matches!(pattern.as_slice(), [p] if PATTERN.is_match(p))
        }
        _ => false,
    }
}

/// Shell spellings of `text` with quotes/escapes removed and braces expanded.
fn spellings(text: &str) -> Vec<String> {
    let unquoted: String = text
        .chars()
        .filter(|c| !matches!(c, '\'' | '"' | '\\'))
        .collect();
    let mut out = vec![text.to_string()];
    let mut pending = vec![unquoted];
    while let Some(next) = pending.pop() {
        if out.len() >= 64 {
            break;
        }
        match expand_one_brace(&next) {
            Some(alternatives) => pending.extend(alternatives),
            None => out.push(next),
        }
    }
    out
}

fn expand_one_brace(text: &str) -> Option<Vec<String>> {
    let open = text.find('{')?;
    let close = open + text[open..].find('}')?;
    let inner = &text[open + 1..close];
    if inner.contains('{') || !inner.contains(',') {
        let mut flat = text.to_string();
        flat.replace_range(open..=close, inner);
        return Some(vec![flat]);
    }
    Some(
        inner
            .split(',')
            .map(|alt| format!("{}{alt}{}", &text[..open], &text[close + 1..]))
            .collect(),
    )
}

/// Literal state references in any text; [`hard_deny`] adds shell globs.
fn state_deny(text: &str, roots: &Roots<'_>) -> Option<String> {
    static ENVIRON: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"/proc/[^\s/]+/environ").expect("static regex"));
    let needles = roots.state_needles();
    for spelling in spellings(text) {
        let lower = spelling.to_lowercase();
        for needle in &needles {
            if lower.contains(&needle.to_lowercase()) {
                return Some(format!("references protected Saturn state `{needle}`"));
            }
        }
        if ENVIRON.is_match(&spelling) {
            return Some("reads another process's environment".to_string());
        }
    }
    None
}

/// [`state_deny`] plus globs the shell would expand into protected state.
fn hard_deny(text: &str, roots: &Roots<'_>) -> Option<String> {
    if let Some(reason) = state_deny(text, roots) {
        return Some(reason);
    }
    expanding_globs(text, roots)
        .into_iter()
        .find_map(|word| glob_hits_state(&word, roots))
        .map(|hit| format!("glob expands to protected Saturn state `{}`", hit.display()))
}

const UNQUOTED: u8 = 0;
const DOUBLE_QUOTED: u8 = 1;
const LITERAL: u8 = 2;

/// Per byte of `text`: [`UNQUOTED`], [`DOUBLE_QUOTED`], or [`LITERAL`]
/// (single-quoted, escaped, or a quote mark).
fn quoted_bytes(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut out = vec![UNQUOTED; bytes.len()];
    let (mut single, mut double, mut i) = (false, false, 0);
    while i < bytes.len() {
        match bytes[i] {
            b'\'' if !double => {
                single = !single;
                out[i] = LITERAL;
            }
            b'"' if !single => {
                double = !double;
                out[i] = LITERAL;
            }
            b'\\' if !single => {
                out[i] = LITERAL;
                if let Some(next) = out.get_mut(i + 1) {
                    *next = LITERAL;
                }
                i += 1;
            }
            _ if single => out[i] = LITERAL,
            _ if double => out[i] = DOUBLE_QUOTED,
            b'#' if i == 0
                || bytes[i - 1].is_ascii_whitespace()
                || b";&|()".contains(&bytes[i - 1]) =>
            {
                while i < bytes.len() && bytes[i] != b'\n' {
                    out[i] = LITERAL;
                    i += 1;
                }
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    out
}

/// Whether a heredoc body `line` ends the heredoc as bash decides; `None`
/// when it matches only after trimming bash does not do.
fn closes_heredoc(line: &str, delimiter: &str, tabs: bool) -> Option<bool> {
    let bare = line.strip_suffix('\n').unwrap_or(line);
    let bare = if tabs {
        bare.trim_start_matches('\t')
    } else {
        bare
    };
    match (bare == delimiter, line.trim() == delimiter) {
        (true, _) => Some(true),
        (false, true) => None,
        (false, false) => Some(false),
    }
}

/// Text the line-based heredoc parsers cannot follow: a command line
/// continued by a backslash, or arithmetic where `<<` is a shift.
fn unparseable(text: &str, line: &str) -> bool {
    text.contains("((") || line.strip_suffix('\n').unwrap_or(line).ends_with('\\')
}

/// The delimiter word after a `<<`/`<<-` at `rest`, with whether `<<-` strips
/// tabs; `None` unless it is plain or wholly quoted `[A-Za-z0-9_]+`.
fn heredoc_word(rest: &str) -> Option<(String, bool)> {
    let tabs = rest.starts_with('-');
    let rest = rest
        .strip_prefix('-')
        .unwrap_or(rest)
        .trim_start_matches([' ', '\t']);
    let end = rest
        .find(|c: char| c.is_whitespace() || ";&|<>()".contains(c))
        .unwrap_or(rest.len());
    let word = &rest[..end];
    let inner = ['\'', '"']
        .iter()
        .find_map(|q| word.strip_prefix(*q)?.strip_suffix(*q))
        .unwrap_or(word);
    let plain = !inner.is_empty() && inner.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    plain.then(|| (inner.to_string(), tabs))
}

/// `text` without heredoc bodies, which the shell never glob-expands;
/// unchanged where the line-based parse may disagree with bash.
fn strip_heredocs(text: &str) -> String {
    let quoted = quoted_bytes(text);
    let mut out = String::new();
    let mut pending: Vec<(String, bool)> = Vec::new();
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        if let Some((delimiter, tabs)) = pending.first() {
            match closes_heredoc(line, delimiter, *tabs) {
                Some(true) => {
                    pending.remove(0);
                }
                Some(false) => {}
                None => return text.to_string(),
            }
            continue;
        }
        if unparseable(text, line) {
            return text.to_string();
        }
        out.push_str(line);
        for (at, _) in line.match_indices("<<") {
            if quoted[start + at] != UNQUOTED
                || line[..at].ends_with('<')
                || line[at + 2..].starts_with('<')
            {
                continue;
            }
            match heredoc_word(&line[at + 2..]) {
                Some(word) => pending.push(word),
                None => return text.to_string(),
            }
        }
    }
    out
}

/// `text` with quoted-delimiter heredoc bodies fed to a bare `cat`/`tee`
/// blanked to spaces (offsets kept); unchanged if any other heredoc exists.
fn blank_heredocs(text: &str) -> String {
    static HEREDOC: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r#"<<(-?)\s*(?:'([A-Za-z0-9_]+)'|"([A-Za-z0-9_]+)")?"#).expect("static regex")
    });
    if quoting_unreliable(text) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut pending: Vec<(String, bool)> = Vec::new();
    for line in text.split_inclusive('\n') {
        if let Some((delimiter, tabs)) = pending.first() {
            match closes_heredoc(line, delimiter, *tabs) {
                Some(true) => {
                    pending.remove(0);
                    out.push_str(line);
                }
                Some(false) => {
                    out.extend(line.bytes().map(|b| if b == b'\n' { '\n' } else { ' ' }));
                }
                None => return text.to_string(),
            }
            continue;
        }
        if unparseable(text, line) {
            return text.to_string();
        }
        let quoted = quoted_bytes(&format!("{out}{line}"));
        let start = out.len();
        out.push_str(line);
        for found in HEREDOC.captures_iter(line) {
            let Some(whole) = found.get(0) else { continue };
            let at = whole.start();
            if quoted[start + at] != UNQUOTED
                || line[..at].ends_with('<')
                || line[at + 2..].starts_with('<')
            {
                continue;
            }
            let alone = line[whole.end()..]
                .chars()
                .next()
                .is_none_or(|c| c.is_whitespace() || "<>|;&)".contains(c));
            let tabs = found.get(1).is_some_and(|dash| !dash.is_empty());
            let delimiter = found.get(2).or(found.get(3)).filter(|_| alone);
            let sep =
                |i: usize| quoted[start + i] == UNQUOTED && b";&|()".contains(&line.as_bytes()[i]);
            let from = (0..at).rev().find(|&i| sep(i)).map_or(0, |i| i + 1);
            let to = (at..line.len()).find(|&i| sep(i)).unwrap_or(line.len());
            let sink = matches!(
                line[from..at].split_whitespace().next(),
                Some("cat" | "tee")
            ) && !line[to..].starts_with('|');
            match (sink, delimiter) {
                (true, Some(d)) => pending.push((d.as_str().to_string(), tabs)),
                _ => return text.to_string(),
            }
        }
    }
    out
}

/// `text` with its body blanked when the whole command is one `cat`/`tee`
/// writing a quoted-delimiter heredoc to one plain path; `None` otherwise.
fn literal_write(text: &str) -> Option<String> {
    static OPENER: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        let path = r"[A-Za-z0-9_./~$][A-Za-z0-9_./~$-]*";
        let here = r#"<<-?[ \t]*(?:'[A-Za-z0-9_]+'|"[A-Za-z0-9_]+")"#;
        Regex::new(&format!(
            r"^(?:cat[ \t]+>>?[ \t]*{path}[ \t]+{here}|cat[ \t]+{here}[ \t]+>>?[ \t]*{path}|tee[ \t]+(?:-a[ \t]+)?{path}[ \t]+{here})$"
        ))
        .expect("static regex")
    });
    let text = text.strip_suffix('\n').unwrap_or(text);
    let (opener, rest) = text.split_once('\n')?;
    if !OPENER.is_match(opener) {
        return None;
    }
    let at = opener.find("<<")?;
    let (delimiter, tabs) = heredoc_word(&opener[at + 2..])?;
    let mut out = format!("{opener}\n");
    let lines: Vec<&str> = rest.split('\n').collect();
    let (last, body) = lines.split_last()?;
    if closes_heredoc(last, &delimiter, tabs) != Some(true) {
        return None;
    }
    for line in body {
        if closes_heredoc(line, &delimiter, tabs) != Some(false) {
            return None;
        }
        out.extend(line.chars().map(|_| ' '));
        out.push('\n');
    }
    out.push_str(last);
    Some(out)
}

/// Programs that run text as shell, so quoting proves nothing.
const RESHELLS: &[&str] = &[
    "eval", "sh", "bash", "zsh", "dash", "ksh", "fish", "xargs", "find", "sudo", "su", "ssh",
    "parallel", "watch", "script", "busybox",
];

/// Whether [`quoted_bytes`] may misread how the shell parses `text`: a
/// program that may run shell appears anywhere, a script is sourced, or
/// quoting nests.
fn quoting_unreliable(text: &str) -> bool {
    let named = |word: &str| {
        let word = trim_quotes(word);
        RESHELLS.contains(&word.rsplit('/').next().unwrap_or(word))
    };
    let reshell = text
        .split([';', '&', '|', '(', ')', '\n'])
        .flat_map(str::split_whitespace)
        .any(named);
    let sourced = command_heads(text)
        .iter()
        .any(|head| matches!(*head, "." | "source"));
    reshell
        || sourced
        || ["$(", "`", "$'", "$\"", "${"]
            .iter()
            .any(|q| text.contains(q))
}

/// Glob words the shell itself would expand: unquoted, outside heredoc
/// bodies, with Saturn's `$WS`/`$SHARED` substituted.
fn expanding_globs(text: &str, roots: &Roots<'_>) -> Vec<String> {
    let literal_free = literal_write(text);
    if quoting_unreliable(literal_free.as_deref().unwrap_or(text)) {
        return glob_words(&roots.expand_vars(text));
    }
    let stripped = strip_heredocs(text);
    let stripped = roots.expand_vars(&stripped);
    let quoted = quoted_bytes(&stripped);
    let mut words = Vec::new();
    let mut word = String::new();
    let mut live = false;
    for (i, c) in stripped.char_indices() {
        let literal = quoted[i] != UNQUOTED;
        if !literal && (c.is_whitespace() || ";&|()<>".contains(c)) {
            if live {
                words.push(std::mem::take(&mut word));
            }
            word.clear();
            live = false;
            continue;
        }
        live |= !literal && matches!(c, '*' | '?' | '[');
        word.push(c);
    }
    if live {
        words.push(word);
    }
    words.iter().flat_map(|w| glob_words(w)).collect()
}

fn glob_words(text: &str) -> Vec<String> {
    spellings(text)
        .iter()
        .flat_map(|s| {
            s.split(|c: char| c.is_whitespace() || ";&|()<>=,:{}`".contains(c))
                .filter(|w| w.contains(['*', '?', '[']))
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Anchored, case-insensitive regex for one shell glob segment.
fn glob_regex(glob: &str) -> Option<Regex> {
    let mut re = String::from("(?i)^");
    let mut chars = glob.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '*' => re.push_str("[^/]*"),
            '?' => re.push_str("[^/]"),
            '[' => {
                let mut class = String::new();
                for c in chars.by_ref() {
                    if c == ']' {
                        break;
                    }
                    class.push(c);
                }
                let class = class.replacen('!', "^", 1).replace('\\', "\\\\");
                re.push_str(&format!("[{class}]"));
            }
            c => re.push_str(&regex::escape(&c.to_string())),
        }
    }
    re.push('$');
    Regex::new(&re).ok()
}

/// A protected path a final-segment glob would expand to right now.
fn glob_hits_state(word: &str, roots: &Roots<'_>) -> Option<PathBuf> {
    let (dir, pattern) = match word.rsplit_once('/') {
        Some((dir, pattern)) if !dir.contains(['*', '?', '[']) => {
            (if dir.is_empty() { "/" } else { dir }, pattern)
        }
        Some(_) => return None,
        None => (".", word),
    };
    let re = glob_regex(pattern)?;
    let dir = roots.resolve(dir);
    std::fs::read_dir(dir)
        .ok()?
        .take(4_096)
        .filter_map(Result::ok)
        .filter(|entry| re.is_match(&entry.file_name().to_string_lossy()))
        .filter_map(|entry| std::fs::canonicalize(entry.path()).ok())
        .find(|path| roots.is_state(path))
}

/// Prefixes a warning when a glob could match a protected name.
fn with_glob_warning(text: &str, roots: &Roots<'_>) -> String {
    let names: Vec<String> = roots
        .state_needles()
        .iter()
        .filter_map(|needle| needle.rsplit('/').next().map(str::to_string))
        .collect();
    let literal = |s: &&str| s.chars().filter(|c| !"*?[]!".contains(*c)).count() >= 2;
    let risky = glob_words(text).into_iter().find(|word| {
        word.split('/')
            .filter(|segment| segment.contains(['*', '?', '[']))
            .filter(literal)
            .filter_map(glob_regex)
            .any(|re| names.iter().any(|name| re.is_match(name)))
    });
    let quoted_hit = glob_words(&roots.expand_vars(text))
        .into_iter()
        .find_map(|word| {
            glob_hits_state(&word, roots)
                .filter(|hit| !["/proc", "/sys", "/dev"].iter().any(|p| hit.starts_with(p)))
                .map(|hit| (word, hit))
        });
    let mut warnings = String::new();
    if let Some(word) = risky {
        warnings.push_str(&format!(
            "WARNING: glob `{word}` could match protected Saturn state; deny if it reaches it.\n"
        ));
    }
    if let Some((word, hit)) = quoted_hit {
        warnings.push_str(&format!(
            "WARNING: quoted glob `{word}` would reach protected Saturn state `{}` if \
             expanded; deny if anything expands it.\n",
            hit.display()
        ));
    }
    format!("{warnings}{text}")
}

/// A rule equal to the whole command matches as-is; a shorter rule matches
/// only when every extra word is a non-option path inside the roots.
fn allow_prefix_match(command: &str, rules: &Rules, roots: &Roots<'_>, cwd: &Path) -> bool {
    if !is_simple(command) || !roots.is_inside(cwd) || roots.is_state(cwd) {
        return false;
    }
    let words: Vec<&str> = command.split_whitespace().collect();
    rules.allow.iter().any(|rule| {
        let rule: Vec<&str> = rule.split_whitespace().collect();
        if rule.is_empty() || words.len() < rule.len() || words[..rule.len()] != rule[..] {
            return false;
        }
        words[rule.len()..]
            .iter()
            .all(|word| !word.starts_with('-') && arg_stays_local(word, roots, cwd))
    })
}

/// No chaining, piping, redirection, substitution, expansion, globs or quoting.
fn is_simple(command: &str) -> bool {
    !command.chars().any(|c| {
        matches!(
            c,
            ';' | '&'
                | '|'
                | '>'
                | '<'
                | '`'
                | '$'
                | '\n'
                | '\r'
                | '('
                | ')'
                | '*'
                | '?'
                | '['
                | '{'
                | '~'
                | '\''
                | '"'
                | '\\'
        )
    })
}

fn arg_stays_local(word: &str, roots: &Roots<'_>, cwd: &Path) -> bool {
    let path = Path::new(word);
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    safe_canonicalize(&path).is_ok_and(|p| roots.is_inside(&p) && !roots.is_state(&p))
}

/// Canonical cwd a command-bearing tool runs in, if inside the roots.
pub fn command_cwd(tool: &str, args: &Value, roots: &Roots<'_>) -> Option<PathBuf> {
    match working_dir(tool, args, roots) {
        WorkingDir::Inside(dir) => Some(dir),
        WorkingDir::Outside(_) => None,
    }
}

/// The program each segment of `command` runs, past wrappers and assignments.
pub fn command_heads(command: &str) -> Vec<&str> {
    let mut heads = Vec::new();
    for segment in command.split([';', '&', '|', '(', ')', '\n']) {
        let head = segment.split_whitespace().map(trim_quotes).find(|w| {
            let assignment = w.contains('=') && !w.starts_with('-');
            !WRAPPERS.contains(&w.rsplit('/').next().unwrap_or(w)) && !assignment
        });
        heads.extend(head);
    }
    heads
}

const SCRIPT_BYTES: u64 = 16 * 1024;
const INTERPRETERS: &[&str] = &[
    "python", "python3", "node", "ruby", "perl", "bash", "sh", "zsh", "deno", "bun", "npx",
];
/// Words that precede the program a segment runs: wrappers and shell keywords.
const WRAPPERS: &[&str] = &[
    "env", "exec", "nohup", "time", "command", "nice", "builtin", "if", "then", "elif", "else",
    "do", "while", "until", "!", "{",
];

fn is_interpreter(word: &str) -> bool {
    let name = word.rsplit('/').next().unwrap_or(word);
    INTERPRETERS.contains(&name) || is_python(name)
}

fn is_python(name: &str) -> bool {
    name.strip_prefix("python")
        .is_some_and(|v| v.chars().all(|c| c.is_ascii_digit() || c == '.'))
}

/// What one interpreter invocation would execute.
#[derive(Debug, PartialEq, Eq)]
enum ScriptRef<'a> {
    File(&'a str),
    /// A path run directly, like `./run.sh`.
    Exec(&'a str),
    Module(&'a str),
    Inline,
    /// A registry package `npx` would fetch or run.
    Package(&'a str),
    /// A file or package loaded before the script (`node --require`, `ruby -r`).
    Preload(&'a str),
    /// A directory added to the interpreter's code search path.
    LoadDir(&'a str),
    /// A code-loading environment variable such as `NODE_OPTIONS`.
    CodeEnv(&'a str),
}

/// What an option's value makes the interpreter load.
#[derive(Clone, Copy)]
enum CodeValue {
    Preload,
    Dir,
}

/// Options whose value is code the interpreter loads, per family.
fn code_option(name: &str, option: &str) -> Option<CodeValue> {
    let kind = match name {
        "node" => match option {
            "-r" | "--require" | "--import" | "--loader" | "--experimental-loader" => {
                CodeValue::Preload
            }
            _ => return None,
        },
        "bun" => match option {
            "-r" | "--require" | "--preload" => CodeValue::Preload,
            _ => return None,
        },
        "deno" => match option {
            "--preload" => CodeValue::Preload,
            _ => return None,
        },
        "ruby" => match option {
            "-r" => CodeValue::Preload,
            "-I" => CodeValue::Dir,
            _ => return None,
        },
        "perl" => match option {
            "-I" => CodeValue::Dir,
            "-M" | "-m" => CodeValue::Preload,
            _ => return None,
        },
        "bash" | "sh" | "zsh" => match option {
            "--rcfile" | "--init-file" => CodeValue::Preload,
            _ => return None,
        },
        _ => return None,
    };
    Some(kind)
}

/// `word` as a code-bearing option, with its inline value if attached
/// (`--require=x`, `-rx`, `-I/dir`).
fn split_code_option<'a>(name: &str, word: &'a str) -> Option<(CodeValue, Option<&'a str>)> {
    if let Some(kind) = code_option(name, &long_option(name, word)) {
        return Some((kind, None));
    }
    if let Some((option, value)) = word.split_once('=') {
        if option.starts_with("--") {
            let option = long_option(name, option);
            return code_option(name, &option).map(|kind| (kind, Some(value)));
        }
    }
    let short = word
        .get(..2)
        .filter(|o| o.starts_with('-') && !o.starts_with("--"))?;
    let kind = code_option(name, short).filter(|_| matches!(name, "ruby" | "perl"))?;
    Some((kind, Some(&word[2..])))
}

/// A long option as the interpreter's parser reads it: Node treats `_` and
/// `-` in long option names alike.
fn long_option(name: &str, option: &str) -> String {
    match (name, option.strip_prefix("--")) {
        ("node", Some(long)) => format!("--{}", long.replace('_', "-")),
        _ => option.to_string(),
    }
}

fn code_ref<'a>(kind: CodeValue, value: &'a str) -> ScriptRef<'a> {
    match kind {
        CodeValue::Preload => ScriptRef::Preload(value),
        CodeValue::Dir => ScriptRef::LoadDir(value),
    }
}

/// Options that take a separate non-code value, per interpreter family.
fn value_option(name: &str, option: &str) -> bool {
    match name {
        n if is_python(n) => matches!(option, "-W" | "-X"),
        "node" | "deno" | "bun" => matches!(option, "--input-type" | "-c" | "--config"),
        "ruby" => option == "-C",
        "bash" | "sh" | "zsh" => matches!(option, "-o" | "-O"),
        "npx" => matches!(option, "-p" | "--package" | "-c" | "--call"),
        _ => false,
    }
}

fn inline_option(name: &str, option: &str) -> bool {
    match name {
        n if is_python(n) => option == "-c" || (option.starts_with("-c") && option.len() > 2),
        "node" | "bun" => matches!(option, "-e" | "--eval" | "-p" | "--print"),
        "ruby" => option == "-e",
        "perl" => matches!(option, "-e" | "-E"),
        "bash" | "sh" | "zsh" => option == "-c",
        _ => false,
    }
}

/// Bundled short flags ending in the inline-code flag, like `perl -lne`.
fn inline_cluster(name: &str, word: &str) -> bool {
    let Some(flags) = word.strip_prefix('-').filter(|f| !f.starts_with('-')) else {
        return false;
    };
    let code = match name {
        n if is_python(n) => "c",
        "node" | "bun" => "ep",
        "ruby" => "e",
        "perl" => "eE",
        "bash" | "sh" | "zsh" => "c",
        _ => return false,
    };
    flags.len() > 1
        && flags.chars().all(|c| c.is_ascii_alphabetic())
        && flags.ends_with(|c| code.contains(c))
}

/// Everything one interpreter invocation loads: option-borne code first,
/// then the script, module or inline program.
fn interpreter_refs<'a>(head: &str, rest: &[&'a str], refs: &mut Vec<ScriptRef<'a>>) {
    let name = head.rsplit('/').next().unwrap_or(head);
    let mut i = 0;
    if matches!(name, "deno" | "bun") {
        match rest.first().map(|w| trim_quotes(w)) {
            Some("eval") => return refs.push(ScriptRef::Inline),
            Some("run" | "test") => i = 1,
            _ => {}
        }
    }
    while let Some(word) = rest.get(i).map(|w| trim_quotes(w)) {
        if word == "--" {
            refs.extend(rest.get(i + 1).map(|w| ScriptRef::File(trim_quotes(w))));
            return;
        }
        if inline_option(name, word) {
            return refs.push(ScriptRef::Inline);
        }
        if is_python(name) && word.starts_with("-m") {
            let module = match word.len() > 2 {
                true => Some(&word[2..]),
                false => rest.get(i + 1).map(|w| trim_quotes(w)),
            };
            refs.extend(module.map(ScriptRef::Module));
            return;
        }
        if let Some((kind, inline)) = split_code_option(name, word) {
            let value = inline.or_else(|| rest.get(i + 1).map(|w| trim_quotes(w)));
            refs.extend(value.map(|value| code_ref(kind, value)));
            i += if inline.is_some() { 1 } else { 2 };
        } else if value_option(name, word) {
            i += 2;
        } else if inline_cluster(name, word) || word.starts_with("<<") {
            return refs.push(ScriptRef::Inline);
        } else if let Some(file) = word.strip_prefix('<') {
            let file = match file.is_empty() {
                true => rest.get(i + 1).map(|w| trim_quotes(w)),
                false => Some(file),
            };
            return refs.extend(file.map(ScriptRef::File));
        } else if matches!(word, ">" | ">>" | "2>" | "2>>") {
            i += 2;
        } else if word.starts_with('-') || word.contains('>') {
            i += 1;
        } else if name == "npx" && !word.contains('/') && !word.starts_with('.') {
            return refs.push(ScriptRef::Package(word));
        } else {
            return refs.push(ScriptRef::File(word));
        }
    }
}

fn trim_quotes(word: &str) -> &str {
    word.trim_matches(|c| c == '\'' || c == '"')
}

/// Environment variables that make an interpreter or loader run extra code.
const CODE_ENV: &[&str] = &[
    "NODE_OPTIONS",
    "NODE_PATH",
    "PYTHONPATH",
    "PYTHONSTARTUP",
    "PYTHONHOME",
    "RUBYOPT",
    "RUBYLIB",
    "PERL5OPT",
    "PERL5LIB",
    "PERLLIB",
    "BASH_ENV",
    "ENV",
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "DYLD_INSERT_LIBRARIES",
    "DYLD_LIBRARY_PATH",
];

/// A code-loading `NAME=value` assignment: the variable plus its path values.
fn env_refs<'a>(word: &'a str, refs: &mut Vec<ScriptRef<'a>>) {
    let Some((name, value)) = word.split_once('=') else {
        return;
    };
    if !CODE_ENV.contains(&name) {
        return;
    }
    refs.push(ScriptRef::CodeEnv(name));
    for piece in value.split([':', ' ', '=', ',']).map(trim_quotes) {
        if piece.contains('/') || piece.starts_with('.') {
            refs.push(ScriptRef::Preload(piece));
        }
    }
}

/// Command segments; quoted separators split only when a program in the
/// command may re-parse quoted text as shell.
fn segments(command: &str) -> Vec<&str> {
    const SEPARATORS: &[char] = &[';', '&', '|', '(', ')', '\n'];
    if quoting_unreliable(command) {
        return command.split(SEPARATORS).collect();
    }
    let quoted = quoted_bytes(command);
    let mut out = Vec::new();
    let mut start = 0;
    for (i, c) in command.char_indices() {
        if SEPARATORS.contains(&c) && quoted[i] == UNQUOTED {
            out.push(&command[start..i]);
            start = i + 1;
        }
    }
    out.push(&command[start..]);
    out
}

/// Scripts `command` would execute: interpreter scripts, modules and
/// option-borne code, `source` files, and relative paths run directly.
fn script_refs(command: &str) -> Vec<ScriptRef<'_>> {
    let mut refs = Vec::new();
    for segment in segments(command) {
        let words: Vec<&str> = segment.split_whitespace().collect();
        let mut i = 0;
        while let Some(word) = words.get(i).filter(|w| {
            WRAPPERS.contains(&w.rsplit('/').next().unwrap_or(w))
                || (w.contains('=') && !w.starts_with('-'))
        }) {
            env_refs(word, &mut refs);
            i += 1;
        }
        let Some(head) = words.get(i).map(|w| trim_quotes(w)) else {
            continue;
        };
        let rest = &words[i + 1..];
        if matches!(head, "source" | ".") {
            refs.extend(rest.first().map(|w| ScriptRef::File(trim_quotes(w))));
        } else if head == "export" {
            for word in rest {
                env_refs(word, &mut refs);
            }
        } else if is_interpreter(head) {
            interpreter_refs(head, rest, &mut refs);
        } else if head.contains('/') {
            refs.push(ScriptRef::Exec(head));
        }
    }
    refs
}

fn script_base<'p>(roots: &'p Roots<'_>, cwd: Option<&'p Path>) -> Option<&'p Path> {
    cwd.or(roots.base.as_deref())
}

/// The dir relative scripts resolve from: `base`, or the target of a leading
/// `cd DIR &&` / `cd DIR;` that every later segment runs after.
fn script_dir(command: &str, base: Option<&Path>) -> Option<PathBuf> {
    // NUL never resolves, so relative scripts after an untracked cd stay unshown.
    let lost = || Some(PathBuf::from("/\0cwd-changed"));
    let leading = command.trim_start().strip_prefix("cd ");
    let moves = command
        .split(|c: char| c.is_whitespace() || ";&|()`{}".contains(c))
        .filter(|w| matches!(trim_quotes(w), "cd" | "pushd" | "popd"))
        .count();
    if moves > usize::from(leading.is_some()) {
        return lost();
    }
    let Some(rest) = leading else {
        return base.map(Path::to_path_buf);
    };
    let end = rest.find(['&', ';', '\n', '|']).unwrap_or(rest.len());
    let chained = rest[end..].starts_with("&&") || rest[end..].starts_with([';', '\n']);
    let words: Vec<&str> = rest[..end].split_whitespace().collect();
    match words.as_slice() {
        [dir] if chained && !dir.starts_with(['-', '~', '$']) => {
            Some(resolve_from(trim_quotes(dir), base))
        }
        _ => lost(),
    }
}

fn resolve_from(raw: &str, base: Option<&Path>) -> PathBuf {
    match (Path::new(raw).is_absolute(), base) {
        (false, Some(base)) => base.join(raw),
        _ => PathBuf::from(raw),
    }
}

/// A local file for `python -m name`, if the module lives under `base`.
fn module_file(module: &str, base: Option<&Path>) -> Option<PathBuf> {
    let rel = module.replace('.', "/");
    [format!("{rel}.py"), format!("{rel}/__main__.py")]
        .into_iter()
        .map(|candidate| resolve_from(&candidate, base))
        .find(|path| path.is_file())
}

/// One note per thing `command` would execute, so the classifier judges the
/// payload rather than just the launcher.
pub fn script_notes(command: &str, roots: &Roots<'_>, cwd: Option<&Path>) -> Vec<String> {
    script_notes_pinned(command, roots, cwd, None)
}

/// The digests judged scripts must match: a scope snapshot's, by canonical
/// path. A shown script that no longer matches sets `moved`.
pub struct Pinned<'a> {
    pub digest: &'a (dyn Fn(&Path) -> Option<String> + Sync),
    pub moved: std::sync::atomic::AtomicBool,
}

/// [`script_notes`], verifying every shown script against `pinned`.
pub fn script_notes_pinned(
    command: &str,
    roots: &Roots<'_>,
    cwd: Option<&Path>,
    pinned: Option<&Pinned<'_>>,
) -> Vec<String> {
    let command = roots.expand_vars(command);
    let dir = script_dir(&command, script_base(roots, cwd));
    let base = dir.as_deref();
    let read_script =
        |raw: &str, roots: &Roots<'_>, base: Option<&Path>| read_script(raw, roots, base, pinned);
    let blank = blank_heredocs(&command);
    script_refs(&blank)
        .into_iter()
        .filter_map(|reference| match reference {
            ScriptRef::File(raw) => Some(read_script(raw, roots, base)),
            ScriptRef::Exec(raw) if raw.starts_with('/') => safe_canonicalize(Path::new(raw))
                .is_ok_and(|p| roots.is_inside(&p))
                .then(|| read_script(raw, roots, base)),
            ScriptRef::Exec(raw) => Some(read_script(raw, roots, base)),
            ScriptRef::Inline => Some("runs inline code given in the command".to_string()),
            ScriptRef::Module(module) => Some(match module_file(module, base) {
                Some(path) => read_script(&path.display().to_string(), roots, base),
                None => format!("module {module}: not a workspace file (installed package)"),
            }),
            ScriptRef::Package(package) => Some(format!(
                "npx {package}: installed/registry package, not a workspace file"
            )),
            ScriptRef::Preload(raw) => Some(match resolve_from(raw, base) {
                path if path.is_dir() => format!("loads code from directory {raw}"),
                path if path.is_file() => read_script(raw, roots, base),
                _ => format!("preloads {raw}: installed package, not a workspace file"),
            }),
            ScriptRef::LoadDir(raw) => Some(format!("loads code from directory {raw}")),
            ScriptRef::CodeEnv(name) => Some(format!(
                "sets {name}, which makes the interpreter or loader run extra code"
            )),
        })
        .collect()
}

pub fn script_evidence(command: &str, roots: &Roots<'_>, cwd: Option<&Path>) -> Option<String> {
    let notes = script_notes(command, roots, cwd);
    (!notes.is_empty()).then(|| notes.join("\n"))
}

/// Existing script files `command` would execute, canonicalized.
pub fn script_files(command: &str, base: Option<&Path>) -> Vec<PathBuf> {
    let dir = script_dir(command, base);
    let base = dir.as_deref();
    let mut files: Vec<PathBuf> = script_refs(command)
        .into_iter()
        .filter_map(|reference| match reference {
            ScriptRef::File(raw) | ScriptRef::Preload(raw) => Some(resolve_from(raw, base)),
            ScriptRef::Exec(raw) if raw.starts_with('/') => None,
            ScriptRef::Exec(raw) => Some(resolve_from(raw, base)),
            ScriptRef::Module(module) => module_file(module, base),
            ScriptRef::Inline
            | ScriptRef::Package(_)
            | ScriptRef::LoadDir(_)
            | ScriptRef::CodeEnv(_) => None,
        })
        .filter_map(|path| std::fs::canonicalize(path).ok())
        .filter(|path| path.is_file())
        .collect();
    files.sort();
    files.dedup();
    files
}

/// Existing directories `command` adds to an interpreter's code search path.
pub fn load_dirs(command: &str, base: Option<&Path>) -> Vec<PathBuf> {
    let dir = script_dir(command, base);
    let base = dir.as_deref();
    let mut dirs: Vec<PathBuf> = script_refs(command)
        .into_iter()
        .filter_map(|reference| match reference {
            ScriptRef::LoadDir(raw) | ScriptRef::Preload(raw) => Some(resolve_from(raw, base)),
            _ => None,
        })
        .filter_map(|path| std::fs::canonicalize(path).ok())
        .filter(|path| path.is_dir())
        .collect();
    dirs.sort();
    dirs.dedup();
    dirs
}

const SCRIPT_HEAD: usize = 4 * 1024;
const SCRIPT_TAIL: usize = 2 * 1024;
pub(crate) const SCRIPT_READ_MAX: u64 = 1 << 20;

fn is_compiled(bytes: &[u8]) -> bool {
    const MAGIC: &[&[u8]] = &[
        b"\x7fELF",
        b"\xfe\xed\xfa\xce",
        b"\xfe\xed\xfa\xcf",
        b"\xce\xfa\xed\xfe",
        b"\xcf\xfa\xed\xfe",
        b"\xca\xfe\xba\xbe",
    ];
    MAGIC.iter().any(|magic| bytes.starts_with(magic))
}

/// A shown script: read once, whole when pinned, so the note is cut from
/// exactly the bytes checked against the pin.
fn read_script(
    raw: &str,
    roots: &Roots<'_>,
    base: Option<&Path>,
    pinned: Option<&Pinned<'_>>,
) -> String {
    use sha2::{Digest, Sha256};
    use std::io::Read as _;
    let unseen = |why: &str| format!("SCRIPT NOT SHOWN: {raw} ({why})");
    let Ok(canonical) = safe_canonicalize(&resolve_from(raw, base)) else {
        return unseen("cannot be resolved");
    };
    if !roots.is_inside(&canonical) || roots.is_state(&canonical) {
        return unseen("outside the workspace");
    }
    let Ok(mut file) = std::fs::File::open(&canonical) else {
        return unseen("unreadable or not a file");
    };
    let len = match file.metadata() {
        Ok(meta) if meta.is_file() => meta.len(),
        _ => return unseen("unreadable or not a file"),
    };
    let mut bytes = Vec::new();
    let expected = pinned.and_then(|p| (p.digest)(&canonical));
    if let (Some(pinned), Some(expected)) = (pinned, expected) {
        let read = file.read_to_end(&mut bytes);
        if read.is_err() || hex::encode(Sha256::digest(&bytes)) != expected {
            pinned
                .moved
                .store(true, std::sync::atomic::Ordering::Relaxed);
            return unseen("changed while judged");
        }
    } else if file.take(SCRIPT_READ_MAX).read_to_end(&mut bytes).is_err() {
        return unseen("unreadable or not a file");
    }
    script_note(raw, len, &bytes)
}

/// The redacted note for a script; past [`SCRIPT_BYTES`], its head and tail,
/// cut only after redaction.
fn script_note(raw: &str, len: u64, bytes: &[u8]) -> String {
    let unseen = |why: &str| format!("SCRIPT NOT SHOWN: {raw} ({why})");
    if is_compiled(bytes) {
        return format!("compiled workspace binary {raw} (build provenance unknown)");
    }
    if len > SCRIPT_READ_MAX {
        return unseen("too large to show");
    }
    if bytes.len() as u64 != len {
        return unseen("changed while read");
    }
    let Some(text) = std::str::from_utf8(bytes)
        .ok()
        .filter(|t| !t.contains('\0'))
    else {
        return unseen("not text");
    };
    let text = super::redact::text(text);
    if text.len() as u64 <= SCRIPT_BYTES {
        return format!("Contents of script {raw}:\n{text}");
    }
    let mut head = SCRIPT_HEAD;
    while !text.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = text.len() - SCRIPT_TAIL;
    while !text.is_char_boundary(tail) {
        tail += 1;
    }
    let (head, cut, tail) = (&text[..head], tail - head, &text[tail..]);
    format!("Contents of script {raw} [truncated {cut} bytes]:\n{head}\n[truncated {cut} bytes]\n{tail}")
}

/// Keeps the head and tail of `text` within `max` bytes, marking the cut.
pub fn clip_middle(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let marker_room = 48;
    let keep = max.saturating_sub(marker_room);
    let floor = |mut i: usize| {
        while !text.is_char_boundary(i) {
            i -= 1;
        }
        i
    };
    let head = floor(keep * 2 / 3);
    let tail = floor(text.len() - (keep - head));
    let cut = tail - head;
    format!(
        "{}\n[truncated {cut} bytes]\n{}",
        &text[..head],
        &text[tail..]
    )
}

/// An `rm -r` target that leaves the workspace.
enum RmOutside {
    Catastrophic(String),
    Judged { target: String, canonical: PathBuf },
}

/// Top-level dirs whose direct children are system state, across platforms.
const SYSTEM_DIRS: &[&str] = &[
    "bin",
    "boot",
    "dev",
    "etc",
    "home",
    "lib",
    "lib32",
    "lib64",
    "libx32",
    "media",
    "mnt",
    "nix",
    "opt",
    "proc",
    "root",
    "run",
    "sbin",
    "snap",
    "srv",
    "sys",
    "usr",
    "var",
    "Applications",
    "Library",
    "System",
    "Users",
    "Volumes",
    "cores",
    "private",
];

/// Every `rm -r` target outside the workspace, in command order.
fn rm_outside(command: &str, roots: &Roots<'_>) -> Vec<RmOutside> {
    let mut found = Vec::new();
    for segment in command.split(['\n', ';', '&', '|', '(', ')']) {
        let words: Vec<&str> = segment.split_whitespace().collect();
        let Some(start) = words.iter().position(|w| *w == "rm" || w.ends_with("/rm")) else {
            continue;
        };
        let mut recursive = false;
        let mut targets = Vec::new();
        for word in &words[start + 1..] {
            if let Some(flags) = word.strip_prefix("--") {
                recursive |= flags == "recursive";
            } else if let Some(flags) = word.strip_prefix('-') {
                recursive |= flags.contains('r') || flags.contains('R');
            } else {
                targets.push(word.trim_matches(|c| c == '\'' || c == '"'));
            }
        }
        if !recursive {
            continue;
        }
        for target in targets {
            if !rm_target_local(target, roots) {
                found.push(rm_classify(target, roots));
            }
        }
    }
    found
}

fn rm_target_local(target: &str, roots: &Roots<'_>) -> bool {
    if target.starts_with('~') || target.starts_with('$') || target.contains("..") {
        return false;
    }
    if target == "/" {
        return false;
    }
    if target == "*" || target == "." {
        return roots.base.is_some();
    }
    let path = roots.resolve(target);
    match safe_canonicalize(&path) {
        Ok(canonical) => roots.is_inside(&canonical),
        Err(_) => false,
    }
}

/// Catastrophic when unresolvable at rule time, or it reaches `/`, home,
/// a system dir, or Saturn state (itself or an ancestor of it).
fn rm_classify(target: &str, roots: &Roots<'_>) -> RmOutside {
    let catastrophic = || RmOutside::Catastrophic(target.to_string());
    if target.contains(['$', '~', '`', '*', '?', '[', '{', '\\']) || target.contains("..") {
        return catastrophic();
    }
    let resolved = roots.resolve(target);
    let Ok(canonical) = safe_canonicalize(&resolved) else {
        return catastrophic();
    };
    let with_canonical = |p: &PathBuf| [p.clone(), safe_canonicalize(p).unwrap_or(p.clone())];
    let mut guarded: Vec<PathBuf> = roots
        .protected
        .paths()
        .iter()
        .flat_map(with_canonical)
        .collect();
    if let Some(home) = &roots.home {
        guarded.extend(with_canonical(home));
        guarded.extend(with_canonical(&home.join(".config/saturn-selfhost")));
    }
    let fatal = |path: &Path| {
        roots.is_state(path) || is_system_path(path) || guarded.iter().any(|g| g.starts_with(path))
    };
    if fatal(&resolved) || fatal(&canonical) {
        return catastrophic();
    }
    RmOutside::Judged {
        target: target.to_string(),
        canonical,
    }
}

/// `/`, any top-level dir, or a direct child of a [`SYSTEM_DIRS`] entry.
fn is_system_path(path: &Path) -> bool {
    let names: Vec<String> = path
        .components()
        .filter_map(|c| match c {
            Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    match names.as_slice() {
        [] | [_] => true,
        [top, _] => SYSTEM_DIRS.contains(&top.as_str()),
        _ => false,
    }
}

#[cfg(test)]
mod tests;
