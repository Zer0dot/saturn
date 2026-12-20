#include "health.h"
#include "health_store.h"
#include <inttypes.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

struct Health {
    char *profile;
    uint64_t epoch;
    bool canvas, active, hidden, pending, suspended, dead, missing;
    double last_tick, since, next, activity_at, last_slow, last_stall;
    enum Kind failure;
    Report live;
    double sampled[HISTORY];
    char ping[96];
};

Health *health_new(const char *profile) {
    Health *h = calloc(1, sizeof *h);
    if (h) h->profile = strdup(profile);
    return h;
}

void health_free(Health *h) {
    if (h) free(h->profile);
    free(h);
}

// Only the isolated top frame has access to this handler and its document epoch.
char *health_script(const char *origin) {
    const char prefix[] = "http://localhost:";
    if (!strcmp(origin, "http://localhost:80")) origin = "http://localhost";
    if (strcmp(origin, "http://localhost")) {
        if (strncmp(origin, prefix, sizeof prefix - 1)) return NULL;
        const char *port = origin + sizeof prefix - 1;
        if (!*port || strlen(port) > 5 || port[strspn(port, "0123456789")]) return NULL;
    }
    const char source[] =
        "(() => {"
        "const canvas = () => top === self && location.origin === '%s' && "
            "/^[/](c[/][A-Za-z0-9_-]{1,64}[/]?)?$/.test(location.pathname);"
        "if (!canvas()) return;"
        "const root = () => document.documentElement;"
        "const enable = () => {if (canvas()) root()?.setAttribute('data-saturn-desktop','1')};"
        "if (root()) enable(); else {"
            "const observer = new MutationObserver(() => {observer.disconnect(); enable()});"
            "observer.observe(document, {childList:true});"
            "document.addEventListener('readystatechange',enable,{once:true});"
        "}"
        "let epoch, early, last = -Infinity, warned = false, fatal = 0, stallAt = -Infinity;"
        "const snapshot = () => {"
            "const s = root()?.getAttribute('data-saturn-health');"
            "return s && s.length <= 78 && /^(unknown|[a-f0-9]{12})(,[0-9]{1,10}){6}$/.test(s) ? s : '';"
        "};"
        "const send = kind => {"
            "if (epoch && canvas()) webkit.messageHandlers.saturnHealth.postMessage(epoch+'|'+kind+'|'+snapshot());"
        "};"
        "globalThis.saturnPing = e => {"
            "if (!canvas()) return '';"
            "epoch = e; if (early) { send(early); early = null; }"
            "return (document.hidden ? 'H|' : 'V|') + snapshot();"
        "};"
        "document.addEventListener('visibilitychange', e => {"
            "if (e.isTrusted) send(document.hidden ? 'hidden' : 'visible');"
        "}, true);"
        "document.addEventListener('saturn-health', () => {"
            "if (!canvas()) return;"
            "const s = root()?.getAttribute('data-saturn-signal');"
            "if (!s || s.length > 40) return;"
            "if (/^panic(,[0-9]{1,10}){3}$/.test(s) && fatal < 2) fatal = 2;"
            "else if (s === 'trap' && !fatal) fatal = 1;"
            "else if (!fatal && (s === 'page' || s === 'burst')) {"
                "const now = performance.now(); if (now - last < 1000) return; last = now;"
            "} else if (!fatal && s === 'stall' && !warned) {"
                "const now = performance.now(); if (now - stallAt < 10000) return;"
                "warned = true; stallAt = now;"
            "}"
            "else if (!fatal && s === 'recovered' && warned) warned = false;"
            "else return;"
            "if (epoch) send(s); else early = s;"
        "}, true);"
        "document.addEventListener('click', e => {"
            "if (!e.isTrusted || document.hidden || !(e.target instanceof Element)) return;"
            "if (e.target.closest('button#saturn-copy-live,button#saturn-copy-incident')) send('copy');"
        "}, true);"
        "})();";
    size_t size = sizeof source + strlen(origin);
    char *script = malloc(size);
    if (script) snprintf(script, size, source, origin);
    return script;
}

uint64_t health_commit(Health *h, bool canvas) {
    if (!h) return 0;
    *h = (Health){.profile = h->profile, .epoch = h->epoch + 1, .canvas = canvas,
                  .last_slow = -60, .last_stall = -60, .live.revision = "unknown"};
    snprintf(h->ping, sizeof h->ping, "globalThis.saturnPing?.('%" PRIu64 "')", h->epoch);
    return canvas ? h->epoch : 0;
}

static uint32_t ms(double seconds) {
    if (seconds <= 0) return 0;
    return seconds >= UINT32_MAX / 1000.0 ? UINT32_MAX : (uint32_t)(seconds * 1000);
}

static Report capture(const Health *h, double now, enum Kind kind, double duration) {
    struct timespec ts = {0};
    clock_gettime(CLOCK_REALTIME, &ts);
    Report r = h->live;
    r.unix_ms = (uint64_t)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
    r.kind = kind;
    r.duration_ms = ms(duration);
    // Anchor the prehistory at the start of a missing/late ping, not its reply.
    double start = now - duration;
    if (r.activity && start - h->activity_at <= 60) r.activity_age_ms = ms(now - h->activity_at);
    else r.activity = NONE;
    r.count = 0;
    memset(r.samples, 0, sizeof r.samples);
    for (unsigned i = 0; i < h->live.count; i++) {
        if (start - h->sampled[i] > 60) continue;
        r.samples[r.count] = h->live.samples[i];
        r.samples[r.count++].age_ms = ms(now - h->sampled[i]);
    }
    return r;
}

static void incident(Health *h, double now, enum Kind kind, double duration) {
    if (h->failure >= kind) return;
    if (kind >= STALL) h->failure = kind;
    if (kind == STALL) {
        if (now - h->last_stall < 60) return;
        h->last_stall = now;
    }
    if (kind == SLOW) {
        if (now - h->last_slow < 60) return;
        h->last_slow = now;
    }
    Report r = capture(h, now, kind, duration);
    if (h->profile) health_save(h->profile, &r);
}

static void suspend(Health *h) {
    h->active = false;
    h->suspended = h->pending;
    h->missing = false;
    h->next = 0;
}

const char *health_tick(Health *h, double now, bool eligible) {
    if (!h || !h->canvas || h->dead) return NULL;
    bool handshake = !h->pending && !h->last_tick && !h->next;
    if (now - h->last_tick > 3 || !eligible || h->hidden) suspend(h);
    h->last_tick = now;
    if (eligible && !h->hidden && !h->active) {
        h->active = true;
        h->since = now;
    }
    if (!h->active && !handshake) return NULL;
    if (h->pending) {
        if (!h->missing && now - h->since >= 15) {
            h->missing = true;
            incident(h, now, MISSING, now - h->since);
        }
        return NULL;
    }
    if (now < h->next) return NULL;
    h->pending = true;
    h->suspended = !h->active;
    h->since = now;
    h->next = now + 5;
    return h->ping;
}

static bool numbers(const char *s, uint32_t *values, unsigned count) {
    for (unsigned i = 0; i < count; i++) {
        if (*s++ != ',') return false;
        size_t n = strspn(s, "0123456789");
        if (!n || n > 10) return false;
        unsigned long long value = strtoull(s, NULL, 10);
        if (value > UINT32_MAX) return false;
        values[i] = (uint32_t)value;
        s += n;
    }
    return !*s;
}

static bool parse(Health *h, const char *s, Sample *sample) {
    uint32_t v[6];
    size_t n = strcspn(s, ",");
    if (!(n == 12 && strspn(s, "0123456789abcdef") == n) &&
        !(n == 7 && !strncmp(s, "unknown", 7))) return false;
    if (!numbers(s + n, v, 6)) return false;
    memset(h->live.revision, 0, sizeof h->live.revision);
    memcpy(h->live.revision, s, n);
    *sample = (Sample){.events=v[0], .updates=v[1], .rows=v[2], .pages=v[3],
                       .wasm_pages=v[4], .probe_ms=v[5]};
    return true;
}

void health_reply(Health *h, uint64_t epoch, double now, const char *response) {
    if (!h || h->epoch != epoch || !h->pending || h->dead) return;
    if (now - h->last_tick > 3) suspend(h);
    bool recovered = h->missing;
    h->pending = false;
    h->missing = false;
    if (!response || strnlen(response, 257) > 256) return;
    if (!strncmp(response, "H|", 2)) {
        h->hidden = true;
        suspend(h);
        return;
    }
    if (strncmp(response, "V|", 2) || !h->active || (h->suspended && !recovered)) return;
    double elapsed = now - h->since;
    Sample sample = {0};
    bool valid = parse(h, response + 2, &sample);
    if (elapsed >= 10) incident(h, now, SLOW, elapsed);
    if (valid && !h->suspended) {
        if (h->live.count == HISTORY) {
            memmove(h->sampled, h->sampled + 1, (HISTORY - 1) * sizeof(double));
            memmove(h->live.samples, h->live.samples + 1, (HISTORY - 1) * sizeof sample);
            h->live.count--;
        }
        sample.ping_ms = ms(elapsed);
        h->sampled[h->live.count] = now;
        h->live.samples[h->live.count++] = sample;
    }
}

void health_terminated(Health *h, double now) {
    if (!h || !h->canvas || h->dead) return;
    h->dead = true;
    incident(h, now, TERMINATED, 0);
}

bool health_message(Health *h, double now, const char *message) {
    if (!h || !h->canvas || h->dead || !message || strnlen(message, 257) > 256) return false;
    char prefix[32];
    snprintf(prefix, sizeof prefix, "%" PRIu64 "|", h->epoch);
    if (strncmp(prefix, message, strlen(prefix))) return false;
    const char *s = message + strlen(prefix);
    size_t n = strcspn(s, "|");
    if (n > 40 || !s[n]) return false;
    char kind[41] = {0};
    memcpy(kind, s, n);
    Sample sample;
    if (s[n+1] && !parse(h, s+n+1, &sample)) return false;
    uint32_t v[3];
    if (!strcmp(kind, "copy")) return true;
    if (!strcmp(kind, "hidden")) {
        h->hidden = true;
        suspend(h);
    } else if (!strcmp(kind, "visible")) h->hidden = false;
    else if (!strcmp(kind, "page") || !strcmp(kind, "burst")) {
        h->live.activity = kind[0] == 'p' ? PAGE : BURST;
        h->activity_at = now;
    } else if (!strcmp(kind, "recovered") && h->failure == STALL) h->failure = LIVE;
    else if (!strcmp(kind, "stall") && h->active && now - h->last_tick <= 3) incident(h, now, STALL, 0);
    else if (!strcmp(kind, "trap")) incident(h, now, TRAP, 0);
    else if (!strncmp(kind, "panic", 5) && numbers(kind + 5, v, 3) && h->failure != PANIC) {
        h->live.file = v[0]; h->live.line = v[1]; h->live.column = v[2];
        incident(h, now, PANIC, 0);
    }
    return false;
}

bool health_warning(const Health *h) {
    return h && (h->missing || h->dead || h->failure >= TRAP);
}

static size_t describe(char *out, size_t size, const Report *r) {
    static const char *const kinds[] = {"live", "heartbeat_recovered", "heartbeat_missing",
        "render_stalled", "web_content_terminated", "wasm_trap", "wasm_panic"};
    static const char *const activities[] = {"none", "pagination", "burst"};
    size_t used = snprintf(out, size,
        "%s unix_ms=%" PRIu64 " web=%.12s helper=unknown duration_ms=%u\n"
        "last_begin=%s age_ms=%u source=%u:%u:%u\n"
        "age_ms ping_ms events_total updates_total rows pages_total wasm_pages probe_ms\n",
        kinds[r->kind], r->unix_ms, r->revision, r->duration_ms,
        activities[r->activity], r->activity_age_ms, r->file, r->line, r->column);
    for (unsigned i = 0; i < r->count && used < size; i++) {
        const Sample *s = &r->samples[i];
        used += snprintf(out + used, size - used, "%u %u %u %u %u %u %u %u\n",
            s->age_ms, s->ping_ms, s->events, s->updates, s->rows, s->pages,
            s->wasm_pages, s->probe_ms);
    }
    return used;
}

char *health_copy(Health *h) {
    if (!h || !h->canvas) return NULL;
    const size_t size = 4096;
    char *text = malloc(size);
    if (!text) return NULL;
    Report last;
    size_t used = snprintf(text, size, "Saturn desktop / latest incident\n");
    if (h->profile && health_latest(h->profile, &last))
        used += describe(text + used, size - used, &last);
    else used += snprintf(text + used, size - used, "none available\n");
    Report live = capture(h, h->last_tick, LIVE, 0);
    if (used < size) used += snprintf(text + used, size - used, "\nCurrent window\n");
    if (used < size) describe(text + used, size - used, &live);
    return text;
}
