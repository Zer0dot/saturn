#!/usr/bin/env python3
"""Host-only UI/operator smoke. Output is deliberately limited to safe markers."""
import argparse
import http.client
from http.cookies import SimpleCookie
from html.parser import HTMLParser
import json
import os
from pathlib import Path
import re
import stat
import sys
from urllib.parse import urljoin, urlsplit
import uuid


class SmokeFailure(Exception):
    pass


def require(value, stage):
    if not value:
        raise SmokeFailure(stage)


def operator_token(root):
    root = Path(root).resolve(strict=True)
    if sys.platform == 'darwin':
        directory = Path(os.environ['HOME']) / 'Library/Application Support/saturn-selfhost'
    else:
        directory = Path(os.environ['XDG_CONFIG_HOME']) / 'saturn-selfhost'
    path = directory / 'secrets.env'
    resolved = path.resolve(strict=True)
    require(root in resolved.parents, 'secret-outside-disposable-state')
    current = path
    while current.resolve() != root:
        require(not current.is_symlink(), 'secret-symlink')
        current = current.parent
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC)
    try:
        info = os.fstat(fd)
        require(stat.S_ISREG(info.st_mode) and info.st_uid == os.getuid() and
                stat.S_IMODE(info.st_mode) == 0o600 and info.st_size < 16384, 'secret-permissions')
        with os.fdopen(fd, 'r') as file:
            fd = None
            values = [line.strip().split('=', 1)[1] for line in file
                      if line.startswith('SATURN_SELFHOST__OPERATOR_TOKEN=')]
        require(len(values) == 1 and re.fullmatch(r'[0-9a-fA-F]{32,}', values[0]), 'secret-format')
        return values[0]
    finally:
        if fd is not None:
            os.close(fd)


class Assets(HTMLParser):
    def __init__(self):
        super().__init__()
        self.urls = []

    def handle_starttag(self, tag, attrs):
        for key, value in attrs:
            if tag in ('script', 'link') and key in ('src', 'href') and value:
                self.urls.append(value)


def asset_path(html, origin):
    parser = Assets()
    parser.feed(html)
    # Dioxus also injects module imports directly into inline script tags.
    parser.urls += re.findall(r'''["']([^"'\s<>]+\.(?:js|mjs|css|wasm)(?:\?[^"'\s<>]*)?)["']''', html)
    for value in parser.urls:
        url = urlsplit(urljoin(origin + '/', value))
        if (url.scheme + '://' + url.netloc == origin and url.path.startswith('/assets/') and
                re.search(r'\.(?:js|mjs|css|wasm)$', url.path) and not url.fragment):
            return url.path + ('?' + url.query if url.query else '')
    raise SmokeFailure('ui-no-core-asset')


class Client:
    def __init__(self, origin):
        url = urlsplit(origin)
        require(url.scheme == 'http' and url.hostname == '127.0.0.1' and url.port and
                url.path == '' and not url.query and not url.fragment and
                url.netloc == f'127.0.0.1:{url.port}',
                'non-loopback-origin')
        self.origin, self.port, self.cookies = origin, url.port, {}
        self.host = url.netloc
        self.cookie_attributes = {}

    def request(self, method, path, body=None, *, origin_header=True, extra_headers=None):
        # Direct loopback only: no HTTP_PROXY, redirects, credential-bearing URL,
        # subprocess arguments, on-disk cookie jars, or request/body logging.
        headers = {'Host': self.host, 'Sec-Fetch-Site': 'same-origin'}
        if origin_header is not None:
            headers['Origin'] = self.origin if origin_header is True else origin_header
        if extra_headers:
            headers.update(extra_headers)
        if self.cookies:
            headers['Cookie'] = '; '.join(f'{key}={value}' for key, value in self.cookies.items())
        payload = None
        if body is not None:
            payload = json.dumps(body).encode()
            headers['Content-Type'] = 'application/json'
        connection = http.client.HTTPConnection('127.0.0.1', self.port, timeout=20)
        try:
            connection.request(method, path, payload, headers)
            response = connection.getresponse()
            data = response.read(32 * 1024 * 1024 + 1)
            require(len(data) <= 32 * 1024 * 1024, 'response-too-large')
            for key, value in response.getheaders():
                if key.lower() == 'set-cookie':
                    cookie = SimpleCookie(); cookie.load(value)
                    for name in ('saturn_user', 'saturn_operator'):
                        if name in cookie:
                            self.cookies[name] = cookie[name].coded_value
                            self.cookie_attributes[name] = {
                                key: cookie[name][key] for key in ('secure', 'httponly', 'path')
                            }
            return response.status, response.getheader('Content-Type', ''), data
        finally:
            connection.close()


def smoke(origin, root):
    client = Client(origin)
    status, kind, body = client.request('GET', '/')
    require(status == 200 and 'text/html' in kind.lower(), 'ui-html')
    html = body.decode('utf-8')
    require('<html' in html.lower() and re.search(r'''\bid\s*=\s*(?:"main"|'main'|main(?:\s|>))''', html), 'ui-document')
    path = asset_path(html, origin)
    status, kind, body = client.request('GET', path)
    require(status == 200 and body and 'text/html' not in kind.lower() and
            not body.lstrip().lower().startswith((b'<!doctype html', b'<html')), 'ui-static-asset')
    extension = Path(urlsplit(path).path).suffix
    if extension in ('.js', '.mjs'):
        require('javascript' in kind.lower(), 'ui-javascript')
    elif extension == '.css':
        require('text/css' in kind.lower(), 'ui-css')
    elif extension == '.wasm':
        require('application/wasm' in kind and body.startswith(b'\x00asm'), 'ui-wasm')
    status, _, body = client.request('POST', '/api/v1/login',
                                     {'display_name': 'Isolation-smoke-' + uuid.uuid4().hex[:8]})
    require(status == 200 and bool(client.cookies.get('saturn_user')) and
            isinstance(json.loads(body).get('id'), str), 'name-login')
    status, _, body = client.request('GET', '/api/v1/graph')
    require(status == 403 and json.loads(body).get('code') == 'human_authority_required', 'name-only-denied')
    token = operator_token(root)
    status, _, _ = client.request('POST', '/api/v1/operator/session', {'token': token})
    require(status == 204 and bool(client.cookies.get('saturn_operator')), 'operator-exchange')
    status, _, body = client.request('GET', '/api/v1/graph')
    graph = json.loads(body)
    require(status == 200 and isinstance(graph.get('nodes'), list) and
            isinstance(graph.get('edges'), list), 'operator-management')


PUBLIC_ORIGIN = 'https://isolation.invalid'


def public_origin_smoke(endpoint, root):
    # All connections still go to validated 127.0.0.1. Synthetic Host/Origin
    # model the HTTP hop AFTER TLS termination; this does not test VM TLS.
    client = Client(endpoint)
    client.host, client.origin = 'isolation.invalid', PUBLIC_ORIGIN
    token = operator_token(root)
    status, _, _ = client.request('POST', '/api/v1/operator/session', {'token': token})
    require(status == 204, 'public-operator-exchange')
    attributes = client.cookie_attributes.get('saturn_operator', {})
    require(client.cookies.get('saturn_operator') and attributes.get('secure') and
            attributes.get('httponly') and attributes.get('path') == '/api/v1',
            'public-secure-capability')
    status, _, _ = client.request('GET', '/api/v1/graph')
    require(status in (401, 403), 'public-missing-identity')
    operator = client.cookies.pop('saturn_operator')
    status, _, body = client.request('POST', '/api/v1/login',
                                     {'display_name': 'Isolation-public-' + uuid.uuid4().hex[:8]})
    require(status == 200 and client.cookies.get('saturn_user') and
            isinstance(json.loads(body).get('id'), str), 'public-name-login')
    status, _, _ = client.request('GET', '/api/v1/graph')
    require(status == 403, 'public-name-only-denied')
    client.cookies['saturn_operator'] = operator
    spoof = {'X-Forwarded-Proto': 'http', 'X-Saturn-External-Proto': 'http',
             'X-Forwarded-Host': 'foreign.invalid'}
    status, _, body = client.request('GET', '/api/v1/graph', extra_headers=spoof)
    graph = json.loads(body)
    require(status == 200 and isinstance(graph.get('nodes'), list) and
            isinstance(graph.get('edges'), list), 'public-management')
    # The real guest's production resolver must confirm the fixed configured
    # HTTPS origin. No request follows this GitHub form or contacts GitHub.
    status, _, body = client.request('GET', '/api/v1/auth/github/app/new', extra_headers=spoof)
    require(status == 200 and (PUBLIC_ORIGIN + '/api/v1/auth/github/callback').encode() in body,
            'public-guest-canonical-origin')
    for label, origin, headers in (
        ('opaque', 'null', None), ('foreign', 'https://foreign.invalid', None),
        ('missing', None, None), ('spoofed-proto', 'http://isolation.invalid', spoof),
        ('spoofed-host', PUBLIC_ORIGIN, {'Host': 'foreign.invalid'}),
    ):
        status, _, _ = client.request('POST', '/api/v1/operator/session', {'token': token},
                                     origin_header=origin, extra_headers=headers)
        require(status == 403, 'public-deny-' + label)
    # Capabilities cannot cross the independent public and local origins.
    local = Client(endpoint)
    local.cookies = dict(client.cookies)
    status, _, _ = local.request('GET', '/api/v1/graph')
    require(status == 403, 'public-cap-denied-locally')
    local.cookies.pop('saturn_operator')
    status, _, _ = local.request('POST', '/api/v1/operator/session', {'token': token})
    require(status == 204 and local.cookies.get('saturn_operator'), 'public-config-local-bootstrap')
    status, _, _ = local.request('GET', '/api/v1/graph')
    require(status == 200, 'public-config-local-management')
    client.cookies['saturn_operator'] = local.cookies['saturn_operator']
    status, _, _ = client.request('GET', '/api/v1/graph')
    require(status == 403, 'local-cap-denied-publicly')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--origin', default='http://127.0.0.1:19000')
    parser.add_argument('--disposable-root', required=True)
    parser.add_argument('--verify-public-origin', action='store_true')
    args = parser.parse_args()
    try:
        smoke(args.origin, args.disposable_root)
        if args.verify_public_origin:
            public_origin_smoke(args.origin, args.disposable_root)
    except SmokeFailure as error:
        print(f'SATURN_STACK_SMOKE=FAIL ({error})', file=sys.stderr)
        return 1
    except Exception:
        # Never let a traceback/HTTP body/header echo a token or signed cookie.
        print('SATURN_STACK_SMOKE=FAIL (unexpected-response-or-host-state)', file=sys.stderr)
        return 1
    if args.verify_public_origin:
        print('SATURN_PUBLIC_ORIGIN_SMOKE=PASS (https://isolation.invalid; HTTP-hop-not-TLS)')
    print('SATURN_STACK_SMOKE=PASS')
    return 0


if __name__ == '__main__':
    sys.exit(main())
