#ifndef SATURN_HEALTH_H
#define SATURN_HEALTH_H
#include <stdbool.h>
#include <stdint.h>

typedef struct Health Health;
// Absolute, private per-port profile directory (create before use).
Health *health_new(const char *profile);
void health_free(Health *h);
// Install once, isolated top frame at document start. Caller frees returned script.
char *health_script(const char *origin);
// Commit on every main document replacement (including ineligible). Zero if disabled.
uint64_t health_commit(Health *h, bool canvas);
// All calls on UI thread. Seconds, monotonic. Tick every second, also on transitions.
// Pass false when navigating, inactive, occluded, modal or not canvas.
// Non-NULL: evaluate returned script in same isolated main world (borrowed string).
// Also tick immediately after commit. Capture current epoch for the reply.
const char *health_tick(Health *h, double now, bool eligible);
void health_reply(Health *h, uint64_t epoch, double now, const char *response);
void health_terminated(Health *h, double now);
// Only from isolated saturnHealth handler, after native canvas checks.
// True requests clipboard copy using health_copy().
bool health_message(Health *h, double now, const char *message);
// Nonmodal native recovery banner visible while true. Refresh after each call.
bool health_warning(const Health *h);
// User gesture only. Caller frees returned report. NULL if unavailable.
char *health_copy(Health *h);
#endif
