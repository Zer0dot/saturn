#include "health_store.h"

#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <pthread.h>
#include <stdio.h>
#include <string.h>
#include <sys/file.h>
#include <sys/stat.h>
#include <unistd.h>

#define KEEP 5
#define FILE_NAME "health.bin"
#define TEMP_NAME "health.tmp"
#define LOCK_NAME "health.lock"
#define FORMAT UINT64_C(0x53415455524e0001)

typedef struct {
    uint64_t format;
    Report reports[KEEP];
} Journal;
_Static_assert(sizeof(Journal) <= 32768, "health journal limit");

// Never serialize caller padding, bytes past a NUL, or unused samples.
static bool sanitize(Report *out, const Report *in) {
    if (in->kind < SLOW || in->kind > PANIC || in->activity > BURST ||
        in->count > HISTORY || !in->unix_ms)
        return false;
    memset(out, 0, sizeof(*out));
    if (!memcmp(in->revision, "unknown", sizeof("unknown"))) {
        memcpy(out->revision, "unknown", sizeof("unknown"));
    } else {
        if (in->revision[12] || strspn(in->revision, "0123456789abcdef") != 12)
            return false;
        memcpy(out->revision, in->revision, 12);
    }
    out->unix_ms = in->unix_ms;
    out->kind = in->kind;
    out->duration_ms = in->duration_ms;
    out->activity = in->activity;
    out->activity_age_ms = in->activity_age_ms;
    out->file = in->file;
    out->line = in->line;
    out->column = in->column;
    out->count = in->count;
    memcpy(out->samples, in->samples, in->count * sizeof(Sample));
    return true;
}

static bool private_fd(int fd, bool directory, off_t *size) {
    struct stat st;
    if (fstat(fd, &st) != 0) return false;
    if (size) *size = st.st_size;
    return st.st_uid == geteuid() && !(st.st_mode & 077) &&
           (directory ? S_ISDIR(st.st_mode) : S_ISREG(st.st_mode) && st.st_nlink == 1);
}

static int open_profile(const char *profile) {
    if (!profile || profile[0] != '/' || profile[strlen(profile) - 1] == '/') return -1;
    int dir = open(profile, O_RDONLY | O_DIRECTORY | O_CLOEXEC | O_NOFOLLOW);
    if (dir >= 0 && !private_fd(dir, true, NULL)) {
        close(dir);
        return -1;
    }
    return dir;
}

// Helpers can acquire the lock out of incident order. New arrivals win ties.
static void insert(Report reports[KEEP], const Report *entry) {
    size_t i = 0;
    while (i < KEEP && reports[i].unix_ms > entry->unix_ms) i++;
    if (i == KEEP) return;
    memmove(reports + i + 1, reports + i, (KEEP - i - 1) * sizeof(Report));
    memcpy(reports + i, entry, sizeof(Report));
}

// Atomic replacement makes readers independent of a blocked or dead writer.
static bool load(int dir, Journal *journal) {
    int fd = openat(dir, FILE_NAME, O_RDONLY | O_NONBLOCK | O_CLOEXEC | O_NOFOLLOW);
    if (fd < 0) return errno == ENOENT;
    Journal disk;
    off_t size;
    bool ok = private_fd(fd, false, &size);
    if (ok && size == sizeof(disk)) {
        ok = read(fd, &disk, sizeof(disk)) == sizeof(disk);
        if (ok && disk.format == FORMAT) {
            for (int i = KEEP - 1; i >= 0; i--) {
                Report clean;
                if (sanitize(&clean, &disk.reports[i]) &&
                    !memcmp(&clean, &disk.reports[i], sizeof(clean)))
                    insert(journal->reports, &clean);
            }
        }
    }
    close(fd);
    return ok;
}

static bool replace(int dir, const Journal *journal) {
    // Reclaim a partial write only under the cross-process lock.
    unlinkat(dir, TEMP_NAME, 0);
    int fd = openat(dir, TEMP_NAME, O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC | O_NOFOLLOW, 0600);
    if (fd < 0) return false;
    bool ok = private_fd(fd, false, NULL) &&
              write(fd, journal, sizeof(*journal)) == sizeof(*journal)
              && fsync(fd) == 0;
    if (close(fd) != 0 || !ok || renameat(dir, TEMP_NAME, dir, FILE_NAME) != 0) {
        unlinkat(dir, TEMP_NAME, 0);
        return false;
    }
    return true;
}

static bool persist(const char *profile, const Report *batch, size_t count) {
    int dir = open_profile(profile);
    if (dir < 0) return false;
    int lock = openat(dir, LOCK_NAME, O_RDWR | O_CREAT | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK, 0600);
    Journal journal = {.format = FORMAT};
    bool ok = lock >= 0 && private_fd(lock, false, NULL) &&
              flock(lock, LOCK_EX) == 0 && load(dir, &journal);
    if (ok) {
        while (count) insert(journal.reports, &batch[--count]);
        ok = replace(dir, &journal);
    }
    if (lock >= 0) close(lock);
    close(dir);
    return ok;
}

// One profile per helper. Keep the newest incident available even on I/O failure.
static pthread_mutex_t mutex = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t idle = PTHREAD_COND_INITIALIZER;
static char path[PATH_MAX];
static Report pending[KEEP];
static size_t queued;
static bool running;
static Report unsaved;

static void *writer(void *unused) {
    (void)unused;
    pthread_detach(pthread_self());
    pthread_mutex_lock(&mutex);
    while (queued) {
        Report batch[KEEP];
        size_t count = queued;
        memcpy(batch, pending, count * sizeof(Report));
        memset(pending, 0, sizeof(pending));
        queued = 0;
        pthread_mutex_unlock(&mutex);
        bool ok = persist(path, batch, count);
        pthread_mutex_lock(&mutex);
        if (ok && batch[0].unix_ms >= unsaved.unix_ms) unsaved = pending[0];
    }
    running = false;
    pthread_cond_broadcast(&idle);
    pthread_mutex_unlock(&mutex);
    return NULL;
}

void health_save(const char *profile, const Report *report) {
    Report clean;
    if (!profile || profile[0] != '/' || strlen(profile) >= sizeof(path) ||
        !report || !sanitize(&clean, report)) return;
    pthread_mutex_lock(&mutex);
    if (!running || !strcmp(path, profile)) {
        if (!running && strcmp(path, profile)) {
            unsaved.unix_ms = 0;
            strcpy(path, profile);
        }
        if (queued < KEEP) queued++;
        insert(pending, &clean);
        if (clean.unix_ms >= unsaved.unix_ms) unsaved = clean;
        if (!running) {
            pthread_t thread;
            running = pthread_create(&thread, NULL, writer, NULL) == 0;
            if (!running) {
                memset(pending, 0, sizeof(pending));
                queued = 0;
            }
        }
    }
    pthread_mutex_unlock(&mutex);
}

bool health_latest(const char *profile, Report *report) {
    if (!profile || !report) return false;
    pthread_mutex_lock(&mutex);
    Report local = {0};
    if (!strcmp(path, profile)) local = unsaved;
    pthread_mutex_unlock(&mutex);
    Journal journal = {0};
    int dir = open_profile(profile);
    if (dir >= 0) {
        load(dir, &journal);
        close(dir);
    }
    if (journal.reports[0].unix_ms > local.unix_ms) local = journal.reports[0];
    if (!local.unix_ms) return false;
    *report = local;
    return true;
}
