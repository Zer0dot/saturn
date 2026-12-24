"""Self-tests for the isolated test transport; no compiled UI/live backend needed."""
import importlib.util
import json
import pathlib
import tempfile
import threading
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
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

    def request(self, path, method="GET", body=None, headers={}):
        req = urllib.request.Request(self.base + path, method=method,
                                     data=json.dumps(body).encode() if body is not None else None,
                                     headers={"Content-Type": "application/json", **headers})
        try:
            response = urllib.request.urlopen(req, timeout=3)
        except urllib.error.HTTPError as response:
            return response.status, json.load(response)
        with response:
            raw = response.read()
            return response.status, json.loads(raw) if raw else None

    def test_real_app_html_is_not_cached(self):
        with urllib.request.urlopen(self.base + "/?ui-production=1") as response:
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

    def sync(self, body, agent="atlas", viewer="test-user"):
        return self.request(f"/api/v1/agents/{agent}/history/sync", "POST", body, {"Saturn-History-Viewer": viewer})

    def page(self, body, mode, seqs, older=None, agent="atlas"):
        status, page = self.sync(body, agent)
        self.assertEqual((status, page["mode"], [row["seq"] for row in page["rows"]], page["older_cursor"]),
                         (200, mode, seqs, older))
        return page["checkpoint"]

    def publish(self, name, **data):
        self.request("/__test/control", "POST", {"events": [{"name": name, "data": {"agent_id": "atlas", **data}}]})

    def test_history_sync_checkpoints_follow_the_runtime(self):
        self.request("/__test/control", "POST", {"history": {"atlas": [
            {"role": "user", "content": "Test", "created_at": 1, "seq": seq} for seq in range(10, 130, 10)]}})
        self.assertEqual(self.page({}, "replace", [], agent="juniper")["seq"], "0")
        head = self.page({"checkpoint": None, "before_seq": None}, "replace", list(range(10, 130, 10)))
        self.assertEqual(head["seq"], "120")
        self.page({"limit": 10}, "replace", list(range(30, 130, 10)), "30")
        self.assertEqual(self.page({"checkpoint": head, "before_seq": "30", "limit": 10}, "older", [10, 20]), head)
        self.page({"checkpoint": head, "before_seq": "120", "limit": 10}, "older", list(range(20, 120, 10)), "20")
        self.assertEqual(self.page({"checkpoint": head}, "same", []), head)

        self.publish("agent.history_updated", entry={"role": "assistant", "content": "New", "created_at": 2, "seq": 135})
        latest = self.page({"checkpoint": head}, "append", [135])
        self.assertEqual(latest, {"boot": head["boot"], "seq": "135"})
        self.page({"checkpoint": {**head, "seq": "0"}, "limit": 50}, "append", [*range(10, 130, 10), 135])
        self.page({"checkpoint": {**head, "seq": "10"}, "limit": 10}, "replace", [*range(40, 130, 10), 135], "40")
        self.page({"checkpoint": {**latest, "boot": "earlier"}, "before_seq": "30", "limit": 10},
                  "replace", [*range(40, 130, 10), 135], "40")
        self.publish("agent.history_reverted", from_seq=20, deleted=12)
        self.page({"checkpoint": latest}, "replace", [10])

    def test_history_sync_receipts_are_private_to_their_sender_and_agent(self):
        sent = [self.request("/api/v1/agents/atlas/priority", "POST", {"payload": "Test"})[1]["id"] for _ in range(3)]
        elsewhere = self.request("/api/v1/agents/juniper/priority", "POST", {"payload": "Test"})[1]["id"]
        inbox = self.server.state.snapshot()["inbox"]
        inbox["atlas"].append({**inbox["atlas"][0], "id": "theirs", "sender": {"kind": "user", "id": "other"}})
        self.request("/__test/control", "POST", {"inbox": inbox})
        for message_id in sent[:2]:
            self.publish("message.processed", id=message_id)
        self.publish("agent.history_updated", entry={"role": "user", "content": "Test", "seq": 3, "message_id": sent[0]})
        ids = [*sent, elsewhere, "theirs", "missing"]
        self.assertEqual(self.sync({"receipt_ids": ids})[1]["receipts"], dict(zip(
            ids, ["recorded", "processed", "pending", "unknown", "unknown", "unknown"])))
        self.assertEqual(self.sync({})[1]["receipts"], {})

    def test_history_sync_is_advertised_and_guarded(self):
        with urllib.request.urlopen(self.base + "/api/v1/me") as response:
            self.assertEqual(response.headers["Saturn-History-Sync"], "1")
        for (status, code), reply in [((403, "viewer_changed"), self.sync({}, viewer="other")),
                                      ((404, "not_found"), self.sync({}, agent="missing"))]:
            self.assertEqual((reply[0], reply[1]["code"]), (status, code))
        for invalid in [{"limit": 9}, {"limit": 51}, {"before_seq": "1"}, {"unknown": 1},
                        *({"checkpoint": {"boot": "b", "seq": seq}} for seq in ("9223372036854775808", "+1", "", 1)),
                        *({"checkpoint": {"boot": "b", "seq": "1"}, "before_seq": seq} for seq in ("0", "2")),
                        {"checkpoint": {"boot": "", "seq": "1"}}, {"checkpoint": {"seq": "1"}},
                        *({"receipt_ids": ids} for ids in ([""], ["x", "x"], ["\u00e9" * 65], [str(n) for n in range(33)]))]:
            status, error = self.sync(invalid)
            self.assertEqual((status, error["code"]), (400, "invalid_request"), invalid)
        self.assertEqual(self.request("/api/v1/agents/atlas/history")[0], 501, "legacy paging fails closed")
        self.request("/__test/control", "POST", {"authenticated": False})
        self.assertEqual(self.sync({})[0], 401)

    @contextmanager
    def stream(self):
        """Yields the connection id and a reader of its next `(event name, data)`."""
        with urllib.request.urlopen(self.base + "/api/v1/events", timeout=3) as response:
            def read():
                name = None
                for line in response:
                    field, _, value = line.decode().rstrip("\n").partition(": ")
                    if field == "event": name = value
                    if field == "data": return name, json.loads(value)
            name, reset = read()
            self.assertEqual((name, reset["type"], reset["reason"]), ("stream.reset", "stream_reset", "connected"))
            yield reset["connection_id"], read

    def subscribe(self, connection, revision, *agents):
        status, body = self.request("/api/v1/events/subscriptions", "PUT",
                                    {"connection_id": connection, "revision": revision, "agent_ids": list(agents)})
        return status, body.get("agent_ids", body.get("code"))

    def chunk(self, content, agent="atlas"):
        self.publish("agent.stream_chunk", agent_id=agent, content=content)

    def test_detail_events_reach_only_subscribed_connections(self):
        entry = {"role": "assistant", "content": "New", "created_at": 2, "seq": 9}
        with self.stream() as (one, read_one), self.stream() as (two, read_two):
            self.assertNotEqual(one, two)
            self.assertEqual(self.subscribe(one, 1, "missing", "atlas", "atlas"), (200, ["atlas"]))
            self.assertEqual(read_one(), ("agent.stream_snapshot", {
                "type": "agent_stream_snapshot", "agent_id": "atlas", "content": "", "reasoning": ""}))
            self.assertEqual(self.server.state.snapshot()["subscriptions"], [["atlas"], []])
            self.chunk("hidden", "juniper")
            self.chunk("shown")
            self.publish("agent.reasoning_chunk", content="why")
            self.publish("agent.history_updated", entry=entry)
            self.publish("agent.stream_end")
            self.publish("agent.status_changed", id="atlas", status="idle")
            self.assertEqual([read_one()[0] for _ in range(5)], ["agent.stream_chunk", "agent.reasoning_chunk",
                             "agent.history_updated", "agent.stream_end", "agent.status_changed"])
            self.assertEqual(read_two()[0], "agent.status_changed", "global events need no subscription")
            self.assertEqual(self.subscribe(one, 2), (200, []))
            self.chunk("after")
            self.publish("agent.updated", id="atlas", title="Atlas")
            self.assertEqual(read_one()[0], "agent.updated")

    def test_a_new_subscription_starts_with_the_text_so_far(self):
        with self.stream() as (connection, read):
            def snapshot(revision, *agents):
                self.assertEqual(self.subscribe(connection, revision, *agents)[0], 200)
                name, data = read()
                return name, data["agent_id"], data["content"], data["reasoning"]

            self.publish("agent.reasoning_chunk", content="hm")
            self.chunk("so ")
            self.chunk("far")
            self.assertEqual(snapshot(1, "atlas"), ("agent.stream_snapshot", "atlas", "so far", "hm"))
            self.chunk(", more")
            self.assertEqual(read()[1]["content"], ", more")
            # An agent already in the set gets no second snapshot.
            self.assertEqual(snapshot(2, "atlas", "juniper")[1], "juniper")
            self.publish("agent.stream_end")
            self.assertEqual(read()[0], "agent.stream_end")
            self.assertEqual(self.subscribe(connection, 3)[0], 200)
            self.assertEqual(snapshot(4, "atlas")[2:], ("", ""))
            for ended in [("agent.status_changed", "idle"), ("agent.terminated", None)]:
                self.chunk("unfinished", "juniper")
                self.publish(ended[0], id="juniper", status=ended[1])
                self.assertEqual(self.server.state.snapshot()["live"], {}, ended)

    def test_subscription_refusals_leave_the_set_unchanged(self):
        agents = self.server.state.data["agents"]
        agents.update({f"a{n}": module.agent(f"a{n}", f"A{n}") for n in range(17)})
        with self.stream() as (connection, _):
            full = [f"a{n}" for n in range(16)]
            self.assertEqual(self.subscribe(connection, 5, *full, "a0"), (200, sorted(full)))
            for refused, reply in [((connection, 6, *full, "a16"), (400, "too_many_agents")),
                                   ((connection, 5, "a0"), (409, "stale_revision")),
                                   ((connection, 4, "a0"), (409, "stale_revision")),
                                   ((connection, 6, ""), (400, "invalid_request")),
                                   ((connection, 6, "x" * 129), (400, "invalid_request")),
                                   ((connection, "6", "a0"), (400, "invalid_request")),
                                   ((connection, -1, "a0"), (400, "invalid_request")),
                                   (("", 6, "a0"), (400, "invalid_request")),
                                   (("x" * 129, 6, "a0"), (400, "invalid_request")),
                                   (("missing", 6, "a0"), (404, "connection_not_found"))]:
                self.assertEqual(self.subscribe(*refused), reply)
            for body in [{}, {"connection_id": connection, "revision": 6},
                         {"connection_id": connection, "revision": 6, "agent_ids": [], "extra": 1}]:
                self.assertEqual(self.request("/api/v1/events/subscriptions", "PUT", body)[1]["code"], "invalid_request")
            self.request("/__test/control", "POST", {"user": {**module.USER, "id": "other"}})
            self.assertEqual(self.subscribe(connection, 6, "a0"), (404, "connection_not_found"))
            self.assertEqual(self.server.state.snapshot()["subscriptions"], [sorted(full)])

    def test_a_lag_drops_the_queue_and_the_set_but_keeps_the_connection(self):
        with self.stream() as (connection, read):
            self.assertEqual(self.subscribe(connection, 3, "atlas")[0], 200)
            self.assertEqual(read()[0], "agent.stream_snapshot")
            self.chunk("so far")
            self.assertEqual(read()[0], "agent.stream_chunk")
            self.request("/__test/control", "POST", {"lag": True})
            self.assertEqual(read(), ("stream.reset", {
                "type": "stream_reset", "connection_id": connection, "reason": "lagged"}))
            self.chunk(", unseen")
            self.assertEqual(self.subscribe(connection, 3, "atlas"), (409, "stale_revision"))
            self.assertEqual(self.subscribe(connection, 4, "atlas"), (200, ["atlas"]))
            self.assertEqual(read()[1]["content"], "so far, unseen")
            self.assertEqual(self.server.state.snapshot()["sse_total"], 1)

    def test_a_drop_ends_every_connection(self):
        with self.stream() as (connection, read):
            self.assertEqual(self.subscribe(connection, 1, "atlas")[0], 200)
            self.assertEqual(read()[0], "agent.stream_snapshot")
            self.request("/__test/control", "POST", {"drop": True})
            self.assertIsNone(read())
            self.assertEqual(self.subscribe(connection, 2, "atlas"), (404, "connection_not_found"))
        with self.stream() as (again, _):
            self.assertNotEqual(again, connection)
            self.assertEqual(self.server.state.snapshot()["subscriptions"], [[]])
        self.request("/__test/control", "POST", {"authenticated": False})
        self.assertEqual(self.request("/api/v1/events")[0], 401)

    def test_recent_sends_are_controllable(self):
        self.assertEqual(self.request("/api/v1/me/recent?limit=20"), (200, []))
        self.request("/__test/control", "POST", {"recent": [{"agent_id": "juniper"}]})
        self.assertEqual(self.request("/api/v1/me/recent?limit=20"), (200, [{"agent_id": "juniper"}]))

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
