#!/usr/bin/env python3
"""Exact-head PR329 candidate mapping; never computes release/main image tags."""
import argparse
import hashlib
import json
from pathlib import Path
import re

IMAGE = 'ghcr.io/zer0dot/saturn-tenant'
PLATFORMS = {'linux-x86_64': 'amd64', 'macos-arm64': 'arm64'}
FILES = {'linux-x86_64': ('saturn-x86_64.AppImage', 'saturn-x86_64.tar.gz'),
         'macos-arm64': ('saturn-aarch64-apple.tar.gz',)}


def checked_sha(sha):
    if not re.fullmatch(r'[0-9a-f]{40}', sha):
        raise ValueError('candidate must use a full 40-character commit SHA')
    return sha


def image_record(sha, arch, digest):
    checked_sha(sha)
    if arch not in PLATFORMS.values() or not re.fullmatch(r'sha256:[0-9a-f]{64}', digest):
        raise ValueError('invalid candidate architecture or immutable digest')
    return {'schema_version': 1, 'pr': 329, 'head_sha': sha, 'arch': arch,
            'tag': f'{IMAGE}:pr329-{sha}-{arch}', 'ref': f'{IMAGE}@{digest}',
            'digest': digest, 'revision': sha}


def file_sha(path):
    digest = hashlib.sha256()
    with path.open('rb') as file:
        for chunk in iter(lambda: file.read(1024 * 1024), b''):
            digest.update(chunk)
    return digest.hexdigest()


def launcher_record(sha, platform, dist, artifact_id, artifact_url, run_attempt=1):
    checked_sha(sha)
    expected = {name: file_sha(dist / name) for name in FILES[platform]}
    listed = {}
    for line in (dist / 'SHA256SUMS').read_text().splitlines():
        digest, name = line.split(maxsplit=1)
        listed[name.strip().lstrip('*')] = digest
    if listed != expected:
        raise ValueError('launcher bytes do not match the packaged checksum manifest')
    if run_attempt < 1 or artifact_id < 1 or not artifact_url.startswith('https://github.com/Zer0dot/saturn/actions/runs/'):
        raise ValueError('launcher must refer to an uploaded artifact from this repository')
    return {'schema_version': 1, 'pr': 329, 'head_sha': sha, 'platform': platform,
            'launcher_version': f'pr329-{sha}', 'files': expected, 'run_attempt': run_attempt,
            'artifact': {'name': f'proxy-candidate-launcher-{sha}-{platform}-attempt{run_attempt}',
                         'id': artifact_id, 'url': artifact_url}}


def candidate_record(sha, records, linux_result, run_id, run_attempt):
    checked_sha(sha)
    platforms = {}
    for platform, arch in PLATFORMS.items():
        image = json.loads((records / f'image-{arch}.json').read_text())
        launcher = json.loads((records / f'launcher-{platform}.json').read_text())
        if image != image_record(sha, arch, image['digest']):
            raise ValueError('image record does not identify this exact-head candidate')
        if (launcher['schema_version'] != 1 or launcher['pr'] != 329 or
                launcher['head_sha'] != sha or launcher['platform'] != platform or
                launcher['launcher_version'] != f'pr329-{sha}' or
                set(launcher['files']) != set(FILES[platform]) or
                not 1 <= launcher['run_attempt'] <= run_attempt or
                launcher['artifact']['name'] != f'proxy-candidate-launcher-{sha}-{platform}-attempt{launcher["run_attempt"]}' or
                launcher['artifact']['id'] < 1 or
                launcher['artifact']['url'] != f'https://github.com/Zer0dot/saturn/actions/runs/{run_id}/artifacts/{launcher["artifact"]["id"]}' or
                not all(re.fullmatch(r'[0-9a-f]{64}', value) for value in launcher['files'].values())):
            raise ValueError('launcher record does not identify this exact-head candidate')
        platforms[platform] = {'image': image, 'launcher': launcher,
                               'behavioral_gate': {'required': True,
                                                   'result': linux_result if arch == 'amd64' else 'pending-human-HVF'}}
    if linux_result not in ('success', 'failure', 'cancelled', 'skipped'):
        raise ValueError('invalid Linux KVM gate result')
    if run_id < 1 or run_attempt < 1:
        raise ValueError('candidate must identify its workflow run and attempt')
    return {'schema_version': 1, 'pr': 329, 'candidates': {sha: {
        'run_id': run_id, 'run_attempt': run_attempt, 'platforms': platforms}}}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest='command', required=True)
    image = commands.add_parser('image')
    image.add_argument('--arch', choices=PLATFORMS.values(), required=True)
    image.add_argument('--digest', required=True)
    launcher = commands.add_parser('launcher')
    launcher.add_argument('--platform', choices=PLATFORMS, required=True)
    launcher.add_argument('--dist', type=Path, required=True)
    launcher.add_argument('--artifact-id', type=int, required=True)
    launcher.add_argument('--artifact-url', required=True)
    launcher.add_argument('--run-attempt', type=int, required=True)
    candidate = commands.add_parser('candidate')
    candidate.add_argument('--records', type=Path, required=True)
    candidate.add_argument('--linux-result', required=True)
    candidate.add_argument('--run-id', type=int, required=True)
    candidate.add_argument('--run-attempt', type=int, required=True)
    for command in (image, launcher, candidate):
        command.add_argument('--sha', required=True)
        command.add_argument('--output', type=Path, required=True)
    args = parser.parse_args()
    if args.command == 'image':
        record = image_record(args.sha, args.arch, args.digest)
    elif args.command == 'launcher':
        record = launcher_record(args.sha, args.platform, args.dist, args.artifact_id, args.artifact_url, args.run_attempt)
    else:
        record = candidate_record(args.sha, args.records, args.linux_result, args.run_id, args.run_attempt)
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(record, indent=2, sort_keys=True) + '\n')


if __name__ == '__main__':
    main()
