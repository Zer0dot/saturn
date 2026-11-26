#include <errno.h>
#include <fcntl.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <unistd.h>

static void report(const char *message, unsigned long size) {
    while (size) {
        ssize_t count = write(STDOUT_FILENO, message, size);
        if (count < 0 && errno == EINTR)
            continue;
        if (count <= 0)
            _exit(2);
        message += count;
        size -= (unsigned long)count;
    }
    for (;;)
        pause();
}

#define REPORT(message) report(message, sizeof(message) - 1)

int main(void) {
    if (getpid() != 1)
        return 1;
    if (mkdir("/fixture", 0700) ||
        mount("tmpfs", "/fixture", "tmpfs", MS_NODEV | MS_NOSUID, "size=64k") ||
        chdir("/fixture"))
        REPORT("fixture setup failed\n");
    int canary = open("guest-canary", O_WRONLY | O_CREAT | O_EXCL, 0600);
    if (canary < 0 || write(canary, "guest", 5) != 5 || close(canary))
        REPORT("guest canary failed\n");
    if (umount2("/fixture", 0) != -1 || errno != EBUSY)
        REPORT("expected busy detach did not occur\n");
    REPORT("SATURN_SYNTHETIC_DETACH_BUSY\n");
}
