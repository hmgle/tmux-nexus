#!/usr/bin/env python3
"""Isolated tmux integration tests for `tnx search --json` and `tnx ctl`."""

import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys
import tempfile
import threading
import time


REPO = Path(__file__).resolve().parent.parent


def find_bin() -> str:
    env_bin = os.environ.get("TNX_BIN")
    if env_bin and os.access(env_bin, os.X_OK):
        return env_bin
    for rel in ("target/debug/tnx", "target/release/tnx"):
        candidate = REPO / rel
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return str(candidate)
    raise RuntimeError("ctl integration: build tnx first (cargo build --locked)")


class IsolatedTmux:
    def __init__(self, tmpdir: Path):
        self.tmpdir = tmpdir
        self.socket = tmpdir / "tmux.sock"
        self.stub_dir = tmpdir / "stubs"
        self.stub_dir.mkdir()
        for tool in ("fzf", "fzf-tmux"):
            stub = self.stub_dir / tool
            stub.write_text(f"#!/bin/sh\necho unexpected-{tool} >&2\nexit 99\n")
            stub.chmod(stub.stat().st_mode | stat.S_IXUSR)

        self.env = os.environ.copy()
        self.env.pop("TMUX", None)
        self.env.pop("TMUX_PANE", None)
        self.env["PATH"] = f"{self.stub_dir}:{self.env.get('PATH', '')}"
        self.env["TNX_TMUX_ARGS"] = f"-S {self.socket}"
        self.bin = find_bin()

    def tmux(self, *args: str, check: bool = True) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            ["tmux", "-S", str(self.socket), *args],
            env=self.env,
            text=True,
            capture_output=True,
            check=check,
        )

    def tnx(
        self,
        *args: str,
        input_text: str | None = None,
        pane: str | None = None,
        check: bool = True,
    ) -> subprocess.CompletedProcess[str]:
        env = self.env.copy()
        if pane is not None:
            env["TMUX"] = f"{self.socket},1,0"
            env["TMUX_PANE"] = pane
        return subprocess.run(
            [self.bin, *args],
            input=input_text,
            env=env,
            text=True,
            capture_output=True,
            check=check,
        )

    def cleanup(self) -> None:
        subprocess.run(
            ["tmux", "-S", str(self.socket), "kill-server"],
            env=self.env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            check=False,
        )


def wait_until(predicate, desc: str, timeout: float = 5.0) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if predicate():
            return
        time.sleep(0.05)
    raise AssertionError(f"timed out waiting for: {desc}")


def run_tests() -> None:
    if not shutil.which("tmux"):
        raise RuntimeError("tmux is required for ctl-integration.py")

    with tempfile.TemporaryDirectory(prefix="tnx-ctl-test-") as raw_tmp:
        tmpdir = Path(raw_tmp)
        env = IsolatedTmux(tmpdir)
        try:
            dash_program = env.stub_dir / "-dashprog"
            dash_program.write_text("#!/bin/sh\necho dash-works\nexec cat\n")
            dash_program.chmod(0o755)
            # Start isolated tmux server with one initial pane.
            env.tmux("-f", "/dev/null", "new-session", "-d", "-s", "work", "-n", "main", "sh")
            origin_pane = env.tmux("display-message", "-p", "-t", "work:main", "#{pane_id}").stdout.strip()
            assert origin_pane.startswith("%"), origin_pane

            # A linked window must not make a single sender look ambiguous.
            env.tmux("new-session", "-d", "-s", "linked", "-t", "work")
            sender = json.loads(env.tnx("ctl", "panes", "--target", origin_pane, "--json").stdout)
            assert sender["count"] == 1 and sender["panes"][0]["pane_id"] == origin_pane
            env.tmux("kill-session", "-t", "linked")

            # 1. Spawn pane in directory with '#' + role/note tags without stealing focus.
            hash_dir = tmpdir / "proj#1"
            hash_dir.mkdir()
            spawn_res = env.tnx(
                "ctl",
                "spawn",
                "--cwd",
                str(hash_dir),
                "--role",
                "worker",
                "--note",
                "unit test pane",
                "--json",
                "--",
                "sh",
                pane=origin_pane,
            )
            spawn_data = json.loads(spawn_res.stdout)
            worker_pane = spawn_data["pane_id"]
            assert worker_pane != origin_pane
            assert spawn_data["role"] == "worker"
            assert spawn_data["note"] == "unit test pane"

            active_pane = env.tmux("display-message", "-p", "-t", "work:main", "#{pane_id}").stdout.strip()
            assert active_pane == origin_pane, f"spawn stole focus: {active_pane} != {origin_pane}"

            # new-window must resolve the pane's session and preserve literal argv.
            window = json.loads(env.tnx(
                "ctl", "spawn", "--window", "--json", "--name", "new;",
                "--", "sh", "-c", 'echo "$1"; exec sh', "sh", "literal;",
                pane=origin_pane,
            ).stdout)
            assert window["session_id"] == spawn_data["session_id"]
            assert window["window_id"] != spawn_data["window_id"]
            wait_until(
                lambda: "literal;" in env.tmux("capture-pane", "-pt", window["pane_id"]).stdout,
                "literal semicolon",
            )
            assert env.tmux("display-message", "-p", "#{pane_id}").stdout.strip() == origin_pane
            env.tmux("kill-pane", "-t", window["pane_id"])

            for invalid in (("--window", "--size", "30%"), ("--name", "lost")):
                assert env.tnx("ctl", "spawn", *invalid, check=False).returncode == 2
            dash_pane = env.tnx(
                "ctl", "spawn", "--window", "--", "-dashprog", pane=origin_pane,
            ).stdout.strip()
            wait_until(
                lambda: "dash-works" in env.tmux("capture-pane", "-pt", dash_pane).stdout.splitlines(),
                "single executable starting with dash",
            )
            env.tmux("kill-pane", "-t", dash_pane)

            # Versioned Python with a flag before its script is a foreground wrapper.
            wrapper = tmpdir / "codex"
            wrapper.write_text("import time; time.sleep(30)\n")
            wrapped = env.tnx(
                "ctl", "spawn", "--window", "--", sys.executable, "-u", str(wrapper),
                pane=origin_pane,
            ).stdout.strip()
            wait_until(
                lambda: env.tnx(
                    "ctl", "send", wrapped, "--dry-run", "--expect-cmd", "codex",
                    "--match-procs", "--text", "wrapped", pane=origin_pane, check=False,
                ).returncode == 0,
                "Python foreground wrapper",
            )
            env.tmux("kill-pane", "-t", wrapped)

            # Emit OSC 7 remote path + multi-line content in worker pane.
            env.tmux(
                "send-keys",
                "-t",
                worker_pane,
                "printf '\\033]7;file://remote-dev/srv/my%%20app\\033\\\\'; "
                "printf 'line-alpha\\nERROR: boom-needle\\nline-gamma\\n'",
                "Enter",
            )
            wait_until(
                lambda: "line-gamma" in env.tmux("capture-pane", "-p", "-t", worker_pane).stdout.splitlines(),
                "worker pane output",
            )

            # Set @tnj_* hook options to verify discovery.
            env.tmux("set-option", "-p", "-t", worker_pane, "@tnj_seq", "3")
            env.tmux("set-option", "-p", "-t", worker_pane, "@tnj_agent", "codex")
            env.tmux("set-option", "-p", "-t", worker_pane, "@tnj_kind", "complete")
            env.tmux("set-option", "-p", "-t", worker_pane, "@tnj_event", "Stop")

            # 2. `tnx ctl panes --json` with filters, --procs, --tail, OSC 7, and hook state.
            panes_data = json.loads(
                env.tnx(
                    "ctl",
                    "panes",
                    "--exclude-self",
                    "--role",
                    "worker",
                    "--cwd",
                    "proj#1",
                    "--procs",
                    "--tail",
                    "5",
                    "--json",
                    pane=origin_pane,
                ).stdout
            )
            assert panes_data["self_pane"] == origin_pane
            assert panes_data["count"] == 1
            pane_info = panes_data["panes"][0]
            assert pane_info["pane_id"] == worker_pane
            assert pane_info["remote_host"] == "remote-dev"
            assert pane_info["remote_path"] == "/srv/my app"
            assert pane_info["role"] == "worker"
            assert pane_info["hook"]["seq"] == 3
            assert pane_info["hook"]["agent"] == "codex"
            assert len(pane_info["processes"]) >= 1
            assert any("ERROR: boom-needle" in line for line in pane_info["tail"])

            # 3. `tnx ctl tag` updates and clears role/note.
            tag_data = json.loads(
                env.tnx(
                    "ctl", "tag", worker_pane, "--clear-role", "--note", "renamed;\n~0A\tend;\r", "--json"
                ).stdout
            )
            assert "role" not in tag_data
            assert tag_data["note"] == "renamed;\n~0A\tend;\r"

            # 4. `tnx search --json --context 1 --exclude-self`
            search_data = json.loads(
                env.tnx(
                    "search",
                    "--json",
                    "--context",
                    "1",
                    "--exclude-self",
                    "--limit",
                    "5",
                    "boom-needle",
                    pane=origin_pane,
                ).stdout
            )
            assert search_data["total_matches"] >= 1
            hit = next(m for m in search_data["matches"] if m["text"] == "ERROR: boom-needle")
            assert hit["pane_id"] == worker_pane
            assert "line-alpha" in hit["before"]
            assert "line-gamma" in hit["after"]

            # Bound context by actual pane size even for the largest CLI value.
            wide = json.loads(env.tnx(
                "search", "--json", "-C", str(2 * sys.maxsize + 1), "--limit", "1",
                "--command", "sh", "--exclude-self", "boom-needle", pane=origin_pane,
            ).stdout)
            assert len(wide["matches"]) == 1 and wide["matches"][0]["pane_id"] == worker_pane
            assert "line-gamma" in wide["matches"][0]["after"]

            # Empty JSON search still exits 0 with valid JSON.
            empty_search = json.loads(
                env.tnx("search", "--json", "definitely-missing-xyz-999", pane=origin_pane).stdout
            )
            assert empty_search["total_matches"] == 0
            assert empty_search["matches"] == []

            # 5. `tnx ctl read` slicing, cursor incremental read, and max-bytes truncation.
            read1 = json.loads(env.tnx("ctl", "read", worker_pane, "--tail", "10", "--json").stdout)
            cursor1 = read1["cursor"]
            assert cursor1 > 0
            env.tmux("send-keys", "-t", worker_pane, "printf 'delta-row-1\\ndelta-row-2\\n'", "Enter")
            wait_until(
                lambda: "delta-row-2" in env.tmux("capture-pane", "-p", "-t", worker_pane).stdout.splitlines(),
                "delta output",
            )
            read_delta = json.loads(
                env.tnx("ctl", "read", worker_pane, "--since", str(cursor1), "--json").stdout
            )
            assert "delta-row-1" in read_delta["text"]
            assert "delta-row-2" in read_delta["text"]
            assert "line-alpha" not in read_delta["text"]

            read_cap = json.loads(
                env.tnx("ctl", "read", worker_pane, "--tail", "50", "--max-bytes", "16", "--json").stdout
            )
            assert read_cap["truncated"] is True
            assert len(read_cap["text"].encode("utf-8")) <= 16

            # 6. `tnx ctl buffers` round-trip.
            env.tnx("ctl", "buffers", "set", "tnx-test-buf;", "--text", "hello-buffer")
            buf_list = json.loads(env.tnx("ctl", "buffers", "list", "--json").stdout)
            assert any(b["name"] == "tnx-test-buf;" for b in buf_list["buffers"])
            empty_set = env.tnx(
                "ctl", "buffers", "set", "tnx-test-buf;", "--text", "", check=False,
            )
            assert empty_set.returncode != 0 and "empty" in empty_set.stderr
            buf_got = json.loads(env.tnx("ctl", "buffers", "get", "tnx-test-buf;", "--json").stdout)
            assert buf_got["content"] == "hello-buffer"
            env.tnx("ctl", "buffers", "delete", "tnx-test-buf;")

            # 7. `tnx ctl send` safety guards & delivery.
            # 7a. Refuse self-send.
            bad_self = env.tnx(
                "ctl", "send", origin_pane, "--text", "nope", pane=origin_pane, check=False
            )
            assert bad_self.returncode != 0
            assert "own pane" in bad_self.stderr

            # 7b. Refuse control characters.
            bad_ctrl = env.tnx(
                "ctl", "send", worker_pane, "--text", "bad\x1bseq", pane=origin_pane, check=False
            )
            assert bad_ctrl.returncode != 0
            assert "control characters" in bad_ctrl.stderr

            # 7c. Refuse copy-mode target.
            env.tmux("copy-mode", "-t", worker_pane)
            bad_mode = env.tnx(
                "ctl", "send", worker_pane, "--text", "echo hi", pane=origin_pane, check=False
            )
            assert bad_mode.returncode != 0
            assert "pane_in_mode=1" in bad_mode.stderr
            env.tmux("send-keys", "-t", worker_pane, "-X", "cancel")

            # 7d. Refuse synchronize-panes target.
            env.tmux("set-window-option", "-t", worker_pane, "synchronize-panes", "on")
            no_caller = env.tnx("ctl", "spawn", "--", "sh", check=False)
            assert no_caller.returncode != 0 and "synchronized input" in no_caller.stderr
            bad_sync = env.tnx(
                "ctl", "send", worker_pane, "--text", "echo hi", pane=origin_pane, check=False
            )
            assert bad_sync.returncode != 0
            assert "synchronize-panes=1" in bad_sync.stderr
            env.tmux("set-window-option", "-t", worker_pane, "synchronize-panes", "off")

            # 7e. Refuse command mismatch & bracketed paste mismatch.
            bad_cmd = env.tnx(
                "ctl",
                "send",
                worker_pane,
                "--expect-cmd",
                "codex",
                "--text",
                "hi",
                pane=origin_pane,
                check=False,
            )
            assert bad_cmd.returncode != 0

            bad_bp = env.tnx(
                "ctl",
                "send",
                worker_pane,
                "--expect-bracket-paste",
                "--text",
                "hi",
                pane=origin_pane,
                check=False,
            )
            assert bad_bp.returncode != 0
            bp_flag = env.tmux(
                "display-message", "-p", "-t", worker_pane, "#{bracket_paste_flag}"
            ).stdout.strip()
            if not bp_flag:
                # Older servers cannot report mode 2004. Explicit guards must refuse delivery.
                assert "does not report bracket_paste_flag" in bad_bp.stderr
            else:
                assert "bracketed paste is off" in bad_bp.stderr

                # 7f. Enable bracketed paste in worker pane and test dry-run + real submit.
                env.tmux("send-keys", "-t", worker_pane, "printf '\\033[?2004h'", "Enter")
                wait_until(
                    lambda: env.tmux(
                        "display-message", "-p", "-t", worker_pane, "#{bracket_paste_flag}"
                    ).stdout.strip()
                    == "1",
                    "bracketed paste enabled",
                )
                dry = json.loads(
                    env.tnx(
                        "ctl",
                        "send",
                        worker_pane,
                        "--expect-cmd",
                        "sh",
                        "--expect-bracket-paste",
                        "--submit",
                        "--dry-run",
                        "--json",
                        input_text="echo should-not-run\n",
                        pane=origin_pane,
                    ).stdout
                )
                assert dry["dry_run"] is True
                assert dry["before_hook_seq"] == 3

                # Disable bracketed paste so plain `sh` executes the pasted command cleanly.
                env.tmux("send-keys", "-t", worker_pane, "printf '\\033[?2004l'", "Enter")
                wait_until(
                    lambda: env.tmux(
                        "display-message", "-p", "-t", worker_pane, "#{bracket_paste_flag}"
                    ).stdout.strip()
                    == "0",
                    "bracketed paste disabled",
                )
            sent = json.loads(
                env.tnx(
                    "ctl",
                    "send",
                    worker_pane,
                    "--expect-cmd",
                    "sh",
                    "--no-bracketed-paste",
                    "--submit",
                    "--delay-ms",
                    "100",
                    "--json",
                    input_text="echo SENT_OK_MARKER\n",
                    pane=origin_pane,
                ).stdout
            )
            assert sent["submitted"] is True
            assert sent["dry_run"] is False

            # 8. `tnx ctl wait --until --since`
            wait_match = json.loads(
                env.tnx(
                    "ctl",
                    "wait",
                    worker_pane,
                    "--until",
                    "SENT_OK_MARKER",
                    "--since",
                    str(sent["cursor"]),
                    "--timeout",
                    "5",
                    "--json",
                ).stdout
            )
            assert wait_match["status"] == "matched"
            assert wait_match["matched"] is True

            # 9. `tnx ctl wait --hook` instant wakeup via tmux wait-for -S
            def fire_hook_complete():
                time.sleep(0.25)
                env.tmux("set-option", "-p", "-t", worker_pane, "@tnj_seq", "4")
                env.tmux("set-option", "-p", "-t", worker_pane, "@tnj_kind", "complete")
                env.tmux("set-option", "-p", "-t", worker_pane, "@tnj_event", "Stop")
                env.tmux("wait-for", "-S", f"tnj-pane-{worker_pane}")

            t = threading.Thread(target=fire_hook_complete)
            t.start()
            wait_hook = json.loads(
                env.tnx(
                    "ctl",
                    "wait",
                    worker_pane,
                    "--hook",
                    "--since-hook-seq",
                    "3",
                    "--interval-ms",
                    "4000",
                    "--timeout",
                    "5",
                    "--json",
                ).stdout
            )
            t.join()
            assert wait_hook["status"] == "hook_complete"
            assert wait_hook["hook"]["seq"] == 4
            assert wait_hook["elapsed_ms"] < 2500

            # 9b. PermissionRequest grace window -> superseded by complete
            def fire_perm_then_complete():
                time.sleep(0.15)
                env.tmux("set-option", "-p", "-t", worker_pane, "@tnj_seq", "5")
                env.tmux("set-option", "-p", "-t", worker_pane, "@tnj_kind", "attention")
                env.tmux("set-option", "-p", "-t", worker_pane, "@tnj_event", "PermissionRequest")
                env.tmux("wait-for", "-S", f"tnj-pane-{worker_pane}")
                time.sleep(0.2)
                env.tmux("set-option", "-p", "-t", worker_pane, "@tnj_seq", "6")
                env.tmux("set-option", "-p", "-t", worker_pane, "@tnj_kind", "complete")
                env.tmux("set-option", "-p", "-t", worker_pane, "@tnj_event", "Stop")
                env.tmux("wait-for", "-S", f"tnj-pane-{worker_pane}")

            t2 = threading.Thread(target=fire_perm_then_complete)
            t2.start()
            wait_grace = json.loads(
                env.tnx(
                    "ctl",
                    "wait",
                    worker_pane,
                    "--hook",
                    "--since-hook-seq",
                    "4",
                    "--permission-grace-ms",
                    "1500",
                    "--timeout",
                    "5",
                    "--json",
                ).stdout
            )
            t2.join()
            assert wait_grace["status"] == "hook_complete"
            assert wait_grace["hook"]["seq"] == 6

            # 9c. Definite attention event wakes immediately.
            def fire_ask_question():
                time.sleep(0.15)
                env.tmux("set-option", "-p", "-t", worker_pane, "@tnj_seq", "7")
                env.tmux("set-option", "-p", "-t", worker_pane, "@tnj_kind", "attention")
                env.tmux("set-option", "-p", "-t", worker_pane, "@tnj_event", "ask_question")
                env.tmux("wait-for", "-S", f"tnj-pane-{worker_pane}")

            t3 = threading.Thread(target=fire_ask_question)
            t3.start()
            wait_attn = json.loads(
                env.tnx(
                    "ctl",
                    "wait",
                    worker_pane,
                    "--hook",
                    "--since-hook-seq",
                    "6",
                    "--timeout",
                    "5",
                    "--json",
                ).stdout
            )
            t3.join()
            assert wait_attn["status"] == "attention"
            assert wait_attn["hook"]["event"] == "ask_question"

            # 10. Timeout returns exit code 1 with diagnostic JSON (including active_children).
            env.tmux("send-keys", "-t", worker_pane, "sleep 3 &", "Enter")
            time.sleep(0.2)
            background = env.tnx(
                "ctl", "send", worker_pane, "--expect-cmd", "sleep", "--match-procs",
                "--text", "hi", "--dry-run", pane=origin_pane, check=False,
            )
            assert background.returncode != 0 and "expected command" in background.stderr
            timed_out = env.tnx(
                "ctl",
                "wait",
                worker_pane,
                "--until",
                "NEVER_GOING_TO_APPEAR_999",
                "--timeout",
                "1",
                "--interval-ms",
                "100",
                "--json",
                check=False,
            )
            assert timed_out.returncode == 1, timed_out.stderr
            to_data = json.loads(timed_out.stdout)
            assert to_data["status"] == "timeout"
            assert any("sleep" in p["comm"] or "sleep" in p["args"] for p in to_data["active_children"])

            # A large poll interval must not postpone an earlier idle deadline.
            idle = json.loads(env.tnx(
                "ctl", "wait", worker_pane, "--idle", "0.1", "--timeout", "4",
                "--interval-ms", "4000", "--json",
            ).stdout)
            assert idle["status"] == "idle" and idle["elapsed_ms"] < 2000
            huge_idle = env.tnx("ctl", "wait", worker_pane, "--idle", "1e100", check=False)
            assert huge_idle.returncode == 2
            env.tnx("ctl", "wait", worker_pane, "--idle", "0", "--timeout", str(2**64 - 1))
            exited = json.loads(env.tnx(
                "ctl", "wait", window["pane_id"], "--exit", "--json",
            ).stdout)
            assert exited["status"] == "exited"
            # 11. Invalid pane ID returns exit code 2.
            bad_wait = env.tnx("ctl", "wait", "not-a-pane", "--idle", "1", check=False)
            assert bad_wait.returncode == 2

            # Losing the last pane also takes down its isolated server.
            env.tmux("kill-pane", "-t", worker_pane)
            closer = threading.Timer(0.35, env.tmux, args=("kill-pane", "-t", origin_pane))
            closer.start()
            try:
                last = env.tnx("ctl", "wait", origin_pane, "--exit", "--timeout", "3", "--json")
                assert json.loads(last.stdout)["status"] == "exited"
            finally:
                closer.join()

            print("ctl-integration.py: all assertions passed")
        finally:
            env.cleanup()


if __name__ == "__main__":
    run_tests()
