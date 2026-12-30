#!/usr/bin/env python3
"""Boot the actual packaging supervisor and namespace anchor in disposable Docker."""
import hashlib
import json
import os
import re
import stat
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
import uuid

ROOT = Path(__file__).resolve().parents[2]
SECOND_ROOT = '/data/canvases/second'


def run(*args, **kwargs):
    return subprocess.run(['docker', *args], check=True, text=True, **kwargs)


def configured_domain_binary(env_name='SATURN_DOMAIN_TEST_BINARY'):
    raw = os.environ.get(env_name)
    if raw is None:
        return None
    binary = Path(raw).resolve(strict=True)
    assert binary.is_file() and os.access(binary, os.X_OK), 'domain test must be an executable file'
    return binary


def run_core_test(container, binary, target, *filters):
    if binary is None:
        return
    # /app is excluded from every worker base, including anchor restarts.
    # Copy only after startup; never bind a host workspace or Docker socket.
    run('cp', str(binary), f'{container}:{target}')
    run('exec', '--user', '0', container, '/bin/chown', 'root:root', target)
    run('exec', '--user', '0', container, '/bin/chmod', '0700', target)
    try:
        result = run('exec', '--user', '0', '--env', 'SATURN_DOMAIN_TEST_MANIFEST=/run/saturn-agent-ns.pid',
                     container, target, *filters, '--ignored', '--nocapture', '--test-threads=1',
                     capture_output=True)
    except subprocess.CalledProcessError as error:
        sys.stdout.write(error.stdout or '')
        sys.stderr.write(error.stderr or '')
        raise
    sys.stdout.write(result.stdout)
    sys.stderr.write(result.stderr)
    # libtest exits zero when a filter or --ignored selection matches nothing.
    # A mandatory kernel probe may not quietly become a zero-test success.
    passed = re.search(r'^test result: ok\. (\d+) passed;', result.stdout, re.MULTILINE)
    assert passed and int(passed[1]) >= 1, 'configured managed test binary ran no passing tests'
    if filters:
        assert int(passed[1]) == 1, 'file-view restore gate must select exactly one test'


def run_domain_test(container, binary):
    run_core_test(container, binary, '/app/managed-domain-test')


def run_unit_test(container, binary):
    run_core_test(container, binary, '/app/managed-unit-test',
                  'tools::agent_fs::tests::managed_file_threads_restore_after_error_and_panic')




def start_core_fixture(container, image):
    # The real guest has an ext4 /data block volume, not Docker's overlay image
    # layer. An anonymous data volume provides a real overlay upper/work backing
    # and is removed with this fixture by `docker rm -v`; no host folder is bound.
    run('run', '-d', '--name', container, '--mount', 'type=volume,destination=/data', '--device', '/dev/net/tun:/dev/net/tun:rwm', '--cap-add', 'SYS_ADMIN', '--cap-add', 'SYS_PTRACE',
        '--security-opt', 'seccomp=unconfined', '--security-opt', 'apparmor=unconfined',
        '--tmpfs', '/run:mode=0755', '--tmpfs', '/tmp:mode=1777', image)

def second_canvas(container, root=SECOND_ROOT):
    # A second runtime on the same data volume, beside the running default one.
    # Older launchers send ROLE=tenant; it must still start the whole stack.
    run('exec', '-d', '-e', 'ROLE=tenant', '-e', f'SATURN_PATHS__DATA_ROOT={root}', container,
        '/usr/local/bin/entrypoint.sh')
    deadline = time.monotonic() + 180
    for name in ('saturn', 'viz', 'caddy'):
        while subprocess.run(['docker', 'exec', container, 'test', '-f', f'{root}/state/{name}-starts']).returncode:
            assert time.monotonic() < deadline, f'second canvas {name} did not start'
            time.sleep(1)
    run('exec', container, '/usr/bin/python3', '/usr/local/bin/canvas-roots-probe.py', '/data', root)
    manifest = f'/run/saturn-agent-ns-{hashlib.sha256(root.encode()).hexdigest()[:12]}.pid'
    run('exec', '-e', f'SATURN_PATHS__DATA_ROOT={root}', '-e', f'SATURN_TOOLS__BASH__NAMESPACE_PID_FILE={manifest}',
        container, '/usr/bin/python3', '/usr/local/bin/isolation-probe.py')


def two_runtimes(container, image, binary):
    # Two real runtimes on one volume; no trusted stack is running beside them.
    if binary is None:
        return
    run('run', '-d', '--name', container, '--mount', 'type=volume,destination=/data',
        '--device', '/dev/net/tun:/dev/net/tun:rwm', '--cap-add', 'SYS_ADMIN', '--cap-add', 'SYS_PTRACE',
        '--security-opt', 'seccomp=unconfined', '--security-opt', 'apparmor=unconfined',
        '--tmpfs', '/run:mode=0755', '--tmpfs', '/tmp:mode=1777', '--entrypoint', '/usr/bin/sleep', image, 'infinity')
    run('cp', str(binary), f'{container}:/usr/local/bin/saturn')
    run('exec', container, '/bin/chown', 'root:root', '/usr/local/bin/saturn')
    run('exec', container, '/bin/chmod', '0755', '/usr/local/bin/saturn')
    run('exec', container, '/usr/bin/python3', '/usr/local/bin/two-runtime-probe.py')


def supervised_canvases(container, image, runtime, supervisor):
    # The stack as shipped, with the real runtime and canvas supervisor.
    if runtime is None or supervisor is None:
        return
    run('run', '-d', '--name', container, '--mount', 'type=volume,destination=/data',
        '--device', '/dev/net/tun:/dev/net/tun:rwm', '--cap-add', 'SYS_ADMIN', '--cap-add', 'SYS_PTRACE',
        '--security-opt', 'seccomp=unconfined', '--security-opt', 'apparmor=unconfined',
        '--tmpfs', '/run:mode=0755', '--tmpfs', '/tmp:mode=1777', '--entrypoint', '/usr/bin/sleep', image, 'infinity')
    for binary, name in ((runtime, 'saturn'), (supervisor, 'saturn-supervisor')):
        run('cp', str(binary), f'{container}:/usr/local/bin/{name}')
        run('exec', container, '/bin/chown', 'root:root', f'/usr/local/bin/{name}')
        run('exec', container, '/bin/chmod', '0755', f'/usr/local/bin/{name}')
    run('exec', container, '/usr/bin/python3', '/usr/local/bin/supervisor-probe.py')


def supervised_isolation(container, image, runtime, supervisor, app_server):
    # Canvas isolation in the stack as shipped, behind the real pinned Caddy
    # and with the real viz server, so graph positions are this canvas's own.
    if runtime is None or supervisor is None:
        return
    assert app_server, 'the canvas isolation probe needs SATURN_APP_SERVER_BINARY (the real viz server)'
    caddy = shutil.which('caddy')
    assert caddy, 'the canvas isolation probe needs the pinned test Caddy (.github/scripts/install-test-caddy.sh)'
    # The GitHub App stand-in signs with a throwaway key; the image has no openssl.
    key = subprocess.run(['openssl', 'genrsa', '2048'], check=True, capture_output=True, text=True).stdout
    run('run', '-d', '--name', container, '--mount', 'type=volume,destination=/data',
        '--device', '/dev/net/tun:/dev/net/tun:rwm', '--cap-add', 'SYS_ADMIN', '--cap-add', 'SYS_PTRACE',
        '--security-opt', 'seccomp=unconfined', '--security-opt', 'apparmor=unconfined',
        '--tmpfs', '/run:mode=0755', '--tmpfs', '/tmp:mode=1777', '--entrypoint', '/usr/bin/sleep', image, 'infinity')
    for binary, name in ((runtime, 'saturn'), (supervisor, 'saturn-supervisor'), (app_server, 'saturn-app-server'),
                         (caddy, 'caddy')):
        run('cp', str(binary), f'{container}:/usr/local/bin/{name}')
        run('exec', container, '/bin/chown', 'root:root', f'/usr/local/bin/{name}')
        run('exec', container, '/bin/chmod', '0755', f'/usr/local/bin/{name}')
    run('exec', '-e', f'SATURN_PROBE_APP_KEY={key}', container, '/usr/bin/python3',
        '/usr/local/bin/supervisor-isolation-probe.py')


def required_host_tun():
    path = "/dev/net/tun"
    try:
        node = os.lstat(path)
        assert stat.S_ISCHR(node.st_mode) and node.st_rdev == os.makedev(10, 200), "host TUN must be character device 10:200"
        fd = os.open(path, os.O_RDWR | os.O_CLOEXEC | os.O_NOFOLLOW)
        os.close(fd)
    except OSError as error:
        raise RuntimeError("required host TUN backend unavailable; prepare /dev/net/tun (10:200) before this mandatory Docker gate") from error

def main():
    binary = configured_domain_binary()
    unit_binary = configured_domain_binary('SATURN_DOMAIN_UNIT_BINARY')
    runtime_binary = configured_domain_binary('SATURN_RUNTIME_BINARY')
    supervisor_binary = configured_domain_binary('SATURN_SUPERVISOR_BINARY')
    app_server_binary = configured_domain_binary('SATURN_APP_SERVER_BINARY')
    assert shutil.which('docker'), 'Docker is mandatory; this gate must not skip unsupported hosts'
    required_host_tun()
    suffix = uuid.uuid4().hex[:12]
    image, container = f'saturn-isolation-{suffix}', f'saturn-isolation-{suffix}'
    with tempfile.TemporaryDirectory() as temp:
        dockerfile = Path(temp) / 'Dockerfile'
        dockerfile.write_text(r'''FROM ubuntu:24.04 AS tool-job-build
RUN apt-get update && apt-get install -y --no-install-recommends gcc libc6-dev linux-libc-dev && rm -r /var/lib/apt/lists/*
COPY docker/tool-job.c docker/tests/tool-job-peer.c /tmp/
RUN cc -I/tmp -std=gnu11 -O2 -Wall -Wextra -Werror /tmp/tool-job-peer.c -o /tmp/tool-job-peer-test \
 && cc -std=gnu11 -O2 -Wall -Wextra -Werror /tmp/tool-job.c -o /tmp/saturn-tool-init

FROM ubuntu:24.04
# Like the production image, ship only runtime files; compiler packages would
# be copied into every canvas worker root and exhaust the disposable volume.
RUN apt-get update && apt-get install -y --no-install-recommends python3 git curl passwd util-linux slirp4netns procps ca-certificates && rm -r /var/lib/apt/lists/*
RUN useradd --home-dir /data/workspace --shell /bin/bash agent && mkdir -p /app
COPY docker/entrypoint.sh docker/agent-ns.py docker/sqlite-temp.py /usr/local/bin/
COPY --from=tool-job-build /tmp/tool-job-peer-test /app/tool-job-peer-test
COPY --from=tool-job-build /tmp/saturn-tool-init /usr/local/libexec/saturn-tool-init
COPY docker/tests/isolation_probe.py /usr/local/bin/isolation-probe.py
COPY docker/tests/canvas_roots_probe.py /usr/local/bin/canvas-roots-probe.py
COPY docker/tests/two_runtime_probe.py /usr/local/bin/two-runtime-probe.py
COPY docker/tests/supervisor_probe.py /usr/local/bin/supervisor-probe.py
COPY docker/tests/supervisor_isolation_probe.py /usr/local/bin/supervisor-isolation-probe.py
COPY docker/tests/fixtures/pre-user-store /opt/probe/pre-user-store
COPY docker/Caddyfile /app/Caddyfile
RUN printf '#!/bin/bash\necho $$ >> ${SATURN_DATABASE__PATH%%/*}/saturn-starts\nwhile [[ ! -f ${SATURN_DATABASE__PATH%%/*}/restart ]]; do sleep 0.1; done\nrm ${SATURN_DATABASE__PATH%%/*}/restart\nexit 75\n' > /usr/local/bin/saturn \
 && printf '#!/bin/bash\necho $$ >> ${SATURN_DATABASE__PATH%%/*}/viz-starts\nexec sleep infinity\n' > /usr/local/bin/saturn-app-server \
 && printf '#!/bin/bash\necho $$ >> ${SATURN_DATABASE__PATH%%/*}/caddy-starts\nexec sleep infinity\n' > /usr/local/bin/caddy \
 && printf '#!/bin/bash\necho $$ >> ${SATURN_DATABASE__PATH%%/*}/supervisor-starts\nexec sleep infinity\n' > /usr/local/bin/saturn-supervisor \
 && chmod +x /usr/local/bin/*
ENTRYPOINT ["/usr/local/bin/entrypoint.sh"]
''')
        try:
            run('build', '-t', image, '-f', str(dockerfile), str(ROOT))
            start_core_fixture(container, image)
            deadline = time.monotonic() + 180
            while True:
                ready = subprocess.run(['docker', 'exec', container, 'test', '-f', '/data/state/saturn-starts'])
                if ready.returncode == 0:
                    break
                state = run('inspect', '--format', '{{.State.Running}}', container, capture_output=True).stdout.strip()
                if state != 'true' or time.monotonic() >= deadline:
                    run('logs', container)
                    raise RuntimeError('required isolation startup failed or timed out')
                time.sleep(1)
            run('exec', container, '/usr/bin/python3', '/usr/local/bin/isolation-probe.py')
            run('exec', container, '/app/tool-job-peer-test')
            second_canvas(container)
            # One supervisor per container: the default root's stack owns it.
            run('exec', container, 'bash', '-ec',
                f'test $(wc -l < /data/state/supervisor-starts) = 1 && ! test -e {SECOND_ROOT}/state/supervisor-starts')
            run_unit_test(container, unit_binary)
            run_domain_test(container, binary)
            baseline = run('exec', container, 'cat', '/data/state/caddy-starts', '/data/state/viz-starts', capture_output=True).stdout
            run('exec', container, 'touch', '/data/state/restart')
            time.sleep(1)
            run('exec', container, 'bash', '-ec', 'test $(wc -l < /data/state/saturn-starts) = 2')
            after = run('exec', container, 'cat', '/data/state/caddy-starts', '/data/state/viz-starts', capture_output=True).stdout
            assert baseline == after, 'import restarted Caddy/viz'
            # The worker domain may die; it is never a core wait-n member.
            run('exec', container, 'python3', '-c', "import os,json; os.kill(json.load(open('/run/saturn-agent-ns.pid'))['pid'],9)")
            time.sleep(0.5)
            after = run('exec', container, 'cat', '/data/state/caddy-starts', '/data/state/viz-starts', capture_output=True).stdout
            assert baseline == after, 'worker exit killed trusted listeners'
            run('exec', container, 'bash', '-ec', 'kill -0 $(tail -1 /data/state/saturn-starts)')
            two_runtimes(f'{container}-pair', image, runtime_binary)
            supervised_canvases(f'{container}-supervised', image, runtime_binary, supervisor_binary)
            supervised_isolation(f'{container}-isolated', image, runtime_binary, supervisor_binary,
                                 app_server_binary)
            denied = subprocess.run(['docker', 'run', '--rm', '-e', 'SATURN_AGENT_NS=0', image])
            assert denied.returncode != 0, 'disabled isolation started an unsafe stack'
            print('SATURN_PACKAGING_SMOKE=PASS')
        finally:
            subprocess.run(['docker', 'rm', '-fv', container, f'{container}-pair'], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            subprocess.run(['docker', 'rm', '-fv', f'{container}-supervised', f'{container}-isolated'], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            subprocess.run(['docker', 'image', 'rm', image], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


if __name__ == '__main__':
    main()
