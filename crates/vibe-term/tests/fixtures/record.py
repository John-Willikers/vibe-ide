#!/usr/bin/env python3
"""Record a raw PTY transcript of a TUI program's startup for replay tests.

Usage: record.py OUT_FILE [SECONDS] [-- CMD ...]
Default command: claude --dangerously-skip-permissions (in a temp git repo).
With the default command a short key script is played: accept the folder
trust dialog (Down, Enter) at ~3 s, then type "/help" + Enter at ~7 s.

The child runs at 120x40 with TERM=xterm-256color. Terminal queries are
answered the way vibed's headless terminal answers them (DSR/CPR, DA1,
OSC 10/11 colors, CSI 14t/18t) so the program does not stall. Kitty keyboard
queries (CSI ? u) are NOT answered, matching vibed. Everything the child
writes is stored verbatim in OUT_FILE.
"""
import os
import pty
import re
import select
import signal
import struct
import subprocess
import sys
import tempfile
import time
import fcntl
import termios

COLS, ROWS = 120, 40

REPLIES = [
    (re.compile(rb"\x1b\[6n"), lambda m: b"\x1b[1;1R"),
    (re.compile(rb"\x1b\[0?c"), lambda m: b"\x1b[?6c"),
    (re.compile(rb"\x1b\]10;\?(?:\x07|\x1b\\)"), lambda m: b"\x1b]10;rgb:d4d4/d4d4/d4d4\x1b\\"),
    (re.compile(rb"\x1b\]11;\?(?:\x07|\x1b\\)"), lambda m: b"\x1b]11;rgb:1e1e/1e1e/1e1e\x1b\\"),
    (re.compile(rb"\x1b\[14t"), lambda m: b"\x1b[4;%d;%dt" % (ROWS * 18, COLS * 9)),
    (re.compile(rb"\x1b\[18t"), lambda m: b"\x1b[8;%d;%dt" % (ROWS, COLS)),
]


def main():
    args = sys.argv[1:]
    if not args:
        print(__doc__)
        sys.exit(2)
    out_path = os.path.abspath(args[0])
    seconds = float(args[1]) if len(args) > 1 and args[1] != "--" else 11.0
    cmd = args[args.index("--") + 1:] if "--" in args else ["claude", "--dangerously-skip-permissions"]

    workdir = tempfile.mkdtemp(prefix="vibe-rec-")
    subprocess.run(["git", "init", "-q", workdir], check=True)

    pid, fd = pty.fork()
    if pid == 0:
        os.chdir(workdir)
        os.environ["TERM"] = "xterm-256color"
        os.environ["COLUMNS"], os.environ["LINES"] = str(COLS), str(ROWS)
        os.execvp(cmd[0], cmd)

    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLS, 0, 0))
    os.kill(pid, signal.SIGWINCH)

    # (seconds after start, bytes to send); only for the default command.
    script = [] if "--" in args else [
        (3.0, b"\x1b[B"), (3.5, b"\r"), (7.0, b"/help"), (7.5, b"\r"),
    ]
    start = time.monotonic()

    data = bytearray()
    pending = b""  # tail kept to match queries split across reads
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        while script and time.monotonic() - start >= script[0][0]:
            os.write(fd, script.pop(0)[1])
        r, _, _ = select.select([fd], [], [], 0.05)
        if not r:
            continue
        try:
            chunk = os.read(fd, 65536)
        except OSError:
            break
        if not chunk:
            break
        data += chunk
        scan = pending + chunk
        for pat, reply in REPLIES:
            for m in pat.finditer(scan):
                if m.end() > len(pending):  # not already answered
                    os.write(fd, reply(m))
        pending = scan[-16:]

    try:
        os.kill(pid, signal.SIGKILL)
        os.waitpid(pid, 0)
    except OSError:
        pass
    subprocess.run(["rm", "-rf", workdir])
    with open(out_path, "wb") as f:
        f.write(data)
    print(f"wrote {len(data)} bytes to {out_path}")


if __name__ == "__main__":
    main()
