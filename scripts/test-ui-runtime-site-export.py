#!/usr/bin/env python3
"""Small local tests; no build, Docker, backend, or network."""
import importlib.util
from pathlib import Path
import tarfile
import tempfile
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location('export_site', Path(__file__).with_name('export-ui-runtime-site.py'))
export = importlib.util.module_from_spec(spec)
spec.loader.exec_module(export)


class StaticExportTests(unittest.TestCase):
    def make_site(self, root):
        site = root / 'public'
        (site / 'assets').mkdir(parents=True)
        (site / 'index.html').write_text('<html>compiled client</html>')
        (site / 'assets/app.wasm').write_bytes(b'\0asm\x01\0\0\0')
        return site

    def test_exact_bounded_static_bytes_and_deterministic_receipt(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            site = self.make_site(root)
            files = export.collect(site)
            first, second = root / 'one.tar.gz', root / 'two.tar.gz'
            export.archive(files, first)
            export.archive(files, second)
            self.assertEqual(first.read_bytes(), second.read_bytes())
            with tarfile.open(first, 'r:gz') as archive:
                self.assertEqual(archive.getnames(), ['public/assets/app.wasm', 'public/index.html'])
                for member in archive.getmembers():
                    self.assertTrue(member.isfile())
                    self.assertEqual(archive.extractfile(member).read(), files[member.name.removeprefix('public/')])

    def test_rejects_symlink_even_to_regular_static_file(self):
        with tempfile.TemporaryDirectory() as tmp:
            site = self.make_site(Path(tmp))
            (site / 'assets/leak.js').symlink_to(site / 'index.html')
            with self.assertRaises(ValueError):
                export.collect(site)

    def test_rejects_database_secret_and_unknown_files(self):
        for name in ['state.db', '.env', 'private.pem', 'socket']:
            with self.subTest(name=name), tempfile.TemporaryDirectory() as tmp:
                site = self.make_site(Path(tmp))
                (site / name).write_bytes(b'not static')
                with self.assertRaises(ValueError):
                    export.collect(site)

    def test_rejects_size_count_and_incomplete_output(self):
        with tempfile.TemporaryDirectory() as tmp:
            site = self.make_site(Path(tmp))
            with patch.object(export, 'MAX_BYTES', 1), self.assertRaises(ValueError):
                export.collect(site)
            with patch.object(export, 'MAX_FILES', 1), self.assertRaises(ValueError):
                export.collect(site)
            (site / 'assets/app.wasm').unlink()
            with self.assertRaises(ValueError):
                export.collect(site)


if __name__ == '__main__':
    unittest.main()
