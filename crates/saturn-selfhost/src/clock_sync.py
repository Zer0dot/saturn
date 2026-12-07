"""Discipline the guest to a local hypervisor clock, independent of networking."""

import os
from pathlib import Path
import sys
import time

SECOND = 1_000_000_000
INTERVAL = 5


def find_clock(sys_class, kind, driver):
    for node in sys_class.glob(f"{kind}/{kind}[0-9]*"):
        try:
            if driver(node):
                return node
        except FileNotFoundError:
            continue
    raise OSError(f"no {kind} host clock found")


def read_host_ns(backend, sys_class=Path("/sys/class"), dev=Path("/dev")):
    if backend == "kvm":
        node = find_clock(
            sys_class, "ptp", lambda p: (p / "clock_name").read_text().strip() == "KVM virtual PTP"
        )
        fd = os.open(dev / node.name, os.O_RDONLY)
        try:
            # Linux FD_TO_CLOCKID: read live host realtime via KVM clock pairing.
            return time.clock_gettime_ns((~fd << 3) | 3)
        finally:
            os.close(fd)

    if backend != "hvf":
        raise ValueError(f"unknown clock backend: {backend}")
    node = find_clock(
        sys_class, "rtc", lambda p: (p / "name").read_text().split()[:1] == ["rtc-pl031"]
    )
    return int((node / "since_epoch").read_text()) * SECOND


def set_guest_ns(ns):
    time.clock_settime_ns(time.CLOCK_REALTIME, ns)


def sync_once(backend, read_host=read_host_ns, read_guest=time.time_ns, set_guest=set_guest_ns):
    host_ns = read_host(backend)
    if host_ns <= 0:
        raise ValueError("invalid host clock sample")
    skew_ns = host_ns - read_guest()
    # PL031 rounds down to a whole second; don't step on quantization alone.
    tolerance = SECOND // 4 if backend == "kvm" else 2 * SECOND
    if abs(skew_ns) > tolerance:
        set_guest(host_ns)
        return skew_ns
    return None


def tick(backend, ready, sync=sync_once):
    try:
        skew = sync(backend)
    except (OSError, ValueError) as error:
        if ready is not False:
            log(backend, f"sync failed; retrying: {error}")
        return False
    if not ready:
        log(backend, "host clock ready")
    if skew is not None:
        log(backend, f"corrected guest realtime by {skew / SECOND:+.3f}s")
    return True


def log(backend, message):
    print(f"[clock-sync:{backend}] {message}", file=sys.stderr, flush=True)


def main(backend):
    ready = tick(backend, None)
    if os.fork() == 0:
        while True:
            time.sleep(INTERVAL)
            ready = tick(backend, ready)


if __name__ == "__main__":
    main(sys.argv[1])
