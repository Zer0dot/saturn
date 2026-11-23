#!/usr/bin/env python3
"""Exercise packaged Linux canvas recovery using only disposable local state."""
import argparse
import fcntl
import json
import os
from pathlib import Path
import re
import select
import signal
import subprocess
import sys
import tempfile
import uuid

HERE = Path(__file__).resolve().parent
sys.path[:0] = [str(HERE / "canvas_authority_vm"), str(HERE / "sqlite_temp")]
from run import launcher_env, output, port, tls_registry, wait_for
from protocol import checked_image, literal_sha
from stack_client import Client, operator_token

LEGACY = "ghcr.io/zer0dot/saturn-tenant@sha256:1e875a1968549ebe0b458f1c028f07eaf5dac814d790ee64c29c4d4c7127d122"
API = "/api/v1"
SETTING = API + "/settings/dispatcher-cap"


def request(client, method, path, status, body=None):
    actual, _, payload = client.request(method, path, body)
    assert actual == status, f"{method} {path}: expected {status}, got {actual}"
    return json.loads(payload) if payload else None


def hard_stop(run_dir):
    pid, start, *_ = (run_dir / "vm.pid").read_text().split()
    with os.fdopen(os.pidfd_open(int(pid)), "rb") as handle:
        stat = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
        assert stat[19] == start and start != "0", "VM pidfile identity changed"
        signal.pidfd_send_signal(handle.fileno(), signal.SIGKILL)
        poll = select.poll()
        poll.register(handle, select.POLLIN)
        assert poll.poll(15000), "VM did not exit"


def vm_check(root, state, args):
    base = launcher_env(root, state)
    base.pop("DISPLAY")
    base["SATURN_NO_OPEN"] = "1"
    old = dict(base, SATURN_IMAGE=LEGACY, XDG_CACHE_HOME=str(root / "legacy-cache"))
    old.pop("SSL_CERT_FILE")
    origin = f'http://127.0.0.1:{state["app_port"]}'
    status = root / "run/saturn-selfhost"
    actor = Client(origin)
    old_disk = root / "data/data.img"
    new_disk = root / "data/data-locked.img"

    def cli(launcher, env, *command, expect=True):
        print(launcher.parent.parent.name, command[0], flush=True)
        proc = subprocess.run([launcher, *command, "--no-open", "--no-codex-oauth", "--no-claude-oauth"],
                              cwd=root, env=env, text=True, stdout=subprocess.PIPE,
                              stderr=subprocess.STDOUT, timeout=600)
        if (proc.returncode == 0) != expect:
            raise RuntimeError(f"launcher {command[0]} returned {proc.returncode}: {proc.stdout[-3500:]}")
        return proc.stdout

    def child(canvas_id):
        scoped = Client(origin, canvas=True)
        scoped.cookies = dict(actor.cookies)
        scoped.cookie_attributes = dict(actor.cookie_attributes)
        request(scoped, "POST", API + "/operator/canvas-session", 204, {"canvas_id": canvas_id})
        cookie = "saturn_canvas_operator"
        assert scoped.cookie_attributes.get(cookie, {}).get("path") == f"/c/{canvas_id}{API}"
        scoped.cookies.pop("saturn_operator")
        return scoped

    def upload(scoped, canvas_id):
        payload = f"durable child bytes {uuid.uuid4().hex}".encode()
        boundary = 'saturn-recovery-fixture'
        part = (f'--{boundary}\r\nContent-Disposition: form-data; name="file"; filename="witness.txt"\r\n'
                'Content-Type: text/plain\r\n\r\n').encode()
        status, _, body = scoped.request_bytes("POST", f"/c/{canvas_id}{API}/files",
                                               part + payload + f"\r\n--{boundary}--\r\n".encode(),
                                               extra_headers={"Content-Type": f"multipart/form-data; boundary={boundary}"})
        assert status == 201, f"child upload returned {status}"
        name = Path(json.loads(body)["path"]).name
        assert re.fullmatch(r"[0-9a-f]{16,64}\.txt", name), "unexpected upload name"
        return name, payload

    def persisted(canvas_id, name, payload):
        # A live GET can be served from guest RAM; wait for the read-only raw-disk
        # witness before killing the VMM. debugfs never receives -w.
        result = subprocess.run(["/usr/sbin/debugfs", "-R", f"cat /canvases/{canvas_id}/uploads/{name}", old_disk],
                                stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=10)
        return result.returncode == 0 and result.stdout == payload

    def connected(canvas_id):
        response, _, _ = actor.request("GET", f"/c/{canvas_id}/health")
        return response == 200

    def verify(expected):
        registry = request(actor, "GET", API + "/canvases", 200)
        assert {canvas["id"] for canvas in registry} == {"default", *expected}, "canvas IDs changed"
        for canvas_id, (value, name, payload) in expected.items():
            wait_for(lambda: connected(canvas_id), 300)
            api = f"/c/{canvas_id}{SETTING}"
            scoped = child(canvas_id)
            assert request(scoped, "GET", api, 200)["value"] == value, "child SQLite data changed"
            status, _, content = scoped.request("GET", f"/c/{canvas_id}{API}/files/{name}")
            assert (status, content) == (200, payload), "child file bytes changed"

    try:
        cli(args.legacy, old, "up")
        request(actor, "POST", API + "/login", 200, {"display_name": "Recovery fixture"})
        request(actor, "POST", API + "/operator/session", 204, {"token": operator_token(root)})
        expected = {}
        for name, value in [("First child", 19), ("Second child", 31)]:
            canvas = request(actor, "POST", API + "/canvases", 201, {"name": name})
            canvas_id = canvas["id"]
            assert re.fullmatch(r"[a-zA-Z0-9_-]{1,64}", canvas_id)
            wait_for(lambda: connected(canvas_id), 300)
            scoped = child(canvas_id)
            request(scoped, "POST", f"/c/{canvas_id}{SETTING}", 204, {"value": value})
            name, payload = upload(scoped, canvas_id)
            expected[canvas_id] = (value, name, payload)
        verify(expected)
        for canvas_id, (_, name, payload) in expected.items():
            wait_for(lambda: persisted(canvas_id, name, payload), 120)
        refused = cli(args.launcher, base, "recover-canvas-data", expect=False)
        assert "legacy image cannot be leased" in refused, "live legacy writer was not refused by the lease"
        hard_stop(status)
        cli(args.legacy, old, "down")  # Clear only the old launcher's network backend.
        cli(args.legacy, old, "up")
        wait_for(lambda: (status / "vm.log").read_text(errors="replace").count(
            "previous canvas launch has no verified stop") >= 2, 120)
        assert all(not connected(canvas_id) for canvas_id in expected), "legacy fence not reproduced"
        cli(args.legacy, old, "down")

        cli(args.launcher, base, "recover-canvas-data")
        assert old_disk.stat().st_ino != new_disk.stat().st_ino, "recovery reused legacy inode"
        cli(args.launcher, base, "up")
        verify(expected)
        print("legacy recovery preserved both child IDs, SQLite settings and file bytes", flush=True)
        with new_disk.open("r+b") as image:
            try:
                fcntl.flock(image, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                pass
            else:
                raise AssertionError("VM did not retain its image lock after up exited")
        cli(args.launcher, base, "down")
        cli(args.launcher, base, "up")
        verify(expected)
        print("normal restart preserved both children", flush=True)
        hard_stop(status)
        def forward_closed():
            try:
                actor.request("GET", "/health")
            except ConnectionRefusedError:
                return True
            except OSError:
                pass
            return False
        wait_for(forward_closed, 20)
        cli(args.launcher, base, "up")
        verify(expected)
        print("abrupt whole-VM restart preserved both children", flush=True)
    finally:
        cli(args.launcher, base, "down")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--launcher", type=Path, required=True)
    parser.add_argument("--legacy", type=Path, required=True)
    parser.add_argument("--archive", type=Path, required=True)
    parser.add_argument("--registry", type=Path, required=True)
    parser.add_argument("--sha", required=True)
    args = parser.parse_args()
    sha = literal_sha(args.sha)
    assert subprocess.check_output([args.launcher, "--launcher-version"], text=True).strip() == f"saturn-selfhost candidate-{sha}"
    assert subprocess.check_output([args.legacy, "--launcher-version"], text=True).strip() == "saturn-selfhost 0.2.52"
    with tempfile.TemporaryDirectory(prefix="canvas-recovery-", dir=os.environ["RUNNER_TEMP"]) as work:
        root = Path(work)
        for name in ("bin", "home", "tmp", "config", "cache", "legacy-cache", "run", "docker", "data"):
            (root / name).mkdir(mode=0o700)
        state = {"app_port": port()}
        try:
            tls_registry(root, args.registry, state)
            reference = f'127.0.0.1:{state["registry_port"]}/canvas:checked'
            certs = str(root / "skopeo-certs")
            subprocess.run(["skopeo", "copy", "--override-arch", "amd64", "--dest-cert-dir", certs,
                            "oci-archive:" + str(args.archive), "docker://" + reference], check=True)
            inspect = ["skopeo", "inspect", "--cert-dir", certs, "--raw"]
            image = checked_image(output(inspect + ["docker://" + reference], root),
                                  output(inspect + ["--config", "docker://" + reference], root), sha)
            state["image"] = reference.rsplit(":", 1)[0] + "@" + image["manifest_digest"]
            print(f"candidate {sha} image {image['manifest_digest']}", flush=True)
            vm_check(root, state, args)
        finally:
            if state.get("registry_pid"):
                os.killpg(state["registry_pid"], signal.SIGTERM)
    print("packaged Linux canvas recovery: PASS", flush=True)


if __name__ == "__main__":
    main()
