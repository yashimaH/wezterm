"""Win32 counters and a non-interactive window station desktop."""

import ctypes as c
import subprocess
import uuid
from contextlib import contextmanager
from ctypes.wintypes import BOOL, DWORD, HANDLE, LPCWSTR

user = c.WinDLL("user32", use_last_error=True)
kernel = c.WinDLL("kernel32", use_last_error=True)
psapi = c.WinDLL("psapi", use_last_error=True)


class Memory(c.Structure):
    # PROCESS_MEMORY_COUNTERS_EX
    _fields_ = [
        ("cb", DWORD), ("PageFaultCount", DWORD),
        ("PeakWorkingSetSize", c.c_size_t), ("WorkingSetSize", c.c_size_t),
        ("QuotaPeakPagedPoolUsage", c.c_size_t), ("QuotaPagedPoolUsage", c.c_size_t),
        ("QuotaPeakNonPagedPoolUsage", c.c_size_t), ("QuotaNonPagedPoolUsage", c.c_size_t),
        ("PagefileUsage", c.c_size_t), ("PeakPagefileUsage", c.c_size_t),
        ("PrivateUsage", c.c_size_t),
    ]


user.CreateDesktopW.argtypes = [LPCWSTR, LPCWSTR, c.c_void_p, DWORD, DWORD, c.c_void_p]
user.CreateDesktopW.restype = HANDLE
user.CloseDesktop.argtypes = [HANDLE]
kernel.OpenProcess.argtypes = [DWORD, BOOL, DWORD]
kernel.OpenProcess.restype = HANDLE
kernel.CloseHandle.argtypes = [HANDLE]
kernel.GetProcessTimes.argtypes = [HANDLE] + [c.POINTER(c.c_uint64)] * 4
psapi.GetProcessMemoryInfo.argtypes = [HANDLE, c.POINTER(Memory), DWORD]


@contextmanager
def desktop():
    info = subprocess.STARTUPINFO()
    info.lpDesktop = "WezPerf-" + uuid.uuid4().hex
    handle = user.CreateDesktopW(info.lpDesktop, None, None, 0, 0x1FF, None)
    if not handle:
        raise c.WinError(c.get_last_error())
    try:
        # SW_HIDE would suppress painting, even on an isolated desktop.
        yield info
    finally:
        user.CloseDesktop(handle)


@contextmanager
def counters(pid):
    handle = kernel.OpenProcess(0x410, False, pid)  # QUERY_INFORMATION | VM_READ
    if not handle:
        raise c.WinError(c.get_last_error())

    def read():
        times = [c.c_uint64() for _ in range(4)]
        if not kernel.GetProcessTimes(handle, *[c.byref(t) for t in times]):
            raise c.WinError(c.get_last_error())
        mem = Memory()
        mem.cb = c.sizeof(mem)
        if not psapi.GetProcessMemoryInfo(handle, c.byref(mem), mem.cb):
            raise c.WinError(c.get_last_error())
        return {
            "cpu_s": (times[2].value + times[3].value) / 1e7,
            "private": mem.PrivateUsage / 2**20,
            "rss": mem.WorkingSetSize / 2**20,
            "peak_private": mem.PeakPagefileUsage / 2**20,
            "peak_rss": mem.PeakWorkingSetSize / 2**20,
        }

    try:
        yield read
    finally:
        kernel.CloseHandle(handle)
