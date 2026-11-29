#!/usr/bin/env python3
"""Exercise the real terminal and binary against an isolated Redis server.

Run after cargo build, or set RMYCLI_TEST_BINARY to test a distribution binary.
Requires Python 3, redis-server, redis-cli, and a Unix PTY.
No third-party Python dependencies or existing Redis instance are needed.
"""
import fcntl
import errno
import json
import os
from pathlib import Path
import pty
import re
import select
import signal
import shlex
import shutil
import socket as sockets
import struct
import subprocess
import tempfile
import termios
import time

ROOT = Path(__file__).resolve().parents[1]
BINARY = Path(os.environ.get(
    "RMYCLI_TEST_BINARY", ROOT / "target/debug/rmycli",
)).resolve()


class Frame:
    """Read the cursor moves, clears, and colors emitted by our renderer."""
    def __init__(self, data, height=35, start_row=7):
        end = data.rfind(b"\x1b[?25h")
        self.cells = {(start_row - 1, x): c for x, c in enumerate("previous shell output")}
        self.colors = {}
        self.x, self.y = 0, start_row
        self.scrolled = []
        color = ""
        text = data[:end + 6 if end >= 0 else len(data)].decode("utf-8", errors="replace")
        for part in re.split(r"(\x1b\[[0-?]*[ -/]*[@-~])", text):
            if part.startswith("\x1b["):
                if part.endswith("H"):
                    row, column = (int(n) for n in part[2:-1].split(";"))
                    self.y, self.x = row - 1, column - 1
                elif part.endswith("m"):
                    color = part[2:-1]
                elif part in ("\x1b[2J", "\x1b[J", "\x1b[0J"):
                    for cell in list(self.cells):
                        if part == "\x1b[2J" or cell >= (self.y, self.x):
                            self.cells.pop(cell, None)
                            self.colors.pop(cell, None)
            else:
                for char in part:
                    if char == "\r":
                        self.x = 0
                    elif char == "\n":
                        if self.y >= height - 1:
                            self.scrolled.append(self.row(0))
                            self.cells = {(y - 1, x): c for (y, x), c in self.cells.items() if y > 0}
                            self.colors = {(y - 1, x): c for (y, x), c in self.colors.items() if y > 0}
                        else:
                            self.y += 1
                    else:
                        self.cells[self.y, self.x] = char
                        self.colors[self.y, self.x] = color
                        self.x += 1

    def row(self, row):
        width = max((x + 1 for y, x in self.cells if y == row), default=0)
        return "".join(self.cells.get((row, x), " ") for x in range(width)).rstrip()

    def hint_is_inline(self, typed, hint, colors=("90", "38;5;8")):
        prompt = self.row(self.y).split("❯", 1)[0] + "❯ "
        return (self.row(self.y) == prompt + typed + hint
                and self.x == len(prompt + typed)
                and (not hint or self.colors.get((self.y, self.x)) in colors))


class Terminal:
    def __init__(self, socket, *options, env=None, start_row=7, startup_notice=None, endpoint=None, user="default", prompt_text=None, prompts=()):
        self.master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 35, 120, 0, 0))
        connection = ["-s", socket] if socket else []
        config = [] if "--config" in options else ["--no-config"]
        self.process = subprocess.Popen(
            [str(BINARY), *connection, *config, *options], stdin=slave, stdout=slave,
            stderr=slave, start_new_session=True,
            env={**{k: v for k, v in os.environ.items()
                                 if k not in ("NO_COLOR", "REDIS_URL", "REDISCLI_AUTH")},
                 "TERM": "xterm-256color",
                 **({"XDG_CONFIG_HOME": str(Path(socket).parent)} if socket else {}),
                 **(env or {})},
        )
        os.close(slave)
        self.data = b""
        self.screen_data = b""
        self.height = 35
        self.start_row = start_row
        for label, secret in prompts:
            self.expect(label)
            self.send(secret + b"\r")
        started = time.monotonic()
        prompt = prompt_text or f"{user}@{endpoint or socket} ❯"
        self.expect(prompt)
        if b"Loading server command metadata" in self.screen_data:
            assert time.monotonic() - started >= 0.2, "startup status flashed"
        self.expect_frame(lambda f: f.row(f.y) == prompt
                          and not f.row(f.y + 1), "quiet connected prompt")
        assert b"\x1b[?1049h" not in self.screen_data
        assert b"Connected" not in self.screen_data
        assert b"Tab: complete" not in self.screen_data
        frame = Frame(self.screen_data, self.height, self.start_row)
        if startup_notice:
            self.expect(startup_notice)
            assert b"COMMAND unavailable" not in self.screen_data
        else:
            assert frame.y == start_row + len(prompts), (frame.y, start_row, len(prompts))
        assert frame.row(start_row - 1) == "previous shell output"

    def read(self):
        chunk = os.read(self.master, 65536)
        if not chunk:
            raise OSError(errno.EIO, "PTY closed")
        queries = self.screen_data.count(b"\x1b[6n")
        self.data += chunk
        self.screen_data += chunk
        if self.screen_data.count(b"\x1b[6n") > queries:
            frame = Frame(self.screen_data, self.height, self.start_row)
            row = min(frame.y, self.height - 1)
            os.write(self.master, f"\x1b[{row + 1};{frame.x + 1}R".encode())

    def resize(self, height, width):
        self.data = b""
        self.height = height
        fcntl.ioctl(self.master, termios.TIOCSWINSZ, struct.pack("HHHH", height, width, 0, 0))
        os.kill(self.process.pid, signal.SIGWINCH)

    def send(self, data):
        self.data = b""
        os.write(self.master, data)

    def expect(self, text, timeout=5):
        deadline = time.monotonic() + timeout
        needle = text.encode()
        while needle not in re.sub(rb"\x1b\[[0-9;]*m", b"", self.data):
            remaining = deadline - time.monotonic()
            assert remaining > 0, f"Missing {text!r}: {self.data[-6000:]!r}"
            ready, _, _ = select.select([self.master], [], [], remaining)
            if ready:
                self.read()
        return self.data

    def expect_frame(self, predicate, description, timeout=5):
        deadline = time.monotonic() + timeout
        while True:
            frame = Frame(self.screen_data, self.height, self.start_row)
            if b"\x1b[?25h" in self.data and predicate(frame):
                return frame
            remaining = deadline - time.monotonic()
            assert remaining > 0, f"Missing {description}: {self.data[-6000:]!r}"
            ready, _, _ = select.select([self.master], [], [], remaining)
            if ready:
                self.read()

    def close(self):
        if self.process.poll() is None:
            os.write(self.master, b"\x04")
            deadline = time.monotonic() + 3
            # Drain redraws while exiting: macOS PTYs have small buffers.
            while self.process.poll() is None and time.monotonic() < deadline:
                if select.select([self.master], [], [], 0.05)[0]:
                    try:
                        self.read()
                    except OSError as error:
                        if error.errno != errno.EIO:
                            raise
                        break
            if self.process.poll() is None:
                try:
                    self.process.wait(timeout=1)
                except subprocess.TimeoutExpired:
                    self.process.kill()
                    self.process.wait()
        while select.select([self.master], [], [], 0)[0]:
            try:
                self.read()
            except OSError as error:
                if error.errno != errno.EIO:
                    raise
                break
        os.close(self.master)
        assert self.process.returncode == 0, (self.process.returncode, self.data[-2000:])


def auth_command(directory, action, prompts=(), success=True, confirmations=()):
    master, slave = pty.openpty()
    process = subprocess.Popen(
        [str(BINARY), "auth", action], stdin=slave, stdout=slave, stderr=slave,
        env={**{k: v for k, v in os.environ.items()
                if k not in ("REDIS_URL", "REDISCLI_AUTH")},
             "XDG_CONFIG_HOME": str(directory), "XDG_CONFIG_DIRS": str(directory)},
    )
    data = b""
    try:
        for label, secret in prompts:
            deadline = time.monotonic() + 5
            while label.encode() not in data:
                remaining = deadline - time.monotonic()
                assert remaining > 0, f"Missing {label!r}: {data!r}"
                if select.select([master], [], [], remaining)[0]:
                    data += os.read(master, 65536)
            # Hidden prompts must disable kernel echo before accepting input.
            assert not termios.tcgetattr(master)[3] & termios.ECHO
            os.write(master, secret + b"\r")
        for label, answer in confirmations:
            deadline = time.monotonic() + 5
            while label.encode() not in data:
                remaining = deadline - time.monotonic()
                assert remaining > 0, f"Missing {label!r}: {data!r}"
                if select.select([master], [], [], remaining)[0]:
                    data += os.read(master, 65536)
            os.write(master, answer + b"\r")
        process.wait(timeout=5)
        while select.select([master], [], [], 0)[0]:
            try:
                chunk = os.read(master, 65536)
                if not chunk:
                    break
                data += chunk
            except OSError as error:
                if error.errno != errno.EIO:
                    raise
                break
        assert (process.returncode == 0) == success, data
        for _, secret in prompts:
            if secret:
                assert secret not in data, "master passphrase was echoed"
        return data
    finally:
        if process.poll() is None:
            process.kill()
            process.wait()
        os.close(slave)
        os.close(master)


def encrypted_auth_smoke(directory, socket, settings, terminals):
    plaintext = Path(directory) / "rmycli-auth.toml"
    original = plaintext.read_bytes()
    encrypted = Path(directory) / "rmycli/auth.enc"
    auth_command(directory, "encrypt", [
        ("New master passphrase: ", b"wrong-confirmation"),
        ("Confirm master passphrase: ", b"different-confirmation"),
    ], success=False)
    assert not encrypted.exists()
    result = auth_command(directory, "encrypt", [
        ("New master passphrase: ", b"first-master-secret"),
        ("Confirm master passphrase: ", b"first-master-secret"),
    ], confirmations=[("[Y/n] ", b"n")])
    assert str(plaintext).encode() in result and b"unencrypted" in result
    assert plaintext.read_bytes() == original
    assert encrypted.stat().st_mode & 0o777 == 0o600
    assert encrypted.parent.stat().st_mode & 0o777 == 0o700
    assert b"qa-test-secret" not in encrypted.read_bytes()
    auth_command(directory, "encrypt", [("Master passphrase: ", b"wrong-master")], success=False)
    auth_command(directory, "passwd", [("Master passphrase: ", b"wrong-master")], success=False)

    # Detection works with encrypt-auth unset and the plaintext copy present.
    shell = Terminal(socket, "--config", str(settings), user="qa", prompts=[
        ("Master passphrase: ", b"first-master-secret"),
    ])
    terminals.append(shell)
    shell.send(b"\\auth lock\r")
    shell.expect("Credential store locked")
    shell.send(b"PING\r")
    shell.expect("PONG")
    shell.send(b"\\auth unlock\r")
    shell.expect("Master passphrase: ")
    shell.send(b"\x03")
    shell.expect("hidden input cancelled")
    shell.send(b"\\auth unlock\r")
    shell.expect("Master passphrase: ")
    shell.send(b"first-master-secret\r")
    shell.expect("Credential store unlocked")
    shell.send(b"\\auth passwd\r")
    shell.expect("New master passphrase: ")
    shell.send(b"second-master-secret\r")
    shell.expect("Confirm master passphrase: ")
    shell.send(b"second-master-secret\r")
    shell.expect("Master passphrase changed")
    assert b"first-master-secret" not in shell.screen_data
    assert b"second-master-secret" not in shell.screen_data
    restored = Terminal(socket, "--config", str(settings), user="qa", prompts=[
        ("Master passphrase: ", b"second-master-secret"),
    ])
    terminals.append(restored)
    restored.send(b"ACL WHOAMI\r")
    restored.expect_frame(lambda f: f.row(f.y - 1) == '"qa"', "encrypted auth reused")
    auth_command(directory, "passwd", [("Master passphrase: ", b"first-master-secret")], success=False)
    auth_command(directory, "passwd", [
        ("Master passphrase: ", b"second-master-secret"),
        ("New master passphrase: ", b"third-master-secret"),
        ("Confirm master passphrase: ", b"third-master-secret"),
    ])
    assert plaintext.read_bytes() == original

    # Encrypt from the start, prompting only after a successful manual AUTH.
    fresh = Path(directory) / "fresh"
    fresh.mkdir()
    fresh_settings = fresh / "rmycli.toml"
    fresh_settings.write_text('encrypt-auth = true\nsave-auth = "local"\n')
    new_shell = Terminal(socket, "--config", str(fresh_settings),
                         env={"XDG_CONFIG_HOME": str(fresh)},
                         startup_notice="Authentication required")
    terminals.append(new_shell)
    new_shell.send(b"AUTH qa wrong\r")
    new_shell.expect("invalid username-password")
    assert not (fresh / "rmycli/auth.enc").exists()
    new_shell.send(b"AUTH qa qa-test-secret\r")
    new_shell.expect("New master passphrase: ")
    new_shell.send(b"fresh-master-secret\r")
    new_shell.expect("Confirm master passphrase: ")
    new_shell.send(b"fresh-master-secret\r")
    new_shell.expect_frame(lambda f: f.row(f.y - 1) == "OK", "encrypted credentials saved after AUTH")
    assert (fresh / "rmycli/auth.enc").exists()
    assert not (fresh / "rmycli-auth.toml").exists()
    assert b"fresh-master-secret" not in new_shell.screen_data
    new_shell.send(b"PING\r")
    new_shell.expect("PONG")


def config_terminal_output(path, *args, no_color=None):
    """Run a local settings command with terminal stdout and capture its ANSI."""
    master, slave = pty.openpty()
    env = {k: v for k, v in os.environ.items()
           if k not in ("NO_COLOR", "REDISCLI_AUTH")}
    env.update(TERM="xterm-256color", REDIS_URL="invalid-url-not-used-by-config")
    if no_color is not None:
        env["NO_COLOR"] = no_color
    data = b""
    try:
        result = subprocess.run(
            [str(BINARY), "config", "--config", str(path), *args],
            stdin=subprocess.DEVNULL, stdout=slave, stderr=subprocess.PIPE,
            env=env, timeout=5,
        )
        assert result.returncode == 0, result.stderr
        # macOS may discard unread PTY output when the last slave closes.
        # The command has exited, so drain available output before closing it.
        while select.select([master], [], [], 0.1)[0]:
            chunk = os.read(master, 65536)
            if not chunk:
                break
            data += chunk
    finally:
        os.close(slave)
        os.close(master)
    return data


def password_prompt(socket, cancel=False):
    """Verify --askpass hides input and restores terminal echo on both paths."""
    master, slave = pty.openpty()
    original = termios.tcgetattr(slave)
    env = {k: v for k, v in os.environ.items() if k != "REDIS_URL"}
    env["REDISCLI_AUTH"] = "wrong-environment-password"
    process = subprocess.Popen(
        [str(BINARY), "--no-config", "-s", socket, "--askpass", "--user",
         "ask-test", "-a", "wrong-flag-password", "PING"],
        stdin=slave, stdout=slave, stderr=slave, env=env,
    )
    data = b""
    try:
        deadline = time.monotonic() + 5
        while b"Password:" not in data:
            assert time.monotonic() < deadline, "missing password prompt"
            if select.select([master], [], [], 0.1)[0]:
                data += os.read(master, 65536)
        while termios.tcgetattr(slave)[3] & termios.ECHO:
            assert time.monotonic() < deadline, "password echo was not disabled"
            time.sleep(0.01)
        os.write(master, b"\x03" if cancel else b"hidden-test-password\r")
        process.wait(timeout=5)
        while select.select([master], [], [], 0)[0]:
            data += os.read(master, 65536)
        assert b"hidden-test-password" not in data, data
        assert b"wrong-flag-password" not in data, data
        assert bool(termios.tcgetattr(slave)[3] & termios.ECHO) == bool(original[3] & termios.ECHO)
        assert process.returncode == (1 if cancel else 0), data
        assert (b"cancelled" if cancel else b"PONG") in data, data
    finally:
        if process.poll() is None:
            process.kill()
            process.wait()
        os.close(slave)
        os.close(master)


def tmux_history(socket, directory, redis):
    """Check Ctrl-R and safe-mode prefix actions with default tmux handling."""
    if not shutil.which("tmux"):
        print("Skipping tmux history check: tmux is not installed")
        return
    tmux = ["tmux", "-S", str(Path(directory) / "tmux.sock"), "-f", "/dev/null"]
    env = {k: v for k, v in os.environ.items()
           if k not in ("REDIS_URL", "REDISCLI_AUTH", "TMUX")}
    env["XDG_CONFIG_HOME"] = str(Path(directory) / "tmux-config")

    def run(*args):
        return subprocess.check_output([*tmux, *args], env=env, text=True)

    def expect(*texts):
        deadline = time.monotonic() + 5
        while True:
            pane = run("capture-pane", "-p", "-t", "history:0.0")
            if all(text in pane for text in texts):
                return
            assert time.monotonic() < deadline, f"Missing {texts!r} in tmux: {pane!r}"
            time.sleep(0.02)

    def keys(*names):
        run("send-keys", "-t", "history:0.0", *names)

    def text(value):
        run("send-keys", "-t", "history:0.0", "-l", value)

    try:
        run("new-session", "-d", "-s", "history", "-x", "120", "-y", "35",
            shlex.join([str(BINARY), "--no-config", "-s", socket]))
        expect(f"default@{socket} ❯")
        for suffix in ("user", "upper"):
            text(f"INCR tmux-history:{suffix}")
            keys("Enter")
            expect("(integer) 1")
        keys("C-r")
        text("husr")
        expect("history> husr", "1 matches", "INCR tmux-history:user")
        keys("Home")
        text("'")
        expect("history> 'husr", "0 matches")
        keys("Home", "Delete")
        expect("history> husr", "1 matches")
        keys("Enter")
        expect(f"default@{socket} ❯ INCR tmux-history:user")
        assert redis("GET", "tmux-history:user") == "1", "recall executed in tmux"
        keys("C-u")
        text("GET draft")
        keys("Left", "Left", "Left", "C-r", "C-u")
        text("missing")
        expect("history> missing", "0 matches")
        keys("C-c")
        text("!")
        expect(f"default@{socket} ❯ GET dr!aft")
        keys("End", "C-u")
        redis("SET", "tmux-prefix:one", "1")
        text("KEYS tmux-prefix:*")
        keys("C-x")
        expect(f"default@{socket} [Prefix]❯ KEYS tmux-prefix:*")
        keys("s")
        expect(f"default@{socket} [safe]❯ KEYS tmux-prefix:*")
        keys("Enter")
        expect('"tmux-prefix:one"')
        pane = run("capture-pane", "-p", "-t", "history:0.0")
        assert '"tmux-prefix:one"' in pane.splitlines(), "expected streamed SCAN output"
        expect(f"default@{socket} ❯")
        keys("C-x", "S")
        expect(f"default@{socket} [safe]❯")
        text("PING")
        keys("Enter")
        expect("PONG", f"default@{socket} [safe]❯")
        keys("C-x", "S")
        text("GET safe-mode-off")
        expect(f"default@{socket} ❯ GET safe-mode-off")
    finally:
        subprocess.run([*tmux, "kill-server"], env=env, capture_output=True, check=False)


def navigation_smoke(directory, source_socket, terminals):
    """Switch with the real editor; completion must never submit a command."""
    with sockets.socket() as reservation:
        reservation.bind(("127.0.0.1", 0))
        port = reservation.getsockname()[1]
    target_dir = Path(directory) / "navigation-target"
    target_dir.mkdir()
    target_socket = str(target_dir / "redis.sock")
    server = subprocess.Popen(
        ["redis-server", "--port", str(port), "--save", "", "--appendonly", "no",
         "--unixsocket", target_socket, "--dir", str(target_dir)],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    try:
        deadline = time.monotonic() + 5
        while not Path(target_socket).exists():
            assert time.monotonic() < deadline, "navigation Redis did not start"
            time.sleep(0.01)
        settings = Path(directory) / "navigation.toml"
        settings.write_text(
            f"[instances.qa]\nhost = '127.0.0.1'\nport = {port}\ndb = 3\n"
            "[navigation]\ndiscover-cluster = false\n"
        )
        terminal = Terminal(source_socket, "--config", str(settings))
        terminals.append(terminal)
        terminal.send(b"GET draft\x18c")
        terminal.expect("\\connect ")
        terminal.send(b"\x1b")
        terminal.expect_frame(lambda f: "GET draft" in f.row(f.y), "navigation restores draft")
        terminal.send(b"\x15\\connect q\t")
        terminal.expect_frame(lambda f: "\\connect qa" in f.row(f.y), "instance completion")
        terminal.send(b"\r")
        terminal.expect_frame(lambda f: f"127.0.0.1:{port}[3]" in f.row(f.y), "switch to instance database")
        terminal.send(b"SET switched yes\r")
        terminal.expect_frame(lambda f: f.row(f.y - 1) == "OK", "command on destination")
        assert subprocess.check_output(["redis-cli", "-s", target_socket, "-n", "3", "GET", "switched"]).strip() == b"yes"
        terminal.send(b"\\connect missing\r")
        terminal.expect("connection unchanged")
        terminal.send(b"PING\r")
        terminal.expect_frame(lambda f: f.row(f.y - 1) == "PONG", "old connection survives failed switch")
        terminal.send(b"\\connect -\r")
        terminal.expect_frame(lambda f: source_socket in f.row(f.y), "previous server")
        terminal.send(b"MIGRATE 127.0.0.1 \t")
        terminal.expect_frame(lambda f: f"MIGRATE 127.0.0.1 {port}" in f.row(f.y), "matching destination port")
        terminal.send(b"\x15PING\r")
        terminal.expect_frame(lambda f: f.row(f.y - 1) == "PONG", "completion did not execute migration")
    finally:
        server.terminate()
        server.wait(timeout=5)


def safe_reads_smoke(directory, socket, redis, terminals):
    """Exercise worker planning, projections, and prompt state in the real UI."""
    settings = Path(directory) / "safe-reads.toml"
    settings.write_text("[safe-reads]\nthreshold = 2\nbatch-size = 2\n")
    redis("RPUSH", "safe:list", "alpha", "beta", "gamma", "delta", "epsilon")
    redis("SADD", "safe:set", "one", "two", "three")
    redis("HSET", "safe:hash", "field-a", "value-a", "field-b", "value-b", "field-c", "value-c")
    redis("ZADD", "safe:sorted", "1", "first", "2", "second", "3", "third")
    terminal = Terminal(socket, "-3", "--config", str(settings))
    terminals.append(terminal)
    terminal.send(b"\x18S")
    terminal.expect("[safe]")
    for command, expected in [
        ("LRANGE safe:list 0 1", ['1) "alpha"', '2) "beta"']),
        ("LRANGE safe:list 0 -1", ['"alpha"', '"epsilon"', "no scan cursor"]),
        ("SMEMBERS safe:set", ['"one"', '"two"', '"three"']),
        ("HGETALL safe:hash", ['"field-a"', '"value-a"', '"field-c"', '"value-c"']),
        ("HKEYS safe:hash", ['"field-a"', '"field-c"']),
        ("HVALS safe:hash", ['"value-a"', '"value-c"']),
        ("ZRANGE safe:sorted 0 -1 REV WITHSCORES", ['"third"', '"first"']),
    ]:
        terminal.send(command.encode() + b"\r")
        terminal.expect("(safe read complete)")
        for text in expected:
            terminal.expect(text)
        terminal.expect_frame(lambda f: f.row(f.y) == f"default@{socket} [safe]❯",
                              "safe mode persists after the read")
        assert b"Continue?" not in terminal.data
        if command.startswith("HKEYS"):
            assert b'"value-a"' not in terminal.data
        if command.startswith("HVALS"):
            assert b'"field-a"' not in terminal.data
    terminal.send(b"\x18S")
    terminal.expect_frame(lambda f: f.row(f.y) == f"default@{socket} ❯", "safe mode off")
    terminal.close()
    terminals.remove(terminal)


def main():
    with tempfile.TemporaryDirectory(prefix="rmycli-terminal-", dir="/tmp") as directory:
        settings_path = Path(directory) / "preview.toml"
        preview = config_terminal_output(settings_path, "set", "theme.inline-hint", "#12abef")
        assert b"#12abef  \x1b[38;2;18;171;239msample text\x1b[0m" in preview
        preview = config_terminal_output(settings_path, "get", "theme.inline-hint")
        assert b"\x1b[38;2;18;171;239msample text\x1b[0m" in preview
        plain = config_terminal_output(settings_path, "get", "theme.inline-hint", no_color="1")
        assert plain == b"#12abef\r\n"
        plain = config_terminal_output(settings_path, "get", "theme.inline-hint", "--color", "never")
        assert plain == b"#12abef\r\n"
        socket = str(Path(directory) / "redis.sock")
        server = subprocess.Popen(
            ["redis-server", "--port", "0", "--save", "", "--appendonly", "no",
             "--unixsocket", socket, "--dir", directory],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        terminals = []

        def redis(*args):
            return json.loads(subprocess.check_output(
                ["redis-cli", "-s", socket, "--json", *args], text=True,
            ))

        def cli(*args, stdin=None):
            return subprocess.run([str(BINARY), "--no-config", "-s", socket, *args],
                                  input=stdin, capture_output=True, timeout=5,
                                  env={k: v for k, v in os.environ.items()
                                       if k not in ("REDIS_URL", "REDISCLI_AUTH")})

        try:
            deadline = time.monotonic() + 5
            while not Path(socket).exists():
                assert time.monotonic() < deadline, "Redis did not start"
                time.sleep(0.01)
            navigation_smoke(directory, socket, terminals)
            redis("RPUSH", "list:a", "a", "b", "c")
            redis("RPUSH", "list:b", "d", "e", "f")
            redis("SET", "list:not-a-list", "string")

            hints = Terminal(socket)
            terminals.append(hints)
            for pattern, label in (("*", "[~3 keys]"),
                                   ("list:*", "[~3/3 keys]"),
                                   ("missing*", "[~0/3 keys]")):
                hints.send(f"\x15KEYS {pattern}".encode())
                hints.expect_frame(
                    lambda f, label=label: f.row(f.y).endswith(label),
                    f"KEYS {pattern} live size hint",
                )
            hints.send(b"\x15PING\r")
            hints.expect_frame(lambda f: f.row(f.y - 1) == "PONG",
                               "typing a hint never submits KEYS")

            assert cli("PING").stdout == b"PONG\n"
            assert b"maxmemory" in cli("CONFIG", "GET", "maxmemory").stdout
            assert cli("SET", "binary", "a b").returncode == 0
            assert cli("--no-raw", "GET", "binary").stdout == b'"a b"\n'
            assert cli("--raw", "GET", "binary").stdout == b"a b\n"
            redis("HSET", "hash", "k1", "v1", "k2", "v2", "k3", "v3")
            formatted_map = b'1# "k1" => "v1"\n2# "k2" => "v2"\n3# "k3" => "v3"\n'
            assert cli("--no-raw", stdin=b"HELLO 3\nHGETALL hash\n").stdout.endswith(formatted_map)
            assert cli("--raw", stdin=b"HELLO 3\nHGETALL hash\n").stdout.endswith(
                b"k1 v1\nk2 v2\nk3 v3\n"
            )
            assert cli("--reply-threshold", "1", "LRANGE", "list:a", "0", "-1").returncode == 1
            assert cli("--yes", "--reply-threshold", "1", "LRANGE", "list:a", "0", "-1").returncode == 0
            assert b"PONG" in cli(stdin=b"MULTI\nPING\nEXEC\n").stdout

            redis("ACL", "SETUSER", "ask-test", "on", ">hidden-test-password", "~*", "+@all")
            password_prompt(socket)
            password_prompt(socket, cancel=True)

            prompt_config = Path(directory) / "prompt.toml"
            prompt_config.write_text(
                'prompt = "{{cache}} {color:#12abef}{user}{reset} db={db} {color:green}{ctrl}❯ "\n'
            )
            custom = Terminal(socket, "--config", str(prompt_config),
                              prompt_text="{cache} default db=0 ❯")
            terminals.append(custom)
            frame = custom.expect_frame(lambda f: f.row(f.y) == "{cache} default db=0 ❯",
                                        "custom named prompt")
            assert frame.colors[(frame.y, 8)] == "38;2;18;171;239"
            assert frame.colors[(frame.y, 21)] in ("92", "38;5;10")
            custom.send(b"SELECT 2\r")
            custom.expect_frame(lambda f: f.row(f.y) == "{cache} default db=2 ❯"
                                and f.row(f.y - 1) == "OK", "prompt follows SELECT")
            custom.send(b"GET draft")
            frame = custom.expect_frame(lambda f: f.hint_is_inline("GET draft", ""),
                                        "custom prompt cursor and input")
            assert frame.colors[(frame.y, len("{cache} default db=2 ❯ "))] in ("97", "38;5;15")
            plain = Terminal(socket, env={"NO_COLOR": "1"})
            terminals.append(plain)
            assert not re.search(rb"\x1b\[(?:3[0-9]|9[0-7])(?:;[0-9]+)*m", plain.screen_data)

            tmux_history(socket, directory, redis)
            safe_reads_smoke(directory, socket, redis, terminals)

            history = Terminal(socket)
            terminals.append(history)
            for suffix in ("user", "upper"):
                history.send(f"INCR history:{suffix}\r".encode())
                history.expect("(integer) 1")
            history.send(b"\x12husr")  # Legacy Ctrl-R byte, no extended keyboard protocol.
            history.expect_frame(lambda f: f.row(f.y) == "history> husr"
                                 and "1 matches" in f.row(f.y + 1), "fuzzy history")
            history.send(b"\x01'")
            history.expect("0 matches")
            history.send(b"\x7f")
            history.expect("1 matches")
            history.send(b"\r")
            history.expect_frame(lambda f: f.row(f.y).startswith(f"default@{socket} ❯ INCR history:user")
                                 and not f.row(f.y + 1), "accepted history command")
            assert redis("GET", "history:user") == "1", "history acceptance executed"
            history.send(b"\r")
            history.expect("(integer) 2")
            history.send(b"GET draft\x1b[D\x1b[D\x1b[D\x12\x15missing")
            history.expect("0 matches")
            history.send(b"\x03!")
            history.expect_frame(lambda f: f.row(f.y).startswith(f"default@{socket} ❯ GET dr!aft"),
                                 "history cancellation restored draft cursor")
            history.close()
            terminals.remove(history)

            restored_history = Terminal(socket)
            terminals.append(restored_history)
            restored_history.send(b"\x1b[A")
            restored_history.expect_frame(
                lambda f: f.row(f.y).startswith(f"default@{socket} ❯ INCR history:user"),
                "Up recalls a command from the previous session",
            )
            assert redis("GET", "history:user") == "2", "restoring history executed"
            restored_history.send(b"\x15\x12husr")
            restored_history.expect("1 matches")
            restored_history.send(b"\r")
            restored_history.expect_frame(
                lambda f: f.row(f.y).startswith(f"default@{socket} ❯ INCR history:user"),
                "Ctrl-R recalls persistent history",
            )
            restored_history.close()
            terminals.remove(restored_history)
            other_socket = str(Path(directory) / "other.sock")
            Path(other_socket).symlink_to(socket)
            other_history = Terminal(other_socket)
            terminals.append(other_history)
            other_history.send(b"\x12husr")
            other_history.expect("0 matches")
            other_history.send(b"\x03")
            other_history.close()
            terminals.remove(other_history)

            flat_config = Path(directory) / "flat-history.toml"
            flat_config.write_text("history-per-server = false\n")
            flat_history = Terminal(other_socket, "--config", str(flat_config))
            terminals.append(flat_history)
            flat_history.send(b"\x1b[A")
            flat_history.expect_frame(
                lambda f: f.row(f.y).startswith(f"default@{other_socket} ❯ INCR history:user"),
                "flat history recalls another endpoint's command",
            )
            flat_history.send(b"\x15\x12husr")
            flat_history.expect("1 matches")
            flat_history.send(b"\x03")
            flat_history.close()
            terminals.remove(flat_history)
            assert redis("GET", "history:user") == "2", "flat history executed"

            tracking = Terminal(socket, "-3")
            terminals.append(tracking)
            for command, reply in [(b"SET tracked original\r", "OK"),
                                   (b"CLIENT TRACKING ON\r", "OK"),
                                   (b"GET tracked\r", "original")]:
                tracking.send(command)
                tracking.expect(reply)
            tracking.send(b"GET draft\x1b[D")
            tracking.expect_frame(
                lambda f: f.row(f.y) == f"default@{socket} ❯ GET draft"
                and f.x == len(f"default@{socket} ❯ GET draf"), "draft before invalidation",
            )
            tracking.data = b""
            redis("SET", "tracked", "changed")
            frame = tracking.expect_frame(
                lambda f: any(f.row(y) == "-> invalidate: 'tracked'" for y in range(f.y))
                and f.row(f.y) == f"default@{socket} ❯ GET draft"
                and f.x == len(f"default@{socket} ❯ GET draf"), "idle push preserves input",
            )
            row = next(y for y in range(frame.y) if frame.row(y) == "-> invalidate: 'tracked'")
            assert frame.colors[row, 0] == "1", "push was not bold"
            tracking.send(b"\x05\x15PING\r")
            tracking.expect("PONG")

            bottom = Terminal(socket, "-3", start_row=34)
            terminals.append(bottom)
            bottom.send(b"\x1bOP")  # F1 at the bottom of the terminal.
            frame = bottom.expect_frame(
                lambda f: "┌ Help" in f.row(f.y + 1),
                "on-demand editor help below the prompt",
            )
            assert frame.y < 34
            assert any(frame.row(y) == "previous shell output" for y in range(frame.y))
            assert any("Connected" in frame.row(y) for y in range(frame.y + 1, 35))
            bottom.send(b"\x1b")
            bottom.expect_frame(
                lambda f: f.row(f.y) == f"default@{socket} ❯"
                and all(not f.row(y) for y in range(f.y + 1, 35)),
                "Escape removes help without leaving panel fragments",
            )
            for _ in range(20):
                bottom.send(b"PING\r")
                bottom.expect_frame(
                    lambda f: f.row(f.y) == f"default@{socket} ❯" and f.row(f.y - 1) == "PONG"
                    and not f.row(f.y + 1),
                    "output scrolls naturally and keeps the prompt after the reply",
                )
            frame = Frame(bottom.screen_data, bottom.height, bottom.start_row)
            assert "previous shell output" in frame.scrolled
            assert "PONG" in frame.scrolled
            bottom.send(b"lrange\x1bOP")
            bottom.expect_frame(lambda f: "┌ Help" in f.row(f.y + 1), "current command help")
            bottom.send(b"\x1b[6~")
            bottom.expect_frame(lambda f: "Ctrl-R: fuzzy history search" in "".join(f.row(y) for y in range(35)),
                                "scrolling command help reaches editor shortcuts")
            bottom.send(b"\x1b")
            bottom.expect_frame(lambda f: f.hint_is_inline("lrange", " key start stop"),
                                "help dismissal preserves the draft and inline hint")
            bottom.resize(10, 90)
            bottom.expect_frame(lambda f: f.y < 10 and f.hint_is_inline("lrange", " key start stop"),
                                "resizing preserves input within the new terminal bounds")
            bottom.send(b"\x15")
            bottom.expect_frame(lambda f: f.row(f.y) == f"default@{socket} ❯", "clear the draft")
            bottom.send(b"\x1bOP")
            bottom.expect_frame(lambda f: "┌ Help" in f.row(f.y + 1),
                                "help before exiting")
            bottom.close()
            terminals.remove(bottom)
            frame = Frame(bottom.screen_data, bottom.height, bottom.start_row)
            assert not any("┌" in frame.row(y) for y in range(10)), "exit left a help panel"
            assert "PONG" in frame.scrolled, "exit lost terminal scrollback"
            assert frame.x == 0 and not frame.row(frame.y), "shell cursor was not restored"

            terminal = Terminal(socket, "--reply-threshold", "1")
            terminals.append(terminal)
            terminal.send(b"PING\r")
            frame = terminal.expect_frame(
                lambda f: f.row(f.y - 1) == "PONG" and f.row(f.y) == f"default@{socket} ❯",
                "reply followed immediately by the next prompt",
            )
            assert frame.y == 9
            assert frame.row(6) == "previous shell output"
            terminal.send(b"SET foo bar\r")
            terminal.expect_frame(
                lambda f: f.row(f.y - 1) == "OK" and f.row(f.y) == f"default@{socket} ❯",
                "status replies stay unquoted",
            )
            terminal.send(b"GET foo\r")
            terminal.expect_frame(
                lambda f: f.row(f.y - 1) == '"bar"' and f.row(f.y) == f"default@{socket} ❯",
                "bulk string replies are quoted",
            )
            terminal.send(b"HELLO 3\r")
            terminal.expect_frame(
                lambda f: f.row(f.y) == f"default@{socket} ❯" and '=> ' in f.row(f.y - 1),
                "RESP3 negotiation renders a map",
            )
            terminal.send(b"HGETALL hash\r")
            terminal.expect_frame(
                lambda f: f.row(f.y) == f"default@{socket} ❯"
                and [f.row(f.y - offset) for offset in (3, 2, 1)]
                == ['1# "k1" => "v1"', '2# "k2" => "v2"', '3# "k3" => "v3"'],
                "RESP3 hashes render numbered key/value pairs",
            )
            terminal.send(b"HELLO 2\r")
            terminal.expect_frame(
                lambda f: f.row(f.y) == f"default@{socket} ❯"
                and f.row(f.y - 1).endswith("(empty array)"),
                "restore RESP2 for the remaining terminal checks",
            )
            terminal.send(b"clear\r")
            terminal.expect_frame(
                lambda f: f.row(f.y) == f"default@{socket} ❯"
                and all(not f.row(y) for y in range(f.y)),
                "clear leaves an empty transcript and prompt",
            )
            terminal.send(b"PING\r")
            terminal.expect("PONG")
            terminal.send(b"config set slowlog-max-l\t")
            terminal.expect("config set slowlog-max-len")
            terminal.send(b"\x15config get slowlog-*\r")
            terminal.expect('"slowlog-log-slower-than"')
            terminal.expect('"slowlog-max-len"')
            terminal.send(b"lrange")
            frame = terminal.expect_frame(
                lambda f: f.hint_is_inline("lrange", " key start stop"),
                "grey inline argument hint with cursor before hint",
            )
            assert "[0]" not in frame.row(frame.y)
            assert not frame.row(frame.y + 1), "help rendered below input"
            terminal.send(b" list:a ")
            terminal.expect_frame(lambda f: f.hint_is_inline("lrange list:a ", "start stop"), "remaining start and stop")
            terminal.send(b"0 ")
            terminal.expect_frame(lambda f: f.hint_is_inline("lrange list:a 0 ", "stop"), "remaining stop")
            terminal.send(b"-1\r")
            terminal.expect("Continue? [y/N]")
            terminal.send(b"n")
            terminal.expect("Not executed")
            terminal.send(b"\x15LPOP list:\t")
            terminal.expect("┌ 1/2 ")
            assert b"list:not-a-list" not in terminal.data
            frame = terminal.expect_frame(
                lambda f: "┌ 1/2 " in f.row(f.y + 2), "bordered popup below input",
            )
            assert frame.row(frame.y + 2).index("┌") == len(f"default@{socket} ❯ LPOP ")
            assert "list:a" in frame.row(frame.y + 3)
            assert "list:b" in frame.row(frame.y + 4)
            terminal.send(b"\t\r")
            terminal.expect("LPOP list:b")
            assert redis("LLEN", "list:b") == 3, "accepting completion executed LPOP"
            terminal.send(b"\r")
            terminal.expect("d")
            deadline = time.monotonic() + 3
            while redis("LLEN", "list:b") == 3:
                assert time.monotonic() < deadline, "second Enter did not execute"
                time.sleep(0.01)
            assert redis("LLEN", "list:b") == 2

            terminal.send(b"SELECT 1\r")
            terminal.expect(f"default@{socket}[1] ❯")
            terminal.send(b"LRANGE list:\t")
            terminal.expect("0 matches")
            terminal.send(b"\x15BLPOP missing 0\r")
            terminal.expect("Executing")
            terminal.send(b"\x03")
            terminal.expect_frame(lambda f: f.row(f.y) == f"default@{socket}[1] ❯" and not f.row(f.y + 1), "reconnected prompt")
            terminal.send(b"SUBSCRIBE channel\r")
            terminal.expect("subscribe")
            time.sleep(0.3)  # A quiet stream must not skip the next message.
            redis("PUBLISH", "channel", "after-idle")
            terminal.expect("after-idle")
            terminal.send(b"SUBSCRIBE second third channel\r")
            terminal.expect('2) "third"')
            terminal.expect_frame(lambda f: "Background assistance paused" in f.row(f.y), "additional subscriptions acknowledged")
            terminal.send(b"GET missing\r")
            terminal.expect("(error)")
            terminal.send(b"PING subscribed-marker\r")
            terminal.expect('2) "subscribed-marker"')
            redis("PUBLISH", "third", "additional-channel-message")
            terminal.expect("additional-channel-message")
            terminal.send(b"\x03")
            terminal.expect("unsubscribe")
            terminal.expect_frame(lambda f: f.row(f.y) == f"default@{socket}[1] ❯" and not f.row(f.y + 1), "unsubscribed prompt keeps database")
            terminal.send(b"PING\r")
            terminal.expect("PONG")

            terminal.send(b"MONITOR\r")
            terminal.expect_frame(lambda f: f.row(f.y - 1) == "OK" and not f.row(f.y), "monitor without prompt")
            redis("ECHO", 'monitor "quoted"\n')
            terminal.expect_frame(
                lambda f: f.row(f.y - 1).endswith(r'"ECHO" "monitor \"quoted\"\n"')
                and f.row(f.y - 1)[0].isdigit() and not f.row(f.y),
                "monitor retains server quoting",
            )
            terminal.send(b"\x03")
            terminal.expect_frame(lambda f: f.row(f.y) == f"default@{socket}[1] ❯", "monitor cancellation reconnects quietly")
            assert b"SETINFO" not in terminal.data
            assert b"Connection lost" not in terminal.data
            assert b"Reconnect" not in terminal.data
            terminal.send(b"PING\r")
            terminal.expect("PONG")

            second = Terminal(socket, "--completion-threshold", "1")
            terminals.append(second)
            second.send(b"LRANGE list:\t")
            second.expect("Show candidates? [y/N]")
            second.send(b"y")
            second.expect("┌ 1/2 ")
            second.send(b"\x1b\x15PING\r")
            second.expect("PONG")

            third = Terminal(socket, "-3", "--show-pushes", "no", "--scan-max-batches", "0")
            terminals.append(third)
            third.send(b"LRANGE list:\t")
            third.expect("at least 0 matches (partial scan)")
            third.send(b"\x1b\x15PING\r")
            third.expect("PONG")
            third.send(b"SUBSCRIBE resp3-first resp3-second\r")
            third.expect('2) "resp3-second"')
            third.expect_frame(lambda f: "Background assistance paused" in f.row(f.y), "RESP3 subscriptions acknowledged")
            third.send(b"SET subscribed-key subscribed-value\r")
            third.expect_frame(lambda f: f.row(f.y - 1) == "OK", "RESP3 command while subscribed")
            third.send(b"SUBSCRIBE resp3-third\r")
            third.expect('2) "resp3-third"')
            third.expect_frame(lambda f: "Background assistance paused" in f.row(f.y), "additional RESP3 subscription acknowledged")
            redis("PUBLISH", "resp3-third", "resp3-message")
            third.expect("resp3-message")
            third.send(b"\x03")
            third.expect("unsubscribe")
            third.expect_frame(lambda f: f.row(f.y) == f"default@{socket} ❯" and not f.row(f.y + 1), "RESP3 unsubscribed prompt")
            third.send(b"GET subscribed-key\r")
            third.expect_frame(lambda f: f.row(f.y - 1) == '"subscribed-value"', "GET after unsubscribing")

            # Enable TCP on this isolated server for a saved instance.
            with sockets.socket() as listener:
                listener.bind(("127.0.0.1", 0))
                port = listener.getsockname()[1]
            redis("CONFIG", "SET", "port", str(port))
            redis("ACL", "SETUSER", "qa", "on", ">qa-test-secret", "~*", "&*", "+@all")
            config = Path(directory) / "rmycli.toml"
            config.write_text(
                '[theme]\ninline-hint = "cyan"\n'
                '[theme.commands]\nlrange = "#12abef"\n'
                'xgroup = "green"\n"XGROUP CREATE" = "red"\n'
                '[instances.qa]\nhost = "127.0.0.1"\n'
                f'port = {port}\nuser = "qa"\n'
                'password-env = "RMYCLI_QA_AUTH"\n',
            )
            auth_env = {"RMYCLI_QA_AUTH": "qa-test-secret", "XDG_CONFIG_HOME": directory}
            configured = Terminal(None, "--config", str(config), "--instance", "qa",
                                  env=auth_env, endpoint=f"127.0.0.1:{port}", user="qa")
            terminals.append(configured)
            configured.send(b"ACL WHOAMI\r")
            configured.expect_frame(lambda f: any(f.row(y) == '"qa"' for y in range(f.y)),
                                    "saved instance authenticated as qa")
            configured.send(b"get")
            configured.expect_frame(
                lambda f: f.hint_is_inline("get", " key", ("96", "38;5;14")),
                "configured default hint color",
            )
            configured.send(b"\x15lrange")
            configured.expect_frame(
                lambda f: f.hint_is_inline("lrange", " key start stop", ("38;2;18;171;239",)),
                "configured command hint color",
            )
            configured.send(b"\x15xgroup create")
            configured.expect_frame(
                lambda f: f.row(f.y).startswith(f"qa@127.0.0.1:{port} ❯ xgroup create key group")
                and f.colors.get((f.y, f.x)) in ("91", "38;5;9"),
                "subcommand color overrides parent command",
            )
            configured.send(b"\x15xgroup destroy")
            # Redis versions use either "groupname" or "group" here. Check
            # the live argument labels while still verifying color and cursor.
            destroy_docs = redis("COMMAND", "DOCS", "XGROUP|DESTROY")["xgroup|destroy"]
            destroy_hint = " " + " ".join(
                arg.get("display_text", arg["name"])
                for arg in destroy_docs["arguments"]
            )
            configured.expect_frame(
                lambda f: f.hint_is_inline("xgroup destroy", destroy_hint, ("92", "38;5;10")),
                "subcommand inherits parent color",
            )
            # Disabling the default account makes missing auxiliary auth fail.
            redis("ACL", "SETUSER", "default", "off")
            configured.send(b"\x15LRANGE list:a\t")
            configured.expect("1 matches")
            configured.send(b"\x15LRANGE list:a 0 -1\r")
            configured.expect_frame(lambda f: any(f.row(y) == '1) "a"' for y in range(f.y)),
                                    "authenticated execution and auxiliary requests")
            auth_settings = Path(directory) / "auth-settings.toml"
            auth_settings.write_text('save-auth = "local"\n')
            saved_auth = Path(directory) / "rmycli-auth.toml"
            unauthenticated = Terminal(
                socket, "--config", str(auth_settings),
                env={"XDG_CONFIG_HOME": directory},
                startup_notice="Authentication required",
            )
            terminals.append(unauthenticated)
            unauthenticated.send(b"AUTH qa wrong\r")
            unauthenticated.expect("invalid username-password")
            assert not saved_auth.exists()
            unauthenticated.send(b"AUTH qa qa-test-secret\r")
            unauthenticated.expect_frame(
                lambda f: f.row(f.y - 1) == "OK" and f.row(f.y) == f"qa@{socket} ❯",
                "successful authentication returns to the prompt",
            )
            assert saved_auth.exists()
            # The worker refreshes metadata after AUTH and before the next command.
            unauthenticated.send(b"PING\r")
            unauthenticated.expect_frame(
                lambda f: f.row(f.y - 1) == "PONG",
                "authenticated command after metadata refresh",
            )
            unauthenticated.send(b"LRANGE list:a\t")
            unauthenticated.expect("1 matches")
            restored = Terminal(socket, "--config", str(auth_settings),
                                env={"XDG_CONFIG_HOME": directory}, user="qa")
            terminals.append(restored)
            restored.send(b"ACL WHOAMI\r")
            restored.expect_frame(lambda f: f.row(f.y - 1) == '"qa"', "saved auth reused")
            encrypted_auth_smoke(directory, socket, auth_settings, terminals)
            print("Terminal and CLI smoke tests passed")
        finally:
            for terminal in terminals:
                terminal.close()
            server.terminate()
            server.wait(timeout=5)


if __name__ == "__main__":
    main()
