import contextlib
import io
import os
from pathlib import Path
import runpy
import sys
import tempfile
import time
from unittest.mock import Mock, patch

clock = runpy.run_path(sys.argv[1])
second = clock["SECOND"]
read_host = clock["read_host_ns"]
sync = clock["sync_once"]
tick = clock["tick"]

with tempfile.TemporaryDirectory() as directory:
    root = Path(directory)

    def file(name, value):
        path = root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(value)

    file("rtc/rtc0/name", "rtc_cmos 00:00")
    file("rtc/rtc0/since_epoch", "1")
    file("rtc/rtc1/name", "rtc-pl031 20000000.rtc")
    file("rtc/rtc1/since_epoch", "1700000000")
    assert read_host("hvf", root, root) == 1_700_000_000 * second
    file("rtc/rtc1/since_epoch", "1700000300")
    assert read_host("hvf", root, root) == 1_700_000_300 * second

    file("ptp/ptp0/clock_name", "network PHC")
    file("ptp/ptp2/clock_name", "KVM virtual PTP\n")
    file("dev/ptp2", "")

    def read_fd(clock_id):
        assert clock_id & 7 == 3
        fd = ~(clock_id >> 3)
        assert os.fstat(fd).st_ino == (root / "dev/ptp2").stat().st_ino
        return 1_700_000_000 * second + 123

    with patch.object(time, "clock_gettime_ns", side_effect=read_fd):
        assert read_host("kvm", root, root / "dev") == 1_700_000_000 * second + 123
    (root / "ptp/ptp2/clock_name").unlink()
    try:
        read_host("kvm", root, root / "dev")
    except OSError:
        pass
    else:
        raise AssertionError("an unrelated PHC or CMOS is not a KVM clock")

for backend in ("hvf", "kvm"):
    boot = 1_700_000_000 * second
    host = Mock(side_effect=[OSError("not ready"), OSError("not ready"), boot, boot + 300 * second, boot - 30 * second])
    set_guest = Mock(side_effect=[PermissionError("transient write failure"), None])

    def step(name):
        return sync(name, host, lambda: boot + second // 10, set_guest)

    with contextlib.redirect_stderr(io.StringIO()) as console:
        ready = None
        for expected in (False, False, True, False, True):
            ready = tick(backend, ready, step)
            assert ready == expected
    assert [args.args[0] for args in set_guest.call_args_list] == [boot + 300 * second, boot - 30 * second]
    assert console.getvalue().count("sync failed; retrying") == 2
    assert "corrected guest realtime by -30.100s" in console.getvalue()

set_guest = Mock()
assert sync("hvf", lambda _: second, lambda: 2 * second - 1, set_guest) is None
set_guest.assert_not_called()


class EndFixture(Exception):
    pass


main = clock["main"]
worker_tick = Mock(side_effect=[False, True])
with patch.dict(main.__globals__, {"tick": worker_tick}):
    with patch.object(os, "fork", return_value=0), patch.object(time, "sleep", side_effect=[None, EndFixture]):
        try:
            main("kvm")
        except EndFixture:
            pass
        else:
            raise AssertionError("worker stopped without another retry")
assert [call.args for call in worker_tick.call_args_list] == [("kvm", None), ("kvm", False)]
