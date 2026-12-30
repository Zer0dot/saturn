#!/usr/bin/env python3
"""Exercise the :latest promotion policy with release/registry fixtures."""
import importlib.util
import io
import json
import re
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
import tempfile
import unittest
import urllib.error

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location(
    'promote', Path(__file__).with_name('selfhost-promote.py'))
promote = importlib.util.module_from_spec(spec)
spec.loader.exec_module(promote)
spec = importlib.util.spec_from_file_location(
    'publish_release', ROOT / 'selfhost/publish-release.py')
publish = importlib.util.module_from_spec(spec)
spec.loader.exec_module(publish)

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

    def test_held_downgrade_warns_on_a_dry_run_and_fails_a_real_dispatch(self):
        registry = {'latest': IMAGE_48, 'selfhost-v0.2.47': IMAGE_47}
        self.assertEqual(self.run_plan(registry, DRY_RUN='true'), (0, {'promote': 'false'}))
        self.assertEqual(self.run_plan(registry, STRICT='true')[0], 1)

    def test_dry_run_reports_without_promoting(self):
        registry = {'latest': ('sha256:46', '0.2.46'), 'selfhost-v0.2.47': IMAGE_47}
        code, outputs = self.run_plan(registry, DRY_RUN='true')
        self.assertEqual((code, outputs['promote']), (0, 'false'))
        code, outputs = self.run_plan(registry)
        self.assertEqual((code, outputs['promote'], outputs['source']),
                         (0, 'true', 'ghcr.io/zer0dot/saturn@sha256:47'))

    def test_strict_dispatch_of_the_published_version_promotes(self):
        lagging = {'latest': ('sha256:46', '0.2.46'), 'selfhost-v0.2.47': IMAGE_47}
        code, outputs = self.run_plan(lagging, VERSION='0.2.47', STRICT='true')
        self.assertEqual((code, outputs['promote'], outputs['digest']), (0, 'true', 'sha256:47'))
        current = {'latest': IMAGE_47, 'selfhost-v0.2.47': IMAGE_47}
        code, outputs = self.run_plan(current, VERSION='0.2.47', STRICT='true')
        self.assertEqual((code, outputs['promote']), (0, 'false'))

    def test_dispatch_naming_an_unpublished_version_fails(self):
        registry = {'latest': IMAGE_48, 'selfhost-v0.2.47': IMAGE_47}
        self.assertEqual(self.run_plan(registry, VERSION='0.2.48', DRY_RUN='true')[0], 1)


class ReleaseWorkflows(unittest.TestCase):
    def test_workflows_build_retag_and_prune_the_promoted_image(self):
        texts = {path.name: path.read_text() for path in (ROOT / '.github/workflows').glob('*.yml')}
        named = {name: set(re.findall(r'ghcr\.io/[\w-]+/[\w-]+', text)) for name, text in texts.items()}
        self.assertEqual({name: images for name, images in named.items() if images},
                         {name: {promote.IMAGE} for name in
                          ('saturn-image.yml', 'selfhost-promote.yml', 'selfhost-release.yml')})
        owner, package = promote.REPOSITORY.split('/')
        self.assertRegex(texts['ghcr-cleanup.yml'], rf'\n +owner: {owner}\n +package: {package}\n')

    def test_update_checks_accept_a_repository_without_a_release(self):
        message = 'no published releases found'
        launcher = (ROOT / 'crates/saturn-selfhost/src/selfupdate.rs').read_text()
        self.assertIn(f'"{message} for {{REPO}}"', launcher)
        workflow = (ROOT / '.github/workflows/selfhost-release.yml').read_text()
        mac = re.search(r'grep -E "([^"]+)" "\$RUNNER_TEMP/update\.log"', workflow)[1]
        self.assertRegex(f'warning: launcher self-update failed: {message} for {promote.REPO}', mac)
        self.assertIn(f'= releases ]; then want="{message}"', workflow)


ASSETS = [{'name': name} for name in publish.assets('0.2.49')]
DRAFT_49 = {'id': 4900, 'tag_name': 'selfhost-v0.2.49', 'draft': True, 'prerelease': False,
            'assets': ASSETS}


class FakeGh:
    """gh for selfhost/publish-release.py: releases, Latest, promote runs and ghcr :latest.

    A dispatched promote run moves ghcr :latest to :selfhost-v<version> unless
    `promote_moves` is False (its run still "succeeds"), so the digest check is
    what has to catch it.
    """

    def __init__(self, releases, latest, registry, watch=0, run_url=True, promote_moves=True,
                 latest_status=None, private=False):
        self.releases, self.latest, self.registry = releases, latest, registry
        self.latest_status = latest_status  # an HTTP error status for the Latest lookup
        self.watch, self.run_url, self.promote_moves = watch, run_url, promote_moves
        self.private = private  # the ghcr package refuses anonymous reads
        self.runs, self.calls = [7000], []

    def __call__(self, *args, capture=True):
        self.calls.append(args)
        if args[:2] == ('api', '--paginate'):
            tag = re.search(r'tag_name == "([^"]+)"', args[-1])[1]
            return 0, ''.join(json.dumps(r) + '\n' for r in self.releases if r['tag_name'] == tag)
        if args[:2] == ('api', f'repos/{publish.REPO}/releases/latest'):
            if self.latest_status or not self.latest:
                status = self.latest_status or '404'
                return 1, json.dumps({'message': 'error', 'status': status})
            return 0, self.latest + '\n'
        if args[:3] == ('api', '-X', 'PATCH'):
            release = next(r for r in self.releases if args[3].endswith(f'/{r["id"]}'))
            release['draft'] = False
            self.latest = release['tag_name']
            return 0, ''
        if args[:2] == ('run', 'list'):
            return 0, json.dumps([{'databaseId': run} for run in self.runs])
        if args[:2] == ('workflow', 'run'):
            version = args[-1].removeprefix('version=')
            self.runs.append(self.runs[-1] + 1)
            if self.promote_moves:
                self.registry['latest'] = self.registry[f'selfhost-v{version}']
            url = f'https://github.com/{publish.REPO}/actions/runs/{self.runs[-1]}\n'
            return 0, url if self.run_url else ''
        if args[:2] == ('run', 'watch'):
            return self.watch, ''
        raise AssertionError(f'unexpected gh {args}')

    def registry_token(self):
        if self.private:
            raise urllib.error.HTTPError(promote.REGISTRY, 403, 'Forbidden', {}, None)
        return 'token'

    def made(self, *prefix):
        return [call for call in self.calls if call[:len(prefix)] == prefix]


class PublishRelease(unittest.TestCase):
    def run_script(self, fake, *options, version='0.2.49'):
        originals = publish.gh, publish.promote.registry_token, publish.promote.image
        publish.gh = fake
        publish.promote.registry_token = fake.registry_token
        publish.promote.image = lambda token, reference: fake.registry.get(reference)
        out, err = io.StringIO(), io.StringIO()
        try:
            with redirect_stdout(out), redirect_stderr(err):
                code = publish.main([version, *options], poll=0)
        finally:
            publish.gh, publish.promote.registry_token, publish.promote.image = originals
        return code, out.getvalue(), err.getvalue()

    def fake(self, release=None, latest='selfhost-v0.2.48', **options):
        registry = {'latest': IMAGE_48, 'selfhost-v0.2.48': IMAGE_48,
                    'selfhost-v0.2.49': ('sha256:49', '0.2.49')}
        return FakeGh([dict(release or DRAFT_49)], latest, registry, **options)

    def test_publishes_the_draft_by_id_then_promotes_and_verifies(self):
        for run_url in (True, False):
            with self.subTest(run_url=run_url):
                fake = self.fake(run_url=run_url)
                code, out, err = self.run_script(fake)
                self.assertEqual((code, err), (0, ''))
                self.assertEqual(fake.made('api', '-X', 'PATCH'), [(
                    'api', '-X', 'PATCH', f'repos/{publish.REPO}/releases/4900',
                    '-F', 'draft=false', '-f', 'make_latest=true')])
                self.assertEqual(fake.made('workflow', 'run'), [(
                    'workflow', 'run', 'selfhost-promote.yml', '--repo', publish.REPO,
                    '--ref', 'main', '-f', 'version=0.2.49')])
                self.assertEqual(fake.made('run', 'watch')[0][2], '7001')
                order = [call[:2] for call in fake.calls if call[:2] in {
                    ('api', '-X'), ('workflow', 'run'), ('run', 'watch')}]
                self.assertEqual(order, [('api', '-X'), ('workflow', 'run'), ('run', 'watch')])
                self.assertEqual(fake.registry['latest'][0], 'sha256:49')
                self.assertIn('done: selfhost-v0.2.49 is published as Latest', out)

    def test_the_expected_release_id_is_published(self):
        fake = self.fake()
        code, out, err = self.run_script(fake, '--release-id', '4900')
        self.assertEqual((code, err), (0, ''))
        self.assertEqual(fake.made('api', '-X', 'PATCH')[0][3],
                         f'repos/{publish.REPO}/releases/4900')

    def test_a_rerun_after_the_publish_skips_to_the_promote(self):
        fake = self.fake(dict(DRAFT_49, draft=False), latest='selfhost-v0.2.49')
        code, out, err = self.run_script(fake)
        self.assertEqual((code, err), (0, ''))
        self.assertEqual(fake.made('api', '-X', 'PATCH'), [])
        self.assertEqual(len(fake.made('workflow', 'run')), 1)
        self.assertIn('already published as Latest; skipping to the promote', out)

    def test_a_latest_digest_mismatch_fails_with_the_state_and_retry(self):
        fake = self.fake(promote_moves=False)
        code, out, err = self.run_script(fake)
        self.assertEqual(code, 1)
        self.assertIn(':latest is sha256:48 (0.2.48) while :selfhost-v0.2.49 is sha256:49', err)
        self.assertIn('installs still pull the old image', err)
        self.assertIn('gh workflow run selfhost-promote.yml --repo Zer0dot/saturn --ref main '
                      '-f version=0.2.49', err)

    def test_a_failed_promote_run_fails_with_the_state_and_retry(self):
        fake = self.fake(watch=1)
        code, out, err = self.run_script(fake)
        self.assertEqual(code, 1)
        self.assertIn('selfhost-v0.2.49 is published, but promote run', err)
        self.assertIn('selfhost/publish-release.py 0.2.49', err)

    def test_anything_but_the_expected_draft_is_refused_untouched(self):
        cases = {
            'no such release': (dict(DRAFT_49, tag_name='selfhost-v0.2.50'), 'selfhost-v0.2.48'),
            'missing an asset': (dict(DRAFT_49, assets=ASSETS[1:]), 'selfhost-v0.2.48'),
            'missing a native bundle': (dict(DRAFT_49, assets=[
                a for a in ASSETS if not a['name'].endswith('-macos-aarch64.tar.gz')]), 'selfhost-v0.2.48'),
            'native bundles of another version': (dict(DRAFT_49, assets=[
                {'name': a['name'].replace('0.2.49', '0.2.48')} for a in ASSETS]), 'selfhost-v0.2.48'),
            'prerelease': (dict(DRAFT_49, prerelease=True), 'selfhost-v0.2.48'),
            'published, not Latest': (dict(DRAFT_49, draft=False), 'selfhost-v0.2.48'),
            'older than Latest': (DRAFT_49, 'selfhost-v0.2.50'),
        }
        for name, (release, latest) in cases.items():
            with self.subTest(name):
                fake = self.fake(release, latest)
                code, out, err = self.run_script(fake)
                self.assertEqual(code, 1)
                self.assertIn('Nothing was changed.', err)
                self.assertEqual(fake.made('api', '-X', 'PATCH') + fake.made('workflow', 'run'), [])
        fake = self.fake()
        code, out, err = self.run_script(fake, '--release-id', '4901')
        self.assertEqual(code, 1)
        self.assertIn('selfhost-v0.2.49 is release ID 4900, not the expected 4901', err)
        self.assertEqual(fake.made('api', '-X', 'PATCH') + fake.made('workflow', 'run'), [])
        fake = self.fake()
        fake.releases.append(dict(DRAFT_49, id=4901))
        code, out, err = self.run_script(fake)
        self.assertEqual(code, 1)
        self.assertIn('2 releases named selfhost-v0.2.49 (IDs 4900, 4901)', err)

    def test_an_image_installs_cannot_pull_is_refused_before_publishing(self):
        absent = self.fake()
        del absent.registry['selfhost-v0.2.49']
        for fake, reason in [(self.fake(private=True), 'is not anonymously readable'), (absent, 'does not exist')]:
            with self.subTest(reason):
                code, out, err = self.run_script(fake)
                self.assertEqual(code, 1)
                self.assertIn(f'ghcr.io/zer0dot/saturn:selfhost-v0.2.49 {reason}', err)
                self.assertIn('Nothing was changed.', err)
                self.assertEqual(fake.made('api', '-X', 'PATCH') + fake.made('workflow', 'run'), [])

    def test_a_failed_latest_lookup_refuses_before_publishing(self):
        for status in ('502', '403'):
            with self.subTest(status=status):
                fake = self.fake(latest='selfhost-v0.2.50', latest_status=status)
                code, out, err = self.run_script(fake)
                self.assertEqual(code, 1)
                self.assertIn(f'reading the Latest release of {publish.REPO} failed', err)
                self.assertIn('Nothing was changed.', err)
                self.assertEqual(fake.made('api', '-X', 'PATCH') + fake.made('workflow', 'run'), [])

    def test_a_repo_with_no_latest_release_publishes_the_draft(self):
        fake = self.fake(latest=None)
        code, out, err = self.run_script(fake)
        self.assertEqual((code, err), (0, ''))
        self.assertEqual(len(fake.made('api', '-X', 'PATCH')), 1)

    def test_the_version_argument_must_be_x_y_z(self):
        for argv in ([], ['v0.2.49'], ['0.2'], ['0.2.49', 'extra'], ['0.2.49', '--release-id'],
                     ['0.2.49', '--release-id', 'x'], ['--release-id', '4900', '0.2.49']):
            with self.subTest(argv=argv), redirect_stderr(io.StringIO()):
                self.assertEqual(publish.main(argv, poll=0), 2)


if __name__ == '__main__':
    unittest.main()
