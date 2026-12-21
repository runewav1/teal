"""Run over SSH as supervisor, and inside the isolated PTY as its foreground app."""

import os
import select
import signal
import subprocess
import sys
import tempfile
import tty
from pathlib import Path


def peer():
    tty.setraw(0)
    payload = (b"x" * 62 + b"\r\n") * 16384
    sequence = 0
    while True:
        # The viewer observes this title only after parsing all preceding output.
        sys.stdout.buffer.write(f"\033]0;ack-{sequence}\007".encode())
        sys.stdout.buffer.flush()
        command = sys.stdin.buffer.read(1)
        if command == b"u":
            if sys.stdin.buffer.read(len(payload)) != payload:
                raise ValueError("upload mismatch")
        elif command == b"d":
            sys.stdout.buffer.write(payload)
        elif command != b"p":
            return
        sequence += 1


def supervise(root):
    # Keep sockets, session names, identity and config away from the user's service.
    script = root / "peer.py"
    script.write_bytes(source)
    config = root / "config"
    config.write_text(f"command = direct:python3 {script} peer\n")
    os.environ.update(TEAL_RUNTIME_DIR=str(root), XDG_CONFIG_HOME=str(root),
                      TEAL_CONFIG=str(config))
    token = sys.stdin.buffer.readline()
    with subprocess.Popen(["teal", "+service", "--run-child"],
                          stdin=subprocess.DEVNULL, stdout=subprocess.PIPE) as service:
        try:
            signal.alarm(30)
            if service.stdout.readline() != b"ready\n":
                raise RuntimeError("service startup failed")
            subprocess.run(["teal", "+service", "__bootstrap"], input=token,
                           check=True, timeout=20)
            signal.alarm(0)
            # EOF on disconnect; cap the lifetime even on a broken SSH link.
            select.select([sys.stdin], [], [], 300)
        finally:
            service.terminate()


def startup_timeout(signum, frame):
    raise TimeoutError("service startup timed out")


if __name__ == "__main__":
    if sys.argv[1:] == ["peer"]:
        peer()
    else:
        signal.signal(signal.SIGALRM, startup_timeout)
        with tempfile.TemporaryDirectory(prefix="teal-bench-", dir="/tmp") as directory:
            supervise(Path(directory))
