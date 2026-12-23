#!/usr/bin/env python3
"""Drive the real `scl` binary through a pty, resize its window, and assert
the screen is still sane.

`cargo test` and the CLI smoke tests run headless (pipes) and cannot exercise
the full-screen UI. This script allocates a real pty, sets its window size,
runs the interactive client, then resizes it (shrink → grow → shrink), types
commands, clicks with SGR mouse reports and inspects a small ANSI screen model
after each step.

The layout under test, bottom up: the player line, a hint row, the rounded
prompt box (`╭───╮ / │ › … │ / ╰───╯`), then the scrolling transcript.

Usage:
    python3 scripts/pty_resize_check.py [path-to-scl] [--debug-keep]

Exit code is non-zero when a check fails.
"""

import codecs
import fcntl
import os
import pty
import select
import shutil
import signal
import struct
import sys
import tempfile
import termios
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)


# --------------------------------------------------------------------- screen


class Screen:
    """A tiny ANSI screen model: enough of the VT100 subset `scl` uses."""

    def __init__(self, rows, cols):
        self.rows = rows
        self.cols = cols
        self.grid = [[" "] * cols for _ in range(rows)]
        self.r = 0
        self.c = 0
        self.top = 0
        self.bottom = rows - 1
        self.saved = (0, 0)
        self.wrap_pending = False
        self.wraps = 0
        # UTF-8 characters and escape sequences can be split across pty reads.
        self.decoder = codecs.getincrementaldecoder("utf-8")("replace")
        self.pending = ""

    # -- primitive operations ------------------------------------------------

    def clear(self):
        self.grid = [[" "] * self.cols for _ in range(self.rows)]
        self.r = 0
        self.c = 0
        self.top = 0
        self.bottom = self.rows - 1
        self.wrap_pending = False

    def resize(self, rows, cols):
        # Non-reflowing terminals simply crop/pad; the app repaints after a
        # resize anyway, so start from a blank screen of the new shape.
        self.rows, self.cols = rows, cols
        self.clear()

    def line(self, n):
        return "".join(self.grid[n]).rstrip()

    def text(self):
        return "\n".join(self.line(n) for n in range(self.rows))

    def put(self, ch):
        if self.wrap_pending:
            self.newline()
            self.c = 0
            self.wrap_pending = False
            self.wraps += 1
        if 0 <= self.r < self.rows and 0 <= self.c < self.cols:
            self.grid[self.r][self.c] = ch
        if self.c >= self.cols - 1:
            self.wrap_pending = True
        else:
            self.c += 1

    def newline(self):
        if self.r == self.bottom:
            self.scroll_up(1)
        elif self.r < self.rows - 1:
            self.r += 1

    def scroll_up(self, n=1):
        for _ in range(n):
            del self.grid[self.top]
            self.grid.insert(self.bottom, [" "] * self.cols)

    def scroll_down(self, n=1):
        for _ in range(n):
            del self.grid[self.bottom]
            self.grid.insert(self.top, [" "] * self.cols)

    # -- escape sequence handling ----------------------------------------------

    def csi(self, params, final):
        params = params.lstrip("?>=!")
        nums = []
        for part in params.split(";"):
            try:
                nums.append(int(part) if part else 0)
            except ValueError:
                nums.append(0)

        def p(i, default=1):
            v = nums[i] if i < len(nums) else 0
            return v if v else default

        if final in ("H", "f"):
            self.r = min(max(p(0) - 1, 0), self.rows - 1)
            self.c = min(max(p(1) - 1, 0), self.cols - 1)
            self.wrap_pending = False
        elif final == "A":
            self.r = max(self.r - p(0), 0)
        elif final == "B":
            self.r = min(self.r + p(0), self.rows - 1)
        elif final == "C":
            self.c = min(self.c + p(0), self.cols - 1)
        elif final == "D":
            self.c = max(self.c - p(0), 0)
        elif final == "G":
            self.c = min(max(p(0) - 1, 0), self.cols - 1)
        elif final == "d":
            self.r = min(max(p(0) - 1, 0), self.rows - 1)
        elif final == "J":
            mode = nums[0] if nums else 0
            if mode in (2, 3):
                self.grid = [[" "] * self.cols for _ in range(self.rows)]
            elif mode == 0:
                for cc in range(self.c, self.cols):
                    self.grid[self.r][cc] = " "
                for rr in range(self.r + 1, self.rows):
                    self.grid[rr] = [" "] * self.cols
            elif mode == 1:
                for rr in range(0, self.r):
                    self.grid[rr] = [" "] * self.cols
                for cc in range(0, self.c + 1):
                    self.grid[self.r][cc] = " "
        elif final == "K":
            mode = nums[0] if nums else 0
            if mode == 0:
                for cc in range(self.c, self.cols):
                    self.grid[self.r][cc] = " "
            elif mode == 1:
                for cc in range(0, self.c + 1):
                    self.grid[self.r][cc] = " "
            elif mode == 2:
                self.grid[self.r] = [" "] * self.cols
        elif final == "r":
            top = p(0) - 1
            bottom = p(1, self.rows) - 1
            if top < bottom < self.rows:
                self.top, self.bottom = top, bottom
                self.r = 0
                self.c = 0
            elif not params:
                self.top, self.bottom = 0, self.rows - 1
        elif final == "S":
            self.scroll_up(p(0))
        elif final == "T":
            self.scroll_down(p(0))
        # SGR (`m`), private modes (`h`/`l`) and everything else: ignored.

    def feed(self, data: bytes):
        text = self.pending + self.decoder.decode(data)
        self.pending = ""
        i = 0
        n = len(text)
        while i < n:
            ch = text[i]
            if ch == "\x1b":
                if i + 1 >= n:
                    self.pending = text[i:]
                    return
                nxt = text[i + 1]
                if nxt == "[":
                    j = i + 2
                    while j < n and not ("@" <= text[j] <= "~"):
                        j += 1
                    if j >= n:
                        # CSI split across reads: keep it for the next feed.
                        self.pending = text[i:]
                        return
                    self.csi(text[i + 2 : j], text[j])
                    i = j + 1
                elif nxt == "]":  # OSC (window title) until BEL or ST
                    j = i + 2
                    while j < n and text[j] != "\x07":
                        if text[j] == "\x1b" and j + 1 < n and text[j + 1] == "\\":
                            break
                        j += 1
                    if j >= n:
                        self.pending = text[i:]
                        return
                    i = j + 1
                elif nxt == "7":
                    self.saved = (self.r, self.c)
                    i += 2
                elif nxt == "8":
                    self.r, self.c = self.saved
                    i += 2
                elif nxt in "()":
                    i += 3
                else:
                    i += 2
            elif ch == "\r":
                self.c = 0
                self.wrap_pending = False
                i += 1
            elif ch == "\n":
                self.newline()
                i += 1
            elif ch == "\b":
                self.c = max(self.c - 1, 0)
                i += 1
            elif ch == "\t":
                self.c = min(((self.c // 8) + 1) * 8, self.cols - 1)
                i += 1
            else:
                self.put(ch)
                i += 1


# ------------------------------------------------------------------ pty driver


class Session:
    def __init__(self, binary, rows, cols, env):
        self.screen = Screen(rows, cols)
        self.master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
        pid = os.fork()
        if pid == 0:
            try:
                os.setsid()
                fcntl.ioctl(slave, termios.TIOCSCTTY, 0)
                os.dup2(slave, 0)
                os.dup2(slave, 1)
                os.dup2(slave, 2)
                os.close(self.master)
                os.close(slave)
                os.execve(binary, [binary], env)
            except BaseException:
                os._exit(127)
        self.pid = pid
        os.close(slave)

    def drain(self, seconds):
        """Read for `seconds` wall time, feeding the screen model.

        Not quiet-based: the player bar timer redraws every 250ms, so there
        is never a quiet interval while the app is alive.
        """
        got = 0
        end = time.time() + seconds
        while True:
            remaining = end - time.time()
            if remaining <= 0:
                break
            ready, _, _ = select.select([self.master], [], [], min(remaining, 0.15))
            if self.master in ready:
                try:
                    data = os.read(self.master, 65536)
                except OSError:
                    break
                if not data:
                    break
                got += len(data)
                self.screen.feed(data)
        return got

    def resize(self, rows, cols):
        self.screen.resize(rows, cols)
        fcntl.ioctl(self.master, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
        try:
            os.killpg(os.getpgid(self.pid), signal.SIGWINCH)
        except OSError:
            pass

    def write(self, text):
        os.write(self.master, text.encode())

    def alive(self):
        return os.waitpid(self.pid, os.WNOHANG) == (0, 0)

    def close(self):
        try:
            os.kill(self.pid, signal.SIGTERM)
        except OSError:
            pass
        try:
            os.waitpid(self.pid, 0)
        except OSError:
            pass
        try:
            os.close(self.master)
        except OSError:
            pass


# ----------------------------------------------------------------------- checks


def count_rows(screen, needle):
    return sum(1 for row in screen.grid if needle in "".join(row))


def chat_inputs(screen):
    """Prompt boxes on screen: an untitled `╭───╮` row over a `│ › ` row.

    (Not just `│ › `: a page's selected row looks like that too, e.g. the
    themes page's `│ › soundcloud (active)` — but pages have titled tops.)"""
    rows = ["".join(row) for row in screen.grid]
    count = 0
    for top, mid in zip(rows, rows[1:]):
        body = top.rstrip()
        if body.startswith("╭─") and body.endswith("╮") and set(body[1:-1]) == {"─"} \
                and mid.startswith("│ › "):
            count += 1
    return count


def prompt_at_bottom(screen):
    """The prompt box sits just above the player line."""
    return screen.line(screen.rows - 2).startswith("╰") and chat_inputs(screen) == 1


def player_at_bottom(screen):
    last = screen.line(screen.rows - 1)
    return "nothing playing" in last or "▶" in last or "⏸" in last


def click(sess, col, row, button=0):
    """An SGR mouse press + release at 1-based (col, row)."""
    sess.write(f"\x1b[<{button};{col};{row}M\x1b[<{button};{col};{row}m")


def main():
    arg = sys.argv[1] if len(sys.argv) > 1 and not sys.argv[1].startswith("-") else None
    candidates = [arg, os.path.join(ROOT, "target", "debug", "scl"), os.path.join(ROOT, "target", "release", "scl")]
    binary = next((os.path.abspath(c) for c in candidates if c and os.path.isfile(c)), None)
    if binary is None:
        print("no scl binary; build it first (cargo build)")
        return 2

    # A throw-away config dir keeps the run off the user's real session and
    # leaves a writable place for the client-id rediscovery cache.
    tmpdir = tempfile.mkdtemp(prefix="scl-pty-")
    cfg = os.path.join(tmpdir, "soundclied")
    os.makedirs(cfg, exist_ok=True)
    env = dict(os.environ)
    env["XDG_CONFIG_HOME"] = tmpdir
    env["TERM"] = "xterm-256color"
    env.pop("NO_COLOR", None)

    failures = []

    def check(name, ok, detail=""):
        print(("PASS  " if ok else "FAIL  ") + name + (f" — {detail}" if detail else ""))
        if not ok:
            failures.append(name)

    sess = Session(binary, 40, 120, env)

    # NO_COLOR is cleared for this run, so SGR colours are present. Count the
    # ones we care about as bytes arrive: dracula accent, soundcloud accent,
    # and the two themes' dim colours (the idle player bar is painted `dim`).
    sgr = {"dracula": 0, "orange": 0, "old_dim": 0, "new_dim": 0}
    orig_feed = sess.screen.feed

    def counting_feed(data, _orig=orig_feed, _sgr=sgr):
        _sgr["dracula"] += data.count(b"\x1b[38;2;189;147;249m")
        _sgr["orange"] += data.count(b"\x1b[38;2;255;85;0m")
        _sgr["old_dim"] += data.count(b"\x1b[38;2;90;90;90m")
        _sgr["new_dim"] += data.count(b"\x1b[38;2;68;71;90m")
        _orig(data)

    sess.screen.feed = counting_feed
    try:
        sess.drain(8.0)
        s = sess.screen
        text = s.text()
        check("starts: tab bar drawn", "/home" in text and "/likes" in text)
        check("starts: one prompt", chat_inputs(s) == 1, f"n={chat_inputs(s)}")
        check("starts: prompt above the player row", prompt_at_bottom(s),
              repr(s.line(s.rows - 3))[:80])
        check("starts: player line at the bottom", player_at_bottom(s),
              repr(s.line(s.rows - 1))[:80])
        check("starts: no line wrapped", s.wraps == 0, f"wraps={s.wraps}")

        def after_resize(rows, cols, name, wait):
            sess.resize(rows, cols)
            sess.drain(wait)
            t = s.text()
            check(f"{name}: screen has the prompt", chat_inputs(s) == 1, f"n={chat_inputs(s)}")
            check(f"{name}: prompt stays above the player", prompt_at_bottom(s),
                  repr(s.line(s.rows - 3))[:80])
            check(f"{name}: player line at the bottom", player_at_bottom(s),
                  repr(s.line(s.rows - 1))[:80])
            # An old-width frame may have been in flight when the size changed;
            # what matters is that the steady state stops wrapping.
            steady = s.wraps
            sess.drain(0.8)
            check(f"{name}: steady state does not wrap", s.wraps == steady,
                  f"wraps {steady} → {s.wraps}")
            check(f"{name}: no duplicate status line", count_rows(s, "nothing playing") <= 1,
                  f"n={count_rows(s, 'nothing playing')}")
            return t

        t = after_resize(20, 70, "shrink 70x20", 2.5)
        check("shrink: content still visible", "trending now" in t or "GOOSE COAT" in t, t[:60])

        t = after_resize(40, 120, "grow 120x40", 2.5)
        check("grow: home content is back", "GOOSE COAT" in t or "trending now" in t)
        # The transcript follows the latest output (the welcome logo scrolls
        # off like any other turn): the home panels must not be cut mid-box.
        check("grow: home panel drawn whole", "╰" in t and "trending now" in t, t[:80])

        after_resize(12, 50, "tiny 50x12", 2.0)
        t = after_resize(40, 120, "tiny→grow", 2.5)
        check("tiny→grow: home content is back", "GOOSE COAT" in t or "trending now" in t)

        # ---- typed input survives a resize --------------------------------
        sess.write("sea")
        sess.drain(1.0)
        sess.resize(30, 90)
        sess.drain(2.5)
        s = sess.screen
        check("resize keeps input text", "sea" in s.text(), repr(s.text()[-200:]))
        check("resize keeps one input row", chat_inputs(s) == 1, f"n={chat_inputs(s)}")
        steady = s.wraps
        sess.drain(0.8)
        check("resize does not wrap after typing", s.wraps == steady,
              f"wraps {steady} → {s.wraps}")
        sess.write("\x1b")  # Esc clears the input
        sess.drain(0.5)

        # ---- command output scrolls inside the content area ---------------
        sess.write("/queue\r")
        sess.drain(1.5)
        s = sess.screen
        check("empty-queue tip is visible", "queue is empty" in s.text(),
              repr(s.text()[-200:]))
        # Views replace each other (tabs), so commands are not echoed chat-style.
        check("command is not echoed", "› /queue" not in s.text())
        check("queue output keeps the rest of the view",
              "no playlists yet" in s.text() or "KELLAR" in s.text())
        steady = s.wraps
        sess.drain(0.6)
        check("queue output: steady state does not wrap", s.wraps == steady,
              f"wraps {steady} → {s.wraps}")

        sess.write("/genres\r")
        sess.drain(5.0)
        s = sess.screen
        # The heading scrolls off once the 20-row list is printed: check the tail.
        check("genres list is shown", "Downtempo" in s.text(),
              repr(s.text()[-200:]))
        check("genres list keeps the prompt", prompt_at_bottom(s))
        steady = s.wraps
        sess.drain(0.6)
        check("genres output: steady state does not wrap", s.wraps == steady,
              f"wraps {steady} → {s.wraps}")

        # ---- full-screen pages survive a resize ---------------------------
        sess.write("/themes\r")
        sess.drain(1.5)
        s = sess.screen
        check("themes view opens", "themes" in s.text() and "preview" in s.text(),
              repr(s.text()[-160:]))
        tab_row = next((r for r in range(s.rows) if "/home" in s.line(r)), None)
        check("themes page sits right under the tab bar",
              tab_row is not None and "themes" in s.line(tab_row + 1),
              repr(s.line(tab_row + 1) if tab_row is not None else ""))
        sess.resize(22, 72)
        sess.drain(2.0)
        check("themes view redraws after shrink", "themes" in s.text()
              and "preview" in s.text())
        steady = s.wraps
        sess.drain(0.6)
        check("themes view: steady state does not wrap", s.wraps == steady,
              f"wraps {steady} → {s.wraps}")
        sess.resize(40, 120)
        sess.drain(2.0)
        check("themes view redraws after grow", "themes" in s.text()
              and "soundcloud" in s.text())

        # Keyboard preview: Down selects dracula and the picker repaints in its
        # palette; the saved "(active)" marker stays on soundcloud.
        before_dracula = sgr["dracula"]
        sess.write("\x1b[B")  # Down arrow
        sess.drain(1.0)
        check("themes Down previews the next palette", sgr["dracula"] > before_dracula,
              f"dracula SGR {before_dracula} → {sgr['dracula']}")
        check("themes preview keeps the saved active marker",
              "soundcloud (active)" in s.text(), repr(s.text()[:200]))
        sess.write("\x1b")  # Esc cancels the preview
        sess.drain(1.0)
        s = sess.screen
        check("Esc leaves themes after previewing", chat_inputs(s) == 1,
              f"n={chat_inputs(s)}")
        check("prompt is back after leaving themes", prompt_at_bottom(s))
        # The preview must not have been applied: the prompt draws orange
        # again and no dracula accent. (Only changed rows are repainted, so
        # type a character to make the prompt draw, then clear it.)
        sgr["dracula"] = 0
        sgr["orange"] = 0
        sess.write("x")
        sess.drain(0.6)
        check("Esc cancels the theme preview",
              sgr["orange"] > 0 and sgr["dracula"] == 0,
              f"orange {sgr['orange']}, dracula {sgr['dracula']}")
        sess.write("\x1b")
        sess.drain(0.4)
        cfg_path = os.path.join(tmpdir, "soundclied", "config.toml")
        cfg_text = open(cfg_path, encoding="utf-8").read() if os.path.exists(cfg_path) else ""
        check("cancelled preview is not saved", "dracula" not in cfg_text)

        # Enter in the picker applies the preview and saves it.
        sess.write("/themes\r")
        sess.drain(1.5)
        sess.write("\x1b[B")  # Down → dracula
        sess.drain(0.6)
        sess.write("\r")  # Enter applies
        sess.drain(1.0)
        check("themes Enter applies the preview", "dracula (active)" in s.text(),
              repr(s.text()[:200]))
        sess.write("\x1b")  # Esc back to chat
        sess.drain(1.0)
        cfg_text = open(cfg_path, encoding="utf-8").read() if os.path.exists(cfg_path) else ""
        check("themes picker saves the chosen theme", 'name = "dracula"' in cfg_text,
              repr(cfg_text[-120:]))
        sess.write("/theme soundcloud\r")  # revert for the next section
        sess.drain(1.5)

        sess.write("/settings\r")
        sess.drain(1.5)
        s = sess.screen
        check("settings view opens", "Settings" in s.text() or "settings" in s.text())
        sess.resize(20, 70)
        sess.drain(2.0)
        check("settings view redraws after shrink", "theme" in s.text().lower())
        steady = s.wraps
        sess.drain(0.6)
        check("settings view: steady state does not wrap", s.wraps == steady,
              f"wraps {steady} → {s.wraps}")
        # Down ×2 → "Shimmer animation", Enter toggles it and saves the config.
        sess.write("\x1b[B\x1b[B")
        sess.drain(0.6)
        sess.write("\r")
        sess.drain(0.8)
        cfg_path = os.path.join(tmpdir, "soundclied", "config.toml")
        cfg_text = open(cfg_path, encoding="utf-8").read() if os.path.exists(cfg_path) else ""
        check("settings Enter toggles a setting and saves it",
              "shimmer = false" in cfg_text, repr(cfg_text[-160:]))
        sess.write("\r")
        sess.drain(0.8)
        cfg_text = open(cfg_path, encoding="utf-8").read() if os.path.exists(cfg_path) else ""
        check("settings Enter toggles it back", "shimmer = true" in cfg_text,
              repr(cfg_text[-160:]))
        sess.write("\x1b")
        sess.drain(1.0)
        check("Esc leaves settings for the chat", chat_inputs(sess.screen) == 1,
              f"n={chat_inputs(sess.screen)}")

        # ---- theme switch recolours the background tasks ------------------
        sess.write("/theme dracula\r")
        sess.drain(2.0)
        s = sess.screen
        check("theme command reports the switch", "theme set to dracula" in s.text(),
              repr(s.text()[-200:]))
        after_switch = sgr["dracula"]
        check("theme switch recolours the view", after_switch > 0, str(sgr))
        # Only count what is drawn after the switch from here on. Typing
        # repaints the prompt and the hint row (accent + dim): both must use
        # the new palette. (Transcript lines keep the colors they were
        # printed with, like a terminal's scrollback.)
        sgr["orange"] = 0
        sgr["old_dim"] = 0
        sgr["new_dim"] = 0
        sess.write("x")
        sess.drain(1.2)
        check("theme switch reaches the hint row",
              sgr["new_dim"] > 0 and sgr["old_dim"] == 0,
              f"new dim {sgr['new_dim']}, old dim {sgr['old_dim']}")
        check("theme switch recolours the prompt", sgr["dracula"] > after_switch,
              f"dracula SGR {after_switch} → {sgr['dracula']}")
        check("old accent no longer drawn after the switch", sgr["orange"] == 0,
              f"orange SGR {sgr['orange']}")
        sess.write("\x1b")
        sess.drain(0.4)
        cfg = os.path.join(tmpdir, "soundclied", "config.toml")
        saved = open(cfg, encoding="utf-8").read() if os.path.exists(cfg) else ""
        check("theme choice is saved", 'name = "dracula"' in saved, repr(saved[-120:]))

        # ---- the mouse ------------------------------------------------------
        sess.write("/theme soundcloud\r")
        sess.drain(1.5)
        sess.write("/help\r")
        sess.drain(1.5)
        s = sess.screen
        row = next((r for r in range(s.rows) if s.line(r).startswith("  settings ")), None)
        if row is None:
            # Views open at their top; on a short screen the settings row is
            # further down: jump to the end, then wheel back up to it.
            sess.write("\x1b[F")
            sess.drain(0.8)
            for _ in range(10):
                row = next((r for r in range(s.rows) if s.line(r).startswith("  settings ")), None)
                if row is not None:
                    break
                sess.write("\x1b[<64;10;5M")
                sess.drain(0.4)
        check("help lists /settings", row is not None, repr(s.text()[-200:]))
        if row is not None:
            click(sess, 4, row + 1)
            sess.drain(0.8)
            prompt = next((s.line(r) for r in range(s.rows) if s.line(r).startswith("│ › ")), "")
            check("clicking a help row fills the prompt", "/settings" in prompt, repr(prompt))
            sess.write("\r")
            sess.drain(1.5)
            row = next((r for r in range(s.rows) if "Shimmer animation" in s.line(r)), None)
            check("settings page opens from the prompt", row is not None)
            if row is not None:
                click(sess, 6, row + 1)
                sess.drain(0.8)
                cfg_text = open(cfg, encoding="utf-8").read() if os.path.exists(cfg) else ""
                check("clicking a settings row toggles it", "shimmer = false" in cfg_text,
                      repr(cfg_text[-160:]))
                click(sess, 6, row + 1)
                sess.drain(0.8)
            # A click outside the page closes it, like Esc.
            click(sess, 2, 1)
            sess.drain(1.0)
            check("click outside a page closes it", chat_inputs(s) == 1, f"n={chat_inputs(s)}")
        # Wheel up scrolls the transcript and offers a way back.
        sess.write("\x1b[<64;10;5M\x1b[<64;10;5M\x1b[<64;10;5M")
        sess.drain(0.8)
        check("wheel scrolls the transcript back", "more lines" in s.text(),
              repr(s.text()[-300:]))
        sess.write("\x1b[F")  # End returns to the latest output
        sess.drain(0.8)
        check("End returns to the latest output", "more lines" not in s.text())

        print()
        print(f"config dir kept for inspection: {tmpdir}")
        if failures:
            print(f"{len(failures)} check(s) failed")
            print("---- final screen ----")
            print(sess.screen.text())
            return 1
        print("all pty resize checks passed")
        return 0
    finally:
        sess.close()


if __name__ == "__main__":
    sys.exit(main())
