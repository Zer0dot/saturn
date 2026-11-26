/* The fixture explicitly lends the test endpoint to each writer. No process
 * discovery, external target or actual broker: only a one-byte marker. */
#define main launcher_main
#include "tool-job.c"
#undef main
#include <assert.h>

static int marker(int outside) {
    int pair[2], on = 1;
    assert(socketpair(AF_UNIX, SOCK_STREAM, 0, pair) == 0);
    assert(setsockopt(pair[0], SOL_SOCKET, SO_PASSCRED, &on, sizeof(on)) == 0);
    // The caller's next child is PID1. Only its own descendant may originate
    // an action frame; possessing the very same endpoint outside isn't enough.
    pid_t receiver = fork();
    assert(receiver >= 0);
    if (!receiver) {
        assert(getpid() == 1);
        if (!outside) {
            pid_t sender = fork();
            assert(sender >= 0);
            if (!sender)
                _exit(write(pair[1], "X", 1) == 1 ? 0 : 1);
        }
        struct pollfd p = {.fd = pair[0], .events = POLLIN};
        assert(poll(&p, 1, 5000) == 1);
        char byte;
        _exit(receive_job(pair[0], &byte, 1) == 1 && byte == 'X' ? 0 : 1);
    }
    if (outside)
        assert(write(pair[1], "X", 1) == 1);
    int status;
    assert(waitpid(receiver, &status, 0) == receiver && WIFEXITED(status));
    close(pair[0]);
    close(pair[1]);
    return WEXITSTATUS(status);
}
static void mount_policy(void) {
    pid_t child = fork();
    assert(child >= 0);
    if (!child) {
        assert(prctl(PR_SET_NO_NEW_PRIVS, 1L, 0L, 0L, 0L) == 0);
        assert(restrict_mounts() == 0);
        // An empty target and invalid tree descriptor can't mutate anything
        // even if the admission policy regresses.
        assert(syscall(SYS_open_tree, -1L, "", 0L) < 0 && errno == EPERM);
        assert(syscall(SYS_move_mount, -1L, "", -1L, "", 0L) < 0 && errno == EPERM);
        execl("/bin/true", "true", (char *)NULL);
        _exit(1);
    }
    int status;
    assert(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

int main(void) {
    mount_policy();
    for (int outside = 0; outside <= 1; outside++) {
        pid_t fixture = fork();
        assert(fixture >= 0);
        if (!fixture) {
            assert(unshare(CLONE_NEWPID) == 0);
            _exit(marker(outside) == (outside ? 126 : 0) ? 0 : 1);
        }
        int status;
        assert(waitpid(fixture, &status, 0) == fixture && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    }
    puts("tool action: in-job sender accepted, outside sender denied");
}
