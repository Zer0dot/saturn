#!/usr/bin/env python3
"""Unit tests for the pure logic in docker/agent-ns.py."""

import importlib.util
import os
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent.parent / "agent-ns.py"
spec = importlib.util.spec_from_file_location("agent_ns", SCRIPT)
ns = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ns)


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
        self.assertEqual(out["PATH"], "/usr/bin")
        self.assertEqual(out["LANG"], "C.UTF-8")
        self.assertEqual(out["DEBIAN_FRONTEND"], "noninteractive")

    def test_agent_user_survives_and_defaults(self):
        self.assertEqual(ns.clean_env({})["SATURN_AGENT_USER"], "agent")
        self.assertEqual(
            ns.clean_env({"SATURN_AGENT_USER": "worker"})["SATURN_AGENT_USER"], "worker"
        )

    def test_marks_itself_so_the_reexec_terminates(self):
        self.assertEqual(ns.clean_env({})[ns.SCRUBBED], "1")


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

    def test_drops_unexpected_entries(self):
        stray = os.path.join(self.tmp.name, "stray")
        Path(stray).write_text("junk")
        ns.sanitize_root()
        self.assertFalse(os.path.exists(stray))


if __name__ == "__main__":
    unittest.main(verbosity=2)
