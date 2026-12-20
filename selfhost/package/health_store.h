#ifndef SATURN_HEALTH_STORE_H
#define SATURN_HEALTH_STORE_H
#include <stdint.h>
#include <stdbool.h>

enum Kind { LIVE, SLOW, MISSING, STALL, TERMINATED, TRAP, PANIC };
enum Activity { NONE, PAGE, BURST };
typedef struct {
    uint32_t age_ms, ping_ms, events, updates, rows, pages, wasm_pages, probe_ms;
} Sample;
#define HISTORY 13
typedef struct {
    uint64_t unix_ms;
    uint32_t kind, duration_ms, activity, activity_age_ms, file, line, column, count;
    char revision[13]; // NUL terminated: 12 lowercase hex or "unknown"
    Sample samples[HISTORY];
} Report;
// Copies input; bounded asynchronous write. Same private profile for all windows.
void health_save(const char *profile, const Report *report);
// Latest persisted or pending report. User initiated only.
bool health_latest(const char *profile, Report *report);
#endif
