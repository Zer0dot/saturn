import importlib.util
from functools import partial
from http.client import HTTPConnection
from http.server import ThreadingHTTPServer
from pathlib import Path
from tempfile import TemporaryDirectory
from threading import Thread
import unittest


spec = importlib.util.spec_from_file_location(
    "gallery_server", Path(__file__).with_name("serve-ui-gallery.py")
)
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)


class GalleryServerTests(unittest.TestCase):
    def test_entry_selects_gallery_without_redirect_or_runtime_proxy(self):
        with TemporaryDirectory() as root:
            index = Path(root) / "index.html"
            index.write_text('<html lang="en"><body>Fixture</body></html>')
            (Path(root) / "asset.css").write_text(".fixture {}")
            handler = partial(module.GalleryHandler, directory=root)
            server = ThreadingHTTPServer(("127.0.0.1", 0), handler)
            worker = Thread(target=server.serve_forever)
            worker.start()
            try:
                connection = HTTPConnection(*server.server_address)
                connection.request("GET", "/")
                response = connection.getresponse()
                self.assertEqual(response.status, 200)
                self.assertIn(b'data-ui-gallery="1"', response.read())
                self.assertEqual(response.getheader("Cache-Control"), "no-store")
                self.assertNotIn("data-ui-gallery", index.read_text())
                connection.request("GET", "/asset.css")
                response = connection.getresponse()
                self.assertEqual(response.status, 200)
                self.assertEqual(response.read(), b".fixture {}")
                for route in ("/api/v1/me", "/api/v1/events", "/ws"):
                    connection.request("GET", route)
                    response = connection.getresponse()
                    self.assertEqual(response.status, 404)
                    response.read()
                connection.close()
            finally:
                server.shutdown()
                worker.join()
                server.server_close()


if __name__ == "__main__":
    unittest.main()
