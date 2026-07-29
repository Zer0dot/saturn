//! `saturn-selfhost` — run Saturn locally as a single command.
//!
//! Boots the same tenant OCI image we deploy to Fly inside a libkrun microVM,
//! reproducing Fly's Firecracker isolation on the user's own machine. The
//! `selfhost/saturn-selfhost` shell script is the behavioral spec; this binary
//! replaces its shell-out toolchain (krunvm/buildah/skopeo) with direct image
//! pull + libkrun calls.

mod bootenv;
mod browser;
mod commands;
mod config;
mod disk;
mod health;
mod image;
#[cfg(feature = "libkrun")]
mod libkrun;
mod mounts;
mod netcfg;
mod nofile;
mod preflight;
mod proc;
mod runtime;
mod secrets;
mod userns;

use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};

use config::Config;

#[derive(Parser)]
#[command(
    name = "saturn-selfhost",
    version = env!("SATURN_VERSION"),
    about = "Run Saturn locally in a microVM"
)]
struct Cli {
    /// Host port forwarded to the guest (overrides SATURN_PORT).
    #[arg(long, global = true)]
    port: Option<u16>,
    /// OCI image to pull and boot (overrides SATURN_IMAGE).
    #[arg(long, global = true)]
    image: Option<String>,
    /// Guest vCPUs (overrides SATURN_CPUS).
    #[arg(long, global = true)]
    cpus: Option<u32>,
    /// Guest RAM in MiB (overrides SATURN_MEM_MIB).
    #[arg(long = "mem", global = true)]
    mem_mib: Option<u32>,
    /// Host dir mounted at the guest's /data (overrides SATURN_HOME).
    #[arg(long = "data-dir", global = true)]
    data_dir: Option<PathBuf>,
    /// Don't auto-open the browser after boot (also honored via SATURN_NO_OPEN).
    #[arg(long = "no-open", global = true)]
    no_open: bool,
    /// Share a host dir into the guest via virtio-fs (repeatable; overrides
    /// SATURN_MOUNTS). HOST[:GUEST][:ro] — GUEST defaults to
    /// /data/workspace/<basename>, :ro makes it read-only.
    #[arg(long = "mount", global = true, value_name = "HOST[:GUEST][:ro]")]
    mount: Vec<String>,
    /// Max agents on the canvas; 0 = uncapped (overrides SATURN_CAP; image
    /// default 50).
    #[arg(long = "cap", global = true, value_name = "AGENTS")]
    cap: Option<u32>,
    /// Max tool-call rounds per agent turn (overrides SATURN_TOOL_ROUNDS;
    /// image default 100).
    #[arg(long = "tool-rounds", global = true, value_name = "ROUNDS")]
    tool_rounds: Option<u32>,
    /// Size of the /data image in GiB (overrides SATURN_DATA_SIZE_GIB; default
    /// 8). Grows an existing image in place; shrinking is refused.
    #[arg(long = "size", global = true, value_name = "GIB")]
    data_size_gib: Option<u64>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Pull (if needed) + boot, wait, print the URL. Default when omitted.
    Up,
    /// Stop the microVM.
    Down,
    /// Show running state, paths, and what's provisioned.
    Status,
    /// Tail the guest console log.
    Logs {
        /// Number of trailing lines to print.
        #[arg(short = 'n', long, default_value_t = 200)]
        lines: usize,
        /// Keep following the log (reopens across VM restarts).
        #[arg(short = 'f', long)]
        follow: bool,
    },
    /// Re-pull the image to the latest published bytes.
    Update,
    /// Stop + delete persistent state and secrets (clean slate).
    Nuke,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    // Flags win over env, which wins over defaults.
    let mut cfg = Config::from_env()?;
    cfg.apply_overrides(
        cli.port,
        cli.image,
        cli.cpus,
        cli.mem_mib,
        cli.data_dir,
        cli.mount,
        cli.cap,
        cli.tool_rounds,
        cli.data_size_gib,
    )?;

    // Every fd-heavy path (image pull/unpack under up AND update, the VM fork,
    // net-backend spawn) descends from this process; raise before dispatch.
    nofile::raise();

    // No subcommand → `up`, matching the reference script.
    match cli.command.unwrap_or(Command::Up) {
        // `up` boots the guest and `nuke` deletes guest-written (subuid-owned)
        // files; both need the rootless user-namespace mapping. reenter() either
        // returns here (already inside it) or re-execs us into it. Done before any
        // async runtime exists so the fork it performs is single-threaded.
        Command::Up => {
            // Probe hypervisor availability first (KVM + userns on Linux, HVF +
            // entitlement on macOS): a fresh machine gets every problem with its
            // fix in one report, instead of a raw errno or a wasted image pull.
            preflight::check_up()?;
            // Gate on port/running state BEFORE forking the opener — a busy port
            // or an already-up VM must not strand a detached 180s health-poller.
            match commands::precheck_up(&cfg)? {
                commands::Precheck::AlreadyRunning => Ok(()),
                commands::Precheck::Proceed => {
                    // Fork the browser opener BEFORE entering the user namespace: it
                    // must launch as the real user, because inside the namespace we
                    // are uid 0 and browsers refuse to run as root. The child waits
                    // for health, the parent boots the VM.
                    browser::open_when_healthy(
                        &format!("http://localhost:{}", cfg.port),
                        cfg.port,
                        cli.no_open,
                    );
                    userns::reenter()?;
                    commands::up(&cfg)
                }
            }
        }
        Command::Nuke => {
            userns::reenter()?;
            commands::nuke(&cfg)
        }
        Command::Down => commands::down(&cfg),
        Command::Status => commands::status(&cfg),
        Command::Logs { lines, follow } => commands::logs(&cfg, lines, follow),
        Command::Update => commands::update(&cfg),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn injected_version_is_never_empty() {
        // Guards the env::var Ok("") trap: build.rs must never bake an empty
        // version, or `saturn --version` would print nothing.
        assert!(!env!("SATURN_VERSION").is_empty());
    }

    #[test]
    fn dev_build_reports_the_crate_version() {
        // `cargo test` sets no SATURN_RELEASE_VERSION, so build.rs must fall back
        // to the crate version rather than an empty or stale string.
        if std::env::var_os("SATURN_RELEASE_VERSION").is_none_or(|v| v.is_empty()) {
            assert_eq!(env!("SATURN_VERSION"), env!("CARGO_PKG_VERSION"));
        }
    }
}
