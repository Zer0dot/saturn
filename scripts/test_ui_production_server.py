"""Self-tests for the isolated test transport; no compiled UI/live backend needed."""
import importlib.util
import json
import pathlib
import tempfile
import threading
from concurrent.futures import ThreadPoolExecutor
from unittest.mock import patch
import unittest
import urllib.error
import urllib.request
from functools import partial

spec = importlib.util.spec_from_file_location("ui_test_server", pathlib.Path(__file__).with_name("serve-ui-production-test.py"))
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)


class TransportTest(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        pathlib.Path(self.directory.name, "index.html").write_text('<html><body>actual App build</body></html>')
        self.server = module.Server(("127.0.0.1", 0), partial(module.Handler, directory=self.directory.name))
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        self.base = "http://127.0.0.1:" + str(self.server.server_port)

    def tearDown(self):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join()
        self.directory.cleanup()

    def request(self, path, method="GET", body=None):
        req = urllib.request.Request(self.base + path, method=method,
                                     data=json.dumps(body).encode() if body is not None else None,
                                     headers={"Content-Type": "application/json"})
        try:
            response = urllib.request.urlopen(req, timeout=3)
        except urllib.error.HTTPError as response:
            return response.status, json.load(response)
        with response:
            raw = response.read()
            return response.status, json.loads(raw) if raw else None

    def test_real_app_html_has_no_fixture_bypass(self):
        with urllib.request.urlopen(self.base + "/?ui-production=1") as response:
            self.assertNotIn(b"data-ui-gallery", response.read())
            self.assertEqual(response.headers["Cache-Control"], "no-store")

    def test_unknown_api_fails_closed_and_is_recorded(self):
        status, _ = self.request("/api/v1/not-a-supported-route")
        self.assertEqual(status, 501)
        self.assertEqual(self.server.state.snapshot()["unexpected"], ["GET /not-a-supported-route"])

    def test_create_success_send_failure_can_retry_same_agent(self):
        self.request("/__test/control", "POST", {"fail_next": [{"request": "POST /agents/created-1/inbox"}]})
        status, agent = self.request("/api/v1/agents", "POST", {"title": "Test creation"})
        self.assertEqual(status, 200)
        self.assertEqual(agent["id"], "created-1")
        self.assertEqual(self.request("/api/v1/agents/created-1/inbox", "POST", {"payload": "Test message"})[0], 503)
        status, receipt = self.request("/api/v1/agents/created-1/inbox", "POST", {"payload": "Test message"})
        self.assertEqual((status, receipt["to_agent"], receipt["urgency"]), (201, "created-1", "normal"))
        snapshot = self.server.state.snapshot()
        self.assertEqual(snapshot["created"], 1)
        self.assertEqual(len(snapshot["inbox"]["created-1"]), 1)
        self.assertEqual(snapshot["inbox"]["created-1"][0]["msg_type"], "standard")

    def overlap(self, key, during, **options):
        self.request("/__test/control", "POST", {"delays": {key: 100}, **options})
        paused, resume = threading.Event(), threading.Event()

        def pause(_):
            paused.set()
            resume.wait(5)

        with patch.object(module, "time") as clock, ThreadPoolExecutor(1) as executor:
            clock.sleep.side_effect = pause
            method, route = key.split()
            body = {"payload": "first"} if method == "POST" else None
            first = executor.submit(self.request, "/api/v1" + route, method, body)
            try:
                self.assertTrue(paused.wait(3))
                self.request("/__test/control", "POST", {"delays": {}})
                second = during()
            finally:
                resume.set()
            return first.result(), second

    def test_stale_override_captured_before_response_delay(self):
        key = "GET /agents/atlas"
        old = {key: {"body": {"title": "Old response"}}}
        new = {key: {"body": {"title": "New response"}}}
        first, _ = self.overlap(key, lambda: self.request(
            "/__test/control", "POST", {"responses": new}), responses=old)
        self.assertEqual(first[1]["title"], "Old response")

    def test_overlapping_sends_have_distinct_message_ids(self):
        route = "/agents/atlas/inbox"
        first, second = self.overlap("POST " + route, lambda: self.request(
            "/api/v1" + route, "POST", {"payload": "second"}))
        self.assertEqual((first[0], second[0]), (201, 201))
        self.assertNotEqual(first[1]["id"], second[1]["id"])

    def test_history_pages_respect_order_and_exclusive_cursor(self):
        route = "/api/v1/agents/atlas/history"
        for query, expected in [("", [1, 2]), ("?order=asc&offset=1", [2]),
                                ("?order=desc&limit=1", [2]), ("?order=desc&before_seq=2", [1])]:
            status, rows = self.request(route + query)
            self.assertEqual(status, 200)
            self.assertEqual([row["seq"] for row in rows], expected)
        for query in ["offset=-1", "limit=0", "limit=501", "before_seq=0", "before_seq=2&offset=1"]:
            status, error = self.request(route + "?" + query)
            self.assertEqual((status, error["code"]), (400, "invalid_query_param"))

    def test_credentials_and_callback_payloads_redacted_in_logs(self):
        for route, body in [("/provider-keys", {"value": "SYNTHETIC_TEST_VALUE"}),
                            ("/agents/atlas/priority", {"callback_id": "test-callback", "payload": "SYNTHETIC_TEST_VALUE"})]:
            self.request("/api/v1" + route, "POST", body)
        encoded = json.dumps(self.server.state.snapshot())
        self.assertNotIn("SYNTHETIC_TEST_VALUE", encoded)
        self.assertIn('"redacted": true', encoded)

    def test_callback_first_answer_wins_and_credential_canonical_row_is_redacted(self):
        self.request("/__test/control", "POST", {"callbacks": [{"id": "secret-ask", "purpose": "mcp_credential"}]})
        body = {"callback_id": "secret-ask", "payload": "SYNTHETIC_TEST_VALUE"}
        status, receipt = self.request("/api/v1/agents/atlas/priority", "POST", body)
        self.assertEqual((status, receipt["callback_id"]), (201, "secret-ask"))
        self.assertIn("credential redacted", receipt["payload"])
        self.assertEqual(self.request("/api/v1/agents/atlas/priority", "POST", body)[0], 409)
        _, inbox = self.request("/api/v1/agents/atlas/inbox")
        self.assertEqual(inbox[0]["msg_type"], "callback_response")
        self.assertIn("credential redacted", inbox[0]["payload"])
        self.assertNotIn("SYNTHETIC_TEST_VALUE", json.dumps(self.server.state.snapshot()))

    def test_system_instructions_use_put_then_canonical_read(self):
        self.assertEqual(self.request("/api/v1/settings/system-prompt", "PUT", {"value": "Test addendum"})[0], 200)
        self.assertEqual(self.request("/api/v1/settings/system-prompt")[1], {"value": "Test addendum"})

    def test_lifecycle_wrappers_and_delete_exact_response_shapes(self):
        self.server.state.data["agents"]["atlas"]["status"] = "executing"
        status, result = self.request("/api/v1/agents/atlas/stop", "POST", {})
        self.assertEqual((status, result), (200, {"stopped": True, "was_executing": True, "obligations_failed": 0}))
        self.assertEqual(self.request("/api/v1/agents/atlas/retry", "POST", {}), (204, None))
        _, duplicate = self.request("/api/v1/agents/atlas/duplicate", "POST", {})
        self.assertEqual(duplicate["id"], "created-1")
        self.assertEqual(duplicate["title"], "Atlas (copy)")
        _, message = self.request("/api/v1/agents/atlas/inbox", "POST", {"payload": "Test"})
        emitted = []
        self.server.state.emit = lambda name, payload: emitted.append((name, payload))
        self.assertEqual(self.request("/api/v1/agents/atlas/inbox/" + message["id"], "DELETE"), (204, None))
        self.assertEqual(self.server.state.snapshot()["inbox"]["atlas"], [])
        self.assertEqual(emitted, [("message.deleted", {"type": "message_deleted", "agent_id": "atlas", "id": message["id"], "reason": "deleted"})])

    def test_unauthenticated_requests_do_not_expose_graph(self):
        self.request("/__test/control", "POST", {"authenticated": False})
        self.assertEqual(self.request("/api/v1/me")[0], 401)
        self.assertEqual(self.request("/api/v1/graph")[0], 401)

    def test_verified_skill_body_and_attachment_routes_are_canonical(self):
        _, catalog = self.request("/api/v1/skills")
        self.assertEqual(catalog[0]["name"], "review-brief")
        route = "/api/v1/skills/review-brief"
        self.assertEqual(self.request(route, "PUT", {"body":"New synthetic body"})[0], 200)
        self.assertEqual(self.request(route)[1]["body"], "New synthetic body")
        self.assertEqual(self.request(route, "PUT", {"name":"renamed"})[0], 400)
        attachment = "/api/v1/agents/atlas/skills/review-brief"
        self.assertEqual(self.request(attachment, "POST")[0], 201)
        self.assertEqual(self.request(attachment, "POST")[0], 200)
        self.assertEqual(len(self.request("/api/v1/agents/atlas/skills")[1]["skills"]), 1)
        self.assertEqual(self.request(attachment, "DELETE")[0], 200)
        self.assertEqual(self.request("/api/v1/agents/atlas/skills")[1], {"skills":[]})
        with urllib.request.urlopen(self.base + route + "/files/reference.md") as response:
            self.assertEqual(response.read(), b"Test reference")

    def test_timezone_exact_contract_has_empty_204(self):
        self.assertEqual(self.request("/api/v1/me/timezone", "PUT", {"timezone": "Europe/London"}), (204, None))
        self.assertEqual(self.server.state.snapshot()["user"]["timezone"], "Europe/London")


if __name__ == "__main__":
    unittest.main()
