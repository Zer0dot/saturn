#!/usr/bin/env python3
"""Core disk-temp bootstrap checks; no real /data or VM is addressed."""
import errno
import importlib.util
import os
from pathlib import Path
import stat
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location('sqlite_temp', ROOT / 'docker/sqlite-temp.py')
temp = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(temp)


class SqliteTemp(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory(prefix='sqlite-temp-test-', dir=ROOT)
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)

    def prepare(self):
        return temp.prepare(self.root, owner_uid=os.getuid())

    def test_private_usable_directory_and_probe_cleanup(self):
        self.prepare()
        for path in (self.root / 'state', self.root / 'state/sqlite-tmp'):
            self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o700)
            self.assertEqual(path.stat().st_uid, os.getuid())
        self.assertEqual(list((self.root / 'state/sqlite-tmp').iterdir()), [])
        self.prepare()  # idempotent across runtime/import/container restarts

    def test_refuses_links_and_non_directories_without_touching_target(self):
        outside = self.root / 'outside'
        outside.mkdir()
        outside.chmod(0o755)
        for name in ('state', 'state/sqlite-tmp'):
            path = self.root / name
            path.parent.mkdir(mode=0o700, exist_ok=True)
            path.symlink_to(outside, target_is_directory=True)
            with self.assertRaises(OSError):
                self.prepare()
            self.assertEqual(stat.S_IMODE(outside.stat().st_mode), 0o755)
            self.assertEqual(list(outside.iterdir()), [])
            path.unlink()
        (self.root / 'state/sqlite-tmp').write_text('not a directory')
        with self.assertRaises(OSError):
            self.prepare()

    def test_refuses_wrong_owner_or_public_mode(self):
        with self.assertRaises(RuntimeError):
            temp.prepare(self.root, owner_uid=os.getuid() + 1)
        state = self.root / 'state'
        state.chmod(0o755)
        with self.assertRaisesRegex(RuntimeError, 'mode0700'):
            self.prepare()

    def test_rejects_memory_backing_not_other_disk_filesystems(self):
        for magic in temp.MEMORY_FILESYSTEMS:
            with patch.object(temp, 'filesystem_type', return_value=magic):
                with self.assertRaisesRegex(RuntimeError, 'memory-backed'):
                    self.prepare()
        for magic in (0xEF53, 0x58465342, 0x9123683E):  # ext4, xfs, btrfs
            with patch.object(temp, 'filesystem_type', return_value=magic):
                self.assertEqual(self.prepare(), magic)

    def test_actual_write_error_is_not_hidden_by_writable_access(self):
        self.assertTrue(os.access(self.root, os.W_OK | os.X_OK))
        with patch.object(temp.os, 'fsync', side_effect=OSError(errno.ENOSPC, 'synthetic disk full')):
            with self.assertRaises(OSError):
                self.prepare()
        self.assertEqual(list((self.root / 'state/sqlite-tmp').iterdir()), [])

    def test_short_write_fails_and_cleans_only_exclusive_probe(self):
        self.prepare()
        marker = self.root / 'state/sqlite-tmp/existing'
        marker.write_bytes(b'preserve')
        with patch.object(temp.os, 'write', return_value=0):
            with self.assertRaisesRegex(RuntimeError, 'short'):
                self.prepare()
        self.assertEqual(list(marker.parent.iterdir()), [marker])
        self.assertEqual(marker.read_bytes(), b'preserve')

    def test_actual_ram_filesystem_refused_when_available(self):
        with tempfile.TemporaryDirectory(prefix='sqlite-temp-memory-') as directory:
            fd = os.open(directory, temp.DIRECTORY_FLAGS)
            try:
                fs_type = temp.filesystem_type(fd)
            finally:
                os.close(fd)
            if fs_type not in temp.MEMORY_FILESYSTEMS:
                self.skipTest('host temporary directory is not memory-backed')
            with self.assertRaisesRegex(RuntimeError, 'memory-backed'):
                temp.prepare(Path(directory), owner_uid=os.getuid())

    def test_bootstrap_and_packaging_precede_all_sqlite_processes(self):
        entrypoint = (ROOT / 'docker/entrypoint.sh').read_text()
        probe = entrypoint.index('/usr/bin/python3 /usr/local/bin/sqlite-temp.py')
        export = entrypoint.index('export SQLITE_TMPDIR=/data/state/sqlite-tmp')
        self.assertLess(probe, export)
        self.assertLess(export, entrypoint.index('/usr/local/bin/saturn-app-server &'))
        self.assertLess(export, entrypoint.index('/usr/local/bin/saturn &'))
        for dockerfile in ('Dockerfile', 'saturn/Dockerfile'):
            self.assertIn('COPY docker/sqlite-temp.py /usr/local/bin/sqlite-temp.py',
                          (ROOT / dockerfile).read_text())
        self.assertNotIn('temp_store=MEMORY', entrypoint)


if __name__ == '__main__':
    unittest.main()
