#!/usr/bin/env python3
"""Parent-only post-network readiness diagnostics."""
import importlib.util
import errno
import io
import mmap
import os
from pathlib import Path
import signal
import shutil
import subprocess
import struct
import stat
import tempfile
import unittest
from contextlib import ExitStack
from unittest import mock

spec = importlib.util.spec_from_file_location('agent_ns', Path(__file__).parents[1] / 'agent-ns.py')
ns = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ns)


class BaseCompletion(unittest.TestCase):
    def test_valid_same_image_base_is_reused_without_sync_or_publication(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            base = root / 'base'
            base.mkdir()
            stamp = root / 'base.imageid'
            stamp.write_text('exact identity')
            with mock.patch.object(ns, 'BASE', str(base)), mock.patch.object(ns, 'STAMP', str(stamp)), \
                    mock.patch.object(ns, 'image_id', return_value='exact identity'), \
                    mock.patch.object(ns, 'sync_base_filesystem', side_effect=AssertionError('restart sync')), \
                    mock.patch.object(ns, 'publish_base_stamp', side_effect=AssertionError('restart publication')):
                self.assertTrue(ns.build_base(1001, 1001))

    def test_rebuild_invalidates_completion_durably_before_deleting_layers(self):
        for fail in (False, True):
            with self.subTest(fail=fail), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                base, upper, work = (root / name for name in ('base', 'upper', 'work'))
                base.mkdir()
                (base / 'payload').write_text('prior complete base')
                stamp = root / 'base.imageid'
                stamp.write_text('old identity')
                events = []
                real_remove = ns.remove_tree
                def synced(fd):
                    self.assertTrue(ns.stat.S_ISDIR(os.fstat(fd).st_mode))
                    self.assertFalse(stamp.exists())
                    events.append('invalidate')
                    if fail:
                        raise OSError(5, 'injected invalidation failure')
                def removed(path):
                    self.assertEqual(events[0], 'invalidate')
                    events.append('delete')
                    real_remove(path)
                with ExitStack() as stack:
                    for name, value in [('ROOT', root), ('BASE', base), ('UPPER', upper), ('WORK', work), ('STAMP', stamp)]:
                        stack.enter_context(mock.patch.object(ns, name, str(value)))
                    stack.enter_context(mock.patch.object(ns, 'image_id', return_value='new identity'))
                    stack.enter_context(mock.patch.object(ns, 'enough_space', return_value=True))
                    stack.enter_context(mock.patch.object(ns, 'record_agent_packages'))
                    stack.enter_context(mock.patch.object(ns, 'publish_base_stamp', side_effect=lambda identity: events.append('publish')))
                    stack.enter_context(mock.patch.object(ns, 'log'))
                    stack.enter_context(mock.patch.object(ns.os, 'fsync', side_effect=synced))
                    stack.enter_context(mock.patch.object(ns.os, 'listdir', return_value=[]))
                    deleted = stack.enter_context(mock.patch.object(ns, 'remove_tree', side_effect=removed))
                    stack.enter_context(mock.patch.object(ns.subprocess, 'run', return_value=mock.Mock(returncode=0)))
                    if fail:
                        with self.assertRaises(OSError):
                            ns.build_base(1001, 1001)
                        deleted.assert_not_called()
                        self.assertEqual((base / 'payload').read_text(), 'prior complete base')
                    else:
                        self.assertTrue(ns.build_base(1001, 1001))
                        self.assertEqual(events, ['invalidate', 'delete', 'delete', 'delete', 'publish'])

    def test_data_file_and_directory_durability_precede_completion(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            stamp = root / 'base.imageid'
            events = []
            real_sync = ns.os.fsync
            real_replace = ns.os.replace
            def synced(fd):
                events.append('directory' if ns.stat.S_ISDIR(os.fstat(fd).st_mode) else 'file')
                real_sync(fd)
            def replaced(source, target, **dir_fds):
                self.assertEqual((root / source).read_text(), 'exact identity')
                self.assertEqual((root / source).stat().st_mode & 0o777, 0o600)
                self.assertFalse(stamp.exists())
                events.append('replace')
                real_replace(source, target, **dir_fds)
            with mock.patch.object(ns, 'ROOT', directory), mock.patch.object(ns, 'STAMP', str(stamp)), \
                    mock.patch.object(ns, 'sync_base_filesystem', side_effect=lambda fd: events.append('filesystem')), \
                    mock.patch.object(ns.os, 'fsync', side_effect=synced), \
                    mock.patch.object(ns.os, 'replace', side_effect=replaced):
                ns.publish_base_stamp('exact identity')
            self.assertEqual(events, ['filesystem', 'file', 'replace', 'directory'])
            self.assertEqual(stamp.read_text(), 'exact identity')
            self.assertEqual(list(root.iterdir()), [stamp])

    def test_storage_failures_do_not_leave_a_new_completion_marker(self):
        for failure in ('filesystem', 'file', 'replace', 'directory'):
            with self.subTest(failure=failure), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                stamp = root / 'base.imageid'
                real_sync = ns.os.fsync
                real_replace = ns.os.replace
                failed = False
                def fail_at(stage):
                    nonlocal failed
                    if stage == failure and not failed:
                        failed = True
                        raise OSError(5, 'injected storage failure')
                def synced(fd):
                    fail_at('directory' if ns.stat.S_ISDIR(os.fstat(fd).st_mode) else 'file')
                    real_sync(fd)
                def replaced(source, target, **dir_fds):
                    fail_at('replace')
                    real_replace(source, target, **dir_fds)
                with mock.patch.object(ns, 'ROOT', directory), mock.patch.object(ns, 'STAMP', str(stamp)), \
                        mock.patch.object(ns, 'sync_base_filesystem', side_effect=lambda fd: fail_at('filesystem')), \
                        mock.patch.object(ns.os, 'fsync', side_effect=synced), \
                        mock.patch.object(ns.os, 'replace', side_effect=replaced):
                    with self.assertRaises(OSError):
                        ns.publish_base_stamp('exact identity')
                self.assertTrue(failed)
                self.assertEqual(list(root.iterdir()), [])

    def test_syncfs_errors_are_not_ignored(self):
        call = mock.Mock(return_value=-1)
        with mock.patch.object(ns.ctypes, 'CDLL', return_value=mock.Mock(syncfs=call)), \
                mock.patch.object(ns.ctypes, 'get_errno', return_value=5):
            with self.assertRaisesRegex(OSError, 'cannot sync constructed agent base'):
                ns.sync_base_filesystem(123)
        call.assert_called_once_with(123)


class AptCacheRepair(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        self.conf = self.root / 'etc/apt/apt.conf.d/99saturn-namespace'
        self.conf.parent.mkdir(parents=True)
        self.conf.write_text('APT::Sandbox::User "root";\n')
        self.lists = self.root / 'var/lib/apt/lists'
        self.lists.mkdir(parents=True)
        self.stack = ExitStack()
        self.addCleanup(self.stack.close)
        self.stack.enter_context(mock.patch.object(ns, 'APT_CONF', str(self.conf)))
        self.stack.enter_context(mock.patch.object(ns, 'APT_LISTS', str(self.lists)))

    def test_only_empty_regular_published_compressed_indices_are_removed(self):
        for name in ('empty_Packages.lz4', 'lock', 'empty_InRelease'):
            (self.lists / name).write_bytes(b'')
        healthy = self.lists / 'healthy_Packages.lz4'
        healthy.write_bytes(b'nonempty compressed fixture')
        for directory in ('partial', 'auxfiles', 'directory.lz4'):
            (self.lists / directory).mkdir()
            (self.lists / directory / 'unfinished_Packages.lz4').write_bytes(b'')
        target = self.root / 'not-an-index'
        target.write_bytes(b'')
        (self.lists / 'symlink.lz4').symlink_to(target)
        os.mkfifo(self.lists / 'fifo.lz4')
        pending = self.root / 'pending-packages'
        pending.write_text('hello\n')
        ns.prepare_worker_apt()
        self.assertFalse((self.lists / 'empty_Packages.lz4').exists())
        self.assertEqual(healthy.read_bytes(), b'nonempty compressed fixture')
        self.assertTrue(target.exists())
        self.assertEqual(pending.read_text(), 'hello\n')
        for name in ('lock', 'empty_InRelease', 'partial', 'auxfiles', 'directory.lz4', 'symlink.lz4', 'fifo.lz4'):
            self.assertTrue((self.lists / name).lstat())
        self.assertEqual(self.conf.read_text(), ns.APT_CONFIG)
        self.assertEqual(self.conf.stat().st_mode & 0o777, 0o644)

    def test_unchanged_restart_does_not_rewrite_or_flush_healthy_state(self):
        ns.prepare_worker_apt()
        before = self.conf.stat()
        with mock.patch.object(ns.os, 'fsync', side_effect=AssertionError('healthy restart flush')):
            ns.prepare_worker_apt()
        after = self.conf.stat()
        self.assertEqual((before.st_ino, before.st_mtime_ns), (after.st_ino, after.st_mtime_ns))

    def test_configuration_replaces_a_symlink_without_touching_its_target(self):
        target = self.root / 'outside'
        target.write_text('untouched')
        self.conf.unlink()
        self.conf.symlink_to(target)
        ns.prepare_worker_apt()
        self.assertFalse(self.conf.is_symlink())
        self.assertEqual(self.conf.read_text(), ns.APT_CONFIG)
        self.assertEqual(target.read_text(), 'untouched')

    def test_list_directory_symlink_is_refused_without_following_or_deleting(self):
        outside = self.root / 'outside-lists'
        outside.mkdir()
        empty = outside / 'empty_Packages.lz4'
        empty.touch()
        self.lists.rmdir()
        self.lists.symlink_to(outside, target_is_directory=True)
        with self.assertRaises(OSError):
            ns.prepare_worker_apt()
        self.assertTrue(empty.exists())

    def test_removed_apt_directories_are_restored_or_skipped_not_fatal(self):
        # A post-freeze error wipes the whole agent layer, so benign removals must not raise.
        shutil.rmtree(self.root / 'etc/apt')
        shutil.rmtree(self.lists)
        ns.prepare_worker_apt()
        self.assertEqual(self.conf.read_text(), ns.APT_CONFIG)
        self.assertFalse(self.lists.exists())

    def test_list_scan_is_bounded_even_when_entries_are_not_indices(self):
        ns.prepare_worker_apt()
        entry = mock.Mock(name='entry')
        entry.name = 'ignored'
        with mock.patch.object(ns.os, 'scandir') as scan:
            scan.return_value.__enter__.return_value = iter([entry] * 4097)
            with self.assertRaises(OSError) as failure:
                ns.prepare_worker_apt()
        self.assertEqual(failure.exception.errno, 7)

    def test_config_is_durable_before_cache_repair_and_removed_names_are_synced(self):
        empty = self.lists / 'empty_Packages.lz4'
        empty.touch()
        events = []
        real_sync, real_replace, real_unlink = ns.os.fsync, ns.os.replace, ns.os.unlink
        def synced(fd):
            events.append('sync-file' if stat.S_ISREG(os.fstat(fd).st_mode) else 'sync-dir')
            real_sync(fd)
        def replace(*args, **kwargs):
            events.append('replace')
            real_replace(*args, **kwargs)
        def unlink(*args, **kwargs):
            events.append('remove-index')
            real_unlink(*args, **kwargs)
        with mock.patch.object(ns.os, 'fsync', side_effect=synced), \
                mock.patch.object(ns.os, 'replace', side_effect=replace), \
                mock.patch.object(ns.os, 'unlink', side_effect=unlink):
            ns.prepare_worker_apt()
        self.assertEqual(events, ['sync-file', 'replace', 'sync-dir', 'remove-index', 'sync-dir'])

    def test_cache_and_configuration_io_failures_propagate_without_retry_or_intent_change(self):
        for point in ('config-sync', 'config-dir-sync', 'replace', 'remove-index', 'cache-sync'):
            with self.subTest(point=point):
                self.conf.write_text('old configuration')
                empty = self.lists / 'empty_Packages.lz4'
                empty.touch()
                syncs = 0
                real_sync, real_replace, real_unlink = ns.os.fsync, ns.os.replace, ns.os.unlink
                def synced(fd):
                    nonlocal syncs
                    syncs += 1
                    if (point == 'config-sync' and syncs == 1) or (point == 'config-dir-sync' and syncs == 2) or (point == 'cache-sync' and syncs == 3):
                        raise OSError(5, 'private storage failure')
                    real_sync(fd)
                def replace(*args, **kwargs):
                    if point == 'replace':
                        raise OSError(5, 'private storage failure')
                    real_replace(*args, **kwargs)
                def unlink(name, **kwargs):
                    if point == 'remove-index' and name == empty.name:
                        raise OSError(5, 'private storage failure')
                    real_unlink(name, **kwargs)
                with mock.patch.object(ns.os, 'fsync', side_effect=synced), \
                        mock.patch.object(ns.os, 'replace', side_effect=replace), \
                        mock.patch.object(ns.os, 'unlink', side_effect=unlink), \
                        mock.patch.object(ns, 'reinstall_pending') as reinstall:
                    with self.assertRaises(OSError):
                        ns.prepare_worker_apt()
                    reinstall.assert_not_called()
                self.assertFalse(list(self.conf.parent.glob('.saturn-apt-*')))

    def test_failed_config_commit_cannot_be_accepted_by_same_state_retry(self):
        real_sync = ns.os.fsync
        calls = []
        def synced(fd):
            directory = stat.S_ISDIR(os.fstat(fd).st_mode)
            calls.append(directory)
            if directory:
                raise OSError(5, 'private durability failure')
            real_sync(fd)
        with mock.patch.object(ns.os, 'fsync', side_effect=synced):
            for _ in range(2):
                with self.assertRaises(OSError):
                    ns.prepare_worker_apt()
                self.assertFalse(self.conf.exists())
        self.assertEqual(calls, [False, True, True, False, True, True])

    @unittest.skipUnless(shutil.which('apt-get'), 'APT hook integration requires the Linux packaging host')
    def test_apt_reports_a_failed_durability_hook_as_failure(self):
        ns.prepare_worker_apt()
        failed = self.root / 'failed-sync'
        marker = self.root / 'hook-ran'
        failed.write_text('#!/bin/sh\ntouch "' + str(marker) + '"\nexit 1\n')
        failed.chmod(0o755)
        (self.root / 'empty-sources').write_text('')
        status = self.root / 'var/lib/dpkg/status'
        status.parent.mkdir(parents=True)
        status.write_text('')
        paths = {'Dir': self.root, 'Dir::State': self.root / 'var/lib/apt',
                 'Dir::State::status': status, 'Dir::State::lists': self.lists,
                 'Dir::State::extended_states': self.root / 'var/lib/apt/extended_states',
                 'Dir::Cache': self.root / 'var/cache/apt',
                 'Dir::Cache::archives': self.root / 'var/cache/apt/archives',
                 'Dir::Cache::pkgcache': self.root / 'var/cache/apt/pkgcache.bin',
                 'Dir::Cache::srcpkgcache': self.root / 'var/cache/apt/srcpkgcache.bin',
                 'Dir::Log': self.root / 'var/log/apt'}
        for directory in ('var/cache/apt/archives/partial', 'var/log/apt'):
            (self.root / directory).mkdir(parents=True)
        config = self.root / 'apt.conf'
        config.write_text(''.join(key + ' "' + str(path) + '";\n' for key, path in paths.items()) +
            'Dir::Etc::parts "-";\nDir::Etc::main "-";\n' +
            'Dir::Etc::sourcelist "' + str(self.root / 'empty-sources') + '";\n' +
            'Dir::Etc::sourceparts "-";\n' +
            self.conf.read_text().replace('/usr/bin/sync -f /var/lib/apt/lists', str(failed)))
        env = {'PATH': '/usr/bin:/bin', 'HOME': str(self.root), 'APT_CONFIG': str(config)}
        for key, path in paths.items():
            configured = subprocess.run(['/usr/bin/apt-config', 'shell', 'VALUE', key], env=env,
                capture_output=True, text=True, check=True, timeout=5)
            self.assertEqual(configured.stdout.strip(), "VALUE='" + str(path) + "'")
        result = subprocess.run(['/usr/bin/apt-get', 'update', '-qq'], env=env,
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=15)
        self.assertTrue(marker.exists())
        self.assertEqual(result.returncode, 100)


class PendingSnapshot(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.pending = self.root / 'pending-packages'
        self.stack = ExitStack()
        self.addCleanup(self.stack.close)
        self.stack.enter_context(mock.patch.object(ns, 'ROOT', str(self.root)))
        self.stack.enter_context(mock.patch.object(ns, 'PENDING', str(self.pending)))
        if os.getuid() != 0:
            real_stat = ns.os.fstat
            def owned(fd):
                fields = list(real_stat(fd))
                fields[4] = 0
                return os.stat_result(fields)
            self.stack.enter_context(mock.patch.object(ns.os, 'fstat', side_effect=owned))

    def test_missing_empty_invalid_and_valid_lists(self):
        self.assertEqual(ns.pending_restore_snapshot(), (True, False))
        for content, requested in [('', False), ('--bad ../path INVALID', False),
                                   ('hello\nlibc6:amd64', True), ('--bad\nhello', True)]:
            with self.subTest(content=content):
                self.pending.write_text(content)
                self.assertEqual(ns.pending_restore_snapshot(), (True, requested))
                self.assertEqual(self.pending.read_text(), content)

    def test_symlink_hardlink_fifo_directory_and_oversize_are_unknown(self):
        target = self.root / 'other'
        target.write_text('hello')
        for kind in ('symlink', 'hardlink', 'fifo', 'directory', 'oversize', 'writable'):
            with self.subTest(kind=kind):
                if kind == 'symlink':
                    self.pending.symlink_to(target)
                elif kind == 'hardlink':
                    os.link(target, self.pending)
                elif kind == 'fifo':
                    os.mkfifo(self.pending)
                elif kind == 'directory':
                    self.pending.mkdir()
                else:
                    self.pending.write_bytes(b'a' * 65537 if kind == 'oversize' else b'hello')
                    if kind == 'writable':
                        self.pending.chmod(0o666)
                self.assertEqual(ns.pending_restore_snapshot(), (False, False))
                if self.pending.is_dir():
                    self.pending.rmdir()
                else:
                    self.pending.unlink()

    def test_untrusted_owner_read_failure_and_non_ascii_are_unknown(self):
        self.pending.write_text('hello')
        real_stat = ns.os.fstat
        def unowned(fd):
            fields = list(real_stat(fd))
            fields[4] = 12345
            return os.stat_result(fields)
        with mock.patch.object(ns.os, 'fstat', side_effect=unowned):
            self.assertEqual(ns.pending_restore_snapshot(), (False, False))
        with mock.patch.object(ns.os, 'read', side_effect=PermissionError('private path')):
            self.assertEqual(ns.pending_restore_snapshot(), (False, False))
        self.pending.write_bytes(b'\xff')
        self.assertEqual(ns.pending_restore_snapshot(), (False, False))

    def test_pinned_directory_does_not_follow_replaced_path(self):
        self.pending.write_text('hello')
        replacement = self.root / 'replacement'
        replacement.mkdir()
        (replacement / self.pending.name).write_text('INVALID')
        moved = self.root.with_name(self.root.name + '-moved')
        real_open = ns.os.open
        def opened(path, flags, **kwargs):
            if kwargs.get('dir_fd') is not None:
                self.root.rename(moved)
                replacement_after_move = moved / 'replacement'
                self.root.symlink_to(replacement_after_move, target_is_directory=True)
            return real_open(path, flags, **kwargs)
        try:
            with mock.patch.object(ns.os, 'open', side_effect=opened):
                self.assertEqual(ns.pending_restore_snapshot(), (True, True))
        finally:
            if self.root.is_symlink():
                self.root.unlink()
                moved.rename(self.root)


class ParentProgress(unittest.TestCase):
    def setUp(self):
        self.clock = [100.0]
        self.stack = ExitStack()
        self.addCleanup(self.stack.close)
        self.stack.enter_context(mock.patch.object(ns.time, 'monotonic', side_effect=lambda: self.clock[0]))
        self.logged = self.stack.enter_context(mock.patch.object(ns, 'log'))

    def messages(self):
        return '\n'.join(call.args[0] for call in self.logged.call_args_list)

    def test_immediate_and_periodic_parent_elapsed_and_unknown_pending(self):
        progress = ns.ReadinessProgress((False, False), 1920)
        self.assertIn('parent_stage=release-pid1 elapsed_secs=0 pending_restore_requested=UNKNOWN', self.messages())
        self.clock[0] = 109.9
        progress.poll()
        self.assertEqual(self.logged.call_count, 1)
        self.clock[0] = 110.0
        progress.poll()
        self.clock[0] = 120.0
        progress.poll()
        self.assertEqual(self.logged.call_count, 3)
        self.assertIn('parent_stage=await-ready elapsed_secs=20', self.messages())
        with self.assertRaises(ValueError):
            progress.emit('private package/error')
        self.assertNotIn('private package', self.messages())

    def test_ready_results_preserve_contract_without_worker_diagnostics(self):
        for result in (b'x', b'f', b'b'):
            progress = ns.ReadinessProgress((True, True), 1920)
            status = bytearray(result + b'\xff' * (ns.STATUS_SIZE - 1))
            with mock.patch.object(ns, 'worker_diagnostic', side_effect=AssertionError('post-freeze read')):
                self.assertEqual(ns.wait_ready(status, 123, 1920, progress), result)
        self.assertIn('parent_stage=readiness-received', self.messages())
        self.assertIn('pending_restore_requested=1', self.messages())

    def test_stalled_worker_has_progress_then_timeout_without_stage_or_stderr(self):
        progress = ns.ReadinessProgress((True, False), 25)
        status = bytearray(ns.STATUS_SIZE)
        status[1:] = b'\xff' * (ns.STATUS_SIZE - 1)
        def sleep(_):
            self.clock[0] += 5
        with (mock.patch('builtins.open', mock.mock_open(read_data='123 (private name) S 0')),
              mock.patch.object(ns.time, 'sleep', side_effect=sleep),
              mock.patch.object(ns, 'worker_diagnostic', side_effect=AssertionError('post-freeze read'))):
            with self.assertRaisesRegex(RuntimeError, 'parent_stage=timeout elapsed_secs=25'):
                ns.wait_ready(status, 123, 25, progress)
        self.assertIn('elapsed_secs=10', self.messages())
        self.assertIn('elapsed_secs=20', self.messages())
        self.assertNotIn('private name', self.messages())
        self.assertIn('`saturn down` then `saturn up`', progress.failure_detail())
        self.assertIn('`saturn up --size <larger-GiB>`', progress.failure_detail())
        self.assertEqual(status[0], 0)

    def test_exit_and_invalid_result_fail_closed(self):
        for result, stage in [(0, 'worker-exited'), (ord('?'), 'readiness-rejected')]:
            progress = ns.ReadinessProgress((True, False), 25)
            status = bytearray(ns.STATUS_SIZE)
            status[0] = result
            with mock.patch('builtins.open', mock.mock_open(read_data='123 (not logged) Z 0')):
                with self.assertRaisesRegex(RuntimeError, 'parent_stage=' + stage):
                    ns.wait_ready(status, 123, 25, progress)
            self.assertIn('parent_stage=' + stage, progress.failure_detail())

    def test_failure_after_the_freeze_is_a_corrupt_layer_but_earlier_failures_fail_closed(self):
        progress = ns.ReadinessProgress((True, False), 1920)
        status = bytearray(ns.STATUS_SIZE)
        ns.worker_stage(status, 'executable-sanity')
        ns.freeze_worker_diagnostic(status)
        ns.worker_error(status, OSError(errno.ENOENT, 'agent-private-path'))
        self.assertEqual(ns.wait_ready(status, 123, 1920, progress), b'b')
        self.assertIn('worker diagnostic stage=executable-sanity errno=0 exit=-1', self.messages())
        self.assertIn('parent_stage=readiness-received', self.messages())
        for stage, frozen in (('close-worker-fds', 0), ('private-mounts', 1)):
            with self.subTest(stage=stage, frozen=frozen):
                status = bytearray(ns.STATUS_SIZE)
                ns.worker_stage(status, stage)
                ns.worker_error(status, OSError(errno.EACCES, 'agent-private-path'))
                status[2] = frozen
                with self.assertRaisesRegex(RuntimeError, 'parent_stage=readiness-rejected'):
                    ns.wait_ready(status, 123, 1920, ns.ReadinessProgress((True, False), 1920))
        self.assertNotIn('agent-private-path', self.messages())

    def test_a_healthy_frozen_worker_keeps_its_layer(self):
        # Every successful boot ends frozen at executable-sanity; only 'e' may wipe.
        for result in (b'x', b'f'):
            for progress in (None, ns.ReadinessProgress((True, False), 1920)):
                with self.subTest(result=result, progress=progress is not None):
                    status = bytearray(ns.STATUS_SIZE)
                    ns.worker_stage(status, 'executable-sanity')
                    ns.freeze_worker_diagnostic(status)
                    status[0] = result[0]
                    self.assertEqual(ns.wait_ready(status, 123, 1920, progress), result)

    def test_rejected_or_exited_worker_logs_its_stage_on_a_separate_line(self):
        gate_spec = importlib.util.spec_from_file_location(
            'gate', Path(__file__).parents[2] / 'selfhost/package/verify-boot-readiness.py')
        gate = importlib.util.module_from_spec(gate_spec)
        gate_spec.loader.exec_module(gate)
        for stage, failure in (('private-mounts', 'readiness-rejected'), ('private-ipc', 'worker-exited')):
            status = bytearray(ns.STATUS_SIZE)
            ns.worker_stage(status, stage)
            ns.worker_error(status, OSError(errno.ENOENT, 'agent-private-path'))
            if failure == 'worker-exited':
                status[0] = 0
            progress = ns.ReadinessProgress((True, False), 25)
            with mock.patch('builtins.open', mock.mock_open(read_data='123 (not logged) Z 0')):
                with self.assertRaisesRegex(RuntimeError, 'parent_stage=' + failure):
                    ns.wait_ready(status, 123, 25, progress)
            self.assertNotIn('stage=' + stage, progress.failure_detail())
        lines = ['[agent-ns] ' + call.args[0] for call in self.logged.call_args_list]
        self.assertIn('[agent-ns] worker diagnostic stage=private-mounts errno=2 exit=-1', lines)
        self.assertIn('[agent-ns] worker diagnostic stage=private-ipc errno=2 exit=-1', lines)
        readiness = [line for line in lines if 'post-network readiness' in line]
        self.assertTrue(readiness)
        for line in readiness:
            self.assertTrue(gate.STAGE.fullmatch(line), line)
        self.assertNotIn('agent-private-path', self.messages())

    def test_actual_child_cannot_rewrite_parent_progress(self):
        progress = ns.ReadinessProgress((True, True), 1920)
        with mmap.mmap(-1, ns.STATUS_SIZE) as status:
            pid = os.fork()
            if pid == 0:
                status[:] = b'\xff' * ns.STATUS_SIZE
                status[0] = ord('x')
                progress.started = -1000000
                progress.pending = 'private child text'
                os._exit(0)
            _, result = os.waitpid(pid, 0)
            self.assertEqual(os.waitstatus_to_exitcode(result), 0)
            self.assertEqual(ns.wait_ready(status, pid, 1920, progress), b'x')
        self.assertNotIn('private child', self.messages())
        self.assertIn('elapsed_secs=0 pending_restore_requested=1', self.messages())


if __name__ == '__main__':
    unittest.main()
