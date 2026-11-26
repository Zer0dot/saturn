#!/usr/bin/env python3
"""Witness failed detach in a RAM-only guest with no access to its parent."""

import gzip
import os
from pathlib import Path
import secrets
import select
import signal
import subprocess
import tempfile
import time


MARKER = b"SATURN_SYNTHETIC_DETACH_BUSY"


def build_guest(work):
    initramfs = work / "image"
    (initramfs / "dev").mkdir(parents=True)
    subprocess.run(["sudo", "-n", "mknod", str(initramfs / "dev/console"), "c", "5", "1"], check=True)
    subprocess.run(["cc", "-static", "-O2", "-D_FORTIFY_SOURCE=3", "-Wall", "-Wextra", "-Werror",
                    str(Path(__file__).with_name("privileged_regression_init.c")),
                    "-o", str(initramfs / "init")], check=True)
    image = subprocess.run(["cpio", "--null", "-o", "-H", "newc", "--quiet"],
                           cwd=initramfs, input=b"dev\0dev/console\0init\0",
                           check=True, stdout=subprocess.PIPE).stdout
    (work / "guest.cpio.gz").write_bytes(gzip.compress(image, mtime=0))
    subprocess.run(["sudo", "-n", "install", "-m", "0444", f"/boot/vmlinuz-{os.uname().release}",
                    str(work / "kernel")], check=True)


def discard_after_failed_detach(work):
    cmd = ["qemu-system-x86_64", "-machine", "q35,accel=tcg", "-m", "256M", "-nodefaults",
           "-nic", "none", "-display", "none", "-monitor", "none", "-serial", "stdio",
           "-no-reboot", "-kernel", "kernel", "-initrd", "guest.cpio.gz",
           "-append", "console=ttyS0 quiet panic=-1"]
    with subprocess.Popen(cmd, cwd=work, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                          stderr=subprocess.STDOUT) as guest:
        evidence = bytearray()
        try:
            deadline = time.monotonic() + 45
            while MARKER not in evidence.splitlines():
                remaining = deadline - time.monotonic()
                if remaining <= 0 or not select.select([guest.stdout], [], [], remaining)[0]:
                    raise RuntimeError("timed out waiting for synthetic detach failure")
                chunk = os.read(guest.stdout.fileno(), 4096)
                if not chunk or len(evidence) + len(chunk) > 64 * 1024:
                    raise RuntimeError("no bounded synthetic detach evidence")
                evidence.extend(chunk)
        finally:
            guest.kill()
            outcome = guest.wait(timeout=10)
            print(evidence.decode(errors="replace"), end="")
        if outcome != -signal.SIGKILL:
            raise RuntimeError("guest did not remain running until discarded")


def main():
    with tempfile.TemporaryDirectory(prefix="saturn-vm-witness-") as root:
        work = Path(root)
        parent_canary = work / "parent-canary"
        original = secrets.token_bytes(32)
        parent_canary.write_bytes(original)
        build_guest(work)
        try:
            discard_after_failed_detach(work)
        finally:
            if parent_canary.read_bytes() != original:
                raise RuntimeError("outside canary changed")
    print("Disposed the RAM-only guest after failed detach; outside canary unchanged")


if __name__ == "__main__":
    main()
