#!/usr/bin/env python3
"""Cheap Docker stage and runtime contract checks; never builds an image."""
import re


def check_config(config, head):
    assert config['Labels']['org.opencontainers.image.version'] == 'ci-' + head
    assert config['Labels']['org.opencontainers.image.revision'] == head
    assert config['Entrypoint'] == ['/usr/local/bin/entrypoint.sh']
    assert config['WorkingDir'] == '/app'
    assert '/data' in config['Volumes']
    assert '8080/tcp' in config['ExposedPorts']


def check_native_links(output):
    assert 'not found' not in output, output


LICENSES = '/usr/share/licenses/saturn'


def check_stage_graph(dockerfile):
    stages = []
    for line in re.sub(r'\\\n\s*', ' ', dockerfile).splitlines():
        words = line.split()
        if words and words[0].upper() == 'FROM':
            stages.append((words[1:], []))
        elif stages and words and not words[0].startswith('#'):
            stages[-1][1].append(' '.join(words))
    assert [header[-2:] for header, _ in stages] == [['AS', 'builder'], ['AS', 'tenant']], \
        'the default image must be the published tenant stage'
    (_, builder), (tenant_header, tenant) = stages
    assert tenant_header[:-2] == ['ubuntu:24.04'], 'tenant must start from the bare distribution'
    assert not re.search(r'\bcargo\s', '\n'.join(tenant)), 'tenant compiles instead of copying'
    sources = [set(re.findall(r'\bfrom=([^,\s]+)', '\n'.join(body))) for body in (builder, tenant)]
    assert sources == [set(), {'builder'}], 'unexpected copy source'
    for path in ('/usr/local/bin/saturn', '/usr/local/bin/saturn-app-server', '/usr/local/bin/saturn-supervisor',
                 '/app/static'):
        assert f'COPY --from=builder {path} {path}' in tenant, f'tenant image lost {path}'
    copied = f'COPY --from=builder /licenses {LICENSES}'
    assert any('image-notices.sh /licenses' in line for line in builder) and copied in tenant, \
        'tenant image lost its license notices'
    checked = next((line for line in tenant if 'check-licenses.sh' in line), '')
    for notice in ('saturn-LICENSE', 'icon-credits.md', 'rust-std-COPYRIGHT.html', 'rtk-LICENSE',
                   'caddy-LICENSE', 'gh-LICENSE', 'caddy-THIRD-PARTY-NOTICES.txt:', 'gh-THIRD-PARTY-NOTICES.txt:',
                   'Rust crates in saturn$', 'Rust crates in saturn-app-server$', 'Rust crates in saturn-supervisor$',
                   'Rust crates in web (WebAssembly client)$', 'Rust crates in rtk$'):
        assert notice in checked, f'the image build does not require {notice}'
