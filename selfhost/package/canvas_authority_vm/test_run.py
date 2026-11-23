import copy
import hashlib
import json
import subprocess
import os
from pathlib import Path
import tempfile
import unittest
from types import SimpleNamespace
from unittest.mock import patch

from protocol import atomic_json
from run import (CAPACITY_FLOOR, UNUSED_SDKS, Failed, build_image, capacity_output,
                 capacity_snapshot, capacity_step, check_capacity_snapshots, cleanup,
                 hosted_capacity_host, prepare_skopeo_certs, remove_owned_docker,
                 require_capacity, require_unmounted_sdks)


class RunnerContractTests(unittest.TestCase):
    def state(self, root):
        return {'uid': os.getuid(), 'root_name': root.name, 'sha': 'a' * 40,
                'builder': 'owned-builder', 'container': 'owned-container', 'registry_port': 1234}

    def test_skopeo_trust_directory_excludes_registry_private_keys(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            tls = root / 'tls'
            tls.mkdir()
            for name, content in {'ca.crt': b'CA trust', 'ca.key': b'private CA',
                                  'server.crt': b'not a trust anchor', 'server.key': b'private server'}.items():
                (tls / name).write_bytes(content)
            certs = prepare_skopeo_certs(root)
            self.assertEqual(certs, root / 'skopeo-certs')
            self.assertEqual([path.name for path in certs.iterdir()], ['ca.crt'])
            self.assertEqual((certs / 'ca.crt').read_bytes(), (tls / 'ca.crt').read_bytes())
            self.assertEqual((tls / 'server.key').read_bytes(), b'private server')
            self.assertEqual(certs.stat().st_mode & 0o777, 0o700)

    def test_skopeo_config_is_exact_raw_blob_not_reformatted(self):
        # Significant whitespace makes reserialization break the digest contract.
        config = (b'{ "os":"linux", "architecture":"amd64", "config":{"Labels":'
                  b'{"org.opencontainers.image.revision":"' + b'a' * 40 + b'"}} }\n')
        manifest = json.dumps({'mediaType': 'application/vnd.oci.image.manifest.v1+json',
                               'config': {'digest': 'sha256:' + hashlib.sha256(config).hexdigest()},
                               'layers': [{'digest': 'sha256:' + 'b' * 64,
                                           'mediaType': 'application/vnd.oci.image.layer.v1.tar+gzip'}]}).encode()
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            with patch('run.command') as command, patch('run.fingerprint', return_value={'sha256': 'c' * 64, 'bytes': 1}), \
                    patch('run.output', side_effect=[manifest, config]) as output:
                result = build_image(root, self.state(root))
            config_command = output.call_args_list[1].args[0]
            copy_command = command.call_args_list[2].args[0]
            self.assertEqual(copy_command[copy_command.index('--dest-cert-dir') + 1], str(root / 'skopeo-certs'))
            for call in output.call_args_list:
                inspect = call.args[0]
                self.assertEqual(inspect[inspect.index('--cert-dir') + 1], str(root / 'skopeo-certs'))
            self.assertIn('--config', config_command)
            self.assertIn('--raw', config_command)
            self.assertEqual(result['image']['config_digest'], 'sha256:' + hashlib.sha256(config).hexdigest())
            state = json.loads((root / 'state.json').read_text())
            self.assertTrue(state['image'].endswith(result['image']['manifest_digest']))

    def test_cleanup_confirms_absence_without_removal(self):
        with patch('run.command') as command, patch('run.output', side_effect=[b'unrelated\n', b'default\n']):
            remove_owned_docker(Path('/owned'), self.state(Path('/owned')))
        self.assertEqual(command.call_args_list[0].args[0], ['docker', 'info'])
        self.assertEqual(command.call_count, 1)

    def test_cleanup_removes_only_owned_names_and_confirms(self):
        with patch('run.command') as command, patch('run.output', side_effect=[
                b'unrelated\nowned-container\n', b'unrelated\n', b'owned-builder\n', b'default\n']):
            remove_owned_docker(Path('/owned'), self.state(Path('/owned')))
        self.assertEqual([call.args[0] for call in command.call_args_list], [
            ['docker', 'info'], ['docker', 'rm', '-f', 'owned-container'],
            ['docker', 'buildx', 'rm', '-f', 'owned-builder']])

    def test_cleanup_errors_and_incomplete_removal_are_not_absence(self):
        with patch('run.command', side_effect=Failed('daemon_failed')):
            with self.assertRaises(Failed):
                remove_owned_docker(Path('/owned'), self.state(Path('/owned')))
        with patch('run.command'), patch('run.output', side_effect=Failed('list_failed')):
            with self.assertRaises(Failed):
                remove_owned_docker(Path('/owned'), self.state(Path('/owned')))
        with patch('run.command', side_effect=[None, Failed('remove_failed')]), \
                patch('run.output', return_value=b'owned-container\n'):
            with self.assertRaises(Failed):
                remove_owned_docker(Path('/owned'), self.state(Path('/owned')))
        with patch('run.command'), patch('run.output', side_effect=[b'owned-container\n', b'owned-container\n']):
            with self.assertRaises(Failed):
                remove_owned_docker(Path('/owned'), self.state(Path('/owned')))

    def test_cleanup_failure_retains_retry_state(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            atomic_json(root / 'state.json', self.state(root))
            with patch('run.remove_owned_docker', side_effect=Failed('remove_failed')):
                self.assertFalse(cleanup(root))
            self.assertTrue((root / 'state.json').is_file())


class CapacityAdmissionTests(unittest.TestCase):
    identity = {'candidate_sha': 'a' * 40, 'workflow_sha': 'b' * 40, 'run_id': '12', 'attempt': 1}

    def snapshot(self, available=CAPACITY_FLOOR, parent=Path("/tmp/job")):
        return {'filesystems': {
            name: {'path': path, 'device': 7, 'fstype': 'ext4', 'mount': '/', 'available_bytes': available}
            for name, path in [('root', '/'), ('runner_temp', str(parent)), ('docker', '/var/lib/docker')]
        }, 'sdk_allocated_bytes': {str(path): 0 for path in UNUSED_SDKS}}

    def test_host_requires_disposable_ubuntu_image(self):
        env = {'GITHUB_ACTIONS': 'true', 'RUNNER_ENVIRONMENT': 'github-hosted', 'ImageOS': 'ubuntu24'}
        with patch.dict(os.environ, env, clear=True), patch('run.platform.machine', return_value='x86_64'), \
                patch('run.platform.freedesktop_os_release', return_value={'ID': 'ubuntu', 'VERSION_ID': '24.04'}):
            hosted_capacity_host()
            for key, value in [('RUNNER_ENVIRONMENT', 'self-hosted'), ('ImageOS', 'ubuntu22'),
                               ('GITHUB_ACTIONS', 'false')]:
                with self.subTest(key=key), patch.dict(os.environ, {key: value}):
                    with self.assertRaises(Failed):
                        hosted_capacity_host()

    def test_capacity_tool_output_is_bounded_and_does_not_stream_errors(self):
        with patch('run.subprocess.check_output', return_value=b'123\n') as process:
            self.assertEqual(capacity_output(['findmnt']), '123')
            self.assertEqual(process.call_args.kwargs['timeout'], 60)
            self.assertEqual(capacity_output(['/usr/bin/sudo', '/usr/bin/du']), '123')
            self.assertEqual(process.call_args.kwargs['timeout'], 180)
        self.assertIsNotNone(process.call_args.kwargs['stderr'])

    def test_capacity_timeout_reports_only_the_named_probe(self):
        args = ["/usr/bin/sudo", "/usr/bin/du", "/sensitive/fixture/path"]
        with patch('run.subprocess.check_output', side_effect=subprocess.TimeoutExpired(args, 180)):
            with self.assertRaisesRegex(Failed, '^capacity_sdk_du_timeout$'):
                capacity_output(args)

    def test_snapshot_measures_allocated_sdk_bytes_and_actual_backings(self):
        calls = []

        def output(args):
            calls.append(args)
            if args[0] == 'docker':
                return '/var/lib/docker'
            if args[0] == 'findmnt':
                return '{"filesystems":[{"fstype":"ext4","target":"/"}]}'
            return '4096 ' + args[-1]

        with patch('run.hosted_capacity_host'), \
                patch('run.Path.read_text', return_value='1 0 8:1 / / rw - ext4 /dev/root rw\n'), patch('run.capacity_output', side_effect=output), \
                patch('run.Path.stat', return_value=SimpleNamespace(st_dev=7)), \
                patch('run.Path.resolve', autospec=True, side_effect=lambda path: path), \
                patch('run.os.statvfs', return_value=SimpleNamespace(f_bavail=100, f_frsize=4096)):
            snapshot = capacity_snapshot(Path('/tmp/job'))
        self.assertEqual(set(snapshot['filesystems']), {'root', 'runner_temp', 'docker'})
        self.assertTrue(all(fs['available_bytes'] == 409600 for fs in snapshot['filesystems'].values()))
        self.assertEqual(snapshot['sdk_allocated_bytes'], {str(path): 4096 for path in UNUSED_SDKS})
        du_calls = [args for args in calls if '/usr/bin/du' in args]
        self.assertEqual(len(du_calls), len(UNUSED_SDKS))
        self.assertTrue(all('--block-size=1' in args and '--one-file-system' in args for args in du_calls))
        self.assertFalse(any('--apparent-size' in args for args in du_calls))

    def test_unknown_docker_layout_is_not_measured_as_root(self):
        with patch('run.hosted_capacity_host'), \
                patch('run.Path.read_text', return_value='1 0 8:1 / / rw - ext4 /dev/root rw\n'), patch('run.capacity_output', return_value='/mnt/docker'):
            with self.assertRaisesRegex(Failed, 'unknown_docker_root'):
                capacity_snapshot(Path('/tmp/job'))

    def test_snapshot_rejects_separate_temp_filesystem_and_redirected_sdk(self):
        for invalid in ('temp_mount', 'sdk_link'):
            def output(args):
                if args[0] == 'docker':
                    return '/var/lib/docker'
                if args[0] == 'findmnt':
                    target = '/mnt' if invalid == 'temp_mount' and '/tmp/job' in args else '/'
                    return json.dumps({'filesystems': [{'fstype': 'ext4', 'target': target}]})
                return '0 ' + args[-1]

            def resolve(path):
                return Path('/unowned') if invalid == 'sdk_link' and path == UNUSED_SDKS[0] else path

            with self.subTest(invalid=invalid), patch('run.hosted_capacity_host'), \
                patch('run.Path.read_text', return_value='1 0 8:1 / / rw - ext4 /dev/root rw\n'), \
                    patch('run.capacity_output', side_effect=output), \
                    patch('run.Path.stat', return_value=SimpleNamespace(st_dev=7)), \
                    patch('run.Path.resolve', autospec=True, side_effect=resolve), \
                    patch('run.os.statvfs', return_value=SimpleNamespace(f_bavail=100, f_frsize=4096)):
                with self.assertRaises(Failed):
                    capacity_snapshot(Path('/tmp/job'))

    def test_prepare_failure_preserves_failure_receipt_without_removal(self):
        with tempfile.TemporaryDirectory() as directory:
            parent = Path(directory)
            with patch('run.capacity_snapshot', side_effect=Failed('capacity_unknown_filesystem_layout')), \
                    patch('run.subprocess.run') as removal, patch('builtins.print'):
                self.assertEqual(capacity_step(parent, 'prepare', self.identity), 1)
            removal.assert_not_called()
            receipt = json.loads((parent / 'canvas-authority-capacity.json').read_text())
            self.assertEqual(receipt['phase'], 'before_cleanup')
            self.assertEqual(receipt['status'], 'failed')
            self.assertEqual(receipt['failure'], 'capacity_unknown_filesystem_layout')

    def test_preparation_removes_only_allowlist_but_never_admits_build(self):
        with tempfile.TemporaryDirectory() as directory:
            parent = Path(directory)
            with patch('run.capacity_snapshot', side_effect=[self.snapshot(), self.snapshot()]), \
                    patch('run.subprocess.run') as removal, patch('builtins.print'):
                self.assertEqual(capacity_step(parent, 'prepare', self.identity), 0)
            command = removal.call_args.args[0]
            self.assertEqual(command[command.index('--') + 1:], list(map(str, UNUSED_SDKS)))
            self.assertIn('--one-file-system', command)
            self.assertEqual(removal.call_args.kwargs['timeout'], 480)
            with self.assertRaisesRegex(Failed, 'not_admitted'):
                require_capacity(parent, self.identity)

    def prepare(self, parent):
        with patch('run.capacity_snapshot', side_effect=[self.snapshot(parent=parent), self.snapshot(parent=parent)]), \
                patch('run.subprocess.run'), patch('builtins.print'):
            self.assertEqual(capacity_step(parent, 'prepare', self.identity), 0)

    def test_after_tools_floor_is_exact_and_receipt_is_bound_to_attempt(self):
        for available, admitted in [(CAPACITY_FLOOR - 1, False), (CAPACITY_FLOOR, True)]:
            with self.subTest(available=available), tempfile.TemporaryDirectory() as directory:
                parent = Path(directory)
                self.prepare(parent)
                with patch('run.capacity_snapshot', return_value=self.snapshot(available, parent=parent)), patch('builtins.print'):
                    self.assertEqual(capacity_step(parent, 'admit', self.identity), 0 if admitted else 1)
                receipt = json.loads((parent / 'canvas-authority-capacity.json').read_text())
                self.assertEqual(receipt['phase'], 'after_tools')
                self.assertEqual(receipt['status'], 'admitted' if admitted else 'failed')
                if admitted:
                    require_capacity(parent, self.identity)
                    for key in self.identity:
                        with self.subTest(key=key), self.assertRaises(Failed):
                            require_capacity(parent, {**self.identity, key: 'different'})
                else:
                    with self.assertRaises(Failed):
                        require_capacity(parent, self.identity)

    def test_admission_rejects_missing_or_changed_build_backings(self):
        base = self.snapshot()
        for mutation in ('missing', 'device', 'mount'):
            snapshots = {stage: copy.deepcopy(base) for stage in ('before_cleanup', 'after_cleanup', 'after_tools')}
            if mutation == 'missing':
                del snapshots['after_tools']['filesystems']['docker']
            else:
                snapshots['after_tools']['filesystems']['docker'][mutation] = 'changed'
            with self.subTest(mutation=mutation), self.assertRaises(Failed):
                check_capacity_snapshots(snapshots)

    def test_same_device_sdk_mounts_fail_before_any_removal(self):
        root_mount = '1 0 8:1 / / rw - ext4 /dev/root rw\n'
        require_unmounted_sdks(root_mount + '2 1 8:1 / /unrelated rw - ext4 /dev/root rw\n')
        for target in ('/usr/share/swift', '/usr/share/swift/child', '/usr/share'):
            mounts = root_mount + f'2 1 8:1 / {target} rw - ext4 /dev/root rw\n'
            with self.subTest(target=target), tempfile.TemporaryDirectory() as directory:
                parent = Path(directory)
                with patch('run.hosted_capacity_host'), patch('run.Path.read_text', return_value=mounts), \
                        patch('run.subprocess.run') as removal, patch('builtins.print'):
                    self.assertEqual(capacity_step(parent, 'prepare', self.identity), 1)
                removal.assert_not_called()
                receipt = json.loads((parent / 'canvas-authority-capacity.json').read_text())
                self.assertEqual(receipt['failure'], 'capacity_sdk_mount')

    def test_mountinfo_requires_root_and_decodes_kernel_escaped_targets(self):
        root_mount = '1 0 8:1 / / rw - ext4 /dev/root rw\n'
        for encoded in (r'\040', r'\011', r'\012', r'\134'):
            with self.subTest(encoded=encoded), self.assertRaisesRegex(Failed, 'sdk_mount'):
                require_unmounted_sdks(root_mount + f'2 1 8:1 / /usr/share/swift/a{encoded}b rw - ext4 /dev/root rw\n')
        for invalid in ('', 'broken', '2 1 8:1 / relative rw - ext4 /dev/root rw\n'):
            with self.subTest(invalid=invalid), self.assertRaises(Failed):
                require_unmounted_sdks(invalid)

    def test_admission_rejects_stale_identity_and_unknown_fields_without_echo(self):
        for mutation in (*self.identity, 'unknown', 'snapshot_unknown', 'snapshot_invalid'):
            with self.subTest(mutation=mutation), tempfile.TemporaryDirectory() as directory:
                parent = Path(directory)
                self.prepare(parent)
                path = parent / 'canvas-authority-capacity.json'
                prepared = json.loads(path.read_text())
                if mutation in self.identity:
                    prepared[mutation] = 'PRIVATE_OLD_IDENTITY'
                elif mutation == 'unknown':
                    prepared['private_field'] = 'PRIVATE_OLD_IDENTITY'
                elif mutation == 'snapshot_unknown':
                    prepared['snapshots']['before_cleanup']['filesystems']['root']['private'] = 'PRIVATE_OLD_IDENTITY'
                else:
                    prepared['snapshots']['after_cleanup']['filesystems']['root']['available_bytes'] = 'PRIVATE_OLD_IDENTITY'
                atomic_json(path, prepared)
                with patch('run.capacity_snapshot') as measurement, patch('builtins.print') as printed:
                    self.assertEqual(capacity_step(parent, 'admit', self.identity), 1)
                measurement.assert_not_called()
                receipt = json.loads(path.read_text())
                self.assertEqual({key: receipt[key] for key in self.identity}, self.identity)
                self.assertEqual(receipt['snapshots'], {})
                self.assertEqual(receipt['status'], 'failed')
                self.assertEqual(receipt['phase'], 'after_tools')
                self.assertNotIn('PRIVATE', json.dumps(receipt))
                self.assertNotIn('PRIVATE', printed.call_args.args[0])

    def test_cleanup_or_admission_measurement_error_cannot_report_success(self):
        with tempfile.TemporaryDirectory() as directory:
            parent = Path(directory)
            with patch('run.capacity_snapshot', return_value=self.snapshot()), \
                    patch('run.subprocess.run', side_effect=OSError('raw sensitive detail')), patch('builtins.print'):
                self.assertEqual(capacity_step(parent, 'prepare', self.identity), 1)
            receipt = json.loads((parent / 'canvas-authority-capacity.json').read_text())
            self.assertEqual(receipt['failure'], 'capacity_measurement_failed')
            self.assertNotIn('sensitive', json.dumps(receipt))
            (parent / 'canvas-authority-capacity.json').unlink()
            self.prepare(parent)
            with patch('run.capacity_snapshot', side_effect=OSError('private details')), patch('builtins.print'):
                self.assertEqual(capacity_step(parent, 'admit', self.identity), 1)
            self.assertEqual(json.loads((parent / 'canvas-authority-capacity.json').read_text())['status'], 'failed')


if __name__ == '__main__':
    unittest.main()
