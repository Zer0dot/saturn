//! Host-side network backend processes: spawning, connecting, and gvproxy's
//! port forwards.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{bail, Context, Result};

use crate::runtime::{GvproxySpec, PortMap};

/// Spawn a host-side net backend with stdout/stderr appended to `log` (or
/// discarded if it can't open) and record its pid for `down`.
pub(crate) fn spawn_logged(
    what: &str,
    bin: &Path,
    args: &[String],
    log: &Path,
    pid_file: &Path,
) -> Result<()> {
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .ok();
    let mut cmd = Command::new(bin);
    cmd.args(args);
    match log {
        Some(f) => {
            let err = f.try_clone().ok();
            cmd.stdout(Stdio::from(f));
            if let Some(err) = err {
                cmd.stderr(Stdio::from(err));
            }
        }
        None => {
            cmd.stdout(Stdio::null()).stderr(Stdio::null());
        }
    }
    let child = cmd
        .spawn()
        .with_context(|| format!("spawning {what} ({})", bin.display()))?;
    crate::proc::write(pid_file, child.id() as i32)
}

/// Free `sock` for a backend to bind, in a directory only this user can enter:
/// whoever listens there becomes the VM's network.
pub(crate) fn claim_socket(sock: &Path, run_dir: Option<&Path>) -> Result<()> {
    let dir = sock.parent().context("socket path has no directory")?;
    if Some(dir) == run_dir {
        crate::fsutil::ensure_private_dir(dir)?;
    } else {
        crate::fsutil::ensure_owner_dir(dir).with_context(|| {
            format!(
                "{} must be an owner-only directory: remove it, or set a shorter \
                 XDG_RUNTIME_DIR/TMPDIR",
                dir.display()
            )
        })?;
    }
    crate::fsutil::remove_if_exists(sock).with_context(|| format!("removing {}", sock.display()))
}

/// Connect to a socket the just-spawned backend binds, retrying for up to 5s.
pub(crate) fn connect_retry(sock: &Path, what: &str) -> Result<UnixStream> {
    for _ in 0..250 {
        if let Ok(s) = UnixStream::connect(sock) {
            return Ok(s);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    UnixStream::connect(sock).with_context(|| format!("connecting to {what} {}", sock.display()))
}

/// Spawn gvproxy and expose the host->guest forwards over its API. gvproxy
/// refuses to start over an existing vfkit socket; the config file written
/// here is what disables its guest->host loopback NAT. Only the launcher holds
/// the control API token.
pub(crate) fn spawn_gvproxy_and_expose(gvproxy: &GvproxySpec, port_maps: &[PortMap]) -> Result<()> {
    let run_dir = gvproxy.config_file.parent();
    claim_socket(&gvproxy.vfkit_sock, run_dir)?;
    claim_socket(&gvproxy.api_sock, run_dir)?;
    std::fs::write(&gvproxy.config_file, crate::netcfg::gvproxy_config_yaml())
        .with_context(|| format!("writing {}", gvproxy.config_file.display()))?;
    let token = crate::secrets::random_hex32()?;
    crate::fsutil::write_private_atomic(&gvproxy.token_file, token.as_bytes())?;

    let vfkit = path_str(&gvproxy.vfkit_sock)?;
    let api = path_str(&gvproxy.api_sock)?;
    let config = path_str(&gvproxy.config_file)?;
    let token_file = path_str(&gvproxy.token_file)?;
    let args = crate::netcfg::gvproxy_args(vfkit, api, config, token_file);

    let connected = spawn_logged(
        "gvproxy",
        &gvproxy.bin,
        &args,
        &gvproxy.log_file,
        &gvproxy.pid_file,
    )
    .and_then(|()| connect_retry(&gvproxy.api_sock, "gvproxy API"));
    // gvproxy reads the token before it binds the API socket.
    crate::fsutil::remove_if_exists(&gvproxy.token_file)?;
    let mut conn = connected?;

    // One mapping per request; `read_to_end` consumes the connection.
    for (i, map) in port_maps.iter().enumerate() {
        if i > 0 {
            conn = UnixStream::connect(&gvproxy.api_sock)
                .with_context(|| format!("reconnecting to gvproxy API for {}", map.host))?;
        }
        let request = crate::netcfg::gvproxy_expose_request(map);
        conn.set_read_timeout(Some(Duration::from_secs(5))).ok();
        conn.set_write_timeout(Some(Duration::from_secs(5))).ok();
        conn.write_all(request.as_bytes())
            .context("sending gvproxy expose request")?;
        let mut response = Vec::new();
        conn.read_to_end(&mut response)
            .context("reading gvproxy expose response")?;
        let head = String::from_utf8_lossy(&response);
        if !crate::netcfg::http_response_ok(&head) {
            bail!(
                "gvproxy refused the port forward {}->{}: {}",
                map.host,
                map.guest,
                head.lines().next().unwrap_or("(empty response)")
            );
        }
    }
    Ok(())
}

pub(crate) fn path_str(p: &Path) -> Result<&str> {
    p.to_str()
        .with_context(|| format!("path not UTF-8: {}", p.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    use std::path::PathBuf;

    /// Not `scratch()`: a deep TMPDIR overflows the socket path cap.
    fn short_scratch() -> PathBuf {
        let name = crate::fsutil::scratch();
        let dir = Path::new("/tmp").join(name.file_name().unwrap());
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    fn spec(bin: &str) -> GvproxySpec {
        let dir = short_scratch();
        GvproxySpec {
            bin: PathBuf::from(bin),
            vfkit_sock: dir.join("vfkit"),
            api_sock: dir.join("api"),
            config_file: dir.join("yaml"),
            token_file: dir.join("token"),
            pid_file: dir.join("pid"),
            log_file: dir.join("log"),
        }
    }

    #[test]
    fn each_boot_hands_gvproxy_a_fresh_private_token_and_deletes_it() {
        let gvproxy = spec(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/gvproxy_stub.py"
        ));
        let forwards = [8080, 1455].map(|port| PortMap {
            bind: Ipv4Addr::LOCALHOST,
            host: port,
            guest: port,
        });
        let tokens = [(); 2].map(|()| {
            let _ = std::fs::remove_file(&gvproxy.log_file);
            spawn_gvproxy_and_expose(&gvproxy, &forwards).unwrap();
            assert!(!gvproxy.token_file.exists());
            let log = std::fs::read_to_string(&gvproxy.log_file).unwrap();
            let (first, bodies) = log.split_once('\n').unwrap();
            let expected = forwards
                .each_ref()
                .map(crate::netcfg::gvproxy_expose_body)
                .join("\n");
            assert_eq!(bodies.trim_end(), expected);
            let token = first.strip_prefix("600 ").expect("owner-only token file");
            assert_eq!(hex::decode(token).unwrap().len(), 32);
            token.to_string()
        });
        assert_ne!(tokens[0], tokens[1]);
    }

    #[test]
    fn a_socket_is_claimed_only_in_a_directory_of_this_user_alone() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o777;
        let temp = short_scratch();
        let run = temp.join("run");
        let own = temp.join("own");
        claim_socket(&own.join("s"), Some(&run)).unwrap();
        assert_eq!(mode(&own), 0o700);
        let _stale = std::os::unix::net::UnixListener::bind(own.join("s")).unwrap();
        claim_socket(&own.join("s"), Some(&run)).unwrap();
        assert!(!own.join("s").exists());

        let loose = temp.join("loose");
        std::fs::create_dir(&loose).unwrap();
        std::fs::set_permissions(&loose, PermissionsExt::from_mode(0o755)).unwrap();
        let link = temp.join("link");
        symlink(&own, &link).unwrap();
        let foreign = PathBuf::from("/usr");
        for dir in [&loose, &link, &foreign] {
            let error = claim_socket(&dir.join("s"), Some(&run)).unwrap_err();
            let shown = error.to_string();
            assert!(shown.contains("owner-only"), "{shown}");
            assert!(shown.contains("remove it, or set a shorter"), "{shown}");
        }
        // The launcher's own run dir may predate this rule: tighten it.
        claim_socket(&loose.join("s"), Some(&loose)).unwrap();
        assert_eq!(mode(&loose), 0o700);

        let gvproxy = GvproxySpec {
            api_sock: link.join("api"),
            ..spec("/nonexistent/gvproxy")
        };
        let error = spawn_gvproxy_and_expose(&gvproxy, &[]).unwrap_err();
        assert!(error.to_string().contains("owner-only"), "{error}");
    }

    #[test]
    fn a_gvproxy_that_does_not_start_fails_the_boot_and_leaves_no_token() {
        for bin in ["/nonexistent/gvproxy", "false"] {
            let gvproxy = spec(bin);
            assert!(spawn_gvproxy_and_expose(&gvproxy, &[]).is_err(), "{bin}");
            assert!(!gvproxy.token_file.exists(), "{bin}");
        }
    }
}
