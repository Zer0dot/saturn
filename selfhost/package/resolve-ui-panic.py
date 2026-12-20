"""Run in a checkout of the WASM revision printed in desktop diagnostics."""

import argparse
from pathlib import Path


def file_key(path):
    key = 2166136261
    for byte in path.encode():
        key = ((key ^ byte) * 16777619) & 0xFFFFFFFF
    return key


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('file_key', type=int)
    args = parser.parse_args()
    source = Path(__file__).resolve().parents[2] / 'crates/saturn-app-client/src'
    for path in source.rglob('*.rs'):
        if args.file_key and file_key(path.relative_to(source).as_posix()) == args.file_key:
            print(path.relative_to(source.parents[2]))
            break
    else:
        parser.error('unknown file key for this revision')
