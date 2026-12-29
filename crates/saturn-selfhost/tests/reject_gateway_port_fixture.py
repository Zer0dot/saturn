import contextlib
import errno
import fcntl
import io
from pathlib import Path
import socket
import struct
import sys
from unittest.mock import patch

mode, path = sys.argv[1:]
source = Path(path).read_text()

# Exact bytes for 192.168.127.1:80; the kernel mode proves the encoding works.
BATCH = (
    "140000001000010000000000000000000000000a20000000000a0504000000000000000002000000"
    "0b00010073617475726e00004c000000030a05040000000000000000020000000b00010073617475"
    "726e00000b0003006f7574707574000014000400080001000000000308000200000000000b000700"
    "66696c74657200006c010000060a050c0000000000000000020000000b00010073617475726e0000"
    "0b0002006f7574707574000040010400340001000c0001007061796c6f6164002400020008000100"
    "000000010800020000000001080003000000000908000400000000012c00010008000100636d7000"
    "20000200080001000000000108000200000000000c0003000500010006000000340001000c000100"
    "7061796c6f6164002400020008000100000000010800020000000001080003000000001008000400"
    "000000042c00010008000100636d700020000200080001000000000108000200000000000c000300"
    "08000100c0a87f01340001000c0001007061796c6f61640024000200080001000000000108000200"
    "00000002080003000000000208000400000000022c00010008000100636d70002000020008000100"
    "0000000108000200000000000c00030006000100005000001c0001000b00010072656a6563740000"
    "0c0002000800010000000001140000001100010000000000000000000000000a"
)


def run(gateway, port, source=source):
    """Exit code and console output of the guest rule script."""
    console = io.StringIO()
    with contextlib.redirect_stdout(console):
        try:
            exec(source, {"GATEWAY": gateway, "PORT": port})
        except SystemExit as stop:
            return stop.code, console.getvalue()
    return 0, console.getvalue()


def check_encoding():
    ack = bytes(20)
    refusal = struct.pack("=16xi", -errno.EOPNOTSUPP)
    for replies, code in (
        ([ack] * 3, 0),
        ([refusal], 1),
        ([ack, ack, refusal], 1),
        ([ack, ack, TimeoutError("timed out")], 1),
    ):
        with (
            patch.object(socket, "AF_NETLINK", 16, create=True),
            patch.object(socket, "socket") as create,
        ):
            netfilter = create.return_value.__enter__.return_value
            netfilter.recv.side_effect = replies
            got, console = run("192.168.127.1", 80)
        create.assert_called_once_with(16, socket.SOCK_RAW, 12)
        netfilter.send.assert_called_once()
        assert netfilter.send.call_args.args[0].hex() == BATCH
        assert got == code, (replies, got)
        assert ("rule not installed" in console) == bool(code), console


def check_kernel():
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as control:
        fcntl.ioctl(control, 0x8914, struct.pack("16sH14x", b"lo", 1))
    targets = [("127.0.0.2", 80), ("127.0.0.2", 53), ("127.0.0.3", 80)]
    listeners = [socket.create_server(target) for target in targets]

    def reach(target):
        try:
            socket.create_connection(target, 5).close()
            return "open"
        except ConnectionRefusedError:
            return "refused"

    code, console = run("127.0.0.2", 80, source.replace("b'reject", "b'nosuch"))
    assert code == 1 and "rule not installed" in console, (code, console)
    assert [reach(target) for target in targets] == ["open", "open", "open"]
    assert run("127.0.0.2", 80) == (0, "")
    assert [reach(target) for target in targets] == ["refused", "open", "open"]


{"encoding": check_encoding, "kernel": check_kernel}[mode]()
