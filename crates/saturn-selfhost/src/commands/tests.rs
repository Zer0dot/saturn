use super::*;

mod boot;
mod environment;
mod lifecycle;
mod network;

/// A unique scratch dir under the system temp dir for filesystem-touching tests.
fn tmp_scratch() -> PathBuf {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("saturn-cmd-test-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn test_cfg() -> Config {
    Config {
        port: 9000,
        bind: Ipv4Addr::LOCALHOST,
        data_dir: PathBuf::from("/home/u/.saturn"),
        secrets_file: PathBuf::from("/home/u/.config/saturn-selfhost/secrets.env"),
        // Never a real path: precheck reads run_dir's pidfile, so a live
        // VM on this machine would flip is_running under the tests.
        run_dir: PathBuf::from("/nonexistent/run/saturn-selfhost"),
        image_dir: PathBuf::from("/home/u/.cache/saturn-selfhost/rootfs"),
        image: "ghcr.io/zer0dot/saturn-tenant:latest".into(),
        cpus: 4,
        mem_mib: 4096,
        mounts: vec![],
        rust_log: None,
        external_base_url: None,
        cap: None,
        tool_rounds: None,
        max_concurrent: None,
        data_size_gib: None,
        codex_oauth: true,
    }
}

fn cfg_with_mounts(mounts: Vec<Mount>) -> Config {
    Config {
        mounts,
        ..test_cfg()
    }
}

fn fixed_secrets() -> Secrets {
    Secrets {
        session_secret: "aa".repeat(32),
        credentials_key: "bb".repeat(32),
        operator_token: "cc".repeat(32),
    }
}
