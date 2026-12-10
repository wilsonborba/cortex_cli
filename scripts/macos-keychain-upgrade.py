#!/usr/bin/env python3
"""Synthetic credential survival between two signed CLI versions on macOS.

Uses an unlocked temporary default keychain and ordinary provider set/list/remove.
provider list calls the same OS credential read as a real provider turn. No
production key, account, API call or altered keychain access controls are used.
Headless permission prompts fail the bounded fixture; they are never bypassed.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import pty
import select
import shlex
import signal
import subprocess
import tempfile
import time
import uuid


def run(argv):
    return subprocess.check_output(argv, stderr=subprocess.STDOUT, timeout=30).decode()


def masked_set(binary, value):
    pid, fd = pty.fork()
    if pid == 0:
        os.execv(str(binary), [str(binary), "provider", "set", "openrouter"])
    output = b""
    sent = False
    ended = False
    try:
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            if select.select([fd], [], [], 0.1)[0]:
                try:
                    chunk = os.read(fd, 4096)
                except OSError:
                    chunk = b""
                if not chunk:
                    break
                output += chunk
                if b"(hidden)" in output and not sent:
                    # The ordinary entry switches raw mode immediately after its
                    # prompt. Give that transition time before entering data.
                    time.sleep(0.2)
                    os.write(fd, value.encode() + b"\r")
                    sent = True
            result, status = os.waitpid(pid, os.WNOHANG)
            if result:
                ended = True
                assert os.waitstatus_to_exitcode(status) == 0, "Credential set failed"
                break
        assert sent and b"API key saved" in output, "Masked credential set did not finish; possible OS prompt"
        assert value.encode() not in output, "Synthetic credential echoed to terminal"
    finally:
        os.close(fd)
        if not ended:
            try:
                os.kill(pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            os.waitpid(pid, 0)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--previous", type=Path, required=True)
    parser.add_argument("--current", type=Path, required=True)
    parser.add_argument("--report", type=Path, required=True)
    args = parser.parse_args()
    assert os.uname().sysname == "Darwin"
    previous, current = args.previous.resolve(), args.current.resolve()
    for binary in (previous, current):
        run(["codesign", "--verify", "--strict", str(binary)])
    requirements = [run(["codesign", "--display", "--requirements", "-", str(p)]).split("designated =>", 1)[1].strip() for p in (previous, current)]
    assert requirements[0] == requirements[1] and "cdhash" not in requirements[0].lower(), "Stable signing identity changed"
    search = shlex.split(run(["security", "list-keychains", "-d", "user"]))
    default = shlex.split(run(["security", "default-keychain", "-d", "user"]))[0]
    with tempfile.TemporaryDirectory(prefix="cortex-keychain-upgrade-") as directory:
        keychain = str(Path(directory) / "synthetic.keychain-db")
        password = uuid.uuid4().hex
        try:
            run(["security", "create-keychain", "-p", password, keychain])
            run(["security", "set-keychain-settings", "-lut", "180", keychain])
            run(["security", "unlock-keychain", "-p", password, keychain])
            run(["security", "list-keychains", "-d", "user", "-s", keychain])
            run(["security", "default-keychain", "-d", "user", "-s", keychain])
            assert "openrouter: not set" in run([str(previous), "provider", "list"])
            dummy = "synthetic-keychain-upgrade-" + uuid.uuid4().hex
            masked_set(previous, dummy)
            assert "openrouter: set" in run([str(previous), "provider", "list"])
            # This executes the signed NEW binary's actual get_password path.
            assert "openrouter: set" in run([str(current), "provider", "list"])
            run([str(current), "provider", "remove", "openrouter"])
            assert "openrouter: not set" in run([str(previous), "provider", "list"])
            args.report.write_text(json.dumps({"platform":os.uname().machine,"os_release":os.uname().release,"previous":run([str(previous),"--version"]).strip(),"current":run([str(current),"--version"]).strip(),"actual_signed_binaries":True,"previous_binary_sha256":hashlib.sha256(previous.read_bytes()).hexdigest(),"current_binary_sha256":hashlib.sha256(current.read_bytes()).hexdigest(),"same_designated_requirement_sha256":hashlib.sha256(requirements[0].encode()).hexdigest(),"temporary_keychain_only":True,"ordinary_masked_set_and_credential_read_after_upgrade":True,"new_binary_removal_seen_by_previous":True,"credential_echoed":False,"production_credentials":False,"network_model_calls":0,"headless_prompt_bypass":False},indent=2))
        finally:
            run(["security", "default-keychain", "-d", "user", "-s", default])
            run(["security", "list-keychains", "-d", "user", "-s", *search])
            subprocess.run(["security", "delete-keychain", keychain], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=10)


if __name__ == "__main__":
    main()
