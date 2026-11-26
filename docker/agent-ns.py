#!/usr/bin/env python3
"""Create and supervise the isolated Linux agent execution domain."""

import ctypes
from contextlib import contextmanager
import errno
import json
import fcntl
import hashlib
import mmap
import select
import signal
import struct
import tempfile
import os
import re
import stat
import shutil
import subprocess
import sys
import time

class SeccompRule(ctypes.Structure):
    _fields_ = [("code", ctypes.c_ushort), ("jt", ctypes.c_ubyte),
                ("jf", ctypes.c_ubyte), ("k", ctypes.c_uint)]


class SeccompProgram(ctypes.Structure):
    _fields_ = [("length", ctypes.c_ushort), ("rules", ctypes.POINTER(SeccompRule))]


def install_worker_mount_policy():
    # Linux audit arch and legacy mount/umount2/pivot_root syscall numbers.
    abi = {"x86_64": (0xC000003E, 165, 166, 155),
           "aarch64": (0xC00000B7, 40, 39, 41)}.get(os.uname().machine)
    if abi is None or ctypes.sizeof(ctypes.c_void_p) != 8:
        raise OSError(errno.ENOSYS, "worker mount policy unavailable for this Linux ABI")
    arch, *legacy_mounts = abi
    # open_tree, move_mount, fsopen, fsconfig, fsmount, fspick, mount_setattr,
    # open_tree_attr; same kernel ABI as the runtime's exec filter.
    numbers = (*legacy_mounts, *range(428, 434), 442, 467)
    load, equal, greater_or_equal, ret = 0x20, 0x15, 0x35, 0x06
    kill, allow, denied = 0x80000000, 0x7FFF0000, 0x00050000 | errno.EPERM
    rules = [(load, 0, 0, 4), (equal, 1, 0, arch), (ret, 0, 0, kill),
             (load, 0, 0, 0), (greater_or_equal, 0, 1, 0x40000000), (ret, 0, 0, kill)]
    for number in numbers:
        rules.extend([(equal, 0, 1, number), (ret, 0, 0, denied)])
    rules.append((ret, 0, 0, allow))
    code = (SeccompRule * len(rules))(*(SeccompRule(*rule) for rule in rules))
    program = SeccompProgram(len(code), code)
    prctl = ctypes.CDLL(None, use_errno=True).prctl
    prctl.argtypes = (ctypes.c_int, ctypes.c_ulong, ctypes.c_void_p, ctypes.c_ulong, ctypes.c_ulong)
    set_no_new_privs, set_seccomp, seccomp_filter = 38, 22, 2
    if prctl(set_no_new_privs, 1, None, 0, 0) or prctl(set_seccomp, seccomp_filter, ctypes.byref(program), 0, 0):
        raise OSError(ctypes.get_errno(), "cannot install worker mount policy")


CLONE_NEWUSER, CLONE_NEWNS = 0x10000000, 0x00020000
CLONE_NEWPID, CLONE_NEWNET = 0x20000000, 0x40000000
CLONE_NEWIPC = 0x08000000
# PID/USER/NET are created before private proc, but the pivoted mount namespace
# remains core-owned until trusted proc setup completes. PID1 then clones it
# into a worker-owned namespace, inheriting locked mount restrictions.
WORKER_NS_FLAGS = CLONE_NEWUSER | CLONE_NEWPID | CLONE_NEWNET | CLONE_NEWIPC
AT_FDCWD, AT_RECURSIVE = -100, 0x8000
MOUNT_ATTR_RDONLY, MOUNT_ATTR_NOSUID, MOUNT_ATTR_NODEV = 1, 2, 4
DATA_VOLUME = "/data"
DATA_ROOT_ENV = "SATURN_PATHS__DATA_ROOT"
PID_FILE_ENV = "SATURN_TOOLS__BASH__NAMESPACE_PID_FILE"
SKILLS_DIR_ENV = "SATURN_SKILLS__DIR"
USER_STORE_ENV = "SATURN_PATHS__USER_STORE"
# One canvas runtime's whole layout hangs off its data root.
LAYOUT_NAMES = ("state", "uploads", "skills", "workspace", "agentroot")
SAFE_PATH = re.compile(r"(/[A-Za-z0-9_-][A-Za-z0-9._-]*)+")


def data_root(value):
    """The validated canvas data root: /data, or a plain path beneath it.

    Every root stays under /data so the base copy, which skips /data whole,
    can never hand one canvas another canvas's files. A root nested in a
    layout directory would sit inside some canvas's agent-writable shares.
    """
    if value is None:
        return DATA_VOLUME
    if value != DATA_VOLUME:
        if (not value.startswith(DATA_VOLUME + "/") or not SAFE_PATH.fullmatch(value)
                or set(value.split("/")[2:]) & set(LAYOUT_NAMES)):
            raise ValueError(f"{DATA_ROOT_ENV} must be /data or a normalized path under it")
    return value


def default_pid_file(root):
    if root == DATA_VOLUME:
        return "/run/saturn-agent-ns.pid"
    return f"/run/saturn-agent-ns-{hashlib.sha256(root.encode()).hexdigest()[:12]}.pid"


def pid_file(value, root):
    if value is None:
        return default_pid_file(root)
    if not re.fullmatch(r"/run/[A-Za-z0-9_-][A-Za-z0-9._-]*\.pid", value):
        raise ValueError(f"{PID_FILE_ENV} must name a .pid file directly under /run")
    return value


def skills_dir(value, root):
    """This root's skills, or a catalog several canvas roots share.

    The catalog is bound read-only into the sandbox at its own path, so it
    must be a plain path on the volume outside every canvas's layout.
    """
    own = f"{root}/skills"
    if value is None or value == own or root == DATA_VOLUME:
        return own
    if (not value.startswith(DATA_VOLUME + "/") or not SAFE_PATH.fullmatch(value)
            or set(value.split("/")[2:-1]) & set(LAYOUT_NAMES) or (value + "/").startswith(root + "/")
            or (root + "/").startswith(value + "/")):
        raise ValueError(f"{SKILLS_DIR_ENV} must be a normalized path under /data outside every canvas layout")
    return value


def prepare_catalog(path, create=False, owner_uid=0, volume=DATA_VOLUME):
    """Refuse a catalog that is itself a canvas root: binding it would expose that canvas.

    A skill may be named like a layout directory; a canvas's own directory has no SKILL.md.
    """
    prepare_data_root(path, create=create, owner_uid=owner_uid, volume=volume)
    for name in LAYOUT_NAMES:
        if os.path.lexists(f"{path}/{name}") and not os.path.isfile(f"{path}/{name}/SKILL.md"):
            raise RuntimeError(f"skills catalog holds a canvas layout directory: {path}/{name}")


def user_store(value, skills):
    """The user-level database path, which no sandbox may ever reach.

    Workers are handed only workspace, uploads and skills directories, so a
    store beneath any directory of those names, or in the catalog, is refused.
    """
    if value is None:
        return None
    parent = value.rsplit("/", 1)[0]
    if (not value.startswith(DATA_VOLUME + "/") or not SAFE_PATH.fullmatch(value) or parent == DATA_VOLUME
            or set(value.split("/")[2:-1]) & (set(LAYOUT_NAMES) - {"state"})
            or (value + "/").startswith(skills + "/")):
        raise ValueError(f"{USER_STORE_ENV} must be a normalized path under /data that no sandbox mounts")
    return value


def prepare_user_store(path, owner_uid=0, volume=DATA_VOLUME):
    """A core-only directory for the store: made 0700, or already that strict."""
    parent = path.rsplit("/", 1)[0]
    prepare_data_root(parent.rsplit("/", 1)[0], create=True, owner_uid=owner_uid, volume=volume)
    try:
        os.mkdir(parent, 0o700)
    except FileExistsError:
        pass
    info = os.lstat(parent)
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != owner_uid or info.st_mode & 0o077:
        raise RuntimeError(f"user store directory must be core-owned mode 0700: {parent}")


def prepare_data_root(root, create=False, owner_uid=0, volume=DATA_VOLUME):
    """Refuse a non-default root reached through a link or an untrusted directory."""
    if root == volume:
        return
    current = volume
    for part in ("", *root[len(volume) + 1:].split("/")):
        if part:
            current = f"{current}/{part}"
            if create:
                try:
                    os.mkdir(current, 0o755)
                except FileExistsError:
                    pass
        info = os.lstat(current)
        if not stat.S_ISDIR(info.st_mode) or (part and (info.st_uid != owner_uid or info.st_mode & 0o022)):
            raise RuntimeError(f"unsafe data root component: {current}")


try:
    DATA_ROOT = data_root(os.environ.get(DATA_ROOT_ENV))
    PID_FILE = pid_file(os.environ.get(PID_FILE_ENV), DATA_ROOT)
    SKILLS = skills_dir(os.environ.get(SKILLS_DIR_ENV), DATA_ROOT)
except ValueError as error:
    sys.exit(f"[agent-ns] {error}")
LOCK_FILE = PID_FILE[:-len(".pid")] + ".lock"
WORKSPACE, UPLOADS = (f"{DATA_ROOT}/{d}" for d in ("workspace", "uploads"))
SHARED_SKILLS = SKILLS != f"{DATA_ROOT}/skills"
ROOT = f"{DATA_ROOT}/agentroot"
BASE, UPPER, WORK, MERGED = (f"{ROOT}/{d}" for d in ("base", "upper", "work", "merged"))
STAMP = f"{ROOT}/base.imageid"
PENDING = f"{ROOT}/pending-packages"
ATTEMPTS = f"{ROOT}/pending-attempts"
HEALS = f"{ROOT}/heal-times"
MAX_REINSTALL_ATTEMPTS = 3
# Base-image system trees whose deletion by an agent is reverted at boot.
PROTECTED_ROOTS = ("usr", "bin", "sbin", "lib", "lib32", "lib64", "libx32")
OPAQUE_XATTRS = ("trusted.overlay.opaque", "user.overlay.opaque")
SCRUB_MAX_ENTRIES, SCRUB_MAX_DEPTH = 1_000_000, 64
# What the runtime execs inside the worker: env, then bash -c.
TOOLCHAIN_PROBES = (("/bin/true",), ("/usr/bin/env", "/bin/true"),
                    ("/bin/bash", "-c", "true"), ("/bin/sh", "-c", "true"))
PROBE_TIMEOUT_SECS = 30
# nsenter's exit when exec of the probe fails; any other non-zero is ambiguous.
PROBE_EXEC_FAILED = (126, 127)
WATCHDOG_INTERVAL_SECS, WATCHDOG_FAILURES = 60, 2
# Bounds watchdog heals; boot-time wipes stay unbounded so boot never bricks.
HEAL_LIMIT, HEAL_WINDOW_SECS = 3, 3600
DPKG_TIMEOUT_SECS, DPKG_STATUS_LIMIT = 120, 64 * 2**20
# Shared with entrypoint.sh: the domain reached ready, so restart it afresh.
ANCHOR_RESTART_EXIT = 75
# The base copy is most of the image; a volume that cannot hold it plus the DB
# should decline rather than run itself out of space mid-copy.
MIN_FREE_BYTES = 2 * 1024**3
# Boot blocks on the reinstall, so a stalled mirror must not hold it forever.
APT_TIMEOUT_SECS = 900
APT_LISTS = "/var/lib/apt/lists"
APT_CONF = "/etc/apt/apt.conf.d/99saturn-namespace"
APT_CONFIG = ('APT::Sandbox::User "root";\n'
              'APT::Update::Post-Invoke { "/usr/bin/sync -f /var/lib/apt/lists"; };\n')
PROC_SETUP_TIMEOUT_SECS = 30
PROC_REAP_TIMEOUT_SECS = 5
# Debian package-name grammar, plus the :arch suffix dpkg-query can emit.
PKG_NAME = re.compile(r"^[a-z0-9][a-z0-9+.-]*(:[a-z0-9-]+)?$")

# Subordinate range for the packages apt installs under their own uids (_apt,
# messagebus, ...). Inner 0 is the agent; outer 0 is deliberately absent, which
# is what denies the namespace any hold on the runtime.
SUB_FIRST, SUB_COUNT = 100000, 65536
# Excluded from the base copy: kernel/virtual filesystems, and /data itself
# (the copy's destination -- including it would recurse; it also holds every
# canvas data root, none of which may leak into a base).
SKIP = {"data", "proc", "sys", "dev", "run", "tmp", "mnt", "media", "lost+found", "workspace"}
# Never copied: the base is chowned to the agent, so anything here would be
# handed over readable. /app holds saturn.toml, which may carry the credential
# key; /root and the shadow files are the runtime's, not the agent's.
SKIP_PATHS = {"app", "root"}
SKIP_FILES = {"etc/shadow", "etc/shadow-", "etc/gshadow", "etc/gshadow-", "usr/local/bin/entrypoint.sh",
              "usr/local/bin/agent-ns.py", "usr/local/bin/isolation-probe.py", "usr/local/libexec/saturn-tool-init",
              "usr/local/bin/saturn",
              "usr/local/bin/saturn-app-server", "usr/local/bin/caddy"}


# Everything this script spawns inherits its environment, and the anchor's apt
# children run as the agent -- whose own bash could then read their
# /proc/<pid>/environ. Nothing here needs the runtime's secrets.
KEEP_ENV = ("PATH", "HOME", "LANG", "LC_ALL", "TERM", "TZ", "DEBIAN_FRONTEND")
# Paths, not secrets: the re-exec must find the same canvas layout.
LAYOUT_ENV = (DATA_ROOT_ENV, PID_FILE_ENV, SKILLS_DIR_ENV)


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
    out = {k: src[k] for k in KEEP_ENV if k in src and k not in ("HOME", "PATH")}
    out["PATH"] = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
    out["HOME"] = "/root"
    out["DEBIAN_FRONTEND"] = "noninteractive"
    out["SATURN_AGENT_USER"] = src.get("SATURN_AGENT_USER", "agent")
    out.update({k: src[k] for k in LAYOUT_ENV if k in src})
    out[SCRUBBED] = "1"
    return out


def log(msg):
    print(f"[agent-ns] {msg}", flush=True)


def open_dir(path):
    return os.open(path, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC)


def atomic_write(directory, name, data, mode=0o600, rollback=False):
    """Durably replace name in the directory fd, never following a link.

    rollback unlinks name again if anything fails after it was published.
    """
    if isinstance(data, str):
        data = data.encode()
    temporary = f".{name}.{os.urandom(8).hex()}.tmp"
    published = False
    try:
        fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_CLOEXEC,
                     mode, dir_fd=directory)
        try:
            os.fchmod(fd, mode)
            view = memoryview(data)
            while view:
                view = view[os.write(fd, view):]
            os.fsync(fd)
        finally:
            os.close(fd)
        os.replace(temporary, name, src_dir_fd=directory, dst_dir_fd=directory)
        temporary = None
        published = True
        os.fsync(directory)
    except BaseException:
        if published and rollback:
            try:
                os.unlink(name, dir_fd=directory)
                os.fsync(directory)
            except OSError:
                pass
        raise
    finally:
        if temporary is not None:
            try:
                os.unlink(temporary, dir_fd=directory)
            except FileNotFoundError:
                pass


def write_state(path, data):
    """atomic_write for a root-owned state file named by path."""
    directory = open_dir(os.path.dirname(path))
    try:
        atomic_write(directory, os.path.basename(path), data)
    finally:
        os.close(directory)



def log_core_credentials():
    # Kernel/OS numbers only, before any worker-controlled code or stdio change.
    # Never emit status lines verbatim: they can include names and other data.
    caps = {}
    with open("/proc/self/status") as file:
        for line in file:
            name, separator, value = line.partition(":")
            if separator and name in ("CapEff", "CapPrm"):
                value = value.strip()
                if re.fullmatch(r"[0-9a-fA-F]{1,16}", value):
                    caps[name] = int(value, 16)
    # These fields exist on every supported Linux guest kernel. If unavailable,
    # record a fixed -1 rather than echoing an untrusted/raw status value.
    ids = (os.getuid(), os.geteuid(), os.getgid(), os.getegid())
    ids = tuple(number if isinstance(number, int) and 0 <= number < 2**32 else -1 for number in ids)
    log("core credentials uid=%d euid=%d gid=%d egid=%d CapEff=%d CapPrm=%d" %
        (*ids, caps.get("CapEff", -1), caps.get("CapPrm", -1)))


def log_worker_security(pid):
    """Numeric kernel/DAC and fixed LSM indicators while PID1 waits for go."""
    fields = {name: -1 for name in ("uid", "euid", "fsuid", "gid", "egid", "fsgid", "CapEff", "CapPrm",
                                  "root_uid", "root_gid", "root_mode",
                                  "proc_uid", "proc_gid", "proc_mode", "lsm_unprivileged_userns")}
    try:
        with open(f"/proc/{pid}/status") as file:
            for line in file:
                name, separator, value = line.partition(":")
                if not separator:
                    continue
                value = value.strip()
                if name in ("Uid", "Gid") and re.fullmatch(r"[0-9]+\s+[0-9]+\s+[0-9]+\s+[0-9]+", value):
                    real, effective, saved, filesystem = (int(part) for part in value.split())
                    if max(real, effective, saved, filesystem) < 2**32:
                        prefix = "uid" if name == "Uid" else "gid"
                        fields[prefix], fields["e" + prefix], fields["fs" + prefix] = real, effective, filesystem
                elif name in ("CapEff", "CapPrm") and re.fullmatch(r"[0-9a-fA-F]{1,16}", value):
                    fields[name] = int(value, 16)
    except OSError:
        pass
    try:
        with open(f"/proc/{pid}/attr/current") as file:
            # This label is never logged; the fixed indicator is not a claim
            # that every other label grants permission or that the LSM caused
            # the observed errno. No agent code has executed yet.
            label = file.read(4096).strip().split(" ", 1)[0]
            fields["lsm_unprivileged_userns"] = int(label == "unprivileged_userns")
    except OSError:
        pass
    for name, path in (("root", f"/proc/{pid}/root"), ("proc", f"/proc/{pid}/root/proc")):
        try:
            info = os.stat(path)
            fields[name + "_uid"], fields[name + "_gid"] = info.st_uid, info.st_gid
            fields[name + "_mode"] = stat.S_IMODE(info.st_mode)
        except OSError:
            pass
    log("worker pre-proc security " + " ".join(f"{name}={number}" for name, number in fields.items()))

def agent_ids():
    import pwd

    ent = pwd.getpwnam(os.environ.get("SATURN_AGENT_USER", "agent"))
    return ent.pw_uid, ent.pw_gid



def ensure_core_tun():
    """Require a real TUN backend in the trusted core, never in worker /dev.

    A VM's minimal devtmpfs may omit the node although the driver is built in.
    A container additionally needs its host device explicitly authorized by the
    device cgroup; mknod alone cannot manufacture that permission or a driver.
    """
    directory, path = "/dev/net", "/dev/net/tun"
    try:
        os.mkdir(directory, 0o755)
    except FileExistsError:
        pass
    parent = os.lstat(directory)
    if not stat.S_ISDIR(parent.st_mode) or parent.st_uid != 0 or parent.st_mode & 0o022:
        raise RuntimeError("TUN requires a trusted root-owned /dev/net directory")
    try:
        os.mknod(path, stat.S_IFCHR | 0o666, os.makedev(10, 200))
        os.chmod(path, 0o666)
    except FileExistsError:
        pass
    node = os.lstat(path)
    if not stat.S_ISCHR(node.st_mode) or node.st_rdev != os.makedev(10, 200) or node.st_uid != 0:
        raise RuntimeError("TUN requires the root-owned /dev/net/tun character device 10:200")
    try:
        fd = os.open(path, os.O_RDWR | os.O_CLOEXEC | os.O_NOFOLLOW)
    except OSError as error:
        raise RuntimeError("core TUN backend unavailable; require guest CONFIG_TUN and container --device /dev/net/tun") from error
    try:
        opened = os.fstat(fd)
        if not stat.S_ISCHR(opened.st_mode) or opened.st_rdev != node.st_rdev or opened.st_ino != node.st_ino:
            raise RuntimeError("TUN device changed during core preflight")
    finally:
        os.close(fd)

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
    try:
        out = subprocess.run(
            ["dpkg-query", "--admindir", admindir, "-f", "${db:Status-Abbrev}\t${Package}\n", "-W"],
            capture_output=True,
            text=True,
            timeout=DPKG_TIMEOUT_SECS,
        )
    except subprocess.TimeoutExpired:
        return None
    if out.returncode:
        return None
    return parse_pkg_lines(out.stdout)


def copy_dpkg_status(root, destination):
    """Copy root's dpkg status into a new admindir; False when it has none.

    Read without following links and only as a bounded regular file: dpkg-query
    on the agent's own path would block on a FIFO or read another tree.
    """
    flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC
    fd = os.open(root, flags | os.O_DIRECTORY)
    try:
        for part in ("var", "lib", "dpkg"):
            try:
                child = os.open(part, flags | os.O_DIRECTORY, dir_fd=fd)
            except FileNotFoundError:
                return False
            os.close(fd)
            fd = child
        try:
            status = os.open("status", flags | os.O_NONBLOCK, dir_fd=fd)
        except FileNotFoundError:
            return False
    finally:
        os.close(fd)
    try:
        info = os.fstat(status)
        if not stat.S_ISREG(info.st_mode) or info.st_size > DPKG_STATUS_LIMIT:
            raise OSError(errno.EINVAL, "dpkg status is not a bounded regular file")
        os.mkdir(destination, 0o700)
        with open(os.path.join(destination, "status"), "wb") as copy:
            while chunk := os.read(status, 2**20):
                copy.write(chunk)
                if copy.tell() > DPKG_STATUS_LIMIT:
                    raise OSError(errno.EFBIG, "dpkg status grew past its limit")
    finally:
        os.close(status)
    return True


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
    with tempfile.TemporaryDirectory(prefix="saturn-dpkg-") as scratch:
        upper_db, base_db = (os.path.join(scratch, name) for name in ("upper", "base"))
        try:
            if not copy_dpkg_status(UPPER, upper_db):
                return
            copied = copy_dpkg_status(BASE, base_db)
        except OSError:
            copied = False
        have, base = (pkg_set(upper_db), pkg_set(base_db)) if copied else (None, None)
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
    write_state(PENDING, "\n".join(sorted(extras)))
    # A new list earns a fresh budget; inheriting the old count could drop it
    # after a single failure.
    try:
        os.unlink(ATTEMPTS)
    except OSError:
        pass
    log(f"{len(extras)} agent-installed packages queued for reinstall")


def reinstall_pending(pkgs=None):
    """Reinstall the recorded packages inside the ns; True when nothing is left.

    Reads only: the root-side parent owns every write under ROOT, so the agent
    cannot swap a name out from under an operation running as root.
    """
    if pkgs is None:
        with open(PENDING) as fh:
            pkgs = [p for p in fh.read().split() if PKG_NAME.match(p)]
    if not pkgs:
        return True
    log(f"reinstalling {len(pkgs)} agent packages")
    deadline = time.monotonic() + 2 * APT_TIMEOUT_SECS

    def apt(*argv, **kwargs):
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise subprocess.TimeoutExpired(argv, 0)
        return subprocess.run(argv, timeout=min(remaining, APT_TIMEOUT_SECS), **kwargs)

    def install(names):
        return apt("/usr/bin/apt-get", "install", "-y", "--no-install-recommends",
                   "--", *names).returncode

    # Only the install decides the outcome: a flaky index refresh must not burn
    # an attempt when the packages themselves went in fine.
    try:
        refreshed = apt("/usr/bin/apt-get", "update", "-qq").returncode == 0
        rc = install(pkgs)
        # One name from a source the wipe removed must not sink the whole set.
        # Only a refreshed index knows more than the installed packages.
        if rc and refreshed:
            names = apt("/usr/bin/apt-cache", "pkgnames", capture_output=True, text=True)
            known = set(names.stdout.split()) if names.returncode == 0 else set()
            available = [p for p in pkgs if p in known]
            if available and len(available) < len(pkgs):
                log(f"skipping {len(pkgs) - len(available)} packages no apt source provides")
                rc = install(available)
    except subprocess.TimeoutExpired:
        log("reinstall timed out")
        return False
    if rc:
        log("reinstall incomplete -- agents start on the fresh base")
        return False
    return True


def prepare_worker_apt():
    # Only called after pivot, namespace isolation, FD closure and diagnostic
    # freeze: these paths and any apt hook remain in the untrusted worker.
    content = APT_CONFIG
    # A removed apt dir is benign agent state; refusing it would wipe the layer.
    os.makedirs(os.path.dirname(APT_CONF), mode=0o755, exist_ok=True)
    directory = open_dir(os.path.dirname(APT_CONF))
    try:
        current = None
        try:
            fd = os.open(os.path.basename(APT_CONF), os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC,
                         dir_fd=directory)
        except OSError as error:
            if error.errno not in (errno.ENOENT, errno.ELOOP):
                raise
        else:
            try:
                info = os.fstat(fd)
                if stat.S_ISREG(info.st_mode) and info.st_size <= 4096:
                    current = os.read(fd, 4097)
            finally:
                os.close(fd)
        if current != content.encode():
            atomic_write(directory, os.path.basename(APT_CONF), content, mode=0o644, rollback=True)
    finally:
        os.close(directory)
    try:
        directory = open_dir(APT_LISTS)
    except FileNotFoundError:
        return
    try:
        removed = False
        with os.scandir(directory) as entries:
            for count, entry in enumerate(entries):
                if count >= 4096:
                    raise OSError(errno.E2BIG, "too many published apt list entries")
                if not entry.name.endswith(".lz4"):
                    continue
                info = entry.stat(follow_symlinks=False)
                # A zero-byte compressed index cannot contain a valid frame.
                # Do not clear healthy indices, lock/partial/aux state or dpkg.
                if stat.S_ISREG(info.st_mode) and info.st_size == 0:
                    os.unlink(entry.name, dir_fd=directory)
                    removed = True
        if removed:
            os.fsync(directory)
    finally:
        os.close(directory)



def drop_pending():
    for path in (PENDING, ATTEMPTS):
        try:
            os.unlink(path)
        except OSError:
            pass


def reinstall_attempts():
    """Recorded failed reinstalls; an absent or corrupt counter reads as 0."""
    try:
        with open(ATTEMPTS) as fh:
            return int(fh.read().strip())
    except (OSError, ValueError):
        return 0


def reinstall_exhausted():
    """True once the recorded list has failed too often to keep retrying.

    Without a cap a package withdrawn upstream would make every future boot
    pay a doomed apt run before the namespace is published.
    """
    return reinstall_attempts() >= MAX_REINSTALL_ATTEMPTS


def note_reinstall_failure():
    write_state(ATTEMPTS, str(reinstall_attempts() + 1))


def sanitize_root():
    """Drop anything under ROOT that isn't the type we expect to find there.

    Root opens and chowns these names by path, so anything of an unexpected
    type here could redirect that onto whatever it points at.
    """
    expect_dir = {"base", "upper", "work", "merged"}
    expect_file = {
        os.path.basename(p) for p in (STAMP, PENDING, ATTEMPTS, HEALS)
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
            # Preflight every required namespace, including the final mount
            # clone, before the base copy. Setup later orders them separately.
            ok = libc.unshare(WORKER_NS_FLAGS | CLONE_NEWNS) == 0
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
        log("required user/mount/PID/network/IPC isolation is unavailable")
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
    log(f"only {free // 2**20} MiB free on /data; cannot create isolated agent root")
    return False


def invalidate_base_stamp():
    directory = open_dir(ROOT)
    try:
        try:
            os.unlink(STAMP)
        except FileNotFoundError:
            pass
        # A crash during replacement must not resurrect the old completion.
        os.fsync(directory)
    finally:
        os.close(directory)


def sync_base_filesystem(directory):
    libc = ctypes.CDLL(None, use_errno=True)
    call = libc.syncfs
    call.argtypes = [ctypes.c_int]
    call.restype = ctypes.c_int
    if call(directory):
        raise OSError(ctypes.get_errno(), "cannot sync constructed agent base")


def publish_base_stamp(identity):
    directory = open_dir(ROOT)
    try:
        # A durable completion marker must never name a partly durable base.
        sync_base_filesystem(directory)
        atomic_write(directory, os.path.basename(STAMP), identity, rollback=True)
    finally:
        os.close(directory)


def build_base(uid, gid):
    """Copy the system rootfs into an agent-owned tree, once per image."""
    want = image_id()
    # The stamp alone is not enough: it would keep a base the agent has since
    # damaged, and only the upper is discarded by the anchor's health check.
    if os.path.isdir(BASE) and os.path.exists(STAMP):
        with open(STAMP) as file:
            if file.read().strip() == want:
                return True
    if not enough_space():
        return False
    if os.path.exists(BASE):
        log("image changed -- rebuilding base")
        record_agent_packages()
    # Unlinked before the delete: a crash mid-rebuild must not leave a stamp
    # that a rollback to the old image would then accept over a gutted tree.
    invalidate_base_stamp()
    # The upper goes with the base it was built against; what the agent
    # installed comes back via the recorded list, on a coherent dpkg state.
    for path in (BASE, UPPER, WORK):
        try:
            remove_tree(path)
        except OSError:
            pass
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
        WORKSPACE.lstrip("/"),
        UPLOADS.lstrip("/"),
        SKILLS.lstrip("/"),
        "proc",
        "sys",
        "dev",
        "tmp",
        "run",
        "root",
    ):
        os.makedirs(f"{BASE}/{d}", exist_ok=True)
    # apt drops to the `_apt` user to download; that fails in the namespace with
    # "Method http has died unexpectedly (112)".
    conf = f"{BASE}/etc/apt/apt.conf.d/99saturn-namespace"
    os.makedirs(os.path.dirname(conf), exist_ok=True)
    with open(conf, "w") as fh:
        fh.write(APT_CONFIG)
    for rel in SKIP_FILES:
        try:
            os.unlink(f"{BASE}/{rel}")
        except OSError:
            pass
    subprocess.run(["chown", "-R", f"{uid}:{gid}", BASE], check=True)
    os.chmod(BASE, 0o755)
    publish_base_stamp(want)
    log("agent base rootfs ready")
    return True


class ScrubStopped(Exception):
    """A fixed reason the protected-root scrub ended early."""


def is_whiteout(info):
    return stat.S_ISCHR(info.st_mode) and info.st_rdev == 0


def lstat_at(name, directory):
    try:
        return os.stat(name, dir_fd=directory, follow_symlinks=False)
    except FileNotFoundError:
        return None


def open_dir_at(name, directory, expected=None):
    fd = os.open(name, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC, dir_fd=directory)
    if expected is not None:
        info = os.fstat(fd)
        if (info.st_dev, info.st_ino) != (expected.st_dev, expected.st_ino):
            os.close(fd)
            raise ScrubStopped("an entry changed during the scrub")
    return fd


def strip_opaque(fd):
    stripped = False
    for name in OPAQUE_XATTRS:
        try:
            os.removexattr(fd, name)
            stripped = True
        except OSError as error:
            if error.errno not in (errno.ENODATA, errno.ENOTSUP, errno.EPERM):
                raise
    return stripped


def remove_tree(path, fds=()):
    """Delete a tree of any depth without following links inside it.

    Agent-built trees can nest past Python's recursion limit, which
    shutil.rmtree would hit; GNU rm walks them iteratively.
    """
    done = subprocess.run(["rm", "-rf", "--one-file-system", "--", path], pass_fds=fds,
                          stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    if done.returncode or os.path.lexists(path):
        raise OSError(errno.EIO, "cannot remove an agent tree")


def remove_upper_entry(name, directory, info):
    if stat.S_ISDIR(info.st_mode):
        remove_tree(f"/proc/self/fd/{directory}/{name}", (directory,))
    else:
        os.unlink(name, dir_fd=directory)


def scrub_tree(upper, base, depth, walk):
    """Revert deletions inside one upper directory that base also holds."""
    if depth > SCRUB_MAX_DEPTH:
        raise ScrubStopped("depth limit reached")
    walk["reverted"] += strip_opaque(upper)
    with os.scandir(upper) as entries:
        for entry in entries:
            walk["entries"] -= 1
            if walk["entries"] < 0:
                raise ScrubStopped("entry limit reached")
            scrub_entry(upper, base, entry.name, depth, walk)


def scrub_entry(upper, base, name, depth, walk):
    mine, original = lstat_at(name, upper), lstat_at(name, base)
    if mine is None or original is None:
        return
    if is_whiteout(mine):
        os.unlink(name, dir_fd=upper)
        walk["reverted"] += 1
        return
    # Any other replacement is an install or upgrade, and is kept.
    if not (stat.S_ISDIR(mine.st_mode) and stat.S_ISDIR(original.st_mode)):
        return
    child = open_dir_at(name, upper, mine)
    try:
        child_base = open_dir_at(name, base)
        try:
            scrub_tree(child, child_base, depth + 1, walk)
        finally:
            os.close(child_base)
    finally:
        os.close(child)


def scrub_protected_deletions():
    """Revert agent deletions of base system files before the overlay mounts.

    Whiteouts and opaque markers over base entries go, as does any top-level
    entry standing in for a base one. Installs and upgraded files stay.
    """
    upper = base = None
    walk = {"entries": SCRUB_MAX_ENTRIES, "reverted": 0}
    try:
        upper = open_dir(UPPER)
        base = open_dir(BASE)
        for name in PROTECTED_ROOTS:
            mine, original = lstat_at(name, upper), lstat_at(name, base)
            if mine is None or original is None:
                continue
            if stat.S_ISLNK(original.st_mode):
                same = (stat.S_ISLNK(mine.st_mode)
                        and os.readlink(name, dir_fd=upper) == os.readlink(name, dir_fd=base))
                if not same:
                    remove_upper_entry(name, upper, mine)
                    walk["reverted"] += 1
            elif stat.S_ISDIR(original.st_mode) and not stat.S_ISDIR(mine.st_mode):
                remove_upper_entry(name, upper, mine)
                walk["reverted"] += 1
            else:
                scrub_entry(upper, base, name, 0, walk)
    except ScrubStopped as stopped:
        log(f"protected system scrub stopped early: {stopped}")
    except OSError as error:
        log(f"protected system scrub failed errno={error.errno or 0}")
    except Exception as error:
        log(f"protected system scrub failed: {type(error).__name__}")
    finally:
        for fd in (upper, base):
            if fd is not None:
                os.close(fd)
    if walk["reverted"]:
        log(f"reverted {walk['reverted']} agent deletions under protected system roots")
    return walk["reverted"]


def discard_agent_layer():
    """Release the worker tree, then delete the agent's upper and work layers."""
    # Its installs come back through the reinstall list on the fresh layer.
    try:
        record_agent_packages()
    except Exception:
        log("cannot record agent packages before discarding the agent layer")
    # The staging namespace owns these mounts; release the entire tree before
    # discarding a layer underneath overlayfs.
    subprocess.run(["/usr/bin/umount", "--recursive", MERGED], check=True)
    for path in (UPPER, WORK):
        remove_tree(path)



def filesystem_type(path):
    """Identify the actual mount backing a path, including nested mounts."""
    resolved = os.path.realpath(path)
    best = None
    with open("/proc/self/mountinfo") as file:
        for line in file:
            left, separator, right = line.partition(" - ")
            if not separator:
                raise RuntimeError("invalid mountinfo during overlay preflight")
            point = re.sub(r"\\([0-7]{3})", lambda match: chr(int(match[1], 8)), left.split()[4])
            if (point == "/" or resolved == point or resolved.startswith(point.rstrip("/") + "/")):
                if best is None or len(point) > len(best[0]):
                    best = (point, right.split()[0])
    if best is None:
        raise RuntimeError("cannot identify worker persistence filesystem")
    return best[1]


def require_overlay_backing():
    # Docker's writable image layer is itself overlayfs. It cannot be used as
    # an upper/work backing for another overlay. A real guest uses its /data
    # volume; disposable container proofs must provide a distinct data volume.
    backing = filesystem_type(ROOT)
    if backing in ("overlay", "fuse.overlayfs", "fuse-overlayfs"):
        raise RuntimeError("worker overlay upper/work require a separate /data filesystem; "
                           "nested overlay backing is unsupported (provide a data volume)")
    log(f"worker persistence filesystem: {backing}")

def host_shares():
    paths = []
    with open("/proc/self/mountinfo") as fh:
        for line in fh:
            left, _, right = line.partition(" - ")
            if right.startswith("virtiofs"):
                point = left.split()[4]
                if point.startswith(WORKSPACE + "/"):
                    paths.append(point)
    return paths


def mount(*args):
    subprocess.run(["/usr/bin/mount", *args], check=True)


def safe_target(relative):
    path = os.path.join(MERGED, relative.lstrip("/"))
    current = MERGED
    for part in relative.strip("/").split("/"):
        current = os.path.join(current, part)
        if os.path.lexists(current) and os.path.islink(current):
            raise RuntimeError(f"unsafe agent mountpoint: {relative}")
    os.makedirs(path, exist_ok=True)
    return path


class MountAttrs(ctypes.Structure):
    _fields_ = [("attr_set", ctypes.c_uint64), ("attr_clr", ctypes.c_uint64),
                ("propagation", ctypes.c_uint64), ("userns_fd", ctypes.c_uint64)]


def restrict_mounts(path, readonly=False):
    # Linux >= 5.12 is required. Never clear existing flags: this preserves
    # backend-enforced RO shares and confines nested agent mounts as well.
    attrs = MountAttrs(MOUNT_ATTR_NOSUID | MOUNT_ATTR_NODEV |
                       (MOUNT_ATTR_RDONLY if readonly else 0), 0, 0, 0)
    libc = ctypes.CDLL(None, use_errno=True)
    if not hasattr(libc, "mount_setattr"):
        raise RuntimeError("recursive mount restrictions require mount_setattr")
    call = libc.mount_setattr
    call.argtypes = [ctypes.c_int, ctypes.c_char_p, ctypes.c_uint,
                     ctypes.POINTER(MountAttrs), ctypes.c_size_t]
    call.restype = ctypes.c_int
    if call(AT_FDCWD, os.fsencode(path), AT_RECURSIVE, ctypes.byref(attrs), ctypes.sizeof(attrs)):
        raise OSError(ctypes.get_errno(), f"cannot restrict worker mounts: {path}")


def close_fds_except(keep):
    for name in os.listdir("/proc/self/fd"):
        fd = int(name)
        if fd not in keep:
            try:
                os.close(fd)
            except OSError as error:
                if error.errno != 9:
                    raise


def private_stdio():
    fd = os.open("/dev/null", os.O_RDWR | os.O_CLOEXEC)
    try:
        for target in (0, 1, 2):
            os.dup2(fd, target)
    finally:
        if fd > 2:
            os.close(fd)


# Only fixed IDs and bounded errno numbers cross the anonymous status mapping.
# Never preserve exception strings, paths, package output, environment or FDs.
WORKER_STAGES = ("not-started", "detach-session", "private-stdio", "close-inherited-fds",
                 "read-pending", "pivot-root", "drop-groups", "drop-gid", "drop-uid",
                 "create-namespaces", "wait-id-map", "fork-pid1", "wait-network",
                 "private-proc", "close-worker-fds", "executable-sanity", "package-reinstall", "ready",
                 "trusted-private-proc", "private-mounts", "private-ipc", "mount-policy")
STATUS_SIZE = 12


def worker_stage(status, name):
    stage_id = WORKER_STAGES.index(name)
    if status[2] == 0:
        status[1] = stage_id
        status[4:8] = b"\0" * 4


def freeze_worker_diagnostic(status):
    # Persisted /bin/true and package hooks are agent-controlled. They must not
    # influence stage/errno telemetry; only the pre-existing readiness result
    # may change after this point. The out-of-PID parent observes exit status.
    status[2] = 1


def worker_error(status, error):
    number = getattr(error, "errno", None)
    number = number if isinstance(number, int) and 0 < number < 4096 else 0
    if status[2] == 0:
        status[4:8] = struct.pack("!I", number)
    status[0] = ord("e")


def observe_worker_exit(status, wait_status):
    # Called only by the trusted parent outside the worker PID namespace. This
    # is an OS wait result, never agent stderr, output or exception text.
    code = os.waitstatus_to_exitcode(wait_status)
    status[8:12] = struct.pack("!i", code if -64 <= code <= 255 else 255)
    status[3] = 1


def failed_after_freeze(status):
    stage = status[1]
    return (status[0] == ord("e") and status[2] == 1 and stage < len(WORKER_STAGES)
            and WORKER_STAGES[stage] in ("executable-sanity", "package-reinstall"))


def worker_diagnostic(status):
    stage_id = status[1]
    stage = WORKER_STAGES[stage_id] if stage_id < len(WORKER_STAGES) else "unknown"
    number = struct.unpack("!I", bytes(status[4:8]))[0]
    number = number if 0 < number < 4096 else 0
    code = struct.unpack("!i", bytes(status[8:12]))[0] if status[3] == 1 else -1
    code = code if -64 <= code <= 255 else 255
    return f"stage={stage} errno={number} exit={code}"


def run_anchor_child(uid, gid, ready_w, go_r, status):
    try:
        anchor(uid, gid, ready_w, go_r, status)
    except Exception as error:
        # Works after private_stdio/FD closure and after the PID1 fork; no core
        # handle is reintroduced and no untrusted error text reaches core logs.
        worker_error(status, error)
    os._exit(1)

def pending_restore_snapshot():
    directory = fd = None
    try:
        directory = open_dir(ROOT)
        info = os.fstat(directory)
        if info.st_uid != 0 or info.st_mode & 0o022:
            return False, False
        try:
            fd = os.open(os.path.basename(PENDING), os.O_RDONLY | os.O_NOFOLLOW |
                         os.O_NONBLOCK | os.O_CLOEXEC, dir_fd=directory)
        except FileNotFoundError:
            return True, False
        info = os.fstat(fd)
        limit = 65536
        if (not stat.S_ISREG(info.st_mode) or info.st_uid != 0 or info.st_nlink != 1
                or info.st_mode & 0o022 or info.st_size > limit):
            return False, False
        data = b""
        while len(data) <= limit:
            chunk = os.read(fd, limit + 1 - len(data))
            if not chunk:
                break
            data += chunk
        if len(data) > limit:
            return False, False
        return True, any(PKG_NAME.match(token) for token in data.decode("ascii").split())
    except (OSError, UnicodeError):
        return False, False
    finally:
        for opened in (fd, directory):
            if opened is not None:
                try:
                    os.close(opened)
                except OSError:
                    pass


class ReadinessProgress:
    def __init__(self, pending, timeout):
        self.started = time.monotonic()
        self.next_report = self.started + 10
        self.pending = str(int(pending[1])) if pending[0] else "UNKNOWN"
        self.timeout = timeout
        self.failure = None
        self.emit("release-pid1")

    def detail(self, stage):
        elapsed = max(0, int(time.monotonic() - self.started))
        return (f"parent_stage={stage} elapsed_secs={elapsed} "
                f"pending_restore_requested={self.pending} timeout_secs={self.timeout}")

    def emit(self, stage):
        if stage not in ("release-pid1", "await-ready", "readiness-received", "ready",
                         "timeout", "worker-exited", "readiness-rejected", "failed"):
            raise ValueError("invalid parent readiness stage")
        log("post-network readiness " + self.detail(stage))

    def poll(self):
        now = time.monotonic()
        if now >= self.next_report:
            self.emit("await-ready")
            self.next_report = now + 10

    def fail(self, stage):
        self.failure = stage
        return RuntimeError(self.failure_detail())

    def failure_detail(self):
        return (self.detail(self.failure or "failed") +
                "; after correcting the reported resource or mirror issue, retry with "
                "`saturn down` then `saturn up`; a full guest volume can be grown with "
                "`saturn up --size <larger-GiB>` if host space is available; "
                "readiness has not been bypassed")


def wait_ready(status, pid, timeout, progress=None):
    deadline = time.monotonic() + timeout
    if progress is not None:
        deadline = progress.started + timeout
        progress.emit("await-ready")
        log("waiting for worker executable verification and optional package restoration; "
            "the active worker operation is not observable")
    def failure(stage, message):
        if progress is not None:
            if stage != "timeout":
                log("worker diagnostic " + worker_diagnostic(status))
            return progress.fail(stage)
        return RuntimeError(message + "; " + worker_diagnostic(status))
    while status[0] == 0:
        with open(f"/proc/{pid}/stat") as fh:
            if fh.read().rsplit(")", 1)[1].split()[0] == "Z":
                raise failure("worker-exited", "worker exited before readiness")
        if time.monotonic() >= deadline:
            raise failure("timeout", "worker readiness timed out")
        if progress is not None:
            progress.poll()
        time.sleep(0.05)
    result = bytes(status[:1])
    if failed_after_freeze(status):
        # Only agent-controlled code ran after the freeze, so a forged error
        # can request no more than the wipe the worker could do itself.
        log("worker diagnostic " + worker_diagnostic(status))
        result = b"b"
    if result not in (b"x", b"f", b"b"):
        raise failure("readiness-rejected", "worker setup failed")
    if progress is not None:
        progress.emit("readiness-received")
    return result


def worker_mounts(uid, gid):
    """Stage mounts in a CORE-owned namespace before unsharing the userns.

    The kernel locks inherited NODEV/NOSUID/RO flags across that privilege
    boundary. Setting them only in a worker-owned mount would let inner root
    remount them off and attack the core-credential file helper with a device.
    """
    mount("--make-rprivate", "/")
    opts = f"lowerdir={BASE},upperdir={UPPER},workdir={WORK},userxattr,nodev,nosuid"
    mount("-t", "overlay", "overlay", "-o", opts, MERGED)
    for rel in ("tmp", "run", "dev"):
        mode = "1777" if rel == "tmp" else "0755"
        mount("-t", "tmpfs", "tmpfs", "-o", f"nosuid,nodev,uid={uid},gid={gid},mode={mode}",
              safe_target(rel))
    for name in ("null", "zero", "random", "urandom", "tty"):
        target = f"{MERGED}/dev/{name}"
        with open(target, "w"):
            pass
        mount("--bind", f"/dev/{name}", target)
    mount("-t", "devpts", "devpts", "-o", "newinstance,ptmxmode=0666,mode=0620,nosuid,noexec",
          safe_target("dev/pts"))
    for name, target in (("ptmx", "pts/ptmx"), ("fd", "/proc/self/fd"),
                         ("stdin", "/proc/self/fd/0"), ("stdout", "/proc/self/fd/1"),
                         ("stderr", "/proc/self/fd/2")):
        os.symlink(target, f"{MERGED}/dev/{name}")
    for src in (WORKSPACE, UPLOADS):
        target = safe_target(src)
        mount("--rbind", src, target)
        restrict_mounts(target)
    for src in host_shares():
        # Shares are already nested in the workspace rbind.
        if not os.path.ismount(f"{MERGED}{src}"):
            raise RuntimeError(f"missing workspace share: {src}")
    if os.path.isdir(SKILLS):
        target = safe_target(SKILLS)
        mount("--rbind", SKILLS, target)
        restrict_mounts(target, readonly=True)
    safe_target("etc")
    safe_target("proc")
    # slirp exposes DNS without exposing the core's resolver or loopback.
    for rel, text in (("etc/resolv.conf", "nameserver 10.0.2.3\n"),
                      ("etc/hosts", "127.0.0.1 localhost\n::1 localhost\n")):
        target = os.path.join(MERGED, rel)
        if os.path.islink(target):
            os.unlink(target)
        with open(target, "w") as fh:
            fh.write(text)



def pivot_worker_root():
    """Remove the core tree from the namespace, not merely this process root.

    Run in a private core-owned mount namespace before unsharing the userns:
    inherited mount locks would otherwise forbid detaching the old root tree.
    No executable from the persisted worker overlay runs during this setup.
    """
    libc = ctypes.CDLL(None, use_errno=True)
    if libc.unshare(CLONE_NEWNS):
        raise OSError(ctypes.get_errno(), "required private pivot namespace unavailable")
    # Private propagation is mandatory for pivot_root; no old mount may escape
    # back to the supervisor or remain accessible to worker namespace re-entry.
    mount("--make-rprivate", "/")
    old = tempfile.mkdtemp(prefix=".old-core-root-", dir=MERGED)
    old_name = os.path.basename(old)
    os.chdir(MERGED)
    pivot = libc.pivot_root
    pivot.argtypes = [ctypes.c_char_p, ctypes.c_char_p]
    pivot.restype = ctypes.c_int
    if pivot(b".", os.fsencode(old_name)):
        raise OSError(ctypes.get_errno(), "required worker pivot_root failed")
    os.chdir("/")
    detach = libc.umount2
    detach.argtypes = [ctypes.c_char_p, ctypes.c_int]
    detach.restype = ctypes.c_int
    if detach(os.fsencode("/" + old_name), 2):  # MNT_DETACH
        raise OSError(ctypes.get_errno(), "cannot detach old core root")
    os.rmdir("/" + old_name)


def mount_private_proc():
    # Only the trusted helper calls this, after forking into the worker PID
    # namespace while retaining core user credentials and core-owned mounts.
    # No existing/core proc mount is retained, bound or exposed to the worker.
    libc = ctypes.CDLL(None, use_errno=True)
    call = libc.mount
    call.argtypes = [ctypes.c_char_p, ctypes.c_char_p, ctypes.c_char_p,
                     ctypes.c_ulong, ctypes.c_void_p]
    call.restype = ctypes.c_int
    if call(b"proc", b"/proc", b"proc", 2 | 4 | 8, None):  # NOSUID | NODEV | NOEXEC
        raise OSError(ctypes.get_errno(), "required private worker proc mount failed")


def enter_proc_mount_namespaces(root_fd, mount_fd, pid_fd):
    # Do NOT join the worker user namespace: mounting in core-owned mounts
    # requires core CAP_SYS_ADMIN. setns(PID) only affects children, so a fork
    # after this call is essential for proc's superblock to reference workers.
    libc = ctypes.CDLL(None, use_errno=True)
    call = libc.setns
    call.argtypes = [ctypes.c_int, ctypes.c_int]
    call.restype = ctypes.c_int
    for fd, kind in ((mount_fd, CLONE_NEWNS), (pid_fd, CLONE_NEWPID)):
        if call(fd, kind):
            raise OSError(ctypes.get_errno(), "required trusted proc namespace entry failed")
    os.fchdir(root_fd)
    os.chroot(".")
    os.chdir("/")


def run_private_proc_helper(root_fd, mount_fd, pid_fd, status):
    try:
        os.setsid()
        private_stdio()
        close_fds_except({0, 1, 2, root_fd, mount_fd, pid_fd})
        enter_proc_mount_namespaces(root_fd, mount_fd, pid_fd)
        for fd in (root_fd, mount_fd, pid_fd):
            os.close(fd)
        child = os.fork()
        if child:
            _, wait_status = os.waitpid(child, 0)
            os._exit(os.waitstatus_to_exitcode(wait_status) & 255)
        mount_private_proc()
        os._exit(0)
    except Exception as error:
        worker_error(status, error)
        os._exit(1)



@contextmanager
def hold_shutdown_signals():
    # Publish ownership/reap results before a pending supervisor stop can run.
    previous = signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGTERM, signal.SIGINT})
    try:
        yield previous
    finally:
        signal.pthread_sigmask(signal.SIG_SETMASK, previous)


def reap_owned_child(ownership, flags):
    # The kernel reap and release of numeric PID ownership must be indivisible
    # to SIGTERM/SIGINT handlers, including helpers AND the outer anchor.
    with hold_shutdown_signals():
        if ownership["pid"] is None:
            return ownership["wait_status"]
        dead, wait_status = os.waitpid(ownership["pid"], flags)
        if dead:
            ownership["wait_status"] = wait_status
            ownership["pid"] = None
            return wait_status
        return None


def wait_proc_helper(helper, timeout):
    deadline = time.monotonic() + timeout
    while True:
        wait_status = reap_owned_child(helper, os.WNOHANG)
        if wait_status is not None:
            return wait_status
        if time.monotonic() >= deadline:
            raise OSError(errno.ETIMEDOUT, "trusted private proc helper timed out")
        time.sleep(0.02)


def abort_proc_setup(helper, process, status):
    # PID1 death terminates EVERY descendant in the worker PID namespace. The
    # trusted helper's only child is forked AFTER worker PID namespace entry.
    # Numeric helper cleanup is allowed only while this DIRECT child is known
    # unreaped; consuming a wait result clears ownership before stop handlers.
    failure = None
    with hold_shutdown_signals():
        if process is not None:
            try:
                signal.pidfd_send_signal(process, signal.SIGKILL)
            except ProcessLookupError:
                pass
            except OSError as error:
                failure = error
        if helper is not None and helper["pid"] is not None:
            try:
                os.kill(helper["pid"], signal.SIGKILL)
            except ProcessLookupError:
                pass
            except OSError as error:
                failure = error
            wait_status = wait_proc_helper(helper, PROC_REAP_TIMEOUT_SECS)
            observe_worker_exit(status, wait_status)
        if failure is not None:
            raise failure


def verify_proc_pin_sources(pid, anchor_pid, root_fd, mount_fd, pid_fd):
    """Cross-bind worker handles to the trusted, unreaped outer anchor.

    The outer anchor is the supervisor's direct child, still blocked on PID1.
    Its active PID namespace is core, but PID_for_children is worker. No worker
    binary can change either process's root/namespaces before go. Comparing
    pinned kernel inode identities also rejects accidentally entering core.
    """
    fds = []
    try:
        lifetime = os.pidfd_open(anchor_pid, 0)
        fds.append(lifetime)
        identity = start_time(anchor_pid)
        expected = []
        for suffix in ("root", "ns/mnt", "ns/user", "ns/pid_for_children"):
            flags = os.O_DIRECTORY if suffix == "root" else 0
            fd = os.open(f"/proc/{anchor_pid}/{suffix}", os.O_RDONLY | os.O_CLOEXEC | flags)
            fds.append(fd)
            expected.append(fd)
        user = os.open(f"/proc/{pid}/ns/user", os.O_RDONLY | os.O_CLOEXEC)
        fds.append(user)
        core = []
        for suffix in ("root", "ns/mnt", "ns/user", "ns/pid"):
            flags = os.O_DIRECTORY if suffix == "root" else 0
            fd = os.open(f"/proc/self/{suffix}", os.O_RDONLY | os.O_CLOEXEC | flags)
            fds.append(fd)
            core.append(fd)
        def inode(fd):
            info = os.fstat(fd)
            return info.st_dev, info.st_ino
        for actual, trusted, initial in zip((root_fd, mount_fd, user, pid_fd), expected, core):
            if inode(actual) != inode(trusted) or inode(actual) == inode(initial):
                raise RuntimeError("worker proc handles do not match isolated trusted anchor")
        if start_time(anchor_pid) != identity or select.select([lifetime], [], [], 0)[0]:
            raise RuntimeError("trusted outer anchor identity changed during proc pinning")
    finally:
        for fd in fds:
            os.close(fd)



def release_worker_process(ownership, kill=True):
    # A numeric announcement/lifetime pin is NOT signal authority. Only the
    # completed anchor/root/namespace binding grants ownership of this PID1.
    with hold_shutdown_signals():
        fd = ownership["pidfd"]
        if fd is None:
            return
        try:
            if kill and ownership["verified"]:
                signal.pidfd_send_signal(fd, signal.SIGKILL)
        except ProcessLookupError:
            pass
        finally:
            ownership["pidfd"] = None
            os.close(fd)


def prepare_worker_proc(pid, status, anchor_pid, ownership=None):
    """Mount a fresh PID-private proc before cloning worker-owned mounts.

    A user-owned mount namespace cannot mount proc with no already-visible
    proc (mount_too_revealing). Pivot removed the core tree, so the trusted
    parent must create a NEW proc superblock associated with the worker PID
    namespace. The short-lived core helper exits before PID1 is released;
    neither its credentials nor its pinned namespace/root FDs survive to any
    worker executable. No fallback binds the core proc or weakens restrictions.
    """
    worker_stage(status, "trusted-private-proc")
    fds = []
    private_owner = ownership is None
    if private_owner:
        ownership = {"pidfd": None, "verified": False}
    process = None
    helper = None
    try:
        # The init PID is supplied by the trusted anchor while it waits for go.
        # Pin its lifetime and recheck start time around all /proc opens: if it
        # dies/reuses the numeric PID, no helper may join mismatched handles.
        with hold_shutdown_signals():
            process = os.pidfd_open(pid, 0)
            ownership["pidfd"] = process
        identity = start_time(pid)
        for path, flags in ((f"/proc/{pid}/root", os.O_DIRECTORY),
                            (f"/proc/{pid}/ns/mnt", 0), (f"/proc/{pid}/ns/pid", 0)):
            fds.append(os.open(path, os.O_RDONLY | os.O_CLOEXEC | flags))
        verify_proc_pin_sources(pid, anchor_pid, *fds)
        if start_time(pid) != identity or select.select([process], [], [], 0)[0]:
            raise RuntimeError("worker identity changed during private proc setup")
        ownership["start_time"] = identity
        ownership["verified"] = True  # Candidate handles are now identity-bound, not merely live.
        helper = {"pid": None, "wait_status": None}
        with hold_shutdown_signals() as previous:
            child = os.fork()
            if child == 0:
                try:
                    signal.pthread_sigmask(signal.SIG_SETMASK, previous)
                    run_private_proc_helper(*fds, status)
                except BaseException as error:
                    worker_error(status, error)
                os._exit(1)
            helper["pid"] = child  # Published before a pending stop handler can run.
        wait_status = wait_proc_helper(helper, PROC_SETUP_TIMEOUT_SECS)
        if os.waitstatus_to_exitcode(wait_status):
            observe_worker_exit(status, wait_status)
            raise RuntimeError("trusted private proc helper failed")
    except BaseException as error:
        if status[0] != ord("e"):
            worker_error(status, error)
        abort_proc_setup(helper, process if ownership["verified"] else None, status)
        raise
    finally:
        for fd in fds:
            os.close(fd)
        if private_owner:
            release_worker_process(ownership, kill=False)



def pin_worker_network(pid, anchor_pid, ownership):
    """Verify NETWORK and USER handles, never let slirp reopen a numeric PID.

    Proc/root/PID binding has completed while PID1 remains blocked on go. The
    returned namespace FDs retain that identity even if the numeric PID dies or
    is reused after verification. They match the trusted unreaped outer anchor
    and must differ from core; NET's kernel owner must be the pinned USER.
    """
    if not ownership["verified"] or ownership["pidfd"] is None:
        raise RuntimeError("network configuration requires verified worker ownership")
    fds = []
    kept = set()
    try:
        process = ownership["pidfd"]
        identity = ownership["start_time"]
        if start_time(pid) != identity or select.select([process], [], [], 0)[0]:
            raise RuntimeError("worker identity changed before network pinning")
        anchor = os.pidfd_open(anchor_pid, 0)
        fds.append(anchor)
        anchor_start = start_time(anchor_pid)
        def opened(path):
            fd = os.open(path, os.O_RDONLY | os.O_CLOEXEC)
            fds.append(fd)
            return fd
        net, user = (opened(f"/proc/{pid}/ns/{name}") for name in ("net", "user"))
        expected_net, expected_user = (opened(f"/proc/{anchor_pid}/ns/{name}") for name in ("net", "user"))
        core_net, core_user = (opened(f"/proc/self/ns/{name}") for name in ("net", "user"))
        owner = fcntl.ioctl(net, 0xb701)  # NS_GET_USERNS identifies the pinned NET's owner.
        fds.append(owner)
        def inode(fd):
            info = os.fstat(fd)
            return info.st_dev, info.st_ino
        if (inode(net) != inode(expected_net) or inode(net) == inode(core_net)
                or inode(user) != inode(expected_user) or inode(user) == inode(core_user)
                or inode(owner) != inode(user)):
            raise RuntimeError("worker network handles do not match isolated trusted anchor")
        if (start_time(pid) != identity or start_time(anchor_pid) != anchor_start
                or select.select([process, anchor], [], [], 0)[0]):
            raise RuntimeError("worker or anchor identity changed during network pinning")
        kept.update((net, user))
        return net, user
    finally:
        for fd in fds:
            if fd not in kept:
                os.close(fd)


def stop_worker_slirp(control):
    # Mask supervisor stops across Popen's own poll/reap + ownership release.
    with hold_shutdown_signals():
        process = control["process"]
        if process is None:
            return
        failed = False
        escalate = False
        reaped = False
        try:
            process.terminate()
        except BaseException:
            failed = escalate = True
        if not escalate:
            try:
                process.wait(timeout=10)
                reaped = True
            except subprocess.TimeoutExpired:
                escalate = True
            except BaseException:
                failed = escalate = True
        if escalate:
            try:
                process.kill()
            except BaseException:
                failed = True
            try:
                process.wait(timeout=PROC_REAP_TIMEOUT_SECS)
                reaped = True
            except BaseException:
                failed = True
        if reaped:
            control["process"] = None
        if failed:
            raise RuntimeError("isolation network cleanup failed") from None


def configure_worker_network(pid, anchor_pid, ownership, control, status):
    worker_stage(status, "wait-network")
    fds = []
    try:
        with hold_shutdown_signals():
            net, user = pin_worker_network(pid, anchor_pid, ownership)
            fds.extend((net, user))
            ready_r, ready_w = os.pipe()
            fds.extend((ready_r, ready_w))
        # v1.2.1 main.c: path mode + supplied USER path skip BOTH numeric PID
        # namespace reopens. /proc/self/fd resolves inherited CLOEXEC exceptions,
        # not an agent-controlled pathname or a new /proc/<candidate-PID> lookup.
        with hold_shutdown_signals() as previous:
            control["process"] = subprocess.Popen(
                ["/usr/bin/slirp4netns", "--configure", "--disable-host-loopback",
                 "--netns-type=path", f"--userns-path=/proc/self/fd/{user}",
                 "--ready-fd", str(ready_w), f"/proc/self/fd/{net}", "tap0"],
                pass_fds=(net, user, ready_w),
                preexec_fn=lambda: signal.pthread_sigmask(signal.SIG_SETMASK, previous))
        with hold_shutdown_signals():
            os.close(ready_w)
            fds.remove(ready_w)
        read_exact(ready_r, 1)
    except BaseException as error:
        worker_error(status, error)
        stop_worker_slirp(control)
        raise
    finally:
        with hold_shutdown_signals():
            for fd in fds:
                os.close(fd)


def isolate_worker_mounts():
    # This final clone is owned by the worker userns. Kernel inheritance locks
    # NODEV/NOSUID/RO on the staged overlay/shares and the new private proc.
    if (os.getpid() != 1 or os.readlink("/proc/self/ns/pid") != os.readlink("/proc/1/ns/pid")
            or os.readlink("/proc/self/ns/user") != os.readlink("/proc/1/ns/user")):
        raise RuntimeError("private proc does not refer to the worker PID1 namespace")
    libc = ctypes.CDLL(None, use_errno=True)
    if libc.unshare(CLONE_NEWNS):
        raise OSError(ctypes.get_errno(), "required worker-owned mount namespace unavailable")


def mount_private_ipc():
    # mqueue binds to the mounter's IPC namespace, so only worker PID1 may
    # mount it. /dev is already a per-root tmpfs, which keeps POSIX shm private.
    os.makedirs("/dev/shm", exist_ok=True)
    os.chmod("/dev/shm", 0o1777)
    os.makedirs("/dev/mqueue", exist_ok=True)
    libc = ctypes.CDLL(None, use_errno=True)
    call = libc.mount
    call.argtypes = [ctypes.c_char_p, ctypes.c_char_p, ctypes.c_char_p,
                     ctypes.c_ulong, ctypes.c_void_p]
    call.restype = ctypes.c_int
    if call(b"mqueue", b"/dev/mqueue", b"mqueue", 2 | 4 | 8, None):  # NOSUID | NODEV | NOEXEC
        raise OSError(ctypes.get_errno(), "required private worker mqueue mount failed")


def read_exact(fd, count, timeout=120):
    data = b""
    deadline = time.monotonic() + timeout
    while len(data) < count:
        remaining = deadline - time.monotonic()
        if remaining <= 0 or not select.select([fd], [], [], remaining)[0]:
            raise RuntimeError("isolation setup timed out")
        chunk = os.read(fd, count - len(data))
        if not chunk:
            raise RuntimeError("isolation setup process exited")
        data += chunk
    return data


def toolchain_healthy():
    """Whether every executable the runtime launches in the worker still runs."""
    for argv in TOOLCHAIN_PROBES:
        try:
            if subprocess.run(argv, timeout=PROBE_TIMEOUT_SECS).returncode:
                return False
        except (OSError, subprocess.SubprocessError):
            return False
    return True


def anchor(uid, gid, ready_w, go_r, status):
    # /dev/tty is safe only with no inherited core controlling terminal.
    worker_stage(status, "detach-session")
    os.setsid()
    worker_stage(status, "private-stdio")
    private_stdio()
    worker_stage(status, "close-inherited-fds")
    close_fds_except({0, 1, 2, ready_w, go_r})
    worker_stage(status, "read-pending")
    try:
        with open(PENDING) as fh:
            pkgs = [p for p in fh.read().split() if PKG_NAME.match(p)]
    except FileNotFoundError:
        pkgs = []
    worker_stage(status, "pivot-root")
    pivot_worker_root()
    worker_stage(status, "drop-groups")
    os.setgroups([])
    worker_stage(status, "drop-gid")
    os.setgid(gid)
    worker_stage(status, "drop-uid")
    os.setuid(uid)
    worker_stage(status, "create-namespaces")
    libc = ctypes.CDLL(None, use_errno=True)
    if libc.unshare(WORKER_NS_FLAGS) != 0:
        raise OSError(ctypes.get_errno(), "required namespace creation failed")
    worker_stage(status, "wait-id-map")
    os.write(ready_w, b"x")
    read_exact(go_r, 1)
    worker_stage(status, "fork-pid1")
    pid = os.fork()
    if pid:
        os.write(ready_w, struct.pack("!I", pid))
        os.close(ready_w)
        os.close(go_r)
        _, child_status = os.waitpid(pid, 0)
        observe_worker_exit(status, child_status)
        os._exit(os.waitstatus_to_exitcode(child_status) & 255)
    os.close(ready_w)
    worker_stage(status, "wait-network")
    read_exact(go_r, 1)
    os.close(go_r)
    # The parent has mounted a new worker-PID proc and reaped its trusted
    # helper. Only now clone core-owned mounts into the worker userns.
    worker_stage(status, "private-mounts")
    isolate_worker_mounts()
    worker_stage(status, "private-ipc")
    mount_private_ipc()
    worker_stage(status, "mount-policy")
    install_worker_mount_policy()
    os.chdir("/")
    # No package hook may inherit a ready/control pipe, terminal or outer root
    # handle. Readiness uses anonymous shared memory, not /proc/1/fd entries.
    worker_stage(status, "close-worker-fds")
    close_fds_except({0, 1, 2})
    os.environ["HOME"] = "/root"
    worker_stage(status, "executable-sanity")
    freeze_worker_diagnostic(status)
    if not toolchain_healthy():
        status[0] = ord("b")
        os._exit(13)
    prepare_worker_apt()
    ok = reinstall_pending(pkgs)
    status[0] = ord("x" if ok else "f")
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
    signal.signal(signal.SIGINT, lambda *_: sys.exit(0))
    while True:
        try:
            os.waitpid(-1, 0)
        except ChildProcessError:
            time.sleep(0.1)


def start_time(pid):
    with open(f"/proc/{pid}/stat") as fh:
        return int(fh.read().rsplit(")", 1)[1].split()[19])


def anchor_alive(private=False):
    """Whether PID_FILE names a live isolated worker; private also demands a
    root-owned 0600 regular manifest."""
    try:
        fd = os.open(PID_FILE, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC)
        with os.fdopen(fd) as fh:
            info = os.fstat(fh.fileno())
            if private and not (stat.S_ISREG(info.st_mode) and info.st_uid == 0
                                and stat.S_IMODE(info.st_mode) == 0o600):
                return False
            record = json.load(fh)
        pid = record["pid"]
        return (record["version"] == 1 and record["root"] == MERGED
                and start_time(pid) == record["start_time"]
                and all(os.readlink(f"/proc/{pid}/ns/{kind}")
                        != os.readlink(f"/proc/self/ns/{kind}")
                        for kind in ("user", "mnt", "pid", "net")))
    except (OSError, ValueError, KeyError, TypeError):
        return False


def publish_manifest(pid):
    record = {"version": 1, "pid": pid, "start_time": start_time(pid), "root": MERGED}
    write_state(PID_FILE, json.dumps(record))



def run_bounded(argv, fds, timeout=PROBE_TIMEOUT_SECS, *, before_exec=None):
    """argv's exit code, or None past the timeout, when its session is killed."""
    with hold_shutdown_signals() as previous:
        def prepare():
            signal.pthread_sigmask(signal.SIG_SETMASK, previous)
            if before_exec is not None:
                before_exec()
        process = subprocess.Popen(
            argv, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            env={"PATH": "/usr/sbin:/usr/bin:/sbin:/bin"}, pass_fds=fds, start_new_session=True,
            preexec_fn=prepare)
    try:
        return process.wait(timeout=timeout)
    except subprocess.TimeoutExpired:
        return None
    finally:
        if process.returncode is None:
            # The unreaped leader keeps its group id from being reused.
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            process.wait()


def probe_worker_toolchain(pid, ownership):
    """Run the toolchain probes in the live worker; None when inconclusive.

    Only the exit status of the core's nsenter is trusted, never worker output.
    """
    fds = []
    try:
        for suffix in ("root", "ns/user", "ns/mnt", "ns/pid", "ns/net", "ns/ipc"):
            flags = os.O_DIRECTORY if suffix == "root" else 0
            fds.append(os.open(f"/proc/{pid}/{suffix}", os.O_RDONLY | os.O_CLOEXEC | flags))
        process = ownership["pidfd"]
        if (process is None or not ownership["verified"] or start_time(pid) != ownership.get("start_time")
                or select.select([process], [], [], 0)[0]):
            return None
        root, user, mnt, pid_ns, net, ipc = (f"/proc/self/fd/{fd}" for fd in fds)
        enter = ["/usr/bin/nsenter", f"--user={user}", f"--mount={mnt}", f"--pid={pid_ns}",
                 f"--net={net}", f"--ipc={ipc}", f"--root={root}", f"--wd={root}",
                 "--setuid", "0", "--setgid", "0", "--"]
        # Load, a kill or an nsenter fault must not wipe a healthy layer.
        verdict = True
        for argv in TOOLCHAIN_PROBES:
            code = run_bounded([*enter, *argv], fds, before_exec=install_worker_mount_policy)
            if code in PROBE_EXEC_FAILED:
                return False
            if code != 0:
                verdict = None
        return verdict
    except (OSError, ValueError, IndexError, subprocess.SubprocessError):
        return None
    finally:
        for fd in fds:
            os.close(fd)


def claim_heal(now):
    """Record a heal now, unless HEAL_LIMIT already ran within the window."""
    directory = open_dir(ROOT)
    try:
        recent = []
        try:
            fd = os.open(os.path.basename(HEALS), os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC,
                         dir_fd=directory)
        except FileNotFoundError:
            pass
        else:
            try:
                info = os.fstat(fd)
                if stat.S_ISREG(info.st_mode) and info.st_size <= 4096:
                    for token in os.read(fd, 4097).split():
                        if token.isdigit() and 0 <= now - int(token) < HEAL_WINDOW_SECS:
                            recent.append(int(token))
            finally:
                os.close(fd)
        if len(recent) >= HEAL_LIMIT:
            return False
        recent.append(int(now))
        atomic_write(directory, os.path.basename(HEALS), "\n".join(str(moment) for moment in recent))
        return True
    finally:
        os.close(directory)


class ToolchainWatchdog:
    """Probes a ready worker; asks for a heal after consecutive failures."""

    def __init__(self, probe):
        self.probe = probe
        self.next_probe = time.monotonic() + WATCHDOG_INTERVAL_SECS
        self.failures = 0

    def heal_due(self):
        if time.monotonic() < self.next_probe:
            return False
        healthy = self.probe()
        self.next_probe = time.monotonic() + WATCHDOG_INTERVAL_SECS
        if healthy is None:
            return False
        self.failures = 0 if healthy else self.failures + 1
        if self.failures < WATCHDOG_FAILURES:
            return False
        try:
            if claim_heal(time.time()):
                return True
        except OSError as error:
            log(f"worker toolchain broken; cannot record a heal errno={error.errno or 0}; sandbox left as is")
            return False
        log(f"worker toolchain broken; heal limit of {HEAL_LIMIT} per hour reached; sandbox left as is")
        return False


def heal_worker_domain(init_process, outer_anchor):
    """Kill the ready worker, then discard its agent layer."""
    drop_pid_file()
    release_worker_process(init_process)
    wait_proc_helper(outer_anchor, PROC_REAP_TIMEOUT_SECS)
    discard_agent_layer()


def cleanup_worker_domain(go_w, ready_r, init_process, outer_anchor, slirp, readiness, setup=None):
    # Nested cleanup helpers must not deliver a pending stop mid-transaction.
    with hold_shutdown_signals():
        failed = False
        actions = (drop_pid_file,
                   lambda: os.close(go_w) if go_w is not None else None,
                   lambda: os.close(ready_r) if ready_r is not None else None,
                   lambda: release_worker_process(init_process),
                   lambda: abort_proc_setup(outer_anchor, None, readiness),
                   lambda: stop_worker_slirp(slirp),
                   lambda: readiness.close() if readiness is not None else None)
        if setup is not None:
            # Partial setup retains the parent-only ends and the lifetime lock.
            # Each is attempted even if a preceding domain cleanup action failed.
            actions += tuple(lambda key=key: os.close(setup[key]) if setup[key] is not None else None
                             for key in ("ready_w", "go_r", "lock"))
        for action in actions:
            try:
                action()
            except BaseException:
                failed = True
        if failed:
            raise RuntimeError("isolation cleanup failed") from None


def main():
    reexec_scrubbed()
    log_core_credentials()
    lock = os.open(LOCK_FILE, os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    if anchor_alive():
        raise RuntimeError("an anchor is already running")
    drop_pid_file()
    uid, gid = agent_ids()
    if uid in (0, os.getuid()) or gid in (0, os.getgid()) or not shutil.which("slirp4netns"):
        raise RuntimeError("isolation requires a non-core agent UID/GID and slirp4netns")
    ensure_core_tun()
    prepare_data_root(DATA_ROOT)
    if SHARED_SKILLS:
        prepare_catalog(SKILLS)
    os.makedirs(ROOT, exist_ok=True)
    if not os.path.isdir(ROOT) or os.path.islink(ROOT):
        raise RuntimeError("unsafe agentroot")
    os.lchown(ROOT, 0, 0)
    os.chmod(ROOT, 0o755)
    sanitize_root()
    require_overlay_backing()
    if reinstall_exhausted():
        drop_pending()
    libc = ctypes.CDLL(None, use_errno=True)
    if libc.unshare(CLONE_NEWNS):
        raise OSError(ctypes.get_errno(), "required core-owned staging mount namespace unavailable")
    mount("--make-rprivate", "/")
    if not userns_available(uid, gid) or not build_base(uid, gid):
        return 1
    for d in (UPPER, WORK, MERGED):
        os.makedirs(d, exist_ok=True)
        os.lchown(d, uid, gid)
    scrub_protected_deletions()
    worker_mounts(uid, gid)
    pending = pending_restore_snapshot()
    progress = None
    # Every handler-visible owner exists before registration. No domain
    # resource is acquired outside the guarded transaction below.
    ready_r = go_w = readiness = None
    outer_anchor = {"pid": None, "wait_status": None}
    setup = {"ready_w": None, "go_r": None, "lock": lock}
    slirp = {"process": None}
    init_pid = None
    init_process = {"pidfd": None, "verified": False}
    shutdown = {"committed": False}
    def stop(*_):
        # First stop unwinds promptly; later stops cannot interrupt shutdown entry.
        if not shutdown["committed"]:
            shutdown["committed"] = True
            raise RuntimeError("anchor supervisor stopped")
    try:
        with hold_shutdown_signals():
            signal.signal(signal.SIGTERM, stop)
            signal.signal(signal.SIGINT, stop)
        with hold_shutdown_signals() as previous:
            ready_r, setup["ready_w"] = os.pipe()
            setup["go_r"], go_w = os.pipe()
            readiness = mmap.mmap(-1, STATUS_SIZE)
            pid = os.fork()
            if pid == 0:
                # A child must not inherit the supervisor's ownership handler
                # or signal mask. It never enters the parent's finalizer.
                try:
                    signal.signal(signal.SIGTERM, signal.SIG_DFL)
                    signal.signal(signal.SIGINT, signal.SIG_DFL)
                    signal.pthread_sigmask(signal.SIG_SETMASK, previous)
                    os.close(lock)
                    os.close(ready_r)
                    os.close(go_w)
                    run_anchor_child(uid, gid, setup["ready_w"], setup["go_r"], readiness)
                except BaseException as error:
                    worker_error(readiness, error)
                os._exit(1)
            # No stop may unwind between fork and this DIRECT-child publication.
            outer_anchor["pid"] = pid
            os.close(setup["ready_w"])
            setup["ready_w"] = None
            os.close(setup["go_r"])
            setup["go_r"] = None
        read_exact(ready_r, 1)
        with open(f"/proc/{pid}/setgroups", "w") as fh:
            fh.write("allow")
        for kind, own in (("uid_map", uid), ("gid_map", gid)):
            with open(f"/proc/{pid}/{kind}", "w") as fh:
                fh.write(f"0 {own} 1\n1 {SUB_FIRST} {SUB_COUNT}\n")
        os.write(go_w, b"x")
        init_pid = struct.unpack("!I", read_exact(ready_r, 4))[0]
        prepare_worker_proc(init_pid, readiness, pid, init_process)
        configure_worker_network(init_pid, pid, init_process, slirp, readiness)
        log_worker_security(init_pid)
        progress = ReadinessProgress(pending, APT_TIMEOUT_SECS * 2 + 120)
        os.write(go_w, b"x")
        with hold_shutdown_signals():
            os.close(go_w)
            go_w = None
        status = wait_ready(readiness, pid, APT_TIMEOUT_SECS * 2 + 120, progress)
        if status == b"b":
            log(str(progress.fail("readiness-rejected")))
            log("worker sandbox failed its toolchain checks; discarding the agent layer")
            wait_proc_helper(outer_anchor, PROC_REAP_TIMEOUT_SECS)
            pid = None
            init_pid = None
            discard_agent_layer()
            shutdown["committed"] = True
            return 1
        if status == b"f":
            note_reinstall_failure()
        else:
            drop_pending()
        publish_manifest(init_pid)
        progress.emit("ready")
        log("isolated agent domain ready")
        watchdog = ToolchainWatchdog(lambda: probe_worker_toolchain(init_pid, init_process))
        while True:
            wait_status = reap_owned_child(outer_anchor, os.WNOHANG)
            if wait_status is not None:
                pid = None
                init_pid = None
                shutdown["committed"] = True
                return ANCHOR_RESTART_EXIT
            if slirp["process"].poll() is not None:
                shutdown["committed"] = True
                return ANCHOR_RESTART_EXIT
            if watchdog.heal_due():
                log("worker toolchain broken; rebuilding sandbox")
                heal_worker_domain(init_process, outer_anchor)
                pid = None
                init_pid = None
                shutdown["committed"] = True
                return ANCHOR_RESTART_EXIT
            time.sleep(0.2)
    except BaseException as error:
        shutdown["committed"] = True
        if isinstance(error, Exception):
            if progress is not None:
                diagnostic = progress.failure_detail()
            else:
                diagnostic = worker_diagnostic(readiness) if readiness is not None else "stage=supervisor-setup errno=0 exit=-1"
            raise RuntimeError("isolation startup failed; " + diagnostic) from None
        raise
    finally:
        cleanup_worker_domain(go_w, ready_r, init_process, outer_anchor, slirp, readiness, setup)


def drop_pid_file():
    try:
        os.unlink(PID_FILE)
    except FileNotFoundError:
        pass


if __name__ == "__main__":
    if sys.argv[1:] == ["--check-ready"]:
        sys.exit(0 if anchor_alive(private=True) else 1)
    if sys.argv[1:] == ["--layout"]:
        # The entrypoint derives every exported path from these lines.
        try:
            store = user_store(os.environ.get(USER_STORE_ENV), SKILLS)
            prepare_data_root(DATA_ROOT, create=True)
            if SHARED_SKILLS:
                prepare_catalog(SKILLS, create=True)
            if store:
                prepare_user_store(store)
        except (OSError, RuntimeError, ValueError) as error:
            sys.exit(f"[agent-ns] {error}")
        print(DATA_ROOT, default_pid_file(DATA_ROOT), SKILLS, sep="\n")
        sys.exit(0)
    try:
        sys.exit(main())
    except Exception as error:
        log(str(error))
        sys.exit(1)
