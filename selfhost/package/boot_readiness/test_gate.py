#!/usr/bin/env python3
"""Host fixture checks; not real microVM acceptance."""
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest import mock

SCRIPT = Path(__file__).resolve().parents[1] / 'verify-boot-readiness.py'
spec = importlib.util.spec_from_file_location('gate', SCRIPT)
gate = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gate)
spec = importlib.util.spec_from_file_location('guest', Path(__file__).with_name('guest_fixture.py'))
guest = importlib.util.module_from_spec(spec)
spec.loader.exec_module(guest)


class DisposableStaging(unittest.TestCase):
    def fixture(self, root):
        cache = root / 'cache/saturn-selfhost/rootfs'
        (cache / 'usr/local/bin').mkdir(parents=True)
        (cache / 'app').mkdir()
        for name in ('saturn', 'entrypoint.sh', 'isolation-probe.py', 'agent-ns.py'):
            path = cache / 'usr/local/bin' / name
            path.write_text('#!/bin/sh\nexit 0\n')
            path.chmod(0o755)
        seal = cache.parent / 'rootfs-seal.json'
        seal.write_text(json.dumps(gate.source_fingerprint(cache)))
        return cache, seal

    def test_stages_only_disposable_source_and_preserves_runtime_identity(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            cache, seal = self.fixture(root)
            runtime = cache / 'usr/local/bin/saturn'
            before = runtime.stat()
            original = runtime.read_bytes()
            result = gate.stage_candidate(root)
            self.assertEqual(runtime.read_bytes(), original)
            self.assertEqual(runtime.stat().st_mtime_ns, before.st_mtime_ns)
            self.assertEqual(result['runtime']['sha256'], hashlib.sha256(original).hexdigest())
            self.assertEqual(json.loads(seal.read_text()), gate.source_fingerprint(cache))
            self.assertEqual((cache / 'usr/local/bin/agent-ns.py').read_bytes(),
                             (gate.REPO / 'docker/agent-ns.py').read_bytes())
            self.assertEqual((cache / 'app/boot-readiness/entrypoint.sh').read_bytes(), original)

    def test_staged_probe_honors_entrypoint_explicit_python_interpreter(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            cache, _ = self.fixture(root)
            gate.stage_candidate(root)
            wrapper = cache / 'usr/local/bin/isolation-probe.py'
            fixture = root / 'stub.py'
            fixture.write_text('import sys\nassert sys.argv[1:] == ["probe"]\n')
            wrapper.write_text(wrapper.read_text().replace('/app/boot-readiness/guest_fixture.py', str(fixture)))
            checked = gate.subprocess.run(['python3', str(wrapper)], capture_output=True, text=True)
            self.assertEqual(checked.returncode, 0, checked.stderr)

    def test_refuses_invalid_original_seal_and_symlink_escape(self):
        for kind in ('unsealed', 'tampered', 'symlink'):
            with self.subTest(kind=kind), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                cache, seal = self.fixture(root)
                target = cache / 'usr/local/bin/agent-ns.py'
                original = target.read_bytes()
                if kind == 'unsealed':
                    seal.unlink()
                elif kind == 'tampered':
                    (cache / 'usr/local/bin/saturn').write_text('changed')
                else:
                    outside = root / 'outside'
                    outside.write_text('must not change')
                    target.unlink()
                    target.symlink_to(outside)
                    seal.write_text(json.dumps(gate.source_fingerprint(cache)))
                with self.assertRaises(AssertionError):
                    gate.stage_candidate(root)
                self.assertEqual(target.read_text(), 'must not change' if kind == 'symlink' else original.decode())

    def test_environment_never_inherits_mounts_providers_or_host_homes(self):
        with mock.patch.dict(os.environ, {'SATURN_MOUNTS': 'sensitive', 'OPENAI_API_KEY': 'private',
                                          'HOME': '/live', 'APPDIR': '/unrelated', 'DOCKER_CONFIG': '/live-auth'}):
            env = gate.isolated_env(Path('/disposable'), gate.IMAGE, 12345)
        self.assertNotIn('SATURN_MOUNTS', env)
        self.assertNotIn('OPENAI_API_KEY', env)
        self.assertNotIn('APPDIR', env)
        self.assertNotIn('DOCKER_CONFIG', env)
        self.assertEqual(env['HOME'], '/disposable/home')
        self.assertEqual(env['SATURN_HOME'], '/disposable/data')
        self.assertEqual(env['SATURN_BIND'], '127.0.0.1')


class GuestPreparation(unittest.TestCase):
    def test_first_boot_does_not_make_sqlite_state_public(self):
        with tempfile.TemporaryDirectory() as directory:
            data = Path(directory) / 'data'
            data.mkdir()
            state = data / 'state/boot-readiness'
            with mock.patch.object(guest, 'STATE', state), mock.patch.object(guest, 'emit'):
                guest.prepare()
            self.assertEqual((data / 'state').stat().st_mode & 0o777, 0o700)
            self.assertEqual(state.stat().st_mode & 0o777, 0o700)
            self.assertEqual((state / 'boot').read_text(), '1')

    def test_no_verified_manifest_is_reported_unknown_not_nonpublication(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            runtime = root / 'usr/local/bin/saturn'
            runtime.parent.mkdir(parents=True)
            runtime.write_bytes(b'fixture runtime')
            state = root / 'data/state/boot-readiness'
            state.mkdir(parents=True)
            (state / 'upper-witness.json').write_text('null')
            with mock.patch.object(guest, 'STATE', state), mock.patch.object(guest, 'ROOT', root / 'data/agentroot'), \
                    mock.patch.object(guest, 'Path', side_effect=lambda value: root / value.lstrip('/')), \
                    mock.patch.object(guest, 'emit') as emit:
                guest.snapshot('normal', None)
            record = emit.call_args.args[0]
            self.assertIsNone(record['readiness_published'])
            parsed = gate.parse_log('BOOT_READINESS_FIXTURE=' + json.dumps(record))
            self.assertIsNone(parsed['fixture'][0]['readiness_published'])

    def test_startup_upper_reset_cannot_be_hidden_by_a_new_witness(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            state = root / 'state'
            state.mkdir()
            upper = root / 'agentroot/upper'
            upper.mkdir(parents=True)
            with mock.patch.object(guest, 'STATE', state), mock.patch.object(guest, 'ROOT', root / 'agentroot'):
                expected = guest.upper_witness('same-image-restart')
                path = upper / '.boot-readiness-same-image-restart'
                self.assertEqual(guest.bounded_hash(path), expected)
                path.unlink()
                self.assertIsNone(guest.bounded_hash(path))
                path.symlink_to(state / 'upper-witness.json')
                self.assertIsNone(guest.bounded_hash(path))
                with self.assertRaises(FileExistsError):
                    guest.upper_witness('same-image-restart')

    def test_unsafe_preexisting_state_is_not_repaired_or_followed(self):
        with tempfile.TemporaryDirectory() as directory:
            data = Path(directory)
            parent = data / 'state'
            parent.mkdir(mode=0o755)
            with mock.patch.object(guest, 'STATE', parent / 'boot-readiness'):
                with self.assertRaises(AssertionError):
                    guest.prepare()
            self.assertEqual(parent.stat().st_mode & 0o777, 0o755)


class ProbeDiagnostics(unittest.TestCase):
    def test_only_bounded_source_frame_numbers_leave_private_probe_output(self):
        private = ('private arbitrary package/output\n'
                   '  File "/app/boot-readiness/isolation-probe.py", line 225, in main\n'
                   '  File "/app/boot-readiness/isolation-probe.py", line 33, in worker\n'
                   '  File "<string>", line 57, in <module>\n'
                   'AssertionError: private data')
        frames = guest.probe_frames(private)
        self.assertEqual(frames['isolation_probe_line'], 33)
        self.assertEqual(frames['isolation_worker_line'], 57)
        self.assertEqual(frames['isolation_failure_kind'], 'assertion')
        self.assertNotIn('private', json.dumps(frames))
        self.assertEqual(guest.probe_frames('File "<string>", line 1000000')['isolation_worker_line'], 10000)
        frames = guest.probe_frames('Permission denied private data\nsubprocess.CalledProcessError: returned non-zero exit status 100')
        self.assertEqual(frames['isolation_apt_error'], 'permission')
        self.assertEqual(frames['isolation_subprocess_exit'], 100)
        self.assertNotIn('private', json.dumps(frames))
        self.assertEqual(guest.probe_frames('LZ4F: private content')['isolation_apt_metadata_kind'], 'lz4')

    def test_timed_out_list_observation_is_unknown_not_a_startup_failure(self):
        with mock.patch.object(guest, 'worker', side_effect=guest.subprocess.TimeoutExpired('private', 45)):
            observed = guest.apt_metadata({})
        self.assertFalse(observed['apt_lists_known'])
        self.assertFalse(observed['apt_lists_scan_complete'])
        self.assertNotIn('private', json.dumps(observed))

    def test_unavailable_list_observation_is_explicitly_unknown(self):
        with mock.patch.object(guest, 'worker', return_value=mock.Mock(returncode=1, stdout='private')):
            observed = guest.apt_metadata({})
        self.assertFalse(observed['apt_lists_known'])
        self.assertTrue(all(type(value) is bool for value in observed.values()))
        self.assertNotIn('private', json.dumps(observed))


class Evidence(unittest.TestCase):
    def measurements(self):
        results = []
        for phase in gate.PHASES:
            offline = phase == 'pending-offline'
            results.append({'launcher_exit': 0, 'isolation_pass': True,
                            'base_builds': 1 if phase == 'normal' else 0, 'base_rebuilds': 0, 'base_ready': 1 if phase == 'normal' else 0,
                            'stages': [{'stage': 'release-pid1', 'pending_restore_requested': '0' if phase in ('normal', 'same-image-restart') else '1'}],
                            'fixture': [{'event': 'prepared', 'phase': phase, 'base_exists': True, 'base_stamp_safe': True, 'corrupt_cache_injected': True,
                                         'base_stamp_sha256': 'b' * 64, 'image_id_sha256': 'b' * 64, 'offline_fixture_valid': True},
                                        {'event': 'observed', 'phase': phase, 'runtime_sha256': 'a' * 64,
                                         'base_stamp_sha256': 'b' * 64, 'readiness_published': True,
                                         'packages': {'sl': True, 'hello': phase not in ('normal', 'same-image-restart'),
                                                      'cowsay': phase == 'pending-retry'},
                                         'pending_exists': offline, 'pending_attempts': 1 if offline else 0,
                                         'active_package_processes': 0, 'upper_witness_survived': True, 'offline_source_effective': True,
                                         'corrupt_cache_repaired': True, 'apt_lists_known': True, 'apt_lists_scan_complete': True,
                                         'apt_lists_lz4_valid': True, 'apt_lists_zero_lz4': False,
                                         'after_apt_lists_known': True, 'after_apt_lists_scan_complete': True,
                                         'after_apt_lists_lz4_valid': True, 'after_apt_lists_zero_lz4': False}]})
        return results

    def test_accepted_offline_readiness_retains_intent_for_online_retry(self):
        results = self.measurements()
        outcome = gate.validate_measurements(results, 'a' * 64)
        self.assertTrue(outcome['offline_readiness_published'])
        self.assertTrue(outcome['offline_pending_survived'])
        self.assertFalse(outcome['offline_package_present'])
        self.assertTrue(outcome['policy_acceptance'].startswith('PASS:'))

    def test_offline_degradation_cannot_hide_lost_intent_or_incomplete_retry(self):
        for phase, field, value in [(3, 'pending_exists', False), (3, 'pending_attempts', 0),
                                    (3, 'readiness_published', False), (3, 'active_package_processes', 1),
                                    (4, 'pending_exists', True), (4, 'pending_attempts', 1)]:
            results = self.measurements()
            results[phase]['fixture'][1][field] = value
            with self.subTest(phase=phase, field=field), self.assertRaises(AssertionError):
                gate.validate_measurements(results, 'a' * 64)
        for phase in (3, 4):
            results = self.measurements()
            results[phase]['fixture'][1]['packages']['cowsay'] = phase == 3
            with self.subTest(phase=phase, field='cowsay'), self.assertRaises(AssertionError):
                gate.validate_measurements(results, 'a' * 64)
        for field, value in [('launcher_exit', 1), ('isolation_pass', False)]:
            results = self.measurements()
            results[3][field] = value
            with self.subTest(field=field), self.assertRaises(AssertionError):
                gate.validate_measurements(results, 'a' * 64)

    def test_identity_persistence_and_recovery_regressions_are_rejected(self):
        for field, value in [('runtime_sha256', 'c' * 64), ('base_stamp_sha256', 'd' * 64),
                             ('pending_exists', True), ('active_package_processes', 1)]:
            with self.subTest(field=field):
                results = self.measurements()
                results[1]['fixture'][1][field] = value
                with self.assertRaises(AssertionError):
                    gate.validate_measurements(results, 'a' * 64)

    def test_apt_corruption_or_missing_automatic_repair_is_not_acceptance(self):
        for phase, field, value in [(1, 'apt_lists_lz4_valid', False), (0, 'after_apt_lists_zero_lz4', True),
                                    (5, 'corrupt_cache_repaired', False)]:
            results = self.measurements()
            results[phase]['fixture'][1][field] = value
            with self.assertRaises(AssertionError):
                gate.validate_measurements(results, 'a' * 64)

    def test_equal_stamps_do_not_hide_repeated_base_reconstruction(self):
        results = self.measurements()
        results[1]['base_builds'] = 1
        with self.assertRaises(AssertionError):
            gate.validate_measurements(results, 'a' * 64)
        parsed = gate.parse_log('[agent-ns] image changed -- rebuilding base\n'
                                '[agent-ns] building agent base rootfs (takes about a minute)\n')
        self.assertEqual(parsed['base_builds'], 1)
        self.assertEqual(parsed['base_rebuilds'], 1)

    def test_inactive_mirror_or_upper_reset_is_not_offline_proof(self):
        for field in ('offline_source_effective', 'upper_witness_survived'):
            results = self.measurements()
            results[3]['fixture'][1][field] = False
            with self.assertRaises(AssertionError):
                gate.validate_measurements(results, 'a' * 64)
        results = self.measurements()
        results[3]['fixture'][0]['offline_fixture_valid'] = False
        with self.assertRaises(AssertionError):
            gate.validate_measurements(results, 'a' * 64)

    def test_log_parser_discards_raw_output_and_rejects_unsafe_fixture_fields(self):
        text = ('private package stderr token\n'
                '[agent-ns] post-network readiness parent_stage=await-ready elapsed_secs=10 pending_restore_requested=1 timeout_secs=1920\n'
                'SATURN_ISOLATION_PROBE=PASS\n')
        result = gate.parse_log(text)
        self.assertTrue(result['isolation_pass'])
        self.assertEqual(result['stages'][0]['elapsed_secs'], 10)
        self.assertNotIn('private', json.dumps(result))
        for record in ({'event': 'observed', 'error': 'private'},
                       {'event': 'observed', 'phase': 'private package'},
                       {'event': 'observed', 'runtime_sha256': 'private'},
                       {'event': 'observed', 'pending_exists': 'private'},
                       {'event': 'observed', 'pending_attempts': 'private'}):
            with self.subTest(record=record), self.assertRaises(AssertionError):
                gate.parse_log('BOOT_READINESS_FIXTURE=' + json.dumps(record))


if __name__ == '__main__':
    unittest.main()
