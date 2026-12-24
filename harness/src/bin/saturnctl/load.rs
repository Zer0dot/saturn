//! `saturnctl load`: sends one message to each of N fresh agents on a running
//! runtime backed by `mockllm`, and prints one JSON line of latencies.

use super::{cookie_set_by, login, proc_stat, subscribe, Api, Args};
use anyhow::{bail, Context, Result};
use futures_util::{future, stream, StreamExt, TryStreamExt};
use reqwest::{Method, Response};
use saturn_harness::mock::Stats;
use saturn_harness::{now_us, script::synthetic_text, sse};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::{timeout, timeout_at};

const OPERATOR_KEY: &str = "SATURN_SELFHOST__OPERATOR_TOKEN=";
/// Small enough that the runtime keeps each message inline (64 KiB per part).
const PRELOAD_TOKENS: usize = 5_000;
const SETUP_CONCURRENCY: usize = 16;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const HEALTH_PERIOD: Duration = Duration::from_millis(50);
const GRAPH_PERIOD: Duration = Duration::from_millis(500);
/// The runtime's cap on the agents whose chunks one connection receives.
const MAX_SUBSCRIBED_AGENTS: usize = 16;
/// `USER_HZ`, fixed at 100 on every Linux ABI.
const TICKS_PER_SEC: f64 = 100.0;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Signal {
    Sent,
    Executing,
    Chunk,
    StreamEnd,
    Compacting,
}

struct Event {
    at_us: u64,
    agent: String,
    signal: Signal,
}

/// The runtime events this driver measures: the only reader of their names
/// and fields.
fn signal(frame: &sse::Frame) -> Option<(String, Signal)> {
    let (agent, signal) = match frame.name.as_str() {
        "message.sent" => ("to", Signal::Sent),
        "agent.status_changed" => ("id", Signal::Executing),
        "agent.stream_chunk" => ("agent_id", Signal::Chunk),
        "agent.stream_end" => ("agent_id", Signal::StreamEnd),
        "agent.compaction_started" => ("agent_id", Signal::Compacting),
        _ => return None,
    };
    let data: Value = serde_json::from_str(&frame.data).ok()?;
    if signal == Signal::Executing && data["status"] != "executing" {
        return None;
    }
    Some((data[agent].as_str()?.to_string(), signal))
}

/// One SSE stream, subscribed to the chunks of `warm` like a browser window
/// to its open chats. Every other event arrives unasked.
struct Client {
    api: Arc<Api>,
    warm: Vec<String>,
    events: Response,
    parser: sse::Parser,
    /// Of the last subscription; 0 until the opening reset is answered.
    revision: u64,
}

impl Client {
    /// Returns once the subscription holds.
    async fn connect(api: Arc<Api>, warm: Vec<String>) -> Result<Self> {
        let response = api.request(Method::GET, "/api/v1/events").send().await?;
        let mut client = Self {
            api,
            warm,
            events: response.error_for_status().context("SSE stream rejected")?,
            parser: sse::Parser::default(),
            revision: 0,
        };
        while client.revision == 0 {
            client.next().await?;
        }
        Ok(client)
    }

    /// The next frames, after renewing the subscription a reset among them
    /// ended.
    async fn next(&mut self) -> Result<Vec<sse::Frame>> {
        let bytes = self.events.chunk().await?;
        let bytes = bytes.context("the runtime ended the SSE stream")?;
        let frames = self.parser.push(&bytes)?;
        for reset in frames.iter().filter(|frame| is_reset(frame)) {
            let reset = serde_json::from_str(&reset.data)?;
            self.revision += 1;
            subscribe(&self.api, &reset, self.revision, &self.warm).await?;
        }
        Ok(frames)
    }
}

fn is_reset(frame: &sse::Frame) -> bool {
    frame.name == "stream.reset"
}

/// How often the runtime dropped a client's events.
#[derive(Default)]
struct Drops {
    disconnects: AtomicU64,
    lags: AtomicU64,
}

/// Reads one SSE client until aborted, reconnecting whenever the runtime ends
/// its stream.
async fn follow(mut client: Client, drops: Arc<Drops>, sink: Option<mpsc::UnboundedSender<Event>>) {
    loop {
        while let Ok(frames) = client.next().await {
            let at_us = now_us();
            let lags = frames.iter().filter(|frame| is_reset(frame)).count();
            drops.lags.fetch_add(lags as u64, Ordering::Relaxed);
            let Some(sink) = &sink else { continue };
            for (agent, signal) in frames.iter().filter_map(signal) {
                let _ = sink.send(Event {
                    at_us,
                    agent,
                    signal,
                });
            }
        }
        drops.disconnects.fetch_add(1, Ordering::Relaxed);
        client = loop {
            match Client::connect(client.api.clone(), client.warm.clone()).await {
                Ok(client) => break client,
                Err(_) => tokio::time::sleep(Duration::from_millis(250)).await,
            }
        };
    }
}

/// Microseconds each `/health` call took, one started every
/// [`HEALTH_PERIOD`] whether or not the previous ones returned.
async fn probe_health(api: Arc<Api>, mut done: watch::Receiver<bool>) -> Vec<Option<u64>> {
    let mut tick = tokio::time::interval(HEALTH_PERIOD);
    let mut probes = JoinSet::new();
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = done.changed() => return probes.join_all().await,
        }
        let api = api.clone();
        probes.spawn(async move {
            let started = Instant::now();
            let request = api.request(Method::GET, "/health");
            let response = request.timeout(REQUEST_TIMEOUT).send().await;
            let healthy = response.is_ok_and(|r| r.status().is_success());
            healthy.then(|| started.elapsed().as_micros() as u64)
        });
    }
}

/// One agent of the run.
struct Target {
    id: String,
    title: String,
}

/// Logs in, then trades the launcher's operator token for its cookie.
async fn connect(base: &str, secrets: &str) -> Result<Api> {
    let identity = login(base).await?;
    let file = std::fs::read_to_string(secrets).with_context(|| format!("reading {secrets}"))?;
    let token = file
        .lines()
        .find_map(|line| line.strip_prefix(OPERATOR_KEY))
        .with_context(|| format!("{secrets} has no {OPERATOR_KEY} line"))?;
    let request = Api::new(base.to_string(), identity.clone())
        .request(Method::POST, "/api/v1/operator/session")
        .json(&json!({ "token": token }));
    let operator = cookie_set_by(request)
        .await
        .context("POST /operator/session")?;
    Ok(Api::new(
        base.to_string(),
        format!("{identity}; {operator}"),
    ))
}

async fn send(api: &Api, target: &Target, payload: &str) -> Result<Value> {
    let path = format!("/api/v1/agents/{}/inbox", target.id);
    api.post(&path, json!({ "payload": payload })).await
}

/// CPU ticks used so far and peak resident KiB of `pid`.
fn usage(pid: u32) -> Option<(u64, u64)> {
    let ticks = proc_stat(pid, 11)? + proc_stat(pid, 12)?;
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let peak = status.lines().find_map(|l| l.strip_prefix("VmHWM:"))?;
    Some((ticks, peak.split_whitespace().next()?.parse().ok()?))
}

/// Nearest-rank percentiles of microsecond samples, in milliseconds.
fn summary(mut samples: Vec<u64>) -> Value {
    samples.sort_unstable();
    let at = |q: f64| {
        let rank = (samples.len() as f64 * q).ceil() as usize;
        let sample = samples.get(rank.max(1) - 1);
        sample.map(|us| *us as f64 / 1000.0)
    };
    json!({ "n": samples.len(), "p50": at(0.5), "p99": at(0.99), "max": at(1.0) })
}

/// Microsecond samples of every latency the run measures.
#[derive(Debug, Default, PartialEq)]
struct Latencies {
    dispatch: Vec<u64>,
    ttft: Vec<u64>,
    chunk_gap: Vec<u64>,
    stream_lag: Vec<u64>,
    round_overhead: Vec<u64>,
}

/// `t0` is when every message was posted.
fn latencies(
    targets: &[&Target],
    events: &[Event],
    stats: &Stats,
    t0: u64,
    tool_us: u64,
) -> Latencies {
    let mut by_agent: HashMap<&str, Vec<&Event>> = HashMap::new();
    for event in events {
        by_agent.entry(&event.agent).or_default().push(event);
    }
    let mut all = Latencies::default();
    for target in targets {
        let seen = by_agent.remove(target.id.as_str()).unwrap_or_default();
        let first = |signal| seen.iter().find(|e| e.signal == signal).map(|e| e.at_us);
        if let (Some(sent), Some(executing)) = (first(Signal::Sent), first(Signal::Executing)) {
            all.dispatch.push(executing.saturating_sub(sent));
        }
        let first_chunk = first(Signal::Chunk);
        all.ttft.extend(first_chunk.map(|at| at.saturating_sub(t0)));

        let mut ends = Vec::new();
        let mut last_chunk = None;
        for event in &seen {
            match event.signal {
                Signal::Chunk => {
                    let previous = last_chunk.replace(event.at_us);
                    all.chunk_gap
                        .extend(previous.map(|at| event.at_us.saturating_sub(at)));
                }
                Signal::StreamEnd => {
                    last_chunk = None;
                    ends.push(event.at_us);
                }
                _ => {}
            }
        }

        let exchanges = stats.get(&target.title).map_or(&[][..], Vec::as_slice);
        for pair in exchanges.windows(2) {
            let ended = pair[0].ended_us.map(|ended| ended + tool_us);
            all.round_overhead
                .extend(ended.map(|ended| pair[1].arrived_us.saturating_sub(ended)));
        }
        // After a dropped stream the two sides no longer pair up.
        if ends.len() == exchanges.len() {
            let pairs = ends.iter().zip(exchanges);
            all.stream_lag
                .extend(pairs.filter_map(|(end, x)| Some(end.saturating_sub(x.ended_us?))));
        }
    }
    all
}

/// The control endpoints of the mock provider.
struct Mock {
    http: reqwest::Client,
    base: String,
}

impl Mock {
    async fn reset(&self) -> Result<()> {
        let request = self.http.post(format!("{}/__reset", self.base));
        let response = request.send().await.context("resetting the mock")?;
        response.error_for_status().context("resetting the mock")?;
        Ok(())
    }

    async fn stats(&self) -> Result<Stats> {
        let request = self.http.get(format!("{}/__stats", self.base));
        let response = request.send().await.context("reading the mock's stats")?;
        Ok(response.error_for_status()?.json().await?)
    }
}

/// What polling `/graph` until every agent answered and settled has seen.
struct Progress {
    graph_us: Vec<u64>,
    graph_failed: usize,
    /// Agents neither errored nor idle after reaching the mock.
    unfinished: usize,
    errored: usize,
}

struct Load {
    api: Arc<Api>,
    mock: Mock,
    /// Opens the title of every agent this run creates.
    prefix: String,
    agents: usize,
    clients: usize,
    model: String,
    history_tokens: usize,
    tool_us: u64,
    /// For each of setup, measurement and cleanup.
    timeout: Duration,
    pid: Option<u32>,
}

impl Load {
    fn owns(&self, agent: &Value) -> bool {
        let title = agent["title"].as_str();
        title.is_some_and(|title| title.starts_with(&self.prefix))
    }

    async fn create_agents(&self) -> Result<Vec<Target>> {
        let create = |i| async move {
            let title = format!("{}{i}", self.prefix);
            let body = json!({ "title": title, "model": self.model });
            let agent = self.api.post("/api/v1/agents", body).await?;
            let id = agent["id"].as_str().context("agent has no id")?.to_string();
            Ok(Target { id, title })
        };
        let created = stream::iter(0..self.agents).map(create);
        created.buffered(SETUP_CONCURRENCY).try_collect().await
    }

    /// Gives every agent its history and waits until all are idle again.
    async fn preload(&self, targets: &[Target]) -> Result<()> {
        let tokens = self.history_tokens;
        eprintln!("preloading {tokens} tokens of history per agent…");
        let fill = |target| async move {
            for start in (0..tokens).step_by(PRELOAD_TOKENS) {
                let text = synthetic_text(PRELOAD_TOKENS.min(tokens - start));
                send(&self.api, target, &format!("preload: {text}")).await?;
            }
            anyhow::Ok(())
        };
        let filled = stream::iter(targets).map(fill);
        let filled = filled.buffer_unordered(SETUP_CONCURRENCY);
        filled.try_collect::<Vec<()>>().await?;
        // The caller bounds the wait.
        let (_, agents) = self.api.wait_quiet_with_agents(Duration::MAX, 3).await?;
        let mut ours = agents.iter().flatten().filter(|agent| self.owns(agent));
        if ours.any(|agent| agent["status"] == "errored") {
            bail!("an agent errored while its history was preloaded");
        }
        Ok(())
    }

    /// The agents, idle with their history, and the SSE clients, each
    /// subscribed to the next few agents.
    async fn set_up(&self) -> Result<(Vec<Target>, Vec<Client>)> {
        let targets = self.create_agents().await?;
        if self.history_tokens > 0 {
            self.preload(&targets).await?;
        }
        let mut clients = Vec::new();
        let mut ids = targets.iter().map(|target| target.id.clone()).cycle();
        for _ in 0..self.clients {
            let warm = ids.by_ref().take(MAX_SUBSCRIBED_AGENTS.min(targets.len()));
            clients.push(Client::connect(self.api.clone(), warm.collect()).await?);
        }
        self.mock.reset().await?;
        Ok((targets, clients))
    }

    async fn wait_finished(&self, targets: &[&Target], deadline: Instant) -> Result<Progress> {
        let mut progress = Progress {
            graph_us: Vec::new(),
            graph_failed: 0,
            unfinished: targets.len(),
            errored: 0,
        };
        loop {
            // Read before the graph: an agent idle after its first request is done.
            let stats = self.mock.stats().await?;
            let asked = Instant::now();
            let graph = self.api.get("/api/v1/graph?nodes_only=true");
            if let Ok(Ok(graph)) = timeout_at(deadline.into(), graph).await {
                progress.graph_us.push(asked.elapsed().as_micros() as u64);
                let nodes = graph["nodes"].as_array().context("graph has no nodes")?;
                let status: HashMap<_, _> = nodes
                    .iter()
                    .map(|node| (node["id"].as_str(), node["status"].as_str()))
                    .collect();
                (progress.unfinished, progress.errored) = (0, 0);
                for target in targets {
                    match status.get(&Some(target.id.as_str())).copied().flatten() {
                        Some("errored") => progress.errored += 1,
                        Some("idle") if stats.contains_key(&target.title) => {}
                        _ => progress.unfinished += 1,
                    }
                }
                if progress.unfinished == 0 {
                    return Ok(progress);
                }
            } else {
                progress.graph_failed += 1;
            }
            if Instant::now() >= deadline {
                return Ok(progress);
            }
            tokio::time::sleep(GRAPH_PERIOD).await;
        }
    }

    /// Runs the load and prints its report. Fails when any agent did.
    async fn measure(&self) -> Result<()> {
        let set_up = timeout(self.timeout, self.set_up()).await;
        let (targets, clients) =
            set_up.with_context(|| format!("setup took over {:?}", self.timeout))??;

        let drops = Arc::new(Drops::default());
        let (sink, mut incoming) = mpsc::unbounded_channel();
        // Only the first client is measured.
        let mut sink = Some(sink);
        let mut readers = JoinSet::new();
        for client in clients {
            readers.spawn(follow(client, drops.clone(), sink.take()));
        }
        let (finish, done) = watch::channel(false);
        let health = tokio::spawn(probe_health(self.api.clone(), done));

        let before = self.pid.and_then(usage);
        let started = Instant::now();
        let deadline = started + self.timeout;
        let t0 = now_us();
        let post = |target| timeout_at(deadline.into(), send(&self.api, target, "go"));
        let posted = future::join_all(targets.iter().map(post)).await;
        let sent: Vec<&Target> = targets
            .iter()
            .zip(&posted)
            .filter_map(|(target, posted)| matches!(posted, Ok(Ok(_))).then_some(target))
            .collect();
        let progress = self.wait_finished(&sent, deadline).await?;
        let wall_s = started.elapsed().as_secs_f64();
        let used = before.zip(self.pid.and_then(usage));
        let (cpu_cores, peak_rss_mib) = used
            .map(|((from, _), (to, peak_kib))| {
                let cpu_s = (to - from) as f64 / TICKS_PER_SEC;
                (cpu_s / wall_s, peak_kib / 1024)
            })
            .unzip();

        finish.send_replace(true);
        let health = health.await?;
        // The last turns' SSE frames may trail their graph status.
        tokio::time::sleep(GRAPH_PERIOD).await;
        readers.shutdown().await;
        let mut events = Vec::new();
        while let Some(event) = incoming.recv().await {
            events.push(event);
        }
        let stats = self.mock.stats().await?;
        let latency = latencies(&sent, &events, &stats, t0, self.tool_us);
        let compacting = events.iter().filter(|e| e.signal == Signal::Compacting);
        let post_failed = targets.len() - sent.len();
        let report = json!({
            "bench": "load",
            "agents": self.agents,
            "clients": self.clients,
            "history_tokens": self.history_tokens,
            "wall_s": wall_s,
            "dispatch_ms": summary(latency.dispatch),
            "ttft_ms": summary(latency.ttft),
            "chunk_gap_ms": summary(latency.chunk_gap),
            "stream_lag_ms": summary(latency.stream_lag),
            "round_overhead_ms": summary(latency.round_overhead),
            "health_failed": health.iter().filter(|probe| probe.is_none()).count(),
            "health_ms": summary(health.into_iter().flatten().collect()),
            "graph_failed": progress.graph_failed,
            "graph_ms": summary(progress.graph_us),
            "sse_disconnects": drops.disconnects.load(Ordering::Relaxed),
            "sse_lags": drops.lags.load(Ordering::Relaxed),
            "compactions": compacting.count(),
            "cpu_cores": cpu_cores,
            "peak_rss_mib": peak_rss_mib,
            "post_failed": post_failed,
            "unfinished": progress.unfinished,
            "errored": progress.errored,
        });
        outln!("{report}");
        let failed = post_failed + progress.unfinished + progress.errored;
        if failed > 0 {
            bail!("{failed} of {} agent(s) did not finish", self.agents);
        }
        Ok(())
    }

    async fn terminate_agents(&self) -> Result<()> {
        let agents = self.api.agents().await?;
        let ours = agents.iter().filter(|agent| self.owns(agent));
        let terminate = |agent: &Value| {
            let id = agent["id"].as_str().unwrap_or_default();
            let path = format!("/api/v1/agents/{id}/terminate");
            async move { self.api.post(&path, json!({})).await }
        };
        let ended = stream::iter(ours.map(terminate)).buffer_unordered(SETUP_CONCURRENCY);
        let ended: Vec<Result<Value>> = ended.collect().await;
        ended.into_iter().try_for_each(|ended| ended.map(drop))
    }
}

pub(super) async fn run(a: &Args) -> Result<()> {
    a.reject_unknown_flags(&[
        "--api",
        "--secrets",
        "--mock",
        "--model",
        "--agents",
        "--clients",
        "--history-tokens",
        "--tool-ms",
        "--timeout",
        "--pid",
        "--dir",
    ])?;
    let required = |flag: &str| a.get(flag).with_context(|| format!("{flag} is required"));
    let base = required("--api")?.trim_end_matches('/');
    let mock = required("--mock")?.trim_end_matches('/');
    let secrets = required("--secrets")?;
    let agents: usize = a.num("--agents", 50)?;
    let clients: usize = a.num("--clients", 10)?;
    if agents == 0 || clients == 0 {
        bail!("--agents and --clients must be at least 1");
    }
    let pid = a.get("--pid").map(|pid| {
        let readable = pid.parse().ok().filter(|pid| usage(*pid).is_some());
        readable.with_context(|| format!("--pid must be one process in /proc, got {pid:?}"))
    });
    let pid = pid.transpose()?;
    let mock = Mock {
        http: reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()?,
        base: mock.to_string(),
    };
    let api = timeout(REQUEST_TIMEOUT, connect(base, secrets)).await;
    let load = Load {
        prefix: format!("load-{}-", now_us() / 1_000_000),
        agents,
        clients,
        model: a.get("--model").unwrap_or("mock").to_string(),
        history_tokens: a.num("--history-tokens", 0)?,
        tool_us: u64::from(a.num("--tool-ms", 0u32)?) * 1000,
        timeout: Duration::from_secs(a.num("--timeout", 300u32)?.into()),
        pid,
        api: Arc::new(api.context("logging in")??),
        mock,
    };
    // Proves the address before any agent exists.
    load.mock.reset().await?;

    let measured = load.measure().await;
    let ended = timeout(load.timeout, load.terminate_agents()).await;
    if !matches!(ended, Ok(Ok(()))) {
        eprintln!("could not terminate every agent titled {}*", load.prefix);
    }
    measured
}

#[cfg(test)]
mod tests {
    use super::*;
    use saturn_harness::mock::Exchange;

    #[test]
    fn the_subscription_cap_is_the_runtimes() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../saturn/src/events/bus.rs");
        let source = std::fs::read_to_string(path).unwrap();
        let cap = format!("pub const MAX_SUBSCRIBED_AGENTS: usize = {MAX_SUBSCRIBED_AGENTS};");
        assert!(source.contains(&cap), "{cap}");
    }

    /// A renamed event or field would silently empty a metric.
    #[test]
    fn measured_events_are_declared_by_the_runtime() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../saturn/src/events.rs");
        let source = std::fs::read_to_string(path).unwrap();
        for (variant, name, field) in [
            ("MessageSent", "message.sent", "to"),
            ("AgentStatusChanged", "agent.status_changed", "id"),
            ("AgentStreamChunk", "agent.stream_chunk", "agent_id"),
            ("AgentStreamEnd", "agent.stream_end", "agent_id"),
            ("CompactionStarted", "agent.compaction_started", "agent_id"),
            ("StreamReset", "stream.reset", "connection_id"),
        ] {
            let named = format!("Self::{variant} {{ .. }} => {name:?}");
            assert!(source.contains(&named), "{named}");
            let declared = source.split_once(&format!("\n    {variant} {{\n")).unwrap();
            let fields = declared.1.split_once("\n    }").unwrap().0;
            assert!(
                fields
                    .lines()
                    .any(|line| line.trim() == format!("{field}: String,")),
                "{variant}.{field}: {fields}"
            );
            let frame = sse::Frame {
                name: name.into(),
                data: json!({ (field): "a1", "status": "executing" }).to_string(),
            };
            let measured = signal(&frame).map(|(agent, _)| agent);
            assert!(
                is_reset(&frame) || measured.as_deref() == Some("a1"),
                "{name}"
            );
        }
    }

    #[test]
    fn only_an_executing_status_is_a_dispatch() {
        let frame = sse::Frame {
            name: "agent.status_changed".into(),
            data: json!({ "id": "a1", "status": "idle" }).to_string(),
        };
        assert_eq!(signal(&frame), None);
    }

    #[test]
    fn each_latency_spans_its_documented_endpoints() {
        const T0: u64 = 1_000_000;
        let target = |id: &str| Target {
            id: id.into(),
            title: format!("load-{id}"),
        };
        let events = |agent: &str, seen: &[(u64, Signal)]| -> Vec<Event> {
            let event = |(at, signal): &(u64, Signal)| Event {
                at_us: T0 + at,
                agent: agent.into(),
                signal: *signal,
            };
            seen.iter().map(event).collect()
        };
        let exchanges = |spans: [(u64, u64); 2]| {
            let exchange = |(arrived, ended)| Exchange {
                arrived_us: T0 + arrived,
                ended_us: Some(T0 + ended),
            };
            spans.map(exchange).to_vec()
        };
        let whole = [
            (1_000, Signal::Sent),
            (4_000, Signal::Executing),
            (10_000, Signal::Chunk),
            (12_000, Signal::Chunk),
            (13_000, Signal::StreamEnd),
            (30_000, Signal::Chunk),
            (35_000, Signal::Chunk),
            (36_000, Signal::StreamEnd),
        ];
        let dropped_end = [
            (2_000, Signal::Sent),
            (9_000, Signal::Executing),
            (20_000, Signal::Chunk),
            (40_000, Signal::StreamEnd),
        ];
        let mut seen = events("a", &whole);
        seen.extend(events("b", &dropped_end));
        let stats = Stats::from([
            (
                "load-a".into(),
                exchanges([(5_000, 12_400), (20_500, 35_500)]),
            ),
            (
                "load-b".into(),
                exchanges([(9_500, 21_000), (30_000, 39_000)]),
            ),
        ]);
        let targets = [target("a"), target("b"), target("silent")];
        let targets: Vec<&Target> = targets.iter().collect();
        assert_eq!(
            latencies(&targets, &seen, &stats, T0, 3_000),
            Latencies {
                dispatch: vec![3_000, 7_000],
                ttft: vec![10_000, 20_000],
                chunk_gap: vec![2_000, 5_000],
                stream_lag: vec![600, 500],
                round_overhead: vec![5_100, 6_000],
            }
        );
    }

    #[test]
    fn summary_takes_nearest_ranks_in_milliseconds() {
        let samples = (1..=200).rev().map(|ms| ms * 1_000).collect();
        assert_eq!(
            summary(samples),
            json!({ "n": 200, "p50": 100.0, "p99": 198.0, "max": 200.0 })
        );
        assert_eq!(
            summary(vec![1_500]),
            json!({ "n": 1, "p50": 1.5, "p99": 1.5, "max": 1.5 })
        );
        assert_eq!(
            summary(Vec::new()),
            json!({ "n": 0, "p50": null, "p99": null, "max": null })
        );
    }
}
