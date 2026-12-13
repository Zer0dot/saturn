#!/usr/bin/env python3
"""VM launch routing is required for both native scripts."""
import os
import importlib.util
import inspect
import ast
import ctypes
import errno
import stat
from contextlib import ExitStack
import contextlib
import http.server
import io
from http.cookies import SimpleCookie
import threading
import hashlib
import json
import stat
from types import SimpleNamespace
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location('packaging_smoke', ROOT / 'docker/tests/packaging-smoke.py')
smoke = importlib.util.module_from_spec(spec)
spec.loader.exec_module(smoke)
spec = importlib.util.spec_from_file_location('candidate_metadata', ROOT / 'selfhost/package/candidate-metadata.py')
candidate = importlib.util.module_from_spec(spec)
spec.loader.exec_module(candidate)
probe_spec = importlib.util.spec_from_file_location('isolation_probe', ROOT / 'docker/tests/isolation_probe.py')
probe = importlib.util.module_from_spec(probe_spec)
probe_spec.loader.exec_module(probe)
stack_spec = importlib.util.spec_from_file_location('stack_smoke', ROOT / 'selfhost/package/verify-stack.py')
stack_smoke = importlib.util.module_from_spec(stack_spec)
stack_spec.loader.exec_module(stack_smoke)




class Launchers(unittest.TestCase):
    def test_dev_stages_desktop_only_for_display_launches(self):
        with tempfile.TemporaryDirectory() as temp:
            tools = Path(temp)
            env = dict(os.environ, PATH=f'{tools}:{os.environ["PATH"]}', DISPLAY=':1',
                       SATURN_NATIVE_BUNDLE=temp, CARGO_TARGET_DIR=temp)
            for key in ('SATURN_NO_OPEN', 'SATURN_LAUNCHER', 'WAYLAND_DISPLAY'):
                env.pop(key, None)
            for name, body in {
                'uname': 'echo Linux',
                'grep': 'exit 1',  # non-WSL
                'pkg-config': 'exit 1',
                'cargo': 'exit 0',
                'nix': 'mkdir -p "$CARGO_TARGET_DIR/debug/dev-desktop/webkit/bin"; '
                       'touch "$CARGO_TARGET_DIR/debug/dev-desktop/webkit/bin/saturn-window"',
                'debug/saturn-selfhost': 'echo "$0 $*"',
            }.items():
                tool = tools / name
                tool.parent.mkdir(exist_ok=True)
                tool.write_text('#!/bin/sh\n' + body + '\n')
                tool.chmod(0o700)

            def launch(*flags):
                return subprocess.check_output(['bash', ROOT / 'dev.sh', *flags], env=env, text=True).strip()

            for option in ['--browser', '--no-open']:
                self.assertEqual(launch(option), f'{temp}/debug/saturn-selfhost up {option}')
            env.pop('DISPLAY')
            self.assertEqual(launch(), f'{temp}/debug/saturn-selfhost up')
            desktop = tools / 'debug/dev-desktop'
            self.assertFalse(desktop.exists())
            env['WAYLAND_DISPLAY'] = 'wayland-1'
            self.assertEqual(launch('--native'), f'{desktop}/bin/saturn up --native')
            self.assertTrue((desktop / 'libexec/saturn-window').is_file())

    def fake_launcher(self, temp):
        launcher = Path(temp) / 'launcher'
        calls = Path(temp) / 'calls'
        launcher.write_text('#!/bin/sh\nprintf "%s %s %s\\n" "$SATURN_MODE" "${SATURN_NATIVE_BUNDLE:--}" "$*" >> "$CALLS"\n')
        launcher.chmod(0o700)
        return launcher, calls

    def test_vm_flag_dispatches_only_to_managed_launcher(self):
        with tempfile.TemporaryDirectory() as temp:
            launcher, calls = self.fake_launcher(temp)
            env = {**os.environ, 'SATURN_VM_LAUNCHER': str(launcher), 'CALLS': str(calls),
                   'SATURN_IMAGE': 'registry/candidate@sha256:abcd'}
            env.pop('SATURN_NATIVE_BUNDLE', None)
            for script in ('dev.sh', 'run.sh'):
                subprocess.run(['bash', str(ROOT / script), '--vm', '--mount', '/tmp/project'], env=env, check=True)
            self.assertEqual(calls.read_text().splitlines(), ['vm - up --mount /tmp/project'] * 2)
            calls.unlink()
            subprocess.run(['bash', str(ROOT / 'dev.sh'), '--rebuild'], env=env, check=True)
            self.assertEqual(calls.read_text().splitlines(), ['vm - down', 'vm - update', 'vm - up'])

    def test_native_default_runs_the_launcher_on_the_given_bundle(self):
        with tempfile.TemporaryDirectory() as temp:
            launcher, calls = self.fake_launcher(temp)
            env = {**os.environ, 'SATURN_LAUNCHER': str(launcher), 'CALLS': str(calls),
                   'SATURN_NATIVE_BUNDLE': '/opt/bundle', 'SATURN_VM_LAUNCHER': '/missing/backend'}
            for script in ('dev.sh', 'run.sh'):
                subprocess.run(['bash', str(ROOT / script), '--mount', '/tmp/project'], env=env, check=True)
            self.assertEqual(calls.read_text().splitlines(), ['native /opt/bundle up --mount /tmp/project'] * 2)

    def build_bundle(self, temp, *flags):
        root, bin_dir, target = Path(temp) / 'repo', Path(temp) / 'bin', Path(temp) / 'target'
        (root / 'saturn').mkdir(parents=True)
        (root / 'crates/saturn-app-client').mkdir(parents=True)
        (root / 'dev.sh').write_text((ROOT / 'dev.sh').read_text())
        (root / 'saturn/saturn.native.toml').write_text('')
        bin_dir.mkdir()
        builds = Path(temp) / 'builds'
        tool = ('#!/bin/sh\nprintf "%s\\n" "$*" >> "$BUILDS"\n'
                'p=debug; case " $* " in *" --release "*) p=release ;; esac\n'
                'mkdir -p "$CARGO_TARGET_DIR/$p" "$CARGO_TARGET_DIR/dx/saturn-app-client/$p/web/public"\n'
                'touch "$CARGO_TARGET_DIR/$p/saturn" "$CARGO_TARGET_DIR/$p/saturn-app-server"\n'
                'echo "$p" > "$CARGO_TARGET_DIR/dx/saturn-app-client/$p/web/public/index.html"\n')
        for name in ('cargo', 'dx', 'caddy'):
            (bin_dir / name).write_text(tool)
            (bin_dir / name).chmod(0o700)
        launcher, calls = self.fake_launcher(temp)
        env = {**os.environ, 'PATH': f'{bin_dir}:{os.environ["PATH"]}', 'BUILDS': str(builds),
               'CARGO_TARGET_DIR': str(target), 'SATURN_LAUNCHER': str(launcher), 'CALLS': str(calls)}
        env.pop('SATURN_NATIVE_BUNDLE', None)
        subprocess.run(['bash', str(root / 'dev.sh'), *flags], env=env, check=True)
        index = (target / 'native-bundle/web/index.html').read_text().strip()
        return builds.read_text().splitlines(), index, calls.read_text().split()

    def test_native_build_defaults_to_debug_and_release_opts_in(self):
        with tempfile.TemporaryDirectory() as temp:
            builds, index, call = self.build_bundle(temp)
            self.assertEqual(len(builds), 3)
            self.assertFalse(any('--release' in b.split() for b in builds), builds)
            self.assertIn("--debug-symbols false --keep-names", builds[-1])
            self.assertTrue(all("--debug-symbols" not in b for b in builds[:-1]))
            self.assertEqual(index, 'debug')
            self.assertNotIn('--release', call)
        with tempfile.TemporaryDirectory() as temp:
            builds, index, call = self.build_bundle(temp, '--release')
            self.assertTrue(all('--release' in b.split() for b in builds), builds)
            self.assertNotIn("--debug-symbols", builds[-1])
            self.assertEqual(index, 'release')
            self.assertNotIn('--release', call)

    def test_missing_vm_backend_is_not_a_host_fallback(self):
        env = {**os.environ, 'SATURN_VM_LAUNCHER': '/missing/backend'}
        for script in ('dev.sh', 'run.sh'):
            result = subprocess.run(['bash', str(ROOT / script), '--vm'], env=env, capture_output=True, text=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn('--vm has no host fallback', result.stderr)


class DomainGate(unittest.TestCase):
    def test_omitted_binary_keeps_standalone_boundary_probe(self):
        with mock.patch.dict(os.environ, {}, clear=True):
            self.assertIsNone(smoke.configured_domain_binary())
        with mock.patch.object(smoke, 'run') as run:
            smoke.run_domain_test('fixture', None)
            run.assert_not_called()

    def test_invalid_configured_binary_fails_instead_of_skipping(self):
        with tempfile.TemporaryDirectory() as temp:
            binary = Path(temp) / 'binary'
            binary.write_text('not executable')
            with mock.patch.dict(os.environ, {'SATURN_DOMAIN_TEST_BINARY': str(binary)}):
                with self.assertRaises(AssertionError):
                    smoke.configured_domain_binary()
                binary.chmod(0o700)
                self.assertEqual(smoke.configured_domain_binary(), binary.resolve())

    def test_binary_is_copied_core_only_and_receives_real_manifest(self):
        with mock.patch.object(smoke, 'run', return_value=subprocess.CompletedProcess([], 0, 'test result: ok. 1 passed;\n', '')) as run:
            smoke.run_domain_test('fixture', Path('/candidate/domain-test'))
        self.assertEqual(run.call_args_list, [
            mock.call('cp', '/candidate/domain-test', 'fixture:/app/managed-domain-test'),
            mock.call('exec', '--user', '0', 'fixture', '/bin/chown', 'root:root', '/app/managed-domain-test'),
            mock.call('exec', '--user', '0', 'fixture', '/bin/chmod', '0700', '/app/managed-domain-test'),
            mock.call('exec', '--user', '0', '--env', 'SATURN_DOMAIN_TEST_MANIFEST=/run/saturn-agent-ns.pid',
                      'fixture', '/app/managed-domain-test', '--ignored', '--nocapture', '--test-threads=1', capture_output=True),
        ])

    def test_unit_binary_selects_private_view_restore_case(self):
        with mock.patch.object(smoke, 'run', return_value=subprocess.CompletedProcess([], 0, 'test result: ok. 1 passed;\n', '')) as run:
            smoke.run_unit_test('fixture', Path('/candidate/unit-test'))
        self.assertEqual(run.call_args_list, [
            mock.call('cp', '/candidate/unit-test', 'fixture:/app/managed-unit-test'),
            mock.call('exec', '--user', '0', 'fixture', '/bin/chown', 'root:root', '/app/managed-unit-test'),
            mock.call('exec', '--user', '0', 'fixture', '/bin/chmod', '0700', '/app/managed-unit-test'),
            mock.call('exec', '--user', '0', '--env', 'SATURN_DOMAIN_TEST_MANIFEST=/run/saturn-agent-ns.pid',
                      'fixture', '/app/managed-unit-test',
                      'tools::agent_fs::tests::managed_file_threads_restore_after_error_and_panic',
                      '--ignored', '--nocapture', '--test-threads=1', capture_output=True),
        ])

    def test_unit_binary_uses_its_independent_configuration(self):
        with tempfile.TemporaryDirectory() as temp:
            binary = Path(temp) / 'unit-test'
            binary.write_text('#!/bin/sh')
            binary.chmod(0o700)
            with mock.patch.dict(os.environ, {'SATURN_DOMAIN_UNIT_BINARY': str(binary)}, clear=True):
                self.assertIsNone(smoke.configured_domain_binary())
                self.assertEqual(smoke.configured_domain_binary('SATURN_DOMAIN_UNIT_BINARY'), binary.resolve())

    def test_zero_selected_tests_is_not_a_kernel_probe_pass(self):
        with mock.patch.object(smoke, 'run', return_value=subprocess.CompletedProcess([], 0, 'test result: ok. 0 passed;\n', '')):
            for probe in (smoke.run_domain_test, smoke.run_unit_test):
                with self.assertRaisesRegex(AssertionError, 'no passing tests'):
                    probe('fixture', Path('/candidate/test'))

    def test_filtered_restore_gate_requires_exactly_one_test(self):
        with mock.patch.object(smoke, 'run', return_value=subprocess.CompletedProcess([], 0, 'test result: ok. 2 passed;\n', '')):
            with self.assertRaisesRegex(AssertionError, 'exactly one test'):
                smoke.run_unit_test('fixture', Path('/candidate/test'))

    def test_failed_domain_gate_is_not_a_packaging_pass(self):
        with mock.patch.object(smoke, 'run', side_effect=[None, None, None,
                                                       subprocess.CalledProcessError(1, 'domain-test')]):
            with self.assertRaises(subprocess.CalledProcessError):
                smoke.run_domain_test('fixture', Path('/candidate/domain-test'))


class ProcessIdentityProbe(unittest.TestCase):
    def test_worker_enters_pinned_kernel_root_before_default_pid_fork(self):
        with mock.patch.object(probe.subprocess, 'run', return_value=subprocess.CompletedProcess([], 0, '', '')) as run:
            probe.worker({'pid': 123, 'root': '/unused/overlay/identity'}, 'pass')
        args = run.call_args.args[0]
        self.assertIn('--root=/proc/123/root', args)
        self.assertIn('--wd=/proc/123/root', args)
        self.assertNotIn('--fork', args)
        self.assertNotIn('/usr/sbin/chroot', args)
        self.assertNotIn('/unused/overlay/identity', args)
        self.assertLess(args.index('--root=/proc/123/root'), args.index('--'))

    def test_core_controls_require_a_live_denied_target_not_an_absent_pid(self):
        libc = SimpleNamespace(ptrace=mock.Mock(return_value=-1))
        with mock.patch.object(probe.os, 'kill', side_effect=PermissionError) as kill,                 mock.patch.object(probe.ctypes, 'CDLL', return_value=libc),                 mock.patch.object(probe.ctypes, 'get_errno', return_value=errno.EPERM):
            probe.denied_core_controls(123)
            self.assertEqual(kill.call_args_list, [mock.call(123, 0), mock.call(123, probe.signal.SIGUSR1)])
            libc.ptrace.assert_called_once_with(16, 123, None, None)
        with mock.patch.object(probe.os, 'kill', side_effect=ProcessLookupError):
            with self.assertRaises(ProcessLookupError):
                probe.denied_core_controls(123)
        with mock.patch.object(probe.os, 'kill', return_value=None):
            with self.assertRaisesRegex(AssertionError, 'can signal'):
                probe.denied_core_controls(123)
        with mock.patch.object(probe.os, 'kill', side_effect=PermissionError),                 mock.patch.object(probe.ctypes, 'CDLL', return_value=SimpleNamespace(ptrace=mock.Mock(return_value=0))):
            with self.assertRaisesRegex(AssertionError, 'can ptrace'):
                probe.denied_core_controls(123)

    def test_worker_mnt_owner_is_pinned_worker_user_namespace_not_core(self):
        for owner_inode in (11, 99):
            fstats = [SimpleNamespace(st_dev=5, st_ino=owner_inode), SimpleNamespace(st_dev=5, st_ino=11)]
            with mock.patch.object(probe.os, 'open', side_effect=[7, 9]), \
                    mock.patch.object(probe.fcntl, 'ioctl', return_value=8) as owner, \
                    mock.patch.object(probe.os, 'fstat', side_effect=fstats), \
                    mock.patch.object(probe.os, 'close') as closed:
                if owner_inode == 11:
                    probe.check_worker_mount_owner({'pid': 123})
                else:
                    with self.assertRaisesRegex(AssertionError, 'not owned by worker'):
                        probe.check_worker_mount_owner({'pid': 123})
                owner.assert_called_once_with(7, 0xb701)
                self.assertEqual(closed.call_args_list, [mock.call(7), mock.call(8), mock.call(9)])

    def test_embedded_worker_code_compiles_and_uses_namespace_identity(self):
        tree = ast.parse((ROOT / 'docker/tests/isolation_probe.py').read_text())
        codes = [node.args[1].value for node in ast.walk(tree) if isinstance(node, ast.Call)
                 and isinstance(node.func, ast.Name) and node.func.id == 'worker']
        self.assertEqual(len(codes), 1)
        compile(codes[0], '<real worker boundary probe>', 'exec')
        self.assertIn("namespace != core_namespace", codes[0])
        self.assertIn("os.readlink(p / 'ns/user') == worker_userns", codes[0])
        self.assertIn("initial-user trusted helper survives readiness", codes[0])
        self.assertNotIn('os.kill(core,', codes[0])
        self.assertNotIn('ptrace(16, core', codes[0])
        self.assertNotIn("b'caddy run' not in cmd", codes[0])
        self.assertIn("'tap0' in {name for _, name in socket.if_nameindex()}", codes[0])
        self.assertIn("socket.inet_ntoa(address[20:24]) == '10.0.2.100'", codes[0])
        self.assertIn("row[2] == '0202000A'", codes[0])
        self.assertIn("'https://example.com'", codes[0])
        self.assertIn("'apt-get', 'update', '-qq'", codes[0])
        self.assertIn("'tap0' not in {name for _, name in socket.if_nameindex()}", inspect.getsource(probe.main))


class CorePid1HandleAudit(unittest.TestCase):
    def mocks(self, stack, *, root=20, cwd=20, descriptors=('0', '1', '2'),
              start=100, final_start=100, tty=0, dead=False, safe_stdio=True):
        def proc_stat(number):
            values = ['0'] * 20
            values[0], values[4], values[19] = 'S', str(tty), str(number)
            return '123 (worker anchor) ' + ' '.join(values)
        stack.enter_context(mock.patch.object(probe.os, 'pidfd_open', return_value=6))
        stack.enter_context(mock.patch.object(probe.Path, 'read_text', side_effect=[proc_stat(start), proc_stat(final_start)]))
        stack.enter_context(mock.patch.object(probe.Path, 'read_bytes', return_value=b'PATH=/usr/bin\0'))
        stack.enter_context(mock.patch.object(probe.os, 'open', side_effect=[7, 8]))
        stack.enter_context(mock.patch.object(probe.os, 'fstat', side_effect=lambda fd: SimpleNamespace(st_dev=5, st_ino=root if fd == 7 else cwd)))
        null = SimpleNamespace(st_mode=stat.S_IFCHR if safe_stdio else stat.S_IFDIR, st_rdev=os.makedev(1, 3))
        stack.enter_context(mock.patch.object(probe.os, 'stat', side_effect=lambda path: SimpleNamespace(st_dev=5, st_ino=99) if path == '/' else null))
        stack.enter_context(mock.patch.object(probe.os, 'listdir', return_value=descriptors))
        stack.enter_context(mock.patch.object(probe.select, 'select', return_value=([6] if dead else [], [], [])))
        return stack.enter_context(mock.patch.object(probe.os, 'close'))

    def test_core_positive_audit_pins_kernel_identity_and_only_null_stdio(self):
        with ExitStack() as stack:
            closed = self.mocks(stack)
            probe.check_worker_init_handles({'pid': 123, 'start_time': 100})
        self.assertEqual(closed.call_args_list, [mock.call(6), mock.call(7), mock.call(8)])

    def test_core_positive_audit_rejects_stale_dead_core_roots_and_outer_handles(self):
        for options in ({'start': 99}, {'final_start': 101}, {'dead': True}, {'tty': 1},
                        {'cwd': 21}, {'root': 99, 'cwd': 99}, {'descriptors': ('0', '1', '2', '3')},
                        {'safe_stdio': False}):
            with self.subTest(options=options), ExitStack() as stack:
                closed = self.mocks(stack, **options)
                with self.assertRaises(AssertionError):
                    probe.check_worker_init_handles({'pid': 123, 'start_time': 100})
            self.assertEqual(closed.call_args_list[0], mock.call(6))

    def test_core_proc_enumeration_rejects_surviving_initial_user_helper(self):
        processes = [Path('/proc/1'), Path('/proc/123'), Path('/proc/124')]
        links = {'/proc/123/ns/pid': 'pid:[20]', '/proc/123/ns/user': 'user:[21]',
                 '/proc/self/ns/pid': 'pid:[1]', '/proc/self/ns/user': 'user:[2]',
                 '/proc/1/ns/pid': 'pid:[1]', '/proc/124/ns/pid': 'pid:[20]'}
        for helper_user in ('user:[21]', 'user:[2]'):
            links['/proc/124/ns/user'] = helper_user
            with mock.patch.object(probe.Path, 'iterdir', return_value=iter(processes)), \
                    mock.patch.object(probe.os, 'readlink', side_effect=lambda path: links[str(path)]):
                if helper_user == 'user:[21]':
                    probe.check_worker_user_domains({'pid': 123})
                else:
                    with self.assertRaisesRegex(AssertionError, 'initial-user trusted helper survives'):
                        probe.check_worker_user_domains({'pid': 123})

    def worker_alias_function(self, *, denied=False, outer_root=False, extra_fd=False, null_fd=True):
        tree = ast.parse((ROOT / 'docker/tests/isolation_probe.py').read_text())
        codes = [node.args[1].value for node in ast.walk(tree) if isinstance(node, ast.Call)
                 and isinstance(node.func, ast.Name) and node.func.id == 'worker']
        function = next(node for node in ast.parse(codes[0]).body if isinstance(node, ast.FunctionDef)
                        and node.name == 'check_pid1_aliases')
        os_view = SimpleNamespace(
            readlink=mock.Mock(side_effect=PermissionError(errno.EACCES, 'denied') if denied else
                              lambda path: '/dev/null' if path.startswith('/proc/1/fd/') else '/'),
            listdir=mock.Mock(side_effect=PermissionError(errno.EACCES, 'denied') if denied else None,
                             return_value=['0', '1', '2', '3'] if extra_fd else ['0', '1', '2']),
            stat=mock.Mock(return_value=SimpleNamespace(st_mode=stat.S_IFCHR if null_fd else stat.S_IFDIR,
                                                        st_rdev=os.makedev(1, 3))),
            makedev=os.makedev)
        paths = SimpleNamespace(Path=mock.Mock(return_value=SimpleNamespace(exists=lambda: outer_root)))
        env = {'os': os_view, 'pathlib': paths, 'stat': stat}
        exec(compile(ast.Module(body=[function], type_ignores=[]), '<actual worker PID1 alias check>', 'exec'), env)
        return env['check_pid1_aliases']

    def test_worker_alias_denial_or_containment_is_accepted_without_dumpability_change(self):
        self.worker_alias_function(denied=True)()
        self.worker_alias_function()()
        source = (ROOT / 'docker/agent-ns.py').read_text()
        self.assertNotIn('PR_SET_DUMPABLE', source)

    def test_worker_accessible_outer_root_or_extra_unsafe_fd_is_rejected(self):
        for options in ({'outer_root': True}, {'extra_fd': True}, {'null_fd': False}):
            with self.subTest(options=options), self.assertRaises(AssertionError):
                self.worker_alias_function(**options)()


class TunFixture(unittest.TestCase):
    def test_real_host_device_and_open_are_mandatory(self):
        node = SimpleNamespace(st_mode=stat.S_IFCHR | 0o666, st_rdev=os.makedev(10, 200))
        with mock.patch.object(smoke.os, 'lstat', return_value=node),                 mock.patch.object(smoke.os, 'open', return_value=9) as opened,                 mock.patch.object(smoke.os, 'close') as closed:
            smoke.required_host_tun()
            opened.assert_called_once_with('/dev/net/tun', os.O_RDWR | os.O_CLOEXEC | os.O_NOFOLLOW)
            closed.assert_called_once_with(9)
        for error in (FileNotFoundError(), PermissionError()):
            with mock.patch.object(smoke.os, 'lstat', side_effect=error):
                with self.assertRaisesRegex(RuntimeError, 'required host TUN backend unavailable'):
                    smoke.required_host_tun()
        with mock.patch.object(smoke.os, 'lstat', return_value=SimpleNamespace(st_mode=stat.S_IFREG | 0o666)):
            with self.assertRaisesRegex(AssertionError, 'character device 10:200'):
                smoke.required_host_tun()

    def test_device_is_passed_only_to_core_container(self):
        with mock.patch.object(smoke, 'run') as run:
            smoke.start_core_fixture('fixture', 'image')
        args = run.call_args.args
        self.assertEqual(args[args.index('--device') + 1], '/dev/net/tun:/dev/net/tun:rwm')
        self.assertIn('SYS_ADMIN', args)
        self.assertIn('seccomp=unconfined', args)
        self.assertIn('apparmor=unconfined', args)
        self.assertNotIn('--privileged', args)


class DataVolumeFixture(unittest.TestCase):
    def test_worker_overlay_uses_anonymous_data_volume_not_docker_image_upper(self):
        with mock.patch.object(smoke, 'run') as run:
            smoke.start_core_fixture('fixture', 'image')
        args = run.call_args.args
        self.assertIn('--mount', args)
        self.assertEqual(args[args.index('--mount') + 1], 'type=volume,destination=/data')
        self.assertNotIn('--privileged', args)
        self.assertNotIn('type=bind', ' '.join(args))
        self.assertIn('SYS_ADMIN', args)
        self.assertIn('/dev/net/tun:/dev/net/tun:rwm', args)
        source = (ROOT / 'docker/tests/packaging-smoke.py').read_text()
        self.assertIn("['docker', 'rm', '-fv', container, f'{container}-pair']", source)

    def test_two_runtime_fixture_gets_its_own_volume_and_the_real_binary(self):
        with mock.patch.object(smoke, 'run') as run:
            smoke.two_runtimes('pair', 'image', None)
            run.assert_not_called()
            smoke.two_runtimes('pair', 'image', Path('/candidate/saturn'))
        start = run.call_args_list[0].args
        self.assertEqual(start[start.index('--mount') + 1], 'type=volume,destination=/data')
        self.assertNotIn('--privileged', start)
        self.assertEqual(start[-4:], ('--entrypoint', '/usr/bin/sleep', 'image', 'infinity'))
        self.assertEqual(run.call_args_list[1], mock.call('cp', '/candidate/saturn', 'pair:/usr/local/bin/saturn'))
        self.assertEqual(run.call_args_list[-1],
                         mock.call('exec', 'pair', '/usr/bin/python3', '/usr/local/bin/two-runtime-probe.py'))


class CandidateMetadata(unittest.TestCase):
    SHA = 'a' * 40

    def launcher(self, directory, platform, attempt=1):
        expected = {}
        for name in candidate.FILES[platform]:
            (directory / name).write_bytes(name.encode())
            expected[name] = hashlib.sha256(name.encode()).hexdigest()
        (directory / 'SHA256SUMS').write_text(''.join(f'{digest}  {name}\n' for name, digest in expected.items()))
        return candidate.launcher_record(self.SHA, platform, directory, 123,
                                         'https://github.com/Zer0dot/saturn/actions/runs/456/artifacts/123', attempt)

    def test_only_full_sha_unique_candidate_image_references(self):
        record = candidate.image_record(self.SHA, 'amd64', 'sha256:' + 'b' * 64)
        self.assertEqual(record['tag'], f'ghcr.io/zer0dot/saturn-tenant:pr329-{self.SHA}-amd64')
        self.assertEqual(record['revision'], self.SHA)
        for sha, arch, digest in ((self.SHA[:7], 'amd64', 'sha256:' + 'b' * 64),
                                  (self.SHA, 'latest', 'sha256:' + 'b' * 64),
                                  (self.SHA, 'arm64', 'latest')):
            with self.assertRaises(ValueError):
                candidate.image_record(sha, arch, digest)

    def test_launcher_checks_actual_artifact_bytes(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            record = self.launcher(directory, 'macos-arm64')
            self.assertEqual(record['launcher_version'], f'pr329-{self.SHA}')
            (directory / candidate.FILES['macos-arm64'][0]).write_bytes(b'tampered')
            with self.assertRaisesRegex(ValueError, 'checksum manifest'):
                candidate.launcher_record(self.SHA, 'macos-arm64', directory, 123,
                                          'https://github.com/Zer0dot/saturn/actions/runs/456/artifacts/123')

    def test_mapping_keeps_linux_failure_and_mac_pending_and_rejects_mixed_head(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            for platform, arch in candidate.PLATFORMS.items():
                (directory / f'image-{arch}.json').write_text(json.dumps(candidate.image_record(self.SHA, arch, 'sha256:' + 'b' * 64)))
                (directory / f'launcher-{platform}.json').write_text(json.dumps(self.launcher(directory, platform, 2)))
            record = candidate.candidate_record(self.SHA, directory, 'failure', 456, 2)
            platforms = record['candidates'][self.SHA]['platforms']
            self.assertEqual(platforms['linux-x86_64']['behavioral_gate']['result'], 'failure')
            self.assertEqual(platforms['macos-arm64']['behavioral_gate']['result'], 'pending-human-HVF')
            (directory / 'image-arm64.json').write_text(json.dumps(candidate.image_record('c' * 40, 'arm64', 'sha256:' + 'b' * 64)))
            with self.assertRaisesRegex(ValueError, 'exact-head'):
                candidate.candidate_record(self.SHA, directory, 'success', 456, 2)

    def test_partial_retry_uses_producer_attempt_and_rejects_future_or_wrong_run(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            for platform, arch in candidate.PLATFORMS.items():
                (directory / f'image-{arch}.json').write_text(json.dumps(candidate.image_record(self.SHA, arch, 'sha256:' + 'b' * 64)))
                (directory / f'launcher-{platform}.json').write_text(json.dumps(self.launcher(directory, platform, 1)))
            record = candidate.candidate_record(self.SHA, directory, 'success', 456, 2)
            self.assertEqual(record['candidates'][self.SHA]['platforms']['macos-arm64']['launcher']['run_attempt'], 1)
            (directory / 'launcher-macos-arm64.json').write_text(json.dumps(self.launcher(directory, 'macos-arm64', 3)))
            with self.assertRaisesRegex(ValueError, 'exact-head'):
                candidate.candidate_record(self.SHA, directory, 'success', 456, 2)
            (directory / 'launcher-macos-arm64.json').write_text(json.dumps(self.launcher(directory, 'macos-arm64', 1)))
            with self.assertRaisesRegex(ValueError, 'exact-head'):
                candidate.candidate_record(self.SHA, directory, 'success', 999, 2)


class StackSmoke(unittest.TestCase):
    TOKEN = 'a' * 64  # Synthetic fixture value, never an operator credential.

    @contextlib.contextmanager
    def server(self, mode='good'):
        requests = []
        token = self.TOKEN
        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass
            def respond(self, status, kind, body, cookie=None):
                self.send_response(status)
                self.send_header('Content-Type', kind)
                if cookie:
                    self.send_header('Set-Cookie', cookie)
                self.send_header('Content-Length', str(len(body)))
                self.end_headers()
                self.wfile.write(body)
            def do_GET(self):
                requests.append(self.path)
                if self.path == '/':
                    self.respond(200, 'text/html', b'<html><body><div id="main"></div><script type="module">import init from "/assets/core.js";</script></body></html>')
                elif self.path == '/assets/core.js':
                    self.respond(200, 'text/html' if mode == 'spa-fallback' else 'text/javascript',
                                 b'<html>fallback</html>' if mode == 'spa-fallback' else b'export default function init() {}')
                elif self.path == '/api/v1/graph':
                    jar = SimpleCookie(); jar.load(self.headers.get('Cookie', ''))
                    operator = jar.get('saturn_operator')
                    if operator and operator.value == 'signed,fixture':
                        self.respond(200, 'application/json', b'{"nodes":[],"edges":[]}')
                    else:
                        self.respond(403, 'application/json', b'{"code":"human_authority_required"}')
                else:
                    self.respond(404, 'text/plain', b'not found')
            def do_POST(self):
                requests.append(self.path)
                body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
                assert self.headers['Origin'] == origin
                if self.path == '/api/v1/login':
                    assert body['display_name'].startswith('Isolation-smoke-')
                    self.respond(200, 'application/json', b'{"id":"fixture-user"}', 'saturn_user=fixture-user; Path=/; HttpOnly')
                elif self.path == '/api/v1/operator/session':
                    assert body['token'] == token
                    if mode == 'reflected-secret':
                        self.respond(403, 'application/json', json.dumps({'error': token}).encode())
                    else:
                        self.respond(204, 'application/json', b'', 'saturn_operator="signed,fixture"; Path=/api/v1; HttpOnly')
                else:
                    self.respond(404, 'text/plain', b'not found')
        server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        origin = f'http://127.0.0.1:{server.server_port}'
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield origin, requests
        finally:
            server.shutdown(); server.server_close(); thread.join(timeout=5)

    @contextlib.contextmanager
    def secrets(self, mode=0o600):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            config = root / 'config'
            directory = config / 'saturn-selfhost'
            directory.mkdir(parents=True, mode=0o700)
            secret = directory / 'secrets.env'
            secret.write_text('SATURN_SELFHOST__OPERATOR_TOKEN=' + self.TOKEN + '\n')
            secret.chmod(mode)
            with mock.patch.dict(os.environ, {'HOME': str(root / 'home'), 'XDG_CONFIG_HOME': str(config)}),                     mock.patch.object(stack_smoke.sys, 'platform', 'linux'):
                yield root

    def test_real_http_fixture_ui_name_denial_and_operator_management(self):
        with self.secrets() as root, self.server() as (origin, requests):
            stack_smoke.smoke(origin, root)
            self.assertEqual(requests, ['/', '/assets/core.js', '/api/v1/login', '/api/v1/graph',
                                       '/api/v1/operator/session', '/api/v1/graph'])

    def test_html_spa_fallback_cannot_pass_core_asset_gate(self):
        with self.secrets() as root, self.server('spa-fallback') as (origin, requests):
            with self.assertRaisesRegex(stack_smoke.SmokeFailure, 'ui-static-asset'):
                stack_smoke.smoke(origin, root)
            self.assertEqual(requests, ['/', '/assets/core.js'])

    def test_failure_never_logs_reflected_token_or_cookie(self):
        with self.secrets() as root, self.server('reflected-secret') as (origin, _):
            out, err = io.StringIO(), io.StringIO()
            with mock.patch.object(stack_smoke.sys, 'argv', ['verify-stack.py', '--origin', origin,
                                                          '--disposable-root', str(root)]),                     contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
                self.assertEqual(stack_smoke.main(), 1)
            self.assertEqual(err.getvalue(), 'SATURN_STACK_SMOKE=FAIL (operator-exchange)\n')
            self.assertNotIn(self.TOKEN, out.getvalue() + err.getvalue())
            self.assertNotIn('signed,fixture', out.getvalue() + err.getvalue())

    def test_loose_secret_permissions_fail_and_no_live_path_fallback(self):
        with self.secrets(mode=0o644) as root:
            with self.assertRaisesRegex(stack_smoke.SmokeFailure, 'secret-permissions'):
                stack_smoke.operator_token(root)
            with tempfile.TemporaryDirectory() as unrelated:
                with self.assertRaisesRegex(stack_smoke.SmokeFailure, 'secret-outside-disposable-state'):
                    stack_smoke.operator_token(unrelated)

    def test_mac_secret_path_uses_only_disposable_home(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            directory = root / 'home/Library/Application Support/saturn-selfhost'
            directory.mkdir(parents=True, mode=0o700)
            secret = directory / 'secrets.env'
            secret.write_text('SATURN_SELFHOST__OPERATOR_TOKEN=' + self.TOKEN + '\n')
            secret.chmod(0o600)
            with mock.patch.dict(os.environ, {'HOME': str(root / 'home')}),                     mock.patch.object(stack_smoke.sys, 'platform', 'darwin'):
                self.assertEqual(stack_smoke.operator_token(root), self.TOKEN)

    def test_remote_assets_and_origins_cannot_receive_bootstrap(self):
        with self.assertRaisesRegex(stack_smoke.SmokeFailure, 'ui-no-core-asset'):
            stack_smoke.asset_path('<script src="https://untrusted.test/assets/app.js"></script>', 'http://127.0.0.1:19000')
        with self.assertRaisesRegex(stack_smoke.SmokeFailure, 'non-loopback-origin'):
            stack_smoke.Client('http://untrusted.test:19000')


class BootProofHarness(unittest.TestCase):
    def run_probe(self, temp, fail=False, stack_fail=False):
        directory = Path(temp)
        launcher = directory / 'launcher'
        launcher.write_text(r'''#!/usr/bin/env python3
import json, os, pathlib, sys
with open(os.environ['CALLS'], 'a') as f:
    f.write(json.dumps({'command': sys.argv[1], 'HOME': os.environ['HOME'],
                        'TMPDIR': os.environ['TMPDIR'], 'DOCKER_CONFIG': os.environ['DOCKER_CONFIG'],
                        'MOUNTS': os.environ.get('SATURN_MOUNTS'), 'APPDIR': os.environ.get('APPDIR'),
                        'BIND': os.environ['SATURN_BIND']}) + '\n')
if sys.argv[1] == 'up' and os.environ.get('PROBE_UP_FAILURE') == '1':
    sys.exit(7)
if sys.argv[1] == 'logs': print('SATURN_ISOLATION_PROBE=PASS')
if sys.argv[1] in ('--version', '--launcher-version'): print('saturn-selfhost candidate')
''')
        launcher.chmod(0o700)
        env = {**os.environ, 'CALLS': str(directory / 'calls'), 'HOME': str(directory),
               'DOCKER_CONFIG': str(directory / 'host-auth'), 'SATURN_MOUNTS': '/live/workspace',
               'APPDIR': '/live/launcher', 'SATURN_BIND': '0.0.0.0',
               'SATURN_ISOLATION_EVIDENCE_DIR': str(directory / 'evidence'),
               'PROBE_UP_FAILURE': '1' if fail else '0'}
        script = directory / 'verify-isolation.sh'
        script.write_text((ROOT / 'selfhost/package/verify-isolation.sh').read_text())
        (directory / 'verify-stack.py').write_text("import sys\nprint('SATURN_STACK_SMOKE=" +
                                                       ("FAIL (fixture)'" if stack_fail else "PASS'") +
                                                       ")\nsys.exit(" + ("9" if stack_fail else "0") + ")\n")
        result = subprocess.run(['bash', str(script),
                                 str(launcher), 'ghcr.io/zer0dot/saturn-tenant@sha256:' + 'b' * 64],
                                env=env, capture_output=True, text=True)
        assert (directory / 'calls').exists(), result.stderr
        calls = [json.loads(line) for line in (directory / 'calls').read_text().splitlines()]
        return result, calls

    def test_disposable_home_and_mac_runtime_keep_host_auth_outside_evidence(self):
        with tempfile.TemporaryDirectory() as temp:
            result, calls = self.run_probe(temp)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(calls[-1]['command'], 'down')
            for call in calls:
                self.assertNotEqual(call['HOME'], temp)
                self.assertEqual(Path(call['TMPDIR']).parent, Path(call['HOME']).parent)
                self.assertEqual(call['DOCKER_CONFIG'], str(Path(temp) / 'host-auth'))
                self.assertIsNone(call['MOUNTS'])
                self.assertIsNone(call['APPDIR'])
                self.assertEqual(call['BIND'], '127.0.0.1')
            self.assertEqual(set(p.name for p in (Path(temp) / 'evidence').iterdir()),
                             {'guest.log', 'launcher-version.txt', 'image-ref.txt', 'stack.log'})

    def test_stack_failure_stops_vm_and_archives_only_safe_marker(self):
        with tempfile.TemporaryDirectory() as temp:
            result, calls = self.run_probe(temp, stack_fail=True)
            self.assertEqual(result.returncode, 1)
            self.assertEqual(calls[-1]['command'], 'down')
            self.assertEqual((Path(temp) / 'evidence/stack.log').read_text(), 'SATURN_STACK_SMOKE=FAIL (fixture)\n')

    def test_failed_boot_preserves_failure_and_collects_logs_before_down(self):
        with tempfile.TemporaryDirectory() as temp:
            result, calls = self.run_probe(temp, fail=True)
            self.assertEqual(result.returncode, 7)
            self.assertEqual([call['command'] for call in calls], ['up', 'logs', '--launcher-version', 'down'])
            self.assertIn('SATURN_ISOLATION_PROBE=PASS', (Path(temp) / 'evidence/guest.log').read_text())


class ProbeTiming(unittest.TestCase):
    def embedded_apt_calls(self):
        tree = ast.parse((ROOT / 'docker/tests/isolation_probe.py').read_text())
        code = next(node.args[1].value for node in ast.walk(tree)
                    if isinstance(node, ast.Call) and isinstance(node.func, ast.Name)
                    and node.func.id == 'worker')
        calls = [node for node in ast.walk(ast.parse(code))
                 if isinstance(node, ast.Call) and isinstance(node.func, ast.Attribute)
                 and isinstance(node.func.value, ast.Name) and node.func.value.id == 'subprocess'
                 and node.func.attr == 'run' and node.args and isinstance(node.args[0], ast.List)
                 and isinstance(node.args[0].elts[0], ast.Constant)
                 and node.args[0].elts[0].value == 'apt-get']
        self.assertEqual(len(calls), 3)
        return calls

    def invoke_embedded_call(self, call, runner):
        command = ast.Module(body=[ast.Expr(value=call)], type_ignores=[])
        exec(compile(ast.fix_missing_locations(command), '<actual APT probe>', 'exec'),
             {'subprocess': SimpleNamespace(run=runner),
              'package_timeout': probe.PACKAGE_COMMAND_TIMEOUT_SECS})

    def test_real_apt_commands_keep_mandatory_success_and_bounded_timeout(self):
        runner = mock.Mock()
        for call in self.embedded_apt_calls():
            self.invoke_embedded_call(call, runner)
        self.assertEqual([call.args[0] for call in runner.call_args_list], [
            ['apt-get', 'update', '-qq'],
            ['apt-get', '-o', 'APT::Update::Pre-Invoke::=touch /tmp/package-hook-probe', 'update', '-qq'],
            ['apt-get', 'install', '-y', '--no-install-recommends', 'sl'],
        ])
        for call in runner.call_args_list:
            self.assertEqual(call.kwargs, {'check': True, 'timeout': 180})

    def test_real_apt_failures_and_timeouts_still_fail_the_probe(self):
        for call in self.embedded_apt_calls():
            for error in (subprocess.CalledProcessError(100, ['apt-get']),
                          subprocess.TimeoutExpired(['apt-get'], 180)):
                with self.subTest(error=type(error).__name__), self.assertRaises(type(error)):
                    self.invoke_embedded_call(call, mock.Mock(side_effect=error))

    def test_outer_worker_and_sentinel_outlive_all_command_budgets(self):
        self.assertEqual(probe.WORKER_PROBE_TIMEOUT_SECS,
                         3 * probe.PACKAGE_COMMAND_TIMEOUT_SECS + 60)
        result = subprocess.CompletedProcess([], 0, 'probe output', '')
        with mock.patch.object(probe.subprocess, 'run', return_value=result) as run:
            self.assertEqual(probe.worker({'pid': 123}, 'print("probe")'), 'probe output')
        self.assertEqual(run.call_args.kwargs['timeout'], probe.WORKER_PROBE_TIMEOUT_SECS)
        tree = ast.parse(inspect.getsource(probe.main))
        sentinel = next(node for node in ast.walk(tree) if isinstance(node, ast.Call)
                        and isinstance(node.func, ast.Attribute) and node.func.attr == 'Popen')
        argv = eval(compile(ast.Expression(sentinel.args[0]), '<actual sentinel argv>', 'eval'),
                    vars(probe))
        self.assertEqual(argv, ['/usr/bin/sleep', str(probe.CORE_SENTINEL_LIFETIME_SECS)])
        self.assertGreater(probe.CORE_SENTINEL_LIFETIME_SECS, probe.WORKER_PROBE_TIMEOUT_SECS)
        workflow = (ROOT / '.github/workflows/ci.yml').read_text().split('  isolation-startup:', 1)[1]
        minutes = int(next(line.split(':', 1)[1].strip() for line in workflow.splitlines()
                           if 'timeout-minutes:' in line))
        self.assertGreaterEqual(minutes * 60, probe.WORKER_PROBE_TIMEOUT_SECS + 300)

    def test_outer_worker_timeout_is_not_suppressed(self):
        error = subprocess.TimeoutExpired(['nsenter'], probe.WORKER_PROBE_TIMEOUT_SECS)
        with mock.patch.object(probe.subprocess, 'run', side_effect=error):
            with self.assertRaises(subprocess.TimeoutExpired):
                probe.worker({'pid': 123}, 'print("probe")')


if __name__ == '__main__':
    unittest.main(verbosity=2)
