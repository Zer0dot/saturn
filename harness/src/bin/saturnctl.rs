//! Dev CLI for a throwaway Saturn instance backed by the scripted mock LLM.
//! Every verb prints lines, not JSON, unless asked — the output is meant to
//! be read whole.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use saturn_harness::watch::{Goal, Stop};
use saturn_harness::{render, DEFAULT_SCRIPT};

#[cfg(test)]
#[path = "../../tests/deadlines/mod.rs"]
mod deadlines;

/// `println!` panics once a downstream `head`/`grep -q` closes the pipe, and
/// every read verb here is meant to be piped. Exit quietly instead.
macro_rules! outln {
    ($($arg:tt)*) => {{
        use std::io::Write;
        if writeln!(std::io::stdout(), $($arg)*).is_err() {
            std::process::exit(0);
        }
    }};
}

const USAGE: &str = "\
saturnctl — drive a throwaway Saturn instance against the scripted mock LLM

USAGE:
    saturnctl <command> [options]

LIFECYCLE
    up [--fresh] [--script <p>] [--port <n>] [--mock-port <n>] [--no-build]
                              Boot mockllm + saturn, log in, save state.
    down [--purge]            Stop both. --purge also deletes the state dir.
    status                    Are they up, and on which ports.

CANVAS
    spawn <title> [--role <r>] [--model <m>] [--prompt <p>]
    say <agent> <text> [--priority] [--no-wait] [--timeout <secs>] [--settle <n>]
    watch [--until quiet] [--timeout <s>] [-n <k>] [--filter <re>] [--width <c>]
                              Tail the SSE stream, one line per event.
    state                     Agents, pending callbacks, integrations.
    history <agent> [-n <k>] [--width <c>]
    logs [-n <k>]             Tail the runtime log.
    requests [-n <k>] [--full]
                              What the mock LLM was asked.
    api <METHOD> <path> [json]
                              Raw authenticated call; prints the JSON body.

GLOBAL
    --dir <path>              State dir. Default $SATURN_HARNESS_DIR, else
                              <repo-root>/.saturn-harness
    -h, --help

`<agent>` accepts a full id, an id prefix, or an exact title.";

// Fixed so a cookie minted before a restart still verifies. Harness-only
// values: the instance is loopback, throwaway, and holds no real credentials.
const SESSION_SECRET: &str = "saturn-harness-session-secret-0000000000000000";
const CREDENTIAL_KEY: &str = "saturn-harness-credential-key-0000000000000000";
const MOCK_API_KEY: &str = "harness-not-a-real-key";

#[derive(Serialize, Deserialize)]
struct Harness {
    dir: PathBuf,
    api_port: u16,
    mock_port: u16,
    saturn_pid: u32,
    mock_pid: u32,
    /// `/proc` start times, pinning the pids against reuse across a reboot.
    #[serde(default)]
    saturn_started: Option<u64>,
    #[serde(default)]
    mock_started: Option<u64>,
    /// Empty until `up` finishes logging in.
    #[serde(default)]
    cookie: String,
}

impl Harness {
    fn path(dir: &Path) -> PathBuf {
        dir.join("harness.json")
    }
    fn load(dir: &Path) -> Result<Self> {
        let p = Self::path(dir);
        let s = std::fs::read_to_string(&p)
            .map_err(|_| anyhow!("no harness at {} — run `saturnctl up` first", dir.display()))?;
        serde_json::from_str(&s).with_context(|| format!("parsing {}", p.display()))
    }
    fn save(&self) -> Result<()> {
        let path = Self::path(&self.dir);
        std::fs::write(&path, serde_json::to_string_pretty(self)?)?;
        // The file holds a live session cookie.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }
    fn api(&self) -> String {
        format!("http://127.0.0.1:{}", self.api_port)
    }
    fn mock(&self) -> String {
        format!("http://127.0.0.1:{}", self.mock_port)
    }
}

// ---------------------------------------------------------------- arg parsing

struct Args {
    cmd: String,
    positional: Vec<String>,
    flags: std::collections::HashMap<String, Option<String>>,
}

impl Args {
    fn parse() -> Result<Option<Self>> {
        // `args_os` + lossy: a non-UTF-8 argument should be a bad-flag error,
        // not a panic before any parsing happens.
        let argv: Vec<String> = std::env::args_os()
            .skip(1)
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        // Help wins wherever it appears, including after a verb.
        if argv.is_empty() || argv.iter().any(|a| a == "-h" || a == "--help") {
            return Ok(None);
        }
        // Flags that stand alone; every other `--flag` consumes the next token.
        const BOOL: &[&str] = &[
            "--fresh",
            "--no-build",
            "--purge",
            "--priority",
            "--no-wait",
            "--full",
        ];
        let mut a = Args {
            cmd: argv[0].clone(),
            positional: Vec::new(),
            flags: Default::default(),
        };
        let mut it = argv[1..].iter();
        while let Some(tok) = it.next() {
            // Bare `--` would otherwise swallow the token after it.
            if tok.starts_with("--") && tok.len() > 2 {
                // `--flag=value` must not be read as a flag literally named
                // `--flag=value`, which would then eat the next token.
                if let Some((name, value)) = tok.split_once('=') {
                    if BOOL.contains(&name) {
                        bail!("{name} takes no value");
                    }
                    a.flags.insert(name.to_string(), Some(value.to_string()));
                    continue;
                }
                let name = tok.as_str();
                if BOOL.contains(&name) {
                    a.flags.insert(name.to_string(), None);
                } else {
                    let v = it.next().with_context(|| format!("{name} needs a value"))?;
                    a.flags.insert(name.to_string(), Some(v.clone()));
                }
            } else if tok == "-n" {
                let v = it.next().context("-n needs a value")?;
                a.flags.insert("-n".into(), Some(v.clone()));
            } else if let Some(v) = tok.strip_prefix("-n=") {
                // `--flag=value` works, so this spelling must too rather than
                // landing in positionals where nothing reads it.
                a.flags.insert("-n".into(), Some(v.to_string()));
            } else {
                a.positional.push(tok.clone());
            }
        }
        Ok(Some(a))
    }

    /// A mistyped flag is silently inert otherwise, so `watch --untl quiet`
    /// would assert nothing and still exit 0.
    fn reject_unknown_flags(&self, known: &[&str]) -> Result<()> {
        for f in self.flags.keys() {
            if !known.contains(&f.as_str()) {
                bail!(
                    "unknown flag {f} for `{}`; known: {}",
                    self.cmd,
                    known.join(" ")
                );
            }
        }
        Ok(())
    }

    fn has(&self, f: &str) -> bool {
        self.flags.contains_key(f)
    }
    fn get(&self, f: &str) -> Option<&str> {
        self.flags.get(f).and_then(|v| v.as_deref())
    }
    fn num<T: std::str::FromStr>(&self, f: &str, default: T) -> Result<T> {
        match self.get(f) {
            None => Ok(default),
            Some(v) => v
                .parse()
                .map_err(|_| anyhow!("{f} must be a number, got {v:?}")),
        }
    }
    fn pos(&self, i: usize, what: &str) -> Result<&str> {
        self.positional
            .get(i)
            .map(String::as_str)
            .with_context(|| format!("missing <{what}>"))
    }
    /// Remaining positionals joined — lets `say a hello there` work unquoted.
    fn rest(&self, from: usize, what: &str) -> Result<String> {
        let joined = self.positional[from.min(self.positional.len())..].join(" ");
        if joined.is_empty() {
            bail!("missing <{what}>");
        }
        Ok(joined)
    }
}

// ------------------------------------------------------------------- http

struct Api {
    http: reqwest::Client,
    base: String,
    cookie: String,
}

impl Api {
    fn new(base: String, cookie: String) -> Self {
        Self {
            http: reqwest::Client::new(),
            base,
            cookie,
        }
    }

    async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value> {
        let url = format!("{}{}", self.base, path);
        let mut req = self
            .http
            .request(method.clone(), &url)
            .header("Cookie", &self.cookie);
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req
            .send()
            .await
            .with_context(|| format!("{method} {url}"))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!("{method} {path} → {status}: {}", render::clip(&text, 300));
        }
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&text)
            .with_context(|| format!("{path} returned non-JSON: {}", render::clip(&text, 200)))
    }

    async fn get(&self, path: &str) -> Result<Value> {
        self.call(reqwest::Method::GET, path, None).await
    }

    /// `None` only when the resource is gone (404). Every other failure —
    /// including a 200 whose body won't parse — is an error: silently reading
    /// as "nothing pending" would make every scenario pass instantly.
    async fn get_opt(&self, path: &str) -> Result<Option<Value>> {
        let url = format!("{}{}", self.base, path);
        let resp = self
            .http
            .get(&url)
            .header("Cookie", &self.cookie)
            .send()
            .await
            .with_context(|| format!("GET {url}"))?;
        let status = resp.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!("GET {path} → {status}: {}", render::clip(&text, 300));
        }
        serde_json::from_str(&text)
            .map(Some)
            .with_context(|| format!("GET {path} returned non-JSON: {}", render::clip(&text, 200)))
    }
    async fn post(&self, path: &str, body: Value) -> Result<Value> {
        self.call(reqwest::Method::POST, path, Some(body)).await
    }

    async fn agents(&self) -> Result<Vec<Value>> {
        Ok(self
            .get("/api/v1/agents")
            .await?
            .as_array()
            .cloned()
            .unwrap_or_default())
    }

    /// Resolve a full id, then an exact title, then an unambiguous id prefix.
    /// Exact beats prefix so a real title is never shadowed by an unrelated
    /// id that happens to share its opening characters.
    async fn resolve_agent(&self, needle: &str) -> Result<String> {
        let agents = self.agents().await?;
        let id_of = |a: &Value| {
            a.get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        if let Some(a) = agents.iter().find(|a| id_of(a) == needle) {
            return Ok(id_of(a));
        }
        let titled: Vec<String> = agents
            .iter()
            .filter(|a| a.get("title").and_then(Value::as_str) == Some(needle))
            .map(&id_of)
            .collect();
        let matches: Vec<String> = if titled.is_empty() {
            agents
                .iter()
                .filter(|a| id_of(a).starts_with(needle))
                .map(&id_of)
                .collect()
        } else {
            titled
        };
        match matches.len() {
            1 => Ok(matches[0].clone()),
            0 => bail!("no agent matching {needle:?}"),
            n => bail!("{needle:?} matches {n} agents — use a full id"),
        }
    }

    /// Settle when nothing is executing and no inbox holds an unprocessed
    /// message, `stable` polls running. The runtime's own dispatcher poll is
    /// the race here: a just-posted message is pending before anyone picks it
    /// up, which is exactly why pending counts gate quiescence.
    ///
    /// Errored agents are settled, not busy: the executor leaves their batch
    /// unprocessed and the dispatcher only redispatches Idle, so counting
    /// them would hang every later `say` on the canvas.
    ///
    /// Only present work counts — a schedule due later leaves the canvas
    /// quiet now.
    async fn wait_quiet(&self, timeout: Duration, stable_polls: u32) -> Result<bool> {
        self.wait_quiet_with_agents(timeout, stable_polls)
            .await
            .map(|(quiet, _)| quiet)
    }

    async fn wait_quiet_with_agents(
        &self,
        timeout: Duration,
        stable_polls: u32,
    ) -> Result<(bool, Option<Vec<Value>>)> {
        let mut last_agents = None;
        let quiet: Result<bool> = tokio::time::timeout(timeout, async {
            let mut stable = 0;
            loop {
                let agents = last_agents.insert(self.agents().await?);
                let live: Vec<&Value> = agents
                    .iter()
                    .filter(|a| a.get("status").and_then(Value::as_str) != Some("errored"))
                    .collect();
                let busy = live.iter().any(|a| {
                    matches!(
                        a.get("status").and_then(Value::as_str),
                        Some("executing") | Some("reconnecting")
                    )
                });
                let mut pending = 0usize;
                if !busy {
                    for a in &live {
                        let id = a.get("id").and_then(Value::as_str).unwrap_or_default();
                        let path = format!("/api/v1/agents/{id}/inbox");
                        // A shape change here must fail loudly: counting an
                        // unreadable inbox as empty would pass every scenario.
                        if let Some(inbox) = self.get_opt(&path).await? {
                            pending += inbox
                                .as_array()
                                .with_context(|| format!("{path} did not return an array"))?
                                .len();
                        }
                    }
                }
                if !busy && pending == 0 {
                    stable += 1;
                    if stable >= stable_polls {
                        return Ok(true);
                    }
                } else {
                    stable = 0;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .unwrap_or(Ok(false));
        Ok((quiet?, last_agents))
    }
}

// ------------------------------------------------------------------ process

/// Kernel boot-relative start time (field 22 of `/proc/<pid>/stat`), used to
/// tell our child from a stranger that later inherited its recycled pid.
/// `None` off Linux, where the check degrades to a bare liveness probe.
fn pid_start_time(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // comm can hold spaces and parens; count fields after the last ')'.
    let tail = &stat[stat.rfind(')')? + 1..];
    tail.split_whitespace().nth(19)?.parse().ok()
}

fn pid_alive(pid: u32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Alive *and* still the process we spawned. A recorded start time that no
/// longer matches means the pid was recycled — never signal it.
fn is_our_process(pid: u32, started: Option<u64>) -> bool {
    if !pid_alive(pid) {
        return false;
    }
    match (started, pid_start_time(pid)) {
        (Some(a), Some(b)) => a == b,
        _ => true,
    }
}

fn kill(pid: u32, signal: &str) {
    let _ = std::process::Command::new("kill")
        .args([signal, &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Nearest ancestor of `cwd` holding `saturn/Cargo.toml`.
fn repo_root() -> Result<PathBuf> {
    let mut dir = std::env::current_dir()?;
    loop {
        if dir.join("saturn/Cargo.toml").is_file() {
            return Ok(dir);
        }
        if !dir.pop() {
            bail!("not inside the Saturn repo (no ancestor has saturn/Cargo.toml)");
        }
    }
}

/// Ask cargo where the runtime's binaries land — `CARGO_TARGET_DIR` and
/// friends make `<root>/target` a bad guess.
fn spawn_saturn(bin: &Path, dir: &Path) -> Result<std::process::Child> {
    let log = std::fs::File::create(dir.join("saturn.log"))?;
    let mut cmd = std::process::Command::new(bin);
    // Inherited SATURN_* would win over the generated toml (env is layered
    // last), silently pointing the throwaway run at the real dev DB.
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("SATURN_") {
            cmd.env_remove(&k);
        }
    }
    cmd.current_dir(dir)
        .env("SATURN_SESSION__SECRET", SESSION_SECRET)
        .env("SATURN_CREDENTIALS__KEY", CREDENTIAL_KEY)
        .env("MOCK_API_KEY", MOCK_API_KEY)
        .env(
            "RUST_LOG",
            std::env::var("RUST_LOG").unwrap_or_else(|_| "info".into()),
        )
        .stdout(log.try_clone()?)
        .stderr(log)
        .spawn()
        .with_context(|| format!("spawning {}", bin.display()))
}

/// Terminate a child we still own and reap it, so it can't linger as a zombie
/// that `kill -0` would keep reporting alive.
fn reap(mut child: std::process::Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// `SATURN_BIN` short-circuits everything: with it set we need neither the
/// repo root nor cargo, so it also works from outside a checkout.
fn resolve_saturn_binary(build: bool) -> Result<PathBuf> {
    if let Some(p) = std::env::var_os("SATURN_BIN") {
        return Ok(PathBuf::from(p));
    }
    saturn_binary(&repo_root()?.join("saturn/Cargo.toml"), build)
}

fn saturn_binary(manifest: &Path, build: bool) -> Result<PathBuf> {
    if build {
        eprintln!("building saturn (debug)…");
        let st = std::process::Command::new("cargo")
            .args(["build", "--bin", "saturn", "--manifest-path"])
            .arg(manifest)
            .status()
            .context("running cargo build for the runtime")?;
        if !st.success() {
            bail!("cargo build failed for {}", manifest.display());
        }
    }
    let out = std::process::Command::new("cargo")
        .args([
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
            "--manifest-path",
        ])
        .arg(manifest)
        .output()
        .context("running cargo metadata")?;
    if !out.status.success() {
        bail!(
            "cargo metadata failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let meta: Value = serde_json::from_slice(&out.stdout).context("parsing cargo metadata")?;
    let target = meta
        .get("target_directory")
        .and_then(Value::as_str)
        .context("cargo metadata has no target_directory")?;
    let bin = PathBuf::from(target).join("debug/saturn");
    if !bin.is_file() {
        bail!("{} not found — run without --no-build", bin.display());
    }
    Ok(bin)
}

/// Both ports at once: binding, dropping, then binding again can hand back
/// the same port twice, and two children fighting for it surfaces only as a
/// 60-second health-check timeout.
fn free_ports() -> Result<(u16, u16)> {
    let a = std::net::TcpListener::bind("127.0.0.1:0")?;
    let b = std::net::TcpListener::bind("127.0.0.1:0")?;
    Ok((a.local_addr()?.port(), b.local_addr()?.port()))
}

async fn wait_ok(url: &str, timeout: Duration) -> bool {
    let http = reqwest::Client::new();
    tokio::time::timeout(timeout, async {
        loop {
            if http
                .get(url)
                .send()
                .await
                .is_ok_and(|r| r.status().is_success())
            {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or(false)
}

fn saturn_toml(api_port: u16, mock_port: u16) -> String {
    format!(
        r#"# Generated by `saturnctl up` — edits are overwritten on the next boot.
[api]
host = "127.0.0.1"
port = {api_port}

[database]
path = "data/saturn.db"

[dispatcher]
# Tight poll so a whole scenario converges in about a second.
poll_interval_ms = 50
max_concurrent = 8
default_model = "normal"
# Effectively never: the reaper must not collect agents mid-scenario.
idle_timeout_secs = 86400

[workspace]
enabled = false

# The scripted stand-in provider. Free, instant, deterministic.
[models.mock]
adapter = "openai"
model_name = "mock"
endpoint = "http://127.0.0.1:{mock_port}/v1/"
api_key_env = "MOCK_API_KEY"

[tiers]
cheap = "mock"
normal = "mock"
powerful = "mock"
"#
    )
}

// ----------------------------------------------------------------- commands

/// Preflight, then spawn. The refusal path runs BEFORE `try_up`, because the
/// error cleanup below reaps whatever harness.json points at — refusing to
/// touch a live harness must not be the thing that kills it.
async fn cmd_up(a: &Args, dir: PathBuf) -> Result<()> {
    if let Ok(h) = Harness::load(&dir) {
        if is_our_process(h.saturn_pid, h.saturn_started) && !a.has("--fresh") {
            bail!(
                "already up (saturn pid {}, api :{}) — `saturnctl down` first, or pass --fresh",
                h.saturn_pid,
                h.api_port
            );
        }
        stop(&h);
    }
    let result = try_up(a, dir.clone()).await;
    if result.is_err() {
        if let Ok(h) = Harness::load(&dir) {
            stop(&h);
        }
    }
    result
}

async fn try_up(a: &Args, dir: PathBuf) -> Result<()> {
    if a.has("--fresh") && dir.exists() {
        std::fs::remove_dir_all(&dir).with_context(|| format!("clearing {}", dir.display()))?;
    }
    std::fs::create_dir_all(dir.join("data"))?;
    let dir = dir.canonicalize()?;

    let script_path = match a.get("--script") {
        Some(p) => std::fs::canonicalize(p).with_context(|| format!("script {p} not found"))?,
        None => {
            let p = dir.join("script.toml");
            std::fs::write(&p, DEFAULT_SCRIPT)?;
            p
        }
    };
    // Fail on a bad script before anything is spawned.
    let turns = saturn_harness::script::Script::load(&script_path)?.len();

    // Explicit 0 would make the child pick its own port, which we'd then
    // never learn — surface it now instead of as a 60s health-check hang.
    let (free_api, free_mock) = free_ports()?;
    let pick = |flag: &str, fallback: u16| -> Result<u16> {
        match a.get(flag) {
            None => Ok(fallback),
            // Explicit 0 would make the child pick its own port, which we'd
            // then never learn — better than a 60s health-check hang.
            Some(_) => match a.num(flag, 0u16)? {
                0 => bail!("{flag} 0 is not supported — omit the flag to pick a free port"),
                p => Ok(p),
            },
        }
    };
    let api_port = pick("--port", free_api)?;
    let mock_port = pick("--mock-port", free_mock)?;

    let saturn_bin = resolve_saturn_binary(!a.has("--no-build"))?;
    let mock_bin = std::env::current_exe()?
        .parent()
        .context("no parent dir for the running executable")?
        .join("mockllm");
    if !mock_bin.is_file() {
        bail!(
            "{} not found — `cargo build` in harness/ first",
            mock_bin.display()
        );
    }

    std::fs::write(dir.join("saturn.toml"), saturn_toml(api_port, mock_port))?;

    let mock_log = std::fs::File::create(dir.join("mockllm.log"))?;
    let mock = std::process::Command::new(&mock_bin)
        .args(["--port", &mock_port.to_string()])
        .arg("--script")
        .arg(&script_path)
        .arg("--record")
        .arg(dir.join("requests.jsonl"))
        .current_dir(&dir)
        .stdout(mock_log.try_clone()?)
        .stderr(mock_log)
        .spawn()
        .context("spawning mockllm")?;

    // The mock is live but not yet recorded in harness.json, so a failure
    // here would orphan it beyond the reach of cleanup and `down`.
    let saturn = match spawn_saturn(&saturn_bin, &dir) {
        Ok(child) => child,
        Err(e) => {
            reap(mock);
            return Err(e);
        }
    };

    // Persisted before the health checks so `cmd_up`'s cleanup — and a later
    // `down` after a Ctrl-C — can always find both children.
    let mut h = Harness {
        dir: dir.clone(),
        api_port,
        mock_port,
        saturn_pid: saturn.id(),
        mock_pid: mock.id(),
        saturn_started: pid_start_time(saturn.id()),
        mock_started: pid_start_time(mock.id()),
        cookie: String::new(),
    };
    h.save()?;

    if !wait_ok(
        &format!("http://127.0.0.1:{mock_port}/__health"),
        Duration::from_secs(10),
    )
    .await
    {
        bail!(
            "mockllm never became healthy — see {}",
            dir.join("mockllm.log").display()
        );
    }
    if !wait_ok(
        &format!("http://127.0.0.1:{api_port}/health"),
        Duration::from_secs(60),
    )
    .await
    {
        bail!(
            "saturn never became healthy — see {}",
            dir.join("saturn.log").display()
        );
    }

    h.cookie = login(api_port).await?;
    h.save()?;

    outln!(
        "saturn    http://127.0.0.1:{api_port}  pid {}",
        h.saturn_pid
    );
    outln!(
        "mockllm   http://127.0.0.1:{mock_port}  pid {}  turns {turns}",
        h.mock_pid
    );
    outln!("dir       {}", dir.display());
    Ok(())
}

async fn login(api_port: u16) -> Result<String> {
    let resp = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{api_port}/api/v1/login"))
        // existing: open auth 409s a taken name; hosted ignores the field.
        .json(&json!({ "display_name": "harness", "existing": true }))
        .send()
        .await
        .context("POST /login")?;
    if !resp.status().is_success() {
        bail!("login returned {}", resp.status());
    }
    let raw = resp
        .headers()
        .get("set-cookie")
        .context("login sent no set-cookie")?
        .to_str()?
        .to_string();
    Ok(raw.split(';').next().unwrap_or_default().to_string())
}

fn stop(h: &Harness) {
    for (pid, started) in [
        (h.saturn_pid, h.saturn_started),
        (h.mock_pid, h.mock_started),
    ] {
        if !is_our_process(pid, started) {
            continue;
        }
        kill(pid, "-TERM");
        for _ in 0..50 {
            if !pid_alive(pid) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if is_our_process(pid, started) {
            kill(pid, "-KILL");
        }
    }
    let _ = std::fs::remove_file(Harness::path(&h.dir));
}

fn cmd_down(a: &Args, dir: PathBuf) -> Result<()> {
    match Harness::load(&dir) {
        Ok(h) => {
            stop(&h);
            outln!(
                "stopped saturn pid {} and mockllm pid {}",
                h.saturn_pid,
                h.mock_pid
            );
        }
        Err(_) => outln!("nothing running in {}", dir.display()),
    }
    if a.has("--purge") && dir.exists() {
        std::fs::remove_dir_all(&dir)?;
        outln!("purged {}", dir.display());
    }
    Ok(())
}

fn cmd_status(dir: PathBuf) -> Result<()> {
    match Harness::load(&dir) {
        Err(_) => outln!("down  ({})", dir.display()),
        Ok(h) => {
            let live = |pid, started| {
                if is_our_process(pid, started) {
                    "alive"
                } else {
                    "DEAD"
                }
            };
            outln!(
                "saturn   :{}  pid {}  {}",
                h.api_port,
                h.saturn_pid,
                live(h.saturn_pid, h.saturn_started)
            );
            outln!(
                "mockllm  :{}  pid {}  {}",
                h.mock_port,
                h.mock_pid,
                live(h.mock_pid, h.mock_started)
            );
            outln!("dir      {}", h.dir.display());
        }
    }
    Ok(())
}

async fn cmd_spawn(a: &Args, api: &Api) -> Result<()> {
    let title = a.pos(0, "title")?;
    let mut body = json!({ "title": title });
    for (flag, key) in [
        ("--role", "role"),
        ("--model", "model"),
        ("--prompt", "system_prompt"),
    ] {
        if let Some(v) = a.get(flag) {
            body[key] = json!(v);
        }
    }
    let agent = api.post("/api/v1/agents", body).await?;
    let id = agent.get("id").and_then(Value::as_str).unwrap_or("?");
    outln!(
        "{id}  {}",
        agent.get("title").and_then(Value::as_str).unwrap_or(title)
    );
    Ok(())
}

async fn cmd_say(a: &Args, api: &Api) -> Result<()> {
    let id = api.resolve_agent(a.pos(0, "agent")?).await?;
    let text = a.rest(1, "text")?;
    let route = if a.has("--priority") {
        "priority"
    } else {
        "inbox"
    };
    api.post(
        &format!("/api/v1/agents/{id}/{route}"),
        json!({ "payload": text }),
    )
    .await?;
    if a.has("--no-wait") {
        outln!("sent");
        return Ok(());
    }
    let timeout = Duration::from_secs(a.num("--timeout", 30u64)?);
    let settle = a.num("--settle", 3u32)?;
    let (quiet, agents) = api.wait_quiet_with_agents(timeout, settle).await?;
    if !quiet {
        outln!(
            "TIMEOUT after {}s — could not confirm quiet:",
            timeout.as_secs()
        );
    }
    let Some(agents) = agents else {
        outln!("no agent state received");
        std::process::exit(1);
    };
    outln!("{}", render::agents(&agents));
    if !quiet {
        std::process::exit(1);
    }
    // Errored agents don't block quiescence, so say so out loud.
    let errored = agents
        .iter()
        .filter(|a| a.get("status").and_then(Value::as_str) == Some("errored"))
        .count();
    if errored > 0 {
        outln!("\n{errored} agent(s) errored — `saturnctl logs` for detail");
        std::process::exit(1);
    }
    Ok(())
}

/// Tail `/events`. Stops on `-n`, on `--until quiet`, or at `--timeout`;
/// the timeout is the backstop, so an idle canvas can't hang the caller.
async fn cmd_watch(a: &Args, api: &Api) -> Result<()> {
    use futures_util::StreamExt;

    a.reject_unknown_flags(&["--until", "--timeout", "-n", "--filter", "--width", "--dir"])?;
    if let Some(stray) = a.positional.first() {
        bail!("`watch` takes no positional arguments; got {stray:?}");
    }
    // Bounded: a huge value overflows the deadline arithmetic and panics.
    let secs: u64 = a.num("--timeout", 30u64)?;
    if secs == 0 || secs > 86_400 {
        bail!("--timeout must be between 1 and 86400 seconds, got {secs}");
    }
    let timeout = Duration::from_secs(secs);
    // `Option`, not a sentinel: `-n <usize::MAX>` would read as "no goal".
    let max: Option<usize> = match a.get("-n") {
        None => None,
        Some(v) => {
            let n: usize = v
                .parse()
                .map_err(|_| anyhow!("-n must be a number, got {v:?}"))?;
            if n == 0 {
                bail!("-n 0 would watch nothing; omit it to tail until quiet or timeout");
            }
            Some(n)
        }
    };
    let width: usize = a.num("--width", 120usize)?;
    let filter = match a.get("--filter") {
        Some(p) => Some(regex::Regex::new(p).with_context(|| format!("bad --filter {p:?}"))?),
        None => None,
    };
    let until_quiet = match a.get("--until") {
        None => false,
        Some("quiet") => true,
        // Silently ignoring an unknown value reads as "it watched nothing".
        Some(other) => bail!("--until {other:?} is not supported; the only value is `quiet`"),
    };

    let deadline = Instant::now() + timeout;
    let resp = match tokio::time::timeout_at(
        deadline.into(),
        api.http
            .get(format!("{}/api/v1/events", api.base))
            .header("Cookie", &api.cookie)
            .send(),
    )
    .await
    {
        Ok(resp) => resp.context("GET /events")?,
        Err(_) => {
            return saturn_harness::watch::verdict(
                Stop::Timeout,
                &Goal {
                    until_quiet,
                    max,
                    shown: 0,
                    timeout_secs: timeout.as_secs(),
                },
            );
        }
    }
    .error_for_status()
    .context("SSE stream rejected")?;

    let mut parser = saturn_harness::sse::Parser::default();
    let mut body = resp.bytes_stream();
    let mut shown = 0usize;
    // Counted separately from `shown`: `--filter` must not stop `--until
    // quiet` from ever arming, or a non-matching filter burns the timeout.
    let mut received = 0usize;

    // Quiescence is polled on the side: the stream itself never says "done",
    // and waiting on silence alone would stop early mid-dispatch.
    let quiet = async {
        if until_quiet {
            api.wait_quiet(timeout, 3).await
        } else {
            std::future::pending().await
        }
    };
    tokio::pin!(quiet);

    let stop = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if let Some(stop) = saturn_harness::watch::next_stop(shown, max, remaining.is_zero()) {
            break stop;
        }
        tokio::select! {
            // Only after activity: an already-quiet canvas is the normal
            // state when the tail starts, and exiting there watches nothing.
            // A polling failure is NOT quiet — a runtime that died mid-watch
            // would otherwise end the tail as if the work had finished.
            settled = &mut quiet, if received > 0 => break match settled {
                Ok(true) => Stop::Quiet,
                Ok(false) => Stop::Timeout,
                Err(e) => Stop::Failed(e),
            },
            chunk = tokio::time::timeout(remaining, body.next()) => {
                let chunk = match chunk {
                    Ok(Some(c)) => c.context("reading the SSE stream")?,
                    // The runtime ends the stream on a lagging subscriber to
                    // force a resync, so EOF means events were missed.
                    Ok(None) => break Stop::StreamEnded { received },
                    Err(_) => break Stop::Timeout,
                };
                let mut lost = false;
                for frame in parser.push(&chunk)? {
                    received += 1;
                    // Parsed before filtering: the runtime emits a literal
                    // `data: error` frame when an event fails to serialize,
                    // and a filter must not hide a genuinely lost event.
                    let parsed = serde_json::from_str::<Value>(&frame.data);
                    if parsed.is_ok() && filter.as_ref().is_some_and(|r| !r.is_match(&frame.name)) {
                        continue;
                    }
                    match parsed {
                        Ok(data) => outln!("{}", render::event_line(&frame.name, &data, width)),
                        Err(_) => {
                            outln!(
                                "{:28}  <unparseable> {}",
                                frame.name,
                                render::clip(&frame.data, width)
                            );
                            lost = true;
                            break;
                        }
                    }
                    shown += 1;
                    if max.is_some_and(|m| shown >= m) {
                        break;
                    }
                }
                if lost {
                    break Stop::Unparseable;
                }
            }
        }
    };

    saturn_harness::watch::verdict(
        stop,
        &Goal {
            until_quiet,
            max,
            shown,
            timeout_secs: timeout.as_secs(),
        },
    )
}

async fn cmd_state(api: &Api) -> Result<()> {
    outln!("{}", render::agents(&api.agents().await?));

    let callbacks = api.get("/api/v1/callbacks").await.unwrap_or(Value::Null);
    let pending: Vec<&Value> = callbacks
        .as_array()
        .map(|v| {
            v.iter()
                .filter(|c| c.get("status").and_then(Value::as_str) == Some("pending"))
                .collect()
        })
        .unwrap_or_default();
    if !pending.is_empty() {
        outln!("\ncallbacks ({} pending)", pending.len());
        for c in pending {
            outln!(
                "  {}  → {}  {}",
                render::short_id(c.get("id").and_then(Value::as_str).unwrap_or("?")),
                c.get("to_agent").and_then(Value::as_str).unwrap_or("user"),
                render::clip(c.get("question").and_then(Value::as_str).unwrap_or(""), 60),
            );
        }
    }

    if let Ok(list) = api.get("/api/v1/integrations").await {
        let items = list
            .get("integrations")
            .and_then(Value::as_array)
            .or(list.as_array());
        if let Some(items) = items.filter(|i| !i.is_empty()) {
            outln!("\nintegrations ({})", items.len());
            for i in items {
                outln!(
                    "  {:8}  {}",
                    i.get("kind").and_then(Value::as_str).unwrap_or("?"),
                    i.get("name").and_then(Value::as_str).unwrap_or("?"),
                );
            }
        }
    }
    Ok(())
}

async fn cmd_history(a: &Args, api: &Api) -> Result<()> {
    let id = api.resolve_agent(a.pos(0, "agent")?).await?;
    let n: usize = a.num("-n", 30usize)?;
    let width: usize = a.num("--width", 100usize)?;
    let entries = api
        .get(&format!("/api/v1/agents/{id}/history?limit={n}&order=desc"))
        .await?;
    let mut entries = entries.as_array().cloned().unwrap_or_default();
    entries.reverse();
    outln!("{}", render::history(&entries, width));
    Ok(())
}

async fn cmd_requests(a: &Args, h: &Harness) -> Result<()> {
    let full = a.has("--full");
    let url = format!(
        "{}/__requests{}",
        h.mock(),
        if full { "?full=1" } else { "" }
    );
    let body: Value = reqwest::get(&url).await?.json().await?;
    let all = body.as_array().cloned().unwrap_or_default();
    let n: usize = a.num("-n", 20usize)?;
    let shown = &all[all.len().saturating_sub(n)..];
    if full {
        outln!("{}", serde_json::to_string_pretty(&shown)?);
        return Ok(());
    }
    outln!("{}", render::request_summary(shown));
    Ok(())
}

fn cmd_logs(a: &Args, h: &Harness) -> Result<()> {
    let n: usize = a.num("-n", 40usize)?;
    let path = h.dir.join("saturn.log");
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let lines: Vec<&str> = text.lines().collect();
    for l in &lines[lines.len().saturating_sub(n)..] {
        outln!("{l}");
    }
    Ok(())
}

async fn cmd_api(a: &Args, api: &Api) -> Result<()> {
    let method: reqwest::Method = a
        .pos(0, "METHOD")?
        .to_uppercase()
        .parse()
        .context("bad method")?;
    let path = a.pos(1, "path")?;
    let path = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/api/v1/{path}")
    };
    let body = match a.positional.get(2) {
        Some(raw) => Some(serde_json::from_str(raw).context("body is not valid JSON")?),
        None => None,
    };
    let out = api.call(method, &path, body).await?;
    outln!("{}", serde_json::to_string_pretty(&out)?);
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let Some(args) = Args::parse()? else {
        outln!("{USAGE}");
        return Ok(());
    };
    // Default anchors to the repo root, not the cwd: a cwd-relative default
    // silently boots a second instance when you run from a subdirectory.
    let dir: PathBuf = match args
        .get("--dir")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("SATURN_HARNESS_DIR").map(PathBuf::from))
    {
        Some(d) => d,
        None => repo_root()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(".saturn-harness"),
    };

    // Verbs that don't need a live instance.
    match args.cmd.as_str() {
        "up" => return cmd_up(&args, dir).await,
        "down" => return cmd_down(&args, dir),
        "status" => return cmd_status(dir),
        _ => {}
    }

    let h = Harness::load(&dir)?;
    // An `up` interrupted before login persists state with no cookie; every
    // verb would otherwise 401 with nothing pointing at the cause.
    if h.cookie.is_empty() {
        bail!(
            "harness at {} never finished logging in — `saturnctl down` then `up` again",
            dir.display()
        );
    }
    if !is_our_process(h.saturn_pid, h.saturn_started) {
        bail!(
            "saturn (pid {}) is gone — check {}",
            h.saturn_pid,
            h.dir.join("saturn.log").display()
        );
    }
    let api = Api::new(h.api(), h.cookie.clone());

    match args.cmd.as_str() {
        "spawn" => cmd_spawn(&args, &api).await,
        "say" => cmd_say(&args, &api).await,
        "state" => cmd_state(&api).await,
        "watch" => cmd_watch(&args, &api).await,
        "history" => cmd_history(&args, &api).await,
        "logs" => cmd_logs(&args, &h),
        "requests" => cmd_requests(&args, &h).await,
        "api" => cmd_api(&args, &api).await,
        other => bail!("unknown command {other:?}\n\n{USAGE}"),
    }
}
