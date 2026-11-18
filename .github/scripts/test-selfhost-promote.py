#!/usr/bin/env python3
"""Exercise the :latest promotion policy with release/registry fixtures."""
import importlib.util
import io
from contextlib import redirect_stdout
from pathlib import Path
import tempfile
import unittest

spec = importlib.util.spec_from_file_location(
    'promote', Path(__file__).with_name('selfhost-promote.py'))
promote = importlib.util.module_from_spec(spec)
spec.loader.exec_module(promote)

PUBLISHED_47 = {'tag_name': 'selfhost-v0.2.47', 'draft': False, 'prerelease': False}
IMAGE_47 = ('sha256:47', '0.2.47')
IMAGE_48 = ('sha256:48', '0.2.48')


class ReleaseSelection(unittest.TestCase):
    def test_only_a_published_selfhost_release_is_promotable(self):
        self.assertEqual(promote.release_version(PUBLISHED_47, ''), '0.2.47')
        for release in [dict(PUBLISHED_47, draft=True), dict(PUBLISHED_47, prerelease=True),
                        dict(PUBLISHED_47, tag_name='v0.2.47'), {}]:
            with self.subTest(release=release), self.assertRaises(promote.Refused):
                promote.release_version(release, '')

    def test_dispatched_version_must_be_the_published_latest(self):
        self.assertEqual(promote.release_version(PUBLISHED_47, '0.2.47'), '0.2.47')
        with self.assertRaises(promote.Refused):
            promote.release_version(PUBLISHED_47, '0.2.48')


class LatestPointer(unittest.TestCase):
    def test_moves_forward_to_the_published_image(self):
        self.assertTrue(promote.decide('0.2.48', IMAGE_47, IMAGE_48, False))
        self.assertTrue(promote.decide('0.2.48', None, IMAGE_48, False))
        self.assertTrue(promote.decide('0.2.48', ('sha256:old', None), IMAGE_48, False))

    def test_already_current_is_a_no_op(self):
        self.assertFalse(promote.decide('0.2.48', IMAGE_48, IMAGE_48, False))

    def test_an_unpublished_newer_image_is_never_rolled_back_implicitly(self):
        with self.assertRaises(promote.Downgrade):
            promote.decide('0.2.47', IMAGE_48, IMAGE_47, False)
        self.assertTrue(promote.decide('0.2.47', IMAGE_48, IMAGE_47, True))

    def test_versions_compare_numerically(self):
        with self.assertRaises(promote.Downgrade):
            promote.decide('0.2.9', ('sha256:10', '0.2.10'), ('sha256:9', '0.2.9'), False)

    def test_missing_or_mislabelled_release_image_is_refused(self):
        for target in [None, ('sha256:48', '0.2.47')]:
            with self.subTest(target=target), self.assertRaises(promote.Refused):
                promote.decide('0.2.48', IMAGE_47, target, False)


class PlanRun(unittest.TestCase):
    def run_plan(self, registry, **env):
        originals = promote.latest_release, promote.registry_token, promote.image
        promote.latest_release = lambda: PUBLISHED_47
        promote.registry_token = lambda: 'token'
        promote.image = lambda token, reference: registry.get(reference)
        try:
            with tempfile.NamedTemporaryFile('r') as sink, redirect_stdout(io.StringIO()):
                code = promote.plan(dict(env, GITHUB_OUTPUT=sink.name))
                return code, dict(line.strip().split('=', 1) for line in sink)
        finally:
            promote.latest_release, promote.registry_token, promote.image = originals

    def test_held_downgrade_warns_on_schedule_and_fails_a_real_dispatch(self):
        registry = {'latest': IMAGE_48, 'selfhost-v0.2.47': IMAGE_47}
        self.assertEqual(self.run_plan(registry), (0, {'promote': 'false'}))
        self.assertEqual(self.run_plan(registry, STRICT='true')[0], 1)

    def test_dry_run_reports_without_promoting(self):
        registry = {'latest': ('sha256:46', '0.2.46'), 'selfhost-v0.2.47': IMAGE_47}
        code, outputs = self.run_plan(registry, DRY_RUN='true')
        self.assertEqual((code, outputs['promote']), (0, 'false'))
        code, outputs = self.run_plan(registry)
        self.assertEqual((code, outputs['promote'], outputs['source']),
                         (0, 'true', 'ghcr.io/zer0dot/saturn-tenant@sha256:47'))

    def test_safety_net_flags_only_a_move_it_had_to_make(self):
        lagging = {'latest': ('sha256:46', '0.2.46'), 'selfhost-v0.2.47': IMAGE_47}
        code, outputs = self.run_plan(lagging, SAFETY_NET='true')
        self.assertEqual((code, outputs['promote'], outputs['heal']), (0, 'true', 'true'))
        current = {'latest': IMAGE_47, 'selfhost-v0.2.47': IMAGE_47}
        code, outputs = self.run_plan(current, SAFETY_NET='true')
        self.assertEqual((code, outputs['promote'], outputs['heal']), (0, 'false', 'false'))
        held = {'latest': IMAGE_48, 'selfhost-v0.2.47': IMAGE_47}
        self.assertEqual(self.run_plan(held, SAFETY_NET='true'), (0, {'promote': 'false'}))
        code, outputs = self.run_plan(lagging, VERSION='0.2.47', STRICT='true')
        self.assertEqual((code, outputs['promote'], outputs['heal']), (0, 'true', 'false'))

    def test_dispatch_naming_an_unpublished_version_fails(self):
        registry = {'latest': IMAGE_48, 'selfhost-v0.2.47': IMAGE_47}
        self.assertEqual(self.run_plan(registry, VERSION='0.2.48', DRY_RUN='true')[0], 1)


if __name__ == '__main__':
    unittest.main()
