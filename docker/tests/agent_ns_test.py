#!/usr/bin/env python3
"""Unit tests for the pure logic in docker/agent-ns.py."""

import importlib.util
import ast
import inspect
import os
import sys
import tempfile
import unittest
import time
import subprocess
import sys
import json
import ctypes
import re
import shutil
import mmap
import struct
from contextlib import ExitStack
import errno
import signal
import select
from types import SimpleNamespace
import stat
from unittest import mock
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent.parent / "agent-ns.py"
spec = importlib.util.spec_from_file_location("agent_ns", SCRIPT)
ns = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ns)
REAL_RUN = subprocess.run
HAS_PIDFD = hasattr(os, "pidfd_open") and hasattr(signal, "pidfd_send_signal")
# In CI these tests run regardless, so a Python without pidfd fails them.
needs_pidfd = unittest.skipUnless(HAS_PIDFD or "CI" in os.environ, f"{sys.executable} has no pidfd support")


def setUpModule():
    if sys.platform != "linux":
        raise unittest.SkipTest("agent namespaces need Linux")


def deep_chain(path, depth=1500):
    """Nest `d` directories past Python's recursion limit under path."""
    current = os.open(path, os.O_RDONLY | os.O_DIRECTORY)
    for _ in range(depth):
        os.mkdir("d", dir_fd=current)
        child = os.open("d", os.O_RDONLY | os.O_DIRECTORY, dir_fd=current)
        os.close(current)
        current = child
    os.close(current)


def load_with_env(**env):
    """A fresh copy of the script, as one canvas runtime would import it."""
    clean = {k: v for k, v in os.environ.items()
             if k not in ("SATURN_PATHS__DATA_ROOT", "SATURN_TOOLS__BASH__NAMESPACE_PID_FILE",
                          "SATURN_SKILLS__DIR", "SATURN_PATHS__USER_STORE")}
    with mock.patch.dict(os.environ, {**clean, **env}, clear=True):
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
    return module


class CanvasDataRoot(unittest.TestCase):
    def test_unset_root_keeps_the_single_canvas_layout_exactly(self):
        d = load_with_env()
        self.assertEqual(
            (d.DATA_ROOT, d.WORKSPACE, d.UPLOADS, d.SKILLS, d.ROOT, d.MERGED, d.PID_FILE, d.LOCK_FILE),
            ("/data", "/data/workspace", "/data/uploads", "/data/skills", "/data/agentroot",
             "/data/agentroot/merged", "/run/saturn-agent-ns.pid", "/run/saturn-agent-ns.lock"))
        self.assertEqual(load_with_env(SATURN_PATHS__DATA_ROOT="/data").PID_FILE, d.PID_FILE)

    def test_two_roots_share_no_path(self):
        one, two = (load_with_env(SATURN_PATHS__DATA_ROOT=r) for r in ("/data/canvases/one", "/data/canvases/two"))
        default = load_with_env()
        seen = set()
        for d in (default, one, two):
            paths = {d.WORKSPACE, d.UPLOADS, d.SKILLS, d.ROOT, d.BASE, d.UPPER, d.WORK, d.MERGED,
                     d.STAMP, d.PENDING, d.ATTEMPTS, d.PID_FILE, d.LOCK_FILE}
            self.assertEqual(len(paths), 13)
            self.assertFalse(paths & seen)
            seen |= paths
        self.assertEqual(one.MERGED, "/data/canvases/one/agentroot/merged")
        self.assertRegex(one.PID_FILE, r"^/run/saturn-agent-ns-[0-9a-f]{12}\.pid$")
        self.assertEqual(one.LOCK_FILE, one.PID_FILE[:-4] + ".lock")
        # Each namespace is handed only its own root's shares, at host paths.
        for d, other in ((one, two), (two, one), (default, one), (one, default)):
            with mock.patch.object(d, "safe_target", side_effect=lambda p: p), \
                    mock.patch.object(d, "mount") as mount, mock.patch.object(d, "restrict_mounts"), \
                    mock.patch.object(d, "host_shares", return_value=[]), \
                    mock.patch("builtins.open", mock.mock_open()), \
                    mock.patch.object(d.os, "symlink"), mock.patch.object(d.os.path, "isdir", return_value=True):
                try:
                    d.worker_mounts(1000, 1000)
                except Exception:
                    pass  # later steps need a real namespace; the binds are already recorded
            bound = [c.args[1] for c in mount.call_args_list if c.args[0] == "--rbind"]
            self.assertEqual(bound, [d.WORKSPACE, d.UPLOADS, d.SKILLS])
            self.assertFalse(set(bound) & {other.WORKSPACE, other.UPLOADS, other.SKILLS})

    def test_root_must_be_a_plain_path_under_the_data_volume(self):
        for good in ("/data", "/data/canvases/a", "/data/c-1/x_2.y"):
            self.assertEqual(ns.data_root(good), good)
        self.assertEqual(ns.data_root(None), "/data")
        for bad in ("", "data/x", "/data/", "/data/x/", "/data//x", "/data/../etc", "/data/x/..", "/data/./x",
                    "/data/.hidden", "/srv/x", "/database", "/data/x y", "/data/x\n", "/",
                    # Nested in a layout directory: inside some canvas's agent-writable shares.
                    "/data/workspace/x", "/data/uploads", "/data/c/state/d", "/data/agentroot", "/data/skills/x"):
            with self.assertRaises(ValueError, msg=bad):
                ns.data_root(bad)

    def test_shared_skills_catalog_is_bound_only_from_a_plain_path_outside_every_layout(self):
        root = "/data/canvases/a"
        self.assertEqual(ns.skills_dir(None, root), f"{root}/skills")
        self.assertEqual(ns.skills_dir(f"{root}/skills", root), f"{root}/skills")
        # The single-canvas layout never follows the variable.
        self.assertEqual(ns.skills_dir("/data/user/skills", "/data"), "/data/skills")
        for good in ("/data/user/skills", "/data/catalog", "/data/skills"):
            self.assertEqual(ns.skills_dir(good, root), good)
        for bad in ("", "/srv/skills", "/data", "/data/", "/data/user/../skills", "/data/user/skills/",
                    "/data/canvases/a/other", "/data/canvases/a/state/skills", "/data/canvases", "/data/x/workspace/skills",
                    "/data/x/uploads/s", "/data/x/state/s", "/data/x/agentroot/s", "/data/x/skills/s"):
            with self.assertRaises(ValueError, msg=bad):
                ns.skills_dir(bad, root)
        one, two = (load_with_env(SATURN_PATHS__DATA_ROOT=r, SATURN_SKILLS__DIR="/data/user/skills")
                    for r in ("/data/canvases/a", "/data/canvases/b"))
        self.assertEqual((one.SKILLS, two.SKILLS, one.SHARED_SKILLS), ("/data/user/skills",) * 2 + (True,))
        self.assertFalse(load_with_env(SATURN_SKILLS__DIR="/data/user/skills").SHARED_SKILLS)
        self.assertEqual(one.clean_env({"SATURN_SKILLS__DIR": "/data/user/skills", "SATURN_PATHS__USER_STORE": "x",
                                        "SECRET": "y"}).get("SATURN_SKILLS__DIR"), "/data/user/skills")
        self.assertNotIn("SATURN_PATHS__USER_STORE", one.clean_env({"SATURN_PATHS__USER_STORE": "x"}))
        with self.assertRaises(SystemExit):
            load_with_env(SATURN_PATHS__DATA_ROOT="/data/canvases/a", SATURN_SKILLS__DIR="/data/x/workspace/s")

    def test_user_store_is_refused_wherever_a_sandbox_could_mount_it(self):
        skills = "/data/user/skills"
        self.assertIsNone(ns.user_store(None, skills))
        for good in ("/data/state/user.db", "/data/user/user.db", "/data/canvases/a/state/user.db"):
            self.assertEqual(ns.user_store(good, skills), good)
        for bad in ("", "user.db", "/srv/user.db", "/data/user.db", "/data/user/../user.db", "/data/user/",
                    "/data/workspace/user.db", "/data/c/a/workspace/shared/user.db", "/data/c/a/uploads/user.db",
                    "/data/c/a/skills/user.db", "/data/c/a/agentroot/upper/user.db", "/data/user/skills/user.db",
                    "/data/user/skills/x/user.db"):
            with self.assertRaises(ValueError, msg=bad):
                ns.user_store(bad, skills)
        with self.assertRaises(ValueError):
            ns.user_store("/data/catalog/user.db", "/data/catalog")

    def test_user_store_directory_is_made_core_only_or_refused(self):
        with tempfile.TemporaryDirectory() as volume:
            uid = os.getuid()
            os.chmod(volume, 0o755)
            store = f"{volume}/user/user.db"
            ns.prepare_user_store(store, owner_uid=uid, volume=volume)
            self.assertEqual(stat.S_IMODE(os.lstat(f"{volume}/user").st_mode), 0o700)
            ns.prepare_user_store(store, owner_uid=uid, volume=volume)
            os.chmod(f"{volume}/user", 0o750)
            with self.assertRaises(RuntimeError):
                ns.prepare_user_store(store, owner_uid=uid, volume=volume)
            os.mkdir(f"{volume}/canvas", 0o755)
            with self.assertRaises(RuntimeError):
                ns.prepare_user_store(f"{volume}/canvas/user.db", owner_uid=uid, volume=volume)
            os.symlink(f"{volume}/user", f"{volume}/link")
            with self.assertRaises(RuntimeError):
                ns.prepare_user_store(f"{volume}/link/user.db", owner_uid=uid, volume=volume)
            self.assertFalse(os.path.exists(f"{volume}/canvas/user.db"))

    def test_skills_catalog_that_is_a_canvas_root_is_refused(self):
        with tempfile.TemporaryDirectory() as volume:
            uid = os.getuid()
            catalog = f"{volume}/catalog"
            ns.prepare_catalog(catalog, create=True, owner_uid=uid, volume=volume)
            # A skill may share a layout directory's name.
            os.makedirs(f"{catalog}/workspace")
            Path(f"{catalog}/workspace/SKILL.md").write_text("skill")
            ns.prepare_catalog(catalog, owner_uid=uid, volume=volume)
            for name in ("state", "uploads", "skills", "agentroot"):
                os.mkdir(f"{catalog}/{name}")
                with self.assertRaises(RuntimeError, msg=name):
                    ns.prepare_catalog(catalog, owner_uid=uid, volume=volume)
                os.rmdir(f"{catalog}/{name}")
            os.remove(f"{catalog}/workspace/SKILL.md")
            with self.assertRaises(RuntimeError):
                ns.prepare_catalog(catalog, owner_uid=uid, volume=volume)

    def test_bad_root_or_pid_file_fails_closed_at_import(self):
        for env in ({"SATURN_PATHS__DATA_ROOT": "/srv/other"}, {"SATURN_PATHS__DATA_ROOT": "/data/../x"},
                    {"SATURN_TOOLS__BASH__NAMESPACE_PID_FILE": "/data/workspace/x.pid"},
                    {"SATURN_TOOLS__BASH__NAMESPACE_PID_FILE": "/run/../etc/x.pid"},
                    {"SATURN_TOOLS__BASH__NAMESPACE_PID_FILE": "/run/x"}):
            with self.assertRaises(SystemExit) as raised:
                load_with_env(**env)
            self.assertIn("[agent-ns]", str(raised.exception.code))

    def test_pid_file_env_is_honoured_and_names_the_lock(self):
        d = load_with_env(SATURN_PATHS__DATA_ROOT="/data/c", SATURN_TOOLS__BASH__NAMESPACE_PID_FILE="/run/custom.pid")
        self.assertEqual((d.PID_FILE, d.LOCK_FILE), ("/run/custom.pid", "/run/custom.lock"))

    def test_root_reached_through_a_link_or_foreign_directory_is_refused(self):
        with tempfile.TemporaryDirectory() as volume:
            uid = os.getuid()
            ns.prepare_data_root(f"{volume}/a/b", create=True, owner_uid=uid, volume=volume)
            self.assertTrue(os.path.isdir(f"{volume}/a/b"))
            ns.prepare_data_root(volume, owner_uid=uid, volume=volume)
            os.symlink(f"{volume}/a", f"{volume}/link")
            with self.assertRaisesRegex(RuntimeError, "unsafe data root"):
                ns.prepare_data_root(f"{volume}/link/b", owner_uid=uid, volume=volume)
            os.chmod(f"{volume}/a", 0o777)
            with self.assertRaisesRegex(RuntimeError, "unsafe data root"):
                ns.prepare_data_root(f"{volume}/a/b", owner_uid=uid, volume=volume)
            os.chmod(f"{volume}/a", 0o755)
            with self.assertRaisesRegex(RuntimeError, "unsafe data root"):
                ns.prepare_data_root(f"{volume}/a/b", owner_uid=uid + 1, volume=volume)
            with self.assertRaises(FileNotFoundError):
                ns.prepare_data_root(f"{volume}/missing", owner_uid=uid, volume=volume)

    def test_scrubbed_reexec_keeps_only_the_layout_variables(self):
        src = {"PATH": "/bin", "SATURN_PATHS__DATA_ROOT": "/data/c",
               "SATURN_TOOLS__BASH__NAMESPACE_PID_FILE": "/run/x.pid",
               "SATURN_TOOLS__BASH__NAMESPACE_ROOT": "/x", "SATURN_DATABASE__PATH": "/x", "SECRET_KEY": "s"}
        out = ns.clean_env(src)
        self.assertEqual({k for k in out if k.startswith("SATURN_")} - {"SATURN_AGENT_USER", ns.SCRUBBED},
                         {"SATURN_PATHS__DATA_ROOT", "SATURN_TOOLS__BASH__NAMESPACE_PID_FILE"})
        self.assertNotIn("SECRET_KEY", out)
        self.assertNotIn("SATURN_PATHS__DATA_ROOT", ns.clean_env({"PATH": "/bin"}))

    def test_virtiofs_shares_are_matched_under_this_root_only(self):
        d = load_with_env(SATURN_PATHS__DATA_ROOT="/data/c")
        info = ("1 2 0:1 / /data/workspace/host rw - virtiofs a rw\n"
                "1 2 0:1 / /data/c/workspace/host rw - virtiofs a rw\n"
                "1 2 0:1 / /data/c/workspace-x/host rw - virtiofs a rw\n")
        with mock.patch("builtins.open", mock.mock_open(read_data=info)):
            self.assertEqual(d.host_shares(), ["/data/c/workspace/host"])
            self.assertEqual(ns.host_shares(), ["/data/workspace/host"])

    def test_layout_command_reports_root_and_default_manifest(self):
        for root, expect in ((None, "/data\n/run/saturn-agent-ns.pid\n/data/skills\n"),):
            env = {k: v for k, v in os.environ.items() if k != "SATURN_PATHS__DATA_ROOT"}
            out = subprocess.run([sys.executable, str(SCRIPT), "--layout"], env=env, capture_output=True, text=True)
            self.assertEqual((out.returncode, out.stdout), (0, expect))
        bad = subprocess.run([sys.executable, str(SCRIPT), "--layout"],
                             env={**os.environ, "SATURN_PATHS__DATA_ROOT": "/srv/x"}, capture_output=True, text=True)
        self.assertNotEqual(bad.returncode, 0)
        self.assertEqual(bad.stdout, "")


class PackageNames(unittest.TestCase):
    def test_accepts_real_debian_names(self):
        for name in ("sl", "libssl3", "g++", "python3.12", "libc6:amd64", "a"):
            self.assertTrue(ns.PKG_NAME.match(name), name)

    def test_rejects_anything_apt_could_read_as_a_flag_or_path(self):
        # These reach apt as argv; a leading dash would become an option.
        for name in ("-o", "--force-yes", "../etc/passwd", "a b", "", "A", "./x"):
            self.assertFalse(ns.PKG_NAME.match(name), name)


class PkgLineParsing(unittest.TestCase):
    def test_keeps_only_fully_installed_rows(self):
        text = "ii \tsl\nrc \tcowsay\nun \tnano\nii \tjq\n"
        self.assertEqual(ns.parse_pkg_lines(text), {"sl", "jq"})

    def test_removed_packages_do_not_come_back(self):
        # `rc` means removed-but-configured; reinstalling would undo the agent.
        self.assertEqual(ns.parse_pkg_lines("rc \tcowsay\n"), set())

    def test_tolerates_blank_and_malformed_rows(self):
        self.assertEqual(ns.parse_pkg_lines("\n\nii \t\ngarbage\n"), set())


class CleanEnv(unittest.TestCase):
    def test_drops_every_runtime_secret(self):
        # The anchor's apt children run as the agent and expose their environ
        # to it, so nothing from the runtime may survive into them.
        src = {
            "SATURN_CREDENTIALS__KEY": "secret",
            "SATURN_SESSION__SECRET": "secret",
            "SATURN_DATABASE__PATH": "/data/state/saturn.db",
            "GH_TOKEN": "secret",
            "PATH": "/usr/bin",
        }
        out = ns.clean_env(src)
        for leaked in ("SATURN_CREDENTIALS__KEY", "SATURN_SESSION__SECRET", "GH_TOKEN"):
            self.assertNotIn(leaked, out)
        self.assertNotIn("secret", "".join(out.values()))

    def test_keeps_what_apt_and_the_shell_need(self):
        out = ns.clean_env({"PATH": "/usr/bin", "LANG": "C.UTF-8"})
        self.assertEqual(out["PATH"], "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin")
        self.assertEqual(out["LANG"], "C.UTF-8")
        self.assertEqual(out["DEBIAN_FRONTEND"], "noninteractive")

    def test_agent_user_survives_and_defaults(self):
        self.assertEqual(ns.clean_env({})["SATURN_AGENT_USER"], "agent")
        self.assertEqual(
            ns.clean_env({"SATURN_AGENT_USER": "worker"})["SATURN_AGENT_USER"], "worker"
        )

    def test_marks_itself_so_the_reexec_terminates(self):
        self.assertEqual(ns.clean_env({})[ns.SCRUBBED], "1")


class CoreCredentialDiagnostics(unittest.TestCase):
    def test_logs_only_numeric_core_ids_and_capability_masks_before_worker_setup(self):
        text = "Name:\tsynthetic-secret-name\nCapEff:\t000000000000001f\nCapPrm:\t00000000000000ff\n"
        with mock.patch('builtins.open', mock.mock_open(read_data=text)),                 mock.patch.object(ns.os, 'getuid', return_value=1000),                 mock.patch.object(ns.os, 'geteuid', return_value=0),                 mock.patch.object(ns.os, 'getgid', return_value=1001),                 mock.patch.object(ns.os, 'getegid', return_value=0),                 mock.patch.object(ns, 'log') as logged:
            ns.log_core_credentials()
        logged.assert_called_once_with('core credentials uid=1000 euid=0 gid=1001 egid=0 CapEff=31 CapPrm=255')
        source = inspect.getsource(ns.main)
        self.assertLess(source.index('reexec_scrubbed()'), source.index('log_core_credentials()'))
        self.assertLess(source.index('log_core_credentials()'), source.index('worker_mounts(uid, gid)'))
        self.assertLess(source.index('log_core_credentials()'), source.index('os.fork()'))

    def test_malformed_capabilities_use_fixed_sentinel_not_raw_text(self):
        text = 'CapEff:\tsynthetic-secret-token\nCapPrm:\tfffffffffffffffff\n'
        with mock.patch('builtins.open', mock.mock_open(read_data=text)),                 mock.patch.object(ns.os, 'getuid', return_value=0),                 mock.patch.object(ns.os, 'geteuid', return_value=0),                 mock.patch.object(ns.os, 'getgid', return_value=0),                 mock.patch.object(ns.os, 'getegid', return_value=0),                 mock.patch.object(ns, 'log') as logged:
            ns.log_core_credentials()
        logged.assert_called_once_with('core credentials uid=0 euid=0 gid=0 egid=0 CapEff=-1 CapPrm=-1')


class WorkerSecurityDiagnostics(unittest.TestCase):
    def test_only_numeric_kernel_fields_and_fixed_lsm_indicator_before_go(self):
        values = {
            '/proc/123/status': 'Name:\tsecret-name\nUid:\t1000 1000 1000 1002\nGid:\t1001 1001 1001 1003\nCapEff:\t1f\nCapPrm:\tff\n',
            '/proc/123/attr/current': 'unprivileged_userns (enforce)',
        }
        def opened(path):
            return mock.mock_open(read_data=values[path])()
        node = SimpleNamespace(st_uid=1000, st_gid=1001, st_mode=stat.S_IFDIR | 0o755)
        with mock.patch('builtins.open', side_effect=opened),                 mock.patch.object(ns.os, 'stat', return_value=node),                 mock.patch.object(ns, 'log') as logged:
            ns.log_worker_security(123)
        self.assertEqual(logged.call_args.args[0], 'worker pre-proc security uid=1000 euid=1000 fsuid=1002 gid=1001 egid=1001 fsgid=1003 CapEff=31 CapPrm=255 root_uid=1000 root_gid=1001 root_mode=493 proc_uid=1000 proc_gid=1001 proc_mode=493 lsm_unprivileged_userns=1')
        source = inspect.getsource(ns.main)
        measured = source.index('log_worker_security(init_pid)')
        self.assertLess(source.index('configure_worker_network(init_pid, pid, init_process, slirp, readiness)'), measured)
        self.assertLess(measured, source.index('os.write(go_w, b"x")', measured))
        self.assertLess(measured, source.index('publish_manifest(init_pid)'))

    def test_missing_or_malformed_fields_are_fixed_unknown_not_raw_kernel_text(self):
        def opened(path):
            return mock.mock_open(read_data=('secret-label-without-numbers' if 'attr' in path
                                             else 'Uid: secret-token\nCapEff: secret-token\n'))()
        with mock.patch('builtins.open', side_effect=opened),                 mock.patch.object(ns.os, 'stat', side_effect=PermissionError),                 mock.patch.object(ns, 'log') as logged:
            ns.log_worker_security(123)
        line = logged.call_args.args[0]
        self.assertNotIn('secret', line)
        self.assertIn('uid=-1', line)
        self.assertIn('proc_mode=-1', line)
        self.assertIn('CapEff=-1', line)
        self.assertIn('lsm_unprivileged_userns=0', line)
        with mock.patch('builtins.open', side_effect=PermissionError),                 mock.patch.object(ns.os, 'stat', side_effect=PermissionError),                 mock.patch.object(ns, 'log') as logged:
            ns.log_worker_security(123)
        self.assertIn('lsm_unprivileged_userns=-1', logged.call_args.args[0])


class AttemptBudget(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        ns.ATTEMPTS = os.path.join(self.tmp.name, "attempts")
        ns.PENDING = os.path.join(self.tmp.name, "pending")

    def test_absent_counter_is_not_exhausted(self):
        self.assertFalse(ns.reinstall_exhausted())

    def test_exhausts_only_at_the_cap(self):
        for _ in range(ns.MAX_REINSTALL_ATTEMPTS - 1):
            ns.note_reinstall_failure()
        self.assertFalse(ns.reinstall_exhausted())
        ns.note_reinstall_failure()
        self.assertTrue(ns.reinstall_exhausted())

    def test_a_corrupt_counter_does_not_wedge_the_boot(self):
        Path(ns.ATTEMPTS).write_text("not-a-number")
        self.assertFalse(ns.reinstall_exhausted())

    def test_drop_pending_clears_both_files(self):
        Path(ns.PENDING).write_text("sl")
        ns.note_reinstall_failure()
        ns.drop_pending()
        self.assertFalse(os.path.exists(ns.PENDING))
        self.assertFalse(os.path.exists(ns.ATTEMPTS))


class ReinstallPending(unittest.TestCase):
    """Fake apt: installs fail while any name lacks a configured source."""

    def run_reinstall(self, pkgs, index, update_rc=0, pkgnames_rc=0):
        installs = []

        def fake(argv, **kwargs):
            if argv[:2] == ("/usr/bin/apt-get", "update"):
                return SimpleNamespace(returncode=update_rc)
            if argv[:2] == ("/usr/bin/apt-cache", "pkgnames"):
                return SimpleNamespace(returncode=pkgnames_rc, stdout="\n".join(index))
            names = list(argv[argv.index("--") + 1:])
            installs.append(names)
            return SimpleNamespace(returncode=0 if set(names) <= set(index) else 100)

        with mock.patch.object(ns.subprocess, "run", side_effect=fake), \
                mock.patch.object(ns, "log"):
            ok = ns.reinstall_pending(pkgs)
        return ok, installs

    def test_unavailable_names_are_skipped_and_the_rest_install(self):
        ok, installs = self.run_reinstall(
            ["ffmpeg", "tailscale", "docker.io"], ["ffmpeg", "docker.io", "sl"])
        self.assertTrue(ok)
        self.assertEqual(installs, [["ffmpeg", "tailscale", "docker.io"],
                                    ["ffmpeg", "docker.io"]])

    def test_a_failed_refresh_never_filters_against_installed_names(self):
        ok, installs = self.run_reinstall(["ffmpeg", "tailscale"], ["ffmpeg"], update_rc=100)
        self.assertFalse(ok)
        self.assertEqual(installs, [["ffmpeg", "tailscale"]])

    def test_unreadable_index_keeps_the_failure(self):
        ok, installs = self.run_reinstall(["ffmpeg", "tailscale"], ["ffmpeg"], pkgnames_rc=1)
        self.assertFalse(ok)
        self.assertEqual(len(installs), 1)

    def test_nothing_available_keeps_the_failure(self):
        ok, installs = self.run_reinstall(["tailscale"], ["ffmpeg"])
        self.assertFalse(ok)
        self.assertEqual(len(installs), 1)

    def test_a_failure_with_every_name_known_is_not_retried(self):
        def fake(argv, **kwargs):
            if argv[:2] == ("/usr/bin/apt-cache", "pkgnames"):
                return SimpleNamespace(returncode=0, stdout="ffmpeg")
            return SimpleNamespace(returncode=100 if "install" in argv else 0)

        with mock.patch.object(ns.subprocess, "run", side_effect=fake) as run, \
                mock.patch.object(ns, "log"):
            self.assertFalse(ns.reinstall_pending(["ffmpeg"]))
        self.assertEqual(sum("install" in c.args[0] for c in run.call_args_list), 1)

    def test_retries_share_one_bounded_apt_budget(self):
        clock = [0.0]

        def fake(argv, timeout, **kwargs):
            self.assertLessEqual(timeout, ns.APT_TIMEOUT_SECS)
            clock[0] += ns.APT_TIMEOUT_SECS
            if argv[:2] == ("/usr/bin/apt-cache", "pkgnames"):
                return SimpleNamespace(returncode=0, stdout="ffmpeg")
            return SimpleNamespace(returncode=100 if "install" in argv else 0)

        with mock.patch.object(ns.subprocess, "run", side_effect=fake) as run, \
                mock.patch.object(ns.time, "monotonic", side_effect=lambda: clock[0]), \
                mock.patch.object(ns, "log"):
            self.assertFalse(ns.reinstall_pending(["ffmpeg", "tailscale"]))
        self.assertEqual(len(run.call_args_list), 2)


class SanitizeRoot(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        ns.ROOT = self.tmp.name
        ns.STAMP = os.path.join(self.tmp.name, "base.imageid")
        ns.PENDING = os.path.join(self.tmp.name, "pending-packages")
        ns.ATTEMPTS = os.path.join(self.tmp.name, "pending-attempts")

    def test_removes_a_symlink_planted_where_a_directory_belongs(self):
        # The escalation this guards: root later chowns/opens these by name, so
        # a symlink here would redirect that onto whatever it points at.
        # The target lives outside ROOT, or removing it would prove nothing.
        outside = tempfile.TemporaryDirectory()
        self.addCleanup(outside.cleanup)
        target = os.path.join(outside.name, "elsewhere")
        os.mkdir(target)
        os.symlink(target, os.path.join(self.tmp.name, "upper"))
        ns.sanitize_root()
        self.assertFalse(os.path.lexists(os.path.join(self.tmp.name, "upper")))
        self.assertTrue(os.path.isdir(target), "must unlink the link, not its target")

    def test_removes_a_symlink_standing_in_for_a_state_file(self):
        link = os.path.join(self.tmp.name, "pending-packages")
        os.symlink("/etc/passwd", link)
        ns.sanitize_root()
        self.assertFalse(os.path.lexists(link))
        self.assertTrue(os.path.exists("/etc/passwd"), "must unlink, not follow")

    def test_keeps_the_real_layout(self):
        for d in ("base", "upper", "work", "merged"):
            os.mkdir(os.path.join(self.tmp.name, d))
        Path(ns.STAMP).write_text("x")
        ns.sanitize_root()
        for d in ("base", "upper", "work", "merged"):
            self.assertTrue(os.path.isdir(os.path.join(self.tmp.name, d)), d)
        self.assertTrue(os.path.exists(ns.STAMP))

    def test_keeps_the_heal_budget_across_restarts(self):
        budget = Path(self.tmp.name) / os.path.basename(ns.HEALS)
        budget.write_text("1800000000")
        ns.sanitize_root()
        self.assertEqual(budget.read_text(), "1800000000")

    def test_drops_unexpected_entries(self):
        stray = os.path.join(self.tmp.name, "stray")
        Path(stray).write_text("junk")
        ns.sanitize_root()
        self.assertFalse(os.path.exists(stray))


class Manifest(unittest.TestCase):
    def test_manifest_is_atomic_private_and_process_identity_bound(self):
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(ns, "PID_FILE", f"{tmp}/manifest"):
            ns.publish_manifest(os.getpid())
            record = json.loads(Path(ns.PID_FILE).read_text())
            self.assertEqual(record, {"version": 1, "pid": os.getpid(),
                                     "start_time": ns.start_time(os.getpid()), "root": ns.MERGED})
            self.assertEqual(stat.S_IMODE(os.stat(ns.PID_FILE).st_mode), 0o600)
            self.assertFalse(ns.anchor_alive(), "core namespaces are not an isolated worker")
            self.assertEqual(os.listdir(tmp), ["manifest"])
            record["start_time"] += 1
            Path(ns.PID_FILE).write_text(json.dumps(record))
            self.assertFalse(ns.anchor_alive())

    def test_check_ready_demands_a_live_worker_behind_a_root_private_manifest(self):
        real_fstat = os.fstat
        def as_root(fd):
            info = list(real_fstat(fd))
            info[stat.ST_UID] = 0
            return os.stat_result(info)
        isolated = lambda path: path.replace("/self/", "/core/")
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(ns, "PID_FILE", f"{tmp}/manifest"), \
                mock.patch.object(ns.os, "readlink", side_effect=isolated):
            ns.publish_manifest(os.getpid())
            self.assertTrue(ns.anchor_alive())
            self.assertFalse(ns.anchor_alive(private=True), "manifest is not root-owned")
            with mock.patch.object(ns.os, "fstat", side_effect=as_root):
                self.assertTrue(ns.anchor_alive(private=True))
                os.chmod(ns.PID_FILE, 0o644)
                self.assertFalse(ns.anchor_alive(private=True))
                os.rename(ns.PID_FILE, f"{tmp}/real")
                os.chmod(f"{tmp}/real", 0o600)
                os.symlink(f"{tmp}/real", ns.PID_FILE)
                self.assertFalse(ns.anchor_alive(private=True))
                self.assertFalse(ns.anchor_alive(), "a linked manifest is never followed")

    def test_check_ready_cli_exits_nonzero_without_a_manifest(self):
        env = {k: v for k, v in os.environ.items() if not k.startswith("SATURN_")}
        env["SATURN_TOOLS__BASH__NAMESPACE_PID_FILE"] = f"/run/saturn-check-ready-{os.getpid()}.pid"
        result = subprocess.run([sys.executable, str(SCRIPT), "--check-ready"], env=env,
                                capture_output=True, text=True, timeout=30)
        self.assertEqual((result.returncode, result.stdout), (1, ""))

    def test_atomic_write_replaces_links_without_following_and_leaves_no_temp(self):
        with tempfile.TemporaryDirectory() as tmp:
            victim = Path(tmp, "victim")
            victim.write_text("untouched")
            os.symlink(victim, Path(tmp, "state"))
            directory = ns.open_dir(tmp)
            try:
                ns.atomic_write(directory, "state", "fresh")
            finally:
                os.close(directory)
            self.assertEqual(victim.read_text(), "untouched")
            self.assertFalse(Path(tmp, "state").is_symlink())
            self.assertEqual(Path(tmp, "state").read_text(), "fresh")
            self.assertEqual(stat.S_IMODE(os.stat(Path(tmp, "state")).st_mode), 0o600)
            self.assertEqual(sorted(os.listdir(tmp)), ["state", "victim"])

    def test_atomic_write_rollback_unpublishes_on_late_directory_sync_failure(self):
        real_fsync = os.fsync
        def failing(fd):
            if stat.S_ISDIR(os.fstat(fd).st_mode):
                raise OSError(errno.EIO, "injected")
            real_fsync(fd)
        for rollback in (False, True):
            with self.subTest(rollback=rollback), tempfile.TemporaryDirectory() as tmp:
                directory = ns.open_dir(tmp)
                try:
                    with mock.patch.object(ns.os, "fsync", side_effect=failing), \
                            self.assertRaises(OSError):
                        ns.atomic_write(directory, "stamp", "x", rollback=rollback)
                finally:
                    os.close(directory)
                self.assertEqual(os.listdir(tmp), [] if rollback else ["stamp"])

    def test_old_pid_only_manifest_and_broken_json_fail_closed(self):
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(ns, "PID_FILE", f"{tmp}/manifest"):
            for body in (str(os.getpid()), "{", "{}"):
                Path(ns.PID_FILE).write_text(body)
                self.assertFalse(ns.anchor_alive())

    def test_mount_target_rejects_agent_symlink_ancestors(self):
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(ns, "MERGED", tmp):
            os.symlink("/etc", f"{tmp}/etc")
            with self.assertRaises(RuntimeError):
                ns.safe_target("etc/hosts")
            self.assertEqual(ns.safe_target("dev/pts"), f"{tmp}/dev/pts")

    def test_readiness_eof_is_a_failure(self):
        r, w = os.pipe()
        os.close(w)
        try:
            with self.assertRaises(RuntimeError):
                ns.read_exact(r, 1)
        finally:
            os.close(r)

    def test_operator_and_path_do_not_reach_worker_boot(self):
        clean = ns.clean_env({"SATURN_SELFHOST__OPERATOR_TOKEN": "hidden", "PATH": "/workspace/bin", "HOME": "/data/state"})
        self.assertNotIn("SATURN_SELFHOST__OPERATOR_TOKEN", clean)
        self.assertNotIn("/workspace", clean["PATH"])
        self.assertEqual(clean["HOME"], "/root")


class OverlayBacking(unittest.TestCase):
    def test_mountinfo_selects_real_nested_data_backing_and_decodes_paths(self):
        mounts = ("1 0 0:1 / / rw - overlay overlay rw\n"
                  "2 1 8:1 / /data rw - ext4 /dev/vdb rw\n"
                  "3 2 0:2 / /data/special\\040volume rw - tmpfs tmpfs rw\n")
        with mock.patch("builtins.open", mock.mock_open(read_data=mounts)):
            self.assertEqual(ns.filesystem_type('/data/agentroot'), 'ext4')
            self.assertEqual(ns.filesystem_type('/data/special volume/work'), 'tmpfs')
            self.assertEqual(ns.filesystem_type('/data-other'), 'overlay')

    def test_nested_overlay_hardfails_without_filesystem_fallback(self):
        for backing in ('overlay', 'fuse.overlayfs', 'fuse-overlayfs'):
            with self.subTest(backing=backing), mock.patch.object(ns, 'filesystem_type', return_value=backing):
                with self.assertRaisesRegex(RuntimeError, 'nested overlay backing is unsupported'):
                    ns.require_overlay_backing()
        for backing in ('ext4', 'xfs', 'tmpfs'):
            with mock.patch.object(ns, 'filesystem_type', return_value=backing), mock.patch.object(ns, 'log'):
                ns.require_overlay_backing()
        with mock.patch('builtins.open', mock.mock_open(read_data='invalid mountinfo\n')):
            with self.assertRaisesRegex(RuntimeError, 'invalid mountinfo'):
                ns.filesystem_type('/data')

    def test_backing_gate_precedes_base_copy_and_namespace_exec(self):
        source = inspect.getsource(ns.main)
        self.assertLess(source.index('require_overlay_backing()'), source.index('build_base(uid, gid)'))
        self.assertLess(source.index('require_overlay_backing()'), source.index('worker_mounts(uid, gid)'))


class CoreTun(unittest.TestCase):
    def mocks(self, stack, *, missing=False, open_error=None, bad_node=None, bad_parent=False):
        parent = SimpleNamespace(st_mode=stat.S_IFDIR | (0o777 if bad_parent else 0o755), st_uid=0)
        node = bad_node or SimpleNamespace(st_mode=stat.S_IFCHR | 0o666, st_uid=0,
                                          st_rdev=os.makedev(10, 200), st_ino=42)
        stack.enter_context(mock.patch.object(ns.os, "mkdir", side_effect=FileExistsError))
        stack.enter_context(mock.patch.object(ns.os, "lstat", side_effect=[parent, node]))
        create = stack.enter_context(mock.patch.object(ns.os, "mknod", side_effect=None if missing else FileExistsError))
        chmod = stack.enter_context(mock.patch.object(ns.os, "chmod"))
        opened = stack.enter_context(mock.patch.object(ns.os, "open", return_value=9, side_effect=open_error))
        stack.enter_context(mock.patch.object(ns.os, "fstat", return_value=node))
        closed = stack.enter_context(mock.patch.object(ns.os, "close"))
        return create, chmod, opened, closed

    def test_existing_core_device_requires_actual_backend_and_no_worker_mount(self):
        with ExitStack() as stack:
            _, chmod, opened, closed = self.mocks(stack)
            ns.ensure_core_tun()
            chmod.assert_not_called()
            opened.assert_called_once_with('/dev/net/tun', os.O_RDWR | os.O_CLOEXEC | os.O_NOFOLLOW)
            closed.assert_called_once_with(9)

    def test_missing_guest_node_is_created_but_cannot_manufacture_backend(self):
        with ExitStack() as stack:
            create, chmod, _, _ = self.mocks(stack, missing=True)
            ns.ensure_core_tun()
            create.assert_called_once_with('/dev/net/tun', stat.S_IFCHR | 0o666, os.makedev(10, 200))
            chmod.assert_called_once_with('/dev/net/tun', 0o666)
        for error in (errno.ENODEV, errno.EPERM, errno.EACCES):
            with self.subTest(error=error), ExitStack() as stack:
                self.mocks(stack, missing=True, open_error=OSError(error, 'no real TUN'))
                with self.assertRaisesRegex(RuntimeError, 'core TUN backend unavailable'):
                    ns.ensure_core_tun()

    def test_wrong_device_and_untrusted_parent_are_not_accepted(self):
        for mode, uid, device in ((stat.S_IFREG | 0o666, 0, 0),
                                  (stat.S_IFLNK | 0o777, 0, 0),
                                  (stat.S_IFCHR | 0o666, 0, os.makedev(1, 3)),
                                  (stat.S_IFCHR | 0o666, 1000, os.makedev(10, 200))):
            node = SimpleNamespace(st_mode=mode, st_uid=uid, st_rdev=device, st_ino=42)
            with self.subTest(mode=mode, uid=uid, device=device), ExitStack() as stack:
                self.mocks(stack, bad_node=node)
                with self.assertRaisesRegex(RuntimeError, 'character device 10:200'):
                    ns.ensure_core_tun()
        with ExitStack() as stack:
            self.mocks(stack, bad_parent=True)
            with self.assertRaisesRegex(RuntimeError, 'trusted root-owned'):
                ns.ensure_core_tun()


class WorkerDiagnostics(unittest.TestCase):
    def test_fixed_stage_and_errno_survive_anonymous_mapping_without_error_text(self):
        with mmap.mmap(-1, ns.STATUS_SIZE) as status:
            ns.worker_stage(status, "private-proc")
            pid = os.fork()
            if pid == 0:
                ns.worker_error(status, OSError(errno.EPERM, "synthetic-sensitive-token/path"))
                os._exit(1)
            _, wait_status = os.waitpid(pid, 0)
            ns.observe_worker_exit(status, wait_status)
            self.assertEqual(ns.worker_diagnostic(status), "stage=private-proc errno=1 exit=1")
            self.assertNotIn(b"sensitive", bytes(status[:]))
            with self.assertRaisesRegex(RuntimeError, "worker setup failed; stage=private-proc errno=1"):
                ns.wait_ready(status, 123, 1)

    def test_untrusted_error_text_and_invalid_numbers_never_enter_diagnostic(self):
        status = bytearray(ns.STATUS_SIZE)
        ns.worker_stage(status, "executable-sanity")
        for error in (RuntimeError("secret"), SimpleNamespace(errno="secret"),
                      SimpleNamespace(errno=-1), SimpleNamespace(errno=999999)):
            ns.worker_error(status, error)
            self.assertEqual(ns.worker_diagnostic(status), "stage=executable-sanity errno=0 exit=-1")
        status[1], status[4:8] = 255, struct.pack("!I", 999999)
        self.assertEqual(ns.worker_diagnostic(status), "stage=unknown errno=0 exit=-1")
        with self.assertRaises(ValueError):
            ns.worker_stage(status, "agent-controlled-stage")

    def test_child_exception_marks_failure_without_reopening_or_logging_handles(self):
        status = bytearray(ns.STATUS_SIZE)
        ns.worker_stage(status, "close-worker-fds")
        with mock.patch.object(ns, "anchor", side_effect=OSError(errno.ENOENT, "secret")),                 mock.patch.object(ns.os, "_exit") as exited, mock.patch.object(ns, "log") as logged:
            ns.run_anchor_child(1000, 1000, 7, 8, status)
            exited.assert_called_once_with(1)
            logged.assert_not_called()
        self.assertEqual(ns.worker_diagnostic(status), "stage=close-worker-fds errno=2 exit=-1")
        self.assertEqual(status[0], ord("e"))

    def test_diagnostic_freezes_before_any_persisted_executable_or_hook(self):
        status = bytearray(ns.STATUS_SIZE)
        ns.worker_stage(status, "executable-sanity")
        ns.freeze_worker_diagnostic(status)
        ns.worker_stage(status, "package-reinstall")
        ns.worker_error(status, OSError(errno.EINVAL, "agent-error-text"))
        self.assertEqual(ns.worker_diagnostic(status), "stage=executable-sanity errno=0 exit=-1")
        source = inspect.getsource(ns.anchor)
        freeze = source.index('freeze_worker_diagnostic(status)')
        self.assertLess(freeze, source.index('toolchain_healthy()'))
        self.assertLess(freeze, source.index('reinstall_pending(pkgs)'))
        self.assertNotIn('worker_stage(', source[freeze:])

    def test_outside_pid_parent_records_only_actual_exit_or_signal(self):
        status = bytearray(ns.STATUS_SIZE)
        ns.observe_worker_exit(status, 7 << 8)
        self.assertEqual(ns.worker_diagnostic(status), "stage=not-started errno=0 exit=7")
        ns.observe_worker_exit(status, 9)
        self.assertEqual(ns.worker_diagnostic(status), "stage=not-started errno=0 exit=-9")
        source = inspect.getsource(ns.anchor)
        parent = source[source.index('    if pid:'):source.index('    os.close(ready_w)\n    worker_stage')]
        self.assertIn('observe_worker_exit(status, child_status)', parent)
        self.assertIn('os.waitpid(pid, 0)', parent)

    def test_invalid_ready_status_cannot_publish_success(self):
        for byte in (b"e", b"?", b"z"):
            status = bytearray(byte + b"\0" * (ns.STATUS_SIZE - 1))
            with self.assertRaisesRegex(RuntimeError, "worker setup failed"):
                ns.wait_ready(status, 123, 1)
        source = inspect.getsource(ns.main)
        self.assertLess(source.index('wait_ready(readiness'), source.index('publish_manifest(init_pid)'))
        self.assertIn('run_anchor_child(uid, gid, setup["ready_w"], setup["go_r"], readiness)', source)


class WorkerBoundary(unittest.TestCase):
    def test_pivot_changes_namespace_root_and_detaches_old_core_before_drop(self):
        events = []
        libc = SimpleNamespace(
            unshare=mock.Mock(side_effect=lambda flags: events.append(("unshare", flags)) or 0),
            pivot_root=mock.Mock(side_effect=lambda new, old: events.append(("pivot", new, old)) or 0),
            umount2=mock.Mock(side_effect=lambda old, flags: events.append(("detach", old, flags)) or 0))
        with mock.patch.object(ns.ctypes, "CDLL", return_value=libc),                 mock.patch.object(ns, "mount", side_effect=lambda *args: events.append(("mount", args))),                 mock.patch.object(ns.tempfile, "mkdtemp", return_value=ns.MERGED + "/.old-core-root-unique") as mkdir,                 mock.patch.object(ns.os, "chdir", side_effect=lambda path: events.append(("chdir", path))),                 mock.patch.object(ns.os, "rmdir", side_effect=lambda path: events.append(("rmdir", path))):
            ns.pivot_worker_root()
        mkdir.assert_called_once_with(prefix=".old-core-root-", dir=ns.MERGED)
        self.assertEqual(events, [("unshare", ns.CLONE_NEWNS), ("mount", ("--make-rprivate", "/")),
                                  ("chdir", ns.MERGED), ("pivot", b".", b".old-core-root-unique"),
                                  ("chdir", "/"), ("detach", b"/.old-core-root-unique", 2),
                                  ("rmdir", "/.old-core-root-unique")])

    def test_pivot_or_detach_failure_cannot_be_readiness_success(self):
        for failure in ("unshare", "pivot_root", "umount2"):
            with self.subTest(failure=failure):
                libc = SimpleNamespace(**{name: mock.Mock(return_value=-1 if name == failure else 0)
                                          for name in ("unshare", "pivot_root", "umount2")})
                with mock.patch.object(ns.ctypes, "CDLL", return_value=libc),                         mock.patch.object(ns.ctypes, "get_errno", return_value=errno.EPERM),                         mock.patch.object(ns, "mount"),                         mock.patch.object(ns.tempfile, "mkdtemp", return_value=ns.MERGED + "/.old-core-root-unique"),                         mock.patch.object(ns.os, "chdir"), mock.patch.object(ns.os, "rmdir") as remove:
                    with self.assertRaises(OSError):
                        ns.pivot_worker_root()
                    remove.assert_not_called()

    def test_proc_uses_libc_without_agent_executable(self):
        libc = SimpleNamespace(mount=mock.Mock(return_value=0))
        with mock.patch.object(ns.ctypes, "CDLL", return_value=libc),                 mock.patch.object(ns.subprocess, "run") as executable:
            ns.mount_private_proc()
        libc.mount.assert_called_once_with(b"proc", b"/proc", b"proc", 14, None)
        executable.assert_not_called()
        libc.mount.return_value = -1
        with mock.patch.object(ns.ctypes, "CDLL", return_value=libc),                 mock.patch.object(ns.ctypes, "get_errno", return_value=errno.EPERM):
            with self.assertRaises(OSError):
                ns.mount_private_proc()

    def test_anchor_pivots_before_worker_privileges_and_exec(self):
        events = []
        def record(name):
            return lambda *args: events.append(name)
        class StopBeforePackage(Exception):
            pass
        status = bytearray(ns.STATUS_SIZE)
        def apt_prepare():
            self.assertEqual(status[2], 1)
            self.assertEqual(status[0], 0)
            events.append("apt-prepare")
        libc = SimpleNamespace(unshare=mock.Mock(side_effect=lambda flags: events.append(("unshare", flags)) or 0))
        with ExitStack() as stack:
            stack.enter_context(mock.patch.object(ns.os, "setsid", side_effect=record("setsid")))
            stack.enter_context(mock.patch.object(ns, "private_stdio", side_effect=record("stdio")))
            stack.enter_context(mock.patch.object(ns, "close_fds_except", side_effect=record("close-fds")))
            stack.enter_context(mock.patch("builtins.open", mock.mock_open(read_data="sl")))
            stack.enter_context(mock.patch.object(ns, "pivot_worker_root", side_effect=record("pivot")))
            stack.enter_context(mock.patch.object(ns.os, "setgroups", side_effect=record("groups")))
            stack.enter_context(mock.patch.object(ns.os, "setgid", side_effect=record("gid")))
            stack.enter_context(mock.patch.object(ns.os, "setuid", side_effect=record("uid")))
            stack.enter_context(mock.patch.object(ns.ctypes, "CDLL", return_value=libc))
            stack.enter_context(mock.patch.object(ns.os, "write"))
            stack.enter_context(mock.patch.object(ns, "read_exact", side_effect=record("go")))
            stack.enter_context(mock.patch.object(ns.os, "fork", return_value=0))
            stack.enter_context(mock.patch.object(ns.os, "close"))
            stack.enter_context(mock.patch.object(ns, "isolate_worker_mounts", side_effect=record("worker-mounts")))
            stack.enter_context(mock.patch.object(ns, "mount_private_ipc", side_effect=record("worker-ipc")))
            stack.enter_context(mock.patch.object(ns, "install_worker_mount_policy", side_effect=record("mount-policy")))
            stack.enter_context(mock.patch.object(ns.os, "chdir"))
            stack.enter_context(mock.patch.object(ns.subprocess, "run", side_effect=lambda argv, **_: events.append(("exec", argv)) or SimpleNamespace(returncode=0)))
            stack.enter_context(mock.patch.object(ns, "prepare_worker_apt", side_effect=apt_prepare))
            stack.enter_context(mock.patch.object(ns, "reinstall_pending", side_effect=StopBeforePackage))
            with self.assertRaises(StopBeforePackage):
                ns.anchor(1000, 1000, 7, 8, status)
        self.assertEqual(events, ["setsid", "stdio", "close-fds", "pivot", "groups", "gid", "uid",
                                  ("unshare", ns.CLONE_NEWUSER | ns.CLONE_NEWPID | ns.CLONE_NEWNET | ns.CLONE_NEWIPC),
                                  "go", "go", "worker-mounts", "worker-ipc", "mount-policy", "close-fds",
                                  *(("exec", argv) for argv in ns.TOOLCHAIN_PROBES), "apt-prepare"])
        self.assertEqual(ns.WORKER_NS_FLAGS & ns.CLONE_NEWNS, 0)
        source = inspect.getsource(ns.main)
        sequence = source[source.index('init_pid = struct.unpack'):]
        self.assertLess(sequence.index('prepare_worker_proc(init_pid, readiness, pid, init_process)'), sequence.index('os.write(go_w, b"x")'))
        self.assertLess(sequence.index('prepare_worker_proc(init_pid, readiness, pid, init_process)'), sequence.index('publish_manifest(init_pid)'))

    def test_trusted_proc_entry_does_not_join_user_and_resets_root(self):
        events = []
        libc = SimpleNamespace(setns=mock.Mock(side_effect=lambda fd, kind: events.append(("setns", fd, kind)) or 0))
        with mock.patch.object(ns.ctypes, "CDLL", return_value=libc), \
                mock.patch.object(ns.os, "fchdir", side_effect=lambda fd: events.append(("fchdir", fd))), \
                mock.patch.object(ns.os, "chroot", side_effect=lambda path: events.append(("chroot", path))), \
                mock.patch.object(ns.os, "chdir", side_effect=lambda path: events.append(("chdir", path))):
            ns.enter_proc_mount_namespaces(7, 8, 9)
        self.assertEqual(events, [("setns", 8, ns.CLONE_NEWNS), ("setns", 9, ns.CLONE_NEWPID),
                                  ("fchdir", 7), ("chroot", "."), ("chdir", "/")])
        for entry in (0, 1):
            results = [0, 0]
            results[entry] = -1
            libc = SimpleNamespace(setns=mock.Mock(side_effect=results))
            with mock.patch.object(ns.ctypes, "CDLL", return_value=libc), \
                    mock.patch.object(ns.ctypes, "get_errno", return_value=errno.EPERM), \
                    mock.patch.object(ns.os, "fchdir") as root:
                with self.assertRaises(OSError) as error:
                    ns.enter_proc_mount_namespaces(7, 8, 9)
                self.assertEqual(error.exception.errno, errno.EPERM)
                root.assert_not_called()

    def test_trusted_proc_helper_forks_after_pid_entry_and_closes_pins_before_mount(self):
        class Exit(BaseException):
            pass
        events = []
        with ExitStack() as stack:
            for name in ("setsid", "close", "fork"):
                stack.enter_context(mock.patch.object(ns.os, name, side_effect=lambda *args, name=name: events.append((name, *args)) or 0))
            stack.enter_context(mock.patch.object(ns, "private_stdio", side_effect=lambda: events.append(("stdio",))))
            stack.enter_context(mock.patch.object(ns, "close_fds_except", side_effect=lambda keep: events.append(("close-fds", keep))))
            stack.enter_context(mock.patch.object(ns, "enter_proc_mount_namespaces", side_effect=lambda *fds: events.append(("enter", *fds))))
            stack.enter_context(mock.patch.object(ns, "mount_private_proc", side_effect=lambda: events.append(("mount",))))
            stack.enter_context(mock.patch.object(ns.os, "_exit", side_effect=lambda code: events.append(("exit", code)) or (_ for _ in ()).throw(Exit())))
            executable = stack.enter_context(mock.patch.object(ns.subprocess, "run"))
            with self.assertRaises(Exit):
                ns.run_private_proc_helper(7, 8, 9, bytearray(ns.STATUS_SIZE))
            executable.assert_not_called()
        self.assertEqual(events, [("setsid",), ("stdio",), ("close-fds", {0, 1, 2, 7, 8, 9}),
                                  ("enter", 7, 8, 9), ("close", 7), ("close", 8), ("close", 9),
                                  ("fork",), ("mount",), ("exit", 0)])

    def test_each_trusted_helper_failure_blocks_release_and_never_executes(self):
        class Exit(BaseException):
            pass
        for name in ("setsid", "private_stdio", "close_fds_except", "enter_proc_mount_namespaces",
                     "close", "fork", "mount_private_proc"):
            status = bytearray(ns.STATUS_SIZE)
            ns.worker_stage(status, "trusted-private-proc")
            with ExitStack() as stack:
                targets = {"setsid": ns.os, "private_stdio": ns, "close_fds_except": ns,
                           "enter_proc_mount_namespaces": ns, "close": ns.os, "fork": ns.os,
                           "mount_private_proc": ns}
                for site, target in targets.items():
                    stack.enter_context(mock.patch.object(target, site,
                        side_effect=OSError(errno.EACCES, 'secret') if site == name else None,
                        return_value=0))
                stack.enter_context(mock.patch.object(ns.os, "_exit", side_effect=Exit))
                executable = stack.enter_context(mock.patch.object(ns.subprocess, "run"))
                with self.assertRaises(Exit):
                    ns.run_private_proc_helper(7, 8, 9, status)
                executable.assert_not_called()
            self.assertEqual(status[0], ord('e'), name)
            self.assertIn('stage=trusted-private-proc errno=13', ns.worker_diagnostic(status))
            self.assertNotIn('secret', ns.worker_diagnostic(status))
        source = inspect.getsource(ns.main)
        sequence = source[source.index('prepare_worker_proc(init_pid, readiness, pid, init_process)'):]
        self.assertLess(sequence.index('os.write(go_w, b"x")'), sequence.index('publish_manifest(init_pid)'))
        self.assertIn('except BaseException as error:', sequence)
        self.assertIn('raise RuntimeError("isolation startup failed;', sequence)
        self.assertNotIn('except BaseException as error:\n        pass', sequence)

    @needs_pidfd
    def test_trusted_proc_parent_pins_reaps_then_releases_fds_and_fails_closed(self):
        for exit_code in (0, 1):
            events = []
            status = bytearray(ns.STATUS_SIZE)
            def opened(path, flags):
                events.append(("open", path, flags))
                return 7 + sum(event[0] == "open" for event in events) - 1
            with mock.patch.object(ns.os, "pidfd_open", return_value=6), \
                    mock.patch.object(ns, "start_time", return_value=100), \
                    mock.patch.object(ns.select, "select", return_value=([], [], [])), \
                    mock.patch.object(ns, "verify_proc_pin_sources"), \
                    mock.patch.object(ns.os, "open", side_effect=opened), \
                    mock.patch.object(ns.os, "fork", return_value=543), \
                    mock.patch.object(ns, "wait_proc_helper", side_effect=lambda owner, timeout: (events.append(("wait", owner["pid"])), owner.update(pid=None, wait_status=exit_code << 8), exit_code << 8)[-1]), \
                    mock.patch.object(ns, "abort_proc_setup") as abort, \
                    mock.patch.object(ns.os, "close", side_effect=lambda fd: events.append(("close", fd))):
                if exit_code:
                    with self.assertRaisesRegex(RuntimeError, "trusted private proc helper failed"):
                        ns.prepare_worker_proc(123, status, 66)
                else:
                    ns.prepare_worker_proc(123, status, 66)
            self.assertEqual([event[1] for event in events if event[0] == "open"],
                             ["/proc/123/root", "/proc/123/ns/mnt", "/proc/123/ns/pid"])
            self.assertEqual(events[-5:], [("wait", 543), ("close", 7), ("close", 8), ("close", 9), ("close", 6)])
            self.assertEqual(status[1], ns.WORKER_STAGES.index("trusted-private-proc"))
            if exit_code:
                self.assertIn("exit=1", ns.worker_diagnostic(status))
                abort.assert_called_once_with({"pid": None, "wait_status": exit_code << 8}, 6, status)
            else:
                abort.assert_not_called()

    @needs_pidfd
    def test_trusted_proc_partial_pin_failure_closes_handles_and_records_errno(self):
        status = bytearray(ns.STATUS_SIZE)
        with mock.patch.object(ns.os, "pidfd_open", return_value=6), \
                mock.patch.object(ns, "start_time", return_value=100), \
                mock.patch.object(ns, "abort_proc_setup") as abort, \
                mock.patch.object(ns.os, "open", side_effect=[7, OSError(errno.EACCES, 'secret')]), \
                mock.patch.object(ns.os, "fork") as fork, \
                mock.patch.object(ns.os, "close") as closed:
            with self.assertRaises(OSError):
                ns.prepare_worker_proc(123, status, 66)
        self.assertEqual(closed.call_args_list, [mock.call(7), mock.call(6)])
        fork.assert_not_called()
        abort.assert_called_once_with(None, None, status)
        self.assertEqual(status[0], ord('e'))
        self.assertIn('stage=trusted-private-proc errno=13', ns.worker_diagnostic(status))
        self.assertNotIn('secret', ns.worker_diagnostic(status))

    @needs_pidfd
    def test_trusted_proc_refuses_dead_or_reused_pid_before_helper_fork(self):
        for stamps, readable in (([100, 101], []), ([100, 100], [6])):
            status = bytearray(ns.STATUS_SIZE)
            with mock.patch.object(ns.os, "pidfd_open", return_value=6), \
                    mock.patch.object(ns, "start_time", side_effect=stamps), \
                    mock.patch.object(ns.select, "select", return_value=(readable, [], [])), \
                    mock.patch.object(ns, "verify_proc_pin_sources"), \
                    mock.patch.object(ns, "abort_proc_setup") as abort, \
                    mock.patch.object(ns.os, "open", side_effect=[7, 8, 9]), \
                    mock.patch.object(ns.os, "fork") as fork, \
                    mock.patch.object(ns.os, "close") as closed:
                with self.assertRaisesRegex(RuntimeError, "worker identity changed"):
                    ns.prepare_worker_proc(123, status, 66)
            fork.assert_not_called()
            abort.assert_called_once_with(None, None, status)
            self.assertEqual(closed.call_args_list, [mock.call(7), mock.call(8), mock.call(9), mock.call(6)])
            self.assertEqual(status[0], ord('e'))
        source = inspect.getsource(ns.run_private_proc_helper)
        self.assertIn('close_fds_except({0, 1, 2, root_fd, mount_fd, pid_fd})', source)
        self.assertNotIn('pidfd_open', source)

    def test_final_worker_mount_clone_requires_worker_pid_private_proc(self):
        libc = SimpleNamespace(unshare=mock.Mock(return_value=0))
        with mock.patch.object(ns.ctypes, "CDLL", return_value=libc), \
                mock.patch.object(ns.os, "getpid", return_value=1), \
                mock.patch.object(ns.os, "readlink", side_effect=["pid:[1]", "pid:[1]", "user:[2]", "user:[2]"]):
            ns.isolate_worker_mounts()
        libc.unshare.assert_called_once_with(ns.CLONE_NEWNS)
        for pid, links in ((2, []), (1, ["pid:[1]", "pid:[99]"]),
                           (1, ["pid:[1]", "pid:[1]", "user:[2]", "user:[99]"])):
            with mock.patch.object(ns.ctypes, "CDLL", return_value=libc), \
                    mock.patch.object(ns.os, "getpid", return_value=pid), \
                    mock.patch.object(ns.os, "readlink", side_effect=links):
                libc.unshare.reset_mock()
                with self.assertRaisesRegex(RuntimeError, "private proc does not refer to the worker"):
                    ns.isolate_worker_mounts()
                libc.unshare.assert_not_called()
        libc.unshare.return_value = -1
        with mock.patch.object(ns.ctypes, "CDLL", return_value=libc), \
                mock.patch.object(ns.ctypes, "get_errno", return_value=errno.EPERM), \
                mock.patch.object(ns.os, "getpid", return_value=1), \
                mock.patch.object(ns.os, "readlink", side_effect=["pid:[1]", "pid:[1]", "user:[2]", "user:[2]"]):
            with self.assertRaises(OSError):
                ns.isolate_worker_mounts()

    def test_worker_mqueue_mount_is_mandatory(self):
        libc = SimpleNamespace(mount=mock.Mock(return_value=0))
        with mock.patch.object(ns.ctypes, "CDLL", return_value=libc), \
                mock.patch.object(ns.os, "makedirs") as makedirs, mock.patch.object(ns.os, "chmod") as chmod:
            ns.mount_private_ipc()
            self.assertEqual([call.args[0] for call in makedirs.call_args_list], ["/dev/shm", "/dev/mqueue"])
            chmod.assert_called_once_with("/dev/shm", 0o1777)
            libc.mount.assert_called_once_with(b"mqueue", b"/dev/mqueue", b"mqueue", 2 | 4 | 8, None)
            libc.mount.return_value = -1
            with mock.patch.object(ns.ctypes, "get_errno", return_value=errno.EPERM):
                with self.assertRaises(OSError):
                    ns.mount_private_ipc()

    def test_recursive_restrictions_set_nodev_nosuid_without_clearing_ro(self):
        calls = []

        def record(dirfd, path, flags, attrs, size):
            value = ctypes.cast(attrs, ctypes.POINTER(ns.MountAttrs)).contents
            calls.append((dirfd, path, flags, value.attr_set, value.attr_clr, size))
            return 0

        call = mock.Mock(side_effect=record)
        with mock.patch.object(ns.ctypes, "CDLL", return_value=SimpleNamespace(mount_setattr=call)):
            ns.restrict_mounts("/workspace")
            ns.restrict_mounts("/skills", readonly=True)
        self.assertEqual(calls, [(-100, b"/workspace", 0x8000, 6, 0, 32),
                                 (-100, b"/skills", 0x8000, 7, 0, 32)])

    def test_recursive_restrictions_fail_closed_when_unsupported(self):
        with mock.patch.object(ns.ctypes, "CDLL", return_value=SimpleNamespace()):
            with self.assertRaisesRegex(RuntimeError, "mount_setattr"):
                ns.restrict_mounts("/workspace")
        call = mock.Mock(return_value=-1)
        with mock.patch.object(ns.ctypes, "CDLL", return_value=SimpleNamespace(mount_setattr=call)), \
                mock.patch.object(ns.ctypes, "get_errno", return_value=errno.ENOSYS):
            with self.assertRaises(OSError) as error:
                ns.restrict_mounts("/workspace")
        self.assertEqual(error.exception.errno, errno.ENOSYS)

    def test_all_shared_mounts_restricted_and_only_safe_devices_bound(self):
        with tempfile.TemporaryDirectory() as merged, mock.patch.object(ns, "MERGED", merged), \
                mock.patch.object(ns, "mount") as mount, \
                mock.patch.object(ns, "restrict_mounts") as restrict, \
                mock.patch.object(ns, "host_shares", return_value=["/data/workspace/share"]), \
                mock.patch.object(ns.os.path, "ismount", return_value=True), \
                mock.patch.object(ns.os.path, "isdir", return_value=True):
            ns.worker_mounts(1000, 1000)
            opts = mount.call_args_list[1].args[4]
            self.assertTrue({"nodev", "nosuid", "userxattr"} <= set(opts.split(",")))
            self.assertEqual(restrict.call_args_list,
                             [mock.call(f"{merged}/data/workspace"), mock.call(f"{merged}/data/uploads"),
                              mock.call(f"{merged}/data/skills", readonly=True)])
            binds = [args.args[1] for args in mount.call_args_list if args.args[0] == "--bind"]
            self.assertEqual(binds, ["/dev/null", "/dev/zero", "/dev/random", "/dev/urandom", "/dev/tty"])
            self.assertFalse(any(args.args[:2] == ("--rbind", "/dev") for args in mount.call_args_list))

    def test_anchor_stdio_and_inherited_directory_fds_are_closed(self):
        r, w = os.pipe()
        directory = os.open("/", os.O_RDONLY | os.O_DIRECTORY)
        pid = os.fork()
        if pid == 0:
            try:
                os.setsid()
                assert os.getsid(0) == os.getpid()
                ns.private_stdio()
                ns.close_fds_except({0, 1, 2, w})
                for fd in (0, 1, 2):
                    info = os.fstat(fd)
                    assert stat.S_ISCHR(info.st_mode) and info.st_rdev == os.makedev(1, 3)
                try:
                    os.fstat(directory)
                except OSError as error:
                    assert error.errno == errno.EBADF
                else:
                    raise AssertionError("outer root FD survives")
                os.write(w, b"1")
                os._exit(0)
            except Exception:
                os._exit(1)
        os.close(w)
        try:
            self.assertEqual(os.read(r, 1), b"1")
        finally:
            os.close(r)
            os.close(directory)
            _, status = os.waitpid(pid, 0)
        self.assertEqual(os.waitstatus_to_exitcode(status), 0)

    def test_anonymous_readiness_distinguishes_failure_and_timeout(self):
        self.assertEqual(ns.wait_ready(bytearray(b"x" + b"\0" * (ns.STATUS_SIZE - 1)), 123, 1), b"x")
        with mock.patch("builtins.open", mock.mock_open(read_data="123 (anchor) Z")):
            with self.assertRaisesRegex(RuntimeError, "worker exited"):
                ns.wait_ready(bytearray(ns.STATUS_SIZE), 123, 1)
        with mock.patch("builtins.open", mock.mock_open(read_data="123 (anchor) S")):
            with self.assertRaisesRegex(RuntimeError, "timed out"):
                ns.wait_ready(bytearray(ns.STATUS_SIZE), 123, 0)


@needs_pidfd
class ProcSetupLiveness(unittest.TestCase):
    def test_helper_wait_is_bounded_and_reaps_without_waiting_for_worker_exec(self):
        with mock.patch.object(ns.os, 'waitpid', side_effect=[(0, 0), (543, 0)]) as waited, \
                mock.patch.object(ns.time, 'monotonic', side_effect=[100, 101]), \
                mock.patch.object(ns.time, 'sleep'):
            self.assertEqual(ns.wait_proc_helper({"pid": 543, "wait_status": None}, 30), 0)
        self.assertEqual(waited.call_args_list, [mock.call(543, os.WNOHANG)] * 2)
        with mock.patch.object(ns.os, 'waitpid', return_value=(0, 0)), \
                mock.patch.object(ns.time, 'monotonic', side_effect=[100, 131]):
            with self.assertRaises(OSError) as error:
                ns.wait_proc_helper({"pid": 543, "wait_status": None}, 30)
        self.assertEqual(error.exception.errno, errno.ETIMEDOUT)

    def test_timeout_and_signal_abort_worker_domain_and_helper_before_releasing_pins(self):
        for fault in (OSError(errno.ETIMEDOUT, 'secret'), RuntimeError('anchor supervisor stopped'), KeyboardInterrupt()):
            status = bytearray(ns.STATUS_SIZE)
            events = []
            with mock.patch.object(ns.os, 'pidfd_open', return_value=6), \
                    mock.patch.object(ns, 'start_time', return_value=100), \
                    mock.patch.object(ns.os, 'open', side_effect=[7, 8, 9]), \
                    mock.patch.object(ns, 'verify_proc_pin_sources'), \
                    mock.patch.object(ns.select, 'select', return_value=([], [], [])), \
                    mock.patch.object(ns.os, 'fork', return_value=543), \
                    mock.patch.object(ns, 'wait_proc_helper', side_effect=fault), \
                    mock.patch.object(ns, 'abort_proc_setup', side_effect=lambda *args: events.append(('abort', *args))) as aborted, \
                    mock.patch.object(ns.os, 'close', side_effect=lambda fd: events.append(('close', fd))), \
                    mock.patch.object(ns.os, 'write') as go, \
                    mock.patch.object(ns, 'publish_manifest') as manifest:
                with self.assertRaises(type(fault)):
                    ns.prepare_worker_proc(123, status, 66)
            aborted.assert_called_once_with({"pid": 543, "wait_status": None}, 6, status)
            self.assertEqual(events[1:], [('close', 7), ('close', 8), ('close', 9), ('close', 6)])
            go.assert_not_called()
            manifest.assert_not_called()
            self.assertEqual(status[0], ord('e'))
            self.assertNotIn('secret', ns.worker_diagnostic(status))

    def test_abort_kills_verified_pid1_and_unreaped_helper_then_reaps_bounded(self):
        status = bytearray(ns.STATUS_SIZE)
        events = []
        helper = {"pid": 543, "wait_status": None}
        with mock.patch.object(ns.signal, 'pidfd_send_signal', side_effect=lambda *args: events.append(('domain', *args))), \
                mock.patch.object(ns.os, 'kill', side_effect=lambda *args: events.append(('helper', *args))), \
                mock.patch.object(ns.os, 'killpg') as group, \
                mock.patch.object(ns, 'wait_proc_helper', side_effect=lambda *args: events.append(('wait', *args)) or 9):
            ns.abort_proc_setup(helper, 6, status)
        self.assertEqual(events, [('domain', 6, signal.SIGKILL), ('helper', 543, signal.SIGKILL),
                                  ('wait', helper, ns.PROC_REAP_TIMEOUT_SECS)])
        group.assert_not_called()
        self.assertIn('exit=-9', ns.worker_diagnostic(status))

    def test_abort_never_ignores_kill_failure_or_an_unreapable_helper(self):
        for fail_kill, fail_reap in ((True, False), (False, True)):
            owner = {"pid": 543, "wait_status": None}
            with mock.patch.object(ns.signal, 'pidfd_send_signal', side_effect=OSError(errno.EPERM, 'no kill') if fail_kill else None), \
                    mock.patch.object(ns.os, 'killpg') as group, mock.patch.object(ns.os, 'kill') as helper, \
                    mock.patch.object(ns, 'wait_proc_helper', side_effect=OSError(errno.ETIMEDOUT, 'no reap') if fail_reap else None, return_value=9) as waited:
                with self.assertRaises(OSError):
                    ns.abort_proc_setup(owner, 6, bytearray(ns.STATUS_SIZE))
            group.assert_not_called()
            helper.assert_called_once_with(543, signal.SIGKILL)
            waited.assert_called_once_with(owner, ns.PROC_REAP_TIMEOUT_SECS)
        source = inspect.getsource(ns.main)
        self.assertIn('reap_owned_child(outer_anchor, os.WNOHANG)', source)
        self.assertNotIn('os.waitpid', source)
        self.assertNotIn('os.kill', source)
        self.assertNotIn('pidfd_send_signal', source)
        self.assertNotIn('os.kill(init_pid,', source)

    def pin_mocks(self, stack, *, replacements=None, stamps=(100, 100), readable=()):
        paths = ['/proc/66/root', '/proc/66/ns/mnt', '/proc/66/ns/user', '/proc/66/ns/pid_for_children',
                 '/proc/123/ns/user', '/proc/self/root', '/proc/self/ns/mnt', '/proc/self/ns/user', '/proc/self/ns/pid']
        descriptors = dict(zip(paths, range(10, 19)))
        inodes = {7: 20, 8: 21, 9: 23, 10: 20, 11: 21, 12: 22, 13: 23, 14: 22,
                  15: 40, 16: 41, 17: 42, 18: 43}
        inodes.update(replacements or {})
        stack.enter_context(mock.patch.object(ns.os, 'pidfd_open', return_value=6))
        stack.enter_context(mock.patch.object(ns, 'start_time', side_effect=stamps))
        stack.enter_context(mock.patch.object(ns.select, 'select', return_value=(list(readable), [], [])))
        opened = stack.enter_context(mock.patch.object(ns.os, 'open', side_effect=lambda path, flags: descriptors[path]))
        stack.enter_context(mock.patch.object(ns.os, 'fstat', side_effect=lambda fd: SimpleNamespace(st_dev=5, st_ino=inodes[fd])))
        closed = stack.enter_context(mock.patch.object(ns.os, 'close'))
        return opened, closed

    def test_pins_match_unreaped_anchor_root_mnt_user_and_pid_for_children(self):
        with ExitStack() as stack:
            opened, closed = self.pin_mocks(stack)
            ns.verify_proc_pin_sources(123, 66, 7, 8, 9)
        self.assertIn(mock.call('/proc/66/ns/pid_for_children', os.O_RDONLY | os.O_CLOEXEC), opened.call_args_list)
        self.assertEqual(closed.call_args_list, [mock.call(fd) for fd in [6, *range(10, 19)]])

    def test_mismatched_or_core_handles_dead_or_reused_anchor_fail_closed(self):
        mismatches = [{7: 50}, {8: 50}, {14: 50}, {9: 50},
                      {7: 40, 10: 40}, {8: 41, 11: 41}, {14: 42, 12: 42}, {9: 43, 13: 43}]
        for replacement in mismatches:
            with self.subTest(replacement=replacement), ExitStack() as stack:
                _, closed = self.pin_mocks(stack, replacements=replacement)
                with self.assertRaisesRegex(RuntimeError, 'do not match isolated trusted anchor'):
                    ns.verify_proc_pin_sources(123, 66, 7, 8, 9)
            self.assertEqual(closed.call_args_list, [mock.call(fd) for fd in [6, *range(10, 19)]])
        for stamps, readable in (((100, 101), ()), ((100, 100), (6,))):
            with ExitStack() as stack:
                self.pin_mocks(stack, stamps=stamps, readable=readable)
                with self.assertRaisesRegex(RuntimeError, 'outer anchor identity changed'):
                    ns.verify_proc_pin_sources(123, 66, 7, 8, 9)

    def test_bad_anchor_pin_binding_never_forks_helper_or_releases_worker(self):
        status = bytearray(ns.STATUS_SIZE)
        with mock.patch.object(ns.os, 'pidfd_open', return_value=6), \
                mock.patch.object(ns, 'start_time', return_value=100), \
                mock.patch.object(ns.os, 'open', side_effect=[7, 8, 9]), \
                mock.patch.object(ns, 'verify_proc_pin_sources', side_effect=RuntimeError('bad identity')), \
                mock.patch.object(ns, 'abort_proc_setup') as abort, \
                mock.patch.object(ns.os, 'close'), mock.patch.object(ns.os, 'fork') as fork, \
                mock.patch.object(ns.os, 'write') as go, mock.patch.object(ns, 'publish_manifest') as manifest:
            with self.assertRaisesRegex(RuntimeError, 'bad identity'):
                ns.prepare_worker_proc(123, status, 66)
        fork.assert_not_called()
        go.assert_not_called()
        manifest.assert_not_called()
        abort.assert_called_once_with(None, None, status)
        self.assertEqual(status[0], ord('e'))


@needs_pidfd
class ProcSetupSignals(unittest.TestCase):
    def test_real_sigterm_and_sigint_immediately_after_normal_and_abort_reap(self):
        real_waitpid, real_kill = os.waitpid, os.kill
        for phase in ('normal', 'abort', 'outer-anchor'):
            for stop in (signal.SIGTERM, signal.SIGINT):
                helper = {"pid": None, "wait_status": None}
                child = os.fork()
                if child == 0:
                    time.sleep(0.03)
                    os._exit(7)
                helper['pid'] = child
                injected = []
                status = bytearray(ns.STATUS_SIZE)
                before_mask = signal.pthread_sigmask(signal.SIG_BLOCK, set())
                prior_handler = signal.getsignal(stop)
                def stopped(*_):
                    raise RuntimeError('actual supervisor stop')
                def reap_then_signal(pid, flags):
                    result = real_waitpid(pid, flags)
                    if result[0] and not injected:
                        self.assertTrue({signal.SIGTERM, signal.SIGINT} <= signal.pthread_sigmask(signal.SIG_BLOCK, set()))
                        injected.append(result)
                        real_kill(os.getpid(), stop)  # Kernel delivery is pending at the ACTUAL reaped-to-clear seam.
                    return result
                signal.signal(stop, stopped)
                try:
                    with mock.patch.object(ns.os, 'waitpid', side_effect=reap_then_signal) as waited, \
                            mock.patch.object(ns.os, 'kill', wraps=real_kill) as killed, \
                            mock.patch.object(ns.os, 'killpg') as group, \
                            mock.patch.object(ns.signal, 'pidfd_send_signal') as domain:
                        with self.assertRaisesRegex(RuntimeError, 'actual supervisor stop'):
                            if phase == 'normal':
                                ns.wait_proc_helper(helper, 2)
                            elif phase == 'outer-anchor':
                                while ns.reap_owned_child(helper, os.WNOHANG) is None:
                                    time.sleep(0.02)
                            else:
                                ns.abort_proc_setup(helper, 6, status)
                        self.assertIsNone(helper['pid'])
                        self.assertEqual(helper['wait_status'], injected[0][1])
                        count = waited.call_count
                        killed_count = killed.call_count
                        ns.abort_proc_setup(helper, 6, status)
                        self.assertEqual(waited.call_count, count, 'already-reaped helper was waited again')
                        self.assertEqual(killed.call_count, killed_count, 'numeric effects occurred after actual reap')
                        self.assertEqual(killed_count, 1 if phase == 'abort' else 0)
                        group.assert_not_called()
                        domain.assert_called_with(6, signal.SIGKILL)
                        self.assertEqual(signal.pthread_sigmask(signal.SIG_BLOCK, set()), before_mask)
                    print(f'ACTUAL_REAP_SIGNAL_GUARD=PASS phase={phase} signal={stop.name}')
                finally:
                    signal.signal(stop, prior_handler)
                    if helper['pid'] is not None:
                        real_kill(helper['pid'], signal.SIGKILL)
                        real_waitpid(helper['pid'], 0)

    def test_real_stop_between_fork_and_publishing_child_ownership_is_fail_closed(self):
        real_fork, real_kill, real_waitpid = os.fork, os.kill, os.waitpid
        for stop in (signal.SIGTERM, signal.SIGINT):
            child_pids = []
            status = bytearray(ns.STATUS_SIZE)
            def fork_then_stop():
                child = real_fork()
                if child == 0:
                    time.sleep(10)
                    os._exit(0)
                child_pids.append(child)
                real_kill(os.getpid(), stop)  # Must stay pending until helper['pid'] is published.
                return child
            def stopped(*_):
                raise RuntimeError('actual fork ownership stop')
            previous = signal.getsignal(stop)
            signal.signal(stop, stopped)
            try:
                with mock.patch.object(ns.os, 'pidfd_open', return_value=6), \
                        mock.patch.object(ns, 'start_time', return_value=100), \
                        mock.patch.object(ns.os, 'open', side_effect=[7, 8, 9]), \
                        mock.patch.object(ns, 'verify_proc_pin_sources'), \
                        mock.patch.object(ns.select, 'select', return_value=([], [], [])), \
                        mock.patch.object(ns.os, 'fork', side_effect=fork_then_stop), \
                        mock.patch.object(ns.signal, 'pidfd_send_signal') as domain, \
                        mock.patch.object(ns.os, 'kill', wraps=real_kill) as killed, \
                        mock.patch.object(ns.os, 'killpg') as group, mock.patch.object(ns.os, 'close'), \
                        mock.patch.object(ns.os, 'write') as go, mock.patch.object(ns, 'publish_manifest') as manifest:
                    with self.assertRaisesRegex(RuntimeError, 'actual fork ownership stop'):
                        ns.prepare_worker_proc(123, status, 66)
                killed.assert_called_once_with(child_pids[0], signal.SIGKILL)
                domain.assert_called_once_with(6, signal.SIGKILL)
                with self.assertRaises(ChildProcessError):
                    real_waitpid(child_pids[0], os.WNOHANG)
                group.assert_not_called()
                go.assert_not_called()
                manifest.assert_not_called()
                print(f'ACTUAL_FORK_OWNERSHIP_GUARD=PASS signal={stop.name}')
            finally:
                signal.signal(stop, previous)
                for child in child_pids:
                    try:
                        alive, _ = real_waitpid(child, os.WNOHANG)
                        if not alive:
                            real_kill(child, signal.SIGKILL)
                            real_waitpid(child, 0)
                    except ChildProcessError:
                        pass

    def test_fork_error_has_no_helper_to_kill_or_wait_and_never_releases_worker(self):
        with mock.patch.object(ns.os, 'pidfd_open', return_value=6), \
                mock.patch.object(ns, 'start_time', return_value=100), \
                mock.patch.object(ns.os, 'open', side_effect=[7, 8, 9]), \
                mock.patch.object(ns, 'verify_proc_pin_sources'), \
                mock.patch.object(ns.select, 'select', return_value=([], [], [])), \
                mock.patch.object(ns.os, 'fork', side_effect=OSError(errno.EAGAIN, 'no fork')), \
                mock.patch.object(ns.signal, 'pidfd_send_signal') as domain, \
                mock.patch.object(ns.os, 'kill') as kill, mock.patch.object(ns.os, 'waitpid') as wait, \
                mock.patch.object(ns.os, 'close'), mock.patch.object(ns.os, 'write') as go, \
                mock.patch.object(ns, 'publish_manifest') as manifest:
            with self.assertRaises(OSError):
                ns.prepare_worker_proc(123, bytearray(ns.STATUS_SIZE), 66)
        domain.assert_called_once_with(6, signal.SIGKILL)
        kill.assert_not_called()
        wait.assert_not_called()
        go.assert_not_called()
        manifest.assert_not_called()


@needs_pidfd
class VerifiedWorkerCleanup(unittest.TestCase):
    def test_invalid_binding_or_dead_reused_candidate_is_closed_but_never_signalled(self):
        cases = [('bad root or namespace', [100], []), ('reused', [100, 101], []), ('dead', [100, 100], [6])]
        for fault, stamps, readable in cases:
            ownership = {"pidfd": None, "verified": False}
            with mock.patch.object(ns.os, 'pidfd_open', return_value=6), \
                    mock.patch.object(ns, 'start_time', side_effect=stamps), \
                    mock.patch.object(ns.os, 'open', side_effect=[7, 8, 9]), \
                    mock.patch.object(ns, 'verify_proc_pin_sources', side_effect=RuntimeError('bad root or namespace') if fault.startswith('bad') else None), \
                    mock.patch.object(ns.select, 'select', return_value=(readable, [], [])), \
                    mock.patch.object(ns.signal, 'pidfd_send_signal') as signalled, \
                    mock.patch.object(ns.os, 'fork') as fork, mock.patch.object(ns.os, 'close') as closed, \
                    mock.patch.object(ns.os, 'write') as go, mock.patch.object(ns, 'publish_manifest') as manifest:
                with self.assertRaises(RuntimeError):
                    ns.prepare_worker_proc(123, bytearray(ns.STATUS_SIZE), 66, ownership)
                self.assertFalse(ownership['verified'])
                self.assertEqual(ownership['pidfd'], 6)
                self.assertEqual(closed.call_args_list, [mock.call(7), mock.call(8), mock.call(9)])
                ns.release_worker_process(ownership)  # EXACT main-finally adapter, not a mocked signal guard.
                ns.release_worker_process(ownership)  # Already-closed ownership cannot act again.
            signalled.assert_not_called()
            closed.assert_called_with(6)
            fork.assert_not_called()
            go.assert_not_called()
            manifest.assert_not_called()
            self.assertIsNone(ownership['pidfd'])

    def test_real_pidfd_candidate_without_binding_remains_alive_but_verified_owner_is_killed(self):
        for verified in (False, True):
            child = os.fork()
            if child == 0:
                time.sleep(10)
                os._exit(0)
            pin = os.pidfd_open(child, 0)
            ownership = {"pidfd": pin, "verified": verified}
            try:
                ns.release_worker_process(ownership)
                self.assertIsNone(ownership['pidfd'])
                if verified:
                    _, result = os.waitpid(child, 0)
                    self.assertEqual(os.waitstatus_to_exitcode(result), -signal.SIGKILL)
                else:
                    self.assertEqual(os.waitpid(child, os.WNOHANG), (0, 0))
                    os.kill(child, signal.SIGKILL)  # TEST owns this unreaped direct child, never the adapter.
                    os.waitpid(child, 0)
                print(f'ACTUAL_VERIFIED_PIDFD_CLEANUP=PASS verified={int(verified)}')
            finally:
                try:
                    dead, _ = os.waitpid(child, os.WNOHANG)
                    if not dead:
                        os.kill(child, signal.SIGKILL)
                        os.waitpid(child, 0)
                except ChildProcessError:
                    pass

    def test_external_owner_is_verified_only_after_all_identity_binding_before_helper_fork(self):
        ownership = {"pidfd": None, "verified": False}
        def bind(*_):
            self.assertFalse(ownership['verified'])
            self.assertEqual(ownership['pidfd'], 6)
        def fork():
            self.assertTrue(ownership['verified'])
            return 543
        def waited(helper, *_):
            helper.update(pid=None, wait_status=0)
            return 0
        with mock.patch.object(ns.os, 'pidfd_open', return_value=6), \
                mock.patch.object(ns, 'start_time', return_value=100), \
                mock.patch.object(ns.os, 'open', side_effect=[7, 8, 9]), \
                mock.patch.object(ns, 'verify_proc_pin_sources', side_effect=bind), \
                mock.patch.object(ns.select, 'select', return_value=([], [], [])), \
                mock.patch.object(ns.os, 'fork', side_effect=fork), \
                mock.patch.object(ns, 'wait_proc_helper', side_effect=waited), \
                mock.patch.object(ns.signal, 'pidfd_send_signal') as signalled, mock.patch.object(ns.os, 'close') as closed:
            ns.prepare_worker_proc(123, bytearray(ns.STATUS_SIZE), 66, ownership)
            self.assertEqual(closed.call_args_list, [mock.call(7), mock.call(8), mock.call(9)])
            signalled.assert_not_called()
            ns.release_worker_process(ownership)
        signalled.assert_called_once_with(6, signal.SIGKILL)
        source = inspect.getsource(ns.main)
        self.assertNotIn('pidfd_open(init_pid', source)
        self.assertIn('prepare_worker_proc(init_pid, readiness, pid, init_process)', source)



class PinnedWorkerNetwork(unittest.TestCase):
    def mocks(self, stack, *, inodes=None, stamps=(100, 200, 100, 200), polls=([], [])):
        paths = ['/proc/123/ns/net', '/proc/123/ns/user', '/proc/66/ns/net', '/proc/66/ns/user',
                 '/proc/self/ns/net', '/proc/self/ns/user']
        descriptors = dict(zip(paths, range(10, 16)))
        identities = {10: 20, 11: 21, 12: 20, 13: 21, 14: 30, 15: 31, 16: 21}
        identities.update(inodes or {})
        stack.enter_context(mock.patch.object(ns.os, 'pidfd_open', return_value=7))
        stack.enter_context(mock.patch.object(ns, 'start_time', side_effect=stamps))
        opened = stack.enter_context(mock.patch.object(ns.os, 'open', side_effect=lambda path, flags: descriptors[path]))
        stack.enter_context(mock.patch.object(ns.os, 'fstat', side_effect=lambda fd: SimpleNamespace(st_dev=5, st_ino=identities[fd])))
        ioctl = stack.enter_context(mock.patch.object(ns.fcntl, 'ioctl', return_value=16))
        stack.enter_context(mock.patch.object(ns.select, 'select', side_effect=[(list(poll), [], []) for poll in polls]))
        closed = stack.enter_context(mock.patch.object(ns.os, 'close'))
        return opened, closed, ioctl

    @needs_pidfd
    def test_network_pins_match_anchor_and_owner_and_exclude_core_with_lifetime_checks(self):
        ownership = {"verified": True, "pidfd": 6, "start_time": 100}
        with ExitStack() as stack:
            opened, closed, ioctl = self.mocks(stack)
            self.assertEqual(ns.pin_worker_network(123, 66, ownership), (10, 11))
        self.assertEqual([call.args[0] for call in opened.call_args_list],
                         ['/proc/123/ns/net', '/proc/123/ns/user', '/proc/66/ns/net', '/proc/66/ns/user',
                          '/proc/self/ns/net', '/proc/self/ns/user'])
        ioctl.assert_called_once_with(10, 0xb701)
        self.assertEqual(closed.call_args_list, [mock.call(fd) for fd in (7, 12, 13, 14, 15, 16)])

    @needs_pidfd
    def test_wrong_net_user_owner_or_core_pins_never_launch_or_release(self):
        bad = [{10: 50}, {11: 50}, {16: 50}, {10: 30, 12: 30}, {11: 31, 13: 31}]
        for replacement in bad:
            control = {"process": None}
            status = bytearray(ns.STATUS_SIZE)
            with ExitStack() as stack:
                _, closed, _ = self.mocks(stack, inodes=replacement)
                launch = stack.enter_context(mock.patch.object(ns.subprocess, 'Popen'))
                pipe = stack.enter_context(mock.patch.object(ns.os, 'pipe'))
                go = stack.enter_context(mock.patch.object(ns.os, 'write'))
                manifest = stack.enter_context(mock.patch.object(ns, 'publish_manifest'))
                with self.assertRaisesRegex(RuntimeError, 'do not match isolated trusted anchor'):
                    ns.configure_worker_network(123, 66, {"verified": True, "pidfd": 6, "start_time": 100}, control, status)
            launch.assert_not_called()
            pipe.assert_not_called()
            go.assert_not_called()
            manifest.assert_not_called()
            self.assertEqual(closed.call_args_list, [mock.call(fd) for fd in (7, 10, 11, 12, 13, 14, 15, 16)])
            self.assertEqual(status[0], ord('e'))

    @needs_pidfd
    def test_dead_or_reused_numeric_worker_and_changed_anchor_never_have_network_effects(self):
        for stamps, polls in (((101,), ()), ((100,), ([6],)),
                               ((100, 200, 101), ([],)), ((100, 200, 100, 201), ([],)),
                               ((100, 200, 100, 200), ([], [6])), ((100, 200, 100, 200), ([], [7]))):
            with ExitStack() as stack:
                _, closed, _ = self.mocks(stack, stamps=stamps, polls=polls)
                launch = stack.enter_context(mock.patch.object(ns.subprocess, 'Popen'))
                go = stack.enter_context(mock.patch.object(ns.os, 'write'))
                with self.assertRaisesRegex(RuntimeError, 'identity changed'):
                    ns.configure_worker_network(123, 66, {"verified": True, "pidfd": 6, "start_time": 100},
                                                {"process": None}, bytearray(ns.STATUS_SIZE))
            launch.assert_not_called()
            go.assert_not_called()
            expected = () if len(stamps) == 1 else (7, 10, 11, 12, 13, 14, 15, 16)
            self.assertEqual(closed.call_args_list, [mock.call(fd) for fd in expected])

    @needs_pidfd
    def test_partial_network_pin_open_and_ioctl_failure_close_every_opened_fd(self):
        for where in ('open', 'ioctl'):
            with ExitStack() as stack:
                _, closed, _ = self.mocks(stack)
                if where == 'open':
                    stack.enter_context(mock.patch.object(ns.os, 'open', side_effect=[10, OSError(errno.EIO, 'open')]))
                else:
                    stack.enter_context(mock.patch.object(ns.fcntl, 'ioctl', side_effect=OSError(errno.ENOTTY, 'ioctl')))
                launch = stack.enter_context(mock.patch.object(ns.subprocess, 'Popen'))
                with self.assertRaises(OSError):
                    ns.configure_worker_network(123, 66, {"verified": True, "pidfd": 6, "start_time": 100},
                                                {"process": None}, bytearray(ns.STATUS_SIZE))
            self.assertEqual(closed.call_args_list, [mock.call(fd) for fd in ((7, 10) if where == 'open' else (7, 10, 11, 12, 13, 14, 15))])
            launch.assert_not_called()

    def test_unverified_candidate_has_no_path_pins_or_slirp_effects(self):
        for ownership in ({"verified": False, "pidfd": 6}, {"verified": True, "pidfd": None}):
            with mock.patch.object(ns.os, 'open') as opened, mock.patch.object(ns.subprocess, 'Popen') as launch:
                with self.assertRaisesRegex(RuntimeError, 'requires verified worker ownership'):
                    ns.configure_worker_network(123, 66, ownership, {"process": None}, bytearray(ns.STATUS_SIZE))
            opened.assert_not_called()
            launch.assert_not_called()

    def test_slirp_uses_only_passed_pinned_paths_and_readiness_before_go(self):
        process = mock.Mock()
        control = {"process": None}
        with mock.patch.object(ns, 'pin_worker_network', return_value=(10, 11)), \
                mock.patch.object(ns.os, 'pipe', return_value=(12, 13)), \
                mock.patch.object(ns.subprocess, 'Popen', return_value=process) as launch, \
                mock.patch.object(ns.os, 'close') as closed, mock.patch.object(ns, 'read_exact') as ready:
            ns.configure_worker_network(123, 66, {"verified": True}, control, bytearray(ns.STATUS_SIZE))
        self.assertEqual(launch.call_args.args[0], ['/usr/bin/slirp4netns', '--configure', '--disable-host-loopback',
                                                  '--netns-type=path', '--userns-path=/proc/self/fd/11',
                                                  '--ready-fd', '13', '/proc/self/fd/10', 'tap0'])
        self.assertEqual(launch.call_args.kwargs['pass_fds'], (10, 11, 13))
        ready.assert_called_once_with(12, 1)
        self.assertEqual(closed.call_args_list, [mock.call(fd) for fd in (13, 10, 11, 12)])
        self.assertIs(control['process'], process)
        source = inspect.getsource(ns.main)
        order = source[source.index('init_pid = struct.unpack'):]
        self.assertLess(order.index('prepare_worker_proc'), order.index('configure_worker_network'))
        self.assertLess(order.index('configure_worker_network'), order.index('os.write(go_w, b"x")'))
        self.assertNotIn('Popen', order)
        self.assertNotIn('str(init_pid)', inspect.getsource(ns.configure_worker_network))

    def test_launch_or_ready_failure_reaps_slirp_and_closes_all_pins_and_pipe_ends(self):
        for fail_launch in (False, True):
            process = mock.Mock()
            control = {"process": None}
            with mock.patch.object(ns, 'pin_worker_network', return_value=(10, 11)), \
                    mock.patch.object(ns.os, 'pipe', return_value=(12, 13)), \
                    mock.patch.object(ns.subprocess, 'Popen', side_effect=OSError(errno.EIO, 'launch') if fail_launch else None, return_value=process), \
                    mock.patch.object(ns.os, 'close') as closed, \
                    mock.patch.object(ns, 'read_exact', side_effect=RuntimeError('ready failure')):
                with self.assertRaises((OSError, RuntimeError)):
                    ns.configure_worker_network(123, 66, {"verified": True}, control, bytearray(ns.STATUS_SIZE))
            self.assertIsNone(control['process'])
            if fail_launch:
                process.terminate.assert_not_called()
                expected = (10, 11, 12, 13)
            else:
                process.terminate.assert_called_once()
                process.wait.assert_called_once_with(timeout=10)
                expected = (13, 10, 11, 12)
            self.assertEqual(closed.call_args_list, [mock.call(fd) for fd in expected])
        process = mock.Mock()
        process.wait.side_effect = [subprocess.TimeoutExpired('slirp', 10), 0]
        control = {"process": process}
        ns.stop_worker_slirp(control)
        process.kill.assert_called_once()
        self.assertEqual(process.wait.call_args_list, [mock.call(timeout=10), mock.call(timeout=ns.PROC_REAP_TIMEOUT_SECS)])
        self.assertIsNone(control['process'])

    def test_actual_stop_at_pin_or_pipe_ownership_transfer_closes_all_new_fds(self):
        real_kill, real_pipe = os.kill, os.pipe
        for stage in ('pins', 'pipe'):
            for stop in (signal.SIGTERM, signal.SIGINT):
                net = os.open('/proc/self/ns/net', os.O_RDONLY | os.O_CLOEXEC)
                user = os.open('/proc/self/ns/user', os.O_RDONLY | os.O_CLOEXEC)
                claimed = [net, user]
                def pin(*_):
                    if stage == 'pins':
                        real_kill(os.getpid(), stop)
                    return net, user
                def pipe():
                    result = real_pipe()
                    claimed.extend(result)
                    if stage == 'pipe':
                        real_kill(os.getpid(), stop)
                    return result
                def stopped(*_):
                    raise RuntimeError('actual network ownership stop')
                previous = signal.getsignal(stop)
                signal.signal(stop, stopped)
                try:
                    with mock.patch.object(ns, 'pin_worker_network', side_effect=pin), \
                            mock.patch.object(ns.os, 'pipe', side_effect=pipe), \
                            mock.patch.object(ns.subprocess, 'Popen') as launch:
                        with self.assertRaisesRegex(RuntimeError, 'actual network ownership stop'):
                            ns.configure_worker_network(123, 66, {"verified": True}, {"process": None}, bytearray(ns.STATUS_SIZE))
                    launch.assert_not_called()
                    for fd in claimed:
                        with self.assertRaises(OSError) as error:
                            os.fstat(fd)
                        self.assertEqual(error.exception.errno, errno.EBADF)
                    print(f'ACTUAL_NETWORK_FD_TRANSFER_GUARD=PASS stage={stage} signal={stop.name}')
                finally:
                    signal.signal(stop, previous)
                    for fd in claimed:
                        try:
                            os.close(fd)
                        except OSError as error:
                            self.assertEqual(error.errno, errno.EBADF)

    def test_actual_subprocess_inherits_namespace_fds_but_not_core_root_and_unmasks_stop(self):
        real_popen = subprocess.Popen
        net = os.open('/proc/self/ns/net', os.O_RDONLY | os.O_CLOEXEC)
        user = os.open('/proc/self/ns/user', os.O_RDONLY | os.O_CLOEXEC)
        core_root = os.open('/', os.O_RDONLY | os.O_DIRECTORY | os.O_CLOEXEC)
        control = {"process": None}
        def launch(command, **kwargs):
            ready = kwargs['pass_fds'][2]
            program = """import os, signal, stat, sys, time
net, user, ready, forbidden = map(int, sys.argv[1:])
assert os.readlink('/proc/self/fd/' + str(net)).startswith('net:[')
assert os.readlink('/proc/self/fd/' + str(user)).startswith('user:[')
assert not ({signal.SIGTERM, signal.SIGINT} & signal.pthread_sigmask(signal.SIG_BLOCK, set()))
try:
    os.fstat(forbidden)
except OSError:
    pass
else:
    raise AssertionError('core root FD leaked')
os.write(ready, b'x'); os.close(ready)
time.sleep(10)
"""
            return real_popen([sys.executable, '-c', program, str(net), str(user), str(ready), str(core_root)], **kwargs)
        try:
            with mock.patch.object(ns, 'pin_worker_network', return_value=(net, user)), \
                    mock.patch.object(ns.subprocess, 'Popen', side_effect=launch):
                ns.configure_worker_network(123, 66, {"verified": True}, control, bytearray(ns.STATUS_SIZE))
            self.assertIsNone(control['process'].poll())
            ns.stop_worker_slirp(control)
            self.assertIsNone(control['process'])
            os.fstat(core_root)
            print('ACTUAL_PINNED_FD_SUBPROCESS=PASS (inheritance/mask only; no namespace-join claim)')
        finally:
            ns.stop_worker_slirp(control)
            os.close(core_root)
            for fd in (net, user):
                try:
                    os.close(fd)
                except OSError as error:
                    self.assertEqual(error.errno, errno.EBADF)



@needs_pidfd
class FullSupervisorCleanup(unittest.TestCase):
    def main_finally_adapter(self):
        # Execute the production main's exact finally body, not an unused helper.
        source = ast.parse(inspect.getsource(ns.main)).body[0]
        final = source.body[-1].finalbody
        function = ast.parse("def finalizer(go_w, ready_r, init_process, outer_anchor, slirp, readiness, setup=None): pass").body[0]
        function.body = final
        module = ast.fix_missing_locations(ast.Module(body=[function], type_ignores=[]))
        scope = dict(vars(ns), progress=None)
        exec(compile(module, '<main-finally>', 'exec'), scope)
        return scope['finalizer']

    def sleepy_child(self):
        pid = os.fork()
        if pid == 0:
            time.sleep(60)
            os._exit(0)
        return pid

    def resources(self, directory):
        worker = self.sleepy_child()
        outer = self.sleepy_child()
        network = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(60)'])
        worker_fd = os.pidfd_open(worker, 0)
        ready_r, ready_w = os.pipe()
        go_r, go_w = os.pipe()
        os.close(ready_w)
        os.close(go_r)
        status = mmap.mmap(-1, ns.STATUS_SIZE)
        manifest = Path(directory) / 'ready.json'
        manifest.write_text('fixture manifest')
        return SimpleNamespace(worker=worker, outer=outer, network=network, worker_fd=worker_fd,
                               go_w=go_w, ready_r=ready_r, status=status, manifest=manifest,
                               init={'pidfd': worker_fd, 'verified': True},
                               anchor={'pid': outer, 'wait_status': None}, slirp={'process': network})

    def finish_surrogates(self, resources):
        # Test-only ownership: these are unreaped DIRECT children of this test.
        for pid in (resources.worker, resources.outer):
            try:
                dead, _ = os.waitpid(pid, os.WNOHANG)
                if not dead:
                    os.kill(pid, signal.SIGKILL)
                    os.waitpid(pid, 0)
            except ChildProcessError:
                pass
        if resources.network.poll() is None:
            resources.network.kill()
            resources.network.wait(timeout=ns.PROC_REAP_TIMEOUT_SECS)
        for fd in (resources.go_w, resources.ready_r, resources.worker_fd):
            try:
                os.close(fd)
            except OSError as error:
                self.assertEqual(error.errno, errno.EBADF)
        resources.status.close()

    def assert_complete(self, resources, events):
        self.assertEqual(events, ['manifest', 'go', 'ready', 'worker', 'outer', 'slirp', 'mapping'])
        self.assertFalse(resources.manifest.exists())
        self.assertIsNone(resources.init['pidfd'])
        self.assertIsNone(resources.anchor['pid'])
        self.assertEqual(os.waitstatus_to_exitcode(resources.anchor['wait_status']), -signal.SIGKILL)
        with self.assertRaises(ChildProcessError):
            os.waitpid(resources.outer, os.WNOHANG)
        self.assertIsNone(resources.slirp['process'])
        self.assertIsNotNone(resources.network.returncode)
        self.assertTrue(resources.status.closed)
        for fd in (resources.go_w, resources.ready_r, resources.worker_fd):
            with self.assertRaises(OSError) as error:
                os.fstat(fd)
            self.assertEqual(error.exception.errno, errno.EBADF)
        deadline = time.monotonic() + ns.PROC_REAP_TIMEOUT_SECS
        while True:
            dead, status = os.waitpid(resources.worker, os.WNOHANG)
            if dead:
                self.assertEqual(os.waitstatus_to_exitcode(status), -signal.SIGKILL)
                break
            self.assertLess(time.monotonic(), deadline, 'verified worker surrogate survived cleanup')
            time.sleep(0.01)

    def instrument(self, stack, resources, events, after, pidfd_after=None):
        original_drop, original_close = ns.drop_pid_file, os.close
        original_release, original_abort, original_stop = ns.release_worker_process, ns.abort_proc_setup, ns.stop_worker_slirp
        original_send = signal.pidfd_send_signal
        stack.enter_context(mock.patch.object(ns, 'PID_FILE', str(resources.manifest)))
        def dropped():
            original_drop()
            events.append('manifest')
            after('manifest')
        def closed(fd):
            original_close(fd)
            phase = {resources.go_w: 'go', resources.ready_r: 'ready'}.get(fd)
            if phase:
                events.append(phase)
                after(phase)
        def released(ownership):
            original_release(ownership)
            events.append('worker')
            after('worker')
        def aborted(*args):
            original_abort(*args)
            events.append('outer')
            after('outer')
        def stopped(control):
            original_stop(control)
            events.append('slirp')
            after('slirp')
        def sent(fd, stop):
            original_send(fd, stop)
            if pidfd_after:
                pidfd_after()
        class Mapping:
            def __getitem__(self, index):
                return resources.status[index]
            def __setitem__(self, index, value):
                resources.status[index] = value
            def close(self):
                resources.status.close()
                events.append('mapping')
                after('mapping')
        for name, action in (('drop_pid_file', dropped), ('release_worker_process', released),
                             ('abort_proc_setup', aborted), ('stop_worker_slirp', stopped)):
            stack.enter_context(mock.patch.object(ns, name, side_effect=action))
        stack.enter_context(mock.patch.object(ns.os, 'close', side_effect=closed))
        stack.enter_context(mock.patch.object(ns.signal, 'pidfd_send_signal', side_effect=sent))
        return Mapping()

    def test_actual_late_and_repeated_stops_at_every_main_finally_phase_complete_transaction(self):
        phases = ('manifest', 'go', 'ready', 'worker', 'outer', 'slirp', 'mapping')
        for stop in (signal.SIGTERM, signal.SIGINT):
            for phase in phases:
                for repeat in (False, True):
                    with self.subTest(signal=stop.name, phase=phase, repeat=repeat), tempfile.TemporaryDirectory() as directory:
                        resources = self.resources(directory)
                        events, pending = [], []
                        previous_handler = signal.getsignal(stop)
                        previous_mask = signal.pthread_sigmask(signal.SIG_BLOCK, set())
                        def shutdown(*_):
                            self.assertTrue(resources.status.closed, 'stop delivered before full cleanup')
                            self.assertEqual(events, list(phases))
                            raise RuntimeError('anchor supervisor stopped')
                        def queue(current):
                            self.assertTrue({signal.SIGTERM, signal.SIGINT} <= signal.pthread_sigmask(signal.SIG_BLOCK, set()))
                            if current == phase or (repeat and current in ('outer', 'slirp', 'mapping')):
                                os.kill(os.getpid(), stop)
                                if repeat:
                                    os.kill(os.getpid(), stop)
                                pending.append(current)
                        signal.signal(stop, shutdown)
                        try:
                            with ExitStack() as stack:
                                mapping = self.instrument(stack, resources, events,
                                                          lambda current: queue(current) if current != 'worker' else None,
                                                          pidfd_after=lambda: queue('worker'))
                                with self.assertRaisesRegex(RuntimeError, '^anchor supervisor stopped$'):
                                    self.main_finally_adapter()(resources.go_w, resources.ready_r, resources.init,
                                                                resources.anchor, resources.slirp, mapping)
                            self.assertIn(phase, pending)
                            self.assertEqual(signal.pthread_sigmask(signal.SIG_BLOCK, set()), previous_mask)
                            self.assert_complete(resources, events)
                            print(f'ACTUAL_MAIN_FINALLY_STOP=PASS phase={phase} signal={stop.name} repeat={int(repeat)} (surrogates)')
                        finally:
                            signal.signal(stop, previous_handler)
                            self.finish_surrogates(resources)

    def test_actual_resource_errors_do_not_skip_later_cleanup_or_disclose_error_text(self):
        for failed in ('manifest', 'go', 'ready', 'worker', 'outer', 'slirp', 'mapping'):
            with self.subTest(failed=failed), tempfile.TemporaryDirectory() as directory:
                resources = self.resources(directory)
                events = []
                def after(phase):
                    if phase == failed:
                        raise OSError(errno.EIO, 'fixture-secret-path-token-cookie')
                try:
                    with ExitStack() as stack:
                        mapping = self.instrument(stack, resources, events, after)
                        with self.assertRaisesRegex(RuntimeError, '^isolation cleanup failed$') as error:
                            self.main_finally_adapter()(resources.go_w, resources.ready_r, resources.init,
                                                        resources.anchor, resources.slirp, mapping)
                    self.assertNotIn('fixture-secret', str(error.exception))
                    self.assertIsNone(error.exception.__cause__)
                    self.assert_complete(resources, events)
                    print(f'ACTUAL_MAIN_FINALLY_ERROR=PASS resource={failed} (fault after completed action)')
                finally:
                    self.finish_surrogates(resources)

    def test_each_failed_resource_is_attempted_and_other_resources_are_not_skipped(self):
        for failed in range(7):
            events = []
            def action(index):
                events.append(index)
                if index == failed:
                    raise RuntimeError('fixture-secret')
            with ExitStack() as stack:
                stack.enter_context(mock.patch.object(ns, 'drop_pid_file', side_effect=lambda: action(0)))
                stack.enter_context(mock.patch.object(ns.os, 'close', side_effect=lambda fd: action(1 if fd == 10 else 2)))
                stack.enter_context(mock.patch.object(ns, 'release_worker_process', side_effect=lambda _: action(3)))
                stack.enter_context(mock.patch.object(ns, 'abort_proc_setup', side_effect=lambda *_: action(4)))
                stack.enter_context(mock.patch.object(ns, 'stop_worker_slirp', side_effect=lambda _: action(5)))
                status = SimpleNamespace(close=lambda: action(6))
                with self.assertRaisesRegex(RuntimeError, '^isolation cleanup failed$'):
                    self.main_finally_adapter()(10, 11, {}, {}, {}, status)
            self.assertEqual(events, list(range(7)))  # Attempted is not falsely counted as completed.

    def test_actual_slirp_terminate_or_wait_failure_still_kills_and_reaps_owned_surrogate(self):
        for failed in ('terminate', 'wait', 'kill'):
            with self.subTest(failed=failed), tempfile.TemporaryDirectory() as directory:
                resources = self.resources(directory)
                events = []
                original_wait, original_kill = resources.network.wait, resources.network.kill
                try:
                    with ExitStack() as stack:
                        mapping = self.instrument(stack, resources, events, lambda _: None)
                        killed = stack.enter_context(mock.patch.object(resources.network, 'kill', wraps=original_kill))
                        if failed == 'terminate':
                            stack.enter_context(mock.patch.object(resources.network, 'terminate', side_effect=OSError(errno.EIO, 'fixture-secret')))
                            waited = stack.enter_context(mock.patch.object(resources.network, 'wait', wraps=original_wait))
                        elif failed == 'wait':
                            stack.enter_context(mock.patch.object(resources.network, 'terminate', side_effect=lambda: None))
                            calls = []
                            def wait(timeout):
                                calls.append(timeout)
                                if len(calls) == 1:
                                    raise OSError(errno.EIO, 'fixture-secret')
                                return original_wait(timeout=timeout)
                            waited = stack.enter_context(mock.patch.object(resources.network, 'wait', side_effect=wait))
                        else:
                            stack.enter_context(mock.patch.object(resources.network, 'terminate', side_effect=OSError(errno.EIO, 'fixture-secret')))
                            def kill():
                                original_kill()
                                raise OSError(errno.EIO, 'fixture-secret')
                            killed.side_effect = kill
                            waited = stack.enter_context(mock.patch.object(resources.network, 'wait', wraps=original_wait))
                        with self.assertRaisesRegex(RuntimeError, '^isolation cleanup failed$'):
                            self.main_finally_adapter()(resources.go_w, resources.ready_r, resources.init,
                                                        resources.anchor, resources.slirp, mapping)
                        killed.assert_called_once()
                        self.assertEqual(waited.call_args_list[-1], mock.call(timeout=ns.PROC_REAP_TIMEOUT_SECS))
                    # Failed slirp adapter did not append its success event, but mapping still closed.
                    self.assertEqual(events, ['manifest', 'go', 'ready', 'worker', 'outer', 'mapping'])
                    self.assertIsNone(resources.slirp['process'])
                    self.assertEqual(resources.network.returncode, -signal.SIGKILL)
                    self.assertTrue(resources.status.closed)
                    for fd in (resources.go_w, resources.ready_r, resources.worker_fd):
                        with self.assertRaises(OSError):
                            os.fstat(fd)
                    print(f'ACTUAL_SLIRP_ABORT_ERROR=PASS phase={failed} (owned surrogate killed/reaped)')
                finally:
                    self.finish_surrogates(resources)


@needs_pidfd
class SupervisorShutdownEntry(unittest.TestCase):
    def production_adapter(self, body, received, stop_signal):
        main = ast.parse(inspect.getsource(ns.main)).body[0]
        state = next(node for node in main.body if isinstance(node, ast.Assign)
                     and any(isinstance(target, ast.Name) and target.id == 'shutdown' for target in node.targets))
        stop = next(node for node in main.body if isinstance(node, ast.FunctionDef) and node.name == 'stop')
        transaction = ast.parse('def transaction(go_w, ready_r, init_process, outer_anchor, slirp, readiness, setup=None): pass').body[0]
        guarded = main.body[-1]
        transaction.body = [ast.Try(body=body, handlers=guarded.handlers, orelse=[], finalbody=guarded.finalbody)]
        scope = dict(vars(ns), progress=None)
        module = ast.fix_missing_locations(ast.Module(body=[state, stop, transaction], type_ignores=[]))
        exec(compile(module, '<production-supervisor-stop-finally>', 'exec'), scope)
        def handler(*args):
            received.append(args[0])
            scope['stop'](*args)  # The unchanged production handler body and state binding.
        signal.signal(stop_signal, handler)
        return scope

    def entry_line(self, function, statement=0):
        source, first = inspect.getsourcelines(function)
        return first + ast.parse(''.join(source)).body[0].body[statement].lineno - 1

    def entry_scenario(self, mode, point, stop_signal, repeat):
        audit = FullSupervisorCleanup()
        received, events = [], []
        previous_handler = signal.getsignal(stop_signal)
        previous_trace = sys.gettrace()
        previous_mask = signal.pthread_sigmask(signal.SIG_BLOCK, set())
        with tempfile.TemporaryDirectory() as directory:
            resources = audit.resources(directory)
            try:
                with ExitStack() as stack:
                    mapping = audit.instrument(stack, resources, events, lambda _: None)
                    main = ast.parse(inspect.getsource(ns.main)).body[0]
                    if mode == 'signal':
                        body = ast.parse('os.kill(os.getpid(), first_signal); effect_after_stop()').body
                    elif mode.startswith('return'):
                        returns = [node.body[-2:] for node in ast.walk(main.body[-1])
                                   if isinstance(node, ast.If) and node.body and isinstance(node.body[-1], ast.Return)]
                        self.assertEqual(len(returns), 4)
                        body = returns[int(mode[-1])]
                        expected = 1 if mode == 'return0' else ns.ANCHOR_RESTART_EXIT
                    elif mode == 'error':
                        body = ast.parse("raise OSError('fixture-secret')").body
                    else:
                        body = ast.parse('raise KeyboardInterrupt()').body
                    scope = self.production_adapter(body, received, stop_signal)
                    scope['first_signal'] = stop_signal
                    effect = mock.Mock()
                    scope['effect_after_stop'] = effect
                    targets = {'function': (ns.cleanup_worker_domain.__code__, self.entry_line(ns.cleanup_worker_domain)),
                               'premask': (ns.hold_shutdown_signals.__wrapped__.__code__, self.entry_line(ns.hold_shutdown_signals.__wrapped__)),
                               'setup': (ns.cleanup_worker_domain.__code__, self.entry_line(ns.cleanup_worker_domain) + 2)}
                    target_code, target_line = targets[point]
                    injected = []
                    def trace(frame, event, _):
                        if event == 'line' and frame.f_code is target_code and frame.f_lineno == target_line:
                            sys.settrace(None)
                            for _ in range(2 if repeat else 1):
                                os.kill(os.getpid(), stop_signal)
                                injected.append(stop_signal)
                        return trace
                    sys.settrace(trace)
                    try:
                        if mode.startswith('return'):
                            self.assertEqual(scope['transaction'](resources.go_w, resources.ready_r, resources.init,
                                                                  resources.anchor, resources.slirp, mapping), expected)
                        elif mode == 'base':
                            with self.assertRaises(KeyboardInterrupt):
                                scope['transaction'](resources.go_w, resources.ready_r, resources.init,
                                                     resources.anchor, resources.slirp, mapping)
                        else:
                            with self.assertRaisesRegex(RuntimeError, '^isolation startup failed;') as error:
                                scope['transaction'](resources.go_w, resources.ready_r, resources.init,
                                                     resources.anchor, resources.slirp, mapping)
                            self.assertNotIn('fixture-secret', str(error.exception))
                    finally:
                        sys.settrace(previous_trace)
                    self.assertTrue(injected, 'production cleanup entry trace point was not reached')
                    self.assertTrue(scope['shutdown']['committed'])
                    effect.assert_not_called()
                    self.assertGreaterEqual(len(received), 2 if mode == 'signal' else 1)
                self.assertEqual(signal.pthread_sigmask(signal.SIG_BLOCK, set()), previous_mask)
                audit.assert_complete(resources, events)
                print(f'ACTUAL_PRODUCTION_SHUTDOWN_ENTRY=PASS path={mode} point={point} signal={stop_signal.name} repeat={int(repeat)} (surrogates)')
            finally:
                sys.settrace(previous_trace)
                signal.signal(stop_signal, previous_handler)
                audit.finish_surrogates(resources)

    def test_first_stop_plus_actual_repeat_at_cleanup_function_entry_before_mask_and_setup(self):
        for stop in (signal.SIGTERM, signal.SIGINT):
            for point in ('function', 'premask', 'setup'):
                for repeat in (False, True):
                    with self.subTest(stop=stop.name, point=point, repeat=repeat):
                        self.entry_scenario('signal', point, stop, repeat)

    def test_normal_return_and_all_exception_exits_commit_before_first_late_stop(self):
        for mode in ('return0', 'return1', 'return2', 'return3', 'error', 'base'):
            for stop in (signal.SIGTERM, signal.SIGINT):
                for point in ('function', 'premask'):
                    with self.subTest(path=mode, stop=stop.name, point=point):
                        self.entry_scenario(mode, point, stop, True)

    def test_first_actual_stop_promptly_interrupts_startup_select_readiness_helper_and_runtime_waits(self):
        audit = FullSupervisorCleanup()
        for phase in ('read', 'ready', 'helper', 'runtime'):
            for stop in (signal.SIGTERM, signal.SIGINT):
                with self.subTest(phase=phase, stop=stop.name), tempfile.TemporaryDirectory() as directory:
                    resources = audit.resources(directory)
                    received, events = [], []
                    previous_handler = signal.getsignal(stop)
                    timer = None
                    block_r, block_w = os.pipe()
                    try:
                        with ExitStack() as stack:
                            mapping = audit.instrument(stack, resources, events, lambda _: None)
                            if phase == 'read':
                                body = ast.parse('read_exact(block_r, 1, 120); effect_after_stop()').body
                            elif phase == 'ready':
                                body = ast.parse('wait_ready(readiness, worker_pid, 120); effect_after_stop()').body
                            elif phase == 'helper':
                                body = ast.parse('wait_proc_helper(outer_anchor, 120); effect_after_stop()').body
                            else:
                                main = ast.parse(inspect.getsource(ns.main)).body[0]
                                statements = main.body[-1].body
                                loop = next(i for i, node in enumerate(statements) if isinstance(node, ast.While))
                                self.assertEqual(statements[loop - 1].targets[0].id, 'watchdog')
                                body = statements[loop - 1:loop + 1]
                            scope = self.production_adapter(body, received, stop)
                            scope.update(block_r=block_r, worker_pid=resources.worker)
                            effect = mock.Mock()
                            scope['effect_after_stop'] = effect
                            go = stack.enter_context(mock.patch.object(ns.os, 'write'))
                            manifest = stack.enter_context(mock.patch.object(ns, 'publish_manifest'))
                            started = time.monotonic()
                            parent = os.getpid()
                            timer = os.fork()
                            if timer == 0:
                                time.sleep(0.05)
                                os.kill(parent, stop)
                                os._exit(0)
                            with self.assertRaisesRegex(RuntimeError, '^isolation startup failed;'):
                                scope['transaction'](resources.go_w, resources.ready_r, resources.init,
                                                     resources.anchor, resources.slirp, mapping)
                            elapsed = time.monotonic() - started
                            self.assertLess(elapsed, 3, 'stop stalled behind the 120-second wait')
                            self.assertEqual(received, [stop])
                            self.assertTrue(scope['shutdown']['committed'])
                            effect.assert_not_called()
                            go.assert_not_called()
                            manifest.assert_not_called()
                        audit.assert_complete(resources, events)
                        print(f'ACTUAL_SUPERVISOR_WAIT_STOP=PASS phase={phase} signal={stop.name} elapsed_ms={int(elapsed * 1000)} no_go=1 no_publish=1')
                    finally:
                        signal.signal(stop, previous_handler)
                        if timer is not None:
                            os.waitpid(timer, 0)
                        os.close(block_r)
                        os.close(block_w)
                        audit.finish_surrogates(resources)


class DomainSetupTransaction(unittest.TestCase):
    def scenario(self, point, stop_signal=None, repeat=False, diagnose_epipe=False):
        # Run production main (not a simplified finalizer). Only prerequisites
        # and namespace work are mocked; its pipes, mmap, fork, handlers,
        # direct-child supervision, signals and finalizer are real.
        prior_handlers = {stop: signal.getsignal(stop) for stop in (signal.SIGTERM, signal.SIGINT)}
        prior_mask = signal.pthread_sigmask(signal.SIG_BLOCK, set())
        actual_open, actual_pipe, actual_fork = os.open, os.pipe, os.fork
        actual_signal, actual_mmap = signal.signal, mmap.mmap
        actual_close, actual_write = os.close, os.write
        # Test-only independent handshake: never uses the ready/control pipe
        # which production shutdown closes before killing the outer child.
        handshake = actual_mmap(-1, 1)
        diagnosis_gate = actual_pipe() if diagnose_epipe else None
        diagnosis = {"ready_fd": None, "status": None, "errno": None}
        fds, mappings, children, injected, waits, alive_checks = [], [], [], [], [], []
        pipe_count = 0
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory) / 'root'
            manifest = Path(directory) / 'manifest'
            def inject(current):
                if current == point and stop_signal is not None:
                    self.assertTrue({signal.SIGTERM, signal.SIGINT} <= signal.pthread_sigmask(signal.SIG_BLOCK, set()))
                    for _ in range(2 if repeat else 1):
                        os.kill(os.getpid(), stop_signal)
                        injected.append(current)
            def opened(path, *args):
                if path == '/run/saturn-agent-ns.lock':
                    fd = actual_open(str(Path(directory) / 'lock'), *args)
                    fds.append(fd)
                    return fd
                return actual_open(path, *args)
            def registered(stop, handler):
                result = actual_signal(stop, handler)
                if stop == signal.SIGTERM:
                    inject('registration')  # Before INT registration, within the real protected try.
                return result
            def piped():
                nonlocal pipe_count
                pipe_count += 1
                if point == f'pipe{pipe_count}-error':
                    raise OSError(errno.EMFILE, 'fixture-secret-path-token')
                pair = actual_pipe()
                fds.extend(pair)
                inject(f'pipe{pipe_count}')  # After actual acquisition, BEFORE caller stores owners.
                return pair
            def mapped(*args):
                if point == 'mmap-error':
                    raise OSError(errno.ENOMEM, 'fixture-secret-path-token')
                mapping = actual_mmap(*args)
                mappings.append(mapping)
                inject('mmap')
                return mapping
            def forked():
                if point == 'fork-error':
                    raise OSError(errno.EAGAIN, 'fixture-secret-path-token')
                child = actual_fork()
                if child:
                    children.append(child)
                    inject('fork')  # After REAL fork, BEFORE pid and direct ownership STORE.
                return child
            def child(uid, gid, ready_w, go_r, status):
                reset = (signal.getsignal(signal.SIGTERM) == signal.SIG_DFL
                         and signal.getsignal(signal.SIGINT) == signal.SIG_DFL
                         and signal.pthread_sigmask(signal.SIG_BLOCK, set()) == prior_mask)
                handshake[0] = 1 if reset else 2
                if point == 'child-reset':
                    # Positive read/write proof remains separate and strict.
                    os.write(ready_w, b'1' if reset else b'0')
                elif diagnose_epipe:
                    # Controlled OLD-fixture schedule: write only after the
                    # production parent has closed the last ready reader.
                    if not select.select([diagnosis_gate[0]], [], [], 2)[0]:
                        raise AssertionError('controlled old write gate timed out')
                    self.assertEqual(os.read(diagnosis_gate[0], 1), b'x')
                    os.write(ready_w, b'1' if reset else b'0')
                # Shutdown surrogate has NO ready write and never returns on
                # its own. SIGKILL is required, not an accepted natural exit.
                while True:
                    signal.pause()
            def first_wait(fd, count):
                waits.append(fd)
                if point == 'child-reset':
                    self.assertEqual(ns.read_exact_original(fd, count, timeout=2), b'1')
                raise RuntimeError('fixture stop before map/go')
            effects = {}
            owners = []
            cleanup, abort = ns.cleanup_worker_domain, ns.abort_proc_setup
            def closed(fd):
                actual_close(fd)
                if diagnose_epipe and fd == diagnosis['ready_fd']:
                    actual_write(diagnosis_gate[1], b'x')
            def aborted(*args):
                if diagnose_epipe and args[0] is not None and args[0]['pid'] is not None:
                    deadline = time.monotonic() + 2
                    while diagnosis['status'][0] != ord('e'):
                        self.assertLess(time.monotonic(), deadline, 'old surrogate did not record write failure')
                        time.sleep(0.001)
                    diagnosis['errno'] = struct.unpack('!I', bytes(diagnosis['status'][4:8]))[0]
                    self.assertEqual(diagnosis['errno'], errno.EPIPE)
                    # Wait for the natural exit WITHOUT consuming ownership.
                    # Error publication precedes _exit, so a check of errno
                    # alone would leave a second artificial kill/exit race.
                    dead = os.pidfd_open(args[0]['pid'], 0)
                    try:
                        self.assertTrue(select.select([dead], [], [], 2)[0], 'controlled old child did not exit')
                    finally:
                        actual_close(dead)
                return abort(*args)
            def finalized(*args):
                owners.append(args)
                pin = None
                try:
                    if children:
                        pin = os.pidfd_open(args[3]['pid'], 0)
                        deadline = time.monotonic() + 2
                        while handshake[0] == 0:
                            self.assertFalse(select.select([pin], [], [], 0)[0], 'surrogate exited before handshake')
                            self.assertLess(time.monotonic(), deadline, 'surrogate lifetime handshake timed out')
                            time.sleep(0.001)
                        self.assertEqual(handshake[0], 1, 'production child did not reset handlers/mask')
                        self.assertFalse(select.select([pin], [], [], 0)[0], 'surrogate is not live before cleanup')
                        alive_checks.append(args[3]['pid'])
                    diagnosis['ready_fd'], diagnosis['status'] = args[1], args[5]
                finally:
                    # Even failed test diagnostics must not bypass production
                    # cleanup of the actual owned main-domain resources.
                    try:
                        cleanup(*args)
                    finally:
                        if pin is not None:
                            actual_close(pin)
            try:
                with ExitStack() as stack:
                    for name, value in (('ROOT', str(root)), ('UPPER', str(root / 'upper')),
                                        ('WORK', str(root / 'work')), ('MERGED', str(root / 'merged')),
                                        ('PID_FILE', str(manifest))):
                        stack.enter_context(mock.patch.object(ns, name, value))
                    for name in ('reexec_scrubbed', 'log_core_credentials', 'ensure_core_tun',
                                 'sanitize_root', 'require_overlay_backing', 'mount', 'worker_mounts',
                                 'pending_restore_snapshot'):
                        stack.enter_context(mock.patch.object(ns, name))
                    stack.enter_context(mock.patch.object(ns, 'anchor_alive', return_value=False))
                    # Startup refuses an agent that shares the core's own uid or gid.
                    stack.enter_context(mock.patch.object(ns, 'agent_ids',
                                                          return_value=(os.getuid() + 1, os.getgid() + 1)))
                    stack.enter_context(mock.patch.object(ns.shutil, 'which', return_value='/usr/bin/slirp4netns'))
                    stack.enter_context(mock.patch.object(ns, 'reinstall_exhausted', return_value=False))
                    stack.enter_context(mock.patch.object(ns, 'userns_available', return_value=True))
                    stack.enter_context(mock.patch.object(ns, 'build_base', return_value=True))
                    stack.enter_context(mock.patch.object(ns.os, 'lchown'))
                    stack.enter_context(mock.patch.object(ns.ctypes, 'CDLL', return_value=SimpleNamespace(unshare=lambda _: 0)))
                    stack.enter_context(mock.patch.object(ns.os, 'open', side_effect=opened))
                    stack.enter_context(mock.patch.object(ns.os, 'close', side_effect=closed))
                    stack.enter_context(mock.patch.object(ns, 'abort_proc_setup', side_effect=aborted))
                    stack.enter_context(mock.patch.object(ns.signal, 'signal', side_effect=registered))
                    stack.enter_context(mock.patch.object(ns.os, 'pipe', side_effect=piped))
                    stack.enter_context(mock.patch.object(ns.mmap, 'mmap', side_effect=mapped))
                    stack.enter_context(mock.patch.object(ns.os, 'fork', side_effect=forked))
                    stack.enter_context(mock.patch.object(ns, 'run_anchor_child', side_effect=child))
                    stack.enter_context(mock.patch.object(ns, 'read_exact_original', ns.read_exact, create=True))
                    stack.enter_context(mock.patch.object(ns, 'read_exact', side_effect=first_wait))
                    stack.enter_context(mock.patch.object(ns, 'cleanup_worker_domain', side_effect=finalized))
                    for name in ('prepare_worker_proc', 'configure_worker_network', 'publish_manifest'):
                        effects[name] = stack.enter_context(mock.patch.object(ns, name))
                    effects['go'] = stack.enter_context(mock.patch.object(ns.os, 'write', wraps=ns.os.write))
                    started = time.monotonic()
                    with self.assertRaisesRegex(RuntimeError, '^isolation startup failed;') as error:
                        ns.main()
                    self.assertLess(time.monotonic() - started, ns.PROC_REAP_TIMEOUT_SECS + 1)
                    self.assertNotIn('fixture-secret', str(error.exception))
                    self.assertIsNone(error.exception.__cause__)
                    for effect in effects.values():
                        effect.assert_not_called()
                self.assertEqual(len(owners), 1, 'whole production main finally must run exactly once')
                self.assertIsNone(owners[0][2]['pidfd'])
                self.assertIsNone(owners[0][3]['pid'])
                for pid in children:
                    # Natural exit1 is accepted ONLY in the dedicated measured
                    # EPIPE negative; live shutdown positives still require KILL.
                    expected_exit = 1 if diagnose_epipe else -signal.SIGKILL
                    self.assertEqual(os.waitstatus_to_exitcode(owners[0][3]['wait_status']), expected_exit)
                    with self.assertRaises(ChildProcessError):
                        os.waitpid(pid, os.WNOHANG)
                self.assertEqual(alive_checks, children, 'every actual child must be live before cleanup')
                if diagnose_epipe:
                    self.assertEqual(diagnosis['errno'], errno.EPIPE)
                    print(f'CONTROLLED_OLD_FIXTURE_CAUSE=CONFIRMED signal={stop_signal.name} parent_read_closed_before_child_write=1 actual_errno=32 actual_child_exit=1 original_main_catch=1')
                for fd in fds:
                    with self.assertRaises(OSError) as error:
                        os.fstat(fd)
                    self.assertEqual(error.exception.errno, errno.EBADF)
                for mapping in mappings:
                    self.assertTrue(mapping.closed)
                self.assertFalse(manifest.exists())
                self.assertEqual(signal.pthread_sigmask(signal.SIG_BLOCK, set()), prior_mask)
                if stop_signal is not None:
                    self.assertEqual(len(injected), 2 if repeat else 1)
                    self.assertFalse(waits, 'first observed stop must not start mapping/go/publication')
                else:
                    self.assertEqual(bool(waits), point == 'child-reset')
                print(f'ACTUAL_FULL_MAIN_SETUP=PASS point={point} signal={stop_signal.name if stop_signal else "none"} repeat={int(repeat)} owned_child_live_before_cleanup={int(bool(alive_checks))} owned_child_reaped={int(bool(children))} lifetime_mode={"controlled-old-epipe" if diagnose_epipe else "strict-kill"} (surrogate/preflight mocked)')
            finally:
                for stop, handler in prior_handlers.items():
                    actual_signal(stop, handler)
                # Only these REAL direct children are test-owned. Production
                # must already have reaped them; fallback is test containment.
                for pid in children:
                    try:
                        dead, _ = os.waitpid(pid, os.WNOHANG)
                        if not dead:
                            os.kill(pid, signal.SIGKILL)
                            os.waitpid(pid, 0)
                    except ChildProcessError:
                        pass
                for fd in fds:
                    try:
                        os.close(fd)
                    except OSError:
                        pass
                for mapping in mappings:
                    mapping.close()
                handshake.close()
                if diagnosis_gate is not None:
                    for fd in diagnosis_gate:
                        actual_close(fd)

    @needs_pidfd
    def test_controlled_old_ready_write_after_parent_close_records_epipe_and_natural_exit(self):
        # Historical CI child cause was not logged. This proves the exact
        # fixture failure class without retroactively claiming that cause.
        for stop in (signal.SIGTERM, signal.SIGINT):
            with self.subTest(signal=stop.name):
                self.scenario('pipe2', stop, False, diagnose_epipe=True)

    @needs_pidfd
    def test_actual_first_stop_during_registration_and_resource_return_before_owned_publication(self):
        for stop in (signal.SIGTERM, signal.SIGINT):
            for point in ('registration', 'pipe1', 'pipe2', 'mmap', 'fork'):
                for repeat in (False, True):
                    with self.subTest(signal=stop.name, point=point, repeat=repeat):
                        self.scenario(point, stop, repeat)

    def test_partial_setup_errors_cleanup_none_and_every_acquired_fd_without_go(self):
        for point in ('pipe1-error', 'pipe2-error', 'mmap-error', 'fork-error'):
            with self.subTest(point=point):
                self.scenario(point)

    def test_partial_setup_finalizer_attempts_all_extra_fds_even_if_one_close_fails(self):
        for failed in ('ready_w', 'go_r', 'lock'):
            with self.subTest(failed=failed), tempfile.TemporaryDirectory() as directory:
                read_r, ready_w = os.pipe()
                go_r, go_w = os.pipe()
                lock = os.open(str(Path(directory) / 'lock'), os.O_CREAT | os.O_RDWR, 0o600)
                os.close(read_r)
                os.close(go_w)
                setup = {'ready_w': ready_w, 'go_r': go_r, 'lock': lock}
                events = []
                actual_close = os.close
                def closed(fd):
                    actual_close(fd)
                    events.append(fd)
                    if fd == setup[failed]:
                        raise OSError(errno.EIO, 'fixture-secret')
                with mock.patch.object(ns, 'PID_FILE', str(Path(directory) / 'manifest')), \
                     mock.patch.object(ns.os, 'close', side_effect=closed):
                    with self.assertRaisesRegex(RuntimeError, '^isolation cleanup failed$') as error:
                        ns.cleanup_worker_domain(None, None, {'pidfd': None, 'verified': False},
                                                 {'pid': None, 'wait_status': None}, {'process': None}, None, setup)
                    self.assertNotIn('fixture-secret', str(error.exception))
                self.assertEqual(events, [ready_w, go_r, lock])
                for fd in setup.values():
                    with self.assertRaises(OSError) as error:
                        os.fstat(fd)
                    self.assertEqual(error.exception.errno, errno.EBADF)
                print(f'ACTUAL_PARTIAL_SETUP_CLEANUP=PASS failure={failed} (fault after completed close)')

    @needs_pidfd
    def test_actual_child_resets_supervisor_handlers_and_mask_before_anchor_execution(self):
        self.scenario('child-reset')


class AnchorStop(Exception):
    pass


def run_anchor_through_sanity(run):
    """Drive the real anchor() to its toolchain check, with run as subprocess.run."""
    status = bytearray(ns.STATUS_SIZE)
    def stop(code):
        raise AnchorStop(code)
    with ExitStack() as stack:
        for name in ("private_stdio", "close_fds_except", "pivot_worker_root", "read_exact",
                     "isolate_worker_mounts", "mount_private_ipc", "install_worker_mount_policy"):
            stack.enter_context(mock.patch.object(ns, name))
        for name in ("setsid", "setgroups", "setgid", "setuid", "write", "close", "chdir"):
            stack.enter_context(mock.patch.object(ns.os, name))
        stack.enter_context(mock.patch.object(ns.os, "fork", return_value=0))
        stack.enter_context(mock.patch.dict(ns.os.environ))
        stack.enter_context(mock.patch("builtins.open", mock.mock_open(read_data="")))
        stack.enter_context(mock.patch.object(ns.ctypes, "CDLL",
                                              return_value=SimpleNamespace(unshare=mock.Mock(return_value=0))))
        stack.enter_context(mock.patch.object(ns.subprocess, "run", side_effect=run))
        stack.enter_context(mock.patch.object(ns.os, "_exit", side_effect=stop))
        stack.enter_context(mock.patch.object(ns, "prepare_worker_apt", side_effect=AnchorStop("healthy")))
        try:
            ns.anchor(1000, 1000, 7, 8, status)
        except AnchorStop as stopped:
            return status, stopped.args[0]
    raise AssertionError("anchor neither failed its toolchain nor reached package setup")


class ToolchainSanity(unittest.TestCase):
    def test_exec_error_at_sanity_marks_a_corrupt_layer_for_the_wipe(self):
        # The incident: exec of a deleted /bin/true raised instead of exiting.
        status, code = run_anchor_through_sanity(mock.Mock(side_effect=FileNotFoundError(errno.ENOENT, "x")))
        self.assertEqual((bytes(status[:1]), code), (b"b", 13))
        self.assertEqual(ns.wait_ready(status, 123, 1), b"b")

    def test_any_failing_or_hung_launcher_is_a_corrupt_layer(self):
        failures = {"exit": lambda argv: SimpleNamespace(returncode=1),
                    "timeout": lambda argv: (_ for _ in ()).throw(subprocess.TimeoutExpired(argv, 1)),
                    "exec": lambda argv: (_ for _ in ()).throw(PermissionError(errno.EACCES, "x"))}
        for broken in ns.TOOLCHAIN_PROBES:
            for kind, fail in failures.items():
                with self.subTest(probe=broken, failure=kind):
                    def run(argv, **kwargs):
                        self.assertEqual(kwargs, {"timeout": ns.PROBE_TIMEOUT_SECS})
                        return fail(argv) if argv == broken else SimpleNamespace(returncode=0)
                    status, code = run_anchor_through_sanity(run)
                    self.assertEqual((bytes(status[:1]), code), (b"b", 13))

    def test_healthy_toolchain_runs_every_launcher_then_continues_to_packages(self):
        calls = []
        status, stopped = run_anchor_through_sanity(lambda argv, **_: calls.append(argv) or SimpleNamespace(returncode=0))
        self.assertEqual(stopped, "healthy")
        self.assertEqual(status[0], 0)
        self.assertEqual(calls, list(ns.TOOLCHAIN_PROBES))

    def test_probes_cover_the_launchers_the_runtime_execs_in_the_worker(self):
        runtime = (SCRIPT.parents[1] / "saturn/src/tools/agent_ns.rs").read_text()
        for launcher in ("/usr/bin/env", "/bin/bash"):
            self.assertIn(f'Path::new("{launcher}")', runtime)
            self.assertIn(launcher, [argv[0] for argv in ns.TOOLCHAIN_PROBES])
        self.assertIn(("/bin/bash", "-c", "true"), ns.TOOLCHAIN_PROBES)

    def test_real_missing_failing_or_hung_executables_are_unhealthy_not_errors(self):
        with tempfile.TemporaryDirectory() as directory:
            cases = (((sys.executable, "-c", "pass"),), True), \
                (((sys.executable, "-c", "pass"), (os.path.join(directory, "missing"),)), False), \
                (((sys.executable, "-c", "raise SystemExit(3)"),), False), \
                (((sys.executable, "-c", "import time; time.sleep(30)"),), False)
            for probes, healthy in cases:
                with self.subTest(probes=probes), mock.patch.object(ns, "TOOLCHAIN_PROBES", probes), \
                        mock.patch.object(ns, "PROBE_TIMEOUT_SECS", 0.5):
                    started = time.monotonic()
                    self.assertIs(ns.toolchain_healthy(), healthy)
                    self.assertLess(time.monotonic() - started, 10)


class ProtectedScrub(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.base, self.upper = self.root / "base", self.root / "upper"
        self.base.mkdir()
        self.upper.mkdir()
        stack = ExitStack()
        self.addCleanup(stack.close)
        stack.enter_context(mock.patch.object(ns, "BASE", str(self.base)))
        stack.enter_context(mock.patch.object(ns, "UPPER", str(self.upper)))
        self.logged = stack.enter_context(mock.patch.object(ns, "log"))

    def messages(self):
        return "\n".join(call.args[0] for call in self.logged.call_args_list)

    def files(self, layer, *paths, text="x"):
        for path in paths:
            (layer / path).parent.mkdir(parents=True, exist_ok=True)
            (layer / path).write_text(text)

    def link(self, layer, path, target):
        (layer / path).parent.mkdir(parents=True, exist_ok=True)
        os.symlink(target, layer / path)

    def whiteout(self, path, layer=None):
        target = (layer or self.upper) / path
        target.parent.mkdir(parents=True, exist_ok=True)
        os.mknod(target, stat.S_IFCHR | 0o600, 0)

    def opaque(self, path, layer=None):
        target = (layer or self.upper) / path
        target.mkdir(parents=True, exist_ok=True)
        os.setxattr(target, "user.overlay.opaque", b"y")

    def merged_usr_base(self):
        for name in ("bin", "sbin", "lib", "lib64"):
            self.link(self.base, name, f"usr/{name}")
        self.files(self.base, "usr/bin/true", "usr/bin/env", "usr/bin/bash", "usr/bin/sh",
                   "usr/sbin/nologin", "usr/lib/x86_64-linux-gnu/libc.so.6",
                   "usr/lib64/ld-linux-x86-64.so.2", "usr/include/stdio.h", "usr/games/sl", "etc/hostname")

    def lookup(self, parts):
        base_visible = True
        for depth in range(1, len(parts) + 1):
            upper, base = self.upper.joinpath(*parts[:depth]), self.base.joinpath(*parts[:depth])
            last = depth == len(parts)
            if os.path.lexists(upper):
                info = os.lstat(upper)
                if stat.S_ISCHR(info.st_mode) and info.st_rdev == 0:
                    return None
                if last:
                    return upper
                if not stat.S_ISDIR(info.st_mode):
                    return None
                try:
                    base_visible = base_visible and os.getxattr(upper, "user.overlay.opaque") != b"y"
                except OSError:
                    pass
            elif not base_visible or not os.path.lexists(base):
                return None
            elif last:
                return base
        return None

    def resolve(self, path):
        """The layer file an overlay of upper on base shows at an absolute path."""
        parts, done = [part for part in path.split("/") if part], []
        for _ in range(64):
            if not parts:
                return self.lookup(done) if done else None
            found = self.lookup(done + [parts[0]])
            if found is None:
                return None
            if found.is_symlink():
                target = os.readlink(found)
                parts = [part for part in target.split("/") if part] + parts[1:]
                if target.startswith("/"):
                    done = []
            else:
                done.append(parts.pop(0))
        raise AssertionError("symlink loop")

    def test_incident_layout_recovers_every_runtime_launcher(self):
        self.merged_usr_base()
        for name in ("bin", "lib", "lib64", "include", "games"):
            self.whiteout(f"usr/{name}")
        self.whiteout("etc/hostname")
        self.files(self.upper, "usr/local/bin/agent-tool")
        launchers = [argv[0] for argv in ns.TOOLCHAIN_PROBES]
        self.assertEqual([self.resolve(path) for path in launchers], [None] * len(launchers))
        self.assertEqual(ns.scrub_protected_deletions(), 5)
        for path in launchers:
            self.assertEqual(self.resolve(path), self.base / "usr/bin" / os.path.basename(path))
        self.assertEqual(self.resolve("/lib64/ld-linux-x86-64.so.2"), self.base / "usr/lib64/ld-linux-x86-64.so.2")
        self.assertEqual(self.resolve("/usr/include/stdio.h"), self.base / "usr/include/stdio.h")
        self.assertTrue((self.upper / "usr/local/bin/agent-tool").is_file())
        self.assertTrue(ns.is_whiteout(os.lstat(self.upper / "etc/hostname")), "only system roots revert")
        self.assertIn("reverted 5 agent deletions under protected system roots", self.messages())

    def test_incident_boot_reaches_readiness_after_the_scrub(self):
        self.merged_usr_base()
        for name in ("bin", "lib", "lib64"):
            self.whiteout(f"usr/{name}")
        def run(argv, **_):
            if self.resolve(argv[0]) is None:
                raise FileNotFoundError(errno.ENOENT, "missing")
            return SimpleNamespace(returncode=0)
        status, code = run_anchor_through_sanity(run)
        self.assertEqual((bytes(status[:1]), code), (b"b", 13))
        ns.scrub_protected_deletions()
        status, stopped = run_anchor_through_sanity(run)
        self.assertEqual((status[0], stopped), (0, "healthy"))

    def test_opaque_markers_are_stripped_only_over_base_directories(self):
        self.files(self.base, "usr/lib/libc.so.6", "usr/lib/python3/os.py")
        self.opaque("usr/lib")
        self.opaque("usr/lib/python3")
        self.opaque("usr/agent-dir")
        self.files(self.upper, "usr/lib/agent.so")
        self.assertIsNone(self.resolve("/usr/lib/libc.so.6"))
        self.assertEqual(ns.scrub_protected_deletions(), 2)
        for path in ("usr/lib", "usr/lib/python3"):
            with self.assertRaises(OSError) as error:
                os.getxattr(self.upper / path, "user.overlay.opaque")
            self.assertEqual(error.exception.errno, errno.ENODATA)
        self.assertEqual(os.getxattr(self.upper / "usr/agent-dir", "user.overlay.opaque"), b"y")
        self.assertEqual(self.resolve("/usr/lib/libc.so.6"), self.base / "usr/lib/libc.so.6")
        self.assertEqual(self.resolve("/usr/lib/python3/os.py"), self.base / "usr/lib/python3/os.py")
        self.assertEqual(self.resolve("/usr/lib/agent.so"), self.upper / "usr/lib/agent.so")

    def test_installs_and_upgrades_are_kept(self):
        self.files(self.base, "usr/bin/true", "usr/share/doc/pkg/README", text="base")
        self.files(self.upper, "usr/bin/true", "usr/bin/new-tool", text="agent")
        self.link(self.upper, "usr/share/doc/pkg", "other-pkg")
        self.whiteout("usr/share/doc/agent-only")
        self.assertEqual(ns.scrub_protected_deletions(), 0)
        self.assertEqual((self.upper / "usr/bin/true").read_text(), "agent")
        self.assertTrue((self.upper / "usr/bin/new-tool").is_file())
        self.assertEqual(os.readlink(self.upper / "usr/share/doc/pkg"), "other-pkg")
        self.assertTrue(ns.is_whiteout(os.lstat(self.upper / "usr/share/doc/agent-only")))
        self.logged.assert_not_called()

    def test_top_level_entries_standing_in_for_base_entries_are_removed(self):
        self.merged_usr_base()
        self.files(self.upper, "bin/planted")
        self.link(self.upper, "lib64", "/elsewhere")
        self.link(self.upper, "lib", "usr/lib")
        self.whiteout("sbin")
        self.link(self.upper, "libx32", "usr/libx32")
        self.assertEqual(ns.scrub_protected_deletions(), 3)
        for name in ("bin", "lib64", "sbin"):
            self.assertFalse(os.path.lexists(self.upper / name), name)
        self.assertEqual(os.readlink(self.upper / "lib"), "usr/lib")
        self.assertEqual(os.readlink(self.upper / "libx32"), "usr/libx32", "not in base: an install")
        self.files(self.base, "usr/libexec/x")
        self.files(self.upper, "usr")
        self.assertEqual(ns.scrub_protected_deletions(), 1)
        self.assertEqual(self.resolve("/usr/libexec/x"), self.base / "usr/libexec/x")

    def test_symlinks_in_the_agent_layer_are_never_followed(self):
        self.merged_usr_base()
        with tempfile.TemporaryDirectory() as directory:
            outside = Path(directory)
            self.whiteout("bin", layer=outside)
            self.whiteout("lib", layer=outside)
            self.opaque("include", layer=outside)
            def intact():
                self.assertTrue(ns.is_whiteout(os.lstat(outside / "bin")))
                self.assertTrue(ns.is_whiteout(os.lstat(outside / "lib")))
                self.assertEqual(os.getxattr(outside / "include", "user.overlay.opaque"), b"y")
            self.link(self.upper, "usr", str(outside))
            self.assertEqual(ns.scrub_protected_deletions(), 1)
            self.assertFalse(os.path.lexists(self.upper / "usr"))
            intact()
            (self.upper / "usr").mkdir()
            self.link(self.upper, "usr/lib", str(outside))
            self.link(self.upper, "usr/include", str(outside / "include"))
            self.assertEqual(ns.scrub_protected_deletions(), 0)
            self.assertEqual(os.readlink(self.upper / "usr/lib"), str(outside))
            intact()
            shutil.rmtree(self.upper)
            os.symlink(outside, self.upper)
            self.assertEqual(ns.scrub_protected_deletions(), 0)
            self.assertIn(f"protected system scrub failed errno={errno.ENOTDIR}", self.messages())
            intact()

    def test_scrub_is_bounded_and_its_failures_never_stop_boot(self):
        self.merged_usr_base()
        for name in ("bin", "lib", "lib64"):
            self.whiteout(f"usr/{name}")
        with mock.patch.object(ns, "SCRUB_MAX_ENTRIES", 1):
            self.assertEqual(ns.scrub_protected_deletions(), 1)
        self.assertIn("protected system scrub stopped early: entry limit reached", self.messages())
        self.files(self.base, "usr/share/a/b/c")
        self.whiteout("usr/share/a/b/c")
        with mock.patch.object(ns, "SCRUB_MAX_DEPTH", 1):
            ns.scrub_protected_deletions()
        self.assertIn("protected system scrub stopped early: depth limit reached", self.messages())
        self.assertTrue(ns.is_whiteout(os.lstat(self.upper / "usr/share/a/b/c")))
        shutil.rmtree(self.base)
        self.assertEqual(ns.scrub_protected_deletions(), 0)
        self.assertIn(f"protected system scrub failed errno={errno.ENOENT}", self.messages())

    def test_an_entry_swapped_during_the_walk_stops_the_scrub(self):
        (self.upper / "usr").mkdir()
        (self.base / "usr").mkdir()
        directory = os.open(self.upper, os.O_RDONLY | os.O_DIRECTORY)
        try:
            with self.assertRaises(ns.ScrubStopped):
                ns.open_dir_at("usr", directory, os.lstat(self.base / "usr"))
        finally:
            os.close(directory)

    def test_an_agent_tree_deeper_than_the_recursion_limit_is_removed(self):
        # The pin: recursive rmtree raised RecursionError and failed every boot.
        self.merged_usr_base()
        self.addCleanup(REAL_RUN, ["rm", "-rf", "--", str(self.root)])
        (self.upper / "sbin").mkdir()
        deep_chain(self.upper / "sbin")
        self.whiteout("usr/bin")
        self.assertEqual(ns.scrub_protected_deletions(), 2)
        self.assertFalse(os.path.lexists(self.upper / "sbin"))
        self.assertEqual(self.resolve("/bin/true"), self.base / "usr/bin/true")
        self.assertNotIn("failed", self.messages())

    def test_unexpected_errors_never_escape_the_scrub(self):
        self.merged_usr_base()
        self.files(self.upper, "bin/planted")
        with mock.patch.object(ns, "remove_upper_entry", side_effect=RecursionError):
            self.assertEqual(ns.scrub_protected_deletions(), 0)
        self.assertIn("protected system scrub failed: RecursionError", self.messages())

    def test_a_directory_over_a_base_file_is_an_install_not_a_scrub_failure(self):
        self.merged_usr_base()
        self.files(self.base, "usr/lib/tool", "usr/lib/link-target")
        self.link(self.base, "usr/lib/alias", "link-target")
        for name in ("tool", "alias"):
            self.files(self.upper, f"usr/lib/{name}/agent-file")
        self.whiteout("usr/bin")
        self.whiteout("usr/lib/x86_64-linux-gnu")
        self.assertEqual(ns.scrub_protected_deletions(), 2)
        self.assertNotIn("failed", self.messages())
        for name in ("tool", "alias"):
            self.assertTrue((self.upper / f"usr/lib/{name}/agent-file").is_file())
        self.assertEqual(self.resolve("/usr/bin/env"), self.base / "usr/bin/env")

    def test_opaque_strip_io_errors_are_reported_but_missing_markers_are_not(self):
        self.files(self.base, "usr/lib/libc.so.6")
        self.opaque("usr/lib")
        for number, logged in ((errno.ENODATA, False), (errno.EIO, True)):
            with self.subTest(errno=number):
                self.logged.reset_mock()
                with mock.patch.object(ns.os, "removexattr", side_effect=OSError(number, "x")):
                    ns.scrub_protected_deletions()
                self.assertIs(f"protected system scrub failed errno={number}" in self.messages(), logged)

    def test_only_a_zero_device_is_a_whiteout(self):
        for mode, device, whiteout in ((stat.S_IFCHR, 0, True), (stat.S_IFCHR, os.makedev(1, 3), False),
                                       (stat.S_IFBLK, 0, False), (stat.S_IFREG, 0, False)):
            with self.subTest(mode=mode, device=device):
                info = SimpleNamespace(st_mode=mode | 0o600, st_rdev=device)
                self.assertIs(ns.is_whiteout(info), whiteout)

    def test_main_scrubs_after_the_base_and_before_mounting_the_overlay(self):
        source = inspect.getsource(ns.main)
        scrub = source.index("scrub_protected_deletions()")
        self.assertLess(source.index("build_base(uid, gid)"), scrub)
        self.assertLess(source.index("os.lchown(d, uid, gid)"), scrub)
        self.assertLess(scrub, source.index("worker_mounts(uid, gid)"))


class DiscardAgentLayer(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        for name in ("upper/usr/bin", "work/work", "merged"):
            (self.root / name).mkdir(parents=True)
        (self.root / "pending-packages").write_text("sl")
        stack = ExitStack()
        self.addCleanup(stack.close)
        for name in ("UPPER", "WORK", "MERGED", "PENDING"):
            stack.enter_context(mock.patch.object(ns, name, str(self.root / name.lower().replace("pending", "pending-packages"))))
        self.logged = stack.enter_context(mock.patch.object(ns, "log"))
        self.events = []

    def umount(self, argv, **kwargs):
        if argv[0] != "/usr/bin/umount":
            return REAL_RUN(argv, **kwargs)
        self.assertTrue((self.root / "upper").is_dir(), "layer deleted under a mounted overlay")
        self.events.append(("run", argv, kwargs))

    def test_a_layer_deeper_than_the_recursion_limit_is_wiped(self):
        self.addCleanup(REAL_RUN, ["rm", "-rf", "--", str(self.root)])
        (self.root / "upper/root").mkdir()
        deep_chain(self.root / "upper/root")
        with mock.patch.object(ns, "record_agent_packages"), \
                mock.patch.object(ns.subprocess, "run", side_effect=self.umount):
            ns.discard_agent_layer()
        self.assertFalse((self.root / "upper").exists())
        self.assertFalse((self.root / "work").exists())

    def test_wipe_records_installs_unmounts_then_deletes_only_the_layers(self):
        with mock.patch.object(ns, "record_agent_packages", side_effect=lambda: self.events.append("record")), \
                mock.patch.object(ns.subprocess, "run", side_effect=self.umount):
            ns.discard_agent_layer()
        self.assertEqual(self.events, ["record", ("run", ["/usr/bin/umount", "--recursive", ns.MERGED], {"check": True})])
        self.assertFalse((self.root / "upper").exists())
        self.assertFalse((self.root / "work").exists())
        self.assertEqual((self.root / "pending-packages").read_text(), "sl")

    def test_unrecordable_installs_do_not_block_the_wipe(self):
        with mock.patch.object(ns, "record_agent_packages", side_effect=OSError("agent-private")), \
                mock.patch.object(ns.subprocess, "run", side_effect=self.umount):
            ns.discard_agent_layer()
        self.assertFalse((self.root / "upper").exists())
        self.assertNotIn("agent-private", str(self.logged.call_args_list))

    def test_failed_unmount_keeps_the_layers(self):
        failure = subprocess.CalledProcessError(32, ["umount"])
        with mock.patch.object(ns, "record_agent_packages"), \
                mock.patch.object(ns.subprocess, "run", side_effect=failure):
            with self.assertRaises(subprocess.CalledProcessError):
                ns.discard_agent_layer()
        self.assertTrue((self.root / "upper/usr/bin").is_dir())

    def test_boot_corrupt_layer_branch_discards_and_retries(self):
        main = ast.parse(inspect.getsource(ns.main)).body[0]
        branch = next(node for node in ast.walk(main) if isinstance(node, ast.If)
                      and ast.unparse(node.test) == "status == b'b'")
        body = ast.unparse(branch)
        self.assertIn("discard_agent_layer()", body)
        self.assertLess(body.index("wait_proc_helper(outer_anchor"), body.index("discard_agent_layer()"))
        self.assertEqual(ast.unparse(branch.body[-1]), "return 1")


class AgentPackageRecording(unittest.TestCase):
    STATUS = "Package: base-pkg\nStatus: install ok installed\n"

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        stack = ExitStack()
        self.addCleanup(stack.close)
        for name in ("UPPER", "BASE"):
            (self.root / name.lower() / "var/lib/dpkg").mkdir(parents=True)
            stack.enter_context(mock.patch.object(ns, name, str(self.root / name.lower())))
        for name in ("PENDING", "ATTEMPTS"):
            stack.enter_context(mock.patch.object(ns, name, str(self.root / name.lower())))
        (self.root / "base/var/lib/dpkg/status").write_text(self.STATUS)
        self.logged = stack.enter_context(mock.patch.object(ns, "log"))
        self.queried = []
        self.real_pkg_set = ns.pkg_set
        stack.enter_context(mock.patch.object(ns, "pkg_set", side_effect=self.pkg_set))

    def pkg_set(self, admindir):
        # Opening anything but a core-owned regular copy could block forever.
        status = os.path.join(admindir, "status")
        self.assertTrue(stat.S_ISREG(os.lstat(status).st_mode), status)
        self.assertFalse(os.path.realpath(admindir).startswith(str(self.root)), admindir)
        self.queried.append(Path(status).read_text())
        return {"base-pkg"} | ({"agent-pkg"} if "agent-pkg" in self.queried[-1] else set())

    def test_a_regular_status_is_copied_and_its_installs_are_queued(self):
        (self.root / "upper/var/lib/dpkg/status").write_text(self.STATUS + "\nPackage: agent-pkg\n")
        ns.record_agent_packages()
        self.assertEqual(len(self.queried), 2)
        self.assertEqual((self.root / "pending").read_text(), "agent-pkg")

    def test_a_fifo_or_device_status_is_never_opened_by_dpkg(self):
        status = self.root / "upper/var/lib/dpkg/status"
        os.mkfifo(status)
        started = time.monotonic()
        ns.record_agent_packages()
        self.assertLess(time.monotonic() - started, 5)
        status.unlink()
        os.symlink("/dev/zero", status)
        ns.record_agent_packages()
        self.assertEqual(self.queried, [])
        self.assertFalse((self.root / "pending").exists())
        self.assertIn("cannot read a package database", str(self.logged.call_args_list))

    def test_a_linked_database_is_not_read_through(self):
        other = self.root / "other-canvas"
        (other / "dpkg").mkdir(parents=True)
        (other / "dpkg/status").write_text(self.STATUS + "\nPackage: agent-pkg\n")
        shutil.rmtree(self.root / "upper/var/lib/dpkg")
        os.symlink(other / "dpkg", self.root / "upper/var/lib/dpkg")
        ns.record_agent_packages()
        self.assertEqual(self.queried, [])
        self.assertFalse((self.root / "pending").exists())

    def test_no_agent_database_records_nothing_quietly(self):
        ns.record_agent_packages()
        self.assertEqual(self.queried, [])
        self.logged.assert_not_called()

    def test_a_hung_query_reads_as_unreadable(self):
        with mock.patch.object(ns.subprocess, "run", side_effect=subprocess.TimeoutExpired("dpkg-query", 1)) as run:
            self.assertIsNone(self.real_pkg_set(str(self.root / "base/var/lib/dpkg")))
        self.assertEqual(run.call_args.kwargs["timeout"], ns.DPKG_TIMEOUT_SECS)


class HealBudget(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        stack = ExitStack()
        self.addCleanup(stack.close)
        stack.enter_context(mock.patch.object(ns, "ROOT", str(self.root)))
        stack.enter_context(mock.patch.object(ns, "HEALS", str(self.root / "heal-times")))

    def test_at_most_the_limit_per_window_persisting_across_restarts(self):
        now = 1_800_000_000
        for offset in range(ns.HEAL_LIMIT):
            self.assertTrue(ns.claim_heal(now + offset))
        self.assertFalse(ns.claim_heal(now + ns.HEAL_LIMIT))
        self.assertFalse(ns.claim_heal(now + ns.HEAL_WINDOW_SECS - 1))
        self.assertTrue(ns.claim_heal(now + ns.HEAL_WINDOW_SECS))
        self.assertTrue(stat.S_ISREG(os.lstat(self.root / "heal-times").st_mode))
        self.assertEqual(sorted(os.listdir(self.root)), ["heal-times"])

    def test_corrupt_or_future_records_do_not_wedge_healing(self):
        (self.root / "heal-times").write_bytes(b"garbage \xff -5 " + b"9" * 30)
        self.assertTrue(ns.claim_heal(1_800_000_000))
        (self.root / "heal-times").write_text("\n".join(["1900000000"] * 5))
        self.assertTrue(ns.claim_heal(1_800_000_000))

    def test_a_planted_link_is_neither_followed_nor_written(self):
        with tempfile.TemporaryDirectory() as directory:
            target = Path(directory) / "target"
            target.write_text("keep")
            os.symlink(target, self.root / "heal-times")
            with self.assertRaises(OSError) as error:
                ns.claim_heal(1_800_000_000)
            self.assertEqual(error.exception.errno, errno.ELOOP)
            self.assertEqual(target.read_text(), "keep")


class LiveWatchdog(unittest.TestCase):
    def setUp(self):
        self.clock = [1000.0]
        stack = ExitStack()
        self.addCleanup(stack.close)
        stack.enter_context(mock.patch.object(ns.time, "monotonic", side_effect=lambda: self.clock[0]))
        self.claim = stack.enter_context(mock.patch.object(ns, "claim_heal", return_value=True))
        self.logged = stack.enter_context(mock.patch.object(ns, "log"))

    def verdicts(self, results):
        probe = mock.Mock(side_effect=results)
        watchdog = ns.ToolchainWatchdog(probe)
        self.clock[0] += ns.WATCHDOG_INTERVAL_SECS - 1
        self.assertFalse(watchdog.heal_due())
        probe.assert_not_called()
        out = []
        for _ in results:
            self.clock[0] += ns.WATCHDOG_INTERVAL_SECS
            out.append(watchdog.heal_due())
        return out

    def test_a_single_blip_does_not_heal_but_two_consecutive_failures_do(self):
        self.assertEqual(self.verdicts([False, True, False, False]), [False, False, False, True])
        self.claim.assert_called_once()

    def test_inconclusive_probes_neither_count_nor_reset(self):
        self.assertEqual(self.verdicts([False, None, False]), [False, False, True])
        self.assertEqual(self.verdicts([None, None, None]), [False, False, False])

    def test_heal_limit_keeps_the_broken_sandbox_up_and_logs_each_probe(self):
        self.claim.return_value = False
        self.assertEqual(self.verdicts([False, False, False]), [False, False, False])
        limit = [call for call in self.logged.call_args_list if "heal limit of 3 per hour reached" in call.args[0]]
        self.assertEqual(len(limit), 2)

    def test_an_unrecordable_heal_is_refused(self):
        self.claim.side_effect = OSError(errno.ENOSPC, "full")
        self.assertEqual(self.verdicts([False, False]), [False, False])
        self.assertIn(f"cannot record a heal errno={errno.ENOSPC}", str(self.logged.call_args_list))

    def test_ready_loop_heals_then_asks_the_supervisor_for_a_fresh_start(self):
        main = ast.parse(inspect.getsource(ns.main)).body[0]
        statements = main.body[-1].body
        loop = next(index for index, node in enumerate(statements) if isinstance(node, ast.While))
        function = ast.parse("def ready_loop():\n    init_pid = 4242").body[0]
        function.body += statements[loop - 1:loop + 1]
        verdicts = iter([False, False, True])
        class Watchdog:
            def __init__(self, probe):
                self.probe = probe
            def heal_due(self):
                self.probe()
                return next(verdicts)
        heal = mock.Mock()
        probe = mock.Mock(return_value=True)
        scope = dict(vars(ns), ToolchainWatchdog=Watchdog, heal_worker_domain=heal,
                     probe_worker_toolchain=probe,
                     reap_owned_child=mock.Mock(side_effect=[None] * 3 + [AssertionError("loop never healed")]),
                     slirp={"process": SimpleNamespace(poll=lambda: None)}, shutdown={"committed": False},
                     init_process={"pidfd": 3}, outer_anchor={"pid": 7},
                     time=SimpleNamespace(sleep=mock.Mock(), monotonic=time.monotonic), log=mock.Mock())
        exec(compile(ast.fix_missing_locations(ast.Module(body=[function], type_ignores=[])), "<ready-loop>", "exec"), scope)
        self.assertEqual(scope["ready_loop"](), ns.ANCHOR_RESTART_EXIT)
        heal.assert_called_once_with(scope["init_process"], scope["outer_anchor"])
        self.assertTrue(scope["shutdown"]["committed"])
        scope["log"].assert_called_with("worker toolchain broken; rebuilding sandbox")
        probe.assert_called_with(4242, scope["init_process"])
        self.assertEqual(probe.call_count, 3)

    def test_heal_unpublishes_and_kills_the_worker_before_discarding_its_layer(self):
        events = []
        init, outer = {"pidfd": 3}, {"pid": 7}
        with mock.patch.object(ns, "drop_pid_file", side_effect=lambda: events.append("unpublish")), \
                mock.patch.object(ns, "release_worker_process", side_effect=lambda owner: events.append(("kill", owner))), \
                mock.patch.object(ns, "wait_proc_helper", side_effect=lambda owner, timeout: events.append(("reap", owner, timeout))), \
                mock.patch.object(ns, "discard_agent_layer", side_effect=lambda: events.append("discard")):
            ns.heal_worker_domain(init, outer)
        self.assertEqual(events, ["unpublish", ("kill", init), ("reap", outer, ns.PROC_REAP_TIMEOUT_SECS), "discard"])


class WorkerMountPolicy(unittest.TestCase):
    def test_probe_install_failure_never_runs_worker_code(self):
        def unavailable():
            raise OSError(errno.ENOSYS, "seccomp unavailable")
        with tempfile.TemporaryDirectory() as scratch:
            canary = Path(scratch) / "worker-ran"
            command = [sys.executable, "-c", "import pathlib, sys; pathlib.Path(sys.argv[1]).touch()", str(canary)]
            with self.assertRaises(subprocess.SubprocessError):
                ns.run_bounded(command, [], before_exec=unavailable)
            self.assertFalse(canary.exists())

    @needs_pidfd
    def test_probe_policy_failure_is_inconclusive_not_broken(self):
        pid = os.getpid()
        fd = os.pidfd_open(pid, 0)
        self.addCleanup(os.close, fd)
        owner = {"pidfd": fd, "verified": True, "start_time": ns.start_time(pid)}
        with mock.patch.object(ns, "run_bounded", side_effect=subprocess.SubprocessError("policy setup failed")) as launch:
            self.assertIsNone(ns.probe_worker_toolchain(pid, owner))
        launch.assert_called_once()


class WorkerProbe(unittest.TestCase):
    def worker(self):
        pid = os.fork()
        if pid == 0:
            time.sleep(60)
            os._exit(0)
        def reap():
            try:
                os.kill(pid, signal.SIGKILL)
                os.waitpid(pid, 0)
            except (ProcessLookupError, ChildProcessError):
                pass
        self.addCleanup(reap)
        pidfd = os.pidfd_open(pid, 0)
        self.addCleanup(lambda: os.close(pidfd) if pidfd is not None else None)
        return pid, {"pidfd": pidfd, "verified": True, "start_time": ns.start_time(pid)}

    @needs_pidfd
    def test_probe_enters_pinned_worker_namespaces_and_trusts_only_exit_status(self):
        pid, owner = self.worker()
        everything = len(ns.TOOLCHAIN_PROBES)
        for results, expected in (([0] * everything, True), ([0, 127], False), ([126], False),
                                  ([None, 127], False), ([0, 1, 0, 0], None), ([None, 0, 0, 0], None),
                                  ([0, 0, -9, 0], None)):
            calls = []
            def run(argv, fds, *, before_exec):
                self.assertIs(before_exec, ns.install_worker_mount_policy)
                for fd in fds:
                    os.fstat(fd)
                calls.append((argv, list(fds)))
                return results[len(calls) - 1]
            with mock.patch.object(ns, "run_bounded", side_effect=run):
                self.assertIs(ns.probe_worker_toolchain(pid, owner), expected)
            self.assertEqual(len(calls), len(results), results)
            for (argv, fds), probe in zip(calls, ns.TOOLCHAIN_PROBES):
                root, user, mnt, pid_ns, net, ipc = (f"/proc/self/fd/{fd}" for fd in fds)
                self.assertEqual(argv, ["/usr/bin/nsenter", f"--user={user}", f"--mount={mnt}", f"--pid={pid_ns}",
                                        f"--net={net}", f"--ipc={ipc}", f"--root={root}", f"--wd={root}",
                                        "--setuid", "0", "--setgid", "0", "--", *probe])
                for fd in fds:
                    with self.assertRaises(OSError):
                        os.fstat(fd)

    @needs_pidfd
    def test_unverified_dead_or_reused_worker_is_inconclusive_and_never_probed(self):
        pid, owner = self.worker()
        with mock.patch.object(ns, "run_bounded") as run:
            for change in ({"verified": False}, {"start_time": owner["start_time"] + 1}, {"pidfd": None}):
                with self.subTest(change=change):
                    self.assertIsNone(ns.probe_worker_toolchain(pid, {**owner, **change}))
            os.kill(pid, signal.SIGKILL)
            select.select([owner["pidfd"]], [], [], 5)
            self.assertIsNone(ns.probe_worker_toolchain(pid, owner))
            os.waitpid(pid, 0)
            self.assertIsNone(ns.probe_worker_toolchain(pid, owner))
            run.assert_not_called()

    def test_run_bounded_reports_exit_status_and_kills_a_hung_probe_session(self):
        self.assertEqual(ns.run_bounded([sys.executable, "-c", "print('ignored')"], []), 0)
        self.assertEqual(ns.run_bounded([sys.executable, "-c", "raise SystemExit(3)"], []), 3)
        read, write = os.pipe()
        self.addCleanup(os.close, read)
        script = ("import os, time\n"
                  "if os.fork() == 0:\n"
                  f"    os.write({write}, str(os.getpid()).encode())\n"
                  "    time.sleep(60)\n"
                  "time.sleep(60)\n")
        started = time.monotonic()
        try:
            self.assertIsNone(ns.run_bounded([sys.executable, "-c", script], [write], timeout=1))
        finally:
            os.close(write)
        self.assertLess(time.monotonic() - started, 10)
        grandchild = int(os.read(read, 32))
        deadline = time.monotonic() + 5
        while True:
            try:
                with open(f"/proc/{grandchild}/stat") as file:
                    if file.read().rsplit(")", 1)[1].split()[0] == "Z":
                        break
            except (FileNotFoundError, ProcessLookupError):
                break
            self.assertLess(time.monotonic(), deadline, "probe descendant survived the timeout")
            time.sleep(0.02)


class AnchorSupervisor(unittest.TestCase):
    def supervise(self, codes):
        text = (SCRIPT.parent / "entrypoint.sh").read_text()
        function = re.search(r"^anchor_supervisor\(\) \{\n.*?^\}\n", text, re.M | re.S).group(0)
        restart = re.search(r"^ANCHOR_RESTART_CODE=([0-9]+)$", text, re.M).group(1)
        self.assertEqual(int(restart), ns.ANCHOR_RESTART_EXIT)
        with tempfile.TemporaryDirectory() as directory:
            runs = Path(directory) / "runs"
            fake = Path(directory) / "agent-ns.py"
            fake.write_text(f"#!{sys.executable}\nimport sys\nfrom pathlib import Path\n"
                            f"runs = Path({str(runs)!r})\n"
                            "count = len(runs.read_text().split()) if runs.exists() else 0\n"
                            "runs.write_text('run\\n' * (count + 1))\n"
                            f"codes = {codes!r}\n"
                            "sys.exit(codes[count] if count < len(codes) else 1)\n")
            fake.chmod(0o755)
            script = ("set -euo pipefail\nsleep() { :; }\n" + f"ANCHOR_RESTART_CODE={restart}\n"
                      + function.replace("/usr/local/bin/agent-ns.py", str(fake)) + "anchor_supervisor\n")
            result = subprocess.run([shutil.which("bash"), "-c", script], capture_output=True, text=True, timeout=60)
            return result, len(runs.read_text().split()) if runs.exists() else 0

    def test_boot_failures_spend_three_attempts(self):
        result, runs = self.supervise([1, 1, 1, 1])
        self.assertEqual((result.returncode, runs), (1, 3))
        self.assertIn("attempt 3/3", result.stderr)

    def test_an_anchor_that_reached_ready_resets_the_attempt_budget(self):
        result, runs = self.supervise([1, 75, 1, 1, 75, 75, 1, 1, 1])
        self.assertEqual((result.returncode, runs), (1, 9))
        self.assertEqual(result.stderr.count("restarting after readiness"), 3)
        self.assertIn("attempt 3/3", result.stderr)


if __name__ == "__main__":
    unittest.main(verbosity=2)
