"""Exercise motion through an attached tmux client and a real terminal."""

import fcntl
import os
from pathlib import Path
import pty
import re
import select
import shlex
import struct
import subprocess
import tempfile
import termios
import time


ROOT = Path(__file__).resolve().parent.parent
BIN = Path(os.environ.get("TNX_BIN", ROOT / "target/debug/tnx"))


def check_motion():
    assert BIN.is_file(), "build tnx before running motion integration tests"
    with tempfile.TemporaryDirectory(prefix="tnx-motion-ui-") as directory:
        tmp = Path(directory)
        socket = str(tmp / "tmux.sock")
        env = {
            key: value for key, value in os.environ.items()
            if key not in ("TMUX", "TMUX_PANE") and not key.startswith("TNX_")
        }
        env.update({
            "TERM": "xterm-256color",
            "TNX_TMUX_ARGS": shlex.join(["-S", socket]),
            "TNX_BIN": str(BIN),
            "TMPDIR": directory,
            "INPUTRC": "/dev/null",
        })

        def tmux(*args):
            return subprocess.check_output(
                ["tmux", "-S", socket, *args], env=env, text=True, timeout=5,
            ).removesuffix("\n")

        fixture = tmp / "shell.bash"
        # Padding resembles a shell prompt's rendered grid and exposes
        # reflow when a zoomed pane temporarily returns to its tiled size.
        fixture.write_text(
            "PS1='                                                          prompt\\n> '\n"
            "git() { printf 'origin\\thttps://example.test/repo (fetch)\\n"
            "origin\\thttps://example.test/repo (push)\\n'; }\n"
        )
        master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 44, 160, 0, 0))
        attached = None
        terminal_output = bytearray()

        def drain(seconds=0.1):
            deadline = time.monotonic() + seconds
            while time.monotonic() < deadline:
                if select.select([master], [], [], max(0, deadline - time.monotonic()))[0]:
                    terminal_output.extend(os.read(master, 65536))

        def wait_until(predicate, description):
            for _ in range(60):
                drain(0.05)
                if predicate():
                    return
            raise AssertionError(
                f"timed out waiting for {description}\n"
                + tmux("capture-pane", "-p") + "\n"
                + tmux("show-messages")
            )

        def attach_setup():
            os.setsid()
            fcntl.ioctl(0, termios.TIOCSCTTY, 0)

        try:
            pane = tmux(
                "-f", "/dev/null", "new-session", "-d", "-x", "160", "-y", "44",
                "-P", "-F", "#{pane_id}",
                shlex.join(["bash", "--noprofile", "--rcfile", str(fixture), "-i"]),
            )
            window = tmux("display-message", "-p", "-t", pane, "#{window_id}")
            capabilities = subprocess.run(
                ["tmux", "-S", socket, "list-commands", "new-pane"], env=env,
                stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, check=False, text=True,
            )
            window_backend = capabilities.returncode == 0 and capabilities.stdout.startswith("new-pane ")
            backend = "window" if window_backend else "popup"
            assert os.environ.get("TNX_TEST_MOTION_BACKEND", backend) == backend, "wrong motion backend"
            tmux("set-hook", "-w", "-t", window, "window-layout-changed",
                 "set-option -g @tnx_test_layout_changed 1")
            tmux("set-window-option", "-t", pane, "mode-keys", "vi")
            tmux("set-window-option", "-t", pane, "scroll-on-clear", "on")
            tmux("split-window", "-v", "-d", "-t", pane, "sleep 60")
            right = tmux(
                "split-window", "-h", "-d", "-t", pane, "-P", "-F", "#{pane_id}", "sleep 60",
            )
            tmux("split-window", "-v", "-d", "-t", right, "sleep 60")
            for key, script in [("s", "motion-s.sh"), ("S", "motion-s2.sh")]:
                tmux(
                    "bind-key", key, "run-shell",
                    shlex.quote(str(ROOT / "scripts" / script))
                    + " #{client_pid} #{window_id} #{q:client_name}",
                )
            attached = subprocess.Popen(
                ["tmux", "-S", socket, "attach-session"],
                stdin=slave, stdout=slave, stderr=slave, env=env, preexec_fn=attach_setup,
            )
            drain(0.4)

            def grid():
                return tmux("capture-pane", "-p", "-t", pane)

            def metadata():
                return tmux(
                    "display-message", "-p", "-t", pane,
                    "#{history_size},#{cursor_x},#{cursor_y},#{pane_width},#{pane_height},#{window_zoomed_flag}",
                )

            for zoom in (False, True):
                if zoom:
                    tmux("resize-pane", "-Z", "-t", pane)
                for key, query in [(b"s", b"h"), (b"S", b"ht")]:
                    for choice in ("fetch", "push", "cancel"):
                        os.write(master, b"\x0c")
                        drain()
                        os.write(master, b"git remote -v\r")
                        wait_until(lambda: "(push)" in grid(), "git output")
                        drain()
                        before_grid, before_metadata = grid(), metadata()
                        rows = before_grid.split("\n")
                        expected_row = next(
                            row for row, line in enumerate(rows) if f"({choice})" in line
                        ) if choice != "cancel" else None

                        terminal_output.clear()
                        tmux("set-option", "-g", "@tnx_test_layout_changed", "0")
                        os.write(master, b"\x02" + key)
                        prompt = b"motion:" if key == b"s" else b"motion 1/2:"
                        wait_until(lambda: prompt in terminal_output, "motion prompt")
                        for index, character in enumerate(query):
                            terminal_output.clear()
                            os.write(master, bytes([character]))
                            if index + 1 < len(query):
                                wait_until(
                                    lambda: b"motion 2/2:" in terminal_output,
                                    "second motion prompt",
                                )
                        wait_until(lambda: list(tmp.glob("tnx_motion.*.json")), "motion snapshot")
                        wait_until(
                            lambda: re.search(rb"\x1b\[(?:[0-9]+;)*31m", terminal_output),
                            "red hint labels",
                        )
                        if window_backend:
                            assert tmux("display-message", "-p", "#{window_id}") != window
                            assert tmux("display-message", "-p", "#{pane_title}").startswith("tnx-motion-ready-")
                        else:
                            assert tmux("list-windows", "-F", "#{window_id}") == window
                        drain()
                        assert tmux("show-option", "-gqv", "@tnx_test_layout_changed") == "0", "opening hints changed the source layout"
                        assert grid() == before_grid, "opening hints changed the source grid"
                        assert metadata() == before_metadata, "opening hints resized or scrolled the source"

                        os.write(master, {"fetch": b"s", "push": b"a", "cancel": b"\x1b"}[choice])
                        if choice != "cancel":
                            wait_until(
                                lambda: tmux("display-message", "-p", "-t", pane, "#{pane_in_mode}") == "1",
                                "copy mode after selection",
                            )
                            actual = tmux("display-message", "-p", "-t", pane, "#{copy_cursor_x},#{copy_cursor_y}")
                            assert actual == f"8,{expected_row}", (actual, expected_row)
                            os.write(master, b"\r")
                        wait_until(
                            lambda: tmux("display-message", "-p", "-t", pane, "#{pane_in_mode}") == "0"
                            and not list(tmp.glob("tnx_motion.*.json")),
                            "motion cleanup",
                        )
                        drain()
                        assert grid() == before_grid, "leaving motion changed the source grid"
                        assert metadata() == before_metadata, "leaving motion resized or scrolled the source"
                        assert tmux("display-message", "-p", "#{window_id}") == window
                        assert tmux("list-windows", "-F", "#{window_id}") == window, "overlay window leaked"
                        assert tmux("show-option", "-gqv", "@tnx_test_layout_changed") == "0", "closing hints changed the source layout"
                        print(f"motion ({backend}): zoom={zoom}, query={query.decode()}, {choice}: passed")

            # A popup-induced shrink can discard lower primary-screen rows
            # when the cursor is at the top, even if size and zoom recover.
            # Related upstream work: https://github.com/tmux/tmux/pull/5668
            # The source is still zoomed after the cases above. Keep it idle
            # so a shell redraw cannot conceal damage from opening or closing.
            for choice in ("cancel", "select"):
                tmux(
                    "respawn-pane", "-k", "-t", pane,
                    "printf '\\033[H\\033[2JTOP\\033[42;1HBOTTOM\\033[H'; exec sleep 60",
                )
                wait_until(lambda: "BOTTOM" in grid(), "idle bottom-row fixture")
                before_grid, before_metadata = grid(), metadata()
                before_history = tmux("capture-pane", "-p", "-S", "-", "-t", pane)
                assert before_metadata.split(",")[1:3] == ["0", "0"], "fixture cursor isn't at top left"
                assert before_metadata.split(",")[-1] == "1", "fixture isn't zoomed"
                terminal_output.clear()
                tmux("set-option", "-gq", "@tnx_test_layout_changed", "0")
                os.write(master, b"\x02s")
                wait_until(lambda: b"motion:" in terminal_output, "idle fixture motion prompt")
                terminal_output.clear()
                os.write(master, b"O")
                wait_until(
                    lambda: re.search(rb"\x1b\[(?:[0-9]+;)*31m", terminal_output),
                    "idle fixture hint labels",
                )
                assert grid() == before_grid, "opening hints discarded idle source text"
                assert metadata() == before_metadata, "opening hints changed idle source metadata"
                assert tmux("capture-pane", "-p", "-S", "-", "-t", pane) == before_history
                os.write(master, b"\x1b" if choice == "cancel" else b"a")
                wait_until(
                    lambda: not list(tmp.glob("tnx_motion.*.json")),
                    "idle fixture motion cleanup",
                )
                if choice == "select":
                    assert tmux("display-message", "-p", "-t", pane, "#{copy_cursor_x},#{copy_cursor_y}") == "1,0"
                    tmux("send-keys", "-t", pane, "-X", "cancel")
                assert grid() == before_grid, "closing hints discarded idle source text"
                assert metadata() == before_metadata, "closing hints changed idle source metadata"
                assert tmux("capture-pane", "-p", "-S", "-", "-t", pane) == before_history
                assert tmux("display-message", "-p", "#{window_id}") == window
                assert tmux("list-windows", "-F", "#{window_id}") == window, "idle fixture overlay leaked"
                assert tmux("show-option", "-gqv", "@tnx_test_layout_changed") == "0", "idle fixture layout changed"
                print(f"motion ({backend}): idle zoomed bottom-row content, {choice}: passed")

            # Special characters that tmux command-prompt (%%%), CLI argument
            # parsing (trailing ';', hyphens), or whitespace trimming can mangle.
            special_single = ["~", '"', "'", "$", "\\", ";", " ", "-"]
            special_pairs = ["~a", "a~", "~~", "a;", ";;", "\\;", ",a", "--", "-h", " a", "a "]
            line_single = "".join(special_single)
            line_pairs = "Z".join(special_pairs) + "Z"
            special_file = tmp / "special.txt"
            special_file.write_text(f"{line_single}\n{line_single}\n{line_pairs}\n{line_pairs}\n")
            tmux(
                "respawn-pane", "-k", "-t", pane,
                f"cat {shlex.quote(str(special_file))}; exec sleep 60",
            )
            wait_until(lambda: line_pairs in grid(), "special-character motion fixture")
            for key, queries in [(b"s", special_single), (b"S", special_pairs)]:
                for query in queries:
                    wait_until(
                        lambda: tmux("display-message", "-p", "-t", pane, "#{pane_in_mode}") == "0"
                        and tmux("display-message", "-p", "#{window_id}") == window
                        and not list(tmp.glob("tnx_motion.*.json")),
                        f"clean state before {query!r}",
                    )
                    terminal_output.clear()
                    os.write(master, b"\x02" + key)
                    prompt = b"motion:" if key == b"s" else b"motion 1/2:"
                    wait_until(lambda: prompt in terminal_output, f"prompt for {query!r}")
                    for index, character in enumerate(query):
                        terminal_output.clear()
                        os.write(master, character.encode("utf-8"))
                        if index + 1 < len(query):
                            wait_until(
                                lambda: b"motion 2/2:" in terminal_output,
                                f"second prompt for {query!r}",
                            )
                    wait_until(
                        lambda: re.search(rb"\x1b\[(?:[0-9]+;)*31m", terminal_output),
                        f"hint labels for {query!r}",
                    )
                    os.write(master, b"a")
                    wait_until(
                        lambda: tmux("display-message", "-p", "-t", pane, "#{pane_in_mode}") == "1",
                        f"copy mode after selecting {query!r}",
                    )
                    x, y = map(
                        int,
                        tmux("display-message", "-p", "-t", pane, "#{copy_cursor_x},#{copy_cursor_y}").split(","),
                    )
                    rows = grid().split("\n")
                    landed = rows[y][x:x + len(query)]
                    assert landed == query, f"query {query!r} landed on {landed!r} at ({x},{y})"
                    tmux("send-keys", "-t", pane, "-X", "cancel")
            print(f"motion ({backend}): special characters (s & s2): passed")
        finally:
            subprocess.run(
                ["tmux", "-S", socket, "kill-server"], env=env,
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=5,
            )
            if attached is not None:
                attached.wait(timeout=5)
            os.close(master)
            os.close(slave)


if __name__ == "__main__":
    check_motion()
