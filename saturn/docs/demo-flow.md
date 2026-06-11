# Saturn Multiplayer MVP — End-to-End Demo Flow

Runnable curl script verifying the full multiplayer backend. Requires `jq` for JSON parsing.

## Setup

```bash
export SATURN_SESSION__SECRET=$(openssl rand -hex 32)
cargo run
# In another terminal:
export BASE=http://localhost:3000/api/v1
```

## 1. Login as two users

```bash
# Alice
curl -s -c /tmp/alice.jar -X POST $BASE/login \
  -H 'Content-Type: application/json' -d '{"display_name":"alice"}' | jq .
# → {"id":"...","display_name":"alice","created_at":...}

# Bob
curl -s -c /tmp/bob.jar -X POST $BASE/login \
  -H 'Content-Type: application/json' -d '{"display_name":"bob"}' | jq .

# Verify /me
curl -s -b /tmp/alice.jar $BASE/me | jq .display_name
# → "alice"

# Verify /users lists both
curl -s -b /tmp/alice.jar $BASE/users | jq '.[].display_name'
# → "alice" "bob"
```

## 2. Auth gate works

```bash
# No cookie → 401
curl -s -o /dev/null -w '%{http_code}' $BASE/agents
# → 401

# With cookie → 200
curl -s -o /dev/null -w '%{http_code}' -b /tmp/alice.jar $BASE/agents
# → 200
```

## 3. Create an agent

```bash
AGENT_ID=$(curl -s -b /tmp/alice.jar -X POST $BASE/agents \
  -H 'Content-Type: application/json' \
  -d '{"title":"Demo Agent"}' | jq -r .id)
echo "Agent: $AGENT_ID"
```

## 4. Both users send messages — verify sender identity

```bash
# Alice sends
curl -s -b /tmp/alice.jar -X POST $BASE/agents/$AGENT_ID/inbox \
  -H 'Content-Type: application/json' \
  -d '{"payload":"hello from alice"}' | jq .sender
# → {"kind":"user","id":"<alice_uuid>"}

# Bob sends
curl -s -b /tmp/bob.jar -X POST $BASE/agents/$AGENT_ID/inbox \
  -H 'Content-Type: application/json' \
  -d '{"payload":"hello from bob"}' | jq .sender
# → {"kind":"user","id":"<bob_uuid>"}
```

## 5. Check graph — verify user edges

```bash
curl -s -b /tmp/alice.jar $BASE/graph | jq '.edges[] | {from, to}'
# → {"from":"user:<alice_uuid>","to":"<agent_id>"}
# → {"from":"user:<bob_uuid>","to":"<agent_id>"}
```

## 6. Targeted ask_user callback

```bash
ALICE_ID=$(curl -s -b /tmp/alice.jar $BASE/me | jq -r .id)

# Create a callback targeting alice (simulating what ask_user tool does)
CB_ID=$(curl -s -b /tmp/alice.jar $BASE/agents/$AGENT_ID/callbacks | jq -r '.awaiting[0].id // empty')
# If no callback exists yet, create one directly for testing:
# (In normal operation, the agent creates these via ask_user tool)

# To test properly, send the agent a task that triggers ask_user,
# or create a callback directly via the DB in a test script.

# Bob tries to answer a callback targeted at alice → 403
# curl -s -b /tmp/bob.jar -X POST $BASE/agents/$AGENT_ID/inbox \
#   -H 'Content-Type: application/json' \
#   -d "{\"payload\":\"bob's answer\",\"callback_id\":\"$CB_ID\"}" | jq .
# → {"error":"This callback is addressed to a different user","code":"wrong_user"}

# Alice answers → 201
# curl -s -b /tmp/alice.jar -X POST $BASE/agents/$AGENT_ID/inbox \
#   -H 'Content-Type: application/json' \
#   -d "{\"payload\":\"alice's answer\",\"callback_id\":\"$CB_ID\"}" | jq .
# → {"id":"...","sender":{"kind":"user","id":"..."},"msg_type":"callback_response",...}
```

*Note: callback targeting is best tested via the integration tests (`cargo test ask_user_callback`) since creating callbacks requires agent tool execution. The 3 targeting tests cover: targeted user succeeds, wrong user rejected (403), untargeted any user succeeds.*

## 7. SSE events — verify sender object

```bash
# In a separate terminal, listen for events:
curl -s -b /tmp/alice.jar -N $BASE/events &
SSE_PID=$!

# Send a message (from another terminal)
curl -s -b /tmp/bob.jar -X POST $BASE/agents/$AGENT_ID/inbox \
  -H 'Content-Type: application/json' \
  -d '{"payload":"sse test"}'

# SSE output should include:
# event: message.sent
# data: {"type":"message_sent","id":"...","sender":{"kind":"user","id":"<bob_uuid>"},...}

kill $SSE_PID 2>/dev/null
```

## 8. Logout

```bash
curl -s -b /tmp/alice.jar -c /tmp/alice.jar -X POST $BASE/logout | jq .
# → {"ok":true}

# Verify session is cleared
curl -s -o /dev/null -w '%{http_code}' -b /tmp/alice.jar $BASE/me
# → 401
```

## 9. Startup validation

```bash
# Missing secret → exits with error
unset SATURN_SESSION__SECRET
cargo run 2>&1 | head -3
# → FATAL: SATURN_SESSION__SECRET is not set...

# Too-short secret → exits with error
SATURN_SESSION__SECRET=short cargo run 2>&1 | head -3
# → FATAL: SATURN_SESSION__SECRET must be at least 32 bytes...
```

## Automated test coverage

The integration test suite covers all of the above programmatically:

```bash
cargo test
# 81 tests: 63 api + 6 events + 9 lib + 3 sandbox
```

Key test groups:
- **Auth:** login, logout, me, users, protected endpoints, bogus cookies (11 tests)
- **ask_user targeting:** targeted user succeeds, wrong user 403, untargeted any user, terminate fails targeted callbacks (4 tests)
- **MessageSender:** all message endpoints return `sender` object, graph uses `sender_kind`/`sender_id` grouping
