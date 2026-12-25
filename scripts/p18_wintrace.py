"""Windows x64 counters for isolated P18 LMDB and batch editor runs."""
import ctypes as c
import os
from struct import unpack_from
import time

from bench_p8 import check

kernel = c.WinDLL("kernel32", use_last_error=True)
nt = c.WinDLL("ntdll")
kernel.CreateFileW.restype = c.c_void_p
spi = c.create_string_buffer(16 << 20)


def processes(pids):
    # SystemProcessInformation on Windows x64. Keep only our measured PIDs.
    check(c.sizeof(c.c_void_p) == 8, "64-bit Windows required")
    size = c.c_ulong()
    status = nt.NtQuerySystemInformation(5, spi, len(spi), c.byref(size))
    check(status == 0, ("process counters", status, size.value))
    pos = 0
    result = {}
    while pos < size.value:
        step = unpack_from("<I", spi, pos)[0]
        pid = unpack_from("<Q", spi, pos + 80)[0]
        if pid in pids:
            hard = unpack_from("<I", spi, pos + 16)[0]
            faults = unpack_from("<I", spi, pos + 128)[0]
            user, system = unpack_from("<QQ", spi, pos + 40)
            rd, wr, _, rb, wb = unpack_from("<5Q", spi, pos + 208)
            result[pid] = dict(hard=hard, faults=faults, cpu_us=(user + system)//10,
                               reads=rd, writes=wr, read_bytes=rb, write_bytes=wb)
        if not step:
            break
        pos += step
    return result


class Trace:
    def __init__(self, drive):
        self.volume = c.c_void_p(kernel.CreateFileW("\\\\.\\" + drive, 0, 7, None, 3, 0, None))
        check(self.volume.value != c.c_void_p(-1).value, ("performance handle", c.get_last_error()))
        self.disk = c.create_string_buffer(88)
        self.sample(os.getpid())

    def close(self):
        kernel.CloseHandle(self.volume)

    def sample(self, pid, daemon=None):
        rows = processes((pid, daemon))
        if pid not in rows:
            return None
        out = rows[pid]
        if daemon is not None:
            out.update({"daemon_" + k: v for k, v in rows[daemon].items()})
        size = c.c_ulong()
        # IOCTL_DISK_PERFORMANCE, Windows SDK DISK_PERFORMANCE layout.
        ok = kernel.DeviceIoControl(self.volume, 0x70020, None, 0, self.disk, len(self.disk),
                                    c.byref(size), None)
        check(ok and size.value >= 48, ("disk counters", c.get_last_error()))
        rb, wb, rt, wt, _, reads, writes = unpack_from("<5QII", self.disk)
        out.update(disk_read_bytes=rb, disk_write_bytes=wb, disk_read_us=rt//10,
                   disk_write_us=wt//10, disk_reads=reads, disk_writes=writes,
                   timestamp_us=time.perf_counter_ns()//1000)
        return out


def delta(start, end):
    return {k: end[k] - v for k, v in start.items()}
