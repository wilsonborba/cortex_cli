"""Read-only local eligibility; never equate installed RAM with free memory."""

import os
import platform
import re
import subprocess
import sys
import sysconfig
from pathlib import Path


def runtime_compatibility(
    system=None, machine=None, python=None, mac_version=None, libc=None
):
    if sys.implementation.name != "cpython" or sysconfig.get_config_var(
        "Py_GIL_DISABLED"
    ):
        return False, "requires_standard_cpython"
    system = system or platform.system()
    machine = (machine or platform.machine()).lower()
    python = python or tuple(sys.version_info[:2])
    if python not in [(3, 12), (3, 13)]:
        return False, "requires_cpython_3_12_or_3_13"
    if system == "Linux" and machine in ["x86_64", "amd64", "aarch64", "arm64"]:
        libc_name, libc_version = libc if libc is not None else platform.libc_ver()
        try:
            numbers = tuple(int(value) for value in libc_version.split(".")[:2])
        except ValueError:
            return False, "unknown_linux_libc"
        if libc_name != "glibc" or numbers < (2, 28):
            return False, "pinned_cpu_wheels_require_glibc_2_28"
        return True, "supported_linux_cpu_wheels"
    if system == "Darwin":
        if machine != "arm64":
            return False, "pinned_torch_has_no_intel_mac_wheel"
        version = mac_version if mac_version is not None else platform.mac_ver()[0]
        try:
            numbers = tuple(int(x) for x in version.split(".")[:2])
        except ValueError:
            return False, "unknown_macos_version"
        if numbers < (14, 0):
            return False, "pinned_onnxruntime_requires_macos_14"
        return True, "supported_apple_silicon_cpu_wheels"
    return False, "unsupported_target"


def darwin_available_from_snapshot(vm_stat, pressure, physical_bytes):
    """Estimate reclaimable RAM only at normal userspace pressure (mask1).

    vm_stat prints free pages excluding speculative pages. Add speculative once
    and inactive pages, matching the standard Darwin available-memory estimate.
    Purgeable is not added: it can overlap inactive. Compressed pages, wired
    pages and swap are never counted. Apple exposes dispatch pressure masks
    through this sysctl, rather than the kernel's internal pressure enum.
    """
    if pressure != 1:
        return 0
    match = re.search(r"page size of (\d+) bytes", vm_stat)
    if not match:
        raise ValueError("Unknown Darwin page size")
    page_size = int(match.group(1))
    if not 4096 <= page_size <= 65536:
        raise ValueError("Invalid Darwin page size")
    pages = {}
    for line in vm_stat.splitlines():
        field = re.fullmatch(r"(Pages [^:]+):\s+(\d+)\.\s*", line)
        if field:
            pages[field.group(1)] = int(field.group(2))
    available = (
        sum(pages[key] for key in ["Pages free", "Pages inactive", "Pages speculative"])
        * page_size
    )
    if physical_bytes <= 0 or not 0 <= available <= physical_bytes:
        raise ValueError("Invalid Darwin memory counters")
    return available // 1024**2


def _darwin_available_mib():
    def read(*args):
        return subprocess.run(
            args, check=True, capture_output=True, text=True, timeout=3
        ).stdout.strip()

    pressure = int(
        read("/usr/sbin/sysctl", "-n", "kern.memorystatus_vm_pressure_level")
    )
    physical = int(read("/usr/sbin/sysctl", "-n", "hw.memsize"))
    snapshot = read("/usr/bin/vm_stat")
    return darwin_available_from_snapshot(snapshot, pressure, physical)


def _linux_available_mib():
    available = None
    for line in Path("/proc/meminfo").read_text().splitlines():
        if line.startswith("MemAvailable:"):
            available = int(line.split()[1]) // 1024
    if available is None:
        return None
    try:
        group = next(
            line.split("::", 1)[1]
            for line in Path("/proc/self/cgroup").read_text().splitlines()
            if line.startswith("0::")
        )
        root = Path("/sys/fs/cgroup")
        current = root / group.lstrip("/")
        while current == root or root in current.parents:
            try:
                maximum = (current / "memory.max").read_text().strip()
                if maximum != "max":
                    usage = int((current / "memory.current").read_text())
                    available = min(available, max(0, int(maximum) - usage) // 1024**2)
            except (OSError, ValueError):
                pass
            if current == root:
                break
            current = current.parent
    except (OSError, ValueError, StopIteration):
        pass
    return available


def available_memory_mib():
    try:
        if sys.platform.startswith("linux"):
            return _linux_available_mib()
        if sys.platform == "darwin":
            return _darwin_available_mib()
    except (OSError, ValueError, KeyError, subprocess.SubprocessError):
        return None
    return None


def cpu_dtype():
    try:
        flags = Path("/proc/cpuinfo").read_text().split()
        if "avx512_bf16" in flags or "amx_bf16" in flags:
            return "bfloat16"
    except OSError:
        pass
    return "float32"
