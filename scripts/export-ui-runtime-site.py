#!/usr/bin/env python3
"""Export only the already-compiled static client for immutable review reuse.

Never reads runtime state, credentials, DBs, sockets, or container files. This is
an artifact export, not another client build and not a deployment.
"""
import argparse
import gzip
import hashlib
import io
import json
from pathlib import Path
import subprocess
import tarfile

ROOT = Path(__file__).resolve().parents[1]
BUILD_COMMAND = 'dx build --release --platform web --no-default-features --features web,ui-production'
ALLOWED_SUFFIXES = {'.html', '.js', '.wasm', '.css', '.svg', '.png', '.webp', '.jpg',
                    '.jpeg', '.gif', '.ico', '.woff', '.woff2', '.ttf', '.map'}
MAX_FILES = 2000
MAX_BYTES = 256 * 1024**2
MAX_ARCHIVE_BYTES = 128 * 1024**2


def digest(data):
    return hashlib.sha256(data).hexdigest()


def collect(site):
    """Reject links/special/unknown files and cap exact bytes before archiving."""
    if site.is_symlink() or not site.is_dir():
        raise ValueError('a regular compiled public directory is required')
    files, total = {}, 0
    for path in sorted(site.rglob('*')):
        if path.is_symlink():
            raise ValueError('static export does not follow symlinks')
        if path.is_dir():
            continue
        if not path.is_file() or path.suffix.lower() not in ALLOWED_SUFFIXES:
            raise ValueError('static export contains a non-static or unknown file')
        size = path.stat().st_size
        total += size
        if total > MAX_BYTES or len(files) >= MAX_FILES:
            raise ValueError('static export exceeds its bounded size/count')
        data = path.read_bytes()
        if len(data) != size:
            raise ValueError('static asset changed while exporting')
        files[path.relative_to(site).as_posix()] = data
    if 'index.html' not in files or not any(name.endswith('.wasm') for name in files):
        raise ValueError('compiled client index and WASM are required')
    return files


def archive(files, destination):
    # Fixed metadata makes the receipt content-addressable across artifact reuse.
    with destination.open('wb') as raw:
        with gzip.GzipFile(filename='', fileobj=raw, mode='wb', mtime=0) as gz:
            with tarfile.open(fileobj=gz, mode='w', format=tarfile.PAX_FORMAT) as tar:
                for name, data in files.items():
                    info = tarfile.TarInfo('public/' + name)
                    info.size, info.mode, info.mtime = len(data), 0o644, 0
                    tar.addfile(info, io.BytesIO(data))
    if destination.stat().st_size > MAX_ARCHIVE_BYTES:
        destination.unlink()
        raise ValueError('static archive exceeds its compressed byte limit')


def command(*args):
    return subprocess.check_output(args, cwd=ROOT, text=True).strip()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--site', type=Path, required=True)
    parser.add_argument('--output', type=Path, required=True)
    args = parser.parse_args()
    site, output = args.site.absolute(), args.output.resolve()
    if site.is_symlink():
        raise ValueError('compiled public root cannot be a symlink')
    site = site.resolve(strict=True)
    if output == site or site in output.parents:
        raise ValueError('artifact output must not be inside the compiled site')
    if command('git', 'status', '--porcelain', '--untracked-files=no'):
        raise ValueError('tracked source must be clean for exact-head export')
    files = collect(site)
    output.mkdir(parents=True, exist_ok=True)
    tar_path = output / 'compiled-site.tar.gz'
    archive(files, tar_path)
    manifest = {
        'schema': 1,
        'source_head': command('git', 'rev-parse', 'HEAD'),
        'source_tracked_clean': True,
        'source_directory': 'crates/saturn-app-client',
        'build_command': BUILD_COMMAND,
        'build_output': str(site.relative_to(ROOT)),
        'toolchains': {'dx': command('dx', '--version'),
                       'rustc': command('rustc', '--version', '--verbose'),
                       'cargo': command('cargo', '--version')},
        'files': {name: {'bytes': len(data), 'sha256': digest(data)} for name, data in files.items()},
        'total_bytes': sum(map(len, files.values())),
        'archive': {'name': tar_path.name, 'bytes': tar_path.stat().st_size,
                    'sha256': digest(tar_path.read_bytes()), 'root': 'public/'},
        'limits': {'files': MAX_FILES, 'bytes': MAX_BYTES, 'archive_bytes': MAX_ARCHIVE_BYTES},
    }
    manifest_path = output / 'compiled-site-manifest.json'
    manifest_path.write_text(json.dumps(manifest, indent=2) + '\n')
    receipt = {'source_head': manifest['source_head'], 'archive': manifest['archive'],
               'manifest': {'name': manifest_path.name, 'sha256': digest(manifest_path.read_bytes())}}
    (output / 'compiled-site-receipt.json').write_text(json.dumps(receipt, indent=2) + '\n')
    print(json.dumps(receipt))


if __name__ == '__main__':
    main()
