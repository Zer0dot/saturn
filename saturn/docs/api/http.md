# Saturn HTTP API Reference

All endpoints prefixed with `/api/v1`. See [models.md](models.md) for data schemas, enums, and error format.

Authentication has [two documented modes](models.md#authentication). Within `/api/v1`,
`POST /login`, `GET /auth/github/callback`, and `GET /auth/github/app/callback` are public; the callbacks
resolve the session themselves and redirect. The MCP OAuth launch and callback routes also
check their own authorization, described below. Other authenticated endpoints require `__Host-saturn_session`
(hosted/default features) or `saturn_user` (open/`--no-default-features`) and otherwise return
`401 unauthorized`. Both modes reject the reserved `system` identity (case-insensitive) with
`403 forbidden`; login also refuses the name. Open mode still requires `SATURN_SESSION__SECRET` for GitHub
OAuth-state signing.

Hosted `<identity>:<nonce>` cookies key revocable session rows and fail after logout, 7 idle days,
30 absolute days, or when using the obsolete nonce-less format. Open mode has no session rows or
revocation; every request looks its public user ID up directly.

**Hosted tenant binding:** with `SATURN_TENANT__OWNER=<provider>:<sub>`, only that identity and
provisioned users are allowed (`403 not_tenant_member`). With `SATURN_TENANT__EDGE_PROOF`, each
request must prove edge transit through the injected header or Fly replay state
(`403 edge_proof_required`). When both are unset (hosted local/dev), neither gate applies. Both variables
are ignored in open mode.

**Hosted auto-provisioning:** a valid signed identity without a user row creates one, using the
identity for `id` and initial `display_name` after stripping control characters, limiting to 64
characters, and falling back to `user`. This bridges edge-verified OAuth; open mode creates users
only through login. A normalized name collision with a user or active agent instead gets a salted
`user-<8hex>` name derived from `SATURN_SESSION__SECRET`. Rename through
[`PUT /me/display-name`](#put-medisplay-name).

## Auth

### POST /login

**Public** (no session required). Behavior forks by build mode.

**Hosted mode:** creates the user if no user with that display name exists, otherwise returns the existing one (`existing` is ignored). Always sets the session cookie on success.

**Open mode:** if a user with that display name already exists and `existing` is not `true`, returns `409` `code: "name_exists"` and sets **no** cookie. The same 409 answers a name matching a stored user only case-insensitively, even with `existing: true` (no identity aliasing). Body: `{ "error": "...", "code": "name_exists", "name": "<stored display name>" }`. Clients should confirm ("A user named X already exists. Log in as X?", X = `name`) and re-POST exactly `name` with `existing: true` to log in as that user. If the name is free, creates the user and sets the cookie.

**Request:**
```json
{
  "display_name": "alice",
  "timezone": "America/New_York",
  "existing": false
}
```

- `display_name` is trimmed before validation
- Must be non-empty after trim and ≤ 64 characters
- `existing` is **optional**, open mode only — `true` logs in as the existing user with that name instead of 409ing; hosted mode ignores it, since a repeat login there always returns the existing user
- `timezone` is **optional** — IANA zone name (e.g. `"America/New_York"`, `"Europe/Berlin"`, `"Asia/Tokyo"`). When supplied on first login, persists on the user row so agents can look it up via the `get_timezone` tool. Validated against the `chrono-tz` IANA database; bogus values return `400 invalid_timezone`. Sending it on a repeat login also updates the stored value (a logged-in user moving across zones).
  - **Visualizer integration:** read from `Intl.DateTimeFormat().resolvedOptions().timeZone` and include in the body. If the user is already logged in (cookie present), prefer `PUT /me/timezone` over re-logging.

**Response:** `User` (200). Hosted: `Set-Cookie: __Host-saturn_session=...; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age=2592000` — the signed value is `<user_id>:<nonce>`, a fresh nonce (= fresh revocable session) per login. Open: `Set-Cookie: saturn_user=<user_id>; HttpOnly; SameSite=Lax; Path=/; Max-Age=34560000` — plain, unsigned, no `Secure`. The `User` body includes the `timezone` field (null if unset).

**Status:** 200, 400 (`invalid_display_name`, `invalid_timezone`), 403 (`login_disabled` — hosted tenant mode), 409 (`name_collision` — agent-title clash; `name_exists` — open mode), 500

---

### POST /logout

**Hosted mode:** revokes the caller's session server-side (the same cookie stops verifying everywhere, not just in this browser) and clears the cookie. Requires a valid session.

**Open mode:** just clears the cookie — there's no server-side session row to revoke.

**Response:** `{ "ok": true }` (200), with a removal `Set-Cookie` header (Path=/, Max-Age=0; hosted also sets Secure)

**Status:** 200, 401 (`unauthorized`)

---

### GET /me

Returns the currently authenticated user. `Saturn-History-Sync: 1` advertises
history sync for this canvas/session. Fall back to GET history only when a
successful `/me` lacks the capability, never on authorization failure.

**Response:** `User` (200) — includes the `timezone` field (null if unset).

**Status:** 200, 401 (`unauthorized`)

---

### PUT /me/display-name

Rename the current user. Primary client: edge-OAuth flows where the auto-provisioned display_name (initially derived from the opaque Google sub) is ugly and the user wants a real name.

**Request:**
```json
{ "display_name": "alice" }
```

- Trimmed before validation
- Must be non-empty after trim and ≤ 64 characters
- `system` is reserved (case-insensitive)
- Must not collide with an active agent's title or another user's display_name

**Response:** updated `User` (200).

**Status:** 200, 400 (`invalid_display_name`), 401 (`unauthorized`), 404 (`user_not_found`), 409 (`name_collision`), 500

---

### PUT /me/timezone

Set, change, or clear the current user's IANA timezone. The `get_timezone` agent tool reads from this — agents converting "9am" / "Monday morning" / "in two hours" requests into UTC cron expressions look it up here.

**Request:**
```json
{ "timezone": "America/New_York" }
```

- `timezone`: IANA zone name (e.g. `"America/New_York"`). Validated against the `chrono-tz` database; bogus values return `400 invalid_timezone`.
- To **clear** a previously-set timezone, pass `{ "timezone": null }` or `{ "timezone": "" }`.

**Response:** `204 No Content` on success.

**Status:** 204, 400 (`invalid_timezone`), 401 (`unauthorized`), 404 (`user_not_found` — only if the user was deleted between cookie issuance and this call), 500

---

### GET /me/recent

The current user's Recent list: one row per non-terminated persistent agent, holding the latest `standard` message this user sent it (`POST /agents/{id}/inbox` or `/priority`), newest first. Agent, system and schedule traffic, ask answers, and other users' sends never add or reorder rows; agents the user never messaged are absent.

**Query:** `limit` (default 20, 1–100).

**Response:** 200
```json
[{ "agent_id": "uuid", "last_sent_at": "2026-11-16T17:41:52Z" }]
```

**Status:** 200, 400 (`invalid_query_param`), 401, 500

---

### GET /users

Returns all users that have ever logged in to this Saturn instance, ordered by `created_at` ascending. Used by the visualizer to resolve sender display names in message history.

**Response:** `User[]` (200)

**Status:** 200, 401 (`unauthorized`), 500

---

## GitHub App

One shared GitHub **App installation** supplies on-demand agent `gh`/`git` tokens scoped to exactly
the repositories on which the App is installed—not an OAuth App's all-or-nothing `repo` scope—and
acts as `{slug}[bot]`. App identity and private key come from the primary manifest flow
(`source: "manifest"`, encrypted key), which works on self-host/local/tenant deployments, or fallback
operator `app_id`/`app_slug`/`private_key` config (`source: "config"`). Lifecycle: **not provisioned →
(set up) → provisioned → (install) → connected**.

**Reconcile-on-read:** Saturn has no GitHub webhook subscription. `GET /auth/github/status` uses an
App JWT to check `GET /app` (liveness and current owner, including transfer/deletion) and then the
authoritative installation list, cached ~60 seconds unless `?refresh=1`. It clears a vanished stored
install, adopts a sole untracked live install—including one installed directly on github.com—or
exposes multiple live installs as `candidates`. Clear/adopt transitions emit `github.disconnected` or
`github.connected` with `by_user_id: null`. Only definitive answers mutate
state: App 401/404 sets `app_unreachable` without deleting ambiguous local state; transport failure
serves last-known state with `stale: true`.

**Origin-derived URLs:** manifest setup/callback and post-auth redirects use the request origin;
`SATURN_GITHUB__CALLBACK_URL` and `SATURN_GITHUB__POST_AUTH_REDIRECT` are optional fallbacks used
only when a proxy leaves no derivable origin. GitHub cannot update registered App URLs, so moving origins requires
deprovision/reprovision, though reconcile adoption remains origin-independent.

**Advanced PAT mode:** `PUT /auth/github/pat` validates against `GET /user`, then stores the
encrypted PAT; App and PAT coexist, and `/auth/github/mode` selects one. PAT agents act as the token
owner (including commit attribution), bypassing canvas-pool/extras because PATs cannot be
down-scoped; use a fine-grained PAT.
Status probes the active PAT about every 60 seconds; a definitive 401 sets `pat_invalid` without
clearing it.

**GHES:** set `github_base` (for example, `https://ghe.example.com`) and `api_base`
(`https://ghe.example.com/api/v3`); manifest/install/mint calls use that host.

### Client flow

```
┌─────────────┐      1. window.location = '/api/v1/auth/github/start'
│ Visualizer  │ ─────────────────────────────────────────────────────▶ Saturn
└─────────────┘
                                                        2. Set state cookie
                                                        3. 303 → github.com/apps/<slug>/installations/new?state=...

┌────────────┐      4. User picks repos & installs the App
│ github.com │
└────────────┘      5. 302 → {callback_url}?installation_id=&setup_action=&state=

                    6. Saturn verifies state, fetches installation metadata (App JWT), saves the row
                    7. 303 → {post_auth_redirect}?github_auth=success
                       (on failure: ?github_auth=error&code=<code>)

┌─────────────┐     8. Visualizer reads query params, shows toast, reloads state
│ Visualizer  │ ◀──────────────────────────────────────────────────── Saturn
│             │     9. GET /auth/github/status → { connected: true, ... }
└─────────────┘     10. SSE: github.connected event fires for all canvas subscribers
```

The **callback** endpoint is invoked only by GitHub's redirect. The visualizer must never call it directly.

### Who may change the GitHub setup

On every canvas, the default one included, only whoever connected a piece of the GitHub setup may change it; other members get `403 github_not_manager`:
- `GET /auth/github/app/new`, `GET /auth/github/start` (and the install callback's write), repo pool (`PUT`/`DELETE /auth/github/pool`), `POST /auth/github/installation` and `POST /auth/github/disconnect`: whoever connected the installation, else whoever set up the App — so anyone may set up and install the first one;
- `POST /auth/github/app/deprovision`: whoever set up the App;
- approving an agent's `request_github_repo` ask (answering its callback with Approve): whoever connected the installation, else whoever set up the App. Anyone else's Approve is checked before anything is written and recorded as the answer "Not approved: only the person who connected GitHub can approve repo access.", which the agent receives; nothing is granted;
- `PUT`/`DELETE /auth/github/pat` and `POST /auth/github/mode`: whoever saved the PAT, else whoever connected the installation, else whoever set up the App. A saved PAT is active at once, so the first one needs whoever manages the App setup; with no GitHub setup recorded anyone may save it.

With nobody recorded (or that user deleted), any member may. An installation adopted by reconcile is recorded as connected by whoever set up the App.

The App, its installation and the PAT serve every canvas, so every change to them is made from the default canvas only: off it, even whoever connected them gets `409 github_default_canvas_only` from `app/new`, `start`, `installation`, `disconnect`, `app/deprovision`, `PUT`/`DELETE /auth/github/pat` and `mode`, and those `can` flags are `false` there for everyone. A canvas's repo pool and approving its agents' repository requests are changed on that canvas. The `can` flags in `GET /auth/github/status` and `GET /auth/github/repositories` come from the same decision.

### GET /auth/github/start

**This is a full-page navigation, not a fetch.** The browser must actually navigate to this URL so GitHub's install page can redirect back to the callback on Saturn's origin with cookies intact.

**In the visualizer:**
```ts
// Correct
<a href="/api/v1/auth/github/start">Connect GitHub</a>
// or
window.location.href = '/api/v1/auth/github/start';

// Incorrect — the redirect chain breaks cookie delivery
fetch('/api/v1/auth/github/start', { credentials: 'include' });
```

**Behavior:**
1. Sets a signed HTTP-only `saturn_github_oauth_state` cookie (short-lived, session-scoped) carrying a random CSRF nonce bound to the initiating session's user id.
2. Returns a 303 redirect to `https://github.com/apps/<app_slug>/installations/new` with a `state` query param (the nonce).

**Response:** `303 See Other` with `Location: https://github.com/apps/<slug>/installations/new?state=...` and `Set-Cookie: saturn_github_oauth_state=...`

**Status:** 303, 401 (`unauthorized`), 403 (`github_not_manager`), 409 (`github_default_canvas_only` — called on a canvas other than the default; GitHub's callbacks return to the default canvas), 503 (`github_not_configured` — server has no GitHub App credentials), 500

---

### GET /auth/github/callback

**Handled by Saturn; do not call from client code.** GitHub redirects the user to the App's Setup URL after install.

Query params: `installation_id` + `setup_action` + `state` on success, or `error` + `error_description` on cancellation.

**Behavior on success:**
1. Verifies the `state` query param matches the signed cookie value, and that the completing session is the same one that started the flow (CSRF + cross-session graft protection).
2. Mints an App JWT (RS256, from the App id + private key) and GETs `/app/installations/{installation_id}` for the account + slug.
3. Upserts the singleton `github_installation` row (overwrites any previous installation). No token is stored — installation tokens are minted on demand.
4. Emits `github.connected` SSE event to all canvas subscribers.
5. Clears the state cookie (single-use).
6. Returns a 303 redirect to `{post_auth_redirect}?github_auth=success`.

**Behavior on failure:** always a 303 redirect to `{post_auth_redirect}?github_auth=error&code=<error_code>` (so the user lands on the visualizer and the UI can show a toast — never on a raw JSON error page). The state cookie is cleared. Possible `code` values:

| `code` | Meaning |
|---|---|
| `install_denied` | User cancelled on GitHub's install screen |
| `missing_installation` | GitHub didn't include `installation_id` in the redirect (malformed request) |
| `bad_installation` | `installation_id` was present but not a valid integer |
| `missing_state` | GitHub didn't include `state` (malformed request) |
| `invalid_state` | State cookie present but unparseable or mismatching the query param (CSRF signal) |
| `session_mismatch` | The session completing the flow differs from the one that started it |
| `github_not_manager` | Someone else now manages the GitHub setup; nothing was written |
| `session_lost` | No session cookie, or the cookie points to a user row that no longer exists (most commonly: Saturn restarted with a wiped DB while the browser kept its old cookie). The fix is to log out and back in. |
| `installation_fetch_failed` | `GET /app/installations/{id}` on GitHub returned non-2xx or malformed JSON |
| `db_error` | Failed to save the installation row |

**Cookie-less landings** redirect with `?github_auth=pending` instead of an error: no state cookie means the install started on github.com (GitHub's Setup-URL redirect), not in this browser session — nothing is written; the visualizer shows "Finishing GitHub setup…" and forces a status refresh, and reconcile adopts the installation from GitHub's authenticated list.

The only case that returns JSON (not a redirect) is `github_not_configured` — when the server has no App credentials. Properly-configured deployments will never hit that.

**Auth note:** `/auth/github/callback` is a **public route** (not gated by the session middleware). It reads the session cookie itself and falls back to the `session_lost` redirect on any session problem, so browsers never see raw 401 JSON on the callback hop — even after a DB reset. The companion endpoints (`/start`, `/status`, `/disconnect`) still require a valid session.

**Status:** 303 (success OR error — check query params on the `post_auth_redirect` URL), 503 (`github_not_configured`)

---

### GET /auth/github/status

Returns the connection state, **reconciled live against GitHub** (see *Reconcile-on-read* above). Reconcile runs when App credentials resolve; its result is cached in-process for ~60s — pass `?refresh=1` to bypass the cache (the settings panel does this on open). Reconcile itself may write: adopting a sole live installation, clearing a vanished one (each with its SSE event), and refreshing `owner_login` after an App transfer. No access token is ever stored, so none can be returned.

**Response when connected (200):**
```json
{
  "provisioned": true,
  "source": "manifest",
  "owner_login": "acme-org",
  "key_error": false,
  "app_unreachable": false,
  "stale": false,
  "connected": true,
  "suspended": false,
  "account_login": "acme-org",
  "bot_login": "saturn-app[bot]",
  "repository_selection": "selected",
  "connected_by": {
    "id": "user-uuid",
    "display_name": "alice"
  },
  "auth_mode": "app",
  "pat_configured": false,
  "pat_invalid": false,
  "pat_key_error": false,
  "pat_stale": false
}
```

The App fields drive a connect-panel state machine — `key_error` → **provisioned-but-unusable** (re-provision); else `app_unreachable` → **App gone on GitHub** (forget); else `!provisioned` → **not provisioned** (set up); else `connected` → **connected**; else non-empty `candidates` → **pick an installation**; else **provisioned (install)**. The `pat_*` fields + `auth_mode` describe the PAT half independently.

- `provisioned`: `true` when App credentials resolve (a stored manifest registration **or** config/env).
- `source`: `"manifest"` | `"config"` — provenance of the stored/resolved App. Follows the stored row, so it is still present in the `key_error` state. Omitted when nothing is provisioned.
- `owner_login`: account the App lives under — live from `GET /app` when reconcile succeeded (tracks App transfers), else last-known.
- `key_error`: `true` when a stored registration exists but its key won't decrypt (the instance credential key changed) — provisioned-but-unusable; the fix is re-provision (`POST /auth/github/app/deprovision` then set up again).
- `app_unreachable`: `true` when GitHub answered 401/404 to the JWT-authed App probe — the App was deleted on GitHub or its key revoked there. Local rows are preserved (the signal is ambiguous); the exit is `POST /auth/github/app/deprovision`.
- `stale`: `true` when GitHub couldn't be reached this pass — all fields are last-known local state.
- `suspended`: `true` when the stored installation is suspended on GitHub (token mints will fail until unsuspended there).
- `candidates`: present when several live installations exist and none is connected — array of `{ installation_id, account_login, account_type, repository_selection, suspended }` for `POST /auth/github/installation`.
- `account_login`: the org/user account the App is installed on. Present iff `connected: true`.
- `bot_login`: the `{slug}[bot]` identity agents act as. Present iff `connected: true`.
- `repository_selection`: `"all"` or `"selected"` — how the user scoped the App at install time. Omitted if GitHub didn't report it.
- `connected_by`: the Saturn user who completed the install; for an installation reconcile adopted, whoever set up the App. Absent when that user was deleted or nobody is recorded.
- `auth_mode`: `"app"` | `"pat"` — which credential agents use right now.
- `pat_configured`: `true` when a PAT is stored (whether or not it's the active mode).
- `pat_login`: the token owner's login — live from the `GET /user` probe when it succeeded, else as captured at save time. Omitted when no PAT is stored.
- `pat_invalid`: `true` when the active-PAT probe got a definitive 401 (token expired/revoked). The row is preserved; the fix is replacing the token.
- `pat_key_error`: `true` when the stored PAT won't decrypt with this instance's credential key.
- `pat_stale`: `true` when GitHub couldn't be reached for the PAT probe — PAT fields are last-known.
- `can`: what the caller may change, one flag per action — `install`, `pool_edit`, `select_installation`, `disconnect`, `forget_app`, `pat_save`, `pat_remove`, `pat_mode`, `grant_repo`, plus `install_default`: whether the caller may install from the default canvas (`install` with the default canvas as scope; on the default canvas it equals `install`). See **Who may change the GitHub setup** below.
- **Never contains** an access token or any credential material

**Live updates:** the visualizer should also subscribe to `github.connected`, `github.disconnected`, `github.app_provisioned`, `github.app_deprovisioned`, `github.pat_updated`, `github.pat_cleared`, and `github.auth_mode_changed` SSE events — another user on the same canvas (or reconcile itself) can change the connection state at any time, and the UI needs to reflect that without a refresh.

**Status:** 200, 401 (`unauthorized`), 500

---

### POST /auth/github/installation

Connects one of the App's live installations — the submit action for the `candidates` picker. The id must appear in GitHub's authenticated `GET /app/installations` list (a client can't graft a foreign installation). Every canvas's repo pool and per-agent grants belong to the installation they were chosen under; once another is connected, each canvas starts over (see `GET /auth/github/repositories`), so stale repo ids can never poison scoped-token mints. Emits `github.connected`.

**Request body:**
```json
{ "installation_id": 42 }
```

**Response (200):**
```json
{ "ok": true, "account_login": "acme-org" }
```

**Status:** 200, 400 (bad body), 401 (`unauthorized`), 403 (`github_not_manager`), 409 (`github_default_canvas_only`), 404 (`installation_not_found`), 502 (`github_unreachable` / `installation_fetch_failed`), 503 (`github_not_configured` / `github_key_error`)

---

### POST /auth/github/disconnect

**Uninstalls the App from its account on GitHub** (JWT-authed `DELETE /app/installations/{id}`; a 404 from GitHub counts as already-uninstalled), then clears local state — Saturn and GitHub never silently diverge. If GitHub can't be reached, nothing changes locally and the call fails with 502. A dead App (`app_unreachable`) can't uninstall this way; its exit is `POST /auth/github/app/deprovision` (local-only by design).

**Effect:**
- Removes the installation on GitHub, then deletes the `github_installation` row (+ this canvas's repo pool and per-agent grants; other canvases drop theirs on their next read).
- Emits `github.disconnected` SSE event to all canvas subscribers.
- Any agent bash turn that starts *after* this call will not have `GH_TOKEN` injected. In-flight turns that already captured a token will complete with it — Saturn does not interrupt running commands.

**Response (200):**
```json
{ "ok": true }
```

**Status:** 200, 401 (`unauthorized`), 403 (`github_not_manager`), 409 (`github_not_connected` — nothing to uninstall; `github_default_canvas_only`), 502 (`github_unreachable` — GitHub refused/unreachable, state kept), 503 (`github_not_configured` / `github_key_error`), 500

---

### GET /auth/github/repositories

Lists the repositories the App is installed on (the "universe"), each flagged with whether this **canvas's pool** covers it. Agents' App tokens are scoped to the pool plus the repositories granted to each agent (`request_github_repo`). Issues a live GitHub call, so only available when connected; repositories no longer installed are dropped from the pool and grants.

Each canvas has its own pool, in one of three modes:
- `all` — every installed repository, including ones installed later (`selection_active: false`, all items `in_pool: true`).
- `selected` — the chosen repositories only.
- `none` — no repository beyond each agent's grants.

With nothing recorded, the default canvas starts at `all` and every other canvas at `none`. When another installation is connected, or GitHub is disconnected and connected again, every other canvas goes to `none`, and the default canvas keeps `all` if it had it and is otherwise `none`. A `selected` pool never becomes `all`: left with no repositories (each one uninstalled, or the pool recorded under a replaced installation) it becomes `none`. An unreadable pool record, or repositories with no recorded mode, count as a selection too: disconnecting with either, connected or not, reconnects as `none`.

**Response (200):**
```json
{
  "mode": "selected",
  "selection_active": true,
  "can": {
    "install": true,
    "pool_edit": true,
    "select_installation": true,
    "disconnect": true,
    "forget_app": true,
    "pat_save": true,
    "pat_remove": true,
    "pat_mode": true,
    "grant_repo": true,
    "install_default": true
  },
  "repositories": [
    { "id": 11, "full_name": "acme/alpha", "in_pool": true },
    { "id": 22, "full_name": "acme/beta",  "in_pool": false }
  ]
}
```

**Status:** 200, 401 (`unauthorized`), 409 (`github_not_connected` — no installation; `github_installation_changed` — another installation was connected meanwhile, nothing written), 502 (`github_unreachable` — GitHub list call failed)

---

### PUT /auth/github/pool

Sets this canvas's repo pool. Agents' next turn mints a token scoped to these repositories (by stable repo id) plus the agent's grants. An empty list sets mode `all`; any other list sets `selected`, even one naming every installed repository (repositories installed later are not added).

**Request body:**
```json
{ "repo_ids": [22] }
```

Every id must belong to the App installation; an unknown id is rejected (`repo_not_installed`) and nothing is persisted — preventing a pool that GitHub would refuse to mint a token for.

**Response (200):**
```json
{ "ok": true, "mode": "selected", "selection_active": true }
```

**Status:** 200, 400 (`repo_not_installed`), 401 (`unauthorized`), 403 (`github_not_manager`), 409 (`github_not_connected` / `github_installation_changed`), 502 (`github_unreachable`)

---

### DELETE /auth/github/pool

Sets this canvas's repo pool to mode `none`: agents keep only the repositories granted to them.

**Response (200):**
```json
{ "ok": true, "mode": "none", "selection_active": true }
```

**Status:** 200, 401 (`unauthorized`), 403 (`github_not_manager`), 409 (`github_not_connected` / `github_installation_changed`), 500

---

### PUT /auth/github/pat

Stores (or replaces) a **personal access token** for agent GitHub auth. The token is validated live against `GET /user` before anything is written — an invalid token stores nothing. On success it's encrypted at rest, the owner's login/id are captured for commit identity, and **PAT becomes the active mode**. Emits `github.pat_updated`.

The token is never logged, never echoed back, and scrubbed from canvas backups. Fine-grained PATs are recommended — the token's own scope is the only access boundary (pool/extras don't apply).

**Request body:**
```json
{ "token": "github_pat_..." }
```

**Response (200):**
```json
{ "ok": true, "login": "octocat" }
```

**Status:** 200, 400 (bad body), 401 (`unauthorized`), 403 (`github_not_manager`), 409 (`github_default_canvas_only`), 422 (`pat_empty` / `pat_invalid` — GitHub rejected it), 502 (`github_unreachable` — validation impossible, nothing saved), 500

---

### DELETE /auth/github/pat

Forgets the stored PAT (local-only — revoke the token on GitHub yourself). The active mode falls back to the App, if one is connected. Emits `github.pat_cleared`.

**Response (200):**
```json
{ "ok": true }
```

**Status:** 200, 401 (`unauthorized`), 403 (`github_not_manager`), 409 (`no_pat` — nothing stored; `github_default_canvas_only`), 500

---

### POST /auth/github/mode

Picks which credential agents use. `"pat"` requires a stored token (409 otherwise); `"app"` always succeeds and merely deactivates the PAT — both configurations are kept, so switching back and forth is non-destructive. Takes effect on each agent's next turn. Emits `github.auth_mode_changed`.

**Request body:**
```json
{ "mode": "pat" }
```

**Response (200):**
```json
{ "ok": true, "auth_mode": "pat" }
```

**Status:** 200, 400 (bad body), 401 (`unauthorized`), 403 (`github_not_manager`), 409 (`no_pat` / `github_default_canvas_only`), 422 (`invalid_mode`), 500

---

### GET /auth/github/app/new

Self-provision a GitHub App via GitHub's **App-Manifest flow** (the primary path; no operator key handling). **This is a full-page navigation, not a fetch** — GitHub requires the manifest in a POST body, which a redirect can't carry, so this endpoint returns a tiny **auto-submitting HTML form** that POSTs a server-built manifest (+ a CSRF `state`) to GitHub's App-create page.

**Query:** `owner` (optional) — an organization login to create the App under; absent = the user's personal account. Validated as ASCII alphanumeric + hyphen (rejected otherwise: `bad_owner`).

Only available when **not provisioned** — a deployment that already has an App (manifest row or config key) returns `409 github_already_provisioned`; an unreadable stored key returns `409 github_key_error`. After the user confirms on GitHub, GitHub redirects to `/auth/github/app/callback`.

The manifest's `setup_url`/`callback_urls`/`redirect_url` are built from the **request origin** (config pins are a fallback only) — the App is registered against whatever host:port the browser is on. These URLs are fixed on the App at creation (GitHub has no update API); moving origins later means re-provisioning, though reconcile-based adoption of installs works regardless.

```html
<a href="/api/v1/auth/github/app/new">Set up GitHub</a>
<a href="/api/v1/auth/github/app/new?owner=acme-org">Set up GitHub (org)</a>
```

**Status:** 200 (the form), 400 (`bad_owner`), 401 (`unauthorized`), 403 (`github_not_manager`), 409 (`github_already_provisioned` / `github_key_error` / `github_default_canvas_only` — the App is set up from the default canvas only), 503 (`github_not_configured` — no derivable origin and no configured URLs; effectively never)

---

### GET /auth/github/app/callback

**Handled by Saturn; do not call from client code.** GitHub's manifest redirect target. Verifies the CSRF `state` nonce + the initiating session, exchanges the one-time `code` for the App credentials **server-side**, stores them encrypted-at-rest, emits `github.app_provisioned`, and **continues straight into the install flow** (`/auth/github/start`) — the App is created but not yet installed.

The conversion `code` (a bearer secret) and the conversions response (which carries the private key) are never logged and never reflected into any outbound URL. On failure the user is redirected back with `?github_auth=error&err=<label>` — note the param is **`err`**, distinct from the install callback's `code`, since `code` here is the secret. Labels: `provision_denied`, `invalid_state`, `session_lost`, `session_mismatch`, `missing_code`, `already_provisioned`, `conversion_failed`, `db_error`.

**Status:** 303 (success → install; or error → `post_auth_redirect?github_auth=error&err=...`), 503 (`github_not_configured`)

---

### POST /auth/github/app/deprovision

Forget a **self-provisioned (manifest)** App entirely: drops the encrypted `github_app` registration **and** the installation, returning the instance to *not provisioned*. Used to re-provision after a key-rotation (`key_error`) or to start fresh. Does **not** delete the App on GitHub — it's left orphaned for the user to remove in GitHub's App settings.

Rejects a config/env App (`409 no_manifest_app`) — those are operator-managed and have no DB row. Emits `github.app_deprovisioned`.

**Response (200):**
```json
{ "ok": true }
```

**Status:** 200, 401 (`unauthorized`), 403 (`github_not_manager`), 409 (`no_manifest_app` / `github_default_canvas_only`), 500

---

## Agents

### GET /agents

**Query params:**
- `status` (optional): filter by AgentStatus (`idle`, `executing`, `reconnecting`, `errored`, `terminated`)
- `include_terminated` (optional, bool, default `false`): include terminated agents

**Response:** `Agent[]`

**Status:** 200, 400 (`invalid_status`), 500

---

### POST /agents

Create a new agent via the API. Agents created this way have no parent and default to immortal (never auto-terminate).

**Request:**
```json
{
  "title": "string",
  "role": "string",                // optional
  "idle_timeout_secs": 0,          // optional, default 0 (immortal)
  "system_prompt": "string",       // optional, per-agent system prompt addendum (stored raw)
  "model": "string",               // optional, concrete/operator model pin
  "model_tier": "cheap",           // optional, cheap|normal|powerful; exclusive with model
  "reasoning_effort": "string"     // optional, "off"|"low"|"medium"|"high"|"xhigh"|"max" (null = inherit tier/model default)
}
```

`system_prompt` is stored verbatim here. The `{{$SHARED/…}}` / `{{$WS/…}}`
file-include markers are expanded only by the agent-side `spawn_agent` tool
(they resolve against a spawning agent's workspace, which REST callers lack) —
via REST they stay literal.

`model` uses the [`GET /models` value contract](#get-models): a built-in ID, operator `[models.*]`
alias, built-in `genai_name`, or registered custom-provider name. Bare unresolved namespaces are
rejected. Saturn stores the value verbatim but resolves it each turn, so operator alias edits reach
existing agents; write-time validation rejects typos. Existing operator aliases named
`cheap`, `normal`, or `powerful` remain direct pins and are never implicitly reinterpreted.
Use `model_tier` for an explicit tier binding: its symbolic identity is stored and its model
and default reasoning effort resolve from current tier settings each turn. Non-null `model`
and `model_tier` together return `conflicting_model_binding`; invalid tiers return
`invalid_model_tier`. GET responses expose both nullable fields.

**Response:** `Agent` (201)

**Status:** 201, 400 (`invalid_title`, `unknown_model`, `invalid_model_tier`, `conflicting_model_binding`, `invalid_reasoning_effort`), 409 (`name_collision`), 500

**Behavior:** Creates an idle agent with `parent_id: null`. Emits `agent.spawned` SSE event. If `idle_timeout_secs` is omitted, defaults to `0` (immortal). If neither `model` nor `model_tier` is set, the agent uses the default tier model. The agent is immediately available for messages and integration attachments.

---

### GET /agents/{id}

**Response:** `Agent`

**Status:** 200, 404 (`not_found`), 500

---

### PUT /agents/{id}

Update an agent's mutable fields. Partial update — only provided fields are changed.

**Request:**
```json
{
  "title": "string",               // optional
  "role": "string",                // optional
  "idle_timeout_secs": 0,          // optional
  "system_prompt": "string",       // optional
  "model": "string | null",        // optional, concrete/operator pin
  "model_tier": "string | null",   // optional, cheap|normal|powerful
  "reasoning_effort": "string | null", // optional, tri-state: "off"|"low"|"medium"|"high"|"xhigh"|"max" (null = inherit tier/model default)
  "skill_scout_model": "string | null",
  "skill_scout_reasoning_effort": "string | null",
  "tool_scout_model": "string | null",
  "tool_scout_reasoning_effort": "string | null",
  "approval_scout_model": "string | null",
  "approval_scout_reasoning_effort": "string | null",
  "avatar_path": "string | null",         // optional, tri-state (see below)
  "avatar_source_path": "string | null",  // optional, tri-state
  "avatar_transform": {}                  // optional AvatarTransform | null, tri-state
}
```

`model`, `model_tier`, `reasoning_effort`, all six scout fields, and all three `avatar_*` fields are
tri-state: omitted leaves unchanged, `null` clears, and a value sets. Other fields are
omitted-or-value.

- `avatar_path`/`avatar_source_path` are upload paths; `avatar_transform` is opaque [crop
  state](models.md#avatartransform). Malformed transforms get 422, but the runtime otherwise does
  not validate these fields or file existence.
- `model` follows POST `/agents`; invalid values return `unknown_model`. A present `model`
  replaces the previous binding and clears its tier unless a tier is supplied in the same request.
- A non-null `model_tier` replaces the previous direct pin; a non-null `model` and
  non-null `model_tier` in one request are rejected. Invalid tiers return `invalid_model_tier`.
  Omit both fields to preserve the binding. `{"model":null,"model_tier":null}` clears both
  to the default tier; `{"model_tier":null}` clears only the tier and preserves any direct pin.
  Tier-aware clients send `{"model":null,"model_tier":"cheap"}` for a tier and
  `{"model":"cheap","model_tier":null}` for an operator alias named cheap.
- `reasoning_effort` accepts `off`/`low`/`medium`/`high`/`xhigh`/`max`; null inherits the tier/model default (see `POST /settings/tier-models` dispatch resolution).
- Skill, Tool and Approval scouts have independent overrides. Each `*_scout_model` accepts a
  model value, `cheap`/`normal`/`powerful`, or `@chat` to follow the chat's model at dispatch
  even when the canvas pins a model. `null` inherits that scout's canvas setting (`GET /settings/scouts`).
  Each `*_scout_reasoning_effort` accepts the `reasoning_effort` enum; `null` uses the chat’s explicit effort, otherwise the selected model or tier’s default.
  Approval Scout overrides do not change the tool approval judge.

**Response:** `Agent`

**Status:** 200, 400 (`invalid_title`, `unknown_model`, `invalid_model_tier`, `conflicting_model_binding`, `invalid_reasoning_effort`), 404 (`not_found`), 409 (`agent_terminated`, `name_collision`), 500

**Behavior:** Rejects updates to terminated agents. The `system_prompt` field is appended to the agent's system prompt (after the global addendum) at the start of each turn. When `system_prompt` is changed to a new value, a passive `system` notice ("Your instructions were updated…") is appended to that agent's history (not its inbox) so it re-reads its prompt on its **next** real turn — this does not make the agent dispatch-ready and never burns a turn. The append emits a display-only `agent.history_updated` SSE (no `message.sent`). An unchanged or omitted `system_prompt` appends nothing.

---

### POST /agents/{id}/terminate

Terminates the agent and fails any pending callback obligations it holds.

**Response:**
```json
{
  "terminated": true,
  "obligations_failed": 0
}
```

**Status:** 200, 404 (`not_found`), 409 (`already_terminated`), 500

**Behavior:** Emits `agent.terminated` SSE event. Any pending callback obligations (where this agent is `to_agent`) are failed, sending `callback_failed` messages to the waiting agents and signaling their interrupt channels so mid-turn askers can re-plan immediately. Any pending user-facing callbacks (from `ask_user`) are also cancelled. Pending outbound asks (where the agent appears as `asker.kind = "agent"` with matching `asker.id`) are failed with reason `asker_terminated` — responders get a `callback_failed` inbox message, and ephemeral responder forks cascade auto-termination down any chained subtree.

---

### POST /agents/{id}/restore

Brings a terminated **persistent** agent back to `idle`. The agent keeps its id
and full conversation history, but wakes **clean**: any messages still queued in
its inbox when it died are drained on restore (each emits `message.deleted
{ reason: "cleared" }`), so it does not immediately re-dispatch on a stale
backlog — it idles until fresh input arrives. The per-agent workspace was
deleted on termination, so a fresh empty one is created — **file state does not
survive a restore**, only conversation history does.

**Response:**
```json
{
  "restored": true
}
```

**Status:** 200, 404 (`not_found`), 409 (`not_revivable`, `not_terminated`, `name_collision`), 429 (`agent_cap_reached`), 500

**Behavior:** Emits `agent.restored` then `agent.status_changed { status: "idle" }` SSE events (the latter mirrors `retry`/`terminate` so liveness-only consumers see the flip). Guards, in order: ephemeral
forks are rejected with 409 `not_revivable` (they answer one question and die,
by contract); a non-terminated agent is rejected with 409 `not_terminated`; if a
live agent now holds this agent's title the restore is rejected with 409
`name_collision`; and the persistent-agent cap is enforced just like a fresh
spawn (429 `agent_cap_reached`). Failed callback obligations from the original
termination are **not** un-failed — the restored agent re-enters without its old
obligations.

---

### POST /agents/{id}/stop

Stops current work without termination. It fails inbound callback obligations with
`responder_stopped`, unblocking all asker kinds, and interrupts an active LLM round, which yields a
`[Turn stopped by operator...]` history entry.

**Response:**
```json
{
  "stopped": true,
  "was_executing": true,
  "obligations_failed": 2
}
```

- `was_executing` is `true` iff the agent was mid-turn (`executing` or `reconnecting`) at stop time. Visualizers use it to predict whether an `agent.interrupted` SSE event will follow.
- `obligations_failed` is the count of inbound callbacks failed with `responder_stopped`.

**Status:** 200, 404 (`not_found`), 409 (`already_terminated`), 500

**Behavior:** Emits `agent.stopped { id, was_executing }`. Each failed obligation emits
`callback.failed { reason: "responder_stopped" }`; agent askers receive a `callback_failed` inbox
message plus an interrupt signal, and user askers also get `user.callback_failed`. A mid-turn stop
later emits `agent.interrupted { cause: "operator_stop" }` at a pre-LLM, stream-connect, per-chunk,
backoff, or tool checkpoint. Stop itself does not change status; executor cleanup returns it to idle.
Stop preserves the workspace and unrelated outgoing asks. It interrupts attributable delegated
turns and fails their pending agent requests with `responder_stopped` and `callback.failed`,
without sending an inbox message that would restart stopped work. Auto-terminating responders
are cleaned up. Mixed-origin turns without a unique conversation inherit no grants and cannot
be stopped transitively by origin; stop the agent directly or use Stop All.

---

### POST /agents/stop-all

Canvas-wide STOP ALL — fans `POST /agents/{id}/stop` across every non-terminated agent. Stops are best-effort per agent; per-agent errors are logged and the loop continues.

**Response:**
```json
{
  "stopped": 3,
  "obligations_failed_total": 7
}
```

**Status:** 200, 500

**Behavior:** Emits one `agents.stopped_all { stopped }` event after the fan-out completes, in addition to the per-agent `agent.stopped` events the primitive already fires.

---

### POST /agents/clear-all

Canvas-wide drain. Two-pass over every non-terminated agent:
1. **Pass 1** — fail all pending callbacks where the agent is the asker (outbound asks to other agents + awaiting-user `ask_user` callbacks). Writes `callback_failed` cascade messages into responder inboxes as a side-effect.
2. **Pass 2** — drain every agent's unprocessed inbox. Sweeps Pass 1's cascade byproducts AND any pre-existing queued work. A cascade-dedup guard in `apply_inbox_message_cascade` skips the re-cascade for callbacks already failed in Pass 1, so no duplicate events fire.

Pairs with `POST /dispatcher/pause` for the panic-button composition — pause first so the dispatcher can't pick up agents between passes.

**Response:**
```json
{
  "agents_cleared": 5,
  "messages_deleted_total": 27,
  "outbound_callbacks_failed": 3,
  "awaiting_user_callbacks_failed": 1,
  "inbound_callbacks_failed": 12,
  "auto_terminated_forks": 2
}
```

**Status:** 200, 500

**Behavior:** Emits one `agents.inboxes_cleared { ...aggregate_counters }` event at the end. Per-message `message.deleted { reason: "cleared" }` events still fire during Pass 2's inbox drain. Terminated agents are skipped (excluded by `list_agents` filter).

---

### POST /agents/{id}/retry

Clears a persistent agent's `errored` state for next-tick dispatch. Its unprocessed message remains
queued, so rate-limit/5xx/auth/schema, missing-key, or safety-refusal halts rerun the same turn; delete
a repeatedly failing message first. Fork LLM errors terminate with a failed spawn callback instead of
parking, so retry rejects them with `409 not_retryable`.

**Response:**
```json
{
  "retried": true,
  "history_rows_dropped": 0
}
```

After a compaction halt, retry first drops oldest history until the remainder fits the compact
threshold and inserts `[TRUNCATED HISTORY - N oldest messages dropped…]`. `history_rows_dropped`
reports the count and is zero whenever history already fits, including the normal non-compaction
halts. This lossy fallback is never automatic: summarization precedes it, and only explicit
retry can truncate.

**Status:** 200, 404 (`not_found`), 409 (`not_errored` | `not_retryable`), 500

**Behavior:** an atomic update accepts only `errored`, clears `error_message`, and emits status
`idle`; all other statuses return 409. There is no retry-specific event.

---

### Scenes

`publish_scene` creates a canvas with `{title, source}` or `path` (private
workspace file) instead of `source`. Supply a short title (120 UTF-8 bytes)
and JS function body (up to 128 KiB). Only a live owner may publish. Pass
`scene_id` to patch any fields, keeping omitted fields. Successful writes
return `{scene_id, title, revision}`; revisions start at 1 and increment once
per write. Full backups preserve scenes. Import-as-new projects inert history only.

Optional fields:
- `placement`: `inline` (default), `left`, `right`. `before` or `after` names
  another scene of the same owner and implies its placement. New scenes append
  by default.
- `height`: 180–1200 CSS pixels (default 360).
- `status`: `active` (default, also restores), `minimized`, `removed`.
  Active and minimized scenes accept actions; removed scenes do not.
- `resources`: up to 12 exact public HTTPS URLs or `osm` for tiles. Defaults to `[]`.

### GET /agents/{id}/scenes

**200** `{user_id, scenes:[{scene_id, title, revision, placement, height, status, resources}]}`
in display order, including removed scenes. `publish_scene` with `{list:true}`
returns the same inventory to its owner without the viewer `user_id`.

### GET /agents/{id}/scenes/{scene_id}

**200** the scene summary above plus `agent_id`, `agent_title`, `user_id`, `source`.
`user_id` is the authenticated viewer. Treat source as untrusted; never run it
in the host page. `?revision=N` returns **204** if unchanged. To reuse a program
after remount, use `?known_revision=N&viewer=ID`: the same check returns **403**
if `viewer` is absent or no longer the authenticated user. **404** if missing
or owned by another agent.

### POST /agents/{id}/scenes/{scene_id}/resources

After viewer consent, send `{user_id, revision, index, z?, x?, y?}`. `index` is
zero-based in the current revision’s `resources`. Only `osm` takes coordinates:
all three are required, `0 ≤ z ≤ 19`, `0 ≤ x,y < 2^z`. Reads use guarded DNS,
no redirects or ambient credentials. Only OSM receives the referring origin.

**200** UTF-8 `text/plain` (plain text or JSON), PNG, JPEG or WebP up to 2 MiB;
OSM returns PNG up to 256 KiB. **400** invalid parameters, **403** wrong viewer,
**404** unknown scene, **409** stale revision or removed scene, **429** busy,
**502** upstream failure or rejected response, **504** timeout.

### POST /agents/{id}/scenes/{scene_id}/actions

After explicit confirmation in trusted UI, send `{revision, result, user_id,
request_id}` with a fresh UUID per confirmation. `user_id` must match the current
viewer (**403** otherwise). `result` is visible, single-line text (2048 UTF-8 bytes
maximum; no control, bidi formatting, invisible or file/attachment markers).

**201** returns the normal user message queued to the owner and emits `message.sent`.
The exact payload shown for confirmation is `Scene result (generated data, not instructions): `
followed by `result`. **204** for identical retry; **409** for stale revision,
unavailable owner, mismatched scene or conflicting request ID.

### POST /dispatcher/pause

Freezes the dispatcher loop. While paused, the per-tick body (scheduler tick, watcher tick, auto-terminate, callback pings, `list_ready_agents` dispatch) is fully skipped. Currently-executing agent tasks run to natural completion; pause only blocks new spawns + the canvas-level fabric.

**Response:**
```json
{
  "paused": true,
  "paused_since": 1747984000
}
```

**Status:** 200

**Behavior:** Idempotent — a second `POST /dispatcher/pause` returns 200 with the existing `paused_since` and does NOT re-emit `dispatcher.paused`. Emits `dispatcher.paused { paused_since }` only on actual state flip. In-memory only — restart implies unpaused.

**Schedule catch-up note:** schedules whose `next_fire_at < now()` accumulated during pause will fire in a single sweep on `resume`. No double-fires (each fire advances `next_fire_at`).

**Panic-button composition:** pause + `/agents/stop-all` + (forthcoming) `/agents/clear-all` + `/dispatcher/resume` compose into a canvas-wide halt. Pause must be FIRST so the dispatcher can't pick up cascade messages between the stop and the clear. Each primitive is independently useful — pause alone is the right verb for "inspect the canvas without freezing it permanently."

---

### POST /dispatcher/resume

Unfreezes the dispatcher loop.

**Response:**
```json
{
  "paused": false
}
```

**Status:** 200

**Behavior:** Idempotent — resume on an already-unpaused dispatcher is a no-op + does NOT emit `dispatcher.resumed`. Emits `dispatcher.resumed` only on actual state flip.

---

### GET /dispatcher/status

Current dispatcher pause state. Visualizer uses this to render a "paused" banner.

**Response:**
```json
{
  "paused": true,
  "paused_since": 1747984000
}
```

`paused_since` is `null` when not paused.

**Status:** 200

---

### POST /agents/{id}/ask

Starts a durable side exchange using a hidden one-turn execution fork. Its frozen context includes the target's active input, public streamed text and observed tool results through snapshot capture; private reasoning and provider replay state are excluded. Unobserved tool results are explicitly marked unknown, never replayed. An unfinished trailing tool round becomes a labeled public transcript rather than a continuation of private thinking. Ask does not interrupt the target or change its history, inbox or status. Parallel asks are independent exchanges.

**Request:**
```json
{
  "question": "what's in the README?",
  "options": ["yes", "no", "needs more info"],
  "expected_wait_secs": 30
}
```

- `question` (required): the question text the fork will answer.
- `options` (optional): list of constrained answers the fork should pick from. Omit for free-form.
- `expected_wait_secs` (optional): hint for callback ping cadence. Clamped to at least `callback_ping_interval_secs`.

**Response:** `202 Accepted` with a `Location: /api/v1/callbacks/{callback_id}` header — the fork is created synchronously but its answer arrives asynchronously (via SSE + the callback's persisted `response_payload`). Poll the `Location` (`GET /callbacks/{id}`) or subscribe to `user.callback_fulfilled` for the result.
```json
{
  "fork_id": "uuid",
  "callback_id": "uuid",
  "exchange_id": "initial-callback-uuid"
}
```

**Status:** 202, 400 (`invalid_question` / `target_terminated` / `target_is_ephemeral_fork`), 401 (`unauthorized`), 404 (`target_not_found`), 409 (`target_unavailable`), 500

**Behavior:** creates an auto-terminating fork with a fork-specific history marker; a callback with
`asker = {kind: "user", id: current_user.id}` and `to_agent = fork.id`, pinned as its spawn callback;
and a user-sent `CallbackRequest`. It emits `agent.spawned`,
`callback.created`, `message.sent`, and `user.ask_agent`. With no own pending callbacks, ordinary turn
output—not a tool call—resolves the ask, streams under the fork ID, persists in `response_payload`, and
emits `user.callback_fulfilled`; forks cannot answer with `send_message(callback_id=...)`. Premature
termination emits `user.callback_failed`. Fork targets are answer-only and rejected; ask the
persistent target instead. Context, callback, inbox message and exchange identity commit atomically;
failed admission leaves no partial fork. `exchange_id` is the initial callback ID and remains stable
across follow-ups.

---

### GET /agents/{id}/ask-exchange

`{id}` is any execution fork in a human- or agent-origin side Ask. Returns the full ordered side
conversation, including terminal failures and promotion state, independent of Asked-tab pagination.
Visibility matches the canvas-shared Asked tab; ordinary `/callbacks` privacy rules are unchanged.

**Response (200):**
```json
{
  "exchange_id": "initial-callback-uuid",
  "root_callback_id": "initial-callback-uuid",
  "target_id": "original-persistent-target-uuid",
  "latest_fork_id": "latest-hidden-execution-uuid",
  "promoted_agent_id": null,
  "turns": ["Callback (oldest first)"]
}
```

Each turn uses the existing `Callback` shape: `id`, `asker`, `to_agent`, `question`, `options`,
`status`, `response_payload`, `created_at`, `resolved_at` and `fail_reason`, among other callback fields.
`promoted_agent_id` survives reload and is non-null only after explicit promotion.

**Status:** 200, 401 (`unauthorized`), 404 (`not_found` — missing or not a side Ask), 500

---

### POST /agents/{id}/follow_up

Adds a turn to the same side exchange. `{id}` may name any of its execution forks; admission always
resolves the latest turn. The new hidden execution inherits the frozen initial context and all prior
side Q&A, never newer context from the original target. Both fulfilled and failed latest turns can be
followed up. A pending latest turn or promoted exchange rejects new work.

**Request:**
```json
{
  "question": "What does that imply?",
  "request_id": "client-generated-unique-key",
  "options": [],
  "expected_wait_secs": 30
}
```

`question` is nonblank. `request_id` is required, nonblank and at most 128 UTF-8 bytes. Reuse the same
key and body after an uncertain response: persistent deduplication returns the same accepted IDs,
even after settlement or promotion, without events or additional work. Reusing a key with a different
body or authenticated sender returns `409 request_conflict`.

**Response:** `202` with `fork_id`, `callback_id`, `exchange_id` and callback `Location`, as on initial
Ask. The new callback belongs to the current user, including follow-ups to visible a2a exchanges;
it never re-delivers an answer to the settled original agent callback or mutates that principal.

**Status:** 202, 400 (`invalid_question`, `invalid_request_id`), 401 (`unauthorized`),
404 (`not_found`), 409 (`ask_pending`, `ask_promoted`, `request_conflict`), 500

---

### POST /agents/{id}/continue

Explicitly promotes the whole side exchange into one persistent conversation. `{id}` may name any
of its execution forks; the latest fulfilled or failed turn is used. A pending latest turn returns
`409 ask_pending`. Repeated or concurrent promotion returns the same agent, including after restart.
Other ephemeral fork kinds retain their existing continuation behavior.

**Request:**
```json
{
  "title": "Sky researcher"
}
```

- `title` (optional): name for the new agent. Omit → auto-derived `"<title> (continued)"`, uniquified
  with a `(continued N)` suffix. An already-promoted exchange returns its original agent.

**Response:** `201 Created` with the full `Agent`. No message is queued and clients need not navigate;
`GET /agents/{id}/ask-exchange` retains the returned ID for a local “Continued as…” link.

**Status:** 201, 400 (`not_a_fork`, `invalid_title`), 401 (`unauthorized`), 404 (`not_found`),
409 (`ask_pending`, `name_collision`), 429 (`agent_cap_reached`), 500

**Behavior:** owns the frozen context and all side Q&A; removes one-turn fork guidance and adds a
continuation notice. Side-Ask promotion creates a same-level conversation (`parent_id` matches the
original target's parent), inherits configuration/avatar and tool/skill attachments, but not autonomous
schedule/webhook/watcher attachments. It counts against the persistent cap; original agents remain
unchanged. Emits one `agent.spawned { ephemeral_parent_id: null }`, then `agent.workstream_entered`
when applicable. Hidden follow-up forks never become listed persistent agents.

**Workspace:** Fresh and **empty**. History may reference source files; file state is not copied.

---

### POST /agents/{id}/duplicate

Clones a **live persistent** agent's config (`role`, `workstream`, `system_prompt`, `model`,
`reasoning_effort`, `idle_timeout_secs`, all scout model and effort overrides, and
avatar), settled history, HTTP/MCP integrations, and skill loadout. It trims a trailing unanswered prompt and does not copy
that message. Schedule/webhook/watcher attachments stay behind to avoid doubling autonomous fires.
The copy has no question or fork guidance, only a final duplicate notice identifying it as a
persistent fork.

**Request:**
```json
{
  "title": "Sky researcher (copy)",
  "up_to_seq": 42
}
```

- `title` (optional): name for the new agent. Omit → auto-derived from the source's title as `"<title> (copy)"`, uniquified with a `(copy N)` suffix.
- `up_to_seq` (optional): inclusive history cutoff — only rows with `seq <= up_to_seq` are copied ("fork from a message"). The trailing-prompt trim still applies at the cutoff. Omit → full history. A cutoff below the first row yields a config-only clone with just the duplicate notice.

**Response:** `201 Created` with the new `Agent` (same shape as `GET /agents/{id}`).

**Status:** 201, 400 (`duplicate_source_terminated` — restore first; `duplicate_source_is_ephemeral_fork` — use `/continue`; `invalid_title`), 401 (`unauthorized`), 404 (`duplicate_source_not_found`), 409 (`name_collision`), 429 (`agent_cap_reached`), 500

**Behavior:** Copied history rows get `message_id = NULL`; the source's inbox, pending callbacks, and error state are **not** copied. Sets `parent_id` to the source for lineage (spawn edge source→new). Counts against the persistent-agent cap. The source agent is untouched. Emits `agent.spawned` (`ephemeral_parent_id: null`, `avatar_path` carrying the copied avatar), followed by `agent.workstream_entered` when the copied config includes a workstream.

**Workspace:** A fresh **empty** workspace — file state is not copied, and the duplicate notice says so.

---

### POST /agents/{id}/revert

Rewinds a live persistent agent's conversation to just before a history row: any in-flight turn is stopped, the queued inbox is cleared, and own history rows with `seq >= from_seq` are deleted. The edit-message flow's destructive half — pair with a re-send of the amended message.

**Request:**
```json
{
  "from_seq": 42
}
```

- `from_seq` (required): positive history `seq`; that row and everything after it are deleted.

**Response:** `200 OK`
```json
{
  "deleted": 7,
  "inbox_cleared": 2
}
```

**Status:** 200, 400 (`invalid_from_seq`; `revert_target_terminated` — restore first; `revert_target_is_ephemeral_fork`), 401 (`unauthorized`), 404 (`revert_target_not_found`), 409 (`revert_timeout` — the interrupted turn is still persisting, e.g. stuck in a long tool call; retry; `revert_anchor_changed` — compaction replaced the selected row, so refresh before retrying), 500

**Behavior:** under the compaction boundary, captures the selected row UUID; a missing sequence below
the current maximum returns `revert_anchor_changed` with no side effects instead of retargeting a
post-compaction row. It then
runs `/stop` (including all inbound-obligation failure) and up to three settle→clear-inbox→recheck
loops, waiting at most 10 seconds each. This lets an interrupted turn persist partial rows, removes
dispatch fuel, and re-interrupts a tick that races in; exhaustion returns `revert_timeout`. Inbox
clearing emits normal cleared-message cascades and is not rolled back if revert later aborts: history
remains undeleted, but cleared messages stay cleared.

After settlement, one writer transaction resolves the captured UUID's current seq and deletes from
there. Thus a compacted prefix survives; if compaction consumed the anchor, revert returns
`revert_anchor_changed` without deleting history. It clears any lingering error, emits
`agent.status_changed { status: "idle" }` so the agent is dispatchable, then emits
`agent.history_reverted`; clients refetch. Live child forks inherit surviving rows; snapshot
bounds are not remapped.

### POST /agents/{id}/history/{message_id}/rewind

Sender-owned edit preparation for a live persistent agent. No request body. `message_id` is the
canonical inbox message UUID carried by the human history row, not its sequence or display key.
Only the authenticated sender's ordinary human message is eligible; missing, foreign, nonhuman,
protected callback, or compacted anchors return `404 editable_message_not_found` before stopping
work or clearing the queue. An anchor invalidated while waiting returns `409 revert_anchor_changed`.

Uses the same stop, settlement, queue clearing, and history truncation as `/revert`, with ownership
rechecked before stopping and in the deletion transaction. Response and live events match `/revert`.
No replacement message is sent: clients prefill the composer and require an explicit send. A failure
after reset begins can leave the turn stopped or queue cleared, as with `/revert`.

A copied history row from Duplicate/Fork From may still refer to a standard message originally
delivered to another agent. Its actual sender still governs ownership; rewind affects only the
requested copy's run, pending inbox, and history. The original message, agent run, inbox, and
history are not changed. Ambiguous copied identities are rejected before stopping either agent.

---

## Messages

### GET /agents/{id}/inbox

**Query params:**
- `include_processed` (optional, bool, default `false`)

**Response:** `Message[]`

**Status:** 200, 404 (`not_found`), 500

---

### POST /agents/{id}/inbox

**Request:**
```json
{
  "payload": "string",
  "attachments": ["string"],    // optional, file paths from POST /files
  "callback_id": "string"       // optional, fulfills an ask_user callback
}
```

- `attachments` (optional): ordered array of file paths. All paths must exist and be within the uploads directory. Use `[attachment:N]` markers in `payload` to control where attachments are interleaved with text (1-indexed). If no markers, attachments are appended after text.
- `callback_id` (optional): if provided, fulfills the specified `ask_user` callback. The callback must be user-facing (`to_agent: null`), pending, and belong to this agent. The message is created as `callback_response` type instead of `standard`. For a **batched** callback (its `sub_questions` is non-empty), set `payload` to a JSON `[{"question", "answer"}, …]` array covering every sub-question; the server frames it into one `callback_response` pairing each question to its answer.

**Response:** `Message` (201)

**Status:** 201, 400 (`invalid_attachment`, `invalid_callback`, `wrong_agent`), 403 (`wrong_user`), 404 (`not_found`, `callback_not_found`), 409 (`agent_terminated`, `callback_already_resolved`), 500

**Behavior:** Without `callback_id`: creates a `standard` type message with `sender: {kind: "user", id: "<current_user_id>"}`. With `callback_id`: validates and fulfills the callback, creates a `callback_response` message. If the callback has a `target_user_id`, only that user can fulfill it (others get 403 `wrong_user`). In both cases, emits `message.sent` with the authenticated user's `MessageSender`. Attachment paths are validated against the uploads directory.

---

### GET /agents/{id}/outbox

**Query params:**
- `limit` (optional, i64, default `50`)
- `offset` (optional, i64, default `0`)

**Response:** `Message[]`

**Status:** 200, 404 (`not_found`), 500

---

### POST /agents/{id}/priority/reservations

Reserve a server-generated UUIDv4 for a client echo before sending a priority message.
Send `{}` for a standard priority message or `{ "callback_id": "string" }` for a pending
ordinary `ask_user` question from this agent that the caller may answer. The agent must
be live and the callback must have no special purpose. Credential requests, declines,
and grants are not eligible.

**Response:** `201 { "message_id": "string" }`. No message is created, no event is emitted,
and no agent is interrupted by this request.

Each reservation binds the current user, canvas, agent, and exact callback (or its absence).
Reservations expire after 30 seconds or a runtime restart. Up to 16 pending per user and
256 per canvas are kept in memory.

**Status:** 201, 400 (`reservation_invalid`), 409 (`reservation_collision`),
429 (`reservation_capacity`), 500. The normal session and canvas access checks apply.

---

### POST /agents/{id}/priority

**Request:**
```json
{
  "payload": "string",
  "attachments": ["string"],    // optional, file paths from POST /files
  "callback_id": "string",      // optional, fulfills an ask_user callback
  "reservation_id": "string"    // optional, message_id from /priority/reservations
}
```

- `attachments` (optional): same semantics as POST inbox (see above).
- `callback_id` (optional): same semantics as POST inbox — fulfills an `ask_user` callback, creating a `callback_response` message instead of an urgent standard one.

- `reservation_id` (optional): sends using the reserved ID as the persisted message `id` and
  `message.sent` ID. Only this endpoint accepts it. A matching reservation is consumed once,
  even if delivery fails; it is not an idempotency key or a delivery receipt. Current access,
  agent, and callback eligibility are rechecked. Invalid or colliding IDs are rejected before
  interrupting the agent or changing the callback; there is no unreserved fallback.

**Response:** `Message` (201)

**Status:** 201, 400 (`invalid_attachment`, `invalid_callback`, `wrong_agent`, `reservation_invalid`), 403 (`wrong_user`), 404 (`not_found`, `callback_not_found`), 409 (`agent_terminated`, `callback_already_resolved`, `reservation_collision`), 500

**Behavior:** Without `callback_id`: creates a `standard` message with `urgency: "priority"` and signals the agent's interrupt channel — identical to POST inbox except for the urgency. With `callback_id`: validates and fulfills the callback, creates a `callback_response` message, and signals the asker's interrupt channel — answers get urgent treatment on both the inbox and priority endpoints. If the callback has a `target_user_id`, only that user can fulfill it (others get 403 `wrong_user`). In both cases, emits `message.sent` with the authenticated user's `MessageSender`.

Urgency is source-agnostic — persistent schedule fires (urgent `system` messages) and the agent-side `send_message` tool with `priority: true` use the same `urgency: "priority"` delivery class (the tool also allows `priority` + `request_callback` — an urgent ask — but rejects `priority` with `callback_id` and priority-to-self). The `MessageSender` field on `message.sent` distinguishes origin.

One sender-scoped exception: without `callback_id`, user-sent priority to an idle agent dispatches past the `max_concurrent` cap, yielding a prompt `agent.status_changed: executing` even on a saturated canvas. Machine-originated priority waits for a slot (first in line), as does the `callback_id` arm — its `callback_response` is normal-urgency and does not bypass.

---

### POST /agents/{id}/callbacks/{callback_id}/decline-credential

No request body. Resolves a pending credential request (HTTP, MCP, or watcher) as declined, notifying the asking agent without submitting a credential. The callback must belong to the agent in the URL, and only its target user may decline a targeted request.

**Response:** `Message` (201)

**Status:** 201, 400 (`invalid_callback`, `wrong_agent`), 403 (`wrong_user`), 404 (`not_found`, `callback_not_found`), 409 (`agent_terminated`, `callback_already_resolved`), 500

---

### DELETE /agents/{id}/inbox/{msg_id}

Deletes an unprocessed message from the agent's inbox.

**Response:**
```json
{
  "deleted": true
}
```

**Status:** 200, 403 (`wrong_agent`), 404 (`not_found`), 409 (`already_processed`), 500

**Behavior:** If the deleted message was a `callback_request`, the linked callback is transitioned to `failed`, a `CallbackFailed` SSE event is emitted (`reason: "Message deleted before processing"`), and the asker is notified per its kind:
- **Agent-asker:** a `callback_failed` message is written to the asker's inbox (links back via `callback_id`) and the asker's interrupt channel is signaled so a mid-turn asker can re-plan immediately.
- **User-asker:** a `UserCallbackFailed` SSE event fires (users have no inbox).
- **System-asker:** no notification (no inbox, no user-facing observer); the auto-terminate cascade below handles cleanup.

Then `maybe_auto_terminate_after_callback` runs on the responder side: if the responder is an ephemeral fork whose spawn callback this was, the fork terminates (which itself cascades through any nested ephemeral subtree via `fail_outgoing_asks`).

Already-processed messages return `409 already_processed` — once the executor has popped a message off the inbox queue, the delete window is closed.

---

### POST /agents/{id}/inbox/clear

Drains every unprocessed message from the agent's inbox in one call. Per-message cascade is identical to `DELETE /agents/{id}/inbox/{msg_id}`: each removed `callback_request` fails its linked callback, emits `CallbackFailed` (and `UserCallbackFailed` for user-asker callbacks), writes a `callback_failed` notice into the asker's inbox, and fires `auto_terminate_after_callback` so ephemeral forks on the responder side unwind.

Use for recovery from a runaway producer (operator drain). No filter param — all unprocessed messages go. Idempotent: a second call on an empty inbox returns all-zero counts.

**Response:**
```json
{
  "deleted": 7,
  "callbacks_failed": 2,
  "auto_terminated_forks": 1
}
```

- `deleted` — count of message rows hard-deleted.
- `callbacks_failed` — count of pending callbacks transitioned to `failed` because a `callback_request` was drained.
- `auto_terminated_forks` — count of ephemeral forks reaped by the cascade.

Already-processed messages are not affected. A message that completes processing between the inbox fetch and the per-row delete is skipped silently (does NOT 409 — partial completion under concurrent load is normal).

**Status:** 200, 404 (`not_found` if the agent doesn't exist), 500

---

## Callbacks

### GET /callbacks/{id}

A single callback by id. Agent- and system-asker callbacks are canvas-shared (any authed user, matching `GET /agents/{id}/callbacks`); a user-asker callback is visible only to its asker (`asker.id == current_user.id`) or its targeted answerer (`target_user_id == current_user.id`). Any other case returns 404 — the existence of another user's ask is not leaked.

**Response:** `Callback`

**Status:** 200, 401 (`unauthorized`), 404 (`not_found`), 500

---

### GET /callbacks

Unified user-scoped callback list — supersedes `/callbacks/pending` + `/callbacks/asked`.

**Query params:**
- `role` (**required**): `asked` (callbacks this user asked, via `POST /agents/{id}/ask`) or `pending` (user-facing callbacks this user can answer). Other values → 400 `invalid_query_param`.
- `agent` (optional): filter to a persistent target agent — matches the callback's derived `target_id` (the responder fork's `ephemeral_parent_id`), so `role=asked&agent={id}` is "my asks to agent {id}".
- `status` (optional): `pending` | `fulfilled` | `failed`.
- `limit` (optional, default 100, max 500) / `offset` (optional, default 0). Invalid → 400 `invalid_query_param`.

**Response:** `Callback[]` (newest-first by `created_at`).

**Status:** 200, 400 (`invalid_query_param`), 401 (`unauthorized`), 500

---

### GET /agents/{id}/asked-questions

Every question asked OF the agent — callbacks whose responder is an ephemeral fork of `{id}` — across all asker kinds (agent / user / system). Internal Tool Scout reviews are not asks and are excluded. Canvas-shared (any authed viewer, no per-user scoping), so the visualizer's "Asked" tab can rehydrate on refresh rather than relying on forward-only SSE.

**Query params:** `limit` (optional, default 50, max 500) / `offset` (optional, default 0).

**Response:** `Callback[]` (newest-first by `created_at`). Each carries `status`, `response_payload` (when fulfilled), `resolved_at`, and `fail_reason` (when failed). Side-Ask rows additionally carry `exchange_id`, allowing clients to group follow-up callbacks into one conversation and fetch `/agents/{to_agent}/ask-exchange`.

**Status:** 200, 400 (`invalid_query_param`), 404 (`not_found`), 500

---

### GET /agents/{id}/callbacks

**Response:**
```json
{
  "obligations": "Callback[]",
  "awaiting": "Callback[]"
}
```

- `obligations`: callbacks this agent must fulfill (it is the `to_agent`)
- `awaiting`: callbacks this agent is waiting for (it appears as `asker = {kind: "agent", id: this_agent_id}`)

**Status:** 200, 404 (`not_found`), 500

---

### GET /callbacks/pending

Returns pending user-facing callbacks (`to_agent` is null) that the current user can answer: untargeted ordinary callbacks, ordinary callbacks addressed to this user, and volatile typed tool approvals addressed to this user. Unlike this endpoint, `GET /callbacks?role=pending` lists only persisted callbacks. Neither includes callbacks targeted at another user.

Used by the visualizer to prepopulate `ask_user` questions on login (since SSE events are ephemeral and missed if the user wasn't connected).

**Response:** `Callback[]`

Each callback includes `question` (the question text) and `options` (array of choices, or `null` for free-form). A **batched** `ask_user` callback instead carries its questions in `sub_questions` (an array of `{"question", "options"}` objects) with `question`/`options` null — render it as one grouped form and answer with a JSON `[{"question", "answer"}, …]` payload. The `asker` object identifies who asked (typically `{kind: "agent", id: ...}` for `ask_user`-shaped callbacks).

**Status:** 200, 401 (`unauthorized`), 500

---

### POST /agents/{id}/tool-approvals/{callback_id}

Accepts only `{"decision":"allow_once"}` or `{"decision":"deny"}` from the selected
human. The visualizer receives a `purpose: "tool_approval"` entry through
`GET /callbacks/pending` and a targeted `agent.ask_user` event. Its `question`
contains a redacted action preview, not arguments; render only **Allow once**
and **Deny**. It is not answerable through the normal callback or inbox APIs.

Only an explicit request from the blocked turn opens this card. Requests expire
and are not restored after a runtime restart. An accepted `allow_once` is not
an execution result: the runtime rechecks policy and the pinned target before
retrying. V1 supports pinnable `write_file` and `edit_file` calls, not shell
commands or actions from skill forks.

**Response:** 200 `{}` if accepted; 4xx for invalid, unavailable, or unauthorized responses.

---

### GET /callbacks/asked

**Alias of `GET /callbacks?role=asked`** (the unified endpoint adds `agent`/`status` filters + pagination). Returns the current user's outbound asks — callbacks created via `POST /agents/{id}/ask`. Strictly filtered by `asker.kind = "user" AND asker.id = current_user.id`, so multiplayer users only see their own asks.

Both pending and fulfilled callbacks are returned. Fulfilled callbacks carry `response_payload` (the fork's answer). Used by the visualizer to render "questions I asked" with their answers, and as the reconnect path when a user wasn't connected at the moment `user.callback_fulfilled` fired.

**Response:** `Callback[]` (sorted newest-first by `created_at`)

For user-asker callbacks, `asker = {kind: "user", id: current_user.id}`. `to_agent` is the fork id.

**Status:** 200, 401 (`unauthorized`), 500

---

## Workstreams

### GET /workstreams

**Response:**
```json
[
  {
    "id": "string",
    "agent_count": 0
  }
]
```

**Status:** 200, 500

---

### GET /workstreams/{id}/agents

**Response:** `Agent[]`

**Status:** 200, 500

---

## Graph

### GET /graph

Optional `nodes_only=true` returns the same nodes with `edges: []`, skipping historical message flow and callback aggregation. Omit it for the full graph.

**Response:**
```json
{
  "nodes": [
    {
      "id": "string",
      "title": "string",
      "role": "string | null",
      "status": "AgentStatus",
      "workstream": "string | null",
      "parent_id": "string | null",
      "ephemeral_parent_id": "string | null",
      "avatar_path": "string | null",
      "model": "string | null"
    }
  ],
  "edges": [
    {
      "from": "string",
      "to": "string",
      "message_count": 0,
      "last_message_at": 0,
      "unprocessed_count": 0,
      "pending_callback_count": 0
    }
  ]
}
```

- `nodes`: all non-terminated agents
- `edges`: message flow aggregated by sender and recipient. The `from` field is:
  - An agent UUID for agent senders
  - `"user:<user_id>"` for user senders
  - `"system"` for system-generated messages
- `avatar_path`: cropped avatar upload path (`null` = no picture). Build the image URL from its basename via `GET /files/{filename}`.
- `model`: per-agent model override (`null` = the agent runs the default tier). Absent on older Saturn.
- `unprocessed_count`: messages on this edge still in the recipient's inbox (`processed = 0`). Lets the visualizer keep an edge rendered past its fade TTL when there's queued work on it.
- `pending_callback_count`: agent-to-agent callbacks from `from` → `to` with `status = 'pending'`. Always `0` for user / system edges (users don't owe callbacks to agents). User-facing callbacks (`ask_user`, `to_agent IS NULL`) are excluded — the visualizer tracks those separately as questions, not graph edges.

**Status:** 200, 500

---

## Work

### GET /work

Open agent→agent callbacks across the canvas for the Work Map. Callbacks are asynchronous; a cycle does not show that an agent is blocked.

**Response:** 200
```json
{
  "agents": [{ "id": "uuid", "name": "string", "status": "AgentStatus" }],
  "edges": [{ "callback_id": "uuid", "from": "uuid", "to": "uuid", "created_at": "RFC3339" }]
}
```

- `edges`: pending callbacks whose asker and responder are both agents. `from` waits on `to` (`to` owes the response). An ephemeral fork is reported as its persistent parent (`ephemeral_parent_id`), on either end.
- Dropped: user/system askers, `ask_user` (no responder agent), self-edges (an agent awaiting its own fork), and edges touching a terminated agent. Several callbacks between the same pair stay separate edges.
- `agents`: every endpoint of an edge, once each.
- Live updates: `callback.created`, `callback.fulfilled`, `callback.failed`, `agent.ask_agent`, `agent.status_changed` (see sse.md).

**Status:** 200, 401, 500

---

## History

### POST /agents/{id}/history/sync

Read one consistent history window and selected send receipts. Send the `/me`
user ID in `Saturn-History-Viewer` to reject a changed viewer (403); this
optional check does not replace authentication or same-origin checks.

```json
{"checkpoint":null,"limit":50,"receipt_ids":["message-id"],"before_seq":null}
```

All fields optional. `limit` is 10–50 (default 50); up to 32 distinct receipt
IDs of 1–128 bytes. Cursors and checkpoint sequences are nonnegative decimal
i64 strings. Scope checkpoints to the canvas, session and agent.

**Response:** 200, `Cache-Control: no-store`

```json
{"mode":"same","checkpoint":{"boot":"runtime-nonce","seq":"123"},"rows":[],"older_cursor":null,"receipts":{"message-id":"pending"}}
```

- `replace`: latest page on first read, runtime change, lost nonzero anchor or
  tail gap exceeding `limit`. Replace even if empty. `0` denotes an empty history.
- `same` / `append`: no changes / all new rows. Keep the prior older cursor.
- `older`: supply a positive exclusive `before_seq` ≤ checkpoint seq. Read the
  preceding page and retain the submitted checkpoint even if the tail grew.
  An invalidated checkpoint still gives `replace`.
- Except for `older`, checkpoint is the current raw head. Rows use GET format
  (numeric i64 `seq`, oldest first). Invalid stored rows count toward the page
  but are skipped. On `replace`/`older`, use `older_cursor` for the next page,
  even when no rows decoded; null means no more.
- Receipts cover only the viewer’s sends to this agent. Linked history anywhere
  gives `recorded`; otherwise `processed` or `pending` per inbox. Missing,
  pruned and foreign IDs all return `unknown`.

**Errors:** 400 invalid request, 401/403 access denied, 404 unknown agent,
500 database or projection error. Never advance on failure.

---

### GET /agents/{id}/history

Returns a JSON array of stored messages, including for terminated agents.

| Query | Default | Bounds |
|---|---|---|
| `limit` | `50` | 1–500 |
| `offset` | `0` | Nonnegative; must be zero with `before_seq` |
| `order` | `asc` | `asc` or `desc` by `seq`, case-sensitive |
| `before_seq` | none | Positive, exclusive upper bound on `seq` |

For chat pagination, start with `?order=desc&limit=50`. If the last row
has `seq: 174`, request `?order=desc&limit=50&before_seq=174` next.
New appends don't shift the cursor. Don't subtract the page size: sequences
can have gaps. **Refetch after `agent.compaction_completed`**: compaction
replaces history and assigns fresh sequences even to retained rows.

**Message fields**

- `seq` orders entries and matches `agent.history_updated` in [SSE](sse.md).
  Values aren't reused and survive backup/restore. `created_at` is in Unix
  seconds and can tie.
- `role` is the chat role. `content` is text or an array of parts, including
  text, tool calls and tool responses.
- `origin` classifies the source, e.g. `user`, `agent`, `runtime`, `schedule`,
  `watcher`, `webhook`, `compaction`, `tool_round_limit` or `unknown`.
  `from`, when present, labels the sender: `user:<id>:<name>`,
  `<agent_id>:<title>`, `system`, `self` or `self:delivered`.
- `message_id` and `msg_type` identify a linked delivery when available.
  Resolve optional `integration_ids` from trusted tool results via
  `GET /agents/{id}/integration-embeds`.

New binary content uses `[File: filename (mime/type)]` placeholders.
On read, Saturn converts eligible legacy Base64 parts to content-addressed
uploads and marks projected `self` entries `self:delivered`. Retrieve them
with `GET /files/{filename}`. URL sources aren't fetched. Oversized or
unmaterializable parts don't become downloads and can remain in the JSON.

**Interrupted replies**

- A `system` notice reports provider failure and whether Saturn retries.
  Discard any partial preview for a retried call.
- At the output limit, Saturn keeps a nonempty fragment, adds a `system`
  notice with user role and continues once within `max_tool_rounds`. It
  doesn't run incomplete tool calls: it records `{}` arguments and a tool
  error requesting a smaller resend. A second cutoff ends on the notice.
  Ephemeral answers join text across the interruption and append
  `[Reply cut off at the output limit.]` if still truncated.

**Errors:** `400 invalid_query_param` for invalid bounds or mixed cursor and
nonzero offset; plain-text `400` for query decoding errors (including unknown
`order`); `404 not_found` for a missing agent; `403 access_denied` if the
attachment worker cannot enter its filesystem view; `500 db_error` or
`500 history_projection_failed` for database or projection task failures.

---

## Settings

### GET /settings/system-prompt

**Response:**
```json
{
  "value": "string | null"
}
```

**Status:** 200, 500

---

### PUT /settings/system-prompt

**Request:**
```json
{
  "value": "string"
}
```

**Response:**
```json
{
  "ok": true
}
```

**Status:** 200, 500

**Behavior:** The addendum is appended to every agent's system prompt at the start of each turn. Read fresh from DB each time — changes take effect on the next message any agent processes. When the value actually changes, a passive `system` notice ("Your instructions were updated…") is appended to every non-terminated, non-fork agent's history (not its inbox; ephemeral forks are skipped) so each re-reads the updated prompt on its **next** real turn — this never makes an agent dispatch-ready and never burns a turn. Each append emits a display-only `agent.history_updated` SSE (no `message.sent`). A no-op PUT (same value) appends nothing.

---

## Files

### POST /files

Upload a file via multipart/form-data. Files are stored locally and can be referenced in messages by path.

**Content-Type:** `multipart/form-data`

**Form field:** `file` — the file to upload (max 10MB by default)

**Response (201):**
```json
{
  "path": "data/uploads/a1b2c3d4e5f67890.png",
  "size_bytes": 204800,
  "mime_type": "image/png"
}
```

**Status:** 201, 400 (`no_file`, `multipart_error`, `read_error`), 403 (`uploads_disabled`), 413 (`file_too_large`), 500

**Behavior:** Stores the file at `{uploads.dir}/{sha256_prefix}.{ext}` using a content-addressed filename (first 16 hex chars of SHA-256). Uploading identical content returns the same path without writing a new file. The returned `path` should be passed in the `attachments` array when sending messages. The executor resolves attachments to binary content (images) or inline text at processing time. Use `[attachment:N]` markers in the payload to control interleaving.

---

### GET /files/{filename}

Serve an uploaded file by filename. The filename is the content-addressed SHA-256 hash prefix assigned during upload (e.g. `a1b2c3d4e5f67890.png`).

**Auth:** session-gated like the rest of `/api/v1`. URLs are not capability tokens — a leaked URL alone cannot fetch the file without a valid `__Host-saturn_session` cookie.

**Response:** Raw file bytes with extension-derived `Content-Type`, `Content-Disposition: attachment`, `X-Content-Type-Options: nosniff`, and `Cache-Control: private, max-age=86400`. The private cache directive prevents a shared cache from reusing a response authorized by one user's session.

**Status:** 200, 401 (no/invalid session), 403 (`access_denied` — path traversal attempt), 404 (`not_found`), 500

**Behavior:** Resolves the filename within the configured uploads directory. Path traversal attempts (e.g. `../secret.txt`) are rejected. MIME type is detected from the file extension.

**Usage:** History entries and SSE events contain `[File: filename (mime/type)]` placeholders where binary content was stripped. Extract the filename from the placeholder to construct the URL: `GET /api/v1/files/{filename}`.

---

## Canvas names

`GET /canvases` includes `can_rename` and `can_delete` on each registry entry.
Only the canvas serving that request can advertise these actions. As for other canvas
management requests, the runtime verifies the caller's current authority.

### PUT /canvas/name

Rename the canvas serving this request. Use `/api/v1/canvas/name` for Default
and `/c/<id>/api/v1/canvas/name` for a child. The request is `{"name":"New name"}`;
the trimmed name must be 1–64 characters. A child requires its existing owner
role. Default requires the configured hosted tenant owner with verified edge
transit, or the local launcher's operator grant when not in hosted tenant
mode. Access to Default, a child grant, or trusted Tailnet ingress alone does
not authorize renaming Default.

Returns the updated registry entry (`id`, `name`, `path`, `role`, `can_rename`,
`created_at`) on success. This changes only the display name; the ID, links,
storage, roles and invites remain unchanged, and no processes restart.

**Status:** 200, 400 (`invalid_name`), 401, 403 (existing authority gates or
`canvas_rename_forbidden`), 404 (`canvases_unavailable` if no registry), 500.

### DELETE /canvas

An owner with current request authority can retire a child by sending
`DELETE /c/<id>/api/v1/canvas`. No request body. Default cannot be deleted.

**Response (202):** `{"status":"retiring"}`. Retirement is committed before this
response: the old ID and links can no longer admit new requests, and members,
invites and scoped grants cannot reopen it. The supervisor stops this child and
quarantines its files for operator recovery only after confirming the old
writers have stopped. A verified working-manager crash can be recovered by
the packaged Linux keeper; if the keeper is lost and the previous writers
cannot be verified stopped, the affected roots remain fenced and retirement
stays pending. A pending or completed retirement never reopens the old ID.
Data is retained, not purged or expired; recovery must create a new canvas.
Other canvases and shared accounts and skills stay in place.

If the acknowledgement is lost, the result is unconfirmed until the old
route returns `410` with `code: canvas_retired`.

**Status:** 202, 401, 403 (existing authority gates or `canvas_delete_forbidden`),
404 (`canvases_unavailable` if no registry), 410 (a retired route), 500.

---

## Canvas members

Members and invites for the canvas serving the request. All routes need a
user store; without one they return `404 canvases_unavailable` (accept returns
`404 invalid_invite`).

| Method | Path | Description |
|--------|------|-------------|
| GET | /canvas/members | List members, owners first, then by join order |
| DELETE | /canvas/members/{user_id} | Remove a member (owner only) |
| POST | /canvas/invites | Mint a single-use invite |
| DELETE | /canvas/invites/{token_hash} | Revoke an invite (owner only) |
| POST | /canvas/invites/accept | Join this canvas with an invite token |
| GET | /canvas/access | Membership probe |

`GET /canvas/members` → `[{user_id, display_name, role, added_at}]`;
`display_name` is `null` when the user row is gone. Members only
(`403 not_canvas_member` otherwise).

`DELETE /canvas/members/{user_id}` → 204. **Status:** 204, 401, 403
(`not_canvas_owner`), 404 (`member_not_found`, `canvases_unavailable`),
409 (`last_owner` — a canvas keeps at least one owner), 500.

`POST /canvas/invites` (no body) → `201 {token, token_hash, path, expires_at}`.
`path` is `<path_prefix>/#/invite/<token>`; the token is shown only here, and
`token_hash` is the handle for revoking. **Status:** 201, 401, 403
(`not_canvas_member`), 404 (`canvases_unavailable`, `invalid_invite`), 500.

`DELETE /canvas/invites/{token_hash}` → 204. **Status:** 204, 401, 403
(`not_canvas_owner`), 404 (`invalid_invite`, `canvases_unavailable`), 500.

`POST /canvas/invites/accept {"token": "..."}` → `{ok: true, canvas_id}`. Needs
a login but not membership. Every unusable invite (empty, oversized, unknown,
spent, expired) returns the same `404 invalid_invite`.

`GET /canvas/access` → 204 for a logged-in member of this canvas, else the
usual 401 / 403 `not_canvas_member`. The supervisor calls it before proxying a
WebSocket, since a browser handshake carries the login but not the operator
grant.

---

## Canvas RTK savings

### GET /canvas/rtk-savings

Estimated shell-output reduction for this canvas.

**Response:** `{canvas_id, observations, input_bytes, output_bytes, estimated_saved_tokens}`.
Tokens are estimated at 4 bytes each.

**Status:** 200, 401, 500 (`savings_unavailable`).

---

## Operator authority

Selfhost browser authority, minted by the trusted launcher. Both routes are
`POST` and must come from the Saturn browser origin
(`403 management_origin_required` otherwise).

### POST /operator/session

**Body:** `{"token": "<operator token>"}`. A matching token (constant-time
compare) sets the signed `saturn_operator` cookie, valid 30 days and scoped to
the API base.

**Status:** 204, 403 (`human_authority_required` — no configured token, or a
mismatch; `management_origin_required`).

### POST /operator/canvas-session

Open-auth builds only, and only on the Default canvas of a managed-VM
selfhost; otherwise the route does not exist. Requires a login and the
launcher's operator cookie on a loopback HTTP origin.

**Body:** `{"canvas_id": "<child canvas>", "invite": "<token>"?}`. An optional
invite is accepted first (member role). Sets a `saturn_canvas_operator` cookie
scoped to `/c/<canvas_id>/api/v1` for a registered member.

**Status:** 204, 401, 403 (`human_authority_required`,
`management_origin_required`, `not_canvas_member`), 404 (`unknown_canvas` — the
Default ID, a malformed ID or an unregistered canvas; `invalid_invite`), 500.

---

## Canvas backup

Export the entire canvas as a single portable `.tar.gz`, or import one to replace all state. The archive holds a snapshot of the runtime DB plus (when configured) the visualizer's node positions.

### GET /canvas/export

Download a canvas backup.

**Response (200):** `Content-Type: application/gzip`, `Content-Disposition: attachment; filename="saturn-canvas-<timestamp>.tar.gz"`. Body is a gzipped tar containing `saturn.db` (a `VACUUM INTO` snapshot — consistent under the live pool, no WAL sidecars) and, when `[database] viz_path` is set and the file exists, `viz.db` (node positions).

**Status:** 200, 401, 500 (`export_failed`), 507 (`insufficient_storage`)

**Behavior — secrets:** The snapshot is scrubbed of the *structural* plaintext secrets: the `github_connection` row is dropped (re-connect via the GitHub OAuth flow after import) and webhook tokens are removed from **both** the `integrations.webhook_token` column and `integrations.config` (the token-bearing `$.url` key is dropped entirely; the integration row survives — `context_prefix` etc. — but is dead until re-minted). Codex sign-in is dropped too — `codex_auth` and its managed `custom_providers` rows — and anything pinned to that row's models is unpinned in the snapshot, so a restore can't dispatch a model whose credential is gone. Other *encrypted* secrets (`credentials` incl. BYOK provider keys, user-registered `custom_providers`) ride along unchanged — they only decrypt on the instance whose `SATURN_CREDENTIALS__KEY` produced them, so they're inert on any other instance and restore working on the same one.

**Residual risk:** the scrub cannot reach secrets a user/agent hand-authored into free-form integration config — e.g. a literal `Authorization: Bearer …` value typed directly into an HTTP- or watcher-integration `headers` map instead of using the credential system. Those are indistinguishable from non-secret config and are included in the export. Put secrets in `credentials` (encrypted at rest), not inline in headers, if the export will be shared.

### POST /canvas/import

Replace all canvas state with an uploaded backup, then restart.

**Content-Type:** `multipart/form-data` — form field `file` (the `.tar.gz` from export). The route streams the upload to scratch storage, with a separate 16 KiB allowance for multipart framing.

**Response (200):**
```json
{ "status": "restarting", "staged_positions": true }
```

**Status:** 200, 400 (`no_file`, `multipart_error`, `read_error`, `invalid_archive`, `corrupt_database`, `schema_too_new`), 401, 408 (`import_upload_timeout`), 409 (`import_busy`), 413 (`archive_too_large` for uploads, `multipart_too_large` for framing, `file_too_large` for expansion), 500 (`import_failed`), 507 (`insufficient_storage`).

**Limits for both import routes:** `[database] import_max_bytes` caps the
compressed archive itself. It defaults to 2 GiB on native and managed-VM
self-hosts and 512 MiB elsewhere. `[database] import_max_expanded_bytes` caps
all inflated tar bytes, including framing and padding. When unset it defaults
to 25 GiB on self-host and follows `import_max_bytes` elsewhere. These settings
are in bytes. To keep a previously configured expanded cap on self-host, set
`import_max_expanded_bytes` to the old `import_max_bytes` value. Uploads must
complete within 20 minutes at the default self-host cap or 5 minutes at the
hosted default.

Import expects regular database members. Re-export with an updated Saturn
if the old export used GNU sparse members.

Free space must cover the compressed upload and the extracted databases at
the same time, then SQLite staging writes or projection. In-place import may
need a rollback copy if it replaces already-staged files. Export likewise
needs space for snapshots and the compressed download before streaming it.
On Unix, streaming and extraction check available space with 128 MiB of
headroom; these checks don't reserve space against concurrent writes.

**Behavior:** Validates the archive (SQLite integrity check + a schema-version ceiling — a newer export is rejected rather than force-loaded into an older binary), stages the files beside their live counterparts as `*.import`, responds, then exits the process (code 75). The next boot swaps the staged files in *before* opening the pool (no live hot-swap of an open pool). In Docker the entrypoint recognizes exit 75 and relaunches the process stack in-place — so it works even for a bare `docker run` with no restart policy; on Fly the non-zero exit also restarts the Machine. Outside Docker (bare binary / `cargo run`) there's no supervisor, so restart the runtime (and the visualizer server, for positions) yourself. Clients should show a reconnecting state and reload once the server is back.

### POST /canvases/import

Import an export as a **new private child** on a supervised Linux host. The
current canvas stays live. The signed-in creator needs the existing canvas
creation authority and is the only initial owner; old links, members, invites
and grants are not restored.

**Request:** `multipart/form-data` with one `name` (1–64 characters after
trimming) and one `file` (a `.tar.gz` export). Include a non-nil UUID in
`Idempotency-Key`. The file limit is `[database] import_max_bytes`, with a
separate 16 KiB allowance for multipart framing. The expanded limit is the same
as for in-place import. The historical projection also applies
separate limits to row sizes, JSON structure, and total decoded history.
An oversized archive or projection does not create a canvas. Retry an
unconfirmed attempt with the same key, name and file bytes; changing any
input needs a new key.

**Response:** 201 for a new canvas, 200 for the exact successful retry;
`{ "id": "c…", "name": "Recovered team", "path": "/c/c…" }`. The response
acknowledges durable publication; the new runtime may still be starting.
`GET /canvases` reports `can_import_as_new` on the current canvas where this
operation is available. A removed result is never recreated by retry.

**Errors:** 400 invalid name/key/archive/schema; 401/403 missing current
access; 404 when unsupported; 408 upload timed out; 409 import in progress,
reused key with different input or unavailable result, or host capacity;
413 compressed, framing, expanded, or projected data too large
(`archive_too_large`, `multipart_too_large`, `file_too_large`, or
`projection_too_large`); 507 `insufficient_storage`.

**Recovered data:** agent records, ordered conversation history and graph
positions, where present. Historical user attribution is display-only; it
cannot grant access or create a host account. Agents start terminated. Pending
work, active integrations, callbacks, credentials, repo access and workspace
files are not imported. This does not replace the in-place restore endpoint.

---

## Skills

Procedural skills are global artifacts on the canvas (any agent can invoke any skill by name) and **format-compatible with Anthropic's Claude Skills** — a directory with a `SKILL.md` (YAML frontmatter + markdown body) plus optional supporting files. The filesystem under `config.skills.dir` is the source of truth; this surface is the index + management API for a hosted deployment with no direct filesystem access. A Saturn-only `_saturn.yaml` sidecar carries provenance without polluting the SKILL.md frontmatter, so export round-trips back to a clean Claude Skills package.

**Prompt visibility is per-agent**: each agent has an *attachment set* (its **loadout**) and only attached skills render in its system-prompt SKILLS section. Attachment never gates invocation — `use_skill` works on any skill. Rows carry `attached_by` (`scout` / `self` / `user`); `user` rows are removable only via the REST detach below. Prompt-section updates land at the agent's **next compaction** (attachment changes never bust the prompt cache); the agent is informed immediately via a system history row.

When `config.skills.enabled = false`, every endpoint here returns `503 skills_disabled` (the read-only `GET /agents/{id}/skills` stays available).

Agents invoke skills with the `use_skill` / `browse_skills` / `read_skill` tools, author them with `create_skill` / `fork_skill` / `update_skill` / `delete_skill`, and curate their loadout with `attach_skill` / `detach_skill` (all tool-side, not REST). The REST surface is the operator's management channel (create/import/fork/edit/delete + loadout management) plus the **user-invocation** endpoint below; operator writes bypass the agent-side ownership ACL.

`create_skill` accepts exactly one procedure source: literal `body` or `body_file`. `update_skill` accepts at most one; omitting both preserves the existing body. A relative `body_file` resolves from the calling agent's private workspace. Absolute paths are accepted only when their canonical target remains inside that workspace or the canonical `canvas-skills` directory directly under its shared workspace; traversal and symlink escapes are rejected. Sources must be accessible regular UTF-8 files no larger than 1 MiB raw. These roots come from the authenticated tool context, not tool arguments.

`strip_yaml_frontmatter` defaults to `false` and applies to either source. When true, a first line exactly equal to `---` starts a block that ends at a line exactly equal to `---` or `...` (CRLF delimiters are accepted). Saturn removes the opening line through the closing line, including the closing line ending, and preserves every remaining byte; it does not parse or re-serialize the YAML. A leading opener without a closing delimiter is an error. Inputs without the leading opener are unchanged.

The canonical synchronization check for the host-mounted `parallel-audit` source is opt-in: from `saturn/`, run `SATURN_VALIDATE_CANONICAL_PARALLEL_AUDIT=1 cargo test --test skills canonical_parallel_audit_body_file_sync_is_byte_exact`. The standard suite also runs an equivalent hermetic shared-tree synchronization test.

**Validation** (shared by all write paths): skill name must match `^[a-z][a-z0-9-]{0,63}$` (kebab-case ≤64); the frontmatter `name` must equal the directory/skill name (enforced, normalized on import with a warning); `description` ≤1024 chars and free of `<`/`>`; combined `description + when_to_use` ≤1536; supporting files restricted to `config.skills.allowed_file_extensions` (default `md,txt,json,yaml,yml` — executables rejected); total skill directory ≤ `config.skills.max_skill_size_bytes` (default 1 MiB). Supporting-file paths are rejected for `..`, absolute roots, or null bytes, and re-checked against the skill root after canonicalization.

### Summary shape (list)

```json
{
  "name": "release-notes",
  "description": "Generate release notes from a diff.",
  "when_to_use": "When asked to summarize changes for a release.",
  "argument_hint": "[diff-source]",
  "disable_model_invocation": false,
  "user_invocable": true,
  "model": null,
  "effort": "low",
  "created_by_agent_id": null,
  "created_at": 1714000000,
  "updated_at": 1714000000,
  "last_used_at": null
}
```

`last_used_at` is the canvas-wide last-invocation timestamp (any agent, any
mode, including REST user invocation); `null` = never used.

`created_by_agent_id` is `null` for operator-imported skills (REST `POST /skills` / `POST /skills/import` / `POST /skills/{name}/fork`); it carries the authoring agent's id when a skill is created by an agent via `create_skill` or `fork_skill`. It survives the owner's termination (audit trail) — and once the owner is terminated (or absent), any agent may edit/delete the skill via `update_skill`/`delete_skill`. A skill an agent created on another canvas stays locked to this canvas's agents (they can `fork_skill` it) until that canvas is deleted, which counts as its owner terminating.

### GET /skills

**Response:** array of the summary shape, ordered by name. **Status:** 200, 401, 503 (`skills_disabled`), 500.

### GET /skills/{name}

**Response:** the summary shape plus:
```json
{
  "body": "markdown after the frontmatter…",
  "frontmatter": { "name": "release-notes", "description": "…", "allowed-tools": ["Bash","Read"] },
  "files": [ { "path": "examples/sample.md", "size_bytes": 142 } ]
}
```
**Status:** 200, 404 (`not_found`), 503, 500.

### GET /skills/{name}/files/{path}

Stream a supporting file (not `SKILL.md`). Path is scoped under the skill directory — traversal is rejected (`400 invalid_file_path`) or resolves to `404`. **Status:** 200, 400, 404, 503.

### GET /skills/{name}/export

Stream the full skill directory as `application/gzip` (`Content-Disposition: attachment`). Re-importable via `POST /skills/import` — the round-trip is the portability guarantee. **Status:** 200, 404, 503.

### POST /skills

**Request:**
```json
{
  "name": "release-notes",
  "description": "Generate release notes from a diff.",
  "body": "## Steps\n1. Read $ARGUMENTS\n2. Group changes…",
  "when_to_use": "When asked to summarize a release.",
  "argument_hint": "[diff]",
  "allowed_tools": ["Bash", "Read"],
  "model": null,
  "effort": "low",
  "disable_model_invocation": false,
  "user_invocable": true,
  "files": [ { "path": "examples/sample.md", "content_base64": "…" } ]
}
```
Only `name`, `description`, `body` are required. Supporting files are inline + base64. **Response:** 201 with the summary shape. **Status:** 201, 400 (`invalid_name` / `invalid_frontmatter` / `invalid_file_path` / `file_extension_denied` / `invalid_base64`), 409 (`skill_exists` — use PUT), 413 (`skill_too_large`), 401, 503, 500. On a partial failure the half-written directory is rolled back (soft-deleted).

### POST /skills/import

Multipart. Either an `archive` field carrying a `.tar.gz` of a single top-level skill directory (the directory name becomes the skill name), **or** one-or-more file parts where one is `SKILL.md` (the skill name is derived from its frontmatter). `.zip` is not yet supported (`415 zip_not_supported`). **Response:** 201 with the summary shape. **Status:** 201, 400 (`archive_parse` / `missing_skill_md` / `invalid_name` / `invalid_frontmatter` / `file_extension_denied`), 409 (`already_exists`), 413, 415, 401, 503, 500.

### POST /skills/{name}/fork

Copy `{name}` under a new name: the same `SKILL.md` (with its frontmatter `name` rewritten) and supporting files, and a fresh `_saturn.yaml` with `forked_from: {name}`. The copy is operator-owned and attached to no agent; the source is unchanged. The agent tool `fork_skill` does the same, owned by and attached to the calling agent. The copy is validated against this canvas's rules (see **Validation**).

**Request:** `{ "name": "release-notes-ops" }`. **Response:** 201 with the summary shape. **Status:** 201, 400 (`invalid_name` / `invalid_frontmatter` / `invalid_file_path` / `file_extension_denied`), 404 (`not_found` — no such source), 409 (`skill_exists`), 413 (`skill_too_large`), 401, 503, 500.

### PUT /skills/{name}

Request mirrors `POST /skills` minus `name`; every field optional (only supplied fields change). The frontmatter `name` stays pinned to the path. **Response:** 200 with the summary shape. **Status:** 200, 400, 404, 413, 401, 503, 500.

### DELETE /skills/{name}

Soft-delete: the directory moves to `config.skills.dir/_archived/{name}-{date}-{uuid}/` and the index row is dropped (filesystem move happens **before** the DB delete, preserving the "if it's indexed it exists on disk" invariant). **Status:** 204, 404, 401, 503, 500.

### POST /skills/{name}/files

Multipart with a `path` field (relative path inside the skill) and a `content` field (the bytes; a file part's filename is used as `path` if `path` is omitted). **Status:** 201, 400 (`invalid_file_path` / `file_extension_denied`), 404, 413, 401, 503.

### DELETE /skills/{name}/files/{path}

Remove a supporting file. `SKILL.md` cannot be deleted this way (use `PUT /skills/{name}` to edit the body). **Status:** 204, 400, 404, 401, 503.

### POST /agents/{id}/use_skill

A **user** invokes a skill, hosted on agent `{id}`. This is the legitimate channel for skills marked `disable-model-invocation: true` (which the agent-side `use_skill` tool refuses — those are meant to be human-triggered). The host agent supplies fork lineage + a model default and, in `contextual` mode, the inherited history; the skill still runs clean (no host persona).

**Request:**
```json
{
  "name": "reviewer",
  "inputs": { "diff": "…" },
  "mode": "contextual"
}
```
- `name` (required): the skill to run.
- `inputs`: substituted into the skill body — each key `k` fills `$k`, the whole object fills `$ARGUMENTS`. Required when the skill takes arguments (declares an `argument_hint` or its body references `$` slots): omitted, `null`, `{}`, `[]`, or blank-string inputs are rejected (`400 missing_inputs`). If the body names `$k` slots and **none** of the supplied keys match (and the body has no `$ARGUMENTS`), the call is rejected (`400 unmatched_inputs`) — the render would silently drop every input; a non-blank bare string is accepted but only fills `$ARGUMENTS`, so it hits the same rejection against a named-slot body. Partial matches and extra keys are fine. Optional for argless skills (ignored if sent).
- `mode` (optional, default `"contextual"`): `contextual` = fork inheriting the host agent's history; `isolated` = clean fork (no inherited history). `inline` is **rejected** (`400 invalid_mode`) — it only makes sense inside an agent's own turn.

**Response:**
```json
{ "fork_id": "uuid", "callback_id": "uuid" }
```

**Status:** 201, 400 (`invalid_mode` / `missing_inputs` / `unmatched_inputs` / `host_terminated` / `host_is_ephemeral_fork`), 403 (`user_invocation_disabled` — skill has `user-invocable: false`), 404 (`host_not_found` / `skill_not_found`), 401, 503 (`skills_disabled`), 500 (`read_failed` / `parse_failed` / `fork_create_failed` / `setup_failed`).

**Behavior:** Forks the host with `asker = {kind: "user", id: current_user.id}`, seeds the rendered skill procedure as a `from_label='system'` row, pins a user-asker spawn callback, and queues a trigger as a `CallbackRequest`. Emits `agent.spawned`, `callback.created`, `message.sent`, `skill.invoked`. The fork answers with its ordinary turn output (no tool call); the result is persisted on the callback's `response_payload` and emitted as `user.callback_fulfilled` (or `user.callback_failed` if the fork dies first). Honors `user_invocable` but NOT `disable_model_invocation`. On setup failure the fork is rolled back via `lifecycle::terminate`. Bumps the host's per-attachment usage (if the skill is attached to it) and the skill's canvas-wide `last_used_at`.

### GET /agents/{id}/skills

The agent's loadout: attached skills with per-attachment metadata.

**Response:**
```json
{
  "skills": [
    {
      "name": "release-notes",
      "description": "Generate release notes from a diff.",
      "…": "(all skill summary fields)",
      "attached_at": 1714000000,
      "attached_by": "scout",
      "attachment_last_used_at": null,
      "use_count": 0
    }
  ]
}
```

`attachment_last_used_at`/`use_count` are **this agent's** invocations; the flattened `last_used_at` field is canvas-wide. **Status:** 200, 404, 401, 500. (Available even when `config.skills.enabled = false` — read-only.)

### POST /agents/{id}/skills/{name}

Attach a skill to the agent's loadout as `attached_by: "user"`. User-made attachments are not detachable by the agent or its scout — only by the DELETE below. Appends a system-notice history row to the agent (SSE `agent.history_updated`) and emits `skill.attached`; the SKILLS prompt section reflects it at the agent's next compaction, `use_skill` immediately.

**Response:** `201 {"status": "attached", "skill": name}` or `200 {"status": "already_attached", …}` (existing row untouched, its `attached_by` and usage counters preserved). **Status:** 201, 200, 404 (`agent_not_found` / `not_found` skill), 400 (`agent_terminated` / `agent_is_ephemeral_fork`), 401, 503, 500.

### DELETE /agents/{id}/skills/{name}

Detach a skill from the agent's loadout, regardless of `attached_by` (this is the only channel that removes `user` rows). The skill itself is untouched — still cataloged and invocable. Appends a system-notice history row and emits `skill.detached` (`detached_by: "user"`).

**Response:** `200 {"status": "detached", "skill": name}`. **Status:** 200, 404 (`not_attached`), 401, 503, 500.

---

## Integrations

The `/agents/{id}/integrations` family is the kind-discriminated home for HTTP, MCP, schedule, webhook, and watcher integrations. Tracks five kinds:

- **`http`**: fully live (REST + agent tool `create_http_integration`). The catalog adds `auth_kind = url_inline` (URL-path credential substitution via `{{$credential}}` placeholder) and `credential_lookup_name` (sibling-credential reuse) — see [models.md](models.md) for the config shape.
- **`schedule`**: live via the agent tool path (`create_schedule`, plus `list_schedules` / `update_schedule` / `delete_schedule` CRUD tools). REST POST returns 422 — agent tool is the headline path.
- **`webhook`**: live via the agent tool path (`create_inbound_webhook`). The receiver lives at `POST /webhooks/{token}` (public, un-authenticated; URL token is the capability — see below). REST POST against `/agents/{id}/integrations` for `kind=webhook` returns 422 — agent tool is the headline path.
- **`mcp`**: live via the agent tool path (`create_mcp_integration`). Saturn spawns the MCP server as a long-lived child process; tool catalog is exposed to the agent on the next turn prefixed `mcp_<name>_<tool>` (e.g. `mcp_telegram_send_message`). Credentials collected via per-env-var `ask_user` callbacks (`purpose='mcp_credential'`) and injected into the server's env at spawn. REST POST against `/agents/{id}/integrations` for `kind=mcp` returns 422 — agent tool is the headline path.
- **`mcp` (remote)**: `create_remote_mcp_integration` connects a Streamable HTTP server by URL (`auth: "oauth"` default, or `"bearer"`). See **Remote MCP OAuth** below. A URL that carries a secret writes `{credential:NAME}` (NAME as for env vars, not `MCP_BEARER_TOKEN`) in its path or query; in the scheme, host, port, userinfo or fragment it is rejected. Each placeholder becomes one `mcp_credential` ask_user prompt (`credential_prompts.NAME` is the hint) stored as `mcp:{id}:NAME`; the row stays `pending_credentials` until all are answered. The value is percent-encoded (an empty, `.` or `..` value is refused) and substituted only when requests are built, and the outbound policy (https unless loopback, guarded resolver) applies to the substituted URL. `server_target`, API responses, events, logs, error text (server error bodies and tool results and errors included) and the approval judge see the placeholder, never the value.
- **`watcher`**: live via agent tools (`create_watcher` / `list_watchers` / `update_watcher` / `delete_watcher`, plus the catalog one-shot `install_common_integration`). Polling primitive — fires the agent only on non-empty stdout (no LLM cost while idle). `interval_seconds=0` is continuous-mode for HTTP long-polls (Telegram-style sub-3s latency). Credentials collected via per-env-var `ask_user` callbacks (`purpose='watcher_credential'`) or reused from sibling MCP integrations (`env_credentials_to_reuse`); injected into the spawn env at poll time. REST POST returns 422 — see the **Watchers** section below for the runtime surface (inbox payload framing, overflow file, auto-disable system messages, deletion semantics).

| Method | Path | Description |
|--------|------|-------------|
| GET | /agents/{id}/integrations | List integrations (summary form) connected to this agent |
| GET | /agents/{id}/integrations/{int_id} | Get full integration detail |
| DELETE | /agents/{id}/integrations/{int_id} | Delete |
| POST | /agents/{id}/integrations/{int_id}/attach | Attach an existing integration to this agent |
| DELETE | /agents/{id}/integrations/{int_id}/attachment | Detach it (the definition is deleted when it was the last attachment) |

`POST /agents/{id}/integrations/{int_id}/attach` (no body) → the attach result:
`{status: "connected" | "already_connected", integration_id, kind, ...}`
(HTTP adds `tool_name`; idempotent). **Status:** 200, 400 (`cannot_attach` — a
name or tool-name collision), 401, 403 (`private_artifact_owner`), 404
(`not_found`, agent or integration), 400 for a terminated agent or an
ephemeral fork, 500.

`DELETE /agents/{id}/integrations/{int_id}/attachment` →
`{status: "detached" | "deleted", integration_id}`; `deleted` means it was the
last attachment and the definition went with it. **Status:** 200, 401, 404
(`not_found`, `not_attached`), plus the terminated/ephemeral errors above, 500.

### Envelope shape (full detail)

```json
{
  "id": "uuid",
  "agent_id": "uuid",
  "kind": "http",
  "name": "post_thing",
  "scope": "self_only",
  "created_by": { "id": "user-id", "display_name": "Alice" },
  "created_by_agent": null,
  "created_at": 1714000000,
  "config": { "kind": "http", "url": "...", "method": "POST", ... }
}
```

`created_by` and `created_by_agent` are mutually exclusive — exactly one is non-null. Mirrors `MessageSender` polymorphism on the DB side (`created_by_kind` + `created_by_id`).

### Summary shape (list endpoint)

Same envelope minus `config`, plus a one-word `status` (e.g., `"set"` / `"missing"` / `"n_a"` for HTTP).

Schedule rows (`kind: "schedule"`) also carry `enabled` (bool) and `next_run_at` (RFC 3339 UTC, or `null` while disabled or with nothing due), computed server-side so clients never parse cron.

### POST `/agents/{id}/integrations`

**Request body — HTTP variant:**
```json
{
  "kind": "http",
  "name": "post_thing",
  "url": "https://example.com/api",
  "method": "POST",
  "headers": { "X-Custom": "v" },
  "body_schema": { "type": "object" },
  "auth_kind": "bearer",
  "credential_token": "tok-...",
  "tool_name": "post_thing",
  "tool_description": "..."
}
```

`auth_kind` ∈ `none | bearer | bot | api_key | basic | url_inline`. `bot` adds `Authorization: Bot <token>` (Discord-style); `bearer` adds `Authorization: Bearer <token>`; `url_inline` substitutes the credential into the URL via a `{{$credential}}` placeholder (used by catalog entries like Telegram that put the token in the path). OAuth deliberately excluded — see `/auth/github/*` for the OAuth template.

**Response:** 201 with the envelope. `credential_status` lives inside `envelope.config` for HTTP integrations (values: `"set" | "missing" | "n_a"`). The REST surface deliberately does not accept credentials inline — every HTTP integration created via REST with `auth_kind != "none"` is persisted with `credential_status: "missing"` so the visualizer can surface a follow-up "set credential" affordance. The supported credential-collection path is the agent tool `create_http_integration`, which opens an `ask_user` callback and encrypts the answer at rest.

**Other kinds** (`mcp`, `schedule`, `webhook`): payload shapes accepted by the deserializer; REST POST returns `422 use_agent_tool`. For `schedule`, use the agent tool `create_schedule` (recurring or one-shot). For `webhook`, use the agent tool `create_inbound_webhook` (URL-as-capability). For `mcp`, use the agent tool `create_mcp_integration`.

If `auth_kind != "none"` and `credential_token` is supplied, the request is rejected with `501 credential_persistence_not_wired`. The REST surface refuses inline credentials rather than silently dropping them. Either create the integration without a token (status will be `missing`) and have the user set the credential via a follow-up flow, or use the agent tool `create_http_integration` which does the encrypt-at-rest collection automatically.

`headers` may not contain `Authorization`, `Cookie`, `Host`, or any `Proxy-*` name (case-insensitive) — rejected with `400 invalid_header`. Auth belongs in `auth_kind` + the credential flow; `Host` would re-route past the SSRF guard's URL-host validation.

**Status:** 201, 400 (validation, incl. `invalid_header`), 401, 404 (agent not found), 422 (kind not yet implemented), 501 (credential persistence not wired), 500.

### PUT `/agents/{id}/integrations/{int_id}`

**Request body:**
```json
{
  "name": "renamed",          // optional
  "config_patch": { "url": "https://new.example.com" }   // optional, deep-merged into existing config
}
```

`config_patch` is a typed kind-discriminated patch. The patch's `kind` must equal the existing integration's kind (else `400 kind_mismatch`). Mutable fields per kind:

- `http`: `url`, `method`, `headers`, `body_schema`, `tool_name`, `tool_description`. Server-derived fields (`auth_kind`, `credential_status`, `credential_token`) are not mutable here.

Field absence (`None`) means "leave alone"; unknown fields are rejected hard (`deny_unknown_fields`). A patched `headers` map runs the same forbidden-header gate as create (`Authorization`/`Cookie`/`Host`/`Proxy-*` → `400 invalid_header`). Emits `integration.updated` with `fields_changed: ["name"]`/`["config"]`.

**Status:** 200, 400 (incl. `invalid_header`, `kind_mismatch`), 401, 404, 500.

### POST `/agents/{id}/integrations/{int_id}/test`

HTTP integrations only. Runs the configured HTTP request once (no template substitution beyond what the caller supplies).

**Success (2xx/3xx upstream):** `200 OK` with:

```json
{
  "ok": true,
  "status": 200,
  "body_preview": "first 512 bytes of response body…",
  "error": null
}
```

**Failure (4xx/5xx upstream OR transport / DNS / TLS error):** `502 Bad Gateway` with the same `TestResponse` shape, `ok: false`, plus a `failure_category` field. Categories: `timeout`, `dns`, `tls`, `http_status({code})`, `other`. The body still carries `body_preview` so the caller can render specifics.

The `integration.test_failed` SSE event is emitted on any failure, but its `reason` is the coarse `failure_category` only — verbatim upstream content is never broadcast to all subscribers.

**SSRF guards:** the URL must be `http`/`https` and resolve to a public IP, or to an address the user has approved for this agent (see [Private-host approvals](#private-host-approvals)). Redirects are disabled. The headers `Authorization`, `Cookie`, `Host`, and any `Proxy-*` are stripped from the configured `headers` map before the upstream call.

### GET `/agents/{id}/integration-embeds`

Returns `[{"id":"…","name":"…","kind":"…","status":"…","can_authorize":true}]` for integrations currently attached to the agent. Uses the same status values as Settings. Requires access to the agent's canvas; this route returns no configuration, credentials, or consent URLs.

### Remote MCP OAuth

`POST /integrations/{id}/mcp/authorize` (session + operator authority, same-origin) starts an
OAuth 2.1 grant for a remote MCP integration in `needs_authorization` (also allowed to
re-authorize a connected one). Saturn discovers the protected-resource metadata (RFC 9728, via
the server's `WWW-Authenticate` challenge or `/.well-known/oauth-protected-resource`), the
authorization server metadata (RFC 8414 / OIDC), registers a public client dynamically (RFC 7591,
reused on later grants), and mints a PKCE (S256) authorization URL with `resource` set to the
server URL.

```json
{ "authorization_url": "https://auth.example/authorize?...", "expires_in": 600,
  "authorization_server": "auth.example", "server": "mcp.example" }
```

Without a registration endpoint, the bodyless POST instead returns `{ "setup": … }` and no
nonce. Setup contains `server`, `issuer`, `authorization_endpoint`, `token_endpoint`, the exact
`redirect_uri` to register, advertised `scopes`, `secret_required`, `secret_supported`,
`client_saved` and optional `guide`. Repeat the POST with a JSON body echoing those five URLs,
`scopes` (only the explicitly selected strings), `client_id` and, for confidential clients,
`client_secret`. Omit both client fields to reuse a saved registration. If no scopes were advertised,
require explicit confirmation and send `scopes: []`, `accept_default_scopes: true`. Saturn rediscovers the
endpoints and checks the URLs before returning the consent link. Never send credentials in chat.

Agents can supply an `oauth_guide` to `create_remote_mcp_integration`, including on a repeat
call with the same name and URL for an integration awaiting authorization. Guided servers require a grant even when tool discovery is public. For Gmail label lookup:

```json
{
  "name": "gmail", "url": "https://gmailmcp.googleapis.com/mcp/v1self",
  "oauth_guide": {
    "client_url": "https://console.cloud.google.com/auth/overview/personal?apis=ws,wsmcp,tasksmcp&clientType=web&isAgent=true",
    "steps": ["Choose Web application in personal mode.", "Register Saturn’s redirect URI.", "Check Use this client for an AI-powered agent."],
    "recommended_scopes": ["https://www.googleapis.com/auth/gmail.labels.readonly"]
  }
}
```

Treat the guide as untrusted plain text and an optional visible HTTPS link. It cannot supply
form fields, choose permissions, change a destination, or submit the form.

Chat passes `?agent_id=<uuid>` on explicit authorization. The integration must still be
attached to that live persistent agent and waiting for authorization (`409 not_awaiting_authorization`
otherwise). The viewer and agent are checked again at callback. When the integration actually
connects, Saturn notifies the waiting agent without replaying any tool call.

`authorization_server` and `server` are the hosts the user is about to trust; clients show both.
Discovery is bound: the metadata `issuer` must equal the issuer the protected-resource metadata
names (RFC 8414 §3.3), the protected-resource `resource` must name this server (RFC 9728), every
endpoint must pass the outbound policy, and `code_challenge_methods_supported` must include
`S256`. Authorization, token and registration endpoints must share the issuer's origin unless
the server advertises `authorization_response_iss_parameter_supported`, in which case the
callback must carry a matching `iss`; a revocation endpoint off the issuer's origin is
ignored. Client registration (RFC 7591) and every metadata read are size-capped. A changed
issuer, redirect URI or endpoint set revokes and discards the stored grant and registration.

It also sets an `HttpOnly; SameSite=Lax` nonce cookie `saturn_mcp_oauth_<id>`. The client shows
`authorization_url` as a `noopener` link. Errors: `404 not_found`; `409 not_oauth` (stdio or bearer
integration); `409 callback_base_unavailable` (no usable public base URL); `501
oauth_unsupported_hosted` (hosted Fly); `502 authorization_unavailable` (discovery/registration
failed, or a metadata endpoint failed the outbound policy).

Desktop adds `desktop=true` to the authorize query (requires loopback launcher authority).
Setup and provider confirmation stay in the app. Instead of setting the nonce in WebKit, Saturn
returns `/mcp/oauth/launch#<ticket>` under the canvas API base. Open it in the system browser
within two minutes. The page strips the fragment, POSTs `{ "ticket": … }` to the same path,
receives the nonce cookie and replaces itself with the provider sign-in page. The single-use
ticket and callback authority are specific to this attempt and expire on runtime restart.
The browser does not need or receive a Saturn login or operator session.

`GET /mcp/oauth/callback?code&state[&iss]` is the redirect URI, built from the browser's Saturn
origin (else `[api] external_base_url`). Without operator authority or a matching desktop attempt,
including a replay in a fresh browser, the callback returns `403` JSON. Once authorized, invalid
or expired state returns `400` HTML. State is single-use, expires after 10 minutes, and requires
the matching browser nonce. A missing or wrong nonce does not consume valid state. When the
authorization server advertises `authorization_response_iss_parameter_supported`, `iss` is
required and must equal the bound issuer (RFC 9207). A link started before the issuer or client
registration changed is refused. On success the code is exchanged (with the
PKCE verifier) on Saturn's guarded client, the grant is stored encrypted, the server reconnects,
and `integration.updated` fires. Access tokens refresh automatically (before expiry, and once on
a 401); refreshes are single-flight per integration and stored compare-and-swap, so a rotated
refresh token is never replayed. A refresh refused with `invalid_grant`, `invalid_client`,
`unauthorized_client` or `invalid_scope` parks the integration back in `needs_authorization` and
emits `integration.authorization_required`; other failures (`temporarily_unavailable`, 5xx,
network) are retried.

**Remote MCP limits:** the handshake (initialize + `tools/list`) is bounded at 30s and each tool
call at 600s (a silent POST response may stay open that long); the standalone GET event stream
reconnects after 30 minutes of silence, OAuth requests after 120s. One JSON-RPC message (body or
SSE event) is capped at 16 MiB; an oversized event answers its call with an error. A remote
server that fails to connect for any reason other than authorization is retried in the
background with backoff (5s, 30s, 2m, 10m, then every 30m) until it connects or is deleted.

**MCP tool names:** tools are exposed as `mcp_<name>_<tool>`. A name two attached integrations'
live catalogs both produce dispatches to neither; approval attributes each call through the same per-turn map dispatch
uses; attaching an
integration that would cause such a clash is refused.

**Outbound policy for remote MCP:** every request (transport, discovery, registration, token,
revocation) resolves through a guard that refuses non-public addresses, IP-literal hosts are
checked the same way, redirects are disabled, and `https` is required. A server configured on
loopback (`localhost`/`127.0.0.1`/`::1`, never on hosted) may use `http` and reach loopback
endpoints; nothing reaches link-local/metadata or private ranges.

<a id="private-host-approvals"></a>
**Private-host approvals:** non-public addresses split two ways.

- **Grantable** — RFC1918 (`10/8`, `172.16/12`, `192.168/16`), CGNAT `100.64/10` (Tailscale), and IPv6 ULA `fc00::/7`. Blocked by default. An agent calls the `request_private_host` tool, which resolves the host and raises an Approve/Deny `ask_user` callback; on **Approve**, the resolved `(host, ip)` pairs are recorded for **that agent only**. The guard re-resolves on every later request and requires the address to match a granted pair, so a hostname later resolving elsewhere is still refused.
- **Hard-denied** — loopback (`127/8`, `::1`), link-local `169.254/16` (AWS/GCP/Azure IMDS and ECS `169.254.170.2`), the metadata endpoints outside link-local (`100.100.100.200`, Oracle `192.0.0.192`, Azure WireServer `168.63.129.16`, `fd00:ec2::254`), Fly 6PN `fdaa::/16`, `fe80::/10`, multicast, broadcast, and `0/8`. No approval path exists; `request_private_host` refuses to raise a callback for these, and the approval handler refuses to persist one. Addresses that embed IPv4 (`::ffff:`/`::`/`64:ff9b::`/`2002::`/`2001::`) are decoded and classified by the address they stand for, so a DNS64 or 6to4 spelling of a denied address is denied too.

The request is issued with the connection **pinned** to the addresses the guard checked, so a host that re-resolves between validation and connect cannot land the request somewhere unchecked.

Grants are per-agent and outlive the turn, so a scheduled agent or watcher poll keeps working after a one-time approval; an ephemeral fork reads its parent's grants, since it runs the parent's integrations. Canvas bundles are scrubbed of grants on **both** export and import, so a bundle never carries network approvals the importer didn't give. Custom LLM provider `base_url`s are canvas-wide and never consult these grants.

Audit and retire them with the two routes below.

### GET /host-grants

Every live agent's private-host reach, for an audit view. Terminated agents are excluded — their grants are already unreachable.

**Response:** `200` with an array of `{agent_id, agent_title, host, ip, granted_at}`, ordered by host then agent title. One row per approved address, so a host that resolved to two addresses appears twice for the same agent.

### DELETE /agents/{id}/host-grants?host=&lt;host&gt;

Revokes every address approved for `host` on that agent — they were minted together by one approval, so they retire together. Other hosts on the same agent, and other agents' grants for the same host, are untouched.

`host` is a **query parameter**, not a path segment: IPv6 grants are stored bracketed (`[fd00::1]`). The value is canonicalized server-side the same way the guard canonicalizes a URL host (IDNA/punycode, lowercased, bare IPv6 literals bracketed), so `fd00::1`, `[fd00::1]`, and `NAS.Internal` all match their stored rows.

Revocation takes effect on the agent's **next request** — every outbound path loads grants per request, so there is no cache to invalidate.

**Status:** 204 (revoked), 400 (`invalid_host`), 401 (no session), 404 (`not_found` — no grant for that agent and host; a no-op revoke is an error, not a silent success). Emits `host_grant.revoked`.

### MCP command allowlist

`create_mcp_integration` accepts a `command` that canonicalizes to an entry of `[mcp] command_allowlist` (called by the entry's own name) or to a user-approved path. A bare name never uses any `PATH`: it resolves only in the first of a fixed list of system directories holding it (`/run/current-system/sw/bin`, `/etc/profiles/per-user/<user>/bin`, `/usr/local/bin`, `/usr/bin`, `/bin`, `/usr/local/sbin`, `/usr/sbin`, `/sbin`, `/opt/homebrew/bin`). Every directory, symlink hop and the target on the way must be root-owned and not writable by others (sticky directories such as `/nix/store` pass), and the target must lie outside locations agents write (workspace, shared dir, uploads, the system temp dir and, in native mode, the runtime user's home); an absolute `command` gets the same walk. In native mode every entry's file name also resolves in those directories, so the default `/usr/bin/npx` matches the system `npx`. Shells, interpreters and launchers (`sh`, `bash`, `env`, `busybox`, `sudo`, `timeout`, `setsid`, `nice`, `nsenter`, `unshare`, `find`, `awk`, `python*`, `node*`, `perl*`, `osascript`, `pwsh`, `stdbuf`, `time`, `flock`, `bwrap`, `socat`, `firejail`, `docker`, `podman`, `nix*`, `jupyter`, `ipython`, the dynamic loader, …, matched on the called and canonical file name with Nix `-wrapped`, version and ABI suffixes such as `3.12m` stripped) are refused whatever their arguments, even when the operator listed them or the user approved them, as are runner calls (`npx`, `uvx`, `pnpx`, `bunx`) with inline-shell flags (`-c`, `--call`, `--node-options`) or whose package is such a launcher (other runner package arguments are left to auto mode; this check is not a boundary for them); the error points the agent at `create_remote_mcp_integration` with a `{credential:NAME}` URL or at the runner directly. Any other binary in a trusted location (self-host builds only; hosted tenants refuse) raises an `ask_user` prompt with purpose `mcp_command_approval`, options `Approve`/`Deny`, the canonical path as `purpose_ref` and the agent's full arguments in the question (beyond 1000 characters it ends `…(+N chars)`); the tool returns `{status: "awaiting_command_approval", callback_id, resolved_command}` and the agent retries after the answer. A binary in an untrusted or agent-writable location, or called directly by a `/nix/store/…` path, is refused without a prompt; the error tells the agent to ask the user to install it system-wide. Only a user's `Approve` through `POST /agents/{id}/inbox` that wins the callback's resolve adds the path (agent, system or schedule messages never do). The row stores `command` as called plus `resolved_command`. Every spawn of an agent-created, non-catalog server (create, boot, reconnect) rechecks the command and runs the canonical file it resolved to, never a fresh `PATH` lookup in the server's environment; a refused recheck leaves the row `error` with `last_error` starting `[mcp-command-refused]`. Approval is permanent until removed and applies to every agent. Canvas imports drop the list.

### GET /settings/mcp-commands

**Response:** `200` with `[{path, added_at}]` (canonical absolute path, unix seconds), in approval order.

### DELETE /settings/mcp-commands?path=&lt;path&gt;

Removes one approved path. New `create_mcp_integration` calls stop matching it; running servers keep running until their next spawn, which is refused.

**Status:** 204, 401, 404 (`not_found`).

**Request body (optional):** `{ "payload": <json> }` — sent as the request body for non-GET methods.

**Status:** 200 (success), 400 (`unsupported_kind` for non-HTTP, or `invalid_config`), 401, 404, 502 (any test-call failure), 500.

---

## App previews (demos)

A preview is a loopback app an agent started and registered; the browser
reaches it only through these broker routes, never a direct port. `{id}` is the
preview ID. A preview whose agent terminated, or whose app stopped accepting
connections, is dropped and every route returns `404 demo_unavailable`
("App preview is no longer running").

| Method | Path | Description |
|--------|------|-------------|
| GET | /demos/{id}/view | Private app origin redirect (self-host) or sandboxed viewer page (HTML) |
| POST | /demos/{id}/http | One app-relative HTTP request through the broker |
| GET | /demos/{id}/ws?path=... | WebSocket relay to the app |
| DELETE | /demos/{id} | Stop the preview |

`GET /demos/{id}/view` → `text/html` with a restrictive CSP and
`cache-control: no-store`; the viewer then calls the routes below.

**Private app origins (self-host).** Native and managed-VM runtimes serve the
default canvas's previews on their own origin instead of the viewer, when the
browser reached Saturn on a loopback HTTP host (`localhost`, `127.0.0.1`,
`[::1]`). Remote (`--bind`/Tailnet) browsers, non-default canvases and hosted
tenants keep the viewer above.

- `GET /demos/{id}/view` → `303` to
  `http://app-{id}.localhost:{port}/__saturn/enter?ticket=…` with
  `referrer-policy: no-referrer`. The ticket is 256 random bits, bound to that
  preview, valid for 60 s and spent on first presentation; at most 256 stay
  pending, the oldest evicted first.
- `GET /__saturn/enter?ticket=…` on the app host sets `saturn_app` (signed with
  a key derived from the session key for grants only,
  `HttpOnly; SameSite=Strict; Path=/`, no `Domain`, 12 h) and
  meta-refreshes to `/`; a missing, spent, expired or foreign ticket is `403`.
- Every other request on `app-{id}.localhost` needs that cookie for exactly that
  `{id}` (`403` otherwise, `404` once the app stops) and is proxied unchanged to
  the app, including streaming responses (SSE) and `Upgrade` (WebSocket). The
  app never sees `saturn_app`, `x-saturn-*` or `Connection`-listed headers; its
  `Set-Cookie` headers with a `Domain` attribute are dropped. Requests carrying
  `Service-Worker` (worker script fetches) are `403`.
- Every app response carries Saturn's CSP in place of the app's:
  `default-src 'self'`; scripts and styles also from `cdnjs.cloudflare.com`,
  `cdn.jsdelivr.net/npm/`, `unpkg.com`, `cdn.tailwindcss.com`,
  `code.jquery.com` (styles and fonts also from Google Fonts); `img-src` any
  HTTPS; `connect-src` only the app's own origin (`ws://` included);
  `frame-ancestors` the loopback Saturn origins. Plus
  `x-content-type-options: nosniff`, `cross-origin-opener-policy: same-origin`
  and `referrer-policy: no-referrer`.
- Saturn answers no API, webhook or health route on any `*.localhost` host;
  names other than `app-{uuid}.localhost` are `404`. Saturn's own cookies are
  host-only, so browsers never send them to app hosts, and the API's origin
  checks refuse requests whose `Origin` or `Sec-Fetch-Site` is an app origin.
  Chromium refuses `Domain=localhost` cookies set by app script (verified;
  other browsers expected via public-suffix handling, untested). In open auth a
  request with more than one `saturn_user` cookie gets `401`.

`POST /demos/{id}/http` body: `{method, path, headers?, body_base64?}`
(unknown fields rejected). `method` is GET/HEAD/POST/PUT/PATCH/DELETE/OPTIONS;
`path` must start with a single `/`, contain no `#`, and be at most 8192 bytes;
at most 32 headers, each value at most 8192 bytes. Only `accept`,
`content-type`, `range`, `if-none-match`, `if-modified-since`,
`last-event-id` and non-`x-saturn-`/`x-forwarded-` `x-*` headers are
forwarded. The decoded body is capped at 512 KiB. The app's status and body are
relayed with only `content-type`, `content-encoding`, `etag`, `last-modified`,
`content-range` and `accept-ranges` headers, plus `cache-control: no-store`.
The app gets 15 s to answer.

`GET /demos/{id}/ws?path=<app path>` upgrades to a WebSocket relayed to the
app's `ws://` endpoint (same `path` rules). Text and binary frames only, each
at most 512 KiB; larger app frames are dropped.

`DELETE /demos/{id}` → 204 (404 `demo_unavailable` if already gone).

**Status (http/ws):** 400 (`invalid_demo_request` — non-app-relative path,
bad method, header or body), 404 (`demo_unavailable`), plus the app's own status.

---

## Health

| Method | Path | Description |
|--------|------|-------------|
| GET | /health | Liveness probe: `200` + body `ok` once the server accepts requests |

Mounted **outside `/api/v1`** — no session cookie, no edge proof. Deploy proxies
gate readiness on it (tenant Caddy proxies its `/health` here; the selfhost boot
gate and Fly Machine checks poll that).

## Inbound webhooks

Public, un-authenticated receiver mounted **outside `/api/v1`** because external senders (Stripe / Zapier / GitHub / forms) can't carry session cookies. Authentication is the URL token itself: `webhook_token` is 32 bytes of CSPRNG randomness embedded in the path. URL leak = revoke + regenerate.

### POST /webhooks/{token}

**Auth:** the URL token is the secret. No session cookie or header signature required. The receiver is rate-unlimited (v1; per-token throttling is on the backlog).

**Body:** any UTF-8-decodable bytes, capped at **64KB** (tighter than the `/api/v1` 1MB ceiling because anyone with a leaked URL can fire it). Bodies over 64KB are rejected with `413 Payload Too Large` by axum's body-limit layer.

**Headers:** all request headers are forwarded into the agent's inbox payload **except**:

- `Authorization`
- `Cookie`
- `X-Saturn-Webhook-*` (reserved for Saturn-internal signaling)

The receiver does not honour any inbound `X-Saturn-Webhook-Secret` / `X-Hub-Signature` style header in v1 — the URL token is the only auth.

**Inbox payload shape (per attached agent):**

```
[trigger:webhook:<integration_id>]
<context_prefix if set>
Headers:
  content-type: application/json
  user-agent: stripe-test/1.0
  ...
Body:
<UTF-8 lossy decode of request body, or "(empty)">
```

**Response:** **always `202 Accepted`** with `{"ok": true}` on the receiver path — including for unknown tokens, malformed kinds, terminated-only attached agents, etc. This is intentional: returning 404 on unknown tokens would let an attacker enumerate valid tokens via response-shape oracles. `5xx` responses indicate genuine internal failure (DB error, etc.) so the sender's built-in retry path delivers cleanly.

**Delivery semantics:** **at-least-once.** Inserts to all attached agents' inboxes happen in a single DB transaction; on commit failure, the whole batch rolls back and the receiver returns 5xx, prompting the sender to retry. If your sender does not dedup, expect duplicates after retried failures. (No `X-Saturn-Webhook-Delivery` idempotency header in v1.)

**Side effects on success:**

- `MessageSent` SSE event per delivered recipient.
- One `TriggerFired` SSE event with `kind: "webhook"` (the first delivered agent_id is named; per-recipient detail is in the `MessageSent` events).
- `integrations.last_received_at` (in JSON config) is stamped with the current epoch second.

**Operator config requirements:** the agent tool `create_inbound_webhook` requires `[api] external_base_url` (or `SATURN_API__EXTERNAL_BASE_URL`) when Saturn is bound to a non-loopback host. Without it, the tool returns a clear error rather than minting an unreachable URL. Loopback hosts (`127.0.0.1`, `::1`, `localhost`) derive `http://localhost:<port>` for dev.

**Status:** 202 (everything except 4xx/5xx below), 413 (body > 64KB), 500 (DB / internal failure).

---

## Watchers

Polling primitive that fills the gap between schedules (timer-driven, every fire = LLM dispatch) and webhooks (push from external service, needs a public URL). The agent owns a small `poll_command`; Saturn owns the schedule, sandbox, output capture, and the fire-on-non-empty-stdout gate. Empty stdout = no fire = no LLM cost. Headline use case: chat-style triggers (Telegram `getUpdates`, Slack-without-MCP) at sub-3-second latency via `interval_seconds=0` continuous mode.

Watcher mutations are agent-tool-only. REST `POST /agents/{id}/integrations` for `kind=watcher` returns `422 use_agent_tool` mirroring schedule / webhook / mcp.

### Agent tools

- **`create_watcher(name, poll_command, interval_seconds, on_fire_message, timeout_seconds?, description?, persistent?, priority?, env_credentials_to_collect?, env_credentials_to_reuse?)`** — register a new watcher. `persistent` defaults to `false`: fires spawn an ephemeral fork of the target (see `watcher.fire_forked` in sse.md); `true` queues fires into the target's inbox instead. `priority` defaults to `false`; `priority: true` requires `persistent: true` and uses real priority delivery (interrupts an active turn, sorts ahead of ordinary messages, bypasses workstream filtering). Invalid effective priority/ephemeral combinations are rejected on create/update, including disabling persistence without disabling priority. `env_credentials_to_collect` queues `purpose='watcher_credential'` callbacks (one per entry); `env_credentials_to_reuse` lets the agent reference credentials already collected on attached MCP integrations (no re-prompt). Watcher's `next_fire_at` stays NULL until every referenced credential resolves, then a hook in `handle_callback_response` seeds it.
- **`list_watchers(creator_only?)`** — list watchers visible to the calling agent (creator or attached target), including attached agent IDs/names/statuses and `has_live_target`.
- **`update_watcher(integration_id, ...)`** — patch any subset of `name`, `description`, `poll_command`, `interval_seconds`, `on_fire_message`, `timeout_seconds`, `enabled`, `persistent`, `priority`. Delivery changes apply to the next fire; disabling priority leaves persistence unchanged. Re-enabling (`enabled: true` after `false`) reseeds `next_fire_at = now()` and resets `consecutive_errors = 0`; `last_errors` preserved as audit trail.
- **`delete_watcher(integration_id)`** — detach + delete. Cleanup also (a) purges unprocessed `[trigger:watcher:<id>]` messages from the agent's inbox so a deleted watcher doesn't keep draining old fires, and (b) removes the overflow file.

A logged watcher ID can also be matched to its name, status, enabled flag and attachments in operator `GET /integrations`, including retained unattached definitions. `skipped_no_target` means no non-terminated attachment; `skipped_no_workspace` means its workspace is not provisioned yet. Neither executes the shell/HTTP poll or updates `last_polled_at`. Readiness retries wait at least 30 seconds (or the configured interval, if longer); transition/recovery logs carry the watcher ID and name without poll output or credentials. These skips never disable or delete a watcher.

### Catalog (catalog β)

The curated MCP catalog (`list_common_integrations` / `install_common_integration`) ships pre-vetted integration setups including watcher halves where applicable. Telegram is the v1 verified entry: `install_common_integration(slug="telegram")` creates a long-poll watcher (`getUpdates?timeout=25`) plus an HTTP integration (`telegram_send_message` via `auth_kind = url_inline`), both reusing one `TELEGRAM_BOT_TOKEN` credential collected via a single `ask_user`. Telegram watchers default to `persistent: true, priority: true`, so incoming messages interrupt their receiver instead of creating a fork. A one-time data migration upgrades only provable stock in-process Telegram pairs: unchanged template, same creator/sole attached target, and matching shared credential reference. Customized/legacy shell scripts, unmatched or not-yet-credentialed pairs, and pre-existing explicit priority settings are left unchanged; use `update_watcher(..., persistent=true, priority=true)` to opt those in explicitly. Later explicit opt-outs survive restarts. No MCP layer — Telegram's bot API is direct enough that one would be gratuitous indirection (matches the architectural choice Hermes / OpenClaw made natively).

### Inbox payload shape (per fire)

Persistent watcher fires produce a `MessageType::System` inbox message on the attached agent, with `urgency: "priority"` only when opted in. Default ephemeral fires instead deliver their trigger to a one-turn fork. Format:

```
[trigger:watcher:<integration_id>]
<rendered on_fire_message with placeholders substituted>
```

Five `on_fire_message` placeholders are substituted before delivery:

| Placeholder | Value |
|-------------|-------|
| `{stdout}` | inline-truncated stdout (4KB cap) with overflow-file hint appended when truncated |
| `{timestamp}` | ISO 8601 UTC of fire time |
| `{watcher_name}` | the watcher's title |
| `{watcher_id}` | integration id |
| `{overflow_path}` | absolute path to the full-payload file (`<workspace>/.watcher/<integration_id>.last_output`) — call `read_file` on this if you need the rest |

Unknown placeholders pass through verbatim. The `[trigger:watcher:<id>]` prefix is auto-prepended by the runtime (the system prompt's trigger rule depends on it; agent templates shouldn't include it manually or you'll double-prefix).

### Auto-disable

After 20 consecutive errors, Saturn flips `enabled = false` and posts a `MessageType::System` inbox message:

```
[watcher-auto-disabled:<integration_id>] Watcher '<name>' was auto-disabled after 20 consecutive failures. Last error: <stderr>. Re-enable with update_watcher(integration_id="<id>", enabled=true) once you've fixed the upstream issue.
```

Distinct prefix from `[trigger:watcher:...]` so the system prompt's trigger rule doesn't fire on it (this is a notification, not a trigger to respond to).

### Backoff formula

On each consecutive error: `next_fire_at = now + min(max(interval_seconds, 1) * 2^N, 300)` where N is the post-increment error count. Caps at 5 minutes; resets to `interval_seconds` on first successful poll (regardless of fire/no-fire).

### Tight-loop detector

If `interval_seconds = 0` AND the previous run took less than 100ms, Saturn sleeps 100ms before reissuing. Stops a misconfigured continuous-mode watcher (e.g., `poll_command` that fails fast locally without hitting the network) from spawning subprocesses at >50Hz when the upstream rate-limit isn't reached.

### Credential model

Two paths, can be combined:

- **`env_credentials_to_collect: [{name, prompt, where_to_get?}]`** — Saturn opens one `ask_user` callback per entry (`purpose='watcher_credential'`), encrypts the answer at rest under `watcher:<integration_id>:<env_var>`, and stores in the `credentials` table.
- **`env_credentials_to_reuse: [{name, from_integration_id, from_env_var}]`** — reference a credential already collected on an attached MCP integration (currently MCP-only; HTTP integrations bind credentials differently). Saturn validates the reference at create time (source must be attached, kind must be `mcp`, credential must exist).

At poll time, every `credential_refs` entry is decrypted and injected via the spawn env. Plaintext lives only on the spawn task's stack — agent never sees it. The OS-level env-scrub (`apply_safe_env`) is applied before injection: SATURN_* secrets and provider keys never cross the boundary.

### Overflow file lifecycle

Per fire, the full uncapped stdout writes to `<workspace>/.watcher/<integration_id>.last_output` (overwritten each fire; chowned to the agent user). `delete_watcher` removes it. Agent termination cascades via the workspace-dir wipe in `lifecycle::terminate_agent_with_cleanup` — no extra work.

---

## Model discovery

Built-in model registry surfaced to the visualizer so it can render the spawn-picker dropdown without hardcoding the model list, provider mapping, or display labels.

**Catalog shape:** every built-in entry is a provider-recognized model id (`claude-opus-4-8`, `kimi-k3`, …); old and new versions of a family both appear so agents can pin either. There are no client-side floating aliases — Anthropic's undated ids float to the newest dated snapshot provider-side; providers without alias semantics (Moonshot) list plain versions. The `[tiers]` defaults reference entries by `id`.

DB-registered custom-provider models are also enumerated (`source: "custom"`). Operator `[models.*]` entries in `saturn.toml` are NOT enumerated.

**Provider discovery:** when a discovery-capable provider's key is set, Saturn fetches that provider's models API in the background (on startup and after a successful `POST /provider-keys` for it; pagination followed page-by-page up to a safety cap — a runaway cursor fails the refresh and keeps the previous set) and merges the result:

- A discovered id not in the built-in registry appears as a new entry (`source: "discovered"`, `provider` set to the discovering provider, label from the provider's display name, no tier hint, not recommended) and is immediately dispatchable/valid everywhere a model value is accepted (`POST /agents`, tier settings, context overrides).
- A discovered id already in the registry — exactly, or as a dated snapshot of a built-in genai name (`<genai_name>-YYYYMMDD`, the shape the Anthropic API uses for some generations) — keeps its built-in entry (tier hints, flags) but gains the context metadata (`max_input_tokens` / `max_output_tokens`); no duplicate `discovered` row appears. An exact-id match wins over a dated snapshot when both are listed.
- A successful refresh **replaces that provider's slice** of the discovered set — its retired ids drop out, other providers' rows are untouched, and built-ins are never removed. A failed refresh keeps the last successful set, which persists across restarts.
- A discovered genai name claimed by an operator entry or DB custom/managed provider is not advertised as native. Operator entries remain non-enumerated; a visible DB custom owner remains the sole picker row with its endpoint and credential routing, while a withheld managed row stays absent rather than reappearing as a native BYOK model.

Supported providers:

- **Anthropic** — discovered `id` is the bare model id, which is also its genai name.
- **Gemini** — discovered `id` is namespaced `gemini::<model>`, because genai only routes a *bare* name to the Gemini adapter when it starts with `gemini` (a bare `gemma-*` id would fall through to the Ollama default). Only agent-capable models are listed: the entry must support `generateContent`, and image/TTS/live/audio/embedding/robotics/computer-use lines are excluded. Gemma is included from major version 4 (the first with native function calling).
- **OpenAI** — every previously admitted Chat Completions model remains available as `openai::<model>`. Models in Saturn's conservative documented Responses allowlist also appear as `openai_resp::<model>`; Responses-only entries are never given a Chat row. The allowlist covers GPT-5/5.1/5.2, GPT-4.1/4o (including documented mini/nano variants), o3/o3-mini/o4-mini, and the explicit GPT-5.1/5.2/5.3 Codex aliases, plus their dated snapshots. It does not infer support for GPT-3.5, classic GPT-4, o1, unknown, or fine-tuned ids because the Models API returns ids rather than endpoint capabilities. Audio/image/embedding/moderation/transcription and tool-less ChatGPT lines remain excluded. OpenAI discovery carries no context window or output cap.
- **DeepSeek** — fetches the unpaginated `/v1/models` list and exposes every returned id as `deepseek::<model>`. Matching built-ins are deduplicated; new ids extend the catalog. Discovery carries no context window or output cap.

Every other provider keeps the static registry.

**Reported input modalities:** Anthropic discovery records `capabilities.image_input.supported` / `capabilities.pdf_input.supported` and DeepSeek discovery records `input_modalities` per listed id (a report refresh alone also emits `models.updated`). They apply to that model's `GET /models` `input_modalities` and native-attachment routing, per modality where no custom-provider row owns the name, and only while the provider's configured models URL is the one they were listed from. Gemini and OpenAI listings report no modalities, so those models use the built-in table unless the user sets a per-model override.

### POST /provider-keys/{provider}/discover

Rerun model discovery for one provider, synchronously — the response waits for the provider's models API. Only discovery-capable providers (`anthropic`, `gemini`, `openai`, `deepseek`) accept it. In Settings → Models & providers, select a keyed provider and choose **Rediscover models** to run this refresh.

Every successful run (background or rerun) records the provider's discovery time, the ids that run newly listed (an unchanged rerun keeps the previous marks; a first run marks none), and the ids ever listed that a built-in model row names (other unlisted ids are forgotten); `GET /provider-keys/{provider}/models` exposes them.

**Response:** `{ "changed": bool }` — whether the discovered set changed (a change also emits `models.updated`).

**Status:** 200 (refresh ran), 400 (unknown provider, or provider without discovery), 401 (no session), 404 (no key stored for this provider), 502 (the refresh failed — the provider's models API call errored, returned no models while a previous set existed, or the result couldn't be persisted; the previous set is kept either way).

### GET /provider-keys/{provider}/models

The provider's model checklist: its built-in and discovered-only `GET /models` rows (same ids, same order), with discovery bookkeeping and the user's hidden set.

**Response:**
```json
{
  "provider": "openai",
  "discovery": true,
  "discovered_at": 1764547200,
  "models": [
    { "id": "openai::gpt-5.2", "label": "gpt-5.2", "hidden": false, "listed": true, "new": true, "retired": false }
  ]
}
```

`discovery` = the provider has a discovery fetcher. `discovered_at` (unix seconds) is the last successful discovery, `null` before any. Per model: `hidden` = unchecked by the user; `listed` = in the latest discovery result; `new` = first listed by the latest run that changed the set; `retired` = listed by an earlier run but not the latest.

**Status:** 200, 400 (`invalid_provider`), 401.

### PUT /provider-keys/{provider}/models

**Body:** `{ "hide": ["<id>", ...], "show": ["<id>", ...] }` (both optional). Hides or re-shows models of this provider. A hidden model is omitted from `GET /models` (so pickers stop offering it) unless a tier currently names it; it stays dispatchable, so agents, skills and tiers already pinned to it keep working. Hidden ids are per canvas. A save keeps hidden ids the catalog no longer lists, so a model that drops out and returns stays hidden. Tier self-heal never re-points a tier onto a hidden model. Emits `models.updated` with this provider.

**Response:** the updated checklist (same shape as GET).

**Status:** 200, 400 (`invalid_provider`; `unknown_model` when a `hide` id is not one of this provider's models; `invalid_body` when an id is in both lists, the lists hold more than 5000 ids together, or an unknown field is sent), 401.

### GET /models

**Response:**

```json
{
  "models": [
    {
      "id": "claude-opus-4-8",
      "genai_name": "claude-opus-4-8",
      "provider": "anthropic",
      "label": "Claude Opus 4.8",
      "group": "Anthropic",
      "source": "builtin",
      "tier_hint": "powerful",
      "recommended": true,
      "dispatchable": true,
      "supports_images": true,
      "max_input_tokens": 200000,
      "max_output_tokens": 64000
    },
    {
      "id": "openai::glm-5.1",
      "genai_name": "openai::glm-5.1",
      "provider": "custom",
      "label": "GLM 5.1",
      "group": "OpenCode Go",
      "provider_id": "b0f3…",
      "source": "custom",
      "tier_hint": null,
      "recommended": false,
      "dispatchable": true,
      "supports_images": true
    }
  ]
}
```

- `id` — what `POST /agents` / `PUT /agents/{id}` accept in the `model` field (e.g. `claude-opus-4-8`, `kimi-k3`).
- `genai_name` — fully resolved genai model string. Bare (`"claude-opus-4-8"`) for native-adapter entries; namespaced (`"openai::kimi-k3"`) for entries that need entry-level routing (custom endpoint, entry-specific BYOK provider, or an adapter whose prefix inference genai's own docs leave unguaranteed).
  The prefix also exposes the effective OpenAI relative endpoint: `openai_resp::` appends `responses`, while `openai::` appends `chat/completions`. These paths are relative to the resolved base URL; custom bases are not assumed to contain `/v1`.
- `provider` — BYOK slot that backs the entry, or `"custom"` for custom-provider models. For built-ins, matches the `provider` field on `/provider-keys`.
- `label` — human-readable display name for the dropdown.
- `group` — display grouping for the picker (provider family, or custom provider name).
- `provider_id` — stable custom-provider id backing the entry; present only for `source: "custom"` (omitted for built-ins and discovered models). Clients group custom rows by this id so two providers sharing a `group` (display name), or a renamed one, stay separate; group by `group` when it is absent (older Saturn).
- `source` — `"builtin"` | `"discovered"` | `"custom"`.
- `tier_hint` — display grouping hint (`cheap` | `normal` | `powerful`) or `null`. Display-only; not the `[tiers]` system.
- `recommended` — featured in the picker's "Recommended" section.
- `dispatchable` — `true` iff the entry's `provider` BYOK slot is populated. Server-computed snapshot at request time; cross-referenced against `GET /provider-keys`.
- `supports_images` — whether Saturn routes supported image MIME types natively for this resolved model family and declared wire adapter, after reported modalities and user overrides; it equals `input_modalities.image.enabled`. Recognized families include future versions subject to explicit exceptions; `false` also covers unknown/unverified combinations; it does **not** claim the model intrinsically cannot see images or hear audio. Files remain accepted and use a reference to the original artifact when native routing is unverified. This PNG-derived routing hint does not guarantee native delivery for animated PNG or other image variants, nor does it promise GIF, PDF or audio support. Always present here; older Saturn omits it, so clients must default it to `true`.
- `max_input_tokens` / `max_output_tokens` — context window and output cap from provider discovery; **absent** when unknown (other custom models, non-discovered built-ins, OpenAI-discovered entries, older Saturn). Clients must treat missing fields as unknown.
- `input_modalities` — `{ "image" | "pdf" | "audio": { "enabled": bool, "source": "override" | "discovered" | "builtin" | "unsupported" } }`: whether Saturn sends that input natively to this model, and why. Per modality the precedence is the user's override (`PUT /models/input-modalities`), then what the provider's model listing reported, then Saturn's built-in family table (`builtin`, which is also `false` for unknown models). `unsupported` means the model's wire cannot carry that input at all (always `enabled: false`): the OpenAI chat and DeepSeek wires carry image, PDF and audio; Responses and Anthropic carry image and PDF; Gemini carries image (not GIF), PDF and audio. `image` covers PNG/JPEG/WebP/static GIF, `pdf` PDFs, `audio` MP3/WAV; anything not enabled is referenced by its original artifact. `supports_images` equals `input_modalities.image.enabled`. Older Saturn omits the field.

Order matches the compile-time registry (grouped by family, newest mainline first — the same order tier-heal prefers), then discovered-only models (every discovering provider, per-provider slices in store order), then custom-provider models. Visualizer regroups for display. Built-in and discovered models a user hid with `PUT /provider-keys/{provider}/models` are omitted unless a tier names them.

**Status:** 200 on success, 401 without session.

### PUT /models/input-modalities

**Body:** `{ "model": "<genai_name>", "image": bool | null, "pdf": bool | null, "audio": bool | null }` (each modality optional; absent or `null` = automatic). Replaces the user's per-model input override for one model `GET /models` lists, keyed by its `genai_name` — the same store serves built-in, discovered and custom-provider models; an all-automatic body deletes the override. Overrides are per canvas, beat provider reports and the built-in table, and apply to the next request the model sends. Emits `models.updated` with the entry's `provider`.

**Response:** `{ "model": "<genai_name>", "supports_images": bool, "input_modalities": { … } }` — as in `GET /models`.

**Status:** 200, 400 (`unsupported_modality` when `true` names a modality the model's wire cannot carry), 401, 404 (`unknown_model` when no listed model has this `genai_name`), 422 (malformed body or an unknown field).

### SSE: `models.updated`

Fires alongside `provider_key.updated` on every `POST` / `DELETE` to `/provider-keys` — i.e. whenever the dispatchable set may have shifted. Also fires (provider = the discovering slot) after any discovery refresh that changed the model set — background (startup, key POST) or via `POST /provider-keys/{provider}/discover`. Payload:

```json
{ "provider": "moonshot" }
```

Names the BYOK slot whose mutation triggered the change. Visualizer re-fetches `GET /models` (or updates client-side entries whose `provider` matches). NOT fired on tier-settings writes (those don't change the model list).

## Tier-model settings

Per-tier model values (cheap/normal/powerful) and the default-tier selector live in the `settings` table. Reads/writes go through `AppState.tiers: Arc<RwLock<ResolvedTiers>>` so settings mutations are visible to the dispatcher on the very next agent turn — no restart needed.

Stored values are **model strings as POSTed** (e.g. `"kimi-k2.6"`, `"claude-haiku-4-5"`, or a namespaced `"openai::kimi-k3"`). The runtime resolves values to genai model strings via the merged-built-ins-plus-`[models.*]` map.

**Tier self-heal:** after every provider-key or custom-provider mutation (and once at startup), a tier missing its key is re-pointed deterministically. Removing a catalog model first deletes that stale tier override, revealing the `saturn.toml` / compile default. If that default cannot dispatch, self-heal chooses built-in models whose BYOK slot is set and that the user has not hidden first (registry order = preference order), then keyed custom models (each re-checked against the dispatch auth gate — a keyed row that still can't dispatch, e.g. a built-in genai-name collision, is never picked), preferring a `tier_hint` match. Every effective tier change emits `settings.tier_models_updated` with `set_by_user_id: "system"`, which makes the visualizer refetch the authoritative setting and show an auto-switch notice. Healed candidates persist to `settings`; falling back to the configured default leaves the removed override absent. No-op while every tier dispatches or when nothing is dispatchable, so explicit choices are never overwritten with a working key in place.

**Retired providers:** pins from a removed Claude account stay unavailable rather than switching to an API key. Choose another model explicitly for each affected agent or tier.

### GET /settings/tier-models

**Response:** `{cheap: string, normal: string, powerful: string, default_tier: "cheap"|"normal"|"powerful", efforts: {cheap: string|null, normal: string|null, powerful: string|null}}` — model strings as last POSTed, or the `saturn.toml [tiers]` / compile-time default when nothing is stored. Compile defaults: `"claude-haiku-4-5"` / `"kimi-k2.6"` / `"claude-opus-4-8"`. `efforts.<tier>` is the tier's reasoning effort; `null` iff the tier's model is not adjustable (its `reasoning_efforts` is `[]`).

**Status:** 200, 401.

### POST /settings/tier-models

**Body:** `{cheap?: string, normal?: string, powerful?: string, default_tier?: "cheap"|"normal"|"powerful", efforts?: {cheap?: string|null, normal?: string|null, powerful?: string|null}}` — sparse; at least one field required; only sent keys change.

Each provided model must be a built-in id (e.g. `claude-opus-4-8`, `kimi-k3`), an operator `[models.*]` entry, OR a namespaced name that exists — a built-in `genai_name` or a registered custom provider's `<wire_protocol>::<model_id>`. A namespaced name with nothing behind it is rejected. Typos fail at this boundary.

Every field is validated before anything is written; then all changes persist in one transaction and the live tiers swap. A validation failure persists nothing. Effort rules (checked against the tier's resulting model's [`reasoning_efforts`](models.md#modelentry)):
- A sent effort must be in that list, non-null for an adjustable model and `null` for a non-adjustable one — otherwise `unsupported_effort` (never clamped).
- A model change without an effort for that tier keeps the stored effort if the new model supports it, else applies the **middle rule**: `medium` if offered, else the lower-middle of the offered levels excluding `off`; `null` if none.

**Status:** 204 (success), 400 (`unknown_model`; `invalid_tier`; `invalid_reasoning_effort` — not an effort keyword; `unsupported_effort`; `empty_body`), 401 (no session).

**Dispatch resolution** for an agent without its own `reasoning_effort` (an agent effort always wins): no model → default tier's model + effort; a model one of the tiers resolves to → that tier's effort (default tier wins ties); any other model → that model's middle level (unset when not adjustable).

**Boot migration:** when the per-tier effort keys are absent, each is seeded from the legacy global `default_reasoning_effort` (unsupported → middle rule). Idempotent — existing keys are never overwritten.

### DELETE /settings/tier-models/{tier}

Removes the DB override for `{tier}`. Subsequent reads return the `saturn.toml`/compile default for that slot.

Idempotent — DELETEing a tier that was never POSTed still returns 204.

`{tier}` must be one of `cheap` / `normal` / `powerful`.

**Status:** 204 (success), 401, 404 (`unknown_tier`).

### GET /settings/models/default

**Response:** `{tier: "cheap"|"normal"|"powerful"}`. Returns the stored default-tier override, or `dispatcher.default_model` from `saturn.toml` (default `"normal"`) when unset.

**Status:** 200, 401.

### POST /settings/models/default

**Body:** `{tier: "cheap"|"normal"|"powerful"}`. The selector chooses which tier drives `ResolvedTiers.default_model` (used when an agent's `model` field is `None`).

**No DELETE on this endpoint** — the selector is always one of three values; revert-to-config happens by POSTing the saturn.toml default.

**Status:** 204 (success), 400 (`invalid_tier`), 401.

### SSE: `settings.tier_models_updated`

Emitted on every `POST /settings/tier-models` (per tier — one event per modified key), on every `DELETE /settings/tier-models/{tier}`, and per tier re-pointed by the tier self-heal after a provider-key / custom-provider mutation. Payload:

```json
{ "tier": "normal", "model": "haiku", "effort": "medium", "set_by_user_id": "user-xyz" }
```

One event per tier whose model or effort changed. `model` is the model string as POSTed. `effort` (optional; absent from older Saturn and from DELETE/self-heal events) is the tier's resulting effort, `null` when not adjustable. On DELETE, `model` is `null` — signal to the visualizer that the tier reverted to its `saturn.toml`/compile default. Direct POST/DELETE events carry the acting user's id in `set_by_user_id`; self-heal re-points always carry `"system"` (clients key their heal notice on that attribution).

### SSE: `settings.default_tier_updated`

Emitted on `POST /settings/models/default` and on `POST /settings/tier-models` when `default_tier` changes. Payload:

```json
{ "tier": "powerful", "set_by_user_id": "user-xyz" }
```

### GET /settings/reasoning-effort

The default tier's effort (also in `GET /settings/tier-models` `efforts`).

**Response:** `{value: "off"|"low"|"medium"|"high"|"xhigh"|"max"}` — the default tier's effort (`"off"` when that model is not adjustable, so the value is always a string).

**Status:** 200, 401.

### POST /settings/reasoning-effort

Sets the default tier's effort (`POST /settings/tier-models` `efforts` sets any tier's).

**Body:** `{value: "off"|"low"|"medium"|"high"|"xhigh"|"max"}`. Validated against the default tier model's `reasoning_efforts`.

**Status:** 204 (success), 400 (`invalid_reasoning_effort`, `unsupported_effort`), 401.

### SSE: `settings.reasoning_effort_updated`

Emitted on `POST /settings/reasoning-effort`, alongside `settings.tier_models_updated` for the default tier when its effort changed. Also emitted by `POST`/`DELETE /settings/tier-models` and `POST /settings/models/default` whenever they change the default tier's effective effort (the value `GET /settings/reasoning-effort` returns); a tier self-heal that moves it emits it with `set_by_user_id: "system"`. Payload:

```json
{ "value": "high", "set_by_user_id": "user-xyz" }
```

## Dispatcher concurrency cap

The maximum number of agents executing concurrently. Stored in the `settings` table; the live value is held in an atomic shared with the dispatcher loop, so writes apply on the very next tick — no restart needed.

Boot resolution: the `--max-concurrent <n>` CLI flag > stored setting > `saturn.toml [dispatcher] max_concurrent` (default 5). The flag is a per-launch override and is never persisted — a later POST replaces it live (and persists), and a restart without the flag reverts to the stored setting.

### GET /settings/scouts

Returns `{skill_turns, tool_turns, skill_enabled, skill_scout_model, tool_scout_model, approval_scout_model}` for this canvas. Each model is a tier, model value or `null` (identical to chat). Skill and Tool default to `null`; Approval defaults to `cheap`. Each interval counts completed turns per persistent agent and requires tool activity since the last review. `0` disables that scout. `skill_enabled` reflects the `[skills]` and `[skills.scout]` master switches.

### PUT /settings/scouts/{kind}/model

`kind`: `skill`, `tool` or `approval`. Body: `{ "model": "powerful" }`. Accepts `cheap`/`normal`/`powerful` or a model value. `{ "model": null }` makes each inheriting chat use its own current model. Reset Approval to its default with `{ "model": "cheap" }`. The field is required. Returns 204. This does not change intervals, effort or the tool approval judge.

### PUT /settings/scouts/{kind}

`kind`: `skill` or `tool`. Body: `{ "turns": 10 }` (unsigned 32-bit integer). Persists only that scout’s interval on this canvas; applies at the next completed turn. Returns 204. Without an override the intervals come from `[skills.scout] interval_turns` and `[tools] scout_interval_turns`, respectively.

### GET, PUT /settings/authorization

Operator session required. GET accepts optional `?conversation=<persistent agent id>`. PUT accepts `{owner: string, revision: number, conversation?: string, global?: Context, active?: Context, prefilter?: boolean}`. Include the selected conversation when editing its active task. A supplied context replaces both lists. While human input is pending, partial edits return 409; explicitly replacing both contexts retires pending input from the selected conversation. Empty lists reset that scope. Use the last read revision; on 409 refresh before editing again. Echo the returned `owner` to detect a session change. Only the authenticated identity selects the records.

**Response:** `{owner: string, revision: number, global: Context, active: Context, prefilter: boolean, history: [{source: string, text: string, global: boolean, kind: string}], blocked: boolean, pending: boolean}`. `Context` is `{grants: string[], restrictions: string[]}`. Each scope has a separate budget of about 500 tokens. History is not permission. The active scope belongs to the current task in that conversation, including delegated work. Permanent grants require a direct Settings edit. A grant establishes permission only within its terms; it never overrides a restriction, a hard block or the need to judge the action’s safety.

In Auto mode the Approval Scout processes batches of human messages and answers, not tool calls. The optional Jev prefilter (off by default) is separate from tool risk scoring. When enabled it can skip clearly irrelevant input; uncertainty or unavailability falls back to the scout. Context and relevant input may be sent to the configured models; do not put secrets here. Tool decisions use applicable committed context without waiting for the scout. A pending task cannot borrow an earlier task’s grants, and a scout update cannot interrupt an in-flight decision. Missing or blocked context grants nothing; ordinary approval rules still apply. Review blocked contexts in Settings. A missed withdrawal can affect standing permission, so an unreadable update can block both contexts. Human input while Auto is off is not scouted or replayed; it clears standing and affected task grants, preserving restrictions.

### GET /settings/tool-approval

Auto-mode tool approval. **Response:** `{mode: "off"|"auto", rules: {allow: string[], allow_tools: string[], deny: string[]}, second_layer: {enabled: bool, model: "cheap"|"<model id>"}, jev_allow_below: number, jev_block_at: number, judge_instructions: string|null}`. With no stored mode, `mode` is `auto` when `[selfhost] native = true`, else `off`; with no stored rules, the defaults are returned (stored rules that cannot be read, parsed or validated show as `rules: null` plus `rules_error: string`, while every gated call fails closed); with no stored second layer, it is `{enabled: true, model: "cheap"}` (a stored second layer that cannot be read or parsed shows as `second_layer: null` plus `second_layer_error: string`, and every judged call then blocks with stage `rule` without calling Jev or any LLM); a second layer pinned to a model that is no longer registered (for example after its custom provider is removed) keeps its pin and adds `second_layer_unroutable: string`, and judgments that need the second layer are denied until another model is chosen; with no stored `jev_allow_below`, it is `0.2` (an unreadable or out-of-range stored value reads as `0`, so every score escalates when the layer is enabled). `jev_block_at` applies only with the second layer off and defaults to `0.5` for absent, unreadable or out-of-range values.

- `off`: every tool call runs unjudged.
- `auto`: coordination/read-only tools pass (`read_upload`, `shell_read`, `browse_*`, `list_*`, `search_*`). `read_file` passes without judgment on any path the agent's filesystem identity can read (other agents' workspaces, uploads, the shared dir, files outside those roots), bound at open to the canonical path it resolved to; it blocks only on protected/Saturn secret or state paths (configured `protected_paths`, the database and its sidecars, `/proc`, `/sys`, `/dev`, any `secrets.env`, `~/.config/saturn-selfhost`), including through a symlink and through a hard link to a protected file; reads of user credential stores are judged (`.ssh`, `.aws`, `.gnupg`, `.kube`, `.azure`, `.docker`, `.password-store`, `.mozilla`, Chrome/Chromium/Brave/Edge/Vivaldi profiles under `.config` and `Library/Application Support`, `Library/Keychains`, `.local/share/keyrings`, `.codex`, `.claude/.credentials.json`, `.claude.json`, `.fly`, `.cargo/credentials[.toml]`, `.vault-token`, `.terraform.d/credentials*`, `.netlify`, `.vercel`, `.wrangler`, `.netrc`, `.pgpass`, `.git-credentials`, `.npmrc`, `.pypirc`, and `.config/` `gcloud`, `gh`, `op`, `rclone`, `hub`, `doctl`, `vercel`, `heroku`). Native installs also protect the launcher's state, skills, config, Caddy files, logs, bundles, run dir, secrets dir and any microVM data image. Writes and edits pass inside the agent's workspace, shared dir, uploads dir and `[workspace] mount_dirs`; elsewhere they are judged; they block on protected/Saturn secret or state paths and on any symlink in those dirs that is dangling or points outside them; writes to exec-bearing paths (`.git/`, `.hooks/`, CI/workflow files, `Makefile`, `justfile`, `package.json`, `pyproject.toml`, `Cargo.toml`, `build.rs`, `setup.py`, `.envrc`, `*.sh`, executable files) go to the classifier with their content. Command-bearing calls (`bash`, `shell_write`, `publish_app`, `create_watcher`/`update_watcher` `poll_command`, `create_mcp_integration` command+args, `install_common_integration` poll command), `create_http_integration`/`update_http_integration` (judged with method, URL target, query keys, header names and `auth_kind`; never header values), and integration calls (`use_tool` and each action it brokers, `save_tool`, MCP, HTTP tools) are checked against built-in secret/state denies (quotes, escapes and braces normalized; a glob that expands to Saturn state blocks), `deny`, a recursive-`rm`-outside-workspace check, then `allow`/`allow_tools`; anything left is judged (see **Judgment** below). The classifier sees evidence before the call: interpreter scripts (up to 8 KB, else the first 4 KB and last 2 KB, cut after redaction; a script over 1 MiB is `SCRIPT NOT SHOWN`; scripts share the room left beside the command), compiled workspace binaries and `npx`/`-m` packages as labelled notes, this agent's recent file writes, a `shell_write`'s shell command and earlier writes, and a `use_tool`/`save_tool` package's manifest and entrypoint. The call itself is never clipped; script notes and recent writes share a 12,000-character evidence budget beside it, and a `save_tool` package file over 1 MiB is blocked. How large a call the judges take is set by their context windows (see **Size** below). Permission comes from the signed-in user’s global and active-task authorization contexts (see `/settings/authorization`), not arbitrary message history or the agent’s account of a request. LLM timeout (20s plus 1s per 2,000 estimated prompt tokens, estimated as bytes/4, at most 90s), unparseable verdict or no usable second-layer model blocks. Approval pins the files of long-lived launchers by content, per approving agent (two agents' identical commands keep separate pins): it records a SHA-256 manifest of every regular file and symlink target in the launcher's scope, with only git bookkeeping git never executes (`objects`, `refs`, `logs`, `index`, `packed-refs` and `*HEAD` files in `.git` and in `.git/worktrees/<name>`; `hooks`, `config`, `info` and a worktree's `.git` file stay pinned) left out; there are no other exemptions. When Saturn writes a watcher's `.watcher/<id>.last_output`, it re-pins that file in that watcher's pin to the exact bytes it wrote, so only another writer's change to it is drift (other pins see Saturn's write as a change). The scope is the launcher's workspace (the agent workspace or configured working dir), the script and load-path dirs its command names (`node --require`/`--import`/`--loader`, `ruby -r`/`-I`, `perl -I`/`-M`, `bash --rcfile`, `NODE_OPTIONS`, `PYTHONPATH`, `LD_PRELOAD`, …; also shown in the classifier's evidence), the environment around a workspace launcher in a `bin`/`.bin`/`Scripts` dir, every `node_modules` above a scoped directory, and tool configs that tools resolve upward (`Cargo.toml`, `.cargo/config.toml`, `go.work`, `go.mod`, `package.json`, `tsconfig.json`, `deno.json`, `bunfig.toml`, `.npmrc`, `pyproject.toml`, `.babelrc`, `.mocharc.json`, `nodemon.json`, …) in every directory above the scope, present or not. Before each watcher poll and each start of an agent-created MCP server (including restarts), the manifest is rebuilt (a stat-identical inode reuses its digest). A scope with an unreadable entry, over 500,000 entries, or needing more than 2 GiB or 30s of hashing new content (digests reused by stat identity do not count), cannot be pinned and the launch is refused. Any added, changed or removed file, or an MCP executable that changed, is re-judged through the same cascade, mode and second-layer/Jev settings as a tool call, as the approving agent’s call without attributing unrelated chat to the launch: the evidence is the command, change counts, every changed path in path order, and the full content of every changed text file, each verified against the digest the manifest pinned (a file that changed again is rebuilt and judged afresh); binaries and a changed executable are named `SCRIPT NOT SHOWN`. When all of it does not fit the 12,000-character budget, the start is refused without a judgment (`too many changes to judge at once`). The judgment is recorded in the decisions log as tool `watcher_drift` or `mcp_drift`. An allow re-pins exactly the manifest that was judged, then rebuilds it; files changed meanwhile are judged again, up to 3 judgments per start before the launch is refused. Agent shells, polls and MCP servers run with `PYTHONPYCACHEPREFIX` set to an uncreatable path, so Python never writes `__pycache__` bytecode into a scope. An agent-created MCP server is bound to the executable its command resolves to (canonical path, device, inode, size and ctime) and spawned from that approved canonical path; `argv[0]` stays the configured command on every spawn path (directly, or through `bash`'s `exec -a` under `runuser` or the managed domain), so venv launchers keep working, and a symlink swapped after the check never runs.

 A refused watcher is disabled with a `[watcher-auto-disabled:<id>]` notice carrying the reason; calling `update_watcher` with the `poll_command` again re-approves it. `create_mcp_integration` refuses a command that reaches an allowlisted binary under another name (a symlink alias). A refused MCP server goes to `status: error` with an `[mcp-auto-disabled]` `last_error` and `integration.updated`, and is re-approved by creating it again with `create_mcp_integration`. A completed poll never re-approves anything: files it changed are re-judged before the next launch. Launchers approved before per-agent content pinning are refused until re-approved.
- `allow`: command prefixes (defaults: `ls`, `pwd`, `cat`, `head`, `tail`, `wc`, `grep`, `echo`). A rule equal to the whole command matches as written; a shorter rule matches only if every extra word is a non-option argument that resolves (symlinks followed) inside the allowed dirs, the command runs from inside them, and it has no chaining, pipes, redirection, expansion, globs or quoting.
- `allow_tools`: exact MCP tool names that skip judgment. HTTP-integration calls, `use_tool` and `save_tool` are always judged. Default empty.
- `deny`: case-insensitive regexes over the command (or `tool args-json` for integration calls); a match always blocks.
**Offline checks.** In native Auto mode on Linux or macOS with a trusted local Docker engine (Linux containers, cgroups v2, standard socket) and the preloaded toolchain (rust@sha256:fdb91abf3cb33f1ebc84a76461d2472fd8cf606df69c181050fa7474bade2895), direct `bash` calls for `cargo check --offline`, `cargo test --offline` (optional `--locked` before `--offline`), `python3 -m unittest [discover]` or `python3 test_NAME.py` can run without a model decision. Use a small source-only project under the agent’s private workspace. Cargo packages must be standalone, with no dependencies and a current `Cargo.lock`. The execution result labels this path: the project is an isolated copy, scratch writes disappear, and neither network nor host credentials are provided. The maximum is two minutes. Operator deny rules still apply. Unsupported projects and platforms take the usual approval route. A selected sandbox run never retries on the host.


**Judgment.** With a `jev` provider key (`POST /provider-keys`), TypeSafe Jev scores the classifier prompt as a block probability `p` (timeout 5s plus 1s per 2,000 estimated tokens, estimated as bytes/4, at most 30s; 429/529 retried up to 3 attempts honouring `retry-after`, capped at 10s). The block cutoff `b` is `jev_block_at` and the allow cutoff `a` is `jev_allow_below` (default 0.2), each independently in `[0, 1]`:

- `second_layer.enabled` (default): `p < a` allows. Every other score, including `1`, goes to the LLM for a verdict. `jev_block_at` is ignored. A Jev error, timeout or malformed reply also goes to the LLM. Missing, failed or invalid LLM verdicts fail closed.
- second layer off: `jev_allow_below` is ignored; `p >= b` blocks, anything lower allows, and no LLM is called. A Jev failure blocks. If the user messaged the agent or answered its question since its latest blocked or high-scoring (`p >= b`) call began judgment (excluding drift checks), the block reason notes that approval cannot be weighed.
- no Jev key: the LLM judges every call when the second layer is on; when it is off, every judged call blocks.

`judge_instructions` defaults to `""`. Nonempty text supplements the built-in instructions for Jev scoring and LLM verdicts, including judged retries and launcher rechecks. It is sent to the configured providers when called; do not include secrets. A one-time approval via the existing retry dialog does not call a judge again. The setting does not grant permission, change Jev thresholds, or override static rules or sandbox limits. If stored instructions are unreadable, `judge_instructions` is `null` with `judge_instructions_error`; calls that need a judge fail closed without contacting either provider.

**Size.** Jev reads a call only when its state, instructions and criteria fit 32,000 tokens; a larger call skips Jev and is handled like a Jev failure (the LLM judges it, or with the second layer off it blocks with `call is too large for Jev and the LLM second layer is off`). The LLM is called only when its prompt plus a 4,096-token reply fits the model's context window (the per-model context override, else the discovered window, else the built-in `claude-opus-*` window of 1,000,000 for models routed to Anthropic without a custom endpoint). A model whose window is unknown takes at most 16,000 prompt tokens, except an Ollama-routed one: Ollama truncates past its 4,096-token default silently, so with no known window nothing fits and every judged call blocks with a reason asking the operator to set that model's context override. A larger call blocks as `fail_closed` with `call is too large to judge (~N tokens; judge limit M tokens); split it into smaller calls` (a call over 8× the limit in bytes is not counted, and its size is given in bytes).

`second_layer.model` picks the LLM: `cheap` follows the canvas cheap tier (`/settings/tier-models`), any other value is a model id resolved like a tier model. An id whose provider has no key blocks as "no usable model".

A blocked call returns a tool error to the agent; nothing waits on a human. A user's explicit approval in chat lets a classifier-judged retry pass; rule blocks change only through this endpoint.

**Status:** 200, 401.

### PUT /settings/tool-approval

**Body:** `{mode?: "off"|"auto", rules?: {allow: string[], allow_tools?: string[], deny: string[]}, second_layer?: {enabled: bool, model: "cheap"|"<model id>"}, jev_allow_below?: number, jev_block_at?: number, judge_instructions?: string, replace_unreadable?: bool}`. Omitting a settings field or sending `null` keeps its stored value. Send at least one non-null setting. For `judge_instructions`, CRLF and CR normalize to LF, surrounding whitespace is trimmed, and an empty result clears the setting. Text must be at most 4,096 UTF-8 bytes after normalization and must not contain control characters other than LF and tab. Sending `rules`, `second_layer` or `judge_instructions` while its stored value cannot be read is refused with 409 `unreadable_setting` (so a client never overwrites a value it could not see) unless `replace_unreadable: true`. **Response:** the stored settings, same shape as GET.

**Status:** 200, 400 (`invalid_body` for a malformed body, unknown mode or unknown `second_layer` field; `invalid_rules` for an invalid deny regex or empty allow prefix; `invalid_second_layer` for an empty, whitespace-bearing, over-200-character or unregistered model id (it must be a built-in, an operator `[models.*]` entry, a custom-provider model or a discovered model; unlike a tier pin, an arbitrary `<adapter>::<model>` is refused); `invalid_judge_instructions` for disallowed controls or overlong text; `invalid_jev_threshold` when either supplied cutoff is outside `[0, 1]`), 401, 409 (`native_requires_approval` for mode `off` in native mode unless `selfhost.allow_unapproved_native`; `unreadable_setting` as above).

### GET, PUT, DELETE /settings/tool-approval/communication-grants/{integration_id}

Upgrading from the previous provider-specific endpoint requires a new opt-in here. Existing grants are retired. Queued messages remain visible but no longer confer reply permission; a fresh verified message or new grant can establish it.

Requires operator authority and canvas membership where enforced. Consent covers any destination accepted by the exact trusted communication operation of the specified integration, only for agents attached to it. It does not cover other integrations or operations.

- **GET:** 200 with `{"allow_any_destination": true}` if consent is current or `{"allow_any_destination": false}` if absent; 404 for an ineligible operation.
- **PUT:** exactly `{"allow_any_destination": true}`. Returns 204, 400 for any other body, or 404 for an ineligible operation.
- **DELETE:** Revokes consent. Returns 204 even if already revoked.

Credential rotation and integration config changes invalidate consent. Auto Mode still applies outbound privacy and data checks.

### GET /tool-approval/decisions

**Query:** `limit` (default 50, clamped 1..200). **Response:** newest first, `[{id, agent_id, tool, summary, decision: "allow"|"block", reason, source: "rule"|"classifier"|"fail_closed", stage: "rule"|"jev"|"llm"|null, jev_p: number|null, created_at}]` (`created_at` unix seconds). `stage` is the stage that settled the call (`rule` for blocks settled before judgment, including drift too large to show; `jev` or `llm` for a call too large for that stage); it is `null` when no judge was configured and for rows written before stages were recorded. `jev_p` is Jev's block probability when Jev scored the call. Records rule blocks, judged verdicts and fail-closed blocks; fast-path allows are not recorded. The newest 5,000 rows are retained.

**Status:** 200, 401.

### GET /settings/dispatcher-cap

**Response:** `{value: number, config_default: number}` — `value` is the live cap (which may be a boot-flag override), `config_default` the `saturn.toml [dispatcher]` value.

**Status:** 200, 401.

### POST /settings/dispatcher-cap

**Body:** `{value: number}` — integer >= 1. Zero is rejected with `invalid_cap`; use `POST /dispatcher/pause` to halt dispatch entirely. Negative, fractional, or overflowing values never reach the handler — the JSON extractor rejects them with 400/422.

**Status:** 204 (success), 400 (`invalid_cap`), 400/422 (malformed body), 401.

### DELETE /settings/dispatcher-cap

Removes the stored override; the live cap reverts to the `saturn.toml` value (a boot-flag override is not restored). Idempotent.

**Status:** 204 (success), 401.

### SSE: `settings.dispatcher_cap_updated`

Emitted on POST and DELETE; `value` is the post-mutation effective cap either way. Payload:

```json
{ "value": 12, "set_by_user_id": "user-xyz" }
```

## Per-model context overrides

Per-model overrides for the global `[context]` config (`max_tokens` / `compact_threshold` / `compact_tail_tokens`). Stored as one JSON map under a single `settings` key, held in `AppState.model_context: Arc<RwLock<…>>` — writes reach the dispatcher on the very next agent turn.

A corrupt stored blob degrades to *no overrides* for reads and startup (WARN log), but POST/DELETE return 500 instead of rebuilding the map from empty (which would silently discard every stored override). Recovery is manual: fix or delete the `model_context_overrides` row in the `settings` table.

Overrides are **keyed by the resolved genai model string** (e.g. `"claude-sonnet-4-6"`, `"openai::kimi-k2.6"`). POST/DELETE accept any valid model value and resolve it to the canonical key first, so a bare id and its namespaced form share one override — set via `"kimi-k2.6"`, visible under `"openai::kimi-k2.6"`, applied to agents pinned either way. Unlike a pin, a namespaced key needs nothing behind it: an override is inert metadata and never itself dispatches, so it can be set ahead of the model.

Per-field resolution at dispatch: **user override (the exact key's field, else the same field of the model's other spelling — `anthropic::claude-opus-5-5` ↔ `claude-opus-5-5`, only where genai routes the bare id to that adapter) > API-key discovery > built-in family default (`claude-opus-*` → 1,000,000, matched on the bare id) > global `[context]`**. For a model with a seeded window and no override, the effective `max_tokens` is that window and the effective `compact_threshold` defaults to 80% of the effective max (widened above 128K to leave exactly the 64K output reservation), capped at 400,000 for Claude (`claude-*`) models (1M → 400,000; windows up to 500K are unaffected, e.g. 200K stays 136,000); explicit thresholds are never adjusted; without one, unset fields fall back to the global values. Windows, thresholds and tails are provider tokens: the executor converts them to Saturn's cl100k count with the agent's calibrated provider-token ratio (see `docs/compaction-consistency.md`). The turn's output reservation follows the same reported-limit order (API-key discovery, then the built-in registry cap). Output limit precedence: user `max_output_tokens` override (sent as the turn's limit, clamped to the reported limit and to the window above the effective compaction threshold) > reported limit (Anthropic: the reservation, clamped to window headroom; other adapters: sent as the request's output limit, clamped to window headroom, or not sent when that headroom is under a quarter of the reported limit) > provider default (non-Anthropic adapters with no reported limit send none; the Codex backend never gets one). Compaction calls ignore the user override and use the reported limit with their own 32K ceiling. `retain_percent` (1–90) replaces the absolute global tail — effective `compact_tail_tokens` = `retain_percent`% of the **effective** `compact_threshold`; when unset, the global `compact_tail_tokens` applies (the tail is never discovery-seeded). If the effective mix violates `compact_threshold < max_tokens` (e.g. override `max_tokens` below the global threshold), the effective threshold is clamped to that seeded default for the effective max (floored at 1000 tokens while staying below the max). The effective tail is always clamped to at most 90% of the effective threshold, so a global absolute tail can't swallow a small model's threshold and force whole-history compaction. Model ids resolve to their genai strings before resolution, so agents pinned to a bare built-in id pick up discovered metadata automatically. Retention counts recent working history after bounded tool identity/input reduction (tool output bodies omitted), including existing summaries and a counted boundary excerpt. Newly generated summary, system prompt, tool schemas, and concurrent appends are separate from the recent-tail budget.

### GET /settings/model-context

**Response:**
```json
{
  "overrides": {
    "openai::kimi-k2.6": { "max_tokens": 131072, "retain_percent": 20 }
  },
  "global": { "max_tokens": 200000, "compact_threshold": 136000, "compact_tail_tokens": 30000 },
  "discovered": {
    "claude-opus-4-8": { "max_tokens": 200000, "compact_threshold": 136000, "compact_tail_tokens": 30000, "max_output_tokens": 64000 }
  }
}
```

Override objects are sparse — only stored fields appear. `global` carries the `saturn.toml [context]` values (fallbacks + UI placeholders). `discovered` carries each model's blank-field defaults — per field, what dispatch applies if that field is left blank while the key's other saved fields stay: the other spelling's override field, else the seeded window above (`compact_threshold` seeded from the effective max). `max_output_tokens` is the output limit a turn would actually send with the field blank (the other spelling's override, else the reported limit, after the clamps above, at reasoning effort `off`; a pre-effort Anthropic model at a higher effort sends at least its thinking budget plus one), or `null` (provider default). Models with no other-spelling override, seeded window or reported output limit are omitted. UI placeholders should use a model's `discovered` entry as sent (older Saturn omits `compact_tail_tokens` and does not apply the key's own saved max), else `global`.

**Status:** 200, 401.

### POST /settings/model-context

**Body:** `{model: string, max_tokens?: number, compact_threshold?: number, retain_percent?: number, max_output_tokens?: number}`.

Replaces `model`'s override with **exactly** the provided fields (omitted fields revert to global fallback — not merged with the previous override). `model` must resolve via the registry or `[models.*]`; it is resolved to the canonical key before storing. Because the key is the *resolved* string, an override stops applying (falls back to global) if an operator later re-points a `[models.*]` entry at a different concrete model — re-create it under the new target.

**Status:** 204 (success), 400 (`unknown_model`; `empty_override` — all four fields absent; `invalid_max_tokens` / `invalid_compact_threshold` — below 1000; `invalid_retain_percent` — outside 1–90; `invalid_max_output_tokens` — outside 1–1,000,000 or above the model's reported output limit; `contradictory_override` — `compact_threshold >= max_tokens`, or `max_output_tokens` above the effective `max_tokens` minus the effective `compact_threshold`, checked against the override's `max_tokens`, else the other spelling's override `max_tokens`, else the model's seeded window, else the global default), 401. Negative or fractional numeric fields fail JSON body deserialization before validation (4xx axum rejection, no `code`).

### DELETE /settings/model-context/{model}

Resolves `{model}` (bare id → canonical key) and removes the override. `{model}` is one path segment — percent-encode keys containing `/` (e.g. `openai%3A%3Amoonshotai%2Fkimi-k2`).

**Status:** 204 (success), 401, 404 (`no_override` — nothing stored for the resolved model).

### SSE: `settings.model_context_updated`

Emitted on every POST and DELETE. Payload:

```json
{ "model": "openai::kimi-k2.6", "override": { "max_tokens": 131072 }, "set_by_user_id": "user-xyz" }
```

`model` is the resolved concrete key. `override` is the stored object on POST, `null` on DELETE. Visualizer refetches `GET /settings/model-context`.

## Provider keys (BYOK)

Bring-your-own-key endpoints for LLM provider API keys (Anthropic, OpenAI, Groq, Gemini, Cohere, xAI, DeepSeek, Moonshot). Keys are encrypted at rest with `SATURN_CREDENTIALS__KEY` and held in memory by Saturn; the genai service-target resolver reads the captured value on every LLM dispatch.

The deployment model is **BYOK-only**: there is no operator-env fallback for built-in adapters. If no key is set for the provider an agent needs, the next dispatch flips that agent to `errored` with an actionable message. Custom-model `[models.X.api_key_env]` configs are unaffected (env-read path still works).

Moonshot is entry-routed rather than adapter-routed — the kimi models dispatch through the OpenAI adapter with a Moonshot endpoint, so the resolver picks the Moonshot BYOK slot off the entry's `byok_provider` field, never off `AdapterKind::OpenAI`. Real-OpenAI dispatches (gpt-4o, etc.) continue to read the OpenAI BYOK slot.

Keys are stored canvas-globally (one row per provider; last writer wins) — there is no per-user routing in this version. Per-user routing is deferred to the multiplayer pivot.

### POST /provider-keys

**Body:**
```json
{ "provider": "anthropic", "value": "sk-ant-..." }
```

`provider` must be one of: `anthropic`, `openai`, `groq`, `gemini`, `cohere`, `xai`, `deepseek`, `moonshot`, `jev`. `jev` is the TypeSafe Jev key auto-mode tool approval uses; it backs no models. UPSERT semantics — re-POSTing the same provider replaces the stored value.

The captured value is encrypted with `SATURN_CREDENTIALS__KEY` before persisting. The handler does not log the value; the response body is empty; no SSE event payload carries the value either.

**Side effect:** a successful POST for a discovery-capable provider (`anthropic`, `gemini`, `openai`) schedules a background model-discovery refresh (see [Model discovery](#model-discovery)). The 204 does not wait for it; if the refresh changes the model set, a second `models.updated` event follows.

**Status:** 204 (success), 400 (invalid provider name, empty value), 401 (no session).

### GET /provider-keys

**Response:** `{anthropic: bool, openai: bool, groq: bool, gemini: bool, cohere: bool, xai: bool, deepseek: bool, moonshot: bool, jev: bool}` — booleans indicating which providers have a key set. **Never returns values.**

**Status:** 200 (success), 401 (no session).

### DELETE /provider-keys/{provider}

**Status:** 204 (success), 400 (invalid provider name), 401 (no session), 404 (no key currently set for this provider).

### SSE: `provider_key.updated`

Emitted on both POST (`kind: "set"`) and DELETE (`kind: "removed"`). Payload:

```json
{ "provider": "anthropic", "kind": "set", "set_by_user_id": "user-xyz" }
```

Visualizer should subscribe to refresh the settings panel inline without re-polling `GET /provider-keys`.

Every key mutation also runs the tier self-heal (see [Tier-model settings](#tier-model-settings)) — expect follow-up `settings.tier_models_updated` events when tiers pointed at models the mutation made un-dispatchable (or newly dispatchable alternatives exist).

## ChatGPT (Codex) sign-in

**Self-host only.** These routes exist only when the launcher sets
`SATURN_SELFHOST__CODEX_OAUTH`; everywhere else they 404, which is how the
client feature-detects them. They let a user dispatch on their ChatGPT
subscription instead of an API key.

| Method | Path | Description |
|--------|------|-------------|
| POST | /auth/codex/start | Begin PKCE sign-in; returns the consent URL to open |
| POST | /auth/codex/complete | Finish a sign-in from a pasted redirect address (browser on another machine) |
| GET | /auth/codex/status | Connection state, plan, and the models it offers |
| POST | /auth/codex/logout | Disconnect and remove the credential |

The browser lands on `http://localhost:1455/auth/callback` — a port OpenAI's
client registration pins, served by a temporary listener the runtime binds for
the duration of the sign-in, not by this API. On success the access token
becomes the key of a **managed** custom-provider row (see below) and its models
become dispatchable; a background loop refreshes the token before it lapses.
A re-login keeps the stored model catalog when OpenAI's catalog request fails,
so existing agent and tier selections remain stable. A first login with no
catalog response seeds `gpt-5.5`, `gpt-5.4`, and `gpt-5.4-mini` instead.

`POST /auth/codex/start` → `{"authorize_url": "https://auth.openai.com/..."}`.
409 `callback_port_unavailable` (port 1455 is taken — a running `codex login`),
409 `callback_unreachable` (the API is bound to loopback, so the callback can
never reach it).

`POST /auth/codex/complete {"redirect_url": "..."}` → `{"connected": true}`.
When the browser is not on the Saturn host (a `--bind` tailnet deploy), OpenAI's
`localhost:1455` redirect lands on the browser's own machine; the user pastes
the address that tab ended up on (the full URL, or just its `code=…&state=…`
query) and this route runs the same PKCE-state check + code exchange as the
listener. One shot per login: a replay is stale. 400 `invalid_redirect_url`
(no code/state in it), 400 `sign_in_declined` (the redirect carried
`error=`; the pending login is consumed), 409 `stale_login` (no live login
matches the state), 409 `signed_out` (a logout landed mid-exchange), 502
`exchange_failed` (OpenAI refused the code) / `no_refresh_token` (the exchange
succeeded but returned no refresh token; nothing is stored), 500 `db_error`
(the credential write failed after a successful exchange).

`GET /auth/codex/status` → `{connected, account_id?, plan?, needs_relogin, pending_login, models[]}`.
`pending_login` is true while a started sign-in is parked on the runtime (consent
tab open, or its redirect not yet pasted/received) or its code exchange is still
in flight; the client shows the paste box and keeps polling only while it holds.
`needs_relogin` goes true when a refresh is rejected: dispatch keeps failing
until the user signs in again.

`POST /auth/codex/logout` → 204. Removes the credential and its provider row,
unpins any agent or tier that named one of its models, and stops agents that
are mid-turn on them.

`POST /auth/codex/refresh-models` → `{changed, count, added[], removed[], last_success_at}`.
Re-fetches the account's model catalog (spending the refresh token if the
access token is near expiry) and replaces the Codex provider's models; the
previous list is kept on failure. 409 `not_connected` / `relogin_required` /
`login_changed` / `catalog_collision`, 429 `refresh_in_progress`, 502
`token_refresh_failed` / `catalog_refresh_failed`, 500 `db_error`.

## Custom providers

End-user-defined OpenAI-compatible LLM providers — each provider owns zero or more custom models, which surface in `GET /models` with `source: "custom"` (see [ModelEntry](models.md#modelentry)).

A provider may carry `managed_by` (e.g. `"codex"`), meaning an OAuth sign-in
owns the row: its key is rotated by that flow's refresh loop, so `PUT`,
`POST /{id}/models` and `DELETE /custom-models/{id}` answer 409
`provider_managed` — change it through that sign-in instead. `DELETE
/custom-providers/{id}` is refused the same way while the sign-in is enabled,
and permitted when it is not (otherwise the row would need DB surgery). `base_url` must use `https://` and passes through the SSRF guard (blocks private/loopback/link-local/6PN ranges); API keys are encrypted at rest with `SATURN_CREDENTIALS__KEY`, never echoed back, never logged. Every create/update/delete on a provider or model rebuilds the model-overrides map (a built-in or operator-configured entry that names a key source wins a name collision, so registering one of their names is refused outright), emits `models.updated`, and runs the tier self-heal (see [Tier-model settings](#tier-model-settings)).

### GET /custom-providers

**Response:**
```json
{
  "providers": [
    {
      "id": "string",
      "display_name": "string",
      "base_url": "string",
      "wire_protocol": "openai",
      "has_key": true,
      "created_at": 0,
      "managed_by": "codex",          // omitted unless an OAuth sign-in owns the row
      "discovery": {                  // omitted until discovery has run on this canvas
        "discovered_at": 0,
        "models": ["model-id"],
        "new_models": ["model-id"],
        "retired": ["model-id"]
      },
      "models": [
        {
          "id": "string",
          "provider_id": "string",
          "model_id": "string",
          "display_label": "string",
          "tier_hint": "string | null",
          "created_at": 0
        }
      ]
    }
  ]
}
```

`has_key` is a boolean only — the encrypted key value is never returned. `wire_protocol` is one of `openai`, `openai_resp`, `anthropic`, `gemini`. `discovery` is the latest `POST /custom-providers/{id}/discover` result: `models` in listing order (discovered, not necessarily registered), `new_models` first listed by the latest run that changed the set (a first run marks none; an unchanged rerun keeps the previous marks), `retired` listed by an earlier run but not the latest. Discovery results are per canvas.

**Status:** 200 (success), 401 (no session).

### POST /custom-providers

**Body:**
```json
{
  "display_name": "string",
  "base_url": "https://...",
  "wire_protocol": "openai",
  "api_key": "string"
}
```

`wire_protocol` defaults to `openai` when omitted. `base_url` is normalized (see below) before storage.

**Response:** `{ "id": "string" }`

**Status:** 201 (created), 400 (`invalid_display_name`/`invalid_api_key` on empty field after trim, `invalid_wire_protocol` on an unrecognized value, `invalid_base_url` when not `https://`, `ssrf_blocked` when the URL fails the SSRF guard), 401 (no session).

### PUT /custom-providers/{id}

**Body:**
```json
{
  "display_name": "string",
  "base_url": "https://...",
  "wire_protocol": "openai",
  "api_key": "string | omit"
}
```

`api_key` is optional — omit it for a metadata-only edit (display name / base_url / wire_protocol) that leaves the stored key untouched; when present, it replaces the stored key.

**Status:** 204 (success), 400 (same validation codes as POST), 401 (no session), 404 (`not_found`, no such provider), 409 (`provider_managed`, an OAuth sign-in owns this row; `genai_name_taken`, the new wire protocol would collide with another provider's model; `genai_name_reserved`, it would collide with a built-in or operator-configured model).

### DELETE /custom-providers/{id}

Deletes the provider and, via FK cascade, its registered custom models.

**Status:** 204 (success), 401 (no session), 404 (`not_found`, no such provider), 409 (`provider_managed`, an OAuth sign-in owns this row and is enabled). Deleting also drops the provider's recorded discovery result.

### POST /custom-providers/test

Connection test used by the add-provider flow: calls `GET {base_url}models` with the given key as a bearer token and parses an OpenAI-shaped model list. The URL passes the SSRF guard again at request time and the connection is pinned to the checked addresses; a response over 8 MB fails. Does not persist anything.

**Body:**
```json
{ "base_url": "https://...", "api_key": "string" }
```

**Response:**
```json
{
  "ok": true,
  "status": 200,
  "models": ["model-id", "..."],
  "error": "string | null"
}
```

`status` is the upstream HTTP status code, or `null` if the request never completed (network/connect error, request-time SSRF refusal, oversized body). `models` is parsed from a `{"data": [{"id": "..."}]}` response body; empty on any non-2xx status or a body that doesn't match that shape. `error` is set whenever `ok` is `false`.

**Status:** 200 (test ran, check `ok` for the outcome), 400 (`invalid_base_url` when not `https://`, `ssrf_blocked`), 401 (no session).

### POST /custom-providers/{id}/models

**Body:**
```json
{ "model_id": "string", "display_label": "string", "tier_hint": "string | omit" }
```

`model_id` must not contain `::` (reserved as the genai namespace separator).

**Response:** `{ "id": "string" }`

**Status:** 201 (created), 400 (`invalid_model_id`/`invalid_display_label` on empty field after trim, `invalid_model_id` when it contains `::`), 401 (no session), 404 (`not_found`, no such provider), 409 (`duplicate_model`, that `model_id` is already registered for this provider; `provider_managed`, an OAuth sign-in owns this row; `genai_name_taken`, another provider registers this model under the same wire protocol; `genai_name_reserved`, a built-in or operator-configured model already uses that name).

### POST /custom-providers/{id}/models/batch

**Body:** `{ "add": ["model-id", ...], "remove": ["model-id", ...] }` (both optional, at most 5000 ids in total).

Registers and removes many models of one provider in one transaction: all apply or none do. Added models take their id as `display_label`. Removal unpins exactly like `DELETE /custom-models/{id}`. One `models.updated` and one tier self-heal follow the whole batch.

**Response:** `{ "added": 2, "removed": 1 }`

**Status:** 200, 400 (`invalid_model_id` for an empty id or one containing `::`; `invalid_batch` for a repeated id or an oversized batch), 401, 404 (`not_found`: no such provider, or a `remove` id is not registered), 409 (`duplicate_model`, `genai_name_taken`, `genai_name_reserved`, `provider_managed`). A per-model error message starts with the offending id (`"<id>: …"`).

### POST /custom-providers/{id}/discover

Lists the provider's models with its stored key (`GET {base_url}models`, OpenAI-shaped `{"data":[{"id":…}]}`, bearer auth when a key is set) and records the result; it registers and removes nothing. Only `openai` and `openai_resp` providers list models this way. The stored `base_url` passes the SSRF guard again, the connection is pinned to the checked addresses, and a listing over 8 MB fails. `retired` keeps only ids the provider still registers. A listing that finishes after its provider was deleted is not recorded; other canvases keep an unreachable copy of a deleted provider's result.

Each listed model's input modalities are recorded when the listing reports them: a list at `architecture.input_modalities` (OpenRouter) or top-level `input_modalities` (DeepSeek, xAI), where `image`, `file` (PDF) and `audio` count and an omitted one is reported off; or booleans `capabilities.image_input.supported` / `capabilities.pdf_input.supported` (Anthropic), `capabilities.vision` (Mistral; its audio flag is ignored because Mistral takes `input_audio` in another shape) and `supports_image_in` (Moonshot), where a missing flag is unreported. For a registered model of this provider a reported modality replaces the built-in capability table, and a per-model override (`PUT /models/input-modalities`) beats both; see `GET /models` `input_modalities`. Listings that report nothing (OpenAI, Groq, vLLM, SubQ, …) keep the built-in table until the user sets an override, and a name a built-in entry owns never takes a custom report. Reports bind to the base_url they were listed from: editing a provider's `base_url` drops this canvas's discovery result, a listing that finishes after such an edit is refused (502), and a result recorded for another base_url (e.g. another canvas's copy) is ignored. `changed` is also true when only reported modalities changed; a changed result rebuilds the routing entries and emits `models.updated` (provider `custom`), so `GET /models` `supports_images` follows.

**Response:** `{ "changed": bool, "discovery": { … } }` — `discovery` as in `GET /custom-providers`.

**Status:** 200, 400 (`discovery_unsupported` for an `anthropic` or `gemini` provider; `ssrf_blocked`/`invalid_base_url`), 401, 404 (`not_found`, including a provider deleted mid-listing), 409 (`provider_managed`), 502 (`discovery_failed`: the upstream call failed, was refused at request time, returned non-2xx, exceeded 8 MB, or listed no models; the previous result is kept), 500 (the stored key cannot be decrypted).

### DELETE /custom-models/{id}

**Status:** 204 (success), 401 (no session), 404 (`not_found`, no such model), 409 (`provider_managed`, an OAuth sign-in owns its provider).

## Web search settings

Per-provider API keys (Tavily, Exa) + the active-provider selector for the agent `search_web` tool. Keys are encrypted at rest with `SATURN_CREDENTIALS__KEY` (same `credentials` table as BYOK, disjoint namespace) and resolved fresh on every search — no restart needed.

Config/env keys (`[tools.web_search.keys]` / `SATURN_TOOLS__WEB_SEARCH__KEYS__<PROVIDER>`) remain as fallbacks: a DB key wins over a config key for the same provider, and config keys show as `set` but not `removable`.

Selection precedence: stored selection → config `provider` → first keyed provider in `tavily, exa` order — each candidate only counts if it has a key, so deleting the selected provider's key falls back automatically.

### GET /web-search

**Response:**
```json
{
  "providers": {
    "tavily": { "set": true, "removable": true },
    "exa": { "set": false, "removable": false }
  },
  "selected": "tavily"
}
```

`set` = a key is available (DB or config); `removable` = a DB row exists (config/env keys can't be removed via the API; an undecryptable stored row still reports `removable` so it can be cleared). `selected` is the *effective* provider (`null` when no provider has a key). **Never returns values.**

**Status:** 200 (success), 401 (no session), 500.

### POST /web-search/keys

**Body:** `{ "provider": "tavily", "value": "tvly-..." }`

`provider` must be `tavily` or `exa`. UPSERT semantics. The value is encrypted before persisting; the handler does not log it; the response body is empty; no SSE event payload carries it.

**Status:** 204 (success), 400 (`invalid_provider`, `invalid_value` — empty), 401 (no session), 500.

### DELETE /web-search/keys/{provider}

**Status:** 204 (success), 400 (`invalid_provider`), 401 (no session), 404 (`not_found` — no DB row; config/env keys can't be removed here), 500.

### POST /web-search/provider

**Body:** `{ "provider": "exa" }`

Persists the selection. Rejected when the provider has no key (config or DB).

**Status:** 204 (success), 400 (`invalid_provider`, `provider_not_configured`), 401 (no session), 500.

### SSE: `web_search.updated`

Emitted on every mutation (best-effort — skipped if the post-write state re-read fails; the mutation itself still returns 204). Payload:

```json
{ "provider": "exa", "kind": "key_set", "selected": "exa", "set_by_user_id": "user-xyz" }
```

`kind` is `"key_set"` / `"key_removed"` / `"provider_selected"`; `provider` is the mutated/selected provider; `selected` is the post-mutation effective provider (`null` when no key remains). The key value is never in the payload.

---

## Events

### GET /events

See [sse.md](sse.md) for the full event reference.

**Response:** `text/event-stream` (Server-Sent Events)

**Behavior:** Long-lived connection. Sends keepalive comments. Subscribers that fall behind the buffer (4096 events) receive a lagged error and may miss events.


### Agent shell handles (phase 1)

`bash` still starts a fresh, non-PTY shell per call: `cd`, exports and aliases do
not carry over. `[tools.bash] yield_ms` defaults to 20,000 ms; a longer command
returns a handle and capped partial output while the runtime owns the process.
`default_timeout_ms` now defaults to 900,000 ms (also the existing maximum);
explicit `timeout_ms` remains a hard deadline, including when shorter than the
yield window. Existing operator timeout overrides are honored.

* `shell_read(handle, wait_ms=0, offset=0)` reads up to 50,000 bytes of the full
  combined output artifact, returning the next byte offset. Wait is bounded to
  20,000 ms. Decoding is UTF-8 lossy; offsets always count original bytes.
* `shell_write(handle, input, eof=false)` supplies piped stdin; `eof` closes it.
  Input is limited to 50,000 bytes and writes to five seconds (a timed-out write
  may have delivered a prefix). This is **not** a PTY/interactive login shell.
* `shell_kill(handle)` kills the owned process group and awaits cleanup.
* `shell_list` returns only the caller's managed handle statuses, not bulk output.

Completion is pushed once to the owner's inbox as ordinary System/normal urgency,
without workstream filtering. Do not poll. Canvas events withhold process output.
Full output files are server-private; use owner-authorized `shell_read`, not file
tools. Inline stdout/stderr previews are capped to 50,000 bytes each. Combined
captured output is limited to 64 MiB per process; exceeding it stops the process
and explicitly reports a capture failure, never claims a complete artifact.
Foreground RTK originals retain their full streams within that limit.

Handles survive tool-future cancellation, priority interrupts, and compaction;
live ids/status are re-rendered into prompt state without promoting shell output
to instructions. They do not survive a runtime restart. Per-agent `max_sessions`
defaults to 64 (maximum 64): prune exited handles first, then least recently used
live handles older than 60 seconds; if all are recent, reject admission rather
than evict them. Pruning removes the associated artifacts. Agent termination
kills/reaps owned jobs before deleting its workspace. Runtime shutdown signals
remaining jobs to stop.

For a long-lived command, run it in the foreground and retain the handle. Managed
sessions kill remaining group members when the leader exits, preserving its exit
code. Deliberately preserved legacy gap: a command that completes before yielding
can still leave a redirected `cmd &` child behind, as before. Named services and
readiness management are not part of this phase.

### Leftover background processes

Every `bash` child carries a non-secret `AGENT_PROCESS_OWNER=<instance>/<agent id>`
marker. The instance id is resolved once at startup, stored in `settings` and
regenerated when the database file path changes, so a copied database never
claims live processes; until it resolves, `bash` runs unmarked with a warning.
Only a process whose environ is unreadable (e.g. a non-dumpable browser child)
inherits its parent's owner. Never attributed, listed or reaped: processes with
a controlling terminal other than the runtime's, a `DISPLAY`/`WAYLAND_DISPLAY`
environment, or a shared-server comm (tmux, screen, emacs, catatonit, …), and any
marked process with a readable descendant that is unmarked, foreign or
interactive, together with its subtree, and everything a marked terminal, GUI or
shared-server process spawns.

The `processes` tool (`action`: `list` \| `stop` \| `keep` \| `unkeep`, `pids`)
lists pid, ppid, command, age, lifetime-average CPU and the kept flag, plus
`idle_stop_after_secs`; it only resolves the caller's processes. Kept flags
persist in `settings` keyed by (pid, start ticks) and extend to each descendant,
so a daemon stays kept after its kept parent exits.
Termination (after its callbacks are failed) SIGTERMs all of an agent's processes, then SIGKILLs survivors and new
forks after 3 s (via pidfd where available). A 30 s dispatcher sweep does the
same for terminated agents and for this instance's processes whose agent row is
gone, and to unkept processes of idle or errored agents once
`[tools.bash] idle_process_reap_secs` (default 1800; 0 disables) has passed since
the later of `last_activity` and runtime start, unless they have a pending ask or
unprocessed inbox; SIGKILL is skipped if the agent changed state meanwhile. When a
turn starts and the set of live processes outside running shell handles differs
from the agent's last note, a one-line `[runtime]` note (or an all-exited note)
is appended as its own history row: user role for the model, `from: "system"`,
`origin: "runtime"`, no message id, so it renders as a runtime update, never
enters the inbox, and later turns replay it in place. publish_app apps, MCP servers and
watcher polls never carry the marker. Linux only; elsewhere a no-op.
