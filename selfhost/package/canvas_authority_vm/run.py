#!/usr/bin/env python3
"""Build and boot one private, exact-source canvas-authority candidate."""

import argparse
import fcntl
import json
import os
import platform
import shutil
import signal
import socket
import ssl
import stat
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path

from protocol import atomic_json, checked_browser_receipt, checked_image, fingerprint, literal_sha

REPO = Path(__file__).resolve().parents[3]
FIXTURE = REPO / "scripts/selfhost-canvas-authority-smoke.cjs"
REQUIRED_CHECKS = (
    "launcher_default", "default_protected", "create_and_switch", "child_scoped_grant",
    "child_protected", "github_unconfigured_domain_gate", "reload_new_tab_direct",
    "second_canvas_isolation", "invite_member_only", "default_retained",
)
GIB = 1024 ** 3
CAPACITY_FLOOR = 40 * GIB
UNUSED_SDKS = tuple(Path(path) for path in (
    "/usr/share/dotnet", "/usr/local/lib/android", "/opt/ghc",
    "/opt/hostedtoolcache/CodeQL", "/usr/share/swift", "/usr/lib/jvm",
    "/opt/hostedtoolcache/go", "/opt/hostedtoolcache/Python",
    "/opt/hostedtoolcache/PyPy", "/opt/hostedtoolcache/Ruby",
))


class Failed(Exception):
    pass


def capacity_output(args):
    # Walking the preloaded SDKs can take over a minute on a cold runner.
    command = "sdk_du" if "/usr/bin/du" in args else {"docker": "docker_info", "findmnt": "findmnt"}.get(args[0], "unknown")
    try:
        return subprocess.check_output(
            args, stderr=subprocess.DEVNULL, timeout=180 if command == "sdk_du" else 60,
        ).decode().strip()
    except subprocess.TimeoutExpired:
        raise Failed(f"capacity_{command}_timeout") from None
    except subprocess.CalledProcessError:
        raise Failed(f"capacity_{command}_failed") from None
    except (OSError, UnicodeError):
        raise Failed(f"capacity_{command}_unavailable") from None


def hosted_capacity_host():
    os_release = platform.freedesktop_os_release()
    if (os.environ.get("GITHUB_ACTIONS") != "true"
            or os.environ.get("RUNNER_ENVIRONMENT") != "github-hosted"
            or os.environ.get("ImageOS") != "ubuntu24"
            or platform.machine() != "x86_64"
            or os_release.get("ID") != "ubuntu" or os_release.get("VERSION_ID") != "24.04"):
        raise Failed("capacity_unsupported_host")


def require_unmounted_sdks(mountinfo):
    targets = set()
    for line in mountinfo.splitlines():
        fields = line.split()
        if len(fields) < 10 or "-" not in fields[6:]:
            raise Failed("capacity_invalid_mountinfo")
        target = fields[4]
        for encoded, decoded in ((r"\040", " "), (r"\011", "\t"),
                                 (r"\012", "\n"), (r"\134", "\\")):
            target = target.replace(encoded, decoded)
        path = Path(target)
        if not path.is_absolute() or ".." in path.parts:
            raise Failed("capacity_invalid_mountinfo")
        targets.add(path)
    if Path("/") not in targets:
        raise Failed("capacity_invalid_mountinfo")
    for sdk in UNUSED_SDKS:
        if any(target != Path("/") and (target == sdk or sdk in target.parents or target in sdk.parents)
               for target in targets):
            raise Failed("capacity_sdk_mount")


def capacity_snapshot(parent):
    hosted_capacity_host()
    require_unmounted_sdks(Path("/proc/self/mountinfo").read_text())
    docker_root = Path(capacity_output(["docker", "info", "--format", "{{.DockerRootDir}}"]))
    if docker_root != Path("/var/lib/docker") or docker_root.resolve() != docker_root:
        raise Failed("capacity_unknown_docker_root")
    paths = {"root": Path("/"), "runner_temp": parent, "docker": docker_root}
    filesystems = {}
    root_device = Path("/").stat().st_dev
    for name, path in paths.items():
        mount = json.loads(capacity_output([
            "findmnt", "--json", "--target", str(path), "--output", "FSTYPE,TARGET",
        ]))["filesystems"]
        device = path.stat().st_dev
        if (len(mount) != 1 or mount[0] != {"fstype": "ext4", "target": "/"}
                or device != root_device):
            raise Failed("capacity_unknown_filesystem_layout")
        usage = os.statvfs(path)
        filesystems[name] = {"path": str(path), "device": device, "fstype": "ext4", "mount": "/",
                             "available_bytes": usage.f_bavail * usage.f_frsize}
    allocated = {}
    for path in UNUSED_SDKS:
        if path.resolve() != path or (path.exists() and path.stat().st_dev != root_device):
            raise Failed("capacity_unsafe_sdk_path")
        size = capacity_output([
            "/usr/bin/sudo", "--non-interactive", "/usr/bin/du", "--summarize",
            "--one-file-system", "--block-size=1", "--", str(path),
        ]).split()[0] if path.exists() else "0"
        if not size.isdigit():
            raise Failed("capacity_invalid_allocated_bytes")
        allocated[str(path)] = int(size)
    return {"filesystems": filesystems, "sdk_allocated_bytes": allocated}


def checked_capacity_snapshot(snapshot, parent):
    if set(snapshot) != {"filesystems", "sdk_allocated_bytes"}:
        raise Failed("capacity_invalid_snapshot")
    filesystems = snapshot["filesystems"]
    paths = {"root": "/", "runner_temp": str(parent), "docker": "/var/lib/docker"}
    if set(filesystems) != set(paths) or set(snapshot["sdk_allocated_bytes"]) != set(map(str, UNUSED_SDKS)):
        raise Failed("capacity_invalid_snapshot")
    for name, fs in filesystems.items():
        if (set(fs) != {"path", "device", "fstype", "mount", "available_bytes"}
                or fs["path"] != paths[name] or fs["fstype"] != "ext4" or fs["mount"] != "/"
                or type(fs["device"]) is not int or fs["device"] < 0
                or type(fs["available_bytes"]) is not int or fs["available_bytes"] < 0):
            raise Failed("capacity_invalid_snapshot")
    if any(type(size) is not int or size < 0 for size in snapshot["sdk_allocated_bytes"].values()):
        raise Failed("capacity_invalid_snapshot")
    return snapshot


def check_capacity_snapshots(snapshots):
    if set(snapshots) != {"before_cleanup", "after_cleanup", "after_tools"}:
        raise Failed("capacity_not_admitted")
    before = snapshots["before_cleanup"]["filesystems"]
    for snapshot in snapshots.values():
        filesystems = snapshot["filesystems"]
        if set(filesystems) != {"root", "runner_temp", "docker"}:
            raise Failed("capacity_unknown_filesystem_layout")
        for name, fs in filesystems.items():
            if any(fs[key] != before[name][key] for key in ("path", "device", "fstype", "mount")):
                raise Failed("capacity_filesystem_changed")
    if any(fs["available_bytes"] < CAPACITY_FLOOR
           for fs in snapshots["after_tools"]["filesystems"].values()):
        raise Failed("capacity_below_floor")


def require_capacity(parent, identity):
    receipt = json.loads((parent / "canvas-authority-capacity.json").read_text())
    if (receipt.get("status") != "admitted"
            or any(receipt.get(key) != value for key, value in identity.items())
            or receipt.get("floor_bytes") != CAPACITY_FLOOR):
        raise Failed("capacity_not_admitted")
    check_capacity_snapshots(receipt.get("snapshots", {}))


def capacity_step(parent, stage, identity):
    path = parent / "canvas-authority-capacity.json"
    receipt = {"schema": 1, **identity, "status": "failed", "phase": "before_cleanup",
               "floor_bytes": CAPACITY_FLOOR, "snapshots": {}}
    try:
        if stage == "prepare":
            if path.exists():
                raise Failed("capacity_prepare_already_recorded")
            atomic_json(path, receipt)
            receipt["snapshots"]["before_cleanup"] = capacity_snapshot(parent)
            atomic_json(path, receipt)
            # Only verified unused SDKs on this disposable hosted runner are removed.
            subprocess.run(["/usr/bin/sudo", "--non-interactive", "/usr/bin/rm", "-rf",
                            "--one-file-system", "--preserve-root=all", "--",
                            *map(str, UNUSED_SDKS)], check=True, timeout=480,
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            receipt["phase"] = "after_cleanup"
            receipt["snapshots"]["after_cleanup"] = capacity_snapshot(parent)
            receipt["status"] = "prepared"
        else:
            receipt["phase"] = "after_tools"
            prepared = json.loads(path.read_text())
            if (set(prepared) != {"schema", *identity, "status", "phase", "floor_bytes", "snapshots"}
                    or prepared.get("schema") != 1 or prepared.get("status") != "prepared"
                    or prepared.get("phase") != "after_cleanup"
                    or prepared.get("floor_bytes") != CAPACITY_FLOOR
                    or any(prepared.get(key) != value for key, value in identity.items())
                    or set(prepared.get("snapshots", {})) != {"before_cleanup", "after_cleanup"}):
                raise Failed("capacity_prepare_required")
            # Carry only measured fields; never echo incoming JSON into failure evidence.
            snapshots = {stage_name: checked_capacity_snapshot(measured, parent)
                         for stage_name, measured in prepared["snapshots"].items()}
            receipt["snapshots"] = snapshots
            atomic_json(path, receipt)
            snapshot = capacity_snapshot(parent)
            receipt["snapshots"]["after_tools"] = snapshot
            check_capacity_snapshots(receipt["snapshots"])
            receipt["status"] = "admitted"
    except Exception as error:
        receipt["status"] = "failed"
        receipt["failure"] = str(error) if isinstance(error, Failed) else "capacity_measurement_failed"
    atomic_json(path, receipt)
    print(json.dumps(receipt, sort_keys=True))
    return 0 if receipt["status"] in {"prepared", "admitted"} else 1


def command(args, root, *, env=None, cwd=REPO, timeout=60):
    with (root / "commands.log").open("ab") as log:
        process = subprocess.Popen(args, cwd=cwd, env=env, stdout=log,
                                   stderr=subprocess.STDOUT, start_new_session=True)
        try:
            code = process.wait(timeout=timeout)
        except BaseException:
            os.killpg(process.pid, signal.SIGKILL)
            process.wait()
            raise
    if code:
        raise Failed("command_failed")


def output(args, root, **kwargs):
    destination = root / "output"
    with destination.open("wb") as stream:
        result = subprocess.run(args, cwd=REPO, stdout=stream, stderr=subprocess.DEVNULL,
                                timeout=kwargs.pop("timeout", 60), **kwargs)
    if result.returncode:
        raise Failed("command_failed")
    return destination.read_bytes()


def port():
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        return listener.getsockname()[1]


def wait_for(predicate, timeout):
    deadline = time.monotonic() + timeout
    while True:
        if predicate():
            return
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise Failed("condition_timeout")
        threading.Event().wait(min(0.2, remaining))


def launcher_env(root, state):
    env = {"PATH": str(root / "bin") + ":" + os.defpath, "LANG": "C.UTF-8",
           "HOME": str(root / "home"), "TMPDIR": str(root / "tmp"),
           "XDG_CONFIG_HOME": str(root / "config"), "XDG_CACHE_HOME": str(root / "cache"),
           "XDG_RUNTIME_DIR": str(root / "run"), "DOCKER_CONFIG": str(root / "docker"),
           "SATURN_HOME": str(root / "data"), "SATURN_BIND": "127.0.0.1", "SATURN_MODE": "vm",
           "SATURN_PORT": str(state["app_port"]), "SATURN_IMAGE": state["image"],
           "SATURN_CPUS": "2", "SATURN_MEM_MIB": "3072", "SATURN_DATA_SIZE_GIB": "8",
           "SATURN_CLAUDE_OAUTH": "0", "SATURN_CODEX_OAUTH": "0",
           "SSL_CERT_FILE": str(root / "tls/ca.crt"), "DISPLAY": ":99",
           "CANVAS_BASE_URL": f'http://localhost:{state["app_port"]}',
           "CANVAS_INITIAL_URL_FILE": str(root / "initial-url")}
    return env


def preflight(root, sha):
    if platform.system() != "Linux" or platform.machine() != "x86_64" or os.getuid() == 0:
        raise Failed("unsupported_host")
    kvm = Path("/dev/kvm")
    if not kvm.exists() or not stat.S_ISCHR(kvm.stat().st_mode) or not os.access(kvm, os.R_OK | os.W_OK):
        raise Failed("kvm_unavailable")
    # Probe nested virtualization now, before either expensive build.
    with kvm.open("r+b", buffering=0) as stream:
        if fcntl.ioctl(stream.fileno(), 0xAE00, 0) != 12:  # KVM_GET_API_VERSION
            raise Failed("kvm_api_unsupported")
        vm_fd = fcntl.ioctl(stream.fileno(), 0xAE01, 0)  # KVM_CREATE_VM
        os.close(vm_fd)
    # Rootfs/cache plus an 8 GiB data disk and two build closures need headroom.
    if shutil.disk_usage(root).free < 32 * GIB:
        raise Failed("insufficient_disk")
    available = next(int(line.split()[1]) * 1024 for line in
                     Path("/proc/meminfo").read_text().splitlines() if line.startswith("MemAvailable:"))
    if available < 4 * GIB:
        raise Failed("insufficient_memory")
    for tool in ("docker", "skopeo", "openssl", "node", "unshare", "curl"):
        if not shutil.which(tool):
            raise Failed("missing_tool")
    if output(["git", "rev-parse", "HEAD"], root).decode().strip() != sha:
        raise Failed("source_mismatch")
    if output(["git", "status", "--porcelain"], root).strip():
        raise Failed("dirty_source")
    if not FIXTURE.is_file() or not REQUIRED_CHECKS:
        raise Failed("missing_browser_contract")
    command(["docker", "info"], root)
    command(["docker", "buildx", "version"], root)
    command(["unshare", "-Ur", "true"], root)


def prepare_skopeo_certs(root):
    # containers/image treats *.key as client identities requiring paired *.cert.
    # Only the CA belongs in the client's trust directory, never server/CA keys.
    certs = root / "skopeo-certs"
    certs.mkdir(mode=0o700)
    shutil.copyfile(root / "tls/ca.crt", certs / "ca.crt")
    return certs


def tls_registry(root, binary, state):
    tls = root / "tls"
    tls.mkdir(mode=0o700)
    command(["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
             "-subj", "/CN=Disposable canvas registry CA", "-addext", "basicConstraints=critical,CA:TRUE",
             "-keyout", str(tls / "ca.key"), "-out", str(tls / "ca.crt")], root)
    command(["openssl", "req", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=127.0.0.1",
             "-keyout", str(tls / "server.key"), "-out", str(tls / "server.csr")], root)
    (tls / "extensions").write_text("subjectAltName=IP:127.0.0.1\nextendedKeyUsage=serverAuth\n")
    command(["openssl", "x509", "-req", "-in", str(tls / "server.csr"), "-CA", str(tls / "ca.crt"),
             "-CAkey", str(tls / "ca.key"), "-CAcreateserial", "-days", "1",
             "-extfile", str(tls / "extensions"), "-out", str(tls / "server.crt")], root)
    prepare_skopeo_certs(root)
    registry_port = port()
    state["registry_port"] = registry_port
    config = root / "registry.yml"
    config.write_text(f"version: 0.1\nstorage:\n  filesystem:\n    rootdirectory: {root}/registry\n"
                      f"http:\n  addr: 127.0.0.1:{registry_port}\n  tls:\n"
                      f"    certificate: {tls}/server.crt\n    key: {tls}/server.key\n")
    with (root / "registry.log").open("wb") as log:
        process = subprocess.Popen([str(binary), "serve", str(config)], stdout=log,
                                   stderr=subprocess.STDOUT, start_new_session=True)
    state["registry_pid"] = process.pid
    atomic_json(root / "state.json", state)
    context = ssl.create_default_context(cafile=str(tls / "ca.crt"))
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}),
                                        urllib.request.HTTPSHandler(context=context))

    def ready():
        if process.poll() is not None:
            raise Failed("registry_stopped")
        try:
            with opener.open(f"https://127.0.0.1:{registry_port}/v2/", timeout=2) as response:
                return response.status == 200
        except urllib.error.URLError as error:
            if isinstance(error.reason, ssl.SSLError):
                raise Failed("registry_tls_failed") from None
            return False
    wait_for(ready, 20)


def build_image(root, state):
    builder = state["builder"]
    command(["docker", "buildx", "create", "--name", builder, "--driver", "docker-container"], root)
    archive = root / "guest.oci.tar"
    command(["docker", "buildx", "build", "--builder", builder, "--platform", "linux/amd64",
             "--target", "tenant", "--provenance=false", "--build-arg", "SATURN_CARGO_FLAGS=--no-default-features",
             "--build-arg", "DX_FLAGS=--no-default-features --features web,ui-production",
             "--label", "org.opencontainers.image.revision=" + state["sha"],
             "--label", "org.opencontainers.image.version=candidate-" + state["sha"],
             "--output", f"type=oci,dest={archive},compression=gzip,force-compression=true", "."], root, timeout=2700)
    target = f'127.0.0.1:{state["registry_port"]}/canvas:checked'
    command(["skopeo", "copy", "--override-arch", "amd64", "--dest-cert-dir", str(root / "skopeo-certs"),
             "oci-archive:" + str(archive), "docker://" + target], root, timeout=300)
    raw = output(["skopeo", "inspect", "--cert-dir", str(root / "skopeo-certs"), "--raw", "docker://" + target], root)
    config = output(["skopeo", "inspect", "--cert-dir", str(root / "skopeo-certs"), "--config", "--raw", "docker://" + target], root)
    image = checked_image(raw, config, state["sha"])
    state["image"] = target.rsplit(":", 1)[0] + "@" + image["manifest_digest"]
    atomic_json(root / "state.json", state)
    return {"oci_archive": fingerprint(archive), "image": image}


def build_launcher(root, state):
    for directory in ("launcher-build", "launcher-dist"):
        (root / directory).mkdir()
    command(["docker", "run", "--rm", "--name", state["container"],
             "-v", f"{REPO}:/src:ro", "-v", f"{root}/launcher-build:/build",
             "-v", f"{root}/launcher-dist:/dist", "-w", "/src",
             "-e", "OUT_DIR=/dist", "-e", "BUILD_DIR=/build", "-e", "CARGO_TARGET_DIR=/build/target",
             "-e", "CARGO_BUILD_JOBS=2", "-e", "CARGO_INCREMENTAL=0",
             "-e", "SATURN_RELEASE_VERSION=candidate-" + state["sha"],
             "ubuntu:22.04", "bash", "-ceu",
             'export DEBIAN_FRONTEND=noninteractive; apt-get update -q; '
             'apt-get install -qy --no-install-recommends build-essential curl ca-certificates git '
             'pkg-config libclang-dev libcap-ng-dev patchelf e2fsprogs file desktop-file-utils '
             'libwebkit2gtk-4.1-dev bubblewrap xdg-dbus-proxy; '
             'source selfhost/package/versions.env; '
             'curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain "$RUST_TOOLCHAIN"; '
             '. "$HOME/.cargo/env"; selfhost/package/build-appdir.sh'], root, timeout=2700)
    archive = root / "launcher-dist/saturn-x86_64.tar.gz"
    command(["tar", "-xzf", str(archive), "-C", str(root)], root)
    binary = root / "saturn/usr/bin/saturn-selfhost"
    return {"launcher_archive": fingerprint(archive), "launcher_binary": fingerprint(binary)}


def run_browser(root, state, node_path, receipt):
    env = launcher_env(root, state)
    binary = root / "bin/xdg-open"
    binary.write_text(f'#!/bin/sh\nexec /usr/bin/python3 "{Path(__file__).with_name("protocol.py")}" "$@"\n')
    binary.chmod(0o700)
    state["boot_attempted"] = True
    atomic_json(root / "state.json", state)
    command([str(root / "saturn/AppRun"), "up", "--browser", "--no-codex-oauth", "--no-claude-oauth"],
            root, env=env, timeout=600)
    wait_for(lambda: (root / "initial-url").is_file(), 60)
    browser_env = {"PATH": os.defpath, "HOME": str(root / "home"), "LANG": "C.UTF-8",
                   "TMPDIR": str(root / "tmp"), "NODE_PATH": node_path,
                   "PLAYWRIGHT_BROWSERS_PATH": os.environ["PLAYWRIGHT_BROWSERS_PATH"]}
    command([shutil.which("node"), str(FIXTURE), "--base-url", env["CANVAS_BASE_URL"],
             "--initial-url-file", str(root / "initial-url"), "--receipt", str(root / "browser.json")],
            root, env=browser_env, timeout=300)
    raw = json.loads((root / "browser.json").read_text())
    checks = checked_browser_receipt(raw, REQUIRED_CHECKS)
    bundled = list((root / "cache").glob("**/rootfs/app/static/web/public/**/*.wasm"))
    if len(bundled) != 1 or fingerprint(bundled[0])["sha256"] != raw["served_wasm_sha256"]:
        raise Failed("served_wasm_mismatch")
    receipt["artifacts"]["served_wasm_sha256"] = raw["served_wasm_sha256"]
    receipt["chromium"] = raw["chromium"]
    return checks


def remove_owned_docker(root, state):
    # A failed inspect alone cannot distinguish absence from a dead daemon.
    command(["docker", "info"], root, timeout=30)
    resources = (
        (["docker", "container", "ls", "--all", "--format", "{{.Names}}"],
         ["docker", "rm", "-f", state["container"]], state["container"]),
        (["docker", "buildx", "ls", "--format", "{{.Name}}"],
         ["docker", "buildx", "rm", "-f", state["builder"]], state["builder"]),
    )
    for listing, removal, name in resources:
        if name not in output(listing, root, timeout=30).decode().splitlines():
            continue  # Successful listing confirms absence, including retries.
        command(removal, root, timeout=30)
        if name in output(listing, root, timeout=30).decode().splitlines():
            raise Failed("docker_cleanup_incomplete")


def cleanup(root):
    state_file = root / "state.json"
    if not state_file.exists():
        return True
    state = json.loads(state_file.read_text())
    if state["uid"] != os.getuid() or root.name != state["root_name"]:
        raise Failed("cleanup_owner_mismatch")
    ok = True
    if state.get("boot_attempted"):
        try:
            command([str(root / "saturn/AppRun"), "down"], root,
                    env=launcher_env(root, state), timeout=60)
        except Exception:
            ok = False
    pid = state.get("registry_pid")
    if pid:
        try:
            cmdline = Path(f"/proc/{pid}/cmdline").read_bytes().split(b"\0")
            if str(root / "registry.yml").encode() in cmdline:
                os.killpg(pid, signal.SIGTERM)
            elif Path(f"/proc/{pid}").exists():
                ok = False
        except ProcessLookupError:
            pass
        except FileNotFoundError:
            pass
    try:
        remove_owned_docker(root, state)
    except Exception:
        ok = False
    # Keep control files for the always-run cleanup retry if shutdown failed.
    if not ok:
        return False
    try:
        if (root / "launcher-build").exists():
            command(["docker", "run", "--rm", "--name", state["container"],
                     "-v", f"{root}:/owned", "ubuntu:22.04",
                     "chown", "-R", f"{os.getuid()}:{os.getgid()}", "/owned/launcher-build", "/owned/launcher-dist"],
                    root, timeout=60)
        shutil.rmtree(root)
    except Exception:
        ok = False
    return ok


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--expected-sha")
    parser.add_argument("--workflow-sha")
    parser.add_argument("--registry-binary", type=Path)
    parser.add_argument("--node-path")
    parser.add_argument("--cleanup", action="store_true")
    parser.add_argument("--capacity-stage", choices=("prepare", "admit"))
    args = parser.parse_args()
    run_id, attempt = os.environ["GITHUB_RUN_ID"], os.environ["GITHUB_RUN_ATTEMPT"]
    if not run_id.isdigit() or not attempt.isdigit():
        raise ValueError("invalid workflow identity")
    parent = Path(os.environ["RUNNER_TEMP"]).resolve()
    root = parent / f"canvas-authority-{run_id}-{attempt}"
    if args.cleanup:
        return 0 if cleanup(root) else 1
    sha, workflow_sha = literal_sha(args.expected_sha), literal_sha(args.workflow_sha)
    identity = {"candidate_sha": sha, "workflow_sha": workflow_sha,
                "run_id": run_id, "attempt": int(attempt)}
    if args.capacity_stage:
        return capacity_step(parent, args.capacity_stage, identity)
    receipt_path = parent / "canvas-authority-receipt.json"
    receipt = {"schema": 1, "status": "failed", "candidate_sha": sha, "workflow_sha": workflow_sha,
               "run_id": run_id, "attempt": int(attempt), "platform": "linux/amd64", "phase": "preflight",
               "checks": {}, "artifacts": {}, "cleanup": False}
    atomic_json(receipt_path, receipt)
    root.mkdir(mode=0o700)
    state = {"uid": os.getuid(), "root_name": root.name, "sha": sha,
             "builder": f"canvas-authority-{run_id}-{attempt}",
             "container": f"canvas-authority-launcher-{run_id}-{attempt}", "app_port": port()}
    atomic_json(root / "state.json", state)
    for directory in ("bin", "home", "tmp", "config", "cache", "run", "docker", "data"):
        (root / directory).mkdir(mode=0o700)
    passed = False

    def interrupted(_signum, _frame):
        raise Failed("interrupted")
    signal.signal(signal.SIGTERM, interrupted)
    signal.signal(signal.SIGINT, interrupted)
    try:
        phases = (
            ("capacity_admission", lambda: require_capacity(parent, identity)),
            ("preflight", lambda: preflight(root, sha)),
            ("tls_registry", lambda: tls_registry(root, args.registry_binary.resolve(strict=True), state)),
            ("guest_build", lambda: receipt["artifacts"].update(build_image(root, state))),
            ("launcher_build", lambda: receipt["artifacts"].update(build_launcher(root, state))),
            ("browser", lambda: receipt["checks"].update(run_browser(root, state, args.node_path, receipt))),
        )
        for name, action in phases:
            receipt["phase"] = name
            atomic_json(receipt_path, receipt)
            action()
        receipt["artifacts"]["fixture"] = fingerprint(FIXTURE)
        passed = True
    except Exception as error:
        receipt["failure"] = str(error) if isinstance(error, Failed) else "internal_error"
    finally:
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        signal.signal(signal.SIGINT, signal.SIG_IGN)
        receipt["cleanup"] = cleanup(root)
        receipt["status"] = "passed" if passed and receipt["cleanup"] else "failed"
        atomic_json(receipt_path, receipt)
    print(f'canvas-authority: {receipt["status"]} ({receipt["phase"]})')
    return 0 if receipt["status"] == "passed" else 1


if __name__ == "__main__":
    sys.exit(main())
