#!/usr/bin/env python3
"""Drive tux in a plain PTY (outside tmux) for attach, resize and detach checks."""
import fcntl
import os
import pty
import select
import signal
import struct
import subprocess
import sys
import termios
import time

if len(sys.argv) != 5:
    print("usage: pty_plain_attach.py <tux-bin> <config> <socket> <session>", file=sys.stderr)
    sys.exit(2)

bin_path, cfg_path, socket, session = sys.argv[1:5]
child = None
master = None


def fail(message):
    global child
    print(message, file=sys.stderr)
    if child is not None:
        try:
            os.kill(child, signal.SIGKILL)
        except OSError:
            pass
        try:
            os.waitpid(child, 0)
        except OSError:
            pass
    sys.exit(1)


def set_size(rows, cols):
    fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))


child, master = pty.fork()
if child == 0:
    try:
        fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
    except OSError:
        pass
    env = os.environ.copy()
    env["TERM"] = "xterm-256color"
    env["LANG"] = "C.UTF-8"
    env.pop("TMUX", None)
    os.execvpe(bin_path, [bin_path, "-c", cfg_path], env)

set_size(30, 100)
buf = bytearray()


def drain(seconds=0.15):
    end = time.time() + seconds
    while True:
        remain = end - time.time()
        if remain <= 0:
            return
        r, _, _ = select.select([master], [], [], remain)
        if not r:
            return
        try:
            data = os.read(master, 65536)
        except OSError:
            return
        if not data:
            return
        buf.extend(data)


def clear():
    buf.clear()
    drain(0.2)
    buf.clear()


def read_until(needle, timeout=8.0):
    deadline = time.time() + timeout
    target = needle.encode()
    while True:
        if target in bytes(buf):
            return
        remain = deadline - time.time()
        if remain <= 0:
            tail = bytes(buf).decode("utf-8", "replace")[-4000:]
            fail(f"timed out waiting for {needle!r}\n--- tail ---\n{tail}")
        r, _, _ = select.select([master], [], [], min(0.2, remain))
        if not r:
            continue
        try:
            data = os.read(master, 65536)
        except OSError as exc:
            fail(f"read error waiting for {needle!r}: {exc}")
        if not data:
            fail(f"EOF waiting for {needle!r}")
        buf.extend(data)


def send(text):
    os.write(master, text.encode() if isinstance(text, str) else text)


def window_width():
    out = subprocess.check_output(
        [
            "tmux",
            "-L",
            socket,
            "list-windows",
            "-t",
            f"={session}",
            "-F",
            "#{window_active}|#{window_width}|#{window_name}",
        ],
        stderr=subprocess.DEVNULL,
    )
    lines = out.decode().strip().splitlines()
    for line in lines:
        parts = line.split("|")
        if len(parts) >= 3 and parts[0] == "1":
            return parts[1]
    raise RuntimeError(f"no active window in {lines!r}")


def wait_width(expected, timeout=8.0):
    deadline = time.time() + timeout
    last = ""
    while time.time() < deadline:
        try:
            last = window_width()
            if last == str(expected):
                return
        except Exception as exc:
            last = f"error: {exc}"
        time.sleep(0.05)
    windows = ""
    opts = ""
    try:
        windows = subprocess.check_output(
            [
                "tmux",
                "-L",
                socket,
                "list-windows",
                "-t",
                f"={session}",
                "-F",
                "#{window_active}|#{window_width}x#{window_height}|#{window_name}",
            ],
            stderr=subprocess.STDOUT,
        ).decode().strip()
    except Exception as exc:
        windows = f"error: {exc}"
    try:
        target = subprocess.check_output(
            ["tmux", "-L", socket, "display-message", "-p", "-t", f"={session}", "#{window_id}"],
            stderr=subprocess.STDOUT,
        ).decode().strip()
        opts = subprocess.check_output(
            ["tmux", "-L", socket, "show-options", "-w", "-t", target],
            stderr=subprocess.STDOUT,
        ).decode().strip()
    except Exception as exc:
        opts = f"error: {exc}"
    fail(
        f"timed out waiting for attached window width {expected}, last={last}\n"
        f"windows:\n{windows}\noptions:\n{opts}"
    )


try:
    read_until("tux.json", 10)
    read_until("alpha", 5)

    clear()
    send("\r")
    read_until("back to tux", 10)
    read_until("alpha-ready", 5)
    wait_width(100)

    set_size(20, 60)
    wait_width(60)
    set_size(30, 100)
    wait_width(100)

    clear()
    send("\x11")  # C-q detach
    read_until("tux.json", 10)

    clear()
    send("q")
    deadline = time.time() + 5
    status = None
    final = bytearray()
    while time.time() < deadline:
        pid, st = os.waitpid(child, os.WNOHANG)
        if pid == child:
            status = st
            break
        r, _, _ = select.select([master], [], [], 0.05)
        if r:
            try:
                data = os.read(master, 65536)
                if data:
                    final.extend(data)
            except OSError:
                pass
    # Drain any remaining teardown bytes after exit.
    drain(0.02)
    final.extend(buf)
    if status is None:
        fail("tux did not exit after q")
    if not os.WIFEXITED(status) or os.WEXITSTATUS(status) != 0:
        fail(f"tux exited abnormally: status={status}")
    if b"\x1b[?1049l" not in final:
        fail(f"teardown did not leave alternate screen: {bytes(final)!r}")
    if b"\x1b[?25h" not in final:
        fail(f"teardown did not show cursor: {bytes(final)!r}")
    if b"\x1b[?100" not in final:
        fail(f"teardown did not disable mouse capture: {bytes(final)!r}")
    child = None
    print("PTY_OK")
except SystemExit:
    raise
except Exception as exc:
    fail(f"unexpected error: {exc}")
