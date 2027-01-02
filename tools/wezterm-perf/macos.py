"""libproc counters and a session that stays awake while the GUI is measured."""

import ctypes as c
import os
import subprocess
import uuid
from contextlib import contextmanager
from types import SimpleNamespace

libc = c.CDLL("/usr/lib/libSystem.B.dylib", use_errno=True)
RUSAGE_INFO_V4 = 4


class Usage(c.Structure):
    # struct rusage_info_v4 in <sys/resource.h>
    _fields_ = [("ri_uuid", c.c_uint8 * 16)] + [(name, c.c_uint64) for name in (
        "ri_user_time ri_system_time ri_pkg_idle_wkups ri_interrupt_wkups ri_pageins "
        "ri_wired_size ri_resident_size ri_phys_footprint ri_proc_start_abstime "
        "ri_proc_exit_abstime ri_child_user_time ri_child_system_time "
        "ri_child_pkg_idle_wkups ri_child_interrupt_wkups ri_child_pageins "
        "ri_child_elapsed_abstime ri_diskio_bytesread ri_diskio_byteswritten "
        "ri_cpu_time_qos_default ri_cpu_time_qos_maintenance ri_cpu_time_qos_background "
        "ri_cpu_time_qos_utility ri_cpu_time_qos_legacy ri_cpu_time_qos_user_initiated "
        "ri_cpu_time_qos_user_interactive ri_billed_system_time ri_serviced_system_time "
        "ri_logical_writes ri_lifetime_max_phys_footprint ri_instructions ri_cycles "
        "ri_billed_energy ri_serviced_energy ri_interval_max_phys_footprint "
        "ri_runnable_time"
    ).split()]


class Timebase(c.Structure):
    _fields_ = [("numer", c.c_uint32), ("denom", c.c_uint32)]


libc.proc_pid_rusage.argtypes = [c.c_int, c.c_int, c.POINTER(Usage)]
libc.proc_pid_rusage.restype = c.c_int
libc.mach_timebase_info.argtypes = [c.POINTER(Timebase)]


@contextmanager
def desktop():
    # macOS has no counterpart of a Windows desktop, so the windows are visible.
    # Painting stops when the display sleeps, which would look like a result.
    awake = subprocess.Popen(["/usr/bin/caffeinate", "-di", "-w", str(os.getpid())])
    try:
        yield SimpleNamespace(lpDesktop="WezPerf-" + uuid.uuid4().hex)
    finally:
        awake.terminate()
        awake.wait()


@contextmanager
def counters(pid):
    # CPU times are in Mach time units. These are not nanoseconds on Apple silicon.
    base = Timebase()
    if libc.mach_timebase_info(c.byref(base)):
        raise OSError("mach_timebase_info failed")
    tick = base.numer / base.denom / 1e9

    def read():
        usage = Usage()
        if libc.proc_pid_rusage(pid, RUSAGE_INFO_V4, c.byref(usage)):
            code = c.get_errno()
            raise OSError(code, f"proc_pid_rusage: {os.strerror(code)}")
        # There is no peak of the resident size, so peak_rss is left out.
        return {
            "cpu_s": (usage.ri_user_time + usage.ri_system_time) * tick,
            "private": usage.ri_phys_footprint / 2**20,
            "rss": usage.ri_resident_size / 2**20,
            "peak_private": usage.ri_lifetime_max_phys_footprint / 2**20,
        }

    yield read
