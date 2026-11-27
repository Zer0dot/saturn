//! `saturn-selfhost` — run Saturn locally as a single command.
//!
//! Boots the same tenant OCI image we deploy to Fly inside a libkrun microVM,
//! reproducing Fly's Firecracker isolation on the user's own machine — direct
//! image pull + libkrun calls, no external toolchain.

mod bootenv;
mod browser;
mod bundles;
mod commands;
mod config;
mod disk;
mod fsutil;
mod health;
mod image;
#[cfg(target_os = "linux")]
mod image_custody;
#[cfg(feature = "libkrun")]
mod libkrun;
mod mounts;
mod native;
mod netcfg;
mod nofile;
mod preflight;
mod proc;
mod runtime;
mod secrets;
mod selfupdate;
mod tailnet;
mod userns;

use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use clap::{Parser, Subcommand};

use config::Config;

#[derive(Parser)]
#[command(
    name = "saturn-selfhost",
    about = "Run Saturn locally: natively by default, or in a microVM with --vm",
    // -V/--version includes the pulled image's version, so clap's built-in
    // (which can only print a static string) is replaced by the flags below.
    disable_version_flag = true
)]
struct Cli {
    /// Host port forwarded to the guest (overrides SATURN_PORT).
    #[arg(long, global = true)]
    port: Option<u16>,
    /// Host address the app port binds on (overrides SATURN_BIND; default
    /// 127.0.0.1). Non-loopback exposes an unauthenticated Saturn to that
    /// network.
    #[arg(long, global = true)]
    bind: Option<Ipv4Addr>,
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
    /// Max agents executing concurrently — the dispatcher cap (overrides
    /// SATURN_MAX_CONCURRENT; image default 50). A cap saved in the app's
    /// settings takes precedence over this.
    #[arg(long = "max-concurrent", global = true, value_name = "AGENTS")]
    max_concurrent: Option<u32>,
    /// Size of the /data image in GiB (overrides SATURN_DATA_SIZE_GIB; default
    /// 8). Grows an existing image in place; shrinking is refused.
    #[arg(long = "size", global = true, value_name = "GIB")]
    data_size_gib: Option<u64>,
    /// Don't forward the ChatGPT sign-in callback port, freeing host :1455 for
    /// the `codex` CLI (overrides SATURN_CODEX_OAUTH; on by default).
    #[arg(long = "no-codex-oauth", global = true)]
    no_codex_oauth: bool,
    /// Disable Claude account sign-in (overrides SATURN_CLAUDE_OAUTH; on by default).
    /// Claude uses a pasted code, not a localhost callback port.
    #[arg(long = "no-claude-oauth", global = true)]
    no_claude_oauth: bool,
    /// Print the launcher's own version and the installed image's version
    /// (recorded at pull, refreshed by `update`).
    #[arg(short = 'V', long, global = true)]
    version: bool,
    /// Use the microVM backend instead of native host processes (overrides
    /// SATURN_MODE=vm|native and the mode the last `up` used).
    #[arg(long, global = true, conflicts_with = "native")]
    vm: bool,
    /// Use native host processes, also on an install that already holds VM
    /// canvas data (that data stays on the VM).
    #[arg(long, global = true)]
    native: bool,
    /// Print this launcher binary's own version.
    #[arg(long, global = true)]
    launcher_version: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Pull (if needed) + boot, wait, print the URL. Default when omitted.
    Up,
    /// Serve a protected Unix-socket backend for Tailscale Serve (foreground).
    Tailnet,
    /// Stop the microVM.
    Down,
    /// Adopt a stopped older installation without modifying its original image.
    #[cfg(target_os = "linux")]
    RecoverCanvasData,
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
    /// Re-pull the image and self-update this launcher to the latest release.
    Update,
    /// Stop + delete persistent state and secrets (clean slate).
    Nuke,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    if cli.launcher_version {
        println!("saturn-selfhost {}", env!("SATURN_VERSION"));
        return Ok(());
    }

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
        cli.max_concurrent,
        cli.data_size_gib,
        cli.no_codex_oauth,
        cli.bind,
    )?;
    cfg.claude_oauth &= !cli.no_claude_oauth;

    // After cfg resolution: the record lives beside the rootfs the cfg locates.
    if cli.version {
        println!("{}", commands::full_version_report(&cfg));
        return Ok(());
    }

    // Every fd-heavy path (image pull/unpack under up AND update, the VM fork,
    // net-backend spawn) descends from this process; raise before dispatch.
    nofile::raise();

    let flag = match (cli.vm, cli.native) {
        (true, _) => Some(native::Mode::Vm),
        (_, true) => Some(native::Mode::Native),
        _ => None,
    };
    // Resolved per command: a bad SATURN_MODE must never block down or nuke.
    let choice = || native::mode_for(&cfg, flag);
    let is_native = || -> Result<bool> { Ok(choice()?.mode == native::Mode::Native) };

    // No subcommand → `up`.
    match cli.command.unwrap_or(Command::Up) {
        Command::Up => {
            let choice = choice()?;
            // Held through the pid write; a stack that inherited it is running.
            let _lock = native::up_lock(
                &cfg.run_dir,
                || native::has_live_stack(&cfg) || commands::vm_running(&cfg),
                Duration::from_secs(15),
            )?;
            if choice.mode == native::Mode::Native {
                choice.check_up()?;
                let precheck = native::precheck(&cfg)?;
                let secrets = secrets::Secrets::ensure(&cfg.secrets_file)?;
                let operator_url = format!("{}#operator={}", cfg.app_url(), secrets.operator_token);
                browser::open_when_healthy(
                    &operator_url,
                    cfg.bind,
                    cfg.port,
                    cli.no_open,
                    _lock.as_ref(),
                );
                return match precheck {
                    native::Precheck::AlreadyRunning => Ok(()),
                    native::Precheck::Proceed(checked) => {
                        let (ncfg, bundle) = *checked;
                        native::up(&cfg, &ncfg, &bundle, &secrets, choice.persists())
                    }
                };
            }
            anyhow::ensure!(
                !native::has_live_stack(&cfg),
                "the native backend is running — stop it with `saturn down` first"
            );
            // Probe hypervisor availability first (KVM + userns on Linux, HVF +
            // entitlement on macOS): a fresh machine gets every problem with its
            // fix in one report, instead of a raw errno or a wasted image pull.
            preflight::check_up()?;
            commands::check_source_trust(&cfg)?;
            // Gate on port/running state BEFORE forking the opener — a busy port
            // or an already-up VM must not strand a detached 180s health-poller.
            let precheck = commands::precheck_up(&cfg)?;
            // Fork the browser opener BEFORE entering the user namespace: inside
            // it we are uid 0, and browsers refuse to run as root.
            let secrets = secrets::Secrets::ensure(&cfg.secrets_file)?;
            let operator_url = format!("{}#operator={}", cfg.app_url(), secrets.operator_token);
            browser::open_when_healthy(
                &operator_url,
                cfg.bind,
                cfg.port,
                cli.no_open,
                _lock.as_ref(),
            );
            match precheck {
                commands::Precheck::AlreadyRunning => Ok(()),
                commands::Precheck::Proceed => {
                    if choice.persists() {
                        native::persist_mode(&cfg.data_dir, native::Mode::Vm)?;
                    }
                    userns::reenter()?;
                    commands::up(&cfg)
                }
            }
        }
        Command::Nuke => {
            native::stop(&cfg)?;
            if native::needs_userns(choice().ok().as_ref()) {
                userns::reenter()?;
            }
            commands::nuke(&cfg)
        }
        Command::Tailnet => {
            let origin = cfg.external_base_url.as_deref().ok_or_else(|| {
                anyhow::anyhow!(
                    "Set SATURN_API__EXTERNAL_BASE_URL to the Tailscale Serve HTTPS origin"
                )
            })?;
            let secrets = secrets::Secrets::load(&cfg.secrets_file)?;
            tailnet::run(origin, cfg.port, &secrets.operator_token, &cfg.run_dir)
        }
        // Mode-agnostic: whichever backend is up gets stopped.
        Command::Down => {
            if native::stop(&cfg)? && !commands::vm_running(&cfg) {
                println!("stopped.");
            } else {
                commands::down(&cfg)?;
            }
            let released = native::await_lock_release(&cfg.run_dir, Duration::from_secs(15))?;
            if !released {
                eprintln!(
                    "warning: launcher.lock is still held ({})",
                    native::describe_holders(&cfg.run_dir)
                );
            }
            Ok(())
        }
        #[cfg(target_os = "linux")]
        Command::RecoverCanvasData => {
            image_custody::adopt(&cfg.data_dir)?;
            println!("Recovered data image ready. Keep the original data.img offline; start with the updated launcher.");
            Ok(())
        }
        Command::Status => {
            if is_native()? {
                native::status(&cfg)
            } else {
                println!("mode     : vm");
                commands::status(&cfg)
            }
        }
        Command::Logs { lines, follow } => {
            if is_native()? {
                native::logs(&cfg, lines, follow)
            } else {
                commands::logs(&cfg, lines, follow)
            }
        }
        Command::Update => {
            if is_native()? {
                native::update(&cfg)
            } else {
                commands::update(&cfg)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    #[test]
    fn injected_version_is_never_empty() {
        // Guards the env::var Ok("") trap: build.rs must never bake an empty
        // version, or `saturn --launcher-version` would print nothing.
        assert!(!env!("SATURN_VERSION").is_empty());
    }

    #[test]
    fn version_flags_parse_and_stay_distinct() {
        let cli = super::Cli::try_parse_from(["saturn", "-V"]).unwrap();
        assert!(cli.version && !cli.launcher_version);
        let cli = super::Cli::try_parse_from(["saturn", "--version"]).unwrap();
        assert!(cli.version);
        let cli = super::Cli::try_parse_from(["saturn", "--launcher-version"]).unwrap();
        assert!(cli.launcher_version && !cli.version);
        // Global like every other flag: subcommand position must keep working.
        let cli = super::Cli::try_parse_from(["saturn", "up", "-V"]).unwrap();
        assert!(cli.version);
        let cli = super::Cli::try_parse_from(["saturn", "status", "--launcher-version"]).unwrap();
        assert!(cli.launcher_version);
    }

    #[test]
    fn claude_optout_parses_globally_and_has_no_callback_port() {
        for args in [
            vec!["saturn", "--no-claude-oauth"],
            vec!["saturn", "up", "--no-claude-oauth"],
        ] {
            let cli = super::Cli::try_parse_from(args).unwrap();
            assert!(cli.no_claude_oauth);
            assert!(!cli.no_codex_oauth);
        }
        assert!(
            !super::Cli::try_parse_from(["saturn", "up"])
                .unwrap()
                .no_claude_oauth
        );
    }

    #[test]
    fn max_concurrent_flag_parses() {
        let cli = super::Cli::try_parse_from(["saturn", "up", "--max-concurrent", "10"]).unwrap();
        assert_eq!(cli.max_concurrent, Some(10));
    }

    #[test]
    fn backend_flags_parse_globally_and_exclude_each_other() {
        let cli = super::Cli::try_parse_from(["saturn", "up", "--native"]).unwrap();
        assert!(cli.native && !cli.vm);
        let cli = super::Cli::try_parse_from(["saturn", "--vm", "status"]).unwrap();
        assert!(cli.vm && !cli.native);
        assert!(super::Cli::try_parse_from(["saturn", "--vm", "--native", "up"]).is_err());
    }

    #[test]
    fn bind_flag_parses() {
        let cli = super::Cli::try_parse_from(["saturn", "up", "--bind", "0.0.0.0"]).unwrap();
        assert_eq!(cli.bind, Some(std::net::Ipv4Addr::UNSPECIFIED));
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
