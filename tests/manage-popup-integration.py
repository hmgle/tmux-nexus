"""Exercise and time native popup picker flows through an isolated attached tmux client."""

import fcntl
import json
import math
import os
import pty
import select
import shlex
import shutil
import statistics
import struct
import subprocess
import tempfile
import termios
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BIN = Path(os.environ.get("TNX_BIN", ROOT / "target/debug/tnx")).resolve()
LAUNCHER = Path(os.environ.get("TNX_TEST_LAUNCHER", ROOT / "tnx")).resolve()
LAUNCH_MODE = os.environ.get("TNX_TEST_LAUNCH_MODE", "direct")
if LAUNCH_MODE not in ("direct", "normal", "override"):
    raise ValueError("TNX_TEST_LAUNCH_MODE must be direct, normal, or override")
SAMPLES = int(os.environ.get("TNX_TEST_SAMPLES", "3"))
PANES = int(os.environ.get("TNX_TEST_PANES", "2"))
if SAMPLES < 1 or PANES < 2:
    raise ValueError("use at least one sample and two panes")

with tempfile.TemporaryDirectory(prefix="tnx-manager-ui-") as directory:
    tmp = Path(directory)
    socket = str(tmp / "tmux socket's.sock")
    env = {
        k: v
        for k, v in os.environ.items()
        if k not in ("TMUX", "TMUX_PANE") and not k.startswith(("TNX_", "FZF_"))
    }
    env.update(
        TERM="xterm-256color",
        SHELL="/bin/sh",
        TNX_TMUX_ARGS=shlex.join(["-S", socket]),
        TMPDIR=directory,
    )
    # Failing stubs prove zero dependency on fzf or fzf-tmux.
    tools = tmp / "bin"
    tools.mkdir()
    for tool in ("fzf", "fzf-tmux"):
        stub = tools / tool
        stub.write_text(f"#!/bin/sh\necho unexpected-{tool} >&2\nexit 99\n")
        stub.chmod(0o755)
    env["PATH"] = str(tools) + os.pathsep + env["PATH"]

    def tmux(*args):
        return subprocess.check_output(
            ["tmux", "-S", socket, *args], env=env, text=True, timeout=5
        ).rstrip("\n")

    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 44, 160, 0, 0))
    output = bytearray()
    attached = None

    def drain(seconds=0.02):
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            if select.select([master], [], [], max(0, deadline - time.monotonic()))[0]:
                output.extend(os.read(master, 65536))

    def wait(predicate, description):
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            if predicate():
                return
            drain(0.003)
        raise AssertionError(
            f"timeout: {description}\n{bytes(output)[-1500:]!r}\n{tmux('show-messages')}"
        )

    def attach_setup():
        os.setsid()
        fcntl.ioctl(0, termios.TIOCSCTTY, 0)

    try:
        origin = tmux(
            "-f",
            "/dev/null",
            "new-session",
            "-d",
            "-x",
            "160",
            "-y",
            "44",
            "-s",
            "manager",
            "-P",
            "-F",
            "#{pane_id}",
            "printf '\\033[40;1HPREVIEW_MANAGER_ORIGIN'; sleep 120",
        )
        target = tmux(
            "new-window",
            "-d",
            "-P",
            "-F",
            "#{pane_id}",
            "printf '\\033[40;1HPREVIEW_MANAGER_TARGET'; sleep 120",
        )
        for _ in range(2, PANES):
            tmux("new-window", "-d", "sleep 120")

        tmux("set-option", "-g", "@tmux_nexus_manager_popup_width", "86%")
        tmux("set-option", "-g", "@tmux_nexus_manager_popup_height", "58%")
        tmux(
            "set-option",
            "-g",
            "@tmux_nexus_manager_preview_width",
            os.environ.get("TNX_TEST_PREVIEW_WIDTH", "50%"),
        )
        tmux(
            "set-option",
            "-g",
            "@tmux_nexus_manager_pane_format",
            "#{b:pane_current_path} #{=/-26/...:#{d:pane_current_path}} [#{pane_current_command}]",
        )
        done = tmp / "done"
        errors = tmp / "errors"

        def bind_picker(category, action):
            if LAUNCH_MODE == "direct":
                # Direct tmux display-popup -E binding (fastest path, matches tmux_nexus.tmux).
                tmux(
                    "bind-key",
                    "f",
                    "set-option",
                    "-gqF",
                    "@tnx_origin_pane",
                    "#{pane_id}",
                    r"\;",
                    "display-popup",
                    "-E",
                    "-w",
                    "86%",
                    "-h",
                    "58%",
                    "env",
                    "BASH_FUNC_tnx_test%%=() { :; }",
                    str(BIN),
                    "manage",
                    category,
                    action,
                    "--in-popup",
                )
            else:
                launch_env = ["env", "BASH_FUNC_tnx_test%%=() { :; }"]
                if LAUNCH_MODE == "override":
                    launch_env.append(f"TNX_BIN={BIN}")
                command = shlex.join(
                    launch_env + [str(LAUNCHER), "manage", category, action]
                )
                tmux(
                    "bind-key",
                    "f",
                    "run-shell",
                    "-b",
                    f"{command} 2>{shlex.quote(str(errors))}; touch {shlex.quote(str(done))}",
                )

        def server_has_popup_child(server_pid):
            proc = Path("/proc")
            if not proc.is_dir():
                return False
            for entry in proc.iterdir():
                if not entry.name.isdigit():
                    continue
                try:
                    stat = (entry / "stat").read_text()
                    rparen = stat.rfind(")")
                    if rparen == -1:
                        continue
                    comm = stat[stat.find("(") + 1 : rparen]
                    ppid = stat[rparen + 2 :].split()[1]
                    if ppid == server_pid and comm in ("tnx", "env"):
                        return True
                except OSError:
                    continue
            return False

        server_pid = tmux("display-message", "-p", "#{pid}")

        def wait_closed(expected_pane=None):
            if LAUNCH_MODE == "direct":
                if expected_pane is not None:
                    wait(
                        lambda: tmux("display-message", "-p", "#{pane_id}") == expected_pane
                        and not server_has_popup_child(server_pid),
                        "popup close",
                    )
                else:
                    wait(
                        lambda: not server_has_popup_child(server_pid),
                        "popup exit",
                    )
            else:
                wait(done.exists, "popup completion")
                assert not errors.read_text(), errors.read_text()

        bind_picker("pane", "switch")
        attached = subprocess.Popen(
            ["tmux", "-S", socket, "attach-session", "-t", "manager"],
            stdin=slave,
            stdout=slave,
            stderr=slave,
            env=env,
            preexec_fn=attach_setup,  # noqa: PLW1509
        )
        drain(0.3)

        times_prompt = []
        times_preview = []
        for _ in range(SAMPLES):
            done.unlink(missing_ok=True)
            output.clear()
            start = time.monotonic()
            os.write(master, b"\x02f")
            wait(lambda: b"pane>" in output, "pane picker")
            times_prompt.append((time.monotonic() - start) * 1000)
            wait(lambda: b"PREVIEW_MANAGER_TARGET" in output, "pane preview")
            times_preview.append((time.monotonic() - start) * 1000)
            os.write(master, b"\x1b")
            wait_closed(origin)
            assert tmux("display-message", "-p", "#{pane_id}") == origin
            drain(0.02)

        # Fragmented CSI (ESC [ followed later by B) and fragmented UTF-8 must NOT
        # exit the picker as Esc or corrupt characters.
        done.unlink(missing_ok=True)
        output.clear()
        os.write(master, b"\x02f")
        wait(lambda: b"PREVIEW_MANAGER_TARGET" in output, "preview before fragmented input")
        # Split Down arrow across two writes with an 80 ms gap (> 50 ms seq wait).
        os.write(master, b"\x1b[")
        time.sleep(0.08)
        os.write(master, b"B")
        drain(0.05)
        # Split Up arrow to return to the target row, proving the picker stayed open.
        os.write(master, b"\x1b")
        time.sleep(0.005)
        os.write(master, b"[A")
        drain(0.05)
        # Ctrl-j (0x0a) and Ctrl-k (0x0b) must move selection down/up, never act as Enter.
        os.write(master, b"\x0a")
        drain(0.05)
        os.write(master, b"\x0b")
        drain(0.05)
        assert tmux("display-message", "-p", "#{pane_id}") != target, (
            "Ctrl-j unexpectedly accepted selection"
        )
        # Split 3-byte UTF-8 ('中') across writes, verify it appears in the query, then clear.
        utf8_bytes = "中".encode("utf-8")
        output.clear()
        os.write(master, utf8_bytes[:1])
        time.sleep(0.02)
        os.write(master, utf8_bytes[1:2])
        time.sleep(0.02)
        os.write(master, utf8_bytes[2:])
        wait(lambda: utf8_bytes in output, "fragmented utf-8 character in prompt")
        os.write(master, b"\x15")  # Ctrl-U clears query
        wait(lambda: b"PREVIEW_MANAGER_TARGET" in output, "preview restored after clear")
        os.write(master, b"\r")
        wait_closed(target)
        assert tmux("display-message", "-p", "#{pane_id}") == target

        def check_preview(category, action, marker):
            bind_picker(category, action)
            done.unlink(missing_ok=True)
            output.clear()
            os.write(master, b"\x02f")
            wait(lambda: marker in output, category + " preview")
            os.write(master, b"\x1b")
            wait_closed(target)
            assert tmux("display-message", "-p", "#{pane_id}") == target
            drain(0.02)

        check_preview("window", "switch", b"PREVIEW_MANAGER_ORIGIN")
        tmux(
            "new-session",
            "-d",
            "-s",
            "other-session",
            "printf '\\033[40;1HPREVIEW_MANAGER_SESSION'; sleep 120",
        )
        check_preview("session", "switch", b"PREVIEW_MANAGER_SESSION")

        injected = tmp / "injected"
        prefix = "buffer summary " + "x" * 512 + "\n"
        marker = "PREVIEW_MANAGER_BUFFER"
        for buffer_name in [" buffer ", f" buffer 'quote' $(touch {injected}) "]:
            decoy_name = buffer_name.strip()
            tmux("set-buffer", "-b", decoy_name, prefix + "WRONG_BUFFER_PREVIEW")
            tmux("set-buffer", "-b", buffer_name, prefix + marker)
            assert marker not in tmux("list-buffers", "-F", "#{buffer_sample}"), (
                "preview marker must not appear in the list summary"
            )
            check_preview("clipboard", "buffer", marker.encode())
            assert not injected.exists(), (
                "preview interpreted the buffer name as shell code"
            )
            tmux("delete-buffer", "-b", buffer_name)
            tmux("delete-buffer", "-b", decoy_name)

        # Verify native history search popup with in-memory preview & jump (zero fzf).
        tmux(
            "bind-key",
            "g",
            "set-option",
            "-gqF",
            "@tnx_origin_pane",
            "#{pane_id}",
            r"\;",
            "display-popup",
            "-E",
            "-w",
            "80%",
            "-h",
            "60%",
            str(BIN),
            "search",
            "--in-popup",
        )
        output.clear()
        os.write(master, b"\x02g")
        wait(lambda: b"history>" in output, "history search picker")
        wait(lambda: b">    40 " in output, "history search initial in-memory preview")
        output.clear()
        os.write(master, b"PREVIEW_MANAGER_ORIGIN")
        wait(lambda: b"1/3" in output, "history search filter match")
        os.write(master, b"\r")
        wait(
            lambda: tmux("display-message", "-p", "-t", origin, "#{pane_in_mode}") == "1",
            "history search jump to origin pane",
        )
        tmux("send-keys", "-t", origin, "-X", "cancel")

        # Regression: switching to or jumping into another pane in the SAME window
        # (both unzoomed and zoomed) must activate the target pane after the popup
        # closes, even on tmux builds where display-popup creates a modal floating pane.
        sleep_bin = shutil.which("sleep")
        assert sleep_bin is not None, "sleep executable not found"
        fake_nvim = tools / "nvim"
        fake_nvim.symlink_to(sleep_bin)
        tmux("select-window", "-t", origin)
        tmux("select-pane", "-t", origin)
        sibling = tmux(
            "split-window",
            "-d",
            "-t",
            origin,
            "-P",
            "-F",
            "#{pane_id}",
            f"printf '\\033[10;1HPREVIEW_MANAGER_SIBLING'; exec {shlex.quote(str(fake_nvim))} 120",
        )
        wait(
            lambda: tmux("display-message", "-p", "-t", sibling, "#{pane_current_command}") == "nvim"
            and "PREVIEW_MANAGER_SIBLING" in tmux("capture-pane", "-p", "-t", sibling),
            "same-window nvim sibling pane ready",
        )
        assert tmux("display-message", "-p", "-t", origin, "#{window_id}") == tmux(
            "display-message", "-p", "-t", sibling, "#{window_id}"
        )

        bind_picker("pane", "switch")
        for zoomed in (False, True):
            tmux("select-window", "-t", origin)
            tmux("select-pane", "-t", origin)
            if zoomed:
                tmux("resize-pane", "-Z", "-t", origin)
                assert tmux("display-message", "-p", "-t", origin, "#{window_zoomed_flag}") == "1"
            done.unlink(missing_ok=True)
            output.clear()
            os.write(master, b"\x02f")
            wait(lambda: b"pane>" in output, f"same-window pane picker (zoomed={zoomed})")
            os.write(master, b"[nvim]")
            wait(
                lambda: b"PREVIEW_MANAGER_SIBLING" in output,
                f"same-window [nvim] preview (zoomed={zoomed})",
            )
            os.write(master, b"\r")
            wait_closed(sibling)
            assert tmux("display-message", "-p", "#{pane_id}") == sibling, (
                f"same-window [nvim] switch stayed on wrong pane (zoomed={zoomed})"
            )
            assert tmux("display-message", "-p", "#{window_zoomed_flag}") == "0"
            drain(0.02)

        for zoomed in (False, True):
            tmux("select-window", "-t", origin)
            tmux("select-pane", "-t", origin)
            if zoomed:
                tmux("resize-pane", "-Z", "-t", origin)
                assert tmux("display-message", "-p", "-t", origin, "#{window_zoomed_flag}") == "1"
            output.clear()
            os.write(master, b"\x02g")
            wait(lambda: b"history>" in output, f"same-window history picker (zoomed={zoomed})")
            output.clear()
            os.write(master, b"PREVIEW_MANAGER_SIBLING")
            wait(
                lambda: b"1/" in output and b"PREVIEW_MANAGER_SIBLING" in output,
                f"same-window history filter (zoomed={zoomed})",
            )
            os.write(master, b"\r")
            wait(
                lambda: tmux("display-message", "-p", "#{pane_id}") == sibling
                and tmux("display-message", "-p", "-t", sibling, "#{pane_in_mode}") == "1",
                f"same-window history jump to sibling (zoomed={zoomed})",
            )
            assert tmux("display-message", "-p", "#{window_zoomed_flag}") == "0"
            tmux("send-keys", "-t", sibling, "-X", "cancel")
            drain(0.02)

        p95 = sorted(times_prompt)[math.ceil(len(times_prompt) * 0.95) - 1]
        p95_prev = sorted(times_preview)[math.ceil(len(times_preview) * 0.95) - 1]
        result = {
            "mode": LAUNCH_MODE,
            "launcher": str(LAUNCHER),
            "override_binary": str(BIN),
            "panes": PANES,
            "sample_count": SAMPLES,
            "samples_ms": times_prompt,
            "preview_samples_ms": times_preview,
            "first_ms": times_prompt[0],
            "median_ms": statistics.median(times_prompt),
            "p95_nearest_rank_ms": p95,
            "max_ms": max(times_prompt),
            "preview_median_ms": statistics.median(times_preview),
            "preview_p95_ms": p95_prev,
            "tmux_version": tmux("-V"),
        }
        if destination := os.environ.get("TNX_TEST_RESULTS"):
            Path(destination).write_text(json.dumps(result, indent=2) + "\n")
        print(
            f"{LAUNCH_MODE}: {PANES} panes, {SAMPLES} samples; "
            f"prompt first {times_prompt[0]:.1f} ms; med {statistics.median(times_prompt):.1f} ms; "
            f"p95 {p95:.1f} ms; max {max(times_prompt):.1f} ms | "
            f"preview med {statistics.median(times_preview):.1f} ms; p95 {p95_prev:.1f} ms"
        )
    finally:
        subprocess.run(
            ["tmux", "-S", socket, "kill-server"],
            check=False,
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=5,
        )
        os.close(master)
        os.close(slave)
        if attached:
            try:
                attached.wait(timeout=5)
            except subprocess.TimeoutExpired:
                attached.terminate()
                attached.wait(timeout=5)
