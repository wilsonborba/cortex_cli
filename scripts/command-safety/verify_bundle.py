"""Verify the immutable paired-worker source and common caller contract.

No installation, network or model execution. API CI additionally compares this
snapshot to its pinned public CLI source commit using --source-dir.
"""
import argparse
import hashlib
import json
from pathlib import Path


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--source-dir", type=Path)
    args = parser.parse_args()
    root = Path(__file__).resolve().parents[2]
    manifest = json.loads((root / "scripts/command-safety/bundle-source.json").read_text())
    for name, expected in manifest["sha256"].items():
        data = (root / name).read_bytes()
        if hashlib.sha256(data).hexdigest() != expected:
            raise SystemExit("Paired-worker source integrity mismatch: " + name)
        if args.source_dir and data != (args.source_dir / name).read_bytes():
            raise SystemExit("Paired-worker differs from pinned CLI source: " + name)
    print(json.dumps({"verified": True, "files": len(manifest["sha256"]),
                      "pinned_cli_source_compared": args.source_dir is not None}))


if __name__ == "__main__":
    main()
