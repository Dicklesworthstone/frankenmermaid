#!/usr/bin/env python3
"""Exercise the native interactive editor through a real Unix pseudoterminal."""

import argparse
import fcntl
import os
from pathlib import Path
import pty
import select
import struct
import subprocess
import tempfile
import termios
import time


FRAME_END = b"\x1b[?25h"


def child_terminal():
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)


class TerminalSession:
    def __init__(self, binary, path, config=None):
        self.path = path
        self.master, self.slave = pty.openpty()
        self.original_mode = termios.tcgetattr(self.slave)
        fcntl.ioctl(
            self.slave, termios.TIOCSWINSZ, struct.pack("HHHH", 32, 120, 0, 0)
        )
        args = [str(binary)]
        if config is not None:
            args.extend(["--config", str(config)])
        args.extend(["interactive", str(path)])
        self.process = subprocess.Popen(
            args,
            stdin=self.slave,
            stdout=self.slave,
            stderr=self.slave,
            preexec_fn=child_terminal,
            env={**os.environ, "TERM": "xterm-256color"},
        )
        self.output = bytearray()

    def __enter__(self):
        try:
            self.wait_for(lambda: FRAME_END in self.output)
            assert b"\x1b[?2004h" in self.output, "bracketed paste was not enabled"
        except BaseException:
            self.close(False)
            raise
        return self

    def __exit__(self, error_type, _error, _traceback):
        self.close(error_type is None)

    def read_available(self, timeout=0.02):
        if select.select([self.master], [], [], timeout)[0]:
            try:
                self.output.extend(os.read(self.master, 65536))
            except OSError:
                pass

    def wait_for(self, condition, timeout=15):
        deadline = time.monotonic() + timeout
        while not condition():
            self.read_available()
            if self.process.poll() is not None:
                raise AssertionError(
                    f"editor exited {self.process.returncode}: {self.output[-2000:]!r}"
                )
            if time.monotonic() > deadline:
                raise AssertionError(f"editor did not finish drawing: {self.output[-2000:]!r}")

    def send(self, keys, frames=1):
        before = len(self.output)
        count = self.output.count(FRAME_END)
        written = os.write(self.master, keys)
        assert written == len(keys), "test input was only partly delivered"
        self.wait_for(lambda: self.output.count(FRAME_END) >= count + frames)
        return bytes(self.output[before:])

    def paste(self, text):
        return self.send(b"\x1b[200~" + text.encode("utf-8") + b"\x1b[201~")

    def save(self, expected):
        self.send(b"\x13")
        actual = self.path.read_text()
        assert actual == expected, f"saved source differs\nexpected {expected!r}\nactual   {actual!r}"

    def close(self, expect_success):
        try:
            if self.process.poll() is None:
                os.write(self.master, b"\x11")
                deadline = time.monotonic() + 5
                while self.process.poll() is None and time.monotonic() < deadline:
                    self.read_available()
            if self.process.poll() is None:
                self.process.kill()
                self.process.wait()
            self.read_available(0)
            if expect_success:
                assert self.process.returncode == 0, self.output[-2000:]
                assert b"\x1b[?2004l" in self.output, "bracketed paste was not restored"
                assert b"\x1b[?1049l" in self.output, "alternate screen was not restored"
                flags = termios.ICANON | termios.ECHO
                assert termios.tcgetattr(self.slave)[3] & flags == self.original_mode[3] & flags
        finally:
            os.close(self.master)
            os.close(self.slave)


def check_paste_and_unicode(binary, root):
    path = root / "pasted.mmd"
    path.write_text("")
    pasted = "flowchart LR\r\n\tA[开始👩‍💻] --> B[e\u0301]\r\n"
    source = pasted.replace("\r\n", "\n")
    with TerminalSession(binary, path) as terminal:
        frame = terminal.paste(pasted)
        assert frame.count(FRAME_END) == 1, "one paste produced multiple edit frames"
        assert b"nodes=2 edges=1" in frame, "the pasted graph never reached the preview"
        terminal.save(source)

        frame = terminal.send(b"\x1a")
        assert b"nodes=0 edges=0" in frame, "undo did not refresh the preview"
        terminal.save("")
        frame = terminal.send(b"\x19")
        assert b"nodes=2 edges=1" in frame, "redo did not refresh the preview"
        terminal.save(source)

        terminal.send(b"\x1b[A")
        frame = terminal.send(b"\x1b[C")
        assert frame.endswith(b"\x1b[4;5H" + FRAME_END), "tab cursor should advance four cells"
        frame = terminal.send(b"\x1b[C" * 5, frames=5)
        assert frame.endswith(b"\x1b[4;13H" + FRAME_END), "CJK and joined emoji cursor drifted"

        terminal.send(b"\x7f")
        terminal.save(source.replace("👩‍💻", ""))
        terminal.send(b"\x1a")
        terminal.save(source)
        terminal.send(b"\x1b[D")
        terminal.send(b"\x1b[3~")
        terminal.save(source.replace("👩‍💻", ""))
        terminal.send(b"\x1a")
        terminal.save(source)

        terminal.send(b"\x1b[B")
        literal_controls = "%% literal \x13\x11\x1b]9;inert-paste\a\n"
        frame = terminal.paste(literal_controls)
        assert terminal.process.poll() is None, "pasted Ctrl-Q was executed"
        assert b"\x1b]9;inert-paste" not in frame, "pasted terminal escape was executed"
        terminal.save(source + literal_controls)
        terminal.send(b"\x1a")
        terminal.save(source)
    print("PASS multiline paste, live preview, undo/redo, Unicode deletion and inert controls")


def check_typing_history(binary, root):
    path = root / "typed.mmd"
    original = "flowchart LR\n"
    path.write_text(original)
    with TerminalSession(binary, path) as terminal:
        terminal.send(b"\x1b[B")
        typed = b"Alpha-->Beta"
        terminal.send(typed, frames=len(typed))
        terminal.save(original + typed.decode())
        terminal.send(b"\x1a")
        terminal.save(original)
        terminal.send(b"\x19")
        terminal.save(original + typed.decode())

        terminal.send(b"\x1a")
        terminal.paste("Gamma-->Delta")
        terminal.send(b"\x19")
        terminal.save(original + "Gamma-->Delta")
    print("PASS grouped typing and redo invalidation after a new edit")


def check_paste_limit(binary, root):
    path = root / "bounded.mmd"
    original = "flowchart LR\n"
    path.write_text(original)
    config = root / "limit.toml"
    config.write_text("[core]\nmax_input_bytes = 64\n")
    with TerminalSession(binary, path, config) as terminal:
        frame = terminal.paste("%% " + "x" * 100 + "\n")
        assert b"Paste exceeds core.max_input_bytes=64" in frame
        terminal.save(original)
        terminal.paste("%% accepted\n")
        terminal.save("%% accepted\n" + original)
        terminal.send(b"\x1a")
        terminal.save(original)
    print("PASS atomic paste rejection at the configured input limit and recovery")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, type=Path)
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="frankenmermaid-interactive-") as directory:
        root = Path(directory)
        check_paste_and_unicode(binary, root)
        check_typing_history(binary, root)
        check_paste_limit(binary, root)


if __name__ == "__main__":
    main()
