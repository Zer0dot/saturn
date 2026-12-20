#!/usr/bin/env python3
"""Runner capacity admission and disposable launcher helpers for packaged VM checks."""

import argparse
import json
import os
import platform
import shutil
import signal
import socket
import ssl
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path

from protocol import atomic_json, literal_sha

REPO = Path(__file__).resolve().parents[3]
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
    return {"PATH": str(root / "bin") + ":" + os.defpath, "LANG": "C.UTF-8",
            "HOME": str(root / "home"), "TMPDIR": str(root / "tmp"),
            "XDG_CONFIG_HOME": str(root / "config"), "XDG_CACHE_HOME": str(root / "cache"),
            "XDG_RUNTIME_DIR": str(root / "run"), "DOCKER_CONFIG": str(root / "docker"),
            "SATURN_HOME": str(root / "data"), "SATURN_BIND": "127.0.0.1", "SATURN_MODE": "vm",
            "SATURN_PORT": str(state["app_port"]), "SATURN_IMAGE": state["image"],
            "SATURN_CPUS": "2", "SATURN_MEM_MIB": "3072", "SATURN_DATA_SIZE_GIB": "8",
            "SATURN_CODEX_OAUTH": "0", "SSL_CERT_FILE": str(root / "tls/ca.crt")}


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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--expected-sha")
    parser.add_argument("--workflow-sha")
    parser.add_argument("--capacity-stage", choices=("prepare", "admit"), required=True)
    args = parser.parse_args()
    run_id, attempt = os.environ["GITHUB_RUN_ID"], os.environ["GITHUB_RUN_ATTEMPT"]
    if not run_id.isdigit() or not attempt.isdigit():
        raise ValueError("invalid workflow identity")
    parent = Path(os.environ["RUNNER_TEMP"]).resolve()
    identity = {"candidate_sha": literal_sha(args.expected_sha),
                "workflow_sha": literal_sha(args.workflow_sha),
                "run_id": run_id, "attempt": int(attempt)}
    return capacity_step(parent, args.capacity_stage, identity)


if __name__ == "__main__":
    sys.exit(main())
