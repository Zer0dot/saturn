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

    /// The block reason for the first deny pattern matching `subject`.
    fn deny_match(&self, subject: &str) -> Option<String> {
        self.deny
            .iter()
            .find(|pattern| compile(pattern).is_ok_and(|re| re.is_match(subject)))
            .map(|pattern| format!("matches deny rule `{pattern}`"))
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
            if !text.contains(name) {
                continue;
            }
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

    pub fn resolve_path(&self, raw: &str) -> PathBuf {
        resolve_from(raw, self.base.as_deref())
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
    crate::tools::spec(tool).map_or(Tier::Call, |spec| spec.tier)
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
    crate::util::truncate(&text, 500)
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
        Tier::Static if tool == "recursive_remove" => rules
            .deny_match(&format!("{tool} {args}"))
            .map_or(Verdict::Allow, Verdict::Block),
        Tier::Static => Verdict::Allow,
        Tier::File => str_arg(args, "path").map_or(Verdict::Allow, |path| {
            evaluate_file(tool, path, args, roots).0
        }),
        Tier::Command if tool == "shell_write" => {
            let input = command_text(tool, args).unwrap_or_default();
            // The shell's current directory is unknown.
            match static_deny_in(&input, rules, roots, None) {
                Some(reason) => Verdict::Block(reason),
                None => Verdict::Judge(judge_subject(&input, roots, None)),
            }
        }
        Tier::HttpConfig => {
            let subject = http_config_subject(tool, args);
            // The subject hides header values and bodies, so scan the raw args.
            match state_deny(&args.to_string(), roots).or_else(|| rules.deny_match(&subject)) {
                Some(reason) => Verdict::Block(reason),
                None => Verdict::Judge(subject),
            }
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
            if let Some(reason) = state_deny(&subject, roots).or_else(|| rules.deny_match(&subject))
            {
                return Verdict::Block(reason);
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
        (Verdict::Allow, _) => Some(ApprovedTarget::Within {
            roots: roots.allowed.clone(),
            home: roots.home.clone(),
            write: true,
        }),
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
    let verdict = match verdict {
        Verdict::Block(_) => verdict,
        Verdict::Allow if !is_exec_bearing(path, roots) => Verdict::Allow,
        Verdict::Allow => Verdict::Judge(write_subject(
            tool,
            &format!("{path} (exec-bearing: may run later)"),
            args,
        )),
        Verdict::Judge(subject) => Verdict::Judge(write_subject(tool, &subject, args)),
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
    let denied =
        state_deny(&subject, roots).or_else(|| rules.deny_match(&format!("{subject} {target}")));
    match denied {
        Some(reason) => Verdict::Block(reason),
        None => Verdict::Judge(format!("HTTP integration target: {target}\n{subject}")),
    }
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
    safe_canonicalize(&roots.resolve_path(raw))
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
        std::fs::metadata(canonical)
            .is_ok_and(|m| !m.is_dir() && m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    false
}

enum WorkingDir {
    Inside(PathBuf),
    Outside(String),
}

/// Canonical cwd for `bash`/`publish_app`; outside the roots it is judged.
fn working_dir(tool: &str, args: &Value, roots: &Roots<'_>) -> WorkingDir {
    let given = match (tool, str_arg(args, "working_dir")) {
        ("bash" | "publish_app", Some(dir)) => Some(dir),
        _ => None,
    };
    let dir = given.map_or(roots.base.clone(), |raw| Some(roots.resolve_path(raw)));
    match dir.as_deref().map(safe_canonicalize) {
        Some(Ok(canonical)) if roots.contains(&canonical) => WorkingDir::Inside(canonical),
        _ => WorkingDir::Outside(match (given, &roots.base) {
            (Some(raw), _) => raw.to_string(),
            (None, Some(base)) => base.display().to_string(),
            (None, None) => ".".into(),
        }),
    }
}

/// The verdict on a file path, with the canonical path it was reached on.
fn classify_target(raw: &str, roots: &Roots<'_>) -> (Verdict, Option<PathBuf>) {
    let resolved = roots.resolve_path(raw);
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

fn normal_names(path: &Path) -> Vec<String> {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect()
}

/// A well-known user credential store; reads of it stay judged.
pub(crate) fn is_credential_store(canonical: &Path) -> bool {
    let names = normal_names(canonical);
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
    let Ok(canonical) = safe_canonicalize(&roots.resolve_path(raw)) else {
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
            Ok(target) if roots.contains(&target) => {}
            _ => return Some(current),
        }
    }
    None
}

pub(crate) fn static_deny(command: &str, rules: &Rules, roots: &Roots<'_>) -> Option<String> {
    static_deny_in(command, rules, roots, roots.base.as_deref())
}

/// [`static_deny`] for a command run in `dir`; `None` = unknown.
fn static_deny_in(
    command: &str,
    rules: &Rules,
    roots: &Roots<'_>,
    dir: Option<&Path>,
) -> Option<String> {
    hard_deny(command, roots)
        .or_else(|| rules.deny_match(command))
        .or_else(|| {
            rm_outside(command, roots)
                .into_iter()
                .find_map(|rm| match rm {
                    RmOutside::Catastrophic(target) => {
                        Some(format!("recursive rm of '{target}' outside the workspace"))
                    }
                    RmOutside::Judged { .. } => None,
                })
        })
        .or_else(|| {
            command_risks(command, roots, dir)
                .contains(&HOST_ROOT)
                .then(|| HOST_ROOT.to_string())
        })
}

/// What to change in a command that [`static_deny`] refused with `reason`.
pub(crate) fn denied_change(reason: &str) -> &'static str {
    if reason == HOST_ROOT {
        "Approving it again cannot help. Change its command to mount only the directory it \
         needs instead of `/`."
    } else {
        "Approving it again cannot help. Change its command to one that rule allows."
    }
}

/// The classifier subject, noting each outside recursive rm and risk to weigh.
fn judge_subject(command: &str, roots: &Roots<'_>, dir: Option<&Path>) -> String {
    risk_notes(command, roots, dir) + &with_glob_warning(command, roots)
}

/// One `NOTE:` line for each outside recursive rm and risk of `command`.
pub(super) fn risk_notes(command: &str, roots: &Roots<'_>, dir: Option<&Path>) -> String {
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
    for risk in command_risks(command, roots, dir) {
        notes.push_str(&format!("{RISK_NOTE}{risk}\n"));
    }
    notes
}

/// `cwd` is the canonical directory the command runs in; `None` = outside.
fn evaluate_command(
    command: &str,
    rules: &Rules,
    roots: &Roots<'_>,
    cwd: Option<&Path>,
) -> Verdict {
    let dir = cwd.or(roots.base.as_deref());
    if let Some(reason) = static_deny_in(command, rules, roots, dir) {
        return Verdict::Block(reason);
    }
    if let Some(cwd) = cwd {
        if allow_prefix_match(command, rules, roots, cwd) {
            return Verdict::Allow;
        }
    }
    Verdict::Judge(judge_subject(command, roots, dir))
}

/// Read-only environment lookups (`which`, `command -v`, `type`, `NAME
/// --version`), chained by `&&`/`||`/`;` and optionally piped into filters.
/// Quotes may only wrap a separator-free grep pattern, so splitting is exact.
fn is_probe(command: &str, roots: &Roots<'_>) -> bool {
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
    static OPTIONS: std::sync::LazyLock<Vec<(&str, Regex)>> = std::sync::LazyLock::new(|| {
        let count = r"^(-[nc]?[0-9]*|[0-9]+)$";
        [
            ("head", count),
            ("tail", count),
            ("wc", r"^-[lcwmL]+$"),
            ("sort", r"^-[unrVfb]+$"),
            ("uniq", r"^-[cudi]+$"),
            ("cut", r"^-([fc][0-9,-]+|d[A-Za-z0-9:,.])$"),
            ("grep", r"^-[iEFvcwqxno]+$"),
        ]
        .map(|(program, re)| (program, Regex::new(re).expect("static regex")))
        .into()
    });
    let words: Vec<&str> = stage.split_whitespace().collect();
    let [program, rest @ ..] = words.as_slice() else {
        return false;
    };
    let Some((_, option)) = OPTIONS.iter().find(|(name, _)| name == program) else {
        return false;
    };
    if *program != "grep" {
        return rest.iter().all(|w| option.is_match(w));
    }
    let (flags, pattern): (Vec<&str>, Vec<&str>) =
        rest.iter().copied().partition(|w| w.starts_with('-'));
    flags.iter().all(|f| option.is_match(f))
        && matches!(pattern.as_slice(), [p] if PATTERN.is_match(p))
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
    let open = text[..close].rfind('{')?;
    let inner = &text[open + 1..close];
    if !inner.contains(',') {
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

/// Characters that end one shell command and start another.
const SEPARATORS: &[char] = &[';', '&', '|', '(', ')', '\n'];

/// Programs that run their arguments or input as shell text.
const SHELLS: &[&str] = &[
    "eval", "sh", "bash", "zsh", "dash", "ash", "ksh", "csh", "tcsh", "yash", "rbash", "fish",
    "su", "ssh", "parallel", "watch", "script", "foreach",
];

/// Programs that run the command their arguments name, which may be a shell.
const LAUNCHERS: &[&str] = &["xargs", "find", "sudo", "busybox"];

/// Whether [`quoted_bytes`] may misread how the shell parses `text`: a
/// program that may run shell appears anywhere, a script is sourced, or
/// quoting nests.
fn quoting_unreliable(text: &str) -> bool {
    let named = |word: &str| {
        let name = basename(trim_quotes(word));
        SHELLS.contains(&name) || LAUNCHERS.contains(&name)
    };
    let reshell = text
        .split(SEPARATORS)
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
    let dir = roots.resolve_path(dir);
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
    if !is_simple(command) || !roots.contains(cwd) {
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
    !command.contains([
        ';', '&', '|', '>', '<', '`', '$', '\n', '\r', '(', ')', '*', '?', '[', '{', '~', '\'',
        '"', '\\',
    ])
}

fn arg_stays_local(word: &str, roots: &Roots<'_>, cwd: &Path) -> bool {
    safe_canonicalize(&resolve_from(word, Some(cwd))).is_ok_and(|p| roots.contains(&p))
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
    for segment in command.split(SEPARATORS) {
        let words: Vec<&str> = segment.split_whitespace().map(trim_quotes).collect();
        heads.extend(program_at(&words).map(|at| words[at]));
    }
    heads
}

/// The index of the program `words` run, past wrappers and assignments.
fn program_at<S: AsRef<str>>(words: &[S]) -> Option<usize> {
    words.iter().map(AsRef::as_ref).position(|word| {
        let assignment = word.contains('=') && !word.starts_with('-');
        !WRAPPERS.contains(&basename(word)) && !assignment
    })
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
    let name = basename(word);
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
    let name = basename(head);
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
            refs.extend(value.map(|value| match kind {
                CodeValue::Preload => ScriptRef::Preload(value),
                CodeValue::Dir => ScriptRef::LoadDir(value),
            }));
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

fn basename(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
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
        let at = program_at(&words).unwrap_or(words.len());
        for word in &words[..at] {
            env_refs(word, &mut refs);
        }
        let Some((head, rest)) = words[at..].split_first() else {
            continue;
        };
        let head = trim_quotes(head);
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

/// The digests judged scripts must match: a scope snapshot's, by canonical
/// path. A shown script that no longer matches sets `moved`.
pub struct Pinned<'a> {
    pub digest: &'a (dyn Fn(&Path) -> Option<String> + Sync),
    pub moved: std::sync::atomic::AtomicBool,
}

/// One note per thing `command` would execute, so the classifier judges the
/// payload rather than just the launcher; shown scripts are verified against
/// `pinned`.
pub fn script_notes_pinned(
    command: &str,
    roots: &Roots<'_>,
    cwd: Option<&Path>,
    pinned: Option<&Pinned<'_>>,
) -> Vec<String> {
    let command = roots.expand_vars(command);
    let dir = script_dir(&command, cwd.or(roots.base.as_deref()));
    let base = dir.as_deref();
    let show = |raw: &str| read_script(raw, roots, base, pinned);
    let blank = blank_heredocs(&command);
    script_refs(&blank)
        .into_iter()
        .filter_map(|reference| match reference {
            ScriptRef::File(raw) => Some(show(raw)),
            ScriptRef::Exec(raw) if raw.starts_with('/') => safe_canonicalize(Path::new(raw))
                .is_ok_and(|p| roots.is_inside(&p))
                .then(|| show(raw)),
            ScriptRef::Exec(raw) => Some(show(raw)),
            ScriptRef::Inline => Some("runs inline code given in the command".to_string()),
            ScriptRef::Module(module) => Some(match module_file(module, base) {
                Some(path) => show(&path.display().to_string()),
                None => format!("module {module}: not a workspace file (installed package)"),
            }),
            ScriptRef::Package(package) => Some(format!(
                "npx {package}: installed/registry package, not a workspace file"
            )),
            ScriptRef::Preload(raw) => Some(match resolve_from(raw, base) {
                path if path.is_dir() => format!("loads code from directory {raw}"),
                path if path.is_file() => show(raw),
                _ => format!("preloads {raw}: installed package, not a workspace file"),
            }),
            ScriptRef::LoadDir(raw) => Some(format!("loads code from directory {raw}")),
            ScriptRef::CodeEnv(name) => Some(format!(
                "sets {name}, which makes the interpreter or loader run extra code"
            )),
        })
        .collect()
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
    if !roots.contains(&canonical) {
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
    let head = text.floor_char_boundary(SCRIPT_HEAD);
    let tail = text.ceil_char_boundary(text.len() - SCRIPT_TAIL);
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
    let head = text.floor_char_boundary(keep * 2 / 3);
    let tail = text.floor_char_boundary(text.len() - (keep - head));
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
    for segment in command.split(SEPARATORS) {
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
                targets.push(trim_quotes(word));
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
    safe_canonicalize(&roots.resolve_path(target)).is_ok_and(|p| roots.is_inside(&p))
}

/// Catastrophic when unresolvable at rule time, or it reaches `/`, home,
/// a system dir, or Saturn state (itself or an ancestor of it).
fn rm_classify(target: &str, roots: &Roots<'_>) -> RmOutside {
    let catastrophic = || RmOutside::Catastrophic(target.to_string());
    if target.contains(['$', '~', '`', '*', '?', '[', '{', '\\']) || target.contains("..") {
        return catastrophic();
    }
    let resolved = roots.resolve_path(target);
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
    let names = normal_names(path);
    match names.as_slice() {
        [] | [_] => true,
        [top, _] => SYSTEM_DIRS.contains(&top.as_str()),
        _ => false,
    }
}

const RISK_NOTE: &str = "NOTE: ";
const HOST_ROOT: &str = "a container mount of `/` hands the container every file on the host";
const HOST_ROOT_TEXT: &str = "text here mounts `/` into a container if anything runs it";
const HOST_HOME: &str = "a container mounts the user's home directory, credentials included";
const HOST_UNKNOWN: &str = "a container mounts whatever host path a variable or command gives";
const CLEAN: &str = "git clean -f permanently deletes untracked files";
const CLEAN_IGNORED: &str = "git clean -f with -x or -X permanently deletes ignored files too, \
                             such as .env and local data";
const DISCARD: &str = "git permanently discards every uncommitted change in the repository";
const DISCARD_DIR: &str = "git permanently discards every uncommitted change under a directory";
const WORLD_WRITABLE: &str = "recursive chmod lets every user on the machine change the files";
const UNREAD: &str = "the command nests too much shell to check it all for destructive effects";

/// The risks stated in `subject`. Matching fixed text means a forged note can
/// only add a caution, never words of its own.
pub(super) fn noted_risks(subject: &str) -> Vec<&'static str> {
    [
        HOST_ROOT_TEXT,
        HOST_HOME,
        HOST_UNKNOWN,
        CLEAN,
        CLEAN_IGNORED,
        DISCARD,
        DISCARD_DIR,
        WORLD_WRITABLE,
        UNREAD,
    ]
    .into_iter()
    .filter(|risk| {
        subject
            .lines()
            .filter_map(|line| line.strip_suffix(risk))
            .any(|line| line.ends_with(RISK_NOTE))
    })
    .collect()
}

/// Programs whose arguments [`command_risks`] reads.
const RISKY: &[&str] = &[
    "git",
    "chmod",
    "docker",
    "docker-compose",
    "podman",
    "podman-compose",
    "nerdctl",
];

/// Programs that only print or search their arguments.
const PRINTERS: &[&str] = &[
    "echo", "printf", "grep", "egrep", "rg", "man", "which", "type",
];

/// Programs that run text of their arguments as shell text, beside [`SHELLS`].
const SHELL_RUNNERS: &[&str] = &["trap", "alias", "tmux", "$SHELL"];

/// Programs that run the command their arguments name: the options that take
/// a value, and how many operands come before the command.
const LAUNCHES: &[(&str, &[&str], usize)] = &[
    ("env", &["-u", "--unset", "-C", "--chdir"], 0),
    ("exec", &["-a"], 0),
    ("nohup", &[], 0),
    ("time", &["-f", "--format", "-o", "--output"], 0),
    ("command", &[], 0),
    ("nice", &["-n", "--adjustment"], 0),
    ("builtin", &[], 0),
    ("if", &[], 0),
    ("then", &[], 0),
    ("elif", &[], 0),
    ("else", &[], 0),
    ("do", &[], 0),
    ("while", &[], 0),
    ("until", &[], 0),
    ("!", &[], 0),
    ("{", &[], 0),
    (
        "sudo",
        &[
            "-u", "--user", "-g", "--group", "-h", "--host", "-p", "--prompt", "-C", "-D",
            "--chdir", "-R", "--chroot", "-T", "-r", "-t", "-U",
        ],
        0,
    ),
    ("doas", &["-u", "-C"], 0),
    ("runuser", &["-u", "--user", "-g", "-G"], 0),
    ("timeout", &["-k", "--kill-after", "-s", "--signal"], 1),
    ("nsenter", &["-t", "--target", "-S", "-G"], 0),
    ("unshare", &["-S", "-G", "--propagation"], 0),
    ("chroot", &[], 1),
    ("setsid", &[], 0),
    ("stdbuf", &["-i", "-o", "-e"], 0),
    ("ionice", &["-c", "-n", "-p"], 0),
    ("strace", &["-e", "-o", "-s", "-u"], 0),
    ("busybox", &[], 0),
    ("flock", &["-w", "--timeout", "-E"], 1),
    (
        "xargs",
        &["-a", "-d", "-E", "-I", "-L", "-n", "-P", "-s"],
        0,
    ),
];

/// What a command runs, past [`LAUNCHES`].
enum Launch {
    /// The program at this word.
    Program(usize),
    /// Shell text among its words.
    Text(String),
    /// Its input, as shell text.
    Input,
}

/// The first of `words` from `at` past options; those in `valued` take a value.
fn past_options(words: &[String], mut at: usize, valued: &[&str]) -> usize {
    let short = |c: char| valued.iter().any(|v| v.len() == 2 && v.ends_with(c));
    while let Some(option) = words.get(at).filter(|w| w.len() > 1 && w.starts_with('-')) {
        let takes = if option.starts_with("--") {
            valued.contains(&option.as_str())
        } else {
            // The last letter of a cluster takes the next word.
            option.find(short).is_some_and(|i| i + 1 == option.len())
        };
        at += 1 + usize::from(takes);
        if option == "--" {
            break;
        }
    }
    at
}

/// The destructive or host-exposing effects `command` names when run in
/// `dir`, `None` when that is unknown. Scripts, aliases and unknown variables
/// are left to the judge.
fn command_risks(command: &str, roots: &Roots<'_>, dir: Option<&Path>) -> Vec<&'static str> {
    let command = roots
        .expand_vars(command)
        .replace("$(pwd)", "$PWD")
        .replace("`pwd`", "$PWD");
    // Each nesting level rescans its text, so bound them on hostile input.
    let mut left = command.len().saturating_mul(32);
    let mut scan = RiskScan {
        roots,
        found: Vec::new(),
        texts: Vec::new(),
        assigned: [false; 2],
        input: false,
    };
    scan.push(command, dir, false, true);
    while let Some(text) = scan.texts.pop() {
        let Some(rest) = left.checked_sub(text.text.len()) else {
            scan.found.push(UNREAD);
            break;
        };
        left = rest;
        scan.text(&text);
    }
    if scan.found.contains(&HOST_ROOT) {
        scan.found.retain(|risk| *risk != HOST_ROOT_TEXT);
    }
    scan.found.sort_unstable();
    scan.found.dedup();
    scan.found
}

/// One shell command.
#[derive(Default)]
struct Command {
    /// As the program gets them: unquoted, braces expanded, redirects dropped.
    words: Vec<String>,
    /// The word being read, and whether it only names a redirect's file.
    word: Option<String>,
    target: bool,
    /// The lists of a `( … )` group and of every substitution.
    nested: Vec<Vec<Command>>,
    heredocs: Vec<String>,
    /// Which of the words are a here-string.
    here: Vec<usize>,
    /// Reads the output of the command before it.
    piped: bool,
    /// Has a redirected input.
    reads: bool,
    writes: bool,
    quoted: bool,
}

impl Command {
    fn push(&mut self, c: char) {
        self.word.get_or_insert_default().push(c);
    }

    /// Notes a quote mark, which makes a word even when nothing is in it.
    fn quote(&mut self) {
        self.quoted = true;
        self.word.get_or_insert_default();
    }

    fn end_word(&mut self) {
        let Some(word) = self.word.take() else {
            return;
        };
        if std::mem::take(&mut self.target) {
            return;
        }
        let words = brace_words(plain_parameters(word));
        self.words.extend(words.iter().map(|word| {
            let real = |c| QUOTED.iter().find(|(_, quoted)| *quoted == c);
            word.chars().map(|c| real(c).map_or(c, |q| q.0)).collect()
        }));
    }

    fn word_len(&self) -> usize {
        self.word.as_ref().map_or(0, String::len)
    }

    /// Marks the word from byte `from` on as quoted, so no brace in it expands.
    fn quoted_from(&mut self, from: usize) {
        if let Some(word) = &mut self.word {
            let text = word.split_off(from);
            let mark = |c| QUOTED.iter().find(|(real, _)| *real == c);
            word.extend(text.chars().map(|c| mark(c).map_or(c, |q| q.1)));
        }
    }

    /// The program it runs, past wrappers and assignments.
    fn program(&self) -> &str {
        program_at(&self.words).map_or("", |at| basename(&self.words[at]))
    }

    fn names(&self, test: fn(&str) -> bool) -> bool {
        !PRINTERS.contains(&self.program()) && self.words.iter().any(|word| test(basename(word)))
    }

    /// Whether it runs text as shell.
    fn shell(&self) -> bool {
        matches!(self.program(), "." | "source")
            || self.program().starts_with(EXPANDED)
            || SHELL_RUNNERS.contains(&self.program())
            || matches!(self.launch(), Some(Launch::Text(_)))
            || self.names(|name| SHELLS.contains(&name))
    }

    /// What it certainly runs; `None` when that cannot be read off its words.
    fn launch(&self) -> Option<Launch> {
        let words = &self.words;
        let after = |at: usize| words.get(at..).unwrap_or_default();
        let mut at = 0;
        loop {
            let word = words.get(at)?;
            let name = basename(word);
            if word.contains('=') && !word.starts_with('-') {
                at += 1;
                continue;
            }
            if name == "find" {
                let runs =
                    |w: &String| matches!(w.as_str(), "-exec" | "-execdir" | "-ok" | "-okdir");
                match after(at).iter().position(runs) {
                    Some(exec) => at += exec + 1,
                    None => return Some(Launch::Program(at)),
                }
                continue;
            }
            if let Some(text) = text_option(name, after(at + 1)) {
                return text.map(Launch::Text);
            }
            if name == "env" {
                if let Some(text) = split_string(after(at + 1)) {
                    return Some(Launch::Text(text));
                }
            }
            let rest = |at: usize| Some(Launch::Text(after(at).join(" ")));
            match name {
                "eval" => return rest(at + 1),
                "watch" => return rest(past_options(words, at + 1, &["-n", "--interval"])),
                "ssh" => {
                    let valued = [
                        "-b", "-c", "-D", "-E", "-e", "-F", "-I", "-i", "-J", "-L", "-l", "-m",
                        "-O", "-o", "-p", "-Q", "-R", "-S", "-W", "-w",
                    ];
                    return rest(past_options(words, at + 1, &valued) + 1);
                }
                "sg" => {
                    let group = at + 1 + usize::from(words.get(at + 1)? == "-");
                    return Some(Launch::Text(words.get(group + 1)?.clone()));
                }
                "su" => return Some(Launch::Input),
                "$SHELL" | "sh" | "bash" | "zsh" | "dash" | "ash" | "ksh" | "csh" | "tcsh"
                | "yash" | "rbash" | "fish" => return self.shell_input(at + 1),
                _ => {}
            }
            let Some((_, valued, operands)) = LAUNCHES.iter().find(|(of, ..)| *of == name) else {
                return Some(Launch::Program(at));
            };
            at = past_options(words, at + 1, valued) + operands;
            if name == "env" && words.get(at)? == "-" {
                at += 1;
            }
            if name == "flock" && matches!(words.get(at)?.as_str(), "-c" | "--command") {
                return Some(Launch::Text(words.get(at + 1)?.clone()));
            }
        }
    }

    /// What a shell whose arguments start at word `at` runs.
    fn shell_input(&self, mut at: usize) -> Option<Launch> {
        let mut inline = false;
        while let Some(word) = self.words.get(at) {
            if self.here.contains(&at) {
                at += 1;
                continue;
            }
            let Some(flags) = word.strip_prefix(['-', '+']) else {
                // Without `-c` this names a script.
                return inline.then(|| Launch::Text(word.clone()));
            };
            let long = flags.starts_with('-');
            inline |= !long && flags.contains('c');
            let valued =
                matches!(flags, "-rcfile" | "-init-file") || (!long && flags.ends_with(['o', 'O']));
            at += 1 + usize::from(valued);
        }
        (!inline).then_some(Launch::Input)
    }

    /// The literal text it prints.
    fn prints(&self) -> Option<String> {
        let Some(Launch::Program(at)) = self.launch() else {
            return None;
        };
        let args = &self.words[at + 1..];
        match basename(&self.words[at]) {
            "echo" => {
                let flags = args
                    .iter()
                    .take_while(|w| matches!(w.as_str(), "-n" | "-e" | "-ne"));
                Some(args[flags.count()..].join(" "))
            }
            "printf" => Some(args.join(" ").replace("%s", "").replace("\\n", "\n")),
            "cat" if args.len() == self.here.len() => {
                Some([&self.heredocs[..], args].concat().join("\n"))
            }
            _ => None,
        }
    }

    /// Whether its only substitution prints the top of the git repository.
    fn finds_top(&self) -> bool {
        let [list] = &self.nested[..] else {
            return false;
        };
        let [git] = &list[..] else {
            return false;
        };
        git.words == ["git", "rev-parse", "--show-toplevel"] && git.nested.is_empty() && !git.writes
    }

    /// Whether it runs text in another interpreter.
    fn code(&self) -> bool {
        self.names(|name| is_interpreter(name) && !SHELLS.contains(&name))
    }

    /// The text a shell gets when this command's words are run as shell.
    fn text(&self) -> String {
        if !matches!(self.program(), "" | "alias") {
            return self.words.join(" ");
        }
        // Splits off the names of stored values.
        let values = self.words.iter().map(|word| word.replacen('=', "= ", 1));
        values.collect::<Vec<_>>().join(" ")
    }
}

/// The shell text that the option of `name` for it gives among `args`, `None`
/// inside when it is missing. It may stand after operands.
fn text_option(name: &str, args: &[String]) -> Option<Option<String>> {
    let (long, valued): (&[&str], _) = match name {
        // With `-u` the operands are the command.
        "runuser" if sets(args, &["-u", "--user"], &["-g", "-G"]) => return None,
        "su" | "runuser" | "sg" => (&["--command"], Some("sgGwu")),
        "script" => (&["--command"], Some("EIOBTom")),
        "nix-shell" => (&["--run", "--command"], None),
        _ => return None,
    };
    args.iter().enumerate().find_map(|(at, word)| {
        let next = || args.get(at + 1).cloned();
        if let Some(rest) = long.iter().find_map(|option| word.strip_prefix(option)) {
            return match rest.strip_prefix('=') {
                Some(text) => Some(Some(text.to_string())),
                None => rest.is_empty().then(next),
            };
        }
        let (flags, text) = word.strip_prefix('-')?.split_once('c')?;
        let flag = |c: char| c.is_ascii_alphabetic() && !valued.unwrap_or_default().contains(c);
        (valued.is_some() && flags.chars().all(flag)).then(|| match text {
            "" => next(),
            text => Some(text.to_string()),
        })
    })
}

/// Stand-ins in an unfinished word for quoted brace syntax.
const QUOTED: [(char, char); 3] = [('{', '\u{1}'), ('}', '\u{2}'), (',', '\u{3}')];

/// `word` with each `${NAME}` as `$NAME`, quoted or not; no `,` in one splits.
fn plain_parameters(word: String) -> String {
    let mut out = String::with_capacity(word.len());
    let mut open = 0;
    for c in word.chars() {
        match c {
            '{' | '\u{1}' if out.ends_with('$') => open += 1,
            '}' | '\u{2}' if open > 0 => open -= 1,
            '{' if open > 0 => out.push('\u{1}'),
            ',' if open > 0 => out.push('\u{3}'),
            c => out.push(c),
        }
    }
    if open == 0 {
        out
    } else {
        word
    }
}

/// The words `word` expands to; one with too many braces is left unread.
fn brace_words(word: String) -> Vec<String> {
    let (mut out, mut pending) = (Vec::new(), vec![word]);
    for _ in 0..256 {
        let Some(next) = pending.pop() else {
            break;
        };
        match expand_one_brace(&next) {
            Some(mut words) => {
                words.reverse();
                pending.append(&mut words);
            }
            None => out.push(next),
        }
    }
    for mut word in pending.into_iter().rev() {
        if word.contains('{') {
            word.push(EXPANDED);
        }
        out.push(word);
    }
    out
}

/// The command line `env -S` splits from its arguments `args`.
fn split_string(args: &[String]) -> Option<String> {
    let at = args
        .iter()
        .take_while(|w| w.starts_with('-') || w.contains('='))
        .position(|w| w.starts_with("--split-string") || is_split_cluster(w))?;
    let word = &args[at];
    let inline = match word.strip_prefix("--split-string") {
        Some(value) => value.strip_prefix('=').unwrap_or(value),
        None => word.split_once('S')?.1,
    };
    Some([&[inline.to_string()], &args[at + 1..]].concat().join(" "))
}

fn is_split_cluster(word: &str) -> bool {
    word.strip_prefix('-')
        .and_then(|flags| flags.split_once('S'))
        .is_some_and(|(before, _)| before.chars().all(|c| "iv0".contains(c)))
}

/// Whether `test` holds for a command in `list`, however nested.
fn any_command(list: &[Command], test: fn(&Command) -> bool) -> bool {
    let nested = |command: &Command| command.nested.iter().any(|list| any_command(list, test));
    list.iter().any(|command| test(command) || nested(command))
}

/// Stands in a word for a substitution's output.
const EXPANDED: char = '\0';

/// Reads shell text into commands; `None` where it may disagree with bash.
struct Parser<'t> {
    text: &'t str,
    at: usize,
    depth: usize,
}

impl<'t> Parser<'t> {
    const MAX_DEPTH: usize = 32;

    fn new(text: &'t str, depth: usize) -> Self {
        Self { text, at: 0, depth }
    }

    fn rest(&self) -> &'t str {
        &self.text[self.at..]
    }

    fn next(&mut self) -> Option<char> {
        let c = self.rest().chars().next()?;
        self.at += c.len_utf8();
        Some(c)
    }

    fn eat(&mut self, text: &str) -> bool {
        let found = self.rest().starts_with(text);
        self.at += if found { text.len() } else { 0 };
        found
    }

    /// The commands up to `close`, or up to the end of the text.
    fn list(&mut self, close: Option<char>) -> Option<Vec<Command>> {
        if self.depth == Self::MAX_DEPTH {
            return None;
        }
        self.depth += 1;
        let mut list = vec![Command::default()];
        let mut heredocs: Vec<(usize, String, bool, bool)> = Vec::new();
        loop {
            let index = list.len() - 1;
            let command = &mut list[index];
            let c = self.next();
            if c == close {
                break;
            }
            let from = command.word_len();
            match c? {
                '\n' => {
                    command.end_word();
                    let unfinished =
                        command.piped && command.words.is_empty() && command.nested.is_empty();
                    for (index, delimiter, tabs, literal) in heredocs.drain(..) {
                        self.heredoc(&mut list[index], &delimiter, tabs, literal)?;
                    }
                    if !unfinished {
                        list.push(Command::default());
                    }
                }
                '#' if command.word.is_none() => {
                    self.at += self.rest().find('\n').unwrap_or(self.rest().len());
                }
                '&' if self.rest().starts_with('>') => {}
                c @ (';' | '&' | '|' | ')') => {
                    command.end_word();
                    let piped = c == '|' && !self.eat("|");
                    if piped {
                        self.eat("&");
                    }
                    list.push(Command {
                        piped,
                        ..Command::default()
                    });
                }
                '(' => {
                    command.end_word();
                    if !command.words.is_empty() {
                        list.push(Command::default());
                    }
                    let group = self.list(Some(')'))?;
                    list.last_mut()?.nested.push(group);
                }
                c @ ('<' | '>') => {
                    // A number here is the descriptor to redirect.
                    let number = |word: &mut String| word.bytes().all(|b| b.is_ascii_digit());
                    command.word.take_if(number);
                    command.end_word();
                    if self.eat("(") {
                        let list = self.list(Some(')'))?;
                        command.nested.push(list);
                        command.push(EXPANDED);
                    } else if c == '<' && self.eat("<<") {
                        // A here-string is input text, not a file name.
                        command.here.push(command.words.len());
                        command.reads = true;
                    } else if c == '<' && self.eat("<") {
                        // In arithmetic `<<` is a shift.
                        if self.text[..self.at].contains("((") {
                            return None;
                        }
                        let (delimiter, tabs) = heredoc_word(self.rest())?;
                        self.eat("-");
                        let literal = self.rest().trim_start().starts_with(['\'', '"']);
                        heredocs.push((index, delimiter, tabs, literal));
                        command.reads = true;
                        command.target = true;
                    } else {
                        if !self.eat("&") {
                            self.eat("|");
                        }
                        command.writes |= c == '>';
                        command.reads |= c == '<';
                        command.target = true;
                    }
                }
                c if c.is_whitespace() => command.end_word(),
                '\'' => {
                    self.single_quoted(command, false)?;
                    command.quoted_from(from);
                }
                '$' if self.eat("'") => {
                    self.single_quoted(command, true)?;
                    command.quoted_from(from);
                }
                '"' => {
                    self.double_quoted(command, false)?;
                    command.quoted_from(from);
                }
                '$' if self.eat("\"") => {
                    self.double_quoted(command, false)?;
                    command.quoted_from(from);
                }
                '\\' => {
                    command.quoted = true;
                    if !self.eat("\n") {
                        command.push(self.next()?);
                        command.quoted_from(from);
                    }
                }
                c => self.expand(c, command)?,
            }
        }
        list.last_mut()?.end_word();
        self.depth -= 1;
        // The `)` of a `case` pattern looks like the end of the list.
        let cut = close.is_some() && list.iter().any(|c| c.program() == "case");
        (heredocs.is_empty() && !cut).then_some(list)
    }

    /// Adds the text up to a `'` to the word; `$'…'` also has escapes.
    fn single_quoted(&mut self, command: &mut Command, escapes: bool) -> Option<()> {
        command.quote();
        loop {
            let c = match self.next()? {
                '\'' => return Some(()),
                '\\' if escapes => self.escaped()?,
                c => c,
            };
            command.push(c);
        }
    }

    /// The character a backslash escape of `$'…'` stands for.
    fn escaped(&mut self) -> Option<char> {
        let c = self.next()?;
        let (radix, most) = match c {
            '0'..='7' => (8, 3),
            'x' => (16, 2),
            'u' => (16, 4),
            'U' => (16, 8),
            'n' => return Some('\n'),
            't' => return Some('\t'),
            'r' => return Some('\r'),
            '\'' | '"' | '\\' | '?' => return Some(c),
            _ => return None,
        };
        self.at -= usize::from(radix == 8);
        let digits = self.rest().chars().take(most);
        let len = digits.take_while(|c| c.is_digit(radix)).count();
        let code = u32::from_str_radix(&self.rest()[..len], radix).ok()?;
        self.at += len;
        // Bash ends the text at a NUL, and joins bytes into characters.
        let whole = code != 0 && (code < 0x80 || matches!(c, 'u' | 'U'));
        char::from_u32(code).filter(|_| whole)
    }

    /// Adds the text up to a `"` to the word, or a whole unquoted heredoc body.
    fn double_quoted(&mut self, command: &mut Command, heredoc: bool) -> Option<()> {
        command.quote();
        loop {
            match self.next() {
                None => return heredoc.then_some(()),
                Some('"') if !heredoc => return Some(()),
                Some('\\') if self.eat("\n") => {}
                Some('\\') if self.rest().starts_with(['$', '`', '"', '\\']) => {
                    command.push(self.next()?);
                }
                Some(c) => self.expand(c, command)?,
            }
        }
    }

    /// Adds `c` to the word, or the substitution that it starts.
    fn expand(&mut self, c: char, command: &mut Command) -> Option<()> {
        let list = match c {
            '$' if self.eat("(") => self.list(Some(')'))?,
            '`' => {
                let mut body = String::new();
                loop {
                    match self.next()? {
                        '`' => break,
                        '\\' if self.rest().starts_with(['$', '`', '\\']) => {
                            body.push(self.next()?);
                        }
                        c => body.push(c),
                    }
                }
                Parser::new(&body, self.depth).list(None)?
            }
            c => {
                command.push(c);
                return Some(());
            }
        };
        command.nested.push(list);
        command.push(EXPANDED);
        Some(())
    }

    /// Reads the heredoc body starting here into `command`.
    fn heredoc(
        &mut self,
        command: &mut Command,
        delimiter: &str,
        tabs: bool,
        literal: bool,
    ) -> Option<()> {
        let start = self.at;
        let mut end = start;
        loop {
            let line = self.rest().split_inclusive('\n').next()?;
            self.at += line.len();
            if closes_heredoc(line, delimiter, tabs)? {
                break;
            }
            end = self.at;
        }
        let body = &self.text[start..end];
        if literal {
            command.heredocs.push(body.to_string());
            return Some(());
        }
        let mut expanded = Command::default();
        Parser::new(body, self.depth).double_quoted(&mut expanded, true)?;
        command.nested.append(&mut expanded.nested);
        command.heredocs.extend(expanded.word);
        Some(())
    }
}

/// `text` without quoting, and with parentheses separating commands: shell
/// text that cannot be parsed, or another language's strings.
fn loosened(text: &str) -> String {
    text.replace(['\'', '"', '\\'], "")
        .replace(['(', ')', '`'], ";")
        .replace([',', '[', ']', '<'], " ")
}

/// Whether a text runs some of its own text as shell or in an interpreter.
#[derive(Clone, Copy)]
struct Runs {
    shell: bool,
    code: bool,
}

/// Text still to read.
struct RiskText {
    text: String,
    /// Where it runs; `None` is unknown.
    dir: Option<PathBuf>,
    /// Whether a shell runs what it prints.
    fed: bool,
    /// Whether it certainly runs, as shell text.
    runs: bool,
}

/// Collects risks from shell text, following whatever it runs as shell.
struct RiskScan<'a> {
    roots: &'a Roots<'a>,
    found: Vec<&'static str>,
    texts: Vec<RiskText>,
    /// Whether the text sets [`DIR_VARS`] itself.
    assigned: [bool; 2],
    /// Whether anything in it reads a pipe or a redirect, which may answer
    /// what `git … -p` asks.
    input: bool,
}

const DIR_VARS: [&str; 2] = ["PWD", "HOME"];

impl RiskScan<'_> {
    fn text(&mut self, text: &RiskText) {
        let (text, dir, fed, sure) = (&text.text, text.dir.as_deref(), text.fed, text.runs);
        let parsed = Parser::new(text, 0).list(None);
        // What parses already had its directories followed.
        let base = parsed.as_ref().and(self.roots.base.as_deref());
        let (fed, sure) = (fed || parsed.is_none(), sure && parsed.is_some());
        let list = parsed.unwrap_or_else(|| {
            let loose = loosened(text).replace('#', " ");
            Parser::new(&loose, 0).list(None).unwrap_or_default()
        });
        let runs = Runs {
            shell: any_command(&list, Command::shell),
            code: any_command(&list, Command::code),
        };
        self.input |= any_command(&list, |command| command.piped || command.reads);
        self.list(&list, dir, (fed, sure), runs);
        if !sure {
            self.flat(text, dir.or(base));
        }
    }

    /// Reads the mounts of `text` as one command: a character that quoting
    /// hides in it may have split the option from its program.
    fn flat(&mut self, text: &str, dir: Option<&Path>) {
        let text = text.replace(['\'', '"', '\\'], "");
        let split = |c: char| c.is_whitespace() || "()`;|&,[]<>".contains(c);
        let words: Vec<String> = text
            .split(split)
            .filter(|word| !word.is_empty())
            .map(str::to_string)
            .collect();
        let container =
            |w: &String| RISKY.contains(&basename(w)) && !matches!(basename(w), "git" | "chmod");
        for at in (0..words.len())
            .filter(|at| container(&words[*at]))
            .take(32)
        {
            for (source, _) in mount_sources(&words[at + 1..], false) {
                let risk = self.mount_risk(source, dir);
                self.found.extend(risk.map(|risk| match risk {
                    HOST_ROOT => HOST_ROOT_TEXT,
                    risk => risk,
                }));
            }
        }
    }

    /// Scans `list`, a part of a text that `runs` describes; `sure` when it
    /// certainly runs.
    fn list(
        &mut self,
        list: &[Command],
        dir: Option<&Path>,
        (fed, sure): (bool, bool),
        runs: Runs,
    ) {
        let shell = |line: &[Command]| {
            let group = |c: &Command| {
                c.nested
                    .iter()
                    .any(|list| any_command(list, Command::shell))
            };
            line.iter().any(|c| c.shell() || (c.piped && group(c)))
        };
        // `{ … } | sh` and `done | sh` run what the commands before them print.
        let closes = |c: &Command| {
            let mut words = c.words.iter().map(String::as_str);
            !c.words.is_empty() && words.all(|w| matches!(w, "}" | "done" | "fi" | "esac"))
        };
        let lines = || list.chunk_by(|_, next| next.piped);
        let fed = fed || lines().any(|line| line.len() > 1 && closes(&line[0]) && shell(line));

        let mut dir = dir.map(Path::to_path_buf);
        for line in lines() {
            let here = dir.as_deref();
            let direct = shell(line);
            let writes = line.iter().any(|c| c.writes || c.program() == "tee");
            // Writes literal text to a file or a variable.
            let stores = match line[0].program() {
                "" => line.len() == 1 && !line[0].words.is_empty(),
                "cat" | "tee" | "echo" | "printf" => writes,
                _ => false,
            };
            let shell = fed || direct || (stores && runs.shell);
            let code = line.iter().any(Command::code) || (stores && runs.code);
            let mut printed = None;
            for command in line {
                self.note_assigned(&command.words);
                self.command(command, here, (shell, sure));
                for list in &command.nested {
                    self.list(list, here, (shell, sure), runs);
                }
                let here = here.filter(|_| !relocates(&command.words));
                let launch = command.launch();
                let input = sure && matches!(launch, Some(Launch::Input));
                for body in &command.heredocs {
                    if shell {
                        self.push(body.clone(), here, false, input);
                    }
                    if code {
                        self.push(loosened(body), here, true, false);
                    }
                }
                let texts: Vec<String> = match launch {
                    Some(Launch::Text(text)) => vec![text],
                    Some(Launch::Input) => {
                        let here = command.here.iter().filter_map(|at| command.words.get(*at));
                        here.cloned().chain(printed).collect()
                    }
                    _ => Vec::new(),
                };
                for text in texts {
                    if sure {
                        self.push(text, here, false, true);
                    }
                }
                printed = command.prints();
            }
            let here = here.filter(|_| !line.iter().any(|c| relocates(&c.words)));
            let text = line.iter().map(Command::text).collect::<Vec<_>>();
            let text = text.join(" | ");
            let loose = loosened(&text);
            if code && loose != text {
                self.push(loose, here, true, false);
            }
            if shell && line.iter().any(|command| command.quoted) {
                self.push(text, here, fed || !direct, false);
            }
            if let [command] = line {
                if let Some(moved) = self.moved(command, dir.as_deref()) {
                    dir = moved;
                }
            }
        }
    }

    fn push(&mut self, text: String, dir: Option<&Path>, fed: bool, runs: bool) {
        self.texts.push(RiskText {
            text,
            dir: dir.map(Path::to_path_buf),
            fed,
            runs,
        });
    }

    fn command(&mut self, command: &Command, dir: Option<&Path>, (fed, sure): (bool, bool)) {
        if !fed && PRINTERS.contains(&command.program()) {
            return;
        }
        let words = &command.words;
        let named = |at: &usize| RISKY.contains(&basename(&words[*at]));
        // Each mention scans the rest, so bound them on hostile input.
        let mut mentions = (0..words.len()).filter(named);
        for at in mentions.by_ref().take(32) {
            let (before, args) = (&words[..at], &words[at + 1..]);
            match basename(&words[at]) {
                "git" => self.found.extend(git_risk(args, self.input)),
                "chmod" => {
                    let walked = before
                        .iter()
                        .any(|w| ["find", "xargs"].contains(&basename(w)));
                    if world_writable(args, walked) {
                        self.found.push(WORLD_WRITABLE);
                    }
                }
                _ => {
                    let dir = dir.filter(|_| !relocates(before));
                    let runs = || matches!(command.launch(), Some(Launch::Program(p)) if p == at);
                    for (source, read) in mount_sources(args, sure) {
                        let risk = self.mount_risk(source, dir);
                        self.found.extend(risk.map(|risk| match risk {
                            HOST_ROOT if !(sure && read && runs()) => HOST_ROOT_TEXT,
                            risk => risk,
                        }));
                    }
                }
            }
        }
        if mentions.next().is_some() {
            self.found.push(UNREAD);
        }
    }

    /// Records the [`DIR_VARS`] that `words` set.
    fn note_assigned(&mut self, words: &[String]) {
        let program = program_at(words).unwrap_or(words.len());
        let names = words.get(program).is_some_and(|word| {
            let setters = [
                "export", "declare", "typeset", "local", "readonly", "read", "for", "unset",
            ];
            setters.contains(&word.as_str())
        });
        let set = if names { words } else { &words[..program] };
        for (name, assigned) in DIR_VARS.iter().zip(&mut self.assigned) {
            *assigned |= set
                .iter()
                .filter_map(|word| word.strip_prefix(name))
                .any(|rest| rest.starts_with(['=', '+']) || (names && rest.is_empty()));
        }
    }

    /// The directory after `command` runs in `dir`, if it changes it; the inner
    /// `None` is an unknown one.
    fn moved(&self, command: &Command, dir: Option<&Path>) -> Option<Option<PathBuf>> {
        let words = &command.words;
        let changes = |word: &String| word.split_whitespace().any(|w| w == "cd" || w == "pushd");
        if command.program() == "eval" && words.iter().any(|w| w.contains(' ') && changes(w)) {
            return Some(None);
        }
        let at = words
            .iter()
            .position(|w| matches!(w.as_str(), "cd" | "pushd" | "popd"))?;
        let reshelled = || words[..at].iter().any(|w| SHELLS.contains(&basename(w)));
        if program_at(words) != Some(at) && !reshelled() {
            return None;
        }
        let target = words[at + 1..]
            .iter()
            .find(|w| !matches!(w.as_str(), "-P" | "-L" | "--"));
        Some(match (words[at].as_str(), target) {
            ("cd", None) => self.host_path("~", dir),
            ("cd", Some(target)) if target.chars().eq([EXPANDED]) && command.finds_top() => {
                dir.map(repository_top)
            }
            ("cd" | "pushd", Some(target)) if !target.starts_with(['-', '+']) => {
                self.host_path(target, dir)
            }
            _ => None,
        })
    }

    /// Where `raw` points for a shell in `dir`; `None` when that is unknown.
    fn host_path(&self, raw: &str, dir: Option<&Path>) -> Option<PathBuf> {
        let after = |prefix: &str| {
            raw.strip_prefix(prefix)
                .filter(|rest| rest.is_empty() || rest.starts_with('/'))
        };
        let [pwd_set, home_set] = self.assigned;
        let (base, rest) = if let Some(rest) = after("~").or_else(|| after("$HOME")) {
            let home = self.roots.home.as_deref().unwrap_or(Path::new("/root"));
            ((!home_set).then_some(home)?, rest)
        } else if let Some(rest) = after("$PWD").or_else(|| after("~+")) {
            (dir.filter(|_| !pwd_set)?, rest)
        } else if raw.starts_with('/') {
            (Path::new("/"), raw)
        } else if raw.starts_with('~') {
            return None;
        } else {
            (dir?, raw)
        };
        let known = !rest.contains(['$', EXPANDED]);
        known.then(|| base.join(rest.trim_start_matches('/')))
    }

    /// Whether mounting `source` exposes the whole host or a whole home
    /// directory, or may.
    fn mount_risk(&self, source: &str, dir: Option<&Path>) -> Option<&'static str> {
        // Left of the `{}` that `find` replaces.
        if source.is_empty() {
            return Some(HOST_UNKNOWN);
        }
        let Some(path) = self.host_path(source, dir) else {
            let parts: Vec<&str> = source.split('/').filter(|part| !part.is_empty()).collect();
            if source.starts_with('/') && matches!(parts[..], ["home" | "Users", _]) {
                return Some(HOST_HOME);
            }
            // Any other name is a volume.
            let path = source.contains('/') || source.starts_with(['.', '~', '$', EXPANDED]);
            return path.then_some(HOST_UNKNOWN);
        };
        let path = safe_canonicalize(&path).unwrap_or_else(|_| settled(&path));
        let names = normal_names(&path);
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let holds_home = self.roots.home.iter().any(|home| {
            let canonical = safe_canonicalize(home);
            home.starts_with(&path) || canonical.is_ok_and(|home| home.starts_with(&path))
        });
        match names.as_slice() {
            [] | ["proc", _, "root"] => Some(HOST_ROOT),
            ["root"] | ["home" | "Users"] | ["home" | "Users", _] => Some(HOST_HOME),
            _ => holds_home.then_some(HOST_HOME),
        }
    }
}

/// Whether what `words` launch may run in another directory.
fn relocates(words: &[String]) -> bool {
    const ELSEWHERE: &[&str] = &[
        "ssh",
        "su",
        "runuser",
        "chroot",
        "nsenter",
        "systemd-run",
        "-execdir",
        "-okdir",
    ];
    let named = |name: &str| words.iter().any(|word| basename(word) == name);
    let option = |flags: &[char]| {
        words.iter().any(|word| match word.strip_prefix('-') {
            Some(long) if long.starts_with('-') => {
                ["-ch", "-login"].iter().any(|name| long.starts_with(name))
            }
            Some(cluster) => cluster.contains(flags),
            None => false,
        })
    };
    ELSEWHERE.iter().any(|name| named(name))
        || (named("env") && option(&['C']))
        || (named("sudo") && option(&['D', 'i', 'R']))
}

/// The top of the repository around `dir`, or `dir` when there is none: git
/// then prints nothing, and `cd ""` stays.
fn repository_top(dir: &Path) -> PathBuf {
    let top = dir.ancestors().find(|dir| dir.join(".git").exists());
    top.unwrap_or(dir).to_path_buf()
}

/// `path` with links followed and `..` applied, past parts that do not exist.
fn settled(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        if part == Component::ParentDir {
            out.pop();
            continue;
        }
        out.push(part);
        if let Ok(real) = std::fs::canonicalize(&out) {
            out = real;
        }
    }
    out
}

/// Whether `args` give one of `options`: a short one alone or in a cluster,
/// or an abbreviation of a long one. Those in `valued` take a value.
fn sets(args: &[String], options: &[&str], valued: &[&str]) -> bool {
    let short = |of: &[&str], c: char| of.iter().any(|o| o.len() == 2 && o.ends_with(c));
    let mut value = false;
    for arg in args.iter().take_while(|arg| *arg != "--") {
        if std::mem::take(&mut value) {
            continue;
        }
        if arg.starts_with("--") {
            if options.iter().any(|option| option.starts_with(arg)) {
                return true;
            }
            value = valued.contains(&arg.as_str());
        } else if let Some(cluster) = arg.strip_prefix('-') {
            let end = cluster.find(|c| short(valued, c));
            let flags = &cluster[..end.unwrap_or(cluster.len())];
            if flags.chars().any(|c| short(options, c)) {
                return true;
            }
            value = end.is_some_and(|end| end + 1 == cluster.len());
        }
    }
    false
}

/// The risk of `git` run with `args`, past its global options; `input` when
/// something may answer its questions.
fn git_risk(args: &[String], input: bool) -> Option<&'static str> {
    let mut at = 0;
    while args.get(at)?.starts_with('-') {
        at += match args[at].as_str() {
            "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--config-env" => 2,
            _ => 1,
        };
    }
    let (global, rest) = (&args[..at], &args[at + 1..]);
    // `-p` asks about each change.
    let picks = || !input && sets(rest, &["-p", "--patch"], &["-s", "--source"]);
    let whole = || rest.iter().any(|path| whole_tree(path)) && !picks();
    match args[at].as_str() {
        "clean" => {
            let given = |options| sets(rest, options, &["-e", "--exclude"]);
            let unforced = global
                .iter()
                .any(|arg| arg.to_lowercase().contains("clean.requireforce"));
            let dry = given(&["-n", "--dry-run"]) && !given(&["--no-dry-run"]);
            let ignored = given(&["-x", "-X"]);
            let deletes = (unforced || given(&["-f", "--force"])) && !dry;
            deletes.then_some(if ignored { CLEAN_IGNORED } else { CLEAN })
        }
        "reset" => sets(rest, &["--hard"], &[]).then_some(DISCARD),
        "checkout" | "switch" => {
            let forced = ["-f", "--force", "--discard-changes"];
            match sets(rest, &forced, &["-b", "-B", "-c", "-C"]) {
                true => Some(DISCARD),
                false => whole().then_some(DISCARD_DIR),
            }
        }
        "restore" => {
            let given = |options| sets(rest, options, &["-s", "--source"]);
            let index_only = given(&["-S", "--staged"]) && !given(&["-W", "--worktree"]);
            (!index_only && whole()).then_some(DISCARD_DIR)
        }
        _ => None,
    }
}

/// A pathspec for every file: `.`, `*`, `:/`, `:(top)`, or a parent of them.
fn whole_tree(path: &str) -> bool {
    let path = match path.strip_prefix(":(") {
        Some(magic) => magic.split_once(')').map_or(magic, |(_, path)| path),
        None => path.strip_prefix(':').unwrap_or(path),
    };
    path.split('/')
        .all(|part| matches!(part, "" | "." | ".." | "*" | "**"))
}

/// A recursive mode change that lets others write; `walked` when `find` or
/// `xargs` supplies the files.
fn world_writable(args: &[String], walked: bool) -> bool {
    let Some(mode) = args.iter().find(|arg| !arg.starts_with('-')) else {
        return false;
    };
    if !walked && !sets(args, &["-R", "--recursive"], &[]) {
        return false;
    }
    let octal = mode.trim_start_matches(['=', '+']);
    if octal.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
        return octal.bytes().last().is_some_and(|last| last & 2 != 0);
    }
    let mut open = false;
    for clause in mode.split(',') {
        let Some(at) = clause.find(['+', '-', '=']) else {
            return false;
        };
        let (who, changes) = clause.split_at(at);
        if !who.contains(['o', 'a']) {
            continue;
        }
        let mut grants = true;
        for c in changes.chars() {
            match c {
                '+' => grants = true,
                '-' => grants = false,
                '=' => (grants, open) = (true, false),
                // `u` copies the owner's bits, which normally include write.
                'w' | 'u' => open = grants,
                _ => {}
            }
        }
    }
    open
}

/// The host paths and volume names a container run or create mounts, and
/// whether each is certainly one of its own options. Only the words of an
/// `exact` command end at the image.
fn mount_sources(args: &[String], mut exact: bool) -> Vec<(&str, bool)> {
    /// Options before the subcommand that take a value.
    const GLOBAL: &[&str] = &[
        "-H",
        "-a",
        "-c",
        "-f",
        "-l",
        "-n",
        "-p",
        "--address",
        "--ansi",
        "--cgroup-manager",
        "--config",
        "--connection",
        "--context",
        "--env-file",
        "--file",
        "--host",
        "--identity",
        "--log-level",
        "--namespace",
        "--parallel",
        "--profile",
        "--progress",
        "--project-directory",
        "--project-name",
        "--root",
        "--runroot",
        "--runtime",
        "--storage-driver",
        "--storage-opt",
        "--tlscacert",
        "--tlscert",
        "--tlskey",
        "--url",
    ];
    let mut at = 0;
    loop {
        let next = past_options(args, at, GLOBAL).min(args.len());
        let known =
            |w: &String| !w.starts_with('-') || w.contains('=') || GLOBAL.contains(&w.as_str());
        exact &= args[at..next].iter().all(known);
        at = next;
        match args.get(at).map(String::as_str) {
            Some("compose" | "container") => at += 1,
            _ => break,
        }
    }
    let mut sources = Vec::new();
    let run = |arg: &String| arg == "run" || arg == "create";
    let Some(run) = args[at..].iter().position(run) else {
        return sources;
    };
    exact &= run == 0;
    at += run + 1;
    let mut read = true;
    while let Some(arg) = args.get(at).map(String::as_str) {
        at += 1;
        if !arg.starts_with('-') || matches!(arg, "-" | "--") {
            // An unread word may hold options, or nothing.
            read &= !arg.contains(['$', EXPANDED]);
            if exact && read {
                break;
            }
            sources.extend(mount_field(arg).map(|source| (source, read)));
            continue;
        }
        let next = args.get(at).map(String::as_str);
        let (source, takes) = run_option(arg, next);
        sources.extend(source.map(|source| (source, read)));
        if !takes {
            continue;
        }
        at += 1;
        // An option not known here may be a flag, and the next word its own.
        if let Some(own) = next.filter(|w| arg.starts_with("--") && w.starts_with('-')) {
            if own != "--" {
                exact = false;
                let (source, _) = run_option(own, args.get(at).map(String::as_str));
                sources.extend(source.map(|source| (source, read)));
            }
        }
    }
    sources
}

/// What the option `arg` of a container run mounts, and whether it takes
/// `next` as its value.
fn run_option<'a>(arg: &'a str, next: Option<&'a str>) -> (Option<&'a str>, bool) {
    const FLAGS: &[&str] = &[
        "--build",
        "--detach",
        "--disable-content-trust",
        "--env-host",
        "--help",
        "--http-proxy",
        "--init",
        "--interactive",
        "--no-TTY",
        "--no-deps",
        "--no-healthcheck",
        "--no-hostname",
        "--no-hosts",
        "--oom-kill-disable",
        "--privileged",
        "--publish-all",
        "--quiet",
        "--quiet-build",
        "--quiet-pull",
        "--read-only",
        "--read-only-tmpfs",
        "--remove-orphans",
        "--replace",
        "--rm",
        "--rmi",
        "--rootfs",
        "--service-ports",
        "--sig-proxy",
        "--tls-verify",
        "--tty",
        "--unsetenv-all",
        "--use-aliases",
        "--use-api-socket",
    ];
    let volume = |value: Option<&'a str>| Some(value?.split_once(':')?.0);
    if arg.starts_with("--") {
        let (name, inline) = match arg.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (arg, None),
        };
        let source = match name {
            "--volume" => volume(inline.or(next)),
            "--mount" => inline.or(next).and_then(mount_field),
            _ => None,
        };
        return (source, inline.is_none() && !FLAGS.contains(&name));
    }
    let mut value = arg[1..]
        .trim_start_matches(|c| "ditPqT".contains(c))
        .chars();
    let option = value.next();
    let inline = Some(value.as_str()).filter(|value| !value.is_empty());
    let given = inline.map(|value| value.strip_prefix('=').unwrap_or(value));
    let source = volume(given.or(next)).filter(|_| option == Some('v'));
    (source, option.is_some() && inline.is_none())
}

/// The source that a `--mount` value or one of its fields names.
fn mount_field(mount: &str) -> Option<&str> {
    let mut fields = mount.split(',').map(|field| field.trim_matches('"'));
    fields.find_map(|field| {
        let (key, value) = field.split_once('=')?;
        let source = |name: &&str| key.eq_ignore_ascii_case(name);
        ["source", "src"].iter().any(source).then_some(value)
    })
}

#[cfg(test)]
mod tests;
