#!/usr/bin/env python3
import copy
import importlib.util
from pathlib import Path
import unittest

spec = importlib.util.spec_from_file_location('image', Path(__file__).with_name('ci-image-contract.py'))
image = importlib.util.module_from_spec(spec)
spec.loader.exec_module(image)


class ImageContract(unittest.TestCase):
    def test_actual_docker_stage_graph_keeps_tenant_independent_and_edge_complete(self):
        image.check_stage_graph((Path(__file__).resolve().parents[2] / 'Dockerfile').read_text())

    def test_reintroduced_shared_build_or_cross_stage_dependency_is_rejected(self):
        dockerfile = (Path(__file__).resolve().parents[2] / 'Dockerfile').read_text()
        mutations = [
            dockerfile.replace('FROM builder AS edge-builder',
                               'RUN cargo build --release -p saturn-app-edge\nFROM builder AS edge-builder'),
            dockerfile.replace('COPY --from=builder /app/static', 'COPY --from=edge-builder /app/static'),
            dockerfile.replace('FROM ubuntu:24.04 AS tenant', 'FROM edge-builder AS tenant'),
            dockerfile.replace('COPY --from=edge-builder /usr/local/bin/provision',
                               'COPY --from=builder /usr/local/bin/provision'),
        ]
        for changed in mutations:
            with self.subTest(change=mutations.index(changed)), self.assertRaises(AssertionError):
                image.check_stage_graph(changed)

    def test_tenant_rejects_edge_dependency_even_when_cached(self):
        for log in ['#5 [edge-builder 1/1] RUN --mount=type=cache ...\n#5 CACHED',
                    '#6 RUN cargo build --release -p saturn-app-edge']:
            self.assertTrue(image.tenant_has_edge_build(log))
        self.assertFalse(image.tenant_has_edge_build('#4 [builder 8/8] RUN dx build --release\n#4 DONE 10s'))

    def test_missing_native_library_is_rejected_even_when_ldd_succeeds(self):
        image.check_native_links('libssl.so.3 => /lib/libssl.so.3 (0x1234)')
        with self.assertRaises(AssertionError):
            image.check_native_links('libssl.so.3 => not found')

    def test_runtime_config_keeps_version_source_entrypoint_and_data_contract(self):
        config = {'Labels': {'org.opencontainers.image.version': 'ci-head',
                             'org.opencontainers.image.revision': 'head'},
                  'Entrypoint': ['/usr/local/bin/entrypoint.sh'], 'WorkingDir': '/app',
                  'Volumes': {'/data': {}}, 'ExposedPorts': {'8080/tcp': {}}}
        image.check_config(config, 'head')
        for key in ['Labels', 'Entrypoint', 'WorkingDir', 'Volumes', 'ExposedPorts']:
            changed = copy.deepcopy(config)
            changed[key] = {} if isinstance(changed[key], dict) else []
            with self.subTest(key=key), self.assertRaises((AssertionError, KeyError)):
                image.check_config(changed, 'head')
        with self.assertRaises(AssertionError):
            image.check_config(config, 'other-head')


if __name__ == '__main__':
    unittest.main()
