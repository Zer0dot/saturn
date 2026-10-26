#!/usr/bin/env python3
"""Cheap Docker stage and runtime contract checks; never builds an image."""
import re


def tenant_has_edge_build(log):
    return bool(re.search(r'\[edge-builder\b|cargo build --release -p saturn-app-edge', log))


def check_config(config, head):
    assert config['Labels']['org.opencontainers.image.version'] == 'ci-' + head
    assert config['Labels']['org.opencontainers.image.revision'] == head
    assert config['Entrypoint'] == ['/usr/local/bin/entrypoint.sh']
    assert config['WorkingDir'] == '/app'
    assert '/data' in config['Volumes']
    assert '8080/tcp' in config['ExposedPorts']


def check_native_links(output):
    assert 'not found' not in output, output


def stage_graph(dockerfile):
    stages, bodies, dependencies = [], {}, {}
    logical = re.sub(r'\\\n\s*', ' ', dockerfile)
    for line in logical.splitlines():
        line = line.strip()
        if not line or line.startswith('#'):
            continue
        instruction, _, value = line.partition(' ')
        if instruction.upper() == 'FROM':
            match = re.fullmatch(r'(?:--platform=\S+\s+)?(\S+)\s+AS\s+(\S+)', value, re.I)
            assert match, 'expected a named Docker stage'
            parent, stage = match.groups()
            assert stage not in bodies, 'duplicate Docker stage'
            dependencies[stage] = {parent} if parent in bodies else set()
            stages.append(stage)
            bodies[stage] = []
        elif stages:
            stage = stages[-1]
            bodies[stage].append(line)
            references = re.findall(r'--from=(\S+)', value) if instruction.upper() == 'COPY' else []
            if instruction.upper() == 'RUN':
                references += re.findall(r'--mount=[^\s]*\bfrom=([^,\s]+)', value)
            for reference in references:
                if reference.isdigit():
                    reference = stages[int(reference)]
                assert reference in bodies and reference != stage, 'unknown or cyclic Docker stage'
                dependencies[stage].add(reference)
    return stages, bodies, dependencies


def check_stage_graph(dockerfile):
    stages, bodies, dependencies = stage_graph(dockerfile)

    def ancestors(stage):
        result, pending = set(), [stage]
        while pending:
            current = pending.pop()
            if current not in result:
                result.add(current)
                pending.extend(dependencies[current])
        return result

    assert {'builder', 'edge-builder', 'tenant', 'edge'} <= bodies.keys()
    assert stages[-1] == 'edge', 'default image must retain edge binaries'
    tenant = ancestors('tenant')
    assert 'builder' in tenant and 'edge-builder' not in tenant
    assert {'tenant', 'edge-builder'} <= ancestors('edge')
    for stage in tenant:
        for line in bodies[stage]:
            assert not re.search(r'cargo\s+build\b.*(?:saturn-app-edge|--bin\s+provision)', line), 'tenant builds edge'
    assert any('cargo build --release -p saturn-app-edge' in line for line in bodies['edge-builder'])
    for binary in ('saturn-app-edge', 'provision'):
        assert any(re.search(rf'^COPY\s+--from=edge-builder\s+/usr/local/bin/{binary}\s+/usr/local/bin/{binary}$', line)
                   for line in bodies['edge']), f'edge image lost {binary}'
