#!/usr/bin/env python3
"""Publish the self-host release X.Y.Z and move ghcr :latest to it.

    selfhost/publish-release.py X.Y.Z [--release-id N]

Run it once selfhost-release.yml has drafted `selfhost-vX.Y.Z` and its notes
are reviewed. It:

1. publishes that draft (by release ID) as Latest, refusing anything but the
   expected draft: the one selfhost-v<X.Y.Z> draft with the release assets
   (and, given --release-id, that exact release), not older than Latest, whose
   image installs can pull;
2. dispatches the strict selfhost-promote.yml for X.Y.Z on main and waits for
   the run;
3. checks that ghcr :latest has the digest of :selfhost-vX.Y.Z, reading the
   registry anonymously, the way installs do.

Any failure exits non-zero, naming the state things are left in and the exact
command that retries the promote. It is safe to re-run after a partial
failure: a release already published as Latest skips straight to the promote,
and the promote leaves a :latest that already matches untouched. Needs `gh`
logged in with rights to publish releases and dispatch workflows on the repo.
"""
import importlib.util
import json
import re
import subprocess
import sys
import time
from pathlib import Path

WORKFLOW = 'selfhost-promote.yml'
# The assets selfhost-release.yml attaches to the draft (`gh release create`).
ASSETS = ('saturn-x86_64.AppImage', 'saturn-x86_64.tar.gz', 'saturn-aarch64-apple.tar.gz',
          'SHA256SUMS')
# Native bundles a release launcher downloads for its own version.
NATIVE_PLATFORMS = ('linux-x86_64', 'macos-aarch64')


def assets(version):
    """Every asset the draft for `version` must carry."""
    return ASSETS + tuple(f'saturn-native-{version}-{p}.tar.gz' for p in NATIVE_PLATFORMS)
RUN_URL = re.compile(r'/actions/runs/(\d+)')

_spec = importlib.util.spec_from_file_location(
    'selfhost_promote', Path(__file__).resolve().parent.parent / '.github/scripts/selfhost-promote.py')
promote = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(promote)
REPO = promote.REPO


class Failed(Exception):
    """A step failed; the message says what state the release and :latest are in."""


def gh(*args, capture=True):
    """Run gh; (exit code, stdout). Its stderr (and uncaptured stdout) goes to the terminal."""
    done = subprocess.run(['gh', *args], stdout=subprocess.PIPE if capture else None, text=True)
    return done.returncode, done.stdout or ''


def gh_json(*args):
    code, out = gh(*args)
    if code != 0:
        raise Failed(f'`gh {" ".join(args)}` failed (exit {code}); nothing was changed by this step.')
    return json.loads(out)


def retry(version):
    return (f'Retry the promote with:\n'
            f'  selfhost/publish-release.py {version}\n'
            f'or dispatch it directly:\n'
            f'  gh workflow run {WORKFLOW} --repo {REPO} --ref main -f version={version}')


class LookupFailed(Exception):
    """Reading the Latest release failed for a reason other than there being none."""


def latest_tag():
    """The Latest release's tag; None only when GitHub answers 404 (no Latest release)."""
    code, out = gh('api', f'repos/{REPO}/releases/latest', '--jq', '.tag_name')
    if code == 0:
        return out.strip()
    try:  # on an HTTP error gh prints the JSON error body (not the --jq result) to stdout
        status = str(json.loads(out).get('status'))
    except (ValueError, AttributeError):
        status = None
    if status == '404':
        return None
    raise LookupFailed(f'gh exit {code}, HTTP status {status or "unknown"}')


def require_public_image(tag):
    """Fail unless the release image is readable anonymously, the way installs pull it."""
    try:
        found = promote.image(promote.registry_token(), tag)
    except Exception as error:  # urllib/registry errors: report the state, not a traceback
        raise Failed(f'{promote.IMAGE}:{tag} is not anonymously readable ({error}); if its ghcr '
                     f'package is private, make it public, then re-run. Nothing was changed.') from None
    if found is None:
        raise Failed(f'{promote.IMAGE}:{tag} does not exist. Nothing was changed.')


def publish(version, release_id=None, poll=2.0, attempts=15):
    """Publish the draft selfhost-v<version> as Latest; no-op if it already is."""
    tag = f'selfhost-v{version}'
    code, out = gh('api', '--paginate', f'repos/{REPO}/releases',
                   '--jq', f'.[] | select(.tag_name == "{tag}")')
    if code != 0:
        raise Failed(f'listing {REPO} releases failed (gh exit {code}). Nothing was changed.')
    releases = [json.loads(line) for line in out.splitlines() if line.strip()]
    if not releases:
        raise Failed(f'{REPO} has no release or draft {tag}: run selfhost-release.yml '
                     f'with version={version} first. Nothing was changed.')
    if len(releases) > 1:
        ids = ', '.join(str(release['id']) for release in releases)
        raise Failed(f'{REPO} has {len(releases)} releases named {tag} (IDs {ids}); '
                     f'delete the stray drafts by hand, then re-run. Nothing was changed.')
    release = releases[0]
    if release_id is not None and release['id'] != release_id:
        raise Failed(f'{tag} is release ID {release["id"]}, not the expected {release_id}. '
                     f'Nothing was changed.')
    if release.get('prerelease'):
        raise Failed(f'{tag} (ID {release["id"]}) is a prerelease, not a release draft. '
                     f'Nothing was changed.')
    try:
        current = latest_tag()
    except LookupFailed as error:
        raise Failed(f'reading the Latest release of {REPO} failed ({error}); refusing to '
                     f'publish {tag} without knowing it. Nothing was changed.') from None
    if not release.get('draft'):
        if current != tag:
            raise Failed(f'{tag} (ID {release["id"]}) is published but the Latest release is '
                         f'{current or "unset"}; refusing to promote it. Nothing was changed.')
        print(f'{tag} (ID {release["id"]}) is already published as Latest; skipping to the promote.')
        return
    missing = [name for name in assets(version) if name not in {asset['name'] for asset in release.get('assets', [])}]
    if missing:
        raise Failed(f'draft {tag} (ID {release["id"]}) is missing {", ".join(missing)}; it is not '
                     f'the draft selfhost-release.yml makes. Nothing was changed.')
    current_version = promote.semver((current or '').removeprefix('selfhost-v'))
    if current_version and current_version > promote.semver(version):
        raise Failed(f'the Latest release is {current}, newer than {tag}; publishing would make an '
                     f'older release Latest. Nothing was changed.')
    require_public_image(tag)
    code, _ = gh('api', '-X', 'PATCH', f'repos/{REPO}/releases/{release["id"]}',
                 '-F', 'draft=false', '-f', 'make_latest=true')
    if code != 0:
        raise Failed(f'publishing draft {tag} (ID {release["id"]}) failed (gh exit {code}). Check '
                     f'https://github.com/{REPO}/releases: if it is still a draft, nothing '
                     f'changed; re-run `selfhost/publish-release.py {version}` either way.')
    for _ in range(attempts):
        try:
            if latest_tag() == tag:
                break
        except LookupFailed:
            pass
        time.sleep(poll)
    else:
        raise Failed(f'published {tag} (ID {release["id"]}), but could not confirm it is the Latest '
                     f'release; check https://github.com/{REPO}/releases and mark it Latest '
                     f'if needed. :latest is unchanged. Then: {retry(version)}')
    print(f'published {tag} (ID {release["id"]}) as Latest.')


def dispatch(version, poll=2.0, attempts=30):
    """Dispatch the strict promote on main; the run ID."""
    listing = ('run', 'list', '--repo', REPO, '--workflow', WORKFLOW, '--event', 'workflow_dispatch',
               '--branch', 'main', '--limit', '20', '--json', 'databaseId')
    try:
        before = {run['databaseId'] for run in gh_json(*listing)}
    except Failed:
        raise Failed(f'selfhost-v{version} is published, but listing {WORKFLOW} runs failed, so it '
                     f'was not dispatched; :latest is unchanged. {retry(version)}') from None
    code, out = gh('workflow', 'run', WORKFLOW, '--repo', REPO, '--ref', 'main', '-f', f'version={version}')
    if code != 0:
        raise Failed(f'selfhost-v{version} is published, but dispatching {WORKFLOW} failed '
                     f'(gh exit {code}); :latest is unchanged. {retry(version)}')
    found = RUN_URL.search(out)
    if found:
        return int(found[1])
    for _ in range(attempts):
        try:
            new = {run['databaseId'] for run in gh_json(*listing)} - before
        except Failed:
            new = set()
        if len(new) == 1:
            return new.pop()
        if len(new) > 1:
            raise Failed(f'selfhost-v{version} is published and {WORKFLOW} was dispatched, but '
                         f'{len(new)} new promote runs appeared ({", ".join(map(str, sorted(new)))}); '
                         f'check them and :latest by hand. {retry(version)}')
        time.sleep(poll)
    raise Failed(f'selfhost-v{version} is published and {WORKFLOW} was dispatched, but its run did '
                 f'not appear; check https://github.com/{REPO}/actions/workflows/{WORKFLOW}. '
                 f'{retry(version)}')


def verify(version):
    """Fail unless ghcr :latest has the digest of :selfhost-v<version>."""
    try:
        token = promote.registry_token()
        target = promote.image(token, f'selfhost-v{version}')
        current = promote.image(token, 'latest')
    except Exception as error:  # urllib/registry errors: report the state, not a traceback
        raise Failed(f'selfhost-v{version} is published and the promote run succeeded, but reading '
                     f'{promote.IMAGE} failed ({error}); check :latest by hand. {retry(version)}')
    print(f':latest           {promote.describe(current)}')
    print(f':selfhost-v{version} {promote.describe(target)}')
    if target is None or current is None or current[0] != target[0]:
        raise Failed(f'selfhost-v{version} is published, but {promote.IMAGE}:latest is '
                     f'{promote.describe(current)} while :selfhost-v{version} is '
                     f'{promote.describe(target)}; installs still pull the old image. '
                     f'{retry(version)}')


def main(argv, poll=2.0):
    release_id = None
    if len(argv) == 3 and argv[1] == '--release-id' and argv[2].isdigit():
        release_id, argv = int(argv[2]), argv[:1]
    if len(argv) != 1 or not re.fullmatch(r'\d+\.\d+\.\d+', argv[0]):
        print('usage: selfhost/publish-release.py X.Y.Z [--release-id N]', file=sys.stderr)
        return 2
    version = argv[0]
    try:
        publish(version, release_id, poll=poll)
        run = dispatch(version, poll=poll)
        url = f'https://github.com/{REPO}/actions/runs/{run}'
        print(f'waiting for promote run {url}')
        code, _ = gh('run', 'watch', str(run), '--repo', REPO, '--exit-status', '--interval', '10',
                     capture=False)
        if code != 0:
            raise Failed(f'selfhost-v{version} is published, but promote run {url} failed; '
                         f':latest may not have moved (see the run). {retry(version)}')
        verify(version)
    except Failed as error:
        print(f'error: {error}', file=sys.stderr)
        return 1
    print(f'done: selfhost-v{version} is published as Latest and {promote.IMAGE}:latest points at it.')
    return 0


if __name__ == '__main__':
    sys.exit(main(sys.argv[1:]))
