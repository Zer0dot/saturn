#!/usr/bin/env python3
"""Loopback-only deterministic transport for the REAL opt-in App (never a proxy).

Serves an immutable client build. REST/SSE fixtures are
explicit test data, NOT a claim that a live Saturn runtime was exercised. Unknown
API calls fail closed. No real credentials, backend or production data is used.
"""
import argparse
import copy
import json
import queue
import re
import threading
import time
import uuid
from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import unquote, urlsplit


USER = {"id": "test-user", "display_name": "Test operator", "created_at": 1,
        "timezone": "UTC"}


def agent(agent_id, title):
    return {"id": agent_id, "title": title, "role": "Test agent", "status": "idle",
            "workstream": None, "parent_id": None, "system_prompt": None,
            "model": None, "reasoning_effort": None, "skill_scout_model": None,
            "skill_scout_reasoning_effort": None, "tool_scout_model": None,
            "tool_scout_reasoning_effort": None, "approval_scout_model": None,
            "approval_scout_reasoning_effort": None, "error_message": None}


def model(model_id, label, provider, group, efforts, dispatchable=True):
    return {"id": model_id, "genai_name": model_id, "provider": provider, "label": label,
            "group": group, "dispatchable": dispatchable, "reasoning_efforts": efforts}


FULL_EFFORTS = ["off", "low", "medium", "high", "max"]
# Differing effort sets prove the ladder segment shows only the row model's levels.
MODELS = [model("test-model", "Test model", "openai", "OpenAI", FULL_EFFORTS),
          model("mini-a", "Mini A", "openai", "OpenAI", FULL_EFFORTS),
          model("opus-x", "Opus X", "anthropic", "Anthropic", ["low", "medium", "high", "xhigh"]),
          model("haiku-flash", "Haiku Flash", "anthropic", "Anthropic", []),
          model("groq-llama", "Groq Llama", "groq", "Groq", ["low", "medium", "high"], False)]


def apply_tier_settings(data, body):
    """POST /settings/tier-models: validate every field, then persist all (atomic)."""
    tiers = data["settings"]["/settings/tier-models"]
    levels = {m["id"]: m["reasoning_efforts"] for m in data["models"]}
    names = ("cheap", "normal", "powerful")
    if not body or set(body) - set(names) - {"efforts", "default_tier"}:
        return {"code": "empty_body" if not body else "unsupported_field"}
    for tier in names:
        if tier in body and body[tier] not in levels:
            return {"code": "unknown_model", "tier": tier}
    efforts = body.get("efforts") or {}
    for tier, level in efforts.items():
        if tier not in names: return {"code": "unknown_tier", "tier": tier}
        if level is not None and level not in levels.get(body.get(tier, tiers[tier]), []):
            return {"code": "unsupported_effort", "tier": tier}
    if "default_tier" in body and body["default_tier"] not in names:
        return {"code": "unknown_tier"}
    for tier in names:
        if tier in body: tiers[tier] = body[tier]
    tiers["efforts"].update(efforts)
    if "default_tier" in body:
        tiers["default_tier"] = body["default_tier"]
        data["settings"]["/settings/models/default"]["tier"] = body["default_tier"]
    return None


def cursor(raw):
    """An unsigned decimal string within SQLite's integer range, or None."""
    seq = int(raw) if isinstance(raw, str) and re.fullmatch(r"[0-9]+", raw) else 2**63
    return seq if seq < 2**63 else None


def sync_request(body, boot):
    """`(anchor, before, limit, receipt_ids)`, or None where the runtime answers 400."""
    if not isinstance(body, dict) or set(body) - {"checkpoint", "before_seq", "limit", "receipt_ids"}:
        return None
    checkpoint, before = body.get("checkpoint"), body.get("before_seq")
    limit, ids = body.get("limit", 50), body.get("receipt_ids", [])
    if type(limit) is not int or not 10 <= limit <= 50 or not isinstance(ids, list) or len(ids) > 32:
        return None
    if not all(isinstance(i, str) and 1 <= len(i.encode()) <= 128 for i in ids) or len(set(ids)) != len(ids):
        return None
    if checkpoint is None:
        return None if before is not None else (None, None, limit, ids)
    if not isinstance(checkpoint, dict) or set(checkpoint) != {"boot", "seq"}:
        return None
    seq = cursor(checkpoint["seq"])
    if seq is None or not isinstance(checkpoint["boot"], str) or not checkpoint["boot"]:
        return None
    if before is not None:
        before = cursor(before)
        if before is None or not 1 <= before <= seq:
            return None
    return (seq if checkpoint["boot"] == boot else None), before, limit, ids


def sync_history(data, agent_id, anchor, before, limit, ids):
    # Fixture histories are stored chronologically, oldest first.
    rows = data["history"].get(agent_id, [])
    head = max((row["seq"] for row in rows), default=0)
    if anchor not in (None, 0, head) and all(row["seq"] != anchor for row in rows):
        anchor = None
    checkpoint = head
    if anchor is None:
        mode, page = "replace", rows
    elif before is not None:
        mode, checkpoint, page = "older", anchor, [row for row in rows if row["seq"] < before]
    elif anchor == head:
        mode, page = "same", []
    else:
        mode, page = "append", [row for row in rows if row["seq"] > anchor]
    older = None
    if len(page) > limit:
        mode = "replace" if mode == "append" else mode
        page = page[-limit:]
        older = str(page[0]["seq"])
    own = {"kind": "user", "id": data["user"]["id"]}
    sent = {row["id"]: row for row in data["inbox"].get(agent_id, []) if row.get("sender") == own}
    recorded = {row.get("message_id") for row in rows}

    def receipt(message_id):
        if message_id not in sent: return "unknown"
        if message_id in recorded: return "recorded"
        return "processed" if sent[message_id].get("processed") else "pending"

    return {"mode": mode, "checkpoint": {"boot": data["boot"], "seq": str(checkpoint)},
            "older_cursor": older, "rows": page, "receipts": {i: receipt(i) for i in ids}}


def commit(data, name, event):
    """Store what the runtime commits before it announces it, so sync agrees with SSE."""
    agent_id = event.get("agent_id")
    if name == "agent.history_updated":
        data["history"].setdefault(agent_id, []).append(copy.deepcopy(event["entry"]))
    elif name == "agent.history_reverted":
        data["history"][agent_id] = [row for row in data["history"][agent_id] if row["seq"] < event["from_seq"]]
    elif name == "message.processed":
        for row in data["inbox"].get(agent_id, []):
            if row["id"] == event["id"]: row["processed"] = True


def seed():
    return {"user": copy.deepcopy(USER), "authenticated": True, "boot": str(uuid.uuid4()),
            "agents": {"atlas": agent("atlas", "Atlas"),
                       "juniper": agent("juniper", "Juniper")},
            "history": {"atlas": [
                {"role": "user", "content": "Prepare the test brief.", "created_at": 1,
                 "seq": 1, "from": "user:test-user", "message_id": "fixture-initial"},
                {"role": "assistant", "content": "A real adapter renders this history.\n\nSecond paragraph.",
                 "created_at": 2, "seq": 2, "from": "atlas"}], "juniper": []},
            "inbox": {}, "callbacks": [], "requests": [], "unexpected": [],
            "work": {"agents": [], "edges": []}, "recent": [], "live": {},
            "skills": {"review-brief": {"name":"review-brief", "description":"Review synthetic briefs",
                "when_to_use":None, "argument_hint":None, "disable_model_invocation":False,
                "user_invocable":True, "created_by_agent_id":None, "created_at":1, "updated_at":1,
                "last_used_at":None, "associations":[],
                "body":"Keep claims supported.", "files":[{"path":"reference.md","size_bytes":14}]}},
            "skill_files": {"review-brief/reference.md":"Test reference"}, "attached_skills": {},
            "responses": {}, "fail_next": [], "delays": {}, "created": 0,
            "settings": {"/settings/system-prompt": {"value": None},
                         "/settings/tier-models": {"cheap": "haiku-flash", "normal": "test-model", "powerful": "opus-x",
                                                   "default_tier": "normal",
                                                   "efforts": {"cheap": None, "normal": "high", "powerful": "xhigh"}},
                         "/settings/models/default": {"tier": "normal"},
                         "/settings/reasoning-effort": {"value": "medium"},
                         "/settings/scouts": {"skill_turns": 10, "tool_turns": 10, "skill_enabled": True,
                                              "skill_scout_model": None, "tool_scout_model": None,
                                              "approval_scout_model": "cheap"},
                         "/settings/dispatcher-cap": {"value": 4, "config_default": 4},
                         "/settings/model-context": {}},
            "models": copy.deepcopy(MODELS), "sse_total": 0,
            # Empty: a runtime without a canvas registry, like most fixtures.
            "canvases": [], "ready_canvases": []}


# Delivered only to connections subscribed to the event's agent.
DETAIL_EVENTS = ("agent.stream_chunk", "agent.reasoning_chunk", "agent.stream_end", "agent.history_updated")
MAX_SUBSCRIBED_AGENTS = 16


def frame(name, data):
    return ("event: " + name + "\ndata: " + json.dumps(data) + "\n\n").encode()


def subscriptions_request(body):
    """`(connection_id, revision, sorted distinct agent_ids)`, or None where the runtime answers 400."""
    if not isinstance(body, dict) or set(body) != {"connection_id", "revision", "agent_ids"}:
        return None
    connection, revision, ids = body["connection_id"], body["revision"], body["agent_ids"]
    if type(revision) is not int or not 0 <= revision < 2**64 or not isinstance(ids, list):
        return None
    if not all(isinstance(i, str) and 1 <= len(i.encode()) <= 128 for i in [connection, *ids]):
        return None
    return connection, revision, sorted(set(ids))


class Listener:
    """One SSE connection; its id and revision outlive a lag, its agent set does not."""

    def __init__(self, viewer):
        self.id, self.viewer, self.revision = str(uuid.uuid4()), viewer, 0
        self.frames = queue.Queue()
        self.reset("connected")

    def reset(self, reason):
        self.agents = []
        with self.frames.mutex:  # In place: the response thread waits on this queue.
            self.frames.queue.clear()
        self.frames.put(frame("stream.reset", {
            "type": "stream_reset", "connection_id": self.id, "reason": reason}))


class State:
    def __init__(self):
        self.lock = threading.RLock()
        self.data = seed()
        self.listeners = {}
        self.message_count = 0

    def emit(self, name, data):
        payload = frame(name, data)
        with self.lock:
            self.track_live(name, data)
            for listener in self.listeners.values():
                if name not in DETAIL_EVENTS or data["agent_id"] in listener.agents:
                    listener.frames.put(payload)

    def track_live(self, name, data):
        """The current round's text, handed to connections that subscribe mid-stream."""
        live = self.data["live"]
        field = {"agent.stream_chunk": "content", "agent.reasoning_chunk": "reasoning"}.get(name)
        if field:
            live.setdefault(data["agent_id"], {"content": "", "reasoning": ""})[field] += data["content"]
        elif name == "agent.stream_end":
            live.pop(data["agent_id"], None)
        elif name == "agent.terminated" or name == "agent.status_changed" and data["status"] != "executing":
            live.pop(data["id"], None)

    def subscribe(self, body):
        """`(response, status)` for a PUT of one connection's whole agent set."""
        request = subscriptions_request(body)
        if request is None:
            return {"error": "Invalid subscription request", "code": "invalid_request"}, 400
        connection, revision, ids = request
        if len(ids) > MAX_SUBSCRIBED_AGENTS:
            return {"error": f"Subscribe to at most {MAX_SUBSCRIBED_AGENTS} agents", "code": "too_many_agents"}, 400
        listener = self.listeners.get(connection)
        if listener is None or listener.viewer != self.data["user"]["id"]:
            return {"error": "Event connection not found", "code": "connection_not_found"}, 404
        if revision <= listener.revision:
            return {"error": "A newer subscription revision was already applied", "code": "stale_revision"}, 409
        accepted = [i for i in ids if i in self.data["agents"]]
        for agent_id in accepted:
            if agent_id not in listener.agents:
                text = self.data["live"].get(agent_id, {"content": "", "reasoning": ""})
                listener.frames.put(frame("agent.stream_snapshot", {
                    "type": "agent_stream_snapshot", "agent_id": agent_id, **text}))
        listener.agents, listener.revision = accepted, revision
        return {"agent_ids": accepted}, 200

    def snapshot(self):
        with self.lock:
            data = copy.deepcopy(self.data)
            # Control-plane evidence never exposes callback answer payloads,
            # including synthetic credentials posted by the browser driver.
            for inbox in data["inbox"].values():
                for message in inbox:
                    if message.get("callback_id"):
                        message["payload"] = "[redacted callback answer]"
            return {**data, "sse_active": len(self.listeners),
                    "subscriptions": [sorted(listener.agents) for listener in self.listeners.values()]}


# Every canvas shares this one fixture; `/c/{id}` only scopes its paths.
CANVAS_PATH = re.compile(r"/c/([A-Za-z0-9_-]{1,64})(/.*)?")


def request_record(method, path, body):
    # Never turn callback or credential input into test logs. Normal message
    # payloads are exclusively synthetic driver text on this isolated server.
    sensitive = any(s in path for s in ("provider-keys", "operator/session", "web-search/keys"))
    sensitive = sensitive or isinstance(body, dict) and any(
        k in body for k in ("callback_id", "credential_token", "api_key", "token"))
    return {"method": method, "path": path,
            "body": {"redacted": True} if sensitive else body}


class Handler(SimpleHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass  # Avoid request/query/body logging; driver uses sanitized state.

    def end_headers(self):
        self.send_header("Cache-Control", "no-store")
        super().end_headers()

    def json(self, data, status=200, headers=()):
        raw = b"" if status == 204 else json.dumps(data).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        for header in headers:
            self.send_header(*header)
        self.end_headers()
        self.wfile.write(raw)

    def body(self):
        raw = self.rfile.read(int(self.headers.get("Content-Length", "0")))
        try:
            return json.loads(raw) if raw else {}
        except (ValueError, UnicodeDecodeError):
            return {"multipart_bytes": len(raw)}

    def canvas_path(self, method):
        """`/c/{id}/…` → `/…`, answering readiness and the SPA shell itself."""
        path = urlsplit(self.path).path
        match = CANVAS_PATH.fullmatch(path)
        if not match:
            return path
        rest = match[2] or "/"
        if method == "GET" and rest == "/health":
            with self.server.state.lock:
                ready = match[1] in self.server.state.data["ready_canvases"]
            self.json("ok" if ready else {"error": "canvas_not_ready"}, 200 if ready else 503)
            return None
        if method == "GET" and not rest.startswith(("/api/", "/ws")):
            self.path = "/"
            super().do_GET()
            return None
        return rest

    def do_GET(self):
        path = self.canvas_path("GET")
        if path is None:
            return
        if path == "/__test/state":
            return self.json(self.server.state.snapshot())
        if path == "/api/v1/events":
            return self.events()
        if path.startswith("/api/"):
            return self.api("GET", path, {})
        if path == "/ws":
            # Browser test owns the real protocol handshake through routeWebSocket.
            return self.json({"error": "WebSocket requires browser test route"}, 426)
        return super().do_GET()

    def do_POST(self):
        path = self.canvas_path("POST")
        body = self.body()
        if path == "/__test/control":
            state = self.server.state
            with state.lock:
                if body.get("reset"):
                    state.data = seed()
                for key in ("authenticated", "user", "agents", "history", "inbox", "callbacks",
                            "responses", "fail_next", "delays", "skills", "attached_skills",
                            "work", "recent", "canvases", "ready_canvases"):
                    if key in body:
                        state.data[key] = copy.deepcopy(body[key])
                if body.get("lag"):
                    for listener in state.listeners.values():
                        listener.reset("lagged")
                if body.get("drop"):
                    for listener in state.listeners.values():
                        listener.frames.put(None)
            for event in body.get("events", []):
                with state.lock:
                    commit(state.data, event["name"], event["data"])
                    state.emit(event["name"], event["data"])
            return self.json({"ok": True})
        return self.api("POST", path, body)

    def do_PUT(self):
        return self.api("PUT", self.canvas_path("PUT"), self.body())

    def do_DELETE(self):
        return self.api("DELETE", self.canvas_path("DELETE"), self.body())

    def events(self):
        state = self.server.state
        with state.lock:
            if not state.data["authenticated"]:
                return self.json({"error": "not authenticated"}, 401)
            listener = Listener(state.data["user"]["id"])
            state.listeners[listener.id] = listener
            state.data["sse_total"] += 1
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Connection", "keep-alive")
        self.end_headers()
        try:
            while True:
                try:
                    value = listener.frames.get(timeout=2)
                except queue.Empty:
                    value = b":\n\n"
                if value is None:  # Dropped: end the response so the client reconnects.
                    self.close_connection = True
                    return
                self.wfile.write(value)
                self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError, OSError):
            pass
        finally:
            with state.lock:
                del state.listeners[listener.id]

    def history_sync(self, agent_id, body):
        data = self.server.state.data
        if any(viewer != data["user"]["id"] for viewer in self.headers.get_all("Saturn-History-Viewer", [])):
            return self.json({"error": "History viewer changed", "code": "viewer_changed"}, 403)
        request = sync_request(body, data["boot"])
        if request is None:
            return self.json({"error": "Invalid history sync request", "code": "invalid_request"}, 400)
        if agent_id not in data["agents"]:
            return self.json({"error": "Agent not found", "code": "not_found"}, 404)
        return self.json(sync_history(data, agent_id, *request))

    def api(self, method, path, body):
        state = self.server.state
        if not path.startswith("/api/v1/"):
            return self.json({"error": "not an API route"}, 404)
        route = path[len("/api/v1"):]
        key = method + " " + route
        with state.lock:
            state.data["requests"].append(request_record(method, route, body))
            delay = state.data["delays"].get(key, 0)
            # Capture response/identity BEFORE delay, to model a stale response.
            response = copy.deepcopy(state.data["responses"].get(key))
            failures = state.data["fail_next"]
            failed = next((i for i, f in enumerate(failures) if f["request"] == key), None)
            failure = failures.pop(failed) if failed is not None else None
        if delay:
            time.sleep(min(delay, 10000) / 1000)
        if failure:
            return self.json({"error": failure.get("error", "Injected test failure")}, failure.get("status", 503))
        if response is not None:
            return self.json(response.get("body"), response.get("status", 200))
        with state.lock:
            data = state.data
            if not data["authenticated"]:
                return self.json({"error": "not authenticated"}, 401)
            if route == "/me" and method == "GET":
                return self.json(data["user"], headers=[("Saturn-History-Sync", "1")])
            match = re.fullmatch(r"/agents/([^/]+)/history/sync", route)
            if method == "POST" and match:
                return self.history_sync(unquote(match[1]), body)
            if method == "GET":
                if route == "/skills":
                    return self.json(list(data["skills"].values()))
                skill_route = re.fullmatch(r"/skills/([^/]+)(?:/files/(.+))?", route)
                if skill_route:
                    name, file_path = (unquote(v) if v else None for v in skill_route.groups())
                    if file_path is not None:
                        content = data["skill_files"].get(name + "/" + file_path)
                        if content is None: return self.json({"error":"file_not_found"},404)
                        raw = content.encode()
                        self.send_response(200)
                        self.send_header("Content-Type", "text/plain; charset=utf-8")
                        self.send_header("Content-Length", str(len(raw)))
                        self.end_headers()
                        self.wfile.write(raw)
                        return
                    return self.json(data["skills"].get(name, {"error":"skill_not_found"}),
                                     200 if name in data["skills"] else 404)
                if route == "/graph":
                    return self.json({"nodes": list(data["agents"].values()), "edges": []})
                if route == "/work": return self.json(data["work"])
                if route == "/canvases": return self.json(data["canvases"])
                if route == "/me/recent": return self.json(data["recent"])
                if route == "/users": return self.json([data["user"]])
                if route in ("/workstreams", "/files"): return self.json([])
                if route == "/callbacks/pending": return self.json(data["callbacks"])
                if route == "/provider-keys": return self.json({"openai": True, "anthropic": True})
                if route == "/models": return self.json({"models": data["models"]})
                if route == "/custom-providers": return self.json({"providers": []})
                if route in data["settings"]: return self.json(data["settings"][route])
                if route == "/canvas/rtk-savings":
                    return self.json({"canvas_id": "test", "observations": 0, "input_bytes": 0,
                                      "output_bytes": 0, "estimated_saved_tokens": 0})
                if route == "/dispatcher/status": return self.json({"paused": False})
                if route == "/auth/github/status": return self.json({"connected": False})
                if route == "/auth/codex/status": return self.json({"error": "capability unavailable in test"}, 404)
                if route == "/web-search": return self.json({"providers": {}, "selected": None})
                if route == "/integrations": return self.json([])
                match = re.fullmatch(r"/agents/([^/]+)(?:/(inbox|skills|integrations|asked-questions))?", route)
                if match and match[1] in data["agents"]:
                    agent_id, section = match.groups()
                    if section == "inbox": return self.json(data["inbox"].get(agent_id, []))
                    if section == "skills":
                        return self.json({"skills":[{**data["skills"][name],"attached_at":5,"attached_by":"user","use_count":0}
                            for name in data["attached_skills"].get(agent_id, [])]})
                    if section in ("integrations", "asked-questions"): return self.json([])
                    return self.json(data["agents"][agent_id])
            if method == "PUT" and route == "/events/subscriptions":
                return self.json(*state.subscribe(body))
            match = re.fullmatch(r"/skills/([^/]+)", route)
            if method == "PUT" and match:
                name = unquote(match[1])
                if name not in data["skills"]: return self.json({"error":"not_found"},404)
                if set(body) != {"body"}: return self.json({"error":"unsupported_test_fields"},400)
                data["skills"][name]["body"] = body["body"]
                return self.json(data["skills"][name])
            match = re.fullmatch(r"/skills/([^/]+)/fork", route)
            if method == "POST" and match:
                source, name = unquote(match[1]), body.get("name")
                if source not in data["skills"]: return self.json({"error":"not_found"},404)
                if not isinstance(name, str) or not re.fullmatch(r"[a-z0-9]+(-[a-z0-9]+)*", name) or len(name) > 64:
                    return self.json({"error":"invalid_name"},400)
                if name in data["skills"]: return self.json({"error":"skill_exists"},409)
                data["skills"][name] = {**copy.deepcopy(data["skills"][source]), "name": name,
                                        "created_by_agent_id": None, "associations": []}
                for path, content in list(data["skill_files"].items()):
                    if path.startswith(source + "/"):
                        data["skill_files"][name + path[len(source):]] = content
                return self.json(data["skills"][name], 201)
            match = re.fullmatch(r"/agents/([^/]+)/skills/([^/]+)", route)
            if method in ("POST", "DELETE") and match:
                agent_id, name = (unquote(v) for v in match.groups())
                if agent_id not in data["agents"] or name not in data["skills"]:
                    return self.json({"error":"not_found"},404)
                attached = data["attached_skills"].setdefault(agent_id, [])
                if method == "POST":
                    existed = name in attached
                    if not existed: attached.append(name)
                    return self.json({"status":"already_attached" if existed else "attached","skill":name},200 if existed else 201)
                if name not in attached: return self.json({"error":"not_attached"},404)
                attached.remove(name)
                return self.json({"status":"detached","skill":name})
            if method == "POST" and route == "/files":
                # Deterministic upload contract; no raw multipart bytes retained.
                return self.json({"path": "uploads/test-file.txt", "size_bytes": body.get("multipart_bytes", 0),
                                  "mime_type": "text/plain"})
            match = re.fullmatch(r"/agents/([^/]+)/(stop|retry|duplicate)", route)
            if method == "POST" and match and match[1] in data["agents"]:
                agent_id, action = match.groups()
                if action == "stop":
                    executing = data["agents"][agent_id]["status"] == "executing"
                    data["agents"][agent_id]["status"] = "idle"
                    state.emit("agent.status_changed", {"type": "agent_status_changed", "id": agent_id, "status": "idle"})
                    return self.json({"stopped": True, "was_executing": executing, "obligations_failed": 0})
                if action == "retry":
                    data["agents"][agent_id]["status"] = "idle"
                    state.emit("agent.status_changed", {"type": "agent_status_changed", "id": agent_id, "status": "idle"})
                    return self.json(None, 204)
                data["created"] += 1
                item = agent("created-" + str(data["created"]), body.get("title") or data["agents"][agent_id]["title"] + " (copy)")
                data["agents"][item["id"]] = item
                state.emit("agent.spawned", {"type": "agent_spawned", "id": item["id"], "title": item["title"], "parent_id": None, "role": item["role"]})
                return self.json(item)
            match = re.fullmatch(r"/agents/([^/]+)/inbox/([^/]+)", route)
            if method == "DELETE" and match and match[1] in data["agents"]:
                agent_id, message_id = match.groups()
                data["inbox"][agent_id] = [m for m in data["inbox"].get(agent_id, []) if m["id"] != message_id]
                state.emit("message.deleted", {"type": "message_deleted", "agent_id": agent_id, "id": message_id, "reason": "deleted"})
                return self.json(None, 204)
            if method == "POST" and route == "/canvases":
                name = (body.get("name") or "").strip()
                if not 1 <= len(name) <= 64:
                    return self.json({"error": "canvas name must be 1 to 64 characters", "code": "invalid_name"}, 400)
                item = {"id": "canvas-" + str(len(data["canvases"])), "name": name}
                item["path"] = "/c/" + item["id"]
                data["canvases"].append({**item, "role": "owner", "created_at": 3})
                return self.json(item, 201)
            if method == "POST" and route == "/agents":
                data["created"] += 1
                item = agent("created-" + str(data["created"]), body["title"])
                data["agents"][item["id"]] = item
                return self.json(item)
            if method == "POST" and route == "/logout":
                data["authenticated"] = False
                return self.json(None, 204)
            if method == "PUT" and route == "/me/timezone":
                data["user"]["timezone"] = body.get("timezone")
                return self.json(None, 204)
            if method == "PUT" and route == "/me":
                data["user"]["display_name"] = body["display_name"]
                return self.json(data["user"])
            scout = re.fullmatch(r"/settings/scouts/(skill|tool|approval)/model", route)
            if method == "PUT" and scout and set(body) == {"model"}:
                data["settings"]["/settings/scouts"][scout[1] + "_scout_model"] = body["model"]
                return self.json(None, 204)
            if method == "POST" and route == "/settings/tier-models":
                error = apply_tier_settings(data, body)
                if error: return self.json(error, 400)
                return self.json(None, 204)
            if method in ("POST", "PUT", "DELETE") and route in data["settings"]:
                if method in ("POST", "PUT"): data["settings"][route].update(body)
                return self.json({})
            reservation = re.fullmatch(r"/agents/([^/]+)/priority/reservations", route)
            if method == "POST" and reservation and reservation[1] in data["agents"]:
                callback_id = body.get("callback_id")
                if "callback_id" in body and not isinstance(callback_id, str):
                    return self.json({"code": "reservation_invalid"}, 422)
                callback = next((c for c in data["callbacks"] if c["id"] == callback_id), None)
                if callback_id and (callback is None or callback.get("purpose") is not None):
                    return self.json({"code": "reservation_invalid"}, 409)
                message_id = str(uuid.uuid4())
                data.setdefault("reservations", {})[message_id] = (data["user"]["id"], reservation[1], callback_id)
                return self.json({"message_id": message_id}, 201)
            match = re.fullmatch(r"/agents/([^/]+)/(inbox|priority)", route)
            decline = re.fullmatch(r"/agents/([^/]+)/callbacks/([^/]+)/decline-credential", route)
            if method == "POST" and (match or decline) and (match or decline)[1] in data["agents"]:
                agent_id = (match or decline)[1]
                if decline and body:
                    return self.json({"error": "refusal must not send a body"}, 400)
                callback_id = decline[2] if decline else body.get("callback_id")
                reserved = body.get("reservation_id")
                if reserved is not None:
                    leases = data.get("reservations", {})
                    if decline or match[2] != "priority" or leases.get(reserved) != (data["user"]["id"], agent_id, callback_id):
                        return self.json({"code": "reservation_invalid"}, 409)
                    del leases[reserved]
                callback = next((c for c in data["callbacks"] if c["id"] == callback_id), None)
                if callback_id and callback is None:
                    return self.json({"error": "callback_already_fulfilled"}, 409)
                protected = callback and (callback.get("purpose") or "").endswith("_credential")
                if decline and not protected:
                    return self.json({"error": "not a credential request"}, 400)
                if decline:
                    payload = "Question: protected request\n\nAnswer: User declined to answer."
                else:
                    payload = "Question: protected request\n\nAnswer: [credential redacted]" if protected else body["payload"]
                urgency = "normal" if callback_id or match[2] == "inbox" else "priority"
                state.message_count += 1
                row = {"id": reserved or f"message-{state.message_count}",
                       "sender": {"kind": "user", "id": data["user"]["id"]},
                       "to_agent": agent_id, "urgency": urgency,
                       "msg_type": "callback_response" if callback_id else "standard", "payload": payload, "processed": False,
                       "created_at": 3, "attachments": body.get("attachments", []), "callback_id": callback_id}
                data["inbox"].setdefault(agent_id, []).append(row)
                if callback_id:
                    data["callbacks"] = [c for c in data["callbacks"] if c["id"] != callback_id]
                state.emit("message.sent", {"type": "message_sent", "id": row["id"],
                    "sender": row["sender"], "to": agent_id, "msg_type": row["msg_type"],
                    "urgency": urgency,
                    "payload": payload, "created_at": row["created_at"], "workstream": None,
                    "attachments": row["attachments"]})
                return self.json(row, 201)
            match = re.fullmatch(r"/agents/([^/]+)", route)
            if method == "PUT" and match and match[1] in data["agents"]:
                data["agents"][match[1]].update(body)
                return self.json(data["agents"][match[1]])
            data["unexpected"].append(key)
        return self.json({"error": "Unsupported test route: " + key}, 501)


class Server(ThreadingHTTPServer):
    daemon_threads = True
    def __init__(self, address, handler):
        super().__init__(address, handler)
        self.state = State()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--directory", required=True, type=Path)
    parser.add_argument("--port", default=8140, type=int)
    args = parser.parse_args()
    if not (args.directory / "index.html").is_file():
        parser.error("directory must contain an immutable compiled App index.html")
    Server(("127.0.0.1", args.port), partial(Handler, directory=str(args.directory))).serve_forever()


if __name__ == "__main__":
    main()
