use super::*;
use crate::fsutil::scratch;

mod boot;
mod environment;
mod lifecycle;
mod network;

fn test_cfg() -> Config {
    Config {
        port: 9000,
        bind: Ipv4Addr::LOCALHOST,
        data_dir: PathBuf::from("/home/u/.saturn"),
        secrets_file: PathBuf::from("/home/u/.config/saturn-selfhost/secrets.env"),
        // Never a real path: precheck reads run_dir's pidfile, so a live
        // VM on this machine would flip is_running under the tests.
        run_dir: PathBuf::from("/nonexistent/run/saturn-selfhost"),
        uid: 1000,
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

fn fixed_spec(cfg: &Config, target_os: &str) -> VmSpec {
    build_vm_spec_for(cfg, &fixed_secrets(), Path::new("/rootfs"), target_os)
}

fn linux_spec(cfg: &Config) -> VmSpec {
    fixed_spec(cfg, "linux")
}

fn env_of(spec: &VmSpec) -> std::collections::HashMap<String, String> {
    spec.env.iter().cloned().collect()
}

/// The Linux guest init script for a spec with these shares.
fn init_script(mounts: Vec<Mount>) -> String {
    let spec = linux_spec(&Config {
        mounts,
        ..test_cfg()
    });
    spec.entrypoint.last().unwrap().clone()
}

fn workspace_mount(guest: &str, writable: bool) -> Mount {
    Mount {
        host: PathBuf::from("/home/u/project"),
        guest: PathBuf::from(guest),
        writable,
    }
}

fn fixed_secrets() -> Secrets {
    Secrets {
        session_secret: "aa".repeat(32),
        credentials_key: "bb".repeat(32),
        operator_token: "cc".repeat(32),
    }
}
