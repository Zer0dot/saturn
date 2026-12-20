"""Run under dbus-run-session -- xvfb-run -a, with the packaged helper as argv[1]."""

from contextlib import contextmanager
import os
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from queue import Queue
from selectors import DefaultSelector, EVENT_READ
import signal
import struct
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Thread
from time import monotonic
import zlib


painted = Queue()


class Canvas(BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path.startswith('/paint/'):
            painted.put(self.path)
            self.send_response(204)
            self.end_headers()
            return
        if self.path == '/attachment':
            self.send_response(200)
            self.send_header('Content-Type', 'text/html')
            self.send_header('Content-Disposition', 'attachment; filename="test.html"')
            self.end_headers()
            self.wfile.write(b'<p>Save this file</p>')
            return
        self.send_response(200)
        self.send_header('Content-Type', 'text/html')
        self.send_header('Cache-Control', 'no-store')
        self.end_headers()
        if self.server.diagnostics:
            self.wfile.write(b'''<!doctype html><style>button {width:200px;height:60px}</style>
            <button id="saturn-copy-live">Copy</button><script>
            const html = document.documentElement;
            const copy = document.querySelector('button');
            const secret = 'bad-input-canary';
            function signal(kind) {
                html.dataset.saturnSignal = kind;
                document.dispatchEvent(new Event('saturn-health'));
            }
            const bootstrap = location.hash === '#operator=' + 'a_1-'.repeat(8);
            if (bootstrap) {
                document.cookie = 'fixture=authorized; SameSite=Strict; Path=/';
                history.replaceState(null, '', '/c/team_1-');
            }
            html.dataset.saturnHealth = 'abcdef987654,151,121,501,3,1234,8';
            addEventListener('load', () => {
                if (location.hash || !document.cookie.includes('fixture=authorized') ||
                    window.webkit?.messageHandlers?.saturnHealth || !html.dataset.saturnDesktop)
                    return fetch('/paint/failed');
                fetch(bootstrap ? '/paint/ready' : '/paint/reloaded');
            });
            addEventListener('keydown', e => {
                if (e.key === '5') {
                    copy.click();
                    signal('panic,1,2,3,' + secret);
                    signal('panic,' + secret.repeat(50000));
                    fetch('/paint/synthetic');
                }
                if (e.key === '6') {
                    signal('page');
                    const until = performance.now() + 60000;
                    while (performance.now() < until) {}
                }
                if (e.key === '7') { fetch('/paint/trap'); signal('trap'); }
                if (e.key === '8') signal('panic,314159,24,6');
            });
            </script>''')
            return
        self.wfile.write(b'''<style>
            * { margin:0; } a { display:block; width:200px; height:80px; }
            </style>
            <textarea id="production-composer-text" data-composer-owner="1:agent"
                      style="position:absolute;left:440px;top:10px"></textarea>
            <a target="_blank" rel="noopener" href="/api/v1/auth/github/app/new?owner=test">GitHub</a>
            <a target="_blank" href="/attachment">Download</a>
            <a download="example.txt" id="file">Blob</a>
            <div style="display:flex">
                <a target="_blank" rel="noopener noreferrer" href="/api/v1/mcp/oauth/launch">Connect</a>
                <a target="_blank" rel="noopener noreferrer" href="/c/team_1-/api/v1/mcp/oauth/launch">Team</a>
            </div>
            <script>
            for (const link of document.querySelectorAll('a[rel~="noreferrer"]'))
                link.hash = 'ab09'.repeat(16);
            for (const event of ['drawn', 'redocked'])
                addEventListener(event, () => fetch('/paint/' + event), true);
            </script>''')
        self.wfile.write(Path(__file__).with_name('window-scene.html').read_bytes())
        if self.path.startswith('/?scene-window='):
            return
        self.wfile.write(b'''<script>
            if (!navigator.userAgent.includes('SaturnDesktop/1')) throw Error('Missing desktop marker');
            document.getElementById('file').href = URL.createObjectURL(new Blob(['example']));
            let page = 'unexpected';
            if (location.hash === '#operator=' + 'a_1-'.repeat(8)) {
                page = document.cookie.includes('fixture=local') ? 'restored' : 'authorized';
                document.cookie = 'fixture=local; Max-Age=600; SameSite=Strict; Path=/';
                history.replaceState(null, '', '/c/team_1-');
            } else if (!location.hash && document.cookie.includes('fixture=local')) {
                page = location.pathname === '/' ? 'shared' : 'github';
            }
            const composer = document.getElementById('production-composer-text');
            const focusComposer = () => {
                composer.focus();
                composer.value = 'draft';
                composer.select();
                if (window.webkit?.messageHandlers?.pastePNG) return fetch('/paint/exposed');
                // Switch draft after the observer has started the first read.
                addEventListener('paste', () => {
                    composer.dataset.composerOwner = '2:other';
                    fetch('/paint/switched');
                }, {once:true});
                fetch(document.activeElement === composer && document.hasFocus() ? '/paint/focused' : '/paint/unfocused');
            };
            composer.oninput = () => {
                if (composer.value === 'synthetic') fetch('/paint/typed');
            };
            composer.oninvalid = () => fetch('/paint/invalid');
            composer.onpaste = async event => {
                const files = [...event.clipboardData.files];
                if (!files.length) return;
                event.preventDefault();
                if (composer.dataset.composerOwner === '1:agent') return;
                const file = files[0];
                const image = await createImageBitmap(file);
                const kept = composer.value === 'draft';
                fetch(`/paint/pasted-${files.length}-${file.type}-${image.width}x${image.height}-${kept}`);
                composer.select();
            };
            const html = document.documentElement;
            const custom = JSON.stringify({
                ZoomIn: {key: 'i', ctrl: true, alt: false, shift: false},
                NewWindow: {key: 'j', ctrl: true, alt: false, shift: true},
                CloseWindow: {key: '+', ctrl: false, alt: true, shift: false}
            });
            function sync() {
                if (localStorage.map) html.dataset.saturnKeymap = localStorage.map;
                else delete html.dataset.saturnKeymap;
            }
            sync();
            addEventListener('storage', () => {
                sync();
                fetch('/paint/synced');
            });
            addEventListener('wheel', e => {
                if (e.ctrlKey) fetch('/paint/leaked-wheel');
            });
            addEventListener('keydown', e => {
                if (e.key === 'F8') {
                    e.preventDefault();
                    focusComposer();
                }
                if (e.key === '4') {
                    requestAnimationFrame(() => fetch('/paint/width-' + innerWidth));
                }
                if (e.key === '1' || e.key === '2') {
                    if (e.key === '1') localStorage.map = custom;
                    else localStorage.removeItem('map');
                    sync();
                } else if (e.key === '3') {
                    html.toggleAttribute('data-saturn-key-capture');
                    fetch('/paint/toggled');
                } else if (['t', 'w', 'J', '+'].includes(e.key)) {
                    e.preventDefault();
                    fetch('/paint/key-' + e.key);
                }
            });
            requestAnimationFrame(() => requestAnimationFrame(() => fetch('/paint/' + page)));
            </script>''')


def xdo(*args):
    return subprocess.check_output(['xdotool', *args], text=True, timeout=10).strip()


def windows():
    return set(xdo('search', '--onlyvisible', '--name', '^Saturn$').splitlines())


def close(window, key='ctrl+w'):
    xdo('windowfocus', window, 'key', key)
    wait_closed(window)


def wait_closed(window):
    deadline = monotonic() + 10
    while window in xdo('search', '--onlyvisible', '--name', '.').splitlines():
        if monotonic() >= deadline:
            raise AssertionError('Window did not close')


@contextmanager
def launched(command, url, expected):
    with subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE) as ui:
        try:
            ui.stdin.write(url)
            ui.stdin.close()
            with DefaultSelector() as selector:
                selector.register(ui.stdout, EVENT_READ)
                assert selector.select(20) and ui.stdout.readline() == b'READY\n'
            assert painted.get(timeout=15) == expected
            first, = windows()
            yield first, ui
            xdo('windowfocus', first, 'key', 'ctrl+w')
            assert ui.wait(timeout=10) == 0
        finally:
            if ui.poll() is None:
                ui.kill()


def width(window):
    xdo('windowfocus', window, 'key', '4')
    return int(painted.get(timeout=10).removeprefix('/paint/width-'))


def check_zoom(window, original, percent):
    deadline = monotonic() + 10
    while abs(width(window) - original * 100 / percent) > 1:
        if monotonic() >= deadline:
            raise AssertionError(f'Expected {percent}% page zoom')


def check_paste(window):
    # Never touch a user's desktop clipboard when running this smoke locally.
    if ('xvfb-run' not in os.environ.get('XAUTHORITY', '') or not os.environ['DISPLAY'].startswith(':')
            or os.environ.get('WAYLAND_DISPLAY')):
        raise RuntimeError('Run with xvfb-run and WAYLAND_DISPLAY unset')
    xdo('windowfocus', window, 'key', 'F8')
    focus = painted.get(timeout=10)
    assert focus == '/paint/focused', focus

    def chunk(kind, data):
        return struct.pack('!I', len(data)) + kind + data + struct.pack('!I', zlib.crc32(kind + data))

    png = (b'\x89PNG\r\n\x1a\n' + chunk(b'IHDR', struct.pack('!IIBBBBB', 320, 240, 8, 2, 0, 0, 0))
           + chunk(b'IDAT', zlib.compress((b'\0' + b'\x00\x66\xaa' * 320) * 240)) + chunk(b'IEND', b''))
    for mime, payload, expected in [
        ('image/png', png, '/paint/pasted-1-image/png-320x240-true'),
        ('UTF8_STRING', b'synthetic', '/paint/typed'),
    ]:
        subprocess.run(['xclip', '-selection', 'clipboard', '-target', mime], input=payload, check=True, timeout=5)
        if mime == 'image/png':
            xdo('key', 'ctrl+v')
            assert painted.get(timeout=10) == '/paint/switched'
        xdo('key', 'ctrl+v')
        actual = painted.get(timeout=10)
        assert actual == expected, actual


def terminate_renderer(pid):
    # Only the disposable fixture's own WebContent child, even under bwrap.
    children = Path(f'/proc/{pid}/task').glob('*/children')
    for child in {int(c) for f in children for c in f.read_text().split()}:
        try:
            fd = os.pidfd_open(child)
            try:
                proc = Path(f'/proc/{child}')
                if int((proc / 'stat').read_text().rsplit(')', 1)[1].split()[1]) != pid:
                    continue
                if (proc / 'cmdline').read_bytes().split(b'\0')[0].endswith(b'/WebKitWebProcess'):
                    signal.pidfd_send_signal(fd, signal.SIGKILL)
                    return True
                if terminate_renderer(child):
                    return True
            finally:
                os.close(fd)
        except (FileNotFoundError, ProcessLookupError):
            continue
    return False


def check_diagnostics(command, url, port):
    journal = Path(os.environ['XDG_DATA_HOME']) / 'saturn' / str(port) / 'health.bin'

    def clipboard():
        return subprocess.check_output(['xclip', '-selection', 'clipboard', '-o'], timeout=5)

    def copied(kind, native=False):
        deadline = monotonic() + 10
        while kind not in (text := clipboard()):
            if native:
                click(50, 15)
            if monotonic() >= deadline:
                raise AssertionError(f'Expected {kind}, got {text}')
        assert b'bad-input-canary' not in text and b'a_1-' not in text
        assert b'Current window' in text and b'abcdef987654' in text
        return text

    with launched(command, url, '/paint/ready') as (window, ui):
        def click(x, y):
            xdo('windowfocus', window, 'mousemove', '--window', window, str(x), str(y), 'click', '1')

        def recover(kind):
            assert subprocess.check_output(['xdotool', 'search', '--sync', '--onlyvisible', '--name', 'Recovery'],
                                           text=True, timeout=40).strip() == window
            return copied(kind, native=True)

        xdo('windowfocus', window, 'key', '5')
        assert painted.get(timeout=10) == '/paint/synthetic'
        assert clipboard() == b'synthetic' and not journal.exists()
        click(70, 30)
        copied(b'none available')
        xdo('key', '6')
        assert b'last_begin=pagination' in recover(b'heartbeat_missing')
        assert terminate_renderer(ui.pid)
        recover(b'web_content_terminated')
        for key in ('Escape', 'Tab Return'):
            click(185, 15)
            dialog = xdo('search', '--sync', '--onlyvisible', '--name', '^Reload Saturn')
            xdo('windowfocus', dialog, 'key', *key.split())
            wait_closed(dialog)
        assert painted.get(timeout=15) == '/paint/reloaded'
        xdo('windowfocus', window, 'key', '7')
        assert painted.get(timeout=5) == '/paint/trap'
        recover(b'wasm_trap')
        xdo('key', '8')
        assert b'source=314159:24:6' in recover(b'wasm_panic')
    raw = journal.read_bytes()
    assert b'bad-input-canary' not in raw and b'a_1-' not in raw


def exercise(binary, server):
    server.diagnostics = False
    port = server.server_port
    command = [binary, '--window']
    root = f'http://localhost:{port}#operator='
    url = (root + 'a_1-' * 8 + '\n').encode()
    for bad in [root + 'a' * 31, root + 'a' * 1025, root + 'a' * 64 + '&bad',
                'http://localhost:80@invalid.example#operator=' + 'a' * 64]:
        result = subprocess.run(command, input=(bad + '\n').encode(), capture_output=True, timeout=5)
        assert result.returncode != 0 and not result.stdout
    with launched(command, url, '/paint/authorized') as (first, _):
        assert subprocess.check_output(command, input=url, timeout=10) == b'READY\n'
        assert windows() == {first}
        original = width(first)
        xdo('key', 'ctrl+equal')
        check_zoom(first, original, 110)
        xdo('key', 'ctrl+shift+equal')
        check_zoom(first, original, 120)
        xdo('key', 'ctrl+minus')
        check_zoom(first, original, 110)
        xdo('key', 'ctrl+0')
        check_zoom(first, original, 100)
        xdo('windowfocus', first, 'key', 'ctrl+t')
        assert painted.get(timeout=15) == '/paint/shared'
        second, = windows() - {first}
        xdo('windowfocus', first, 'key', '1')
        assert painted.get(timeout=10) == '/paint/synced'
        xdo('windowfocus', second, 'key', 'ctrl+i')
        check_zoom(second, original, 110)
        check_zoom(first, original, 110)
        xdo('key', 'ctrl+0')
        check_zoom(first, original, 100)
        for key in ['t', 'w']:
            xdo('windowfocus', second, 'key', 'ctrl+' + key)
            assert painted.get(timeout=10) == '/paint/key-' + key
        xdo('windowfocus', first, 'key', '3')
        assert painted.get(timeout=10) == '/paint/toggled'
        xdo('key', 'alt+KP_Add')
        assert painted.get(timeout=10) == '/paint/key-+'
        xdo('key', '3')
        assert painted.get(timeout=10) == '/paint/toggled'
        xdo('key', 'ctrl+shift+j')
        assert painted.get(timeout=15) == '/paint/shared'
        third, = windows() - {first, second}
        close(third, 'alt+KP_Add')
        xdo('windowfocus', second, 'key', '2')
        assert painted.get(timeout=10) == '/paint/synced'
        xdo('windowfocus', first, 'key', 'alt+KP_Add')
        assert painted.get(timeout=10) == '/paint/key-+'
        close(second)
        xdo('windowfocus', first, 'mousemove', '--window', first, '50', '360', 'click', '1')
        assert painted.get(timeout=15) == '/paint/drawn'
        scene, = windows() - {first}
        xdo('windowfocus', scene, 'mousemove', '--window', scene, '50', '360', 'click', '1')
        assert painted.get(timeout=15) == '/paint/redocked'
        wait_closed(scene)
        assert windows() == {first}
        # Observe only the test session's system browser handoff, not a real browser.
        rule = "type='method_call',interface='org.freedesktop.portal.OpenURI',member='OpenURI'"
        with subprocess.Popen(['dbus-monitor', '--session', rule], stdout=subprocess.PIPE, text=True) as monitor:
            try:
                lines = Queue()
                Thread(target=lambda: [lines.put(line.strip()) for line in monitor.stdout], daemon=True).start()
                assert 'NameAcquired' in lines.get(timeout=5)
                for x, prefix in [('50', ''), ('250', '/c/team_1-')]:
                    xdo('windowfocus', first, 'mousemove', '--window', first, x, '280', 'click', '1')
                    while 'member=OpenURI' not in lines.get(timeout=5):
                        pass
                    assert lines.get(timeout=5) == 'string ""'
                    launch = f'http://localhost:{port}{prefix}/api/v1/mcp/oauth/launch#' + 'ab09' * 16
                    assert lines.get(timeout=5) == f'string "{launch}"'
            finally:
                monitor.terminate()
        xdo('windowfocus', first, 'mousemove', '--window', first, '50', '40', 'click', '1')
        assert painted.get(timeout=15) == '/paint/github'
        close(xdo('search', '--onlyvisible', '--name', 'GitHub'))
        for y in ['120', '200']:
            xdo('windowfocus', first, 'mousemove', '--window', first, '50', y, 'click', '1')
            close(xdo('search', '--sync', '--onlyvisible', '--name', '^Save File$'), 'Escape')
            assert windows() == {first}
        xdo('mousemove', '--window', first, '400', '180', 'keydown', 'ctrl', 'click', '4', 'keyup', 'ctrl')
        check_zoom(first, original, 110)
        check_paste(first)
    os.environ['LIBGL_ALWAYS_SOFTWARE'] = '1'
    with launched(command, url, '/paint/restored') as (restored, _):
        check_zoom(restored, original, 110)
    server.diagnostics = True
    check_diagnostics(command, url, port)


if __name__ == '__main__':
    with TemporaryDirectory() as home, ThreadingHTTPServer(('127.0.0.1', 0), Canvas) as server:
        os.environ.update(HOME=home, XDG_CONFIG_HOME=home, XDG_DATA_HOME=home,
                          XDG_CACHE_HOME=home, XDG_RUNTIME_DIR=home, GDK_BACKEND='x11',
                          GSETTINGS_BACKEND='memory', NO_AT_BRIDGE='1')
        # If the private bus has no working OpenURI portal, GTK may otherwise
        # start the host browser during the handoff check.
        apps = Path(home) / 'applications'
        apps.mkdir()
        (apps / 'ignore.desktop').write_text(
            '[Desktop Entry]\nType=Application\nName=Ignore\nExec=true %u\nMimeType=x-scheme-handler/http;\n')
        (Path(home) / 'mimeapps.list').write_text(
            '[Default Applications]\nx-scheme-handler/http=ignore.desktop;\n')
        Thread(target=server.serve_forever, daemon=True).start()
        exercise(Path(sys.argv[1]).resolve(), server)
        server.shutdown()
