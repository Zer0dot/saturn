#!/usr/bin/env python3
import copy
import importlib.util
from pathlib import Path
import unittest

spec = importlib.util.spec_from_file_location('image', Path(__file__).with_name('ci-image-contract.py'))
image = importlib.util.module_from_spec(spec)
spec.loader.exec_module(image)


class ImageContract(unittest.TestCase):
    def test_actual_docker_stage_graph_ships_the_built_binaries_by_default(self):
        image.check_stage_graph((Path(__file__).resolve().parents[2] / 'Dockerfile').read_text())

    def test_extra_stage_tenant_build_or_lost_binary_is_rejected(self):
        dockerfile = (Path(__file__).resolve().parents[2] / 'Dockerfile').read_text()
        mutations = {
            'extra default stage': dockerfile + '\nFROM tenant AS extra\n',
            'tenant independent of the builder': dockerfile.replace('COPY --from=builder', 'COPY'),
            'tenant built on the toolchain image': dockerfile.replace('FROM ubuntu:24.04 AS tenant',
                                                                      'FROM builder AS tenant'),
            'tenant compiling its own binary': dockerfile + '\nRUN cargo build --release\n',
            'tenant copying from another image': dockerfile + '\nCOPY --from=alpine /etc /etc\n',
            'lost supervisor': dockerfile.replace('COPY --from=builder /usr/local/bin/saturn-supervisor',
                                                  'COPY --from=builder /usr/local/bin/other'),
            'lost license notices': dockerfile.replace('COPY --from=builder /licenses ', 'COPY --from=builder /other '),
            'unchecked license notices': dockerfile.replace('/tmp/package/check-licenses.sh', 'true'),
            'optional RTK license': dockerfile.replace(' rtk-LICENSE', ''),
            'lost web client': dockerfile.replace('COPY --from=builder /app/static /app/static\n', ''),
        }
        for name, changed in mutations.items():
            self.assertNotEqual(changed, dockerfile)
            with self.subTest(change=name), self.assertRaises(AssertionError):
                image.check_stage_graph(changed)

    def test_the_build_context_holds_the_license_scripts(self):
        root = Path(__file__).resolve().parents[2]
        lines = (root / '.dockerignore').read_text().splitlines()
        for path in ('selfhost/package/about.hbs', 'selfhost/package/about.toml', 'selfhost/package/check-licenses.sh',
                     'selfhost/package/go-notices.py', 'selfhost/package/image-notices.sh',
                     'selfhost/package/third-party-notices.sh', 'selfhost/package/versions.env',
                     'docs/icon-credits.md'):
            with self.subTest(path=path):
                self.assertTrue((root / path).is_file())
                self.assertGreater(lines.index(f'!{path}'), lines.index(f'{path.split("/")[0]}/'))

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
