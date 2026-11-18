#!/usr/bin/env python3
"""Point ghcr saturn-tenant:latest at the published self-host release image.

`saturn update` pulls :latest, so it may only name the image of the release
Zer0dot/saturn-selfhost marks Latest (published; never a draft or prerelease).
Registry reads are anonymous: exactly what installs see. :latest never moves to
an older version label unless ALLOW_DOWNGRADE=true (an explicit rollback).

`plan` env: VERSION (optional; must be the Latest release), DRY_RUN,
ALLOW_DOWNGRADE, STRICT (a held downgrade fails instead of warning), SAFETY_NET
(the scheduled backstop: a move it makes is a skipped release dispatch), GH_TOKEN.
Writes promote/source/digest/heal to $GITHUB_OUTPUT. `verify <digest>` checks
:latest.
"""
import hashlib
import json
import os
import re
import sys
import urllib.error
import urllib.request

RELEASE_API = 'https://api.github.com/repos/Zer0dot/saturn-selfhost/releases/latest'
REGISTRY = 'https://ghcr.io'
REPOSITORY = 'zer0dot/saturn-tenant'
IMAGE = f'ghcr.io/{REPOSITORY}'
VERSION_LABEL = 'org.opencontainers.image.version'
MANIFEST_TYPES = ', '.join([
    'application/vnd.oci.image.index.v1+json',
    'application/vnd.docker.distribution.manifest.list.v2+json',
    'application/vnd.oci.image.manifest.v1+json',
    'application/vnd.docker.distribution.manifest.v2+json',
])
SEMVER = re.compile(r'(\d+)\.(\d+)\.(\d+)')


class Refused(Exception):
    """The published release cannot be promoted as-is."""


class Downgrade(Exception):
    """:latest carries a newer version than the published release."""


def release_version(release, requested):
    """The X.Y.Z of the Latest release; `requested`, if given, must match it."""
    tag = release.get('tag_name') or ''
    if release.get('draft') or release.get('prerelease'):
        raise Refused(f'release {tag} is a draft or prerelease')
    match = re.fullmatch(r'selfhost-v(\d+\.\d+\.\d+)', tag)
    if not match:
        raise Refused(f'Latest release tag {tag!r} is not selfhost-vX.Y.Z')
    if requested and requested != match[1]:
        raise Refused(f'{requested} is not the published Latest release ({tag})')
    return match[1]


def semver(label):
    match = SEMVER.fullmatch(label or '')
    return tuple(map(int, match.groups())) if match else None


def decide(version, current, target, allow_downgrade):
    """True when :latest must move to `target`.

    current/target are (digest, version label or None) for :latest and
    :selfhost-v<version>, or None when that tag does not exist.
    """
    if target is None:
        raise Refused(f'{IMAGE}:selfhost-v{version} does not exist')
    if target[1] not in (None, version):
        raise Refused(f'{IMAGE}:selfhost-v{version} is labelled {target[1]}')
    if current is not None and current[0] == target[0]:
        return False
    newer = current is not None and semver(current[1]) is not None \
        and semver(current[1]) > semver(version)
    if newer and not allow_downgrade:
        raise Downgrade(f'{IMAGE}:latest is {current[1]}, newer than the published Latest '
                        f'{version}; not rolling installs back (allow_downgrade overrides)')
    return True


def fetch(url, accept=None, token=None):
    request = urllib.request.Request(url)
    if accept:
        request.add_header('Accept', accept)
    if token:
        # Unredirected: blob reads redirect to signed storage URLs.
        request.add_unredirected_header('Authorization', f'Bearer {token}')
    with urllib.request.urlopen(request, timeout=30) as response:
        return response.read()


def latest_release():
    try:
        return json.loads(fetch(RELEASE_API, 'application/vnd.github+json',
                                os.environ.get('GH_TOKEN')))
    except urllib.error.HTTPError as error:
        if error.code == 404:
            raise Refused('Zer0dot/saturn-selfhost has no published Latest release')
        raise


def registry_token():
    url = f'{REGISTRY}/token?scope=repository:{REPOSITORY}:pull'
    return json.loads(fetch(url))['token']


def image(token, reference):
    """(digest, linux/amd64 version label) of IMAGE:reference, None if absent."""
    try:
        body = fetch(f'{REGISTRY}/v2/{REPOSITORY}/manifests/{reference}', MANIFEST_TYPES, token)
    except urllib.error.HTTPError as error:
        if error.code == 404:
            return None
        raise
    manifest = json.loads(body)
    if 'manifests' in manifest:
        child = next((entry['digest'] for entry in manifest['manifests']
                      if entry.get('platform', {}).get('os') == 'linux'
                      and entry['platform'].get('architecture') == 'amd64'), None)
        if child is None:
            raise Refused(f'{IMAGE}:{reference} has no linux/amd64 image')
        manifest = json.loads(fetch(f'{REGISTRY}/v2/{REPOSITORY}/manifests/{child}',
                                    MANIFEST_TYPES, token))
    config = json.loads(fetch(f'{REGISTRY}/v2/{REPOSITORY}/blobs/{manifest["config"]["digest"]}',
                              token=token))
    labels = config.get('config', {}).get('Labels') or {}
    return 'sha256:' + hashlib.sha256(body).hexdigest(), labels.get(VERSION_LABEL)


def describe(found):
    return 'absent' if found is None else f'{found[0]} ({found[1] or "unlabelled"})'


def output(env, **values):
    path = env.get('GITHUB_OUTPUT')
    if path:
        with open(path, 'a') as sink:
            sink.writelines(f'{key}={value}\n' for key, value in values.items())


def plan(env):
    strict = env.get('STRICT') == 'true'
    try:
        version = release_version(latest_release(), env.get('VERSION', '').strip())
        token = registry_token()
        current, target = image(token, 'latest'), image(token, f'selfhost-v{version}')
        print(f'published Latest  selfhost-v{version}')
        print(f':latest           {describe(current)}')
        print(f':selfhost-v{version} {describe(target)}')
        promote = decide(version, current, target, env.get('ALLOW_DOWNGRADE') == 'true')
    except Refused as error:
        print(f'::error::{error}')
        return 1
    except Downgrade as error:
        print(f'::{"error" if strict else "warning"}::{error}')
        output(env, promote='false')
        return 1 if strict else 0
    if not promote:
        print(':latest already matches the published release')
    elif env.get('DRY_RUN') == 'true':
        print(f'dry run: would retag :latest -> {IMAGE}@{target[0]}')
        promote = False
    heal = promote and env.get('SAFETY_NET') == 'true'
    output(env, promote=str(promote).lower(), source=f'{IMAGE}@{target[0]}', digest=target[0],
           heal=str(heal).lower())
    return 0


def verify(digest):
    current = image(registry_token(), 'latest')
    print(f':latest {describe(current)}')
    if current is None or current[0] != digest:
        print(f'::error::{IMAGE}:latest is not {digest}')
        return 1
    return 0


if __name__ == '__main__':
    if sys.argv[1:2] == ['verify']:
        sys.exit(verify(sys.argv[2]))
    sys.exit(plan(os.environ))
