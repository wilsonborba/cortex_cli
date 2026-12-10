#!/usr/bin/env python3
"""Small hosted-Mac availability proof, explicitly NOT model inference."""
import argparse
import json
import platform
import subprocess
import sys
import urllib.request
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

from resources import available_memory_mib, runtime_compatibility
from worker import MANIFEST


def compatible_wheel(package, version):
    # pip ships packaging; this checks real supported tags without installing a
    # runtime, downloading model weights, or confusing metadata with inference.
    from pip._vendor.packaging.tags import sys_tags
    from pip._vendor.packaging.utils import parse_wheel_filename

    with urllib.request.urlopen(
        f"https://pypi.org/pypi/{package}/{version}/json", timeout=20
    ) as response:
        metadata = json.load(response)
    supported = set(sys_tags())
    for item in metadata["urls"]:
        if item["packagetype"] != "bdist_wheel":
            continue
        try:
            tags = parse_wheel_filename(item["filename"])[3]
        except ValueError:
            continue
        if supported.intersection(tags):
            return {
                "package": package,
                "version": version,
                "filename": item["filename"],
                "sha256": item["digests"]["sha256"],
                "requires_python": metadata["info"]["requires_python"],
            }
    raise RuntimeError("No compatible pinned wheel")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--report", type=Path)
    args = parser.parse_args()
    supported, reason = runtime_compatibility()
    if platform.system() != "Darwin" or not supported:
        raise RuntimeError(reason)
    available = available_memory_mib()
    if available is None:
        raise RuntimeError("Darwin memory measurement unavailable")
    subprocess.run(
        [
            sys.executable,
            "-m",
            "unittest",
            "discover",
            "-s",
            str(Path(__file__).parent),
            "-p",
            "test_*.py",
        ],
        check=True,
    )
    pins = [("torch", MANIFEST["runtime"]["torch_cpu"])] + [
        tuple(item.split("==", 1)) for item in MANIFEST["runtime"]["requirements"]
    ]
    result = {
        "schema_version": 1,
        "proof": "hosted_mac_availability_only",
        "actual_paired_inference": False,
        "machine": platform.machine(),
        "macos": platform.mac_ver()[0],
        "python": platform.python_version(),
        "available_memory_mib": available,
        "supported_target": supported,
        "compatible_cpu_wheels": [compatible_wheel(*pin) for pin in pins],
        "model_downloaded": False,
    }
    if args.report:
        args.report.write_text(json.dumps(result, indent=2))
    print(json.dumps(result))


if __name__ == "__main__":
    main()
