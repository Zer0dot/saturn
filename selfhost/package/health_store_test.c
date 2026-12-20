#undef NDEBUG
#include "health_store.c"
#include <assert.h>
#include <stdlib.h>
#include <sys/wait.h>

static char profile[] = "/tmp/saturn-health-XXXXXX";

static Report incident(unsigned id) {
    return (Report){.kind = PANIC, .unix_ms = id, .revision = "012345abcdef",
                    .count = 1, .samples = {{.events = id}}};
}

static void drain(void) {
    pthread_mutex_lock(&mutex);
    while (running) pthread_cond_wait(&idle, &mutex);
    pthread_mutex_unlock(&mutex);
}

static Journal stored(void) {
    Journal disk;
    int fd = open(FILE_NAME, O_RDONLY);
    struct stat st;
    assert(fd >= 0 && fstat(fd, &st) == 0);
    assert((st.st_mode & 0777) == 0600 && st.st_size == sizeof(disk));
    assert(read(fd, &disk, sizeof(disk)) == sizeof(disk));
    assert(close(fd) == 0 && disk.format == FORMAT);
    return disk;
}

static void bad_record(Report r) {
    Journal disk = {.format = FORMAT, .reports = {r}};
    int fd = open(FILE_NAME, O_WRONLY | O_TRUNC);
    assert(fd >= 0 && write(fd, &disk, sizeof(disk)) == sizeof(disk));
    assert(close(fd) == 0);
    assert(!health_latest(profile, &r));
}

static void validation(void) {
    Report r = incident(6);
    memcpy(r.revision, "unknown\0SECRT", 13);
    r.samples[2].updates = 42;
    health_save(profile, &r);
    drain();
    assert(health_latest(profile, &r) && !strcmp(r.revision, "unknown"));
    Journal disk = stored();
    assert(!disk.reports[0].revision[8] && !disk.reports[0].samples[2].updates);
    assert(chmod(FILE_NAME, 0644) == 0 && !health_latest(profile, &r));
    assert(chmod(FILE_NAME, 0600) == 0);
    assert(chmod(profile, 0755) == 0 && !health_latest(profile, &r));
    assert(chmod(profile, 0700) == 0);
    assert(rename(FILE_NAME, "target") == 0 && symlink("target", FILE_NAME) == 0);
    assert(!health_latest(profile, &r));
    assert(unlink(FILE_NAME) == 0 && rename("target", FILE_NAME) == 0);
    assert(truncate(FILE_NAME, sizeof(disk) + 1) == 0 && !health_latest(profile, &r));
    assert(truncate(FILE_NAME, sizeof(disk) - 1) == 0 && !health_latest(profile, &r));
    r = incident(1);
    r.revision[12] = 'a';
    bad_record(r);
    r = incident(1);
    strcpy(r.revision, "SECRET");
    bad_record(r);
    r = incident(1);
    r.count = HISTORY + 1;
    bad_record(r);
    r = incident(1);
    r.kind = PANIC + 1;
    bad_record(r);
    r = incident(1);
    r.activity = BURST + 1;
    bad_record(r);
}

static void concurrent_helpers(void) {
    pid_t children[KEEP];
    int lock = open(LOCK_NAME, O_RDWR | O_CREAT, 0600);
    assert(lock >= 0 && !flock(lock, LOCK_EX));
    for (unsigned i = 0; i < KEEP; i++) {
        children[i] = fork();
        assert(children[i] >= 0);
        if (children[i] == 0) {
            close(lock);
            Report r = incident(i + 1);
            health_save(profile, &r);
            drain();
            _exit(0);
        }
    }
    close(lock);
    for (int i = 0; i < KEEP; i++) {
        int status;
        assert(waitpid(children[i], &status, 0) == children[i]);
        assert(WIFEXITED(status) && !WEXITSTATUS(status));
    }
    Journal disk = stored();
    unsigned seen = 0;
    for (int i = 0; i < KEEP; i++) {
        Report *r = &disk.reports[i];
        assert(r->unix_ms <= KEEP && r->samples[0].events == r->unix_ms);
        seen |= 1u << r->unix_ms;
    }
    assert(seen == (2u << KEEP) - 2);
}

static void burst_and_disk_failure(void) {
    int lock = open(LOCK_NAME, O_RDWR);
    assert(lock >= 0 && !flock(lock, LOCK_EX));
    Report r;
    for (unsigned i = 1; i <= 100; i++) {
        r = incident(i);
        health_save(profile, &r);
    }
    assert(health_latest(profile, &r) && r.unix_ms == 100);
    close(lock);
    drain();
    Journal disk = stored();
    for (unsigned i = 0; i < KEEP; i++) assert(disk.reports[i].unix_ms == 100 - i);
    assert(mkdir(TEMP_NAME, 0700) == 0);
    r = incident(101);
    health_save(profile, &r);
    drain();
    assert(stored().reports[0].unix_ms == 100);
    assert(health_latest(profile, &r) && r.unix_ms == 101);
    assert(rmdir(TEMP_NAME) == 0);
    r = incident(102);
    health_save(profile, &r);
    drain();
    assert(stored().reports[0].unix_ms == 102);
}

static void delayed_helper(void) {
    const unsigned expected[] = {102, 100, 99, 98, 97};
    assert(unlink(FILE_NAME) == 0);
    for (unsigned i = 0; i < KEEP; i++) {
        Report newer = incident(expected[i]);
        health_save(profile, &newer);
    }
    drain();
    Report r = incident(1);
    health_save(profile, &r);
    drain();
    Journal disk = stored();
    for (unsigned i = 0; i < KEEP; i++) assert(disk.reports[i].unix_ms == expected[i]);
    assert(health_latest(profile, &r) && r.unix_ms == 102);
    int lock = open(LOCK_NAME, O_RDWR);
    assert(lock >= 0 && !flock(lock, LOCK_EX));
    r = incident(101);
    health_save(profile, &r);
    assert(health_latest(profile, &r) && r.unix_ms == 102);
    r = incident(102);
    r.kind = STALL;
    health_save(profile, &r);
    assert(health_latest(profile, &r) && r.kind == STALL);
    close(lock);
    drain();
    disk = stored();
    assert(disk.reports[0].kind == STALL && disk.reports[1].kind == PANIC);
    assert(disk.reports[2].unix_ms == 101 && disk.reports[4].unix_ms == 99);
}

int main(void) {
    alarm(30);
    assert(mkdtemp(profile) && chdir(profile) == 0);
    Report r;
    assert(!health_latest(profile, &r) && access(LOCK_NAME, F_OK) < 0);
    concurrent_helpers();
    validation();
    burst_and_disk_failure();
    delayed_helper();
    assert(unlink(FILE_NAME) == 0 && unlink(LOCK_NAME) == 0);
    assert(chdir("/") == 0 && rmdir(profile) == 0);
    return 0;
}
