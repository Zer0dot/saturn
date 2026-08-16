#!/usr/bin/env python3
"""Hold the agent's user namespace open so bash commands can join it.

Forks an anchor that becomes uid 0 inside a fresh user+mount namespace over an
overlay root the agent owns; the parent (real root) writes the anchor's id maps,
which is what keeps every setuid binary out of the path -- `newuidmap` would not
work under macOS's caller-relative rootfs ownership. Writes the anchor pid last,
so a reader that sees the file sees a namespace that is ready.
"""

import ctypes
import os
import re
import stat
import shutil
import subprocess
import sys
import time

CLONE_NEWUSER, CLONE_NEWNS = 0x10000000, 0x00020000
ROOT = "/data/agentroot"
BASE, UPPER, WORK, MERGED = (f"{ROOT}/{d}" for d in ("base", "upper", "work", "merged"))
PID_FILE = "/run/saturn-agent-ns.pid"
STAMP = f"{ROOT}/base.imageid"
PENDING = f"{ROOT}/pending-packages"
ATTEMPTS = f"{ROOT}/pending-attempts"
MAX_REINSTALL_ATTEMPTS = 3
# The base copy is most of the image; a volume that cannot hold it plus the DB
# should decline rather than run itself out of space mid-copy.
MIN_FREE_BYTES = 2 * 1024**3
# Boot blocks on the reinstall, so a stalled mirror must not hold it forever.
APT_TIMEOUT_SECS = 900
# Debian package-name grammar, plus the :arch suffix dpkg-query can emit.
PKG_NAME = re.compile(r"^[a-z0-9][a-z0-9+.-]*(:[a-z0-9-]+)?$")

# Subordinate range for the packages apt installs under their own uids (_apt,
# messagebus, ...). Inner 0 is the agent; outer 0 is deliberately absent, which
# is what denies the namespace any hold on the runtime.
SUB_FIRST, SUB_COUNT = 100000, 65536
# Excluded from the base copy: kernel/virtual filesystems, and /data itself
# (the copy's destination -- including it would recurse).
SKIP = {"data", "proc", "sys", "dev", "run", "tmp", "mnt", "media", "lost+found"}
# Never copied: the base is chowned to the agent, so anything here would be
# handed over readable. /app holds saturn.toml, which may carry the credential
# key; /root and the shadow files are the runtime's, not the agent's.
SKIP_PATHS = {"app", "root"}
SKIP_FILES = {"etc/shadow", "etc/shadow-", "etc/gshadow", "etc/gshadow-"}


# Everything this script spawns inherits its environment, and the anchor's apt
# children run as the agent -- whose own bash could then read their
# /proc/<pid>/environ. Nothing here needs the runtime's secrets.
KEEP_ENV = ("PATH", "HOME", "LANG", "LC_ALL", "TERM", "TZ", "DEBIAN_FRONTEND")


SCRUBBED = "SATURN_NS_SCRUBBED"


def reexec_scrubbed():
    """Re-exec with a minimal environment, then return on the second entry.

    Deleting from os.environ would not do: `/proc/<pid>/environ` keeps the
    block execve set up, and fork() copies it verbatim into the anchor. Only a
    fresh exec actually replaces it.
    """
    if os.environ.get(SCRUBBED):
        return
    clean = clean_env(os.environ)
    os.execve(sys.executable, [sys.executable, os.path.abspath(__file__)], clean)


def clean_env(src):
    """The only environment the namespace machinery needs."""
    out = {k: src[k] for k in KEEP_ENV if k in src}
    out.setdefault("PATH", "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin")
    out["DEBIAN_FRONTEND"] = "noninteractive"
    out["SATURN_AGENT_USER"] = src.get("SATURN_AGENT_USER", "agent")
    out[SCRUBBED] = "1"
    return out


def log(msg):
    print(f"[agent-ns] {msg}", flush=True)


def agent_ids():
    import pwd

    ent = pwd.getpwnam(os.environ.get("SATURN_AGENT_USER", "agent"))
    return ent.pw_uid, ent.pw_gid


def image_id():
    """Identity of the running image, so a changed base is rebuilt.

    Keyed on the runtime binary: it is rebuilt for every image, whereas a
    version file can be identical across two different builds.
    """
    for path in ("/usr/local/bin/saturn", "/app/saturn.toml"):
        try:
            st = os.stat(path)
            return f"{path}:{st.st_mtime}:{st.st_size}"
        except OSError:
            continue
    return "unknown"


def pkg_set(admindir):
    """Installed package names, or None when the database can't be read.

    Failing open either way is wrong: an unreadable base would make every
    package look agent-installed, an unreadable upper would lose them all.
    """
    out = subprocess.run(
        ["dpkg-query", "--admindir", admindir, "-f", "${db:Status-Abbrev}\t${Package}\n", "-W"],
        capture_output=True,
        text=True,
    )
    if out.returncode:
        return None
    return parse_pkg_lines(out.stdout)


def parse_pkg_lines(text):
    """`<status>\tname` rows -> the fully-installed names.

    Only `ii` counts; `rc`/`un` rows name packages the agent removed, and
    reinstalling those would undo its choice.
    """
    names = set()
    for line in text.splitlines():
        status, _, name = line.partition("\t")
        if status.strip().startswith("ii") and name.strip():
            names.add(name.strip())
    return names


def record_agent_packages():
    """Note what the agent installed, so a rebuilt base can reinstall it.

    A preserved upper over a new base is not merely stale: its copied-up
    dpkg database would shadow the new one, leaving dpkg describing the old
    image's package set while the libraries beneath it changed.
    """
    upper_db = f"{UPPER}/var/lib/dpkg"
    if not os.path.exists(f"{upper_db}/status"):
        return
    have, base = pkg_set(upper_db), pkg_set(f"{BASE}/var/lib/dpkg")
    if have is None or base is None:
        log("cannot read a package database -- not recording for reinstall")
        return
    # Names are fed to apt as argv; anything odd is dropped rather than
    # risking a leading dash being read as a flag.
    extras = {p for p in have - base if PKG_NAME.match(p)}
    # Merged, not replaced: a list still unreinstalled (an offline boot) names
    # packages absent from the upper, so overwriting would strand them.
    try:
        with open(PENDING) as fh:
            extras |= {p for p in fh.read().split() if PKG_NAME.match(p)}
    except OSError:
        pass
    if not extras:
        return
    with open(PENDING, "w") as fh:
        fh.write("\n".join(sorted(extras)))
    # A new list earns a fresh budget; inheriting the old count could drop it
    # after a single failure.
    try:
        os.unlink(ATTEMPTS)
    except OSError:
        pass
    log(f"{len(extras)} agent-installed packages queued for reinstall")


def reinstall_pending():
    """Reinstall the recorded packages inside the ns; True when nothing is left.

    Reads only: the root-side parent owns every write under ROOT, so the agent
    cannot swap a name out from under an operation running as root.
    """
    try:
        with open(PENDING) as fh:
            pkgs = [p for p in fh.read().split() if PKG_NAME.match(p)]
    except FileNotFoundError:
        return True
    except OSError:
        # Present but unreadable: reporting success would have the parent
        # delete a list that was never acted on.
        log("cannot read the pending list")
        return False
    if not pkgs:
        return True
    log(f"reinstalling {len(pkgs)} agent packages")
    # Only the install decides the outcome: a flaky index refresh must not burn
    # an attempt when the packages themselves went in fine.
    try:
        subprocess.run(
            ["chroot", MERGED, "apt-get", "update", "-qq"], timeout=APT_TIMEOUT_SECS
        )
        rc = subprocess.run(
            ["chroot", MERGED, "apt-get", "install", "-y", "--no-install-recommends", "--", *pkgs],
            timeout=APT_TIMEOUT_SECS,
        ).returncode
    except subprocess.TimeoutExpired:
        log("reinstall timed out")
        return False
    if rc:
        log("reinstall incomplete -- agents start on the fresh base")
        return False
    return True


def drop_pending():
    for path in (PENDING, ATTEMPTS):
        try:
            os.unlink(path)
        except OSError:
            pass


def reinstall_exhausted():
    """True once the recorded list has failed too often to keep retrying.

    Without a cap a package withdrawn upstream would make every future boot
    pay a doomed apt run before the namespace is published.
    """
    try:
        with open(ATTEMPTS) as fh:
            return int(fh.read().strip()) >= MAX_REINSTALL_ATTEMPTS
    except (OSError, ValueError):
        return False


def note_reinstall_failure():
    attempts = 0
    try:
        with open(ATTEMPTS) as fh:
            attempts = int(fh.read().strip())
    except (OSError, ValueError):
        pass
    with open(ATTEMPTS, "w") as fh:
        fh.write(str(attempts + 1))


def sanitize_root():
    """Drop anything under ROOT that isn't the type we expect to find there.

    Root opens and chowns these names by path, so anything of an unexpected
    type here could redirect that onto whatever it points at.
    """
    expect_dir = {"base", "upper", "work", "merged"}
    expect_file = {
        os.path.basename(p) for p in (STAMP, PENDING, ATTEMPTS)
    }
    for name in os.listdir(ROOT):
        path = f"{ROOT}/{name}"
        st_info = os.lstat(path)
        ok = (name in expect_dir and stat.S_ISDIR(st_info.st_mode)) or (
            name in expect_file and stat.S_ISREG(st_info.st_mode)
        )
        if ok:
            continue
        log(f"removing unexpected {name} under the agent root")
        if stat.S_ISDIR(st_info.st_mode):
            shutil.rmtree(path, ignore_errors=True)
        else:
            os.unlink(path)


def userns_available(uid, gid):
    """Whether we can actually create a mapped user namespace here.

    Probed before the ~800MB base copy, because a plain `docker run` (seccomp
    blocking unshare, or no CAP_SYS_PTRACE to write another process's maps)
    cannot host the namespace and would otherwise pay for the copy forever.
    """
    r, w = os.pipe()
    hold_r, hold_w = os.pipe()
    pid = os.fork()
    if pid == 0:
        os.close(r)
        os.close(hold_w)
        try:
            os.setgroups([])
            os.setgid(gid)
            os.setuid(uid)
            libc = ctypes.CDLL(None, use_errno=True)
            # Both flags: a host that allows CLONE_NEWUSER but refuses
            # CLONE_NEWNS would pass a narrower probe, then die after the copy.
            ok = libc.unshare(CLONE_NEWUSER | CLONE_NEWNS) == 0
            os.write(w, b"1" if ok else b"0")
            os.close(w)
            # Blocks until the parent is done: writing uid_map to a zombie
            # fails EPERM, which would read as "this host cannot map".
            os.read(hold_r, 1)
        except Exception:
            pass
        os._exit(0)
    os.close(w)
    os.close(hold_r)
    unshared = os.read(r, 1) == b"1"
    os.close(r)
    mapped = False
    if unshared:
        try:
            with open(f"/proc/{pid}/uid_map", "w") as fh:
                fh.write(f"0 {uid} 1\n")
            mapped = True
        except OSError:
            pass
    os.close(hold_w)
    os.kill(pid, 9)
    os.waitpid(pid, 0)
    if not mapped:
        log("this host cannot map a user namespace; skipping the agent namespace")
        log("agents keep running unprivileged -- package installs are unavailable")
    return mapped


def enough_space():
    """Room for the base copy, with headroom for the DB sharing this volume.

    ENOSPC mid-copy would abort the anchor AND leave the volume full under a
    live SQLite writer, so declining up front is the safer failure.
    """
    st = os.statvfs(ROOT)
    free = st.f_bavail * st.f_frsize
    if free >= MIN_FREE_BYTES:
        return True
    log(f"only {free // 2**20} MiB free on /data; skipping the agent namespace")
    log("agents keep running unprivileged -- grow the volume to enable installs")
    return False


def build_base(uid, gid):
    """Copy the system rootfs into an agent-owned tree, once per image."""
    want = image_id()
    # The stamp alone is not enough: it would keep a base the agent has since
    # damaged, and only the upper is discarded by the anchor's health check.
    if os.path.isdir(BASE) and os.path.exists(STAMP):
        if open(STAMP).read().strip() == want:
            return True
    if not enough_space():
        return False
    if os.path.exists(BASE):
        log("image changed -- rebuilding base")
        record_agent_packages()
    # Unlinked before the delete: a crash mid-rebuild must not leave a stamp
    # that a rollback to the old image would then accept over a gutted tree.
    if os.path.exists(STAMP):
        os.unlink(STAMP)
    # The upper goes with the base it was built against; what the agent
    # installed comes back via the recorded list, on a coherent dpkg state.
    for path in (BASE, UPPER, WORK):
        shutil.rmtree(path, ignore_errors=True)
    log("building agent base rootfs (takes about a minute)")
    os.makedirs(BASE, exist_ok=True)
    # Sealed while root copies and then chowns -R through it. `cp -a` recreates
    # world-writable dirs like /var/tmp, and a hard link planted there would be
    # chowned to whatever it points at -- symlink-safe `-P` does not cover that.
    os.chmod(BASE, 0o700)
    for entry in sorted(os.listdir("/")):
        if entry in SKIP or entry in SKIP_PATHS:
            continue
        src, dst = f"/{entry}", f"{BASE}/{entry}"
        if os.path.islink(src):
            os.symlink(os.readlink(src), dst)
        elif os.path.isdir(src):
            # --one-file-system: a host share mounted anywhere under / would
            # otherwise be deep-copied into the base and fill the volume.
            subprocess.run(["cp", "-a", "--one-file-system", src, dst], check=True)
        else:
            shutil.copy2(src, dst)
    # Mountpoints for what the anchor binds in; the base copy skipped them.
    for d in (
        "data/workspace",
        "data/uploads",
        "data/skills",
        "proc",
        "sys",
        "dev",
        "tmp",
        "run",
    ):
        os.makedirs(f"{BASE}/{d}", exist_ok=True)
    # apt drops to the `_apt` user to download; that fails in the namespace with
    # "Method http has died unexpectedly (112)".
    conf = f"{BASE}/etc/apt/apt.conf.d/99saturn-namespace"
    os.makedirs(os.path.dirname(conf), exist_ok=True)
    with open(conf, "w") as fh:
        fh.write('APT::Sandbox::User "root";\n')
    for rel in SKIP_FILES:
        try:
            os.unlink(f"{BASE}/{rel}")
        except OSError:
            pass
    subprocess.run(["chown", "-R", f"{uid}:{gid}", BASE], check=True)
    os.chmod(BASE, 0o755)
    with open(STAMP, "w") as fh:
        fh.write(want)
    log("agent base rootfs ready")
    return True


def host_shares():
    """Guest paths where a host directory is mounted, from the launcher's shares.

    Discovered rather than configured: these are `--one-file-system` skipped by
    the base copy, so without binding them back the agent would find nothing
    there while its prompt still names the path.
    """
    paths = []
    try:
        with open("/proc/self/mountinfo") as fh:
            for line in fh:
                fields = line.split(" - ")
                if len(fields) != 2 or not fields[1].startswith("virtiofs"):
                    continue
                point = fields[0].split()[4]
                if point != "/" and not point.startswith("/data"):
                    paths.append(point)
    except OSError:
        pass
    return paths


def anchor(uid, gid, ready_w, go_r, up_w):
    # Dropped before the uid: supplementary groups survive setuid, and gid 0 is
    # checked by kgid, so it would outlive the map that omits it.
    os.setgroups([])
    os.setgid(gid)
    os.setuid(uid)
    libc = ctypes.CDLL(None, use_errno=True)
    if libc.unshare(CLONE_NEWUSER | CLONE_NEWNS) != 0:
        log(f"unshare failed: {os.strerror(ctypes.get_errno())}")
        os._exit(9)
    os.write(ready_w, b"x")
    os.close(ready_w)
    # EOF means the parent died before writing our id maps; proceeding would
    # mount an unmapped namespace nothing can use.
    if not os.read(go_r, 1):
        log("parent died before mapping the anchor")
        os._exit(12)
    os.close(go_r)

    # userxattr: overlayfs stores its whiteout xattrs under user.* rather than
    # trusted.*, which an unprivileged namespace cannot write.
    opts = f"lowerdir={BASE},upperdir={UPPER},workdir={WORK},userxattr"
    if subprocess.run(["mount", "-t", "overlay", "overlay", "-o", opts, MERGED]).returncode:
        log("overlay mount failed")
        os._exit(10)
    subprocess.run(["mount", "-t", "tmpfs", "tmpfs", f"{MERGED}/tmp"], check=False)
    # Bound, not freshly mounted: a user namespace may not mount procfs or sysfs
    # of its own (that needs a pid namespace), but it may bind what already exists.
    # Only the agent-facing parts of /data cross over; /data/state (the DB and its
    # secrets) is never bound, and the runtime's own uid keeps it unreadable.
    for src, fatal in (
        ("/proc", True),
        ("/sys", False),
        ("/dev", True),
        ("/data/workspace", True),
        ("/data/uploads", True),
        # Skills ship supporting files here; a skill that shells out needs them.
        # Non-fatal: not every deployment has any.
        ("/data/skills", False),
    ) + tuple((p, False) for p in host_shares()):
        if not os.path.exists(src):
            if fatal:
                log(f"{src} is missing")
                os._exit(11)
            continue
        # Host shares have no mountpoint in the base copy, which skipped them.
        try:
            os.makedirs(f"{MERGED}{src}", exist_ok=True)
        except OSError:
            pass
        rc = subprocess.run(["mount", "--rbind", src, f"{MERGED}{src}"]).returncode
        if rc and fatal:
            # Publishing a half-mounted namespace is worse than not publishing:
            # commands would join it and fail in ways that look like agent error.
            log(f"bind {src} failed (rc={rc})")
            os._exit(11)
    for src, dst in (("/etc/resolv.conf", "etc/resolv.conf"), ("/etc/hosts", "etc/hosts")):
        try:
            shutil.copy2(src, f"{MERGED}/{dst}")
        except OSError:
            pass
    # A damaged upper (an agent's `rm -rf /usr`, or ENOSPC mid-install) survives
    # restarts, and nothing else would notice: the runtime keeps reading a live
    # anchor while every command returns 127.
    if subprocess.run(["chroot", MERGED, "/bin/true"]).returncode:
        log("overlay root is unusable; discarding the agent's layer")
        os.write(up_w, b"b")
        os.close(up_w)
        os._exit(13)

    # Before readiness is published: a namespace that announces itself must
    # already carry the packages the agent had before the image changed.
    ok = reinstall_pending()
    log("namespace ready")
    os.write(up_w, b"x" if ok else b"f")
    os.close(up_w)
    while True:
        time.sleep(3600)


def anchor_alive():
    """True when a published anchor is still running.

    The pid file sits on the rootfs and survives a VM kill, while guest pids
    restart from 1 -- so identity must be confirmed, not assumed from liveness.
    """
    try:
        pid = int(open(PID_FILE).read().strip())
    except (OSError, ValueError):
        return False
    try:
        with open(f"/proc/{pid}/cmdline", "rb") as fh:
            return b"agent-ns" in fh.read()
    except OSError:
        return False


def main():
    # Before any fork: the runtime's secrets must not reach the anchor, whose
    # apt children run as the agent and expose their environ to it.
    reexec_scrubbed()

    # A second instance would rmtree the live lowerdir and mount a second
    # overlay on the same upper/work pair, which overlayfs does not support.
    if anchor_alive():
        log("an anchor is already running")
        return 0
    try:
        os.unlink(PID_FILE)
    except OSError:
        pass

    uid, gid = agent_ids()
    # Root-owned and agent-unwritable: root chowns and opens names inside it, so
    # an agent able to write here could swap one for a symlink and redirect
    # those operations onto /data/state.
    os.makedirs(ROOT, exist_ok=True)
    if not os.path.isdir(ROOT) or os.path.islink(ROOT):
        log(f"{ROOT} is not a directory")
        return 1
    # lchown like the children below: symmetric no-follow, so this stays correct
    # even if /data ever stops being root-owned.
    os.lchown(ROOT, 0, 0)
    os.chmod(ROOT, 0o755)
    sanitize_root()
    if reinstall_exhausted():
        log(f"giving up on reinstall after {MAX_REINSTALL_ATTEMPTS} attempts")
        drop_pending()
    # Probed before the copy, not after: an unusable host must not pay for it.
    if not userns_available(uid, gid):
        return 0
    if not build_base(uid, gid):
        return 0
    for d in (UPPER, WORK, MERGED):
        os.makedirs(d, exist_ok=True)
        # lchown, not chown -R: these live under a root-owned dir now, but the
        # no-follow form keeps the guarantee local rather than inherited.
        os.lchown(d, uid, gid)

    ready_r, ready_w = os.pipe()
    go_r, go_w = os.pipe()
    up_r, up_w = os.pipe()
    pid = os.fork()
    if pid == 0:
        os.close(ready_r)
        os.close(go_w)
        os.close(up_r)
        anchor(uid, gid, ready_w, go_r, up_w)
        os._exit(0)
    os.close(ready_w)
    os.close(go_r)
    os.close(up_w)
    if not os.read(ready_r, 1):
        log("anchor died before unsharing")
        return 1

    # Written by the parent while it still holds CAP_SETUID in the parent
    # namespace -- the anchor itself lost that the moment it unshared.
    # `allow`, not `deny`: deny is only required of an unprivileged map writer,
    # and it makes nsenter's unconditional setgroups(0) fail on newer util-linux.
    # Safe because real root writes the map and kgid 0 is never mapped.
    with open(f"/proc/{pid}/setgroups", "w") as fh:
        fh.write("allow")
    for kind, own in (("uid_map", uid), ("gid_map", gid)):
        with open(f"/proc/{pid}/{kind}", "w") as fh:
            fh.write(f"0 {own} 1\n1 {SUB_FIRST} {SUB_COUNT}\n")
    os.write(go_w, b"x")
    os.close(go_w)

    # The pid file is the readiness signal: publishing it before the anchor's
    # mounts land would let a command join a namespace with no overlay root.
    status = os.read(up_r, 1)
    if not status:
        log("anchor died before its mounts came up")
        return 1
    if status == b"b":
        # Discarded root-side, then rebuilt by the supervisor's next attempt;
        # the base is intact, so only the agent's own layer is lost.
        for path in (UPPER, WORK):
            shutil.rmtree(path, ignore_errors=True)
        os.waitpid(pid, 0)
        return 1
    # Bookkeeping stays root-side, on a directory the agent cannot write.
    if status == b"f":
        note_reinstall_failure()
    else:
        drop_pending()
    # Written via rename so the runtime never reads a half-written pid.
    tmp = f"{PID_FILE}.new"
    with open(tmp, "w") as fh:
        fh.write(str(pid))
    os.replace(tmp, PID_FILE)
    log(f"anchor pid {pid}")
    os.waitpid(pid, 0)
    drop_pid_file()
    # Non-zero so the supervisor restarts: reaching here means a published
    # anchor died, unlike the clean exits that mean we declined to start one.
    log("anchor exited")
    return 1


def drop_pid_file():
    try:
        os.unlink(PID_FILE)
    except OSError:
        pass


if __name__ == "__main__":
    sys.exit(main())
