#!/usr/bin/env python3
"""Print the licenses of the Go modules linked into one prebuilt binary.

Usage: go-notices.py <name> <binary>
The module list is the build info Go embeds in the binary; the license files
come from each module's archive on the Go module proxy.
"""
import io
import re
import subprocess
import sys
import zipfile
from concurrent.futures import ThreadPoolExecutor

LICENSE_FILE = re.compile(r'(licen[sc]e|copying|copyright|notice|patents)([-._].*)?', re.IGNORECASE)
# A `=>` line names the module that replaces the one above it.
MODULE = re.compile(rb'^dep\t(\S+\tv\S+)[^\n]*(?:\n=>\t(\S+\tv\S+)[^\n]*)?$', re.MULTILINE)


def fetch(url):
    return subprocess.run(['curl', '-fsSL', '--retry', '3', '--retry-all-errors', url],
                          check=True, stdout=subprocess.PIPE).stdout


def build_info(content):
    """The Go toolchain and the (path, version) of each module in a binary."""
    modules = {(replaced or used).decode() for used, replaced in MODULE.findall(content)}
    # A 32-byte header, then the toolchain version behind its length byte.
    header = content.find(b'\xff Go buildinf:')
    if header < 0 or not modules:
        sys.exit('ERROR: the binary has no Go build info')
    start = header + 33
    toolchain = content[start:start + content[start - 1]].decode()
    return toolchain, sorted(tuple(module.split('\t')) for module in modules)


def module_licenses(module):
    # The proxy spells an upper-case letter as `!` and its lower case.
    path, version = (re.sub('[A-Z]', lambda c: '!' + c[0].lower(), part) for part in module)
    archive = zipfile.ZipFile(io.BytesIO(fetch(f'https://proxy.golang.org/{path}/@v/{version}.zip')))
    return [archive.read(name).decode(errors='replace').strip() for name in archive.namelist()
            if LICENSE_FILE.fullmatch(name.rsplit('/', 1)[-1]) and not name.endswith('.go')]


def main():
    name, binary = sys.argv[1:]
    with open(binary, 'rb') as file:
        toolchain, modules = build_info(file.read())
    with ThreadPoolExecutor(8) as pool:
        licenses = dict(zip(modules, pool.map(module_licenses, modules)))

    standard = fetch(f'https://raw.githubusercontent.com/golang/go/{toolchain}/LICENSE')
    used_by = {standard.decode().strip(): [f'Go standard library {toolchain}']}
    for module, texts in licenses.items():
        # A nested module can rely on the license of the module that contains it.
        texts = texts or next((licenses[parent] for parent in reversed(modules)
                               if module[0].startswith(parent[0] + '/')), [])
        if not texts:
            sys.exit(f'ERROR: {" ".join(module)} has no license file')
        for text in dict.fromkeys(texts):
            used_by.setdefault(text, []).append(' '.join(module))

    print(f'Go modules in {name}\n{"=" * 64}\n')
    for text, users in used_by.items():
        print(*(f'- {user}' for user in users), '', text, '', '-' * 64, '', sep='\n')


if __name__ == '__main__':
    main()
