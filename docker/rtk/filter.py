#!/usr/bin/python3
"""Filter captured Bash stdout; record potential reduction, never execute Bash."""
import base64
import datetime
import fcntl
import json
import os
import pathlib
import re
import sqlite3
import stat
import subprocess
import sys
import time
import uuid

VERSION = "rtk 0.51.0"
MAX_STREAM = 10 * 1024 * 1024
MAX_DISK = 64 * 1024 * 1024
RETENTION = 7 * 86400
FILTERS = {"cargo-test", "find", "git-diff", "git-status"}
ENV = {"RTK_TELEMETRY_DISABLED": "1", "RTK_SUPPRESS_HOOK_WARNING": "1",
       "RTK_NO_TOML": "1", "RTK_TEE": "0", "RTK_RECALL": "0"}
ARTIFACT = re.compile(r"[0-9a-f]{32}\.(stdout|stderr|json)\Z")
COLUMNS = {"id", "timestamp", "original_cmd", "rtk_cmd", "input_tokens",
           "output_tokens", "saved_tokens", "savings_pct", "exec_time_ms", "project_path"}


def private_dir(parent, name):
    try:
        os.mkdir(name, 0o700, dir_fd=parent)
    except FileExistsError:
        pass
    fd = os.open(name, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=parent)
    os.fchmod(fd, 0o700)
    return fd


def prune(fd, incoming):
    if incoming > MAX_DISK:
        raise ValueError("capture exceeds output quota")

    captures = {}
    size = incoming
    for name in os.listdir(fd):
        if not ARTIFACT.fullmatch(name):
            continue
        info = os.stat(name, dir_fd=fd, follow_symlinks=False)
        if stat.S_ISREG(info.st_mode):
            capture = name.partition(".")[0]
            captures.setdefault(capture, []).append((info.st_mtime, name, info.st_size))
            size += info.st_size

    # A descriptor is only useful while both original streams remain.
    cutoff = time.time() - RETENTION
    for oldest, files in sorted((min(group)[0], group) for group in captures.values()):
        if oldest >= cutoff and size <= MAX_DISK:
            break
        for _, name, length in files:
            os.unlink(name, dir_fd=fd)
            size -= length


def save(fd, name, data):
    out = os.open(name, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW,
                  0o600, dir_fd=fd)
    with os.fdopen(out, "wb") as handle:
        handle.write(data)
        handle.flush()
        os.fsync(handle.fileno())


def run(executable, filter_name, workspace, request):
    if filter_name not in FILTERS or not pathlib.Path(executable).is_absolute():
        raise ValueError("unsupported filter configuration")
    stdout = base64.b64decode(request["stdout"], validate=True)
    stderr = base64.b64decode(request["stderr"], validate=True)
    if max(len(stdout), len(stderr)) > MAX_STREAM:
        raise ValueError("raw output exceeds artifact limit")
    stdout.decode("utf-8")
    environment = {**os.environ, **ENV}
    version = subprocess.run([executable, "--version"], capture_output=True,
                             check=True, env=environment)
    if version.stdout.decode().strip() != VERSION:
        raise ValueError("unsupported RTK version")
    result = subprocess.run([executable, "pipe", "--filter", filter_name], input=stdout,
                            capture_output=True, check=True, env=environment)
    if result.stderr:
        raise ValueError("RTK diagnostic output requires passthrough")
    filtered = result.stdout.decode("utf-8")
    if not filtered or len(result.stdout) >= len(stdout):
        return {"filtered": False}

    root = os.open(workspace, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    state = private_dir(root, ".saturn-rtk")
    os.close(root)
    output_dir = private_dir(state, "output")
    os.fchdir(state)
    lock = os.open("lock", os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
    with os.fdopen(lock, "r+") as guard:
        fcntl.flock(guard, fcntl.LOCK_EX)
        # Relative DB opens stay in the held directory even if it is renamed.
        db_fd = os.open("history.db", os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
        os.fchmod(db_fd, 0o600)
        os.close(db_fd)
        environment["RTK_DB_PATH"] = "history.db"
        subprocess.run([executable, "gain", "--format", "json"], capture_output=True,
                       check=True, env=environment)
        connection = sqlite3.connect("history.db", timeout=0.5)
        try:
            if connection.execute("PRAGMA user_version").fetchone()[0] != 1:
                raise ValueError("unsupported RTK tracking schema")
            columns = {row[1] for row in connection.execute("PRAGMA table_info(commands)")}
            if columns != COLUMNS:
                raise ValueError("unsupported RTK tracking columns")
            key = uuid.uuid4().hex
            descriptor = json.dumps({"command": request.get("command"),
                                     "working_dir": request.get("working_dir", workspace),
                                     "completed_at_ns": time.time_ns(),
                                     "stdout": key + ".stdout", "stderr": key + ".stderr"},
                                    separators=(",", ":")).encode()
            prune(output_dir, len(stdout) + len(stderr) + len(descriptor))
            save(output_dir, key + ".stdout", stdout)
            save(output_dir, key + ".stderr", stderr)
            save(output_dir, key + ".json", descriptor)
            input_tokens = (len(stdout) + 3) // 4
            output_tokens = (len(result.stdout) + 3) // 4
            saved = input_tokens - output_tokens
            timestamp = datetime.datetime.now(datetime.timezone.utc).isoformat()
            with connection:
                connection.execute(
                    "INSERT INTO commands (timestamp, original_cmd, rtk_cmd, project_path, "
                    "input_tokens, output_tokens, saved_tokens, savings_pct, exec_time_ms) "
                    "VALUES (?, ?, ?, '', ?, ?, ?, ?, ?)",
                    (timestamp, "saturn:" + filter_name, "rtk pipe " + filter_name,
                     input_tokens, output_tokens, saved, saved / input_tokens * 100,
                     request["elapsed_ms"]))
                cutoff = datetime.datetime.now(datetime.timezone.utc) - datetime.timedelta(days=90)
                connection.execute("DELETE FROM commands WHERE timestamp < ?", (cutoff.isoformat(),))
        finally:
            connection.close()
    os.close(output_dir)
    os.close(state)
    return {"filtered": True, "stdout": filtered, "key": key,
            "input_bytes": len(stdout), "output_bytes": len(result.stdout),
            "estimated_input_tokens": input_tokens, "estimated_output_tokens": output_tokens,
            "estimated_saved_tokens": saved}


def main():
    try:
        if len(sys.argv) != 4:
            raise ValueError("expected executable, filter, workspace")
        request = json.load(sys.stdin)
        response = run(*sys.argv[1:], request)
        print(json.dumps(response, separators=(",", ":")))
    except Exception:
        # Do not echo potentially sensitive captured output, paths or arguments.
        print("RTK adapter unavailable; use captured raw output", file=sys.stderr)
        sys.exit(1)


if __name__ == "__main__":
    main()
