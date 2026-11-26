/* Trusted, non-setuid sibling of the worker launcher. Only core invokes it with
 * pinned handles. No worker interpreter, loader or package hook runs at setup. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <grp.h>
#include <limits.h>
#include <linux/audit.h>
#include <linux/capability.h>
#include <linux/filter.h>
#include <linux/mount.h>
#include <linux/seccomp.h>
#include <linux/securebits.h>
#include <poll.h>
#include <sched.h>
#include <signal.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/prctl.h>
#include <sys/stat.h>
#include <sys/socket.h>
#include <sys/signalfd.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static int control = -1;
static void fail(const char *op) {
    int err = errno;
    dprintf(control, "launch failure: %s: %s\n", op, strerror(err));
    _exit(125);
}
#define CHECK(expr)                                                                                     \
    do {                                                                                                \
        if ((expr) < 0)                                                                                 \
            fail(#expr);                                                                                \
    } while (0)

/* Keep in sync with the Python anchor and Rust managed exec filters. */
static int restrict_mounts(void) {
#if __SIZEOF_POINTER__ == 8 && (defined(__x86_64__) || defined(__aarch64__))
#ifdef __x86_64__
#define WORKER_ARCH AUDIT_ARCH_X86_64
#else
#define WORKER_ARCH AUDIT_ARCH_AARCH64
#endif
#define DENY(nr) BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, (nr), 0, 1), \
                 BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | EPERM)
    struct sock_filter rules[] = {
        BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, arch)),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, WORKER_ARCH, 1, 0),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_KILL_PROCESS),
        BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, nr)),
        BPF_JUMP(BPF_JMP | BPF_JGE | BPF_K, 0x40000000, 0, 1),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_KILL_PROCESS),
        DENY(SYS_mount), DENY(SYS_umount2), DENY(SYS_pivot_root),
        DENY(SYS_open_tree), DENY(SYS_move_mount), DENY(SYS_fsopen),
        DENY(SYS_fsconfig), DENY(SYS_fsmount), DENY(SYS_fspick),
        DENY(SYS_mount_setattr), DENY(467), /* open_tree_attr */
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
    };
#undef DENY
#undef WORKER_ARCH
    struct sock_fprog program = {.len = sizeof(rules) / sizeof(rules[0]), .filter = rules};
    return prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, &program, 0L, 0L);
#else
    errno = ENOSYS;
    return -1;
#endif
}

static int fd(const char *s) {
    char *end;
    long n = strtol(s, &end, 10);
    if (*s == '\0' || *end || n < 3 || n > INT_MAX) {
        errno = EINVAL;
        fail("fd");
    }
    return (int)n;
}

static void bind_tree(const char *src, const char *dest, int readonly) {
    CHECK(mount(src, dest, NULL, MS_BIND | MS_REC, NULL));
    // Preserve existing read-only restrictions on nested operator shares.
    struct mount_attr attrs = {.attr_set = MOUNT_ATTR_NODEV | MOUNT_ATTR_NOSUID |
                                           (readonly ? MOUNT_ATTR_RDONLY : 0)};
    CHECK(syscall(SYS_mount_setattr, AT_FDCWD, dest, AT_RECURSIVE, &attrs, sizeof(attrs)));
}

static int status_code(int s) {
    return WIFEXITED(s) ? WEXITSTATUS(s) : 128 + WTERMSIG(s);
}

static void status_line(const char *format, const char *arg) {
    dprintf(control, format, arg);
    _exit(126);
}

static void map_self(const char *path, const char *line) {
    int f = open(path, O_WRONLY | O_CLOEXEC);
    if (f < 0)
        fail(path);
    if (write(f, line, strlen(line)) != (ssize_t)strlen(line))
        fail("map job identity");
    CHECK(close(f));
}

static void private_identity(const char *mapped_ids) {
    unsigned uid, gid;
    char trailing;
    if (sscanf(mapped_ids, "%u:%u%c", &uid, &gid, &trailing) != 2 || uid == 0 || gid == 0) {
        errno = EINVAL;
        fail("managed worker identity");
    }
    CHECK(setresgid(gid, gid, gid));
    CHECK(setresuid(uid, uid, uid));
    // Equal outer workspace ownership, but *sibling* user namespaces: worker
    // root has no capabilities in the job user namespace, or vice versa.
    CHECK(prctl(PR_SET_DUMPABLE, 1));
    CHECK(unshare(CLONE_NEWUSER));
    char map[48];
    snprintf(map, sizeof(map), "0 %u 1\n", uid);
    map_self("/proc/self/uid_map", map);
    map_self("/proc/self/setgroups", "deny");
    snprintf(map, sizeof(map), "0 %u 1\n", gid);
    map_self("/proc/self/gid_map", map);
    if (getuid() || getgid()) {
        errno = EINVAL;
        fail("private identity mapping");
    }
}

// Only messages from this PID namespace (or a descendant) have a positive
// translated pid. SO_PASSCRED on every recvmsg, rather than SO_PEERCRED at
// socket creation, binds requests even if the socket changes hands.
static ssize_t receive_job(int sock, void *out, size_t size) {
    union {
        struct cmsghdr align;
        char data[CMSG_SPACE(sizeof(struct ucred))];
    } c;
    struct iovec iov = {out, size};
    struct msghdr msg = {
        .msg_iov = &iov, .msg_iovlen = 1, .msg_control = c.data, .msg_controllen = sizeof(c.data)};
    ssize_t n = recvmsg(sock, &msg, MSG_DONTWAIT | MSG_CMSG_CLOEXEC);
    if (n <= 0)
        return n;
    struct cmsghdr *first = CMSG_FIRSTHDR(&msg);
    if ((msg.msg_flags & MSG_CTRUNC) || !first || first->cmsg_level != SOL_SOCKET ||
        first->cmsg_type != SCM_CREDENTIALS || first->cmsg_len != CMSG_LEN(sizeof(struct ucred)) ||
        CMSG_NXTHDR(&msg, first) || ((struct ucred *)CMSG_DATA(first))->pid <= 1)
        status_line("action denied: %s\n",
                    "request is not from the job"); // exiting closes any ancillary fds
    return n;
}

static void arm_parent(int parent) {
    CHECK(prctl(PR_SET_PDEATHSIG, SIGKILL));
    struct pollfd alive = {.fd = parent, .events = POLLIN};
    if (poll(&alive, 1, 0) != 0)
        _exit(125);
}

// PID1 accepts at most one request while the entrypoint is live. Finish its
// response before reading another; never drain buffered actions on exit. The
// runtime owns action count, JSON parsing, authorization and pending decisions.
static void relay(pid_t main, int app, int host, int parent) {
    sigset_t mask;
    sigemptyset(&mask);
    sigaddset(&mask, SIGCHLD);
    CHECK(sigprocmask(SIG_BLOCK, &mask, NULL));
    int sigfd = signalfd(-1, &mask, SFD_CLOEXEC);
    CHECK(sigfd);
    // No privileged credentials, filesystem or namespace handles in parser.
    // Changing IDs clears PDEATHSIG: explicitly rearm and recheck parent.
    CHECK(prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0));
    CHECK(setresgid(65534, 65534, 65534));
    CHECK(setresuid(65534, 65534, 65534));
    CHECK(prctl(PR_SET_DUMPABLE, 0));
    arm_parent(parent);
    int keep[] = {app, host, control, sigfd};
    // Descriptors are not necessarily adjacent. Drop every unlisted range.
    unsigned start = 0;
    for (;;) {
        unsigned next = ~0u;
        for (size_t i = 0; i < sizeof(keep) / sizeof(*keep); i++)
            if ((unsigned)keep[i] >= start && (unsigned)keep[i] < next)
                next = keep[i];
        if (start < next)
            CHECK(close_range(start, next == ~0u ? next : next - 1, 0));
        if (next == ~0u)
            break;
        start = next + 1;
    }
    enum { REQUEST, TO_HOST, RESPONSE, TO_APP, DONE } phase = REQUEST;
    char frame[65536];
    size_t len = 0, offset = 0;
    int input_eof = 0;
    for (;;) {
        int status;
        pid_t child;
        while ((child = waitpid(-1, &status, WNOHANG)) > 0) {
            if (child != main)
                continue;
            // Unaccepted bytes must not become authorized after main exits.
            char peek;
            if (phase != DONE &&
                (phase != REQUEST || len != 0 || recv(app, &peek, 1, MSG_PEEK | MSG_DONTWAIT) > 0))
                status_line(
                    "%s\n",
                    "tool exited with action unresolved; an action already sent may have taken effect");
            _exit(status_code(status)); // kernel synchronously tears down all descendants
        }
        if (child < 0 && errno != EINTR)
            fail("reap job");
        int socket = phase == REQUEST || phase == TO_APP ? app : host;
        int writing = phase == TO_HOST || phase == TO_APP;
        struct pollfd fds[] = {
            {.fd = sigfd, .events = POLLIN},
            {.fd = phase == DONE ? -1 : socket, .events = writing ? POLLOUT : POLLIN},
            {.fd = phase == REQUEST || phase == DONE || input_eof ? -1 : app, .events = POLLIN}};
        int ready = poll(fds, 3, -1);
        if (ready < 0 && errno == EINTR)
            continue;
        CHECK(ready);
        if (fds[0].revents) {
            struct signalfd_siginfo si;
            CHECK(read(sigfd, &si, sizeof(si)));
            continue;
        }
        if (fds[2].revents) {
            char peek;
            ssize_t n = recv(app, &peek, 1, MSG_PEEK | MSG_DONTWAIT);
            if (n > 0)
                status_line("%s\n", "pipelined action frames not supported");
            if (n == 0)
                input_eof = 1; // half-close after final request still permits its reply
            if (!fds[1].revents)
                continue;
        }
        ssize_t n;
        if (writing) {
            n = send(socket, frame + offset, len - offset, MSG_DONTWAIT | MSG_NOSIGNAL);
            if (n < 0 && (errno == EAGAIN || errno == EINTR))
                continue;
            CHECK(n);
            if ((offset += (size_t)n) == len) {
                phase = phase == TO_APP ? REQUEST : RESPONSE;
                offset = len = 0;
            }
        } else {
            size_t limit = phase == REQUEST ? 16384 : sizeof(frame);
            n = phase == REQUEST ? receive_job(socket, frame + len, limit - len)
                                 : recv(socket, frame + len, limit - len, MSG_DONTWAIT);
            if (n < 0 && (errno == EAGAIN || errno == EINTR))
                continue;
            CHECK(n);
            if (!n) {
                if (phase != REQUEST || len != 0)
                    status_line("%s\n", "incomplete action frame");
                CHECK(shutdown(host, SHUT_WR)); // clean between-request EOF to broker
                CHECK(shutdown(app, SHUT_WR)); // final reply is complete; mirror EOF back to the app
                phase = DONE;
                continue;
            }
            char *eol = memchr(frame + len, '\n', (size_t)n);
            len += (size_t)n;
            if (eol) {
                if (eol != frame + len - 1)
                    status_line("%s\n", "pipelined action frames not supported");
                phase = phase == REQUEST ? TO_HOST : TO_APP;
            } else if (len == limit)
                status_line("%s\n", "action frame exceeds limit");
        }
    }
}

// Core supplies: root baseline uid:gid control-fd broker-fd (tree-fd dest)... -- entry [deps...].
static void job_init(char **v, int parent) {
    if (getpid() != 1) {
        errno = EINVAL;
        fail("private PID namespace");
    }
    CHECK(unshare(CLONE_NEWNS | CLONE_NEWIPC | CLONE_NEWUTS));
    CHECK(mount(NULL, "/", NULL, MS_REC | MS_PRIVATE, NULL));
    CHECK(mount(v[1], v[1], NULL, MS_BIND, NULL));
    CHECK(chdir(v[1]));
    // This is the core-created root, NOT the running worker's writable overlay.
    const char *system_dirs[] = {"usr", "etc/ssl", "etc/alternatives"};
    for (size_t i = 0; i < sizeof(system_dirs) / sizeof(*system_dirs); i++) {
        char src[PATH_MAX];
        if (snprintf(src, sizeof(src), "%s/%s", v[2], system_dirs[i]) >= (int)sizeof(src))
            fail("baseline path");
        bind_tree(src, system_dirs[i], 1);
    }
    int entry = 6;
    for (; v[entry] && strcmp(v[entry], "--"); entry += 2) {
        int i = entry;
        if (!v[i + 1] || v[i + 1][0] != '/') {
            errno = EINVAL;
            fail("missing mount target");
        }
        int tree = fd(v[i]);
        struct mount_attr attrs = {.attr_set = MOUNT_ATTR_NODEV | MOUNT_ATTR_NOSUID};
        CHECK(syscall(SYS_mount_setattr, tree, "", AT_EMPTY_PATH | AT_RECURSIVE, &attrs, sizeof(attrs)));
        CHECK(syscall(SYS_move_mount, tree, "", AT_FDCWD, v[i + 1] + 1, MOVE_MOUNT_F_EMPTY_PATH));
    }
    if (!v[entry] || !v[++entry])
        fail("missing job entrypoint");
    const char *devices[] = {"/dev/null", "/dev/zero", "/dev/urandom", "/dev/random"};
    for (size_t i = 0; i < sizeof(devices) / sizeof(*devices); i++)
        CHECK(mount(devices[i], devices[i] + 1, NULL, MS_BIND, NULL));
    CHECK(mount("tmpfs", "tmp", "tmpfs", MS_NODEV | MS_NOSUID, "mode=1777,size=64M"));
    CHECK(mount("proc", "proc", "proc", MS_NODEV | MS_NOSUID | MS_NOEXEC, "subset=pid"));
    CHECK(syscall(SYS_pivot_root, ".", ".old"));
    CHECK(chdir("/"));
    CHECK(umount2("/.old", MNT_DETACH));
    CHECK(mount(NULL, "/", NULL, MS_REMOUNT | MS_BIND | MS_RDONLY | MS_NODEV | MS_NOSUID, NULL));
    CHECK(prctl(PR_SET_DUMPABLE, 0));
    CHECK(chdir(v[7]));
    CHECK(setgroups(0, NULL));

    int channel[2], on = 1;
    CHECK(socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, channel));
    CHECK(setsockopt(channel[0], SOL_SOCKET, SO_PASSCRED, &on, sizeof(on)));
    pid_t main = fork();
    CHECK(main);
    if (main == 0) {
        CHECK(close(fd(v[5]))); // host action socket never enters package code
        CHECK(close(channel[0]));
        private_identity(v[3]);
        CHECK(prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0));
        CHECK(prctl(PR_SET_SECUREBITS, SECBIT_NOROOT | SECBIT_NOROOT_LOCKED |
                                           SECBIT_NO_CAP_AMBIENT_RAISE |
                                           SECBIT_NO_CAP_AMBIENT_RAISE_LOCKED));
        for (int cap = 0;; cap++) {
            if (prctl(PR_CAPBSET_DROP, cap, 0, 0, 0) < 0) {
                if (errno == EINVAL)
                    break;
                fail("capability bounding set");
            }
        }
        struct __user_cap_header_struct hdr = {.version = _LINUX_CAPABILITY_VERSION_3};
        struct __user_cap_data_struct caps[2] = {0};
        CHECK(syscall(SYS_capset, &hdr, caps));
        CHECK(restrict_mounts());

        // Even caller-owned files are not trusted PATH or HOME programs.
        CHECK(clearenv());
        CHECK(setenv("PATH", "/usr/bin:/bin", 1));
        CHECK(setenv("HOME", "/tmp", 1));
        CHECK(setenv("WS", v[7], 1));
        CHECK(setenv("SHARED", v[9], 1));
        CHECK(setenv("SATURN_ACTION_FD", "3", 1));
        for (int i = entry + 1; v[i]; i++) {
            char path[PATH_MAX];
            struct stat st;
            if (strchr(v[i], '/') ||
                snprintf(path, sizeof(path), "/usr/bin/%s", v[i]) >= (int)sizeof(path) ||
                stat(path, &st) < 0 || !S_ISREG(st.st_mode) || access(path, X_OK) < 0)
                status_line("missing dependency: %s\n", v[i]);
        }
        // Descriptor 3 is the sole capability passed across execve. Keep a
        // separate CLOEXEC error channel until the kernel accepts the entrypoint.
        int errfd = fcntl(control, F_DUPFD_CLOEXEC, 4);
        CHECK(errfd);
        control = errfd;
        CHECK(dup2(channel[1], 3));
        CHECK(fcntl(3, F_SETFD, 0));
        CHECK(close_range(4, ~0u, CLOSE_RANGE_CLOEXEC));
        CHECK(dprintf(control, "exec\n"));
        char *const argv[] = {v[entry], NULL};
        execve(argv[0], argv, environ);
        if (errno == ENOENT)
            status_line("missing dependency: %s\n", "entrypoint interpreter or loader");
        if (errno == ENOEXEC)
            status_line("incompatible entrypoint: %s\n", "executable format");
        fail("execve");
    }
    relay(main, channel[0], fd(v[5]), parent);
}

int main(int argc, char **argv) {
    if (argc < 14)
        return 125;
    control = fd(argv[4]);
    CHECK(prctl(PR_SET_DUMPABLE, 0));
    // Blocking preparation cannot grant execution after caller cancellation.
    // The runtime sends the single start byte only after accepting this child.
    char start;
    if (read(control, &start, 1) != 1 || start != 'G')
        return 125;
    int parent = syscall(SYS_pidfd_open, getpid(), 0);
    CHECK(parent);
    CHECK(unshare(CLONE_NEWPID)); // sibling, never a child of the ordinary worker PID namespace
    pid_t init = fork();
    CHECK(init);
    if (!init) {
        // The parent can have died between fork and arming PDEATHSIG. Its
        // pinned pidfd works across PID namespaces where getppid() would be 0.
        arm_parent(parent);
        job_init(argv, parent);
        _exit(125);
    }
    int initfd = syscall(SYS_pidfd_open, init, 0);
    CHECK(initfd);
    // The monitor owns only the init pidfd and host control stream. Losing
    // the host endpoint (also if the runtime crashes) cancels the whole job.
    int keep = control < initfd ? control : initfd;
    int last = control > initfd ? control : initfd;
    CHECK(close_range(0, keep - 1, 0));
    if (last > keep + 1)
        CHECK(close_range(keep + 1, last - 1, 0));
    CHECK(close_range(last + 1, ~0u, 0));
    struct pollfd fds[] = {{.fd = control, .events = POLLIN | POLLRDHUP},
                           {.fd = initfd, .events = POLLIN}};
    int found;
    do {
        found = poll(fds, 2, -1);
    } while (found < 0 && errno == EINTR);
    if (found < 0 || fds[0].revents) {
        // Still our unreaped direct child: the numeric PID cannot be recycled.
        if (kill(init, SIGKILL) < 0 && errno != ESRCH)
            fail("cancel job");
    }
    int status;
    while (waitpid(init, &status, 0) < 0)
        if (errno != EINTR)
            fail("wait for job");
    return status_code(status);
}
