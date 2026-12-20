#include "health.h"
#include "health_store.h"
#include <assert.h>
#include <stdlib.h>
#include <string.h>
#include <stdio.h>

#define SNAP "abcdef012345,102,4000,9000,3,512,19"
static Report saved;
static unsigned writes;

void health_save(const char *profile, const Report *r) {
    assert(!strcmp(profile, "test"));
    saved = *r;
    writes++;
}

bool health_latest(const char *profile, Report *r) {
    assert(!strcmp(profile, "test"));
    *r = saved;
    return writes != 0;
}

static void pending(Health *h, int first, int last) {
    for (int i = first; i <= last; i++) assert(!health_tick(h, i, true));
}

static void foreground_only(void) {
    Health *h = health_new("test");
    uint64_t old = health_commit(h, true);
    assert(health_tick(h, 1, true));
    pending(h, 2, 15);
    assert(!health_tick(h, 16, false));
    pending(h, 17, 30);
    pending(h, 130, 144);
    health_reply(h, old, 144, "V|" SNAP);
    assert(!writes && !health_warning(h));
    assert(health_tick(h, 145, true));
    health_reply(h, old, 145, "H|" SNAP);
    pending(h, 146, 175);
    assert(!health_message(h, 176, "1|visible|"));
    assert(health_tick(h, 176, true));
    assert(health_commit(h, false) == 0);
    health_terminated(h, 177);
    pending(h, 178, 200);
    uint64_t current = health_commit(h, true);
    assert(health_tick(h, 201, true));
    health_reply(h, old, 202, "V|" SNAP);
    pending(h, 202, 215);
    assert(!writes && !health_message(h, 216, "1|copy|"));
    pending(h, 216, 230);
    assert(health_warning(h) && writes == 1 && saved.kind == MISSING);
    health_reply(h, current, 231, "V|" SNAP);
    assert(!health_warning(h) && writes == 2 && saved.kind == SLOW && saved.duration_ms == 30000);
    assert(health_tick(h, 232, true));
    pending(h, 233, 242);
    health_reply(h, current, 242, "V|" SNAP);
    assert(writes == 2);
    health_free(h);
}

static void modal_and_termination(void) {
    Health *h = health_new("test");
    uint64_t epoch = health_commit(h, true);
    writes = 0;
    assert(health_tick(h, 1, true));
    assert(!health_tick(h, 2, false));
    health_message(h, 2, "1|stall|" SNAP);
    assert(!writes);
    pending(h, 3, 20);
    assert(writes == 1 && saved.kind == MISSING);
    health_reply(h, epoch, 20, "V|" SNAP);
    assert(writes == 2 && saved.kind == SLOW && saved.duration_ms == 17000);
    health_message(h, 20, "1|stall|" SNAP);
    assert(saved.kind == STALL);
    health_terminated(h, 21);
    assert(saved.kind == TERMINATED);
    health_free(h);
}

static void bounded_prehistory(void) {
    Health *h = health_new("test");
    uint64_t epoch = health_commit(h, true);
    writes = 0;
    for (int i = 0; i < 600; i++) {
        const char *script = health_tick(h, i, true);
        assert((i % 5 == 0) == (script != NULL));
        if (script) health_reply(h, epoch, i + .25, "V|" SNAP);
    }
    assert(!writes && health_tick(h, 600, true));
    health_message(h, 601, "1|page|" SNAP);
    pending(h, 601, 616);
    assert(writes == 1 && saved.kind == MISSING && saved.activity == PAGE);
    assert(saved.count == 12 && saved.samples[0].ping_ms == 250);
    assert(saved.samples[0].rows == 9000 && saved.samples[0].events == 102);
    pending(h, 617, 690);
    health_reply(h, epoch, 690, "V|" SNAP);
    assert(writes == 2 && saved.count == 12 && saved.kind == SLOW && saved.activity == PAGE);
    assert(health_message(h, 691, "1|copy|"));
    char *text = health_copy(h);
    assert(strstr(text, "heartbeat_recovered") && strstr(text, "last_begin=pagination"));
    assert(strstr(text, "Current window\nlive") && strstr(text, "90000 102 4000"));
    free(text);
    health_free(h);
}

static void narrow_signals(void) {
    writes = 0;
    Health *h = health_new("test");
    health_commit(h, true);
    assert(health_tick(h, 1, true));
    health_reply(h, 1, 1, "V|#operator=CANARY,2,3,4,5,6,7");
    const char *bad[] = {"1|panic,42,2,3|/home/CANARY", "2|panic,42,2,3|", "1|copy|CANARY",
        "1|panic,4294967296,2,3|", "1|panic,0,-1,2|", "1|panic,2,3,4,5|", "1|reload|"};
    for (unsigned i = 0; i < sizeof bad / sizeof *bad; i++) assert(!health_message(h, 2, bad[i]));
    assert(!writes);
    for (int i = 0; i < 10000; i++) {
        health_message(h, 3, "1|stall|" SNAP);
        health_message(h, 3, "1|recovered|" SNAP);
    }
    assert(writes == 1 && saved.kind == STALL);
    health_message(h, 4, "1|trap|" SNAP);
    assert(writes == 2 && saved.kind == TRAP);
    health_message(h, 4, "1|panic,42,20,1|" SNAP);
    health_message(h, 4, "1|trap|" SNAP);
    health_terminated(h, 5);
    assert(writes == 3 && saved.kind == PANIC && saved.file == 42);
    health_commit(h, true);
    char *report = health_copy(h);
    assert(strstr(report, "wasm_panic") && strstr(report, "source=42:20:1") && !strstr(report, "CANARY"));
    free(report);
    health_terminated(h, 6);
    health_terminated(h, 7);
    assert(health_warning(h) && writes == 4 && saved.kind == TERMINATED);
    health_free(h);
}

int main(void) {
    foreground_only();
    modal_and_termination();
    bounded_prehistory();
    narrow_signals();
}
