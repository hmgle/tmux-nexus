#!/usr/bin/env bash

set -euo pipefail
unset TMUX TMUX_PANE

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="${TNX_BIN:-$ROOT/target/debug/tnx}"
[ -x "$BIN" ] || { echo "tmux integration: build tnx first" >&2; exit 1; }

SOCKET="tnx-integration-$$-$RANDOM"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/tnx-integration.XXXXXX")"
cleanup() {
    tmux -L "$SOCKET" kill-server >/dev/null 2>&1 || true
    rm -rf "$TMP"
}
trap cleanup EXIT

wait_for_text() {
    local pane="$1"
    local needle="$2"
    local remaining=100
    while [ "$remaining" -gt 0 ]; do
        if tmux -L "$SOCKET" capture-pane -p -J -S - -t "$pane" 2>/dev/null |
            grep -Fq "$needle"; then
            return 0
        fi
        sleep 0.02
        remaining=$((remaining - 1))
    done
    echo "tmux integration: pane $pane did not contain '$needle'" >&2
    return 1
}

assert_eq() {
    local actual="$1"
    local expected="$2"
    local description="$3"
    if [ "$actual" != "$expected" ]; then
        echo "tmux integration: $description: expected '$expected', got '$actual'" >&2
        return 1
    fi
}

assert_gt() {
    local actual="$1"
    local expected="$2"
    local description="$3"
    if [ "$actual" -le "$expected" ]; then
        echo "tmux integration: $description: expected $actual > $expected" >&2
        return 1
    fi
}

assert_le() {
    local actual="$1"
    local expected="$2"
    local description="$3"
    if [ "$actual" -gt "$expected" ]; then
        echo "tmux integration: $description: expected $actual <= $expected" >&2
        return 1
    fi
}

assert_num_eq() {
    local actual="$1"
    local expected="$2"
    local description="$3"
    if [ "$actual" -ne "$expected" ]; then
        echo "tmux integration: $description: expected $expected, got $actual" >&2
        return 1
    fi
}

assert_prefix() {
    local actual="$1"
    local expected="$2"
    local description="$3"
    case "$actual" in
        "$expected"*) ;;
        *)
            echo "tmux integration: $description: expected '$expected' prefix, got '$actual'" >&2
            return 1
            ;;
    esac
}

# tmux 3.7 added the capture flags that let the index keep a physical grid
# coordinate for each joined wrapped line. Without them jumps fall back to
# copy-mode text search, which cannot tell repeated lines apart or stop a
# prefix from matching a longer line, so the assertions that pin down an exact
# position only hold from 3.7 on.
tmux_version="$(tmux -V | grep -oE '[0-9]+\.[0-9]+' | head -n 1)"
if [ "$(printf '%s\n3.7\n' "$tmux_version" | sort -V | head -n 1)" = "3.7" ]; then
    exact_jumps=1
else
    exact_jumps=0
    echo "tmux integration: tmux $tmux_version predates capture flags," \
        "skipping exact-position assertions"
fi

pane="$(tmux -L "$SOCKET" -f /dev/null new-session -d -x 50 -y 8 -s review \
    -P -F '#{pane_id}' \
    "bash -c 'for i in \$(seq 1 40); do case \"\$i\" in 5|36|40) echo DUPLICATE ;; 20) echo \"-rw-r--r-- query_test.go\" ;; *) echo hist-\$i ;; esac; done; echo visible-a; echo DUPLICATE; echo visible-z; sleep 60'")"
wait_for_text "$pane" visible-z
history_size="$(tmux -L "$SOCKET" display-message -p -t "$pane" '#{history_size}')"

visible_capture="$(TNX_TMUX_ARGS="-L $SOCKET" "$BIN" capture --scope pane --no-history -t "$pane")"
record="$(printf '%s\n' "$visible_capture" | awk -F '\t' '$6 == "DUPLICATE" { record = $0 } END { print record }')"
line_no="$(printf '%s\n' "$record" | awk -F '\t' '{print $5}')"
assert_gt "$line_no" "$history_size" "visible line is outside scrollback"
TNX_TMUX_ARGS="-L $SOCKET" "$BIN" action --action jump --record "$record"
scroll_position="$(tmux -L "$SOCKET" display-message -p -t "$pane" '#{scroll_position}')"
if [ "$exact_jumps" -eq 1 ]; then
    assert_num_eq "$scroll_position" 2 "jump scroll position"
fi
tmux -L "$SOCKET" send-keys -t "$pane" -X cancel

full_capture="$(TNX_TMUX_ARGS="-L $SOCKET" "$BIN" capture --scope pane -t "$pane")"
hyphen_record="$(printf '%s\n' "$full_capture" |
    awk -F '\t' '$6 == "-rw-r--r-- query_test.go" { print; exit }')"
other_pane="$(tmux -L "$SOCKET" new-window -d -t review: -P -F '#{pane_id}' 'sleep 60')"
tmux -L "$SOCKET" select-window -t "$other_pane"
TNX_TMUX_ARGS="-L $SOCKET" "$BIN" action --action jump --record "$hyphen_record"
cursor_line="$(tmux -L "$SOCKET" display-message -p -t "$pane" '#{copy_cursor_line}')"
assert_eq "$cursor_line" "-rw-r--r-- query_test.go" "leading-hyphen jump target"
window_active="$(tmux -L "$SOCKET" display-message -p -t "$pane" '#{window_active}')"
assert_num_eq "$window_active" 1 "cross-window jump activates target window"
tmux -L "$SOCKET" send-keys -t "$pane" -X cancel

top_record="$(printf '%s\n' "$full_capture" | awk -F '\t' '$5 == 5 { print; exit }')"
TNX_TMUX_ARGS="-L $SOCKET" "$BIN" action --action jump --record "$top_record"
top_cursor="$(tmux -L "$SOCKET" display-message -p -t "$pane" '#{copy_cursor_line}')"
assert_eq "$top_cursor" DUPLICATE "top-of-history jump target"
tmux -L "$SOCKET" send-keys -t "$pane" -X cancel

bottom_record="$(TNX_TMUX_ARGS="-L $SOCKET" TNX_SKIP_BLANK=0 "$BIN" capture \
    --scope pane --no-history -t "$pane" | tail -n 1)"
TNX_TMUX_ARGS="-L $SOCKET" TNX_SKIP_BLANK=0 "$BIN" action --action jump \
    --record "$bottom_record"
bottom_scroll="$(tmux -L "$SOCKET" display-message -p -t "$pane" '#{scroll_position}')"
bottom_cursor="$(tmux -L "$SOCKET" display-message -p -t "$pane" '#{copy_cursor_y}')"
if [ "$exact_jumps" -eq 1 ]; then
    assert_num_eq "$bottom_scroll" 0 "bottom-line jump position"
    assert_num_eq "$bottom_cursor" 7 "bottom-line jump cursor row"
fi
tmux -L "$SOCKET" send-keys -t "$pane" -X cancel

# tmux only scrolls for `goto-line`; it leaves the cursor on the row the pane
# was using, so a pane whose cursor sits above the last row must still land
# exactly. The escape moves the cursor without disturbing the scrollback.
raised_command="for i in \$(seq 1 100); do echo raised-\$i; done; printf '\\033[3;1H'; sleep 60"
raised_pane="$(tmux -L "$SOCKET" new-session -d -x 40 -y 8 -s raised -P -F '#{pane_id}' \
    bash -c "$raised_command")"
wait_for_text "$raised_pane" raised-100
raised_cursor_y="$(tmux -L "$SOCKET" display-message -p -t "$raised_pane" '#{cursor_y}')"
assert_num_eq "$raised_cursor_y" 2 "raised pane cursor row"
raised_capture="$(TNX_TMUX_ARGS="-L $SOCKET" "$BIN" capture --scope pane -t "$raised_pane")"
for raised_target in raised-1 raised-50 raised-96 raised-100; do
    raised_record="$(printf '%s\n' "$raised_capture" |
        awk -F '\t' -v want="$raised_target" '$6 == want { print; exit }')"
    TNX_TMUX_ARGS="-L $SOCKET" "$BIN" action --action jump --record "$raised_record"
    raised_line="$(tmux -L "$SOCKET" display-message -p -t "$raised_pane" '#{copy_cursor_line}')"
    if [ "$exact_jumps" -eq 1 ]; then
        assert_eq "$raised_line" "$raised_target" "raised-cursor jump target $raised_target"
    fi
    tmux -L "$SOCKET" send-keys -t "$raised_pane" -X cancel
done

colon_pane="$(tmux -L "$SOCKET" new-session -d -x 40 -y 8 -s 'foo:bar' -P -F '#{pane_id}' \
    "bash -c 'echo colon-target; sleep 60'")"
wait_for_text "$colon_pane" colon-target
colon_record="$(TNX_TMUX_ARGS="-L $SOCKET" "$BIN" capture --scope pane --no-history -t "$colon_pane" |
    awk -F '\t' '$6 == "colon-target" { print; exit }')"
TNX_TMUX_ARGS="-L $SOCKET" "$BIN" action --action jump --record "$colon_record"
colon_cursor="$(tmux -L "$SOCKET" display-message -p -t "$colon_pane" '#{copy_cursor_line}')"
if [ "$exact_jumps" -eq 1 ]; then
    assert_eq "$colon_cursor" colon-target "colon session jump target"
else
    # The text fallback leaves copy mode's search status on the cursor line, so
    # only the routing to the colon-named session can be checked here.
    assert_prefix "$colon_cursor" colon-target "colon session jump target"
fi
tmux -L "$SOCKET" send-keys -t "$colon_pane" -X cancel

limited_capture="$(TNX_TMUX_ARGS="-L $SOCKET" "$BIN" capture --scope pane \
    --history-lines 5 -t "$pane")"
first_line="$(printf '%s\n' "$limited_capture" | awk -F '\t' 'NR == 1 {print $5}')"
expected_first=$((history_size - 5 + 1))
assert_num_eq "$first_line" "$expected_first" "limited capture first line"

wrapped_command="printf '%b' 'before\\n012345678901234567890123456789-IN-A-NARROW-PANE\\nafter-wrap-b\\nend\\n'; sleep 60"
wrapped_pane="$(tmux -L "$SOCKET" new-session -d -x 30 -y 8 -s wrapped -P -F '#{pane_id}' \
    bash -c "$wrapped_command")"
wait_for_text "$wrapped_pane" after-wrap-b
wrapped_result="$(TNX_TMUX_ARGS="-L $SOCKET" "$BIN" search --scope pane -t "$wrapped_pane" \
    --print NARROW-PANE)"
assert_eq "$wrapped_result" "012345678901234567890123456789-IN-A-NARROW-PANE" \
    "joined wrapped-line search result"
wrapped_capture="$(TNX_TMUX_ARGS="-L $SOCKET" "$BIN" capture --scope pane --no-history \
    -t "$wrapped_pane")"
wrapped_record="$(printf '%s\n' "$wrapped_capture" |
    awk -F '\t' '$6 == "after-wrap-b" { print; exit }')"
TNX_TMUX_ARGS="-L $SOCKET" "$BIN" action --action jump --record "$wrapped_record"
wrapped_cursor="$(tmux -L "$SOCKET" display-message -p -t "$wrapped_pane" '#{copy_cursor_line}')"
assert_eq "$wrapped_cursor" after-wrap-b "wrapped-line jump target"
tmux -L "$SOCKET" send-keys -t "$wrapped_pane" -X cancel

# A wrap boundary can land on trailing spaces, which become interior spaces once
# the segments are joined.
padded_command="printf '%b' 'aaaaaaaaaaaaaaa     bbb\\n'; sleep 60"
padded_pane="$(tmux -L "$SOCKET" new-session -d -x 20 -y 6 -s padded -P -F '#{pane_id}' \
    bash -c "$padded_command")"
wait_for_text "$padded_pane" bbb
padded_result="$(TNX_TMUX_ARGS="-L $SOCKET" "$BIN" search --scope pane -t "$padded_pane" \
    --print 'aaaaaaaaaaaaaaa     bbb')"
assert_eq "$padded_result" "aaaaaaaaaaaaaaa     bbb" "wrap boundary keeps trailing spaces"

mkdir -p "$TMP/fake-bin"
cat > "$TMP/fake-bin/tmux" <<'EOF'
#!/usr/bin/env bash
case "${1:-}" in
    show-options) exit 0 ;;
    list-panes)
        printf 'review\t0\t0\t%%9\tsleep\t0\tmain\n'
        ;;
    capture-pane)
        echo "can't find pane: %9" >&2
        exit 1
        ;;
    *) exit 0 ;;
esac
EOF
chmod +x "$TMP/fake-bin/tmux"
if failure="$(PATH="$TMP/fake-bin:$PATH" "$BIN" search --print needle 2>&1)"; then
    echo "tmux integration: disappearing pane unexpectedly succeeded" >&2
    exit 1
fi
if ! printf '%s\n' "$failure" | grep -Fq 'failed to capture pane %9'; then
    echo "tmux integration: disappearing pane error was: $failure" >&2
    exit 1
fi

# Exercise prompt_query bindings end to end through an attached tmux client.
python3 - "$ROOT" "$BIN" "$TMP" <<'PY'
import fcntl
import os
from pathlib import Path
import pty
import select
import shlex
import shutil
import struct
import subprocess
import sys
import termios
import time

root = Path(sys.argv[1])
bin_path = Path(sys.argv[2])
tmp = Path(sys.argv[3]) / "prompt-query"
tmp.mkdir()
sock = str(tmp / "tmux.sock")
real_tmux = shutil.which("tmux")

fake_bin = tmp / "bin"
fake_bin.mkdir()
log_file = tmp / "fzf-input.txt"
fake_fzf = fake_bin / "fzf"
fake_fzf.write_text(
    "#!/usr/bin/env bash\n"
    f"cat > {shlex.quote(str(log_file))}\n"
    "printf 'enter\\n'\n"
    f"head -n 1 {shlex.quote(str(log_file))}\n"
)
fake_fzf.chmod(0o755)
fake_fzf_tmux = fake_bin / "fzf-tmux"
fake_fzf_tmux.write_text(fake_fzf.read_text())
fake_fzf_tmux.chmod(0o755)

env = {
    k: v for k, v in os.environ.items()
    if k not in ("TMUX", "TMUX_PANE") and not k.startswith("TNX_")
}
env.update({
    "TERM": "xterm-256color",
    "PATH": f"{fake_bin}:{env['PATH']}",
    "TNX_BIN": str(bin_path),
})

def tmux(*args):
    return subprocess.check_output(
        [real_tmux, "-S", sock, *args], env=env, text=True, timeout=5,
    ).removesuffix("\n")

query = "~\"'$;\\needle"
pane_line = f"pane-only {query}"
other_line = f"other-only {query}"
pane_file = tmp / "pane.txt"
other_file = tmp / "other.txt"
pane_file.write_text(f"noise line\n{pane_line}\n")
other_file.write_text(f"other noise\n{other_line}\n")

master, slave = pty.openpty()
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 100, 0, 0))
attached = None
output = bytearray()

def drain(sec=0.04):
    end = time.monotonic() + sec
    while time.monotonic() < end:
        if select.select([master], [], [], max(0, end - time.monotonic()))[0]:
            output.extend(os.read(master, 65536))

def wait_until(predicate, desc):
    for _ in range(60):
        drain(0.04)
        if predicate():
            return
    raise AssertionError(f"prompt_query test timed out waiting for {desc}\n{tmux('show-messages')}")

def setup():
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)

try:
    pane = tmux(
        "-f", "/dev/null", "new-session", "-d", "-x", "100", "-y", "24",
        "-P", "-F", "#{pane_id}",
        f"cat {shlex.quote(str(pane_file))}; exec sleep 60",
    )
    other = tmux(
        "new-window", "-d", "-P", "-F", "#{pane_id}",
        f"cat {shlex.quote(str(other_file))}; exec sleep 60",
    )
    wait_until(lambda: pane_line in tmux("capture-pane", "-p", "-t", pane), "pane fixture")
    wait_until(lambda: other_line in tmux("capture-pane", "-p", "-t", other), "other fixture")

    tmux("set-environment", "-g", "PATH", env["PATH"])
    tmux("set-environment", "-g", "TNX_BIN", str(bin_path))
    tmux("set-option", "-g", "@tmux_nexus_prompt_query", "1")
    tmux("set-option", "-g", "@tmux_nexus_pane_key", "/")

    # Load tmux_nexus.tmux from install paths containing '%1' and '#W' to verify
    # neither command-prompt placeholder substitution nor format expansion
    # rewrites the launcher path.
    load_bin = tmp / "load-bin"
    load_bin.mkdir()
    tmux_shim = load_bin / "tmux"
    tmux_shim.write_text(f"#!/usr/bin/env bash\nexec {shlex.quote(real_tmux)} -S {shlex.quote(sock)} \"$@\"\n")
    tmux_shim.chmod(0o755)
    load_env = dict(env, PATH=f"{load_bin}:{env['PATH']}")

    attached = subprocess.Popen(
        [real_tmux, "-S", sock, "attach-session"],
        stdin=slave, stdout=slave, stderr=slave, env=env, preexec_fn=setup,
    )
    wait_until(lambda: tmux("list-clients", "-F", "#{client_name}"), "client attach")

    gate_started = tmp / "gate-started"
    gate_release = tmp / "gate-release"
    second_done = tmp / "second-done"

    def jumped_to(target_pane, expected_line):
        state = tmux("display-message", "-p", "-t", target_pane, "#{pane_in_mode}\t#{copy_cursor_line}")
        mode, _, line = state.partition("\t")
        # Older tmux copy-mode text fallback can append search status on the row.
        return mode == "1" and line.startswith(expected_line)

    for dir_name in ("plugin-%1", "plugin-#W", "plugin\nnewline"):
        install_dir = tmp / dir_name
        shutil.copytree(root / "scripts", install_dir / "scripts")
        shutil.copy2(root / "tmux_nexus.tmux", install_dir / "tmux_nexus.tmux")
        # Wrap the launcher so tests can pause the background search right after
        # startup and observe non-gated invocations completing deterministically.
        wrapper = install_dir / "tnx"
        wrapper.write_text(
            "#!/usr/bin/env bash\n"
            f"if [ \"$(tmux show-option -gqv @tnx_test_gate 2>/dev/null)\" = 1 ]; then\n"
            f"    : > {shlex.quote(str(gate_started))}\n"
            f"    while [ ! -e {shlex.quote(str(gate_release))} ]; do sleep 0.02; done\n"
            f"    exec {shlex.quote(str(root / 'tnx'))} \"$@\"\n"
            "fi\n"
            f"{shlex.quote(str(root / 'tnx'))} \"$@\"\n"
            "status=$?\n"
            f": > {shlex.quote(str(second_done))}\n"
            "exit \"$status\"\n"
        )
        wrapper.chmod(0o755)
        subprocess.check_call(["bash", str(install_dir / "tmux_nexus.tmux")], env=load_env, timeout=5)

        # 1. Global prompt search (Prefix+g) finds special-character lines across panes.
        if log_file.exists():
            log_file.unlink()
        tmux("select-window", "-t", pane)
        output.clear()
        os.write(master, b"\x02g")
        wait_until(lambda: b"history search:" in output, f"{dir_name!r} history search prompt")
        os.write(master, query.encode("utf-8") + b"\r")
        wait_until(
            lambda: jumped_to(pane, pane_line) or jumped_to(other, other_line),
            f"{dir_name!r} jump after global prompt search",
        )
        # Read fake-fzf output only after the jump completes so writes have finished.
        matches = log_file.read_text()
        assert pane_line in matches and other_line in matches, f"{dir_name!r} unexpected global matches: {matches!r}"
        assert "noise line" not in matches, f"{dir_name!r} unfiltered noise in global matches: {matches!r}"
        for target in (pane, other):
            if tmux("display-message", "-p", "-t", target, "#{pane_in_mode}") == "1":
                tmux("send-keys", "-t", target, "-X", "cancel")

        # 2. Pane-scoped prompt search (Prefix+/) from pane %1 stays targeted on %1
        #    even when switching to %0 before the background search runs.
        assert other == "%1", f"expected second pane id to be %1, got {other}"
        log_file.unlink()
        for marker in (gate_started, gate_release):
            if marker.exists():
                marker.unlink()
        tmux("select-window", "-t", other)
        tmux("set-option", "-g", "@tnx_test_gate", "1")
        output.clear()
        os.write(master, b"\x02/")
        wait_until(lambda: b"pane history search:" in output, f"{dir_name!r} pane history search prompt")
        os.write(master, query.encode("utf-8") + b"\r")
        wait_until(lambda: gate_started.exists(), f"{dir_name!r} background pane search start")
        tmux("select-window", "-t", pane)
        tmux("set-option", "-g", "@tnx_test_gate", "0")
        gate_release.write_text("go\n")
        wait_until(
            lambda: jumped_to(other, other_line),
            f"{dir_name!r} jump back to originating pane %1",
        )
        pane_matches = log_file.read_text()
        assert other_line in pane_matches and pane_line not in pane_matches, (
            f"{dir_name!r} pane search drifted to active pane: {pane_matches!r}"
        )
        tmux("send-keys", "-t", other, "-X", "cancel")
        tmux("select-window", "-t", pane)

    # 3. Concurrent prompt submissions from the same client do not clobber each
    #    other's query option: an empty second submission must finish cleanly
    #    and leave the paused first search's query intact.
    if log_file.exists():
        log_file.unlink()
    for marker in (gate_started, gate_release, second_done):
        if marker.exists():
            marker.unlink()
    tmux("set-option", "-g", "@tnx_test_gate", "1")
    output.clear()
    os.write(master, b"\x02g")
    wait_until(lambda: b"history search:" in output, "first concurrent prompt")
    os.write(master, query.encode("utf-8") + b"\r")
    wait_until(lambda: gate_started.exists(), "first concurrent search paused")
    tmux("set-option", "-g", "@tnx_test_gate", "0")
    output.clear()
    os.write(master, b"\x02g")
    wait_until(lambda: b"history search:" in output, "second concurrent prompt")
    os.write(master, b"\r")
    wait_until(lambda: second_done.exists(), "second empty submission completed")
    gate_release.write_text("go\n")
    wait_until(
        lambda: jumped_to(pane, pane_line) or jumped_to(other, other_line),
        "first concurrent search jump after empty second submission",
    )
    concurrent_matches = log_file.read_text()
    assert pane_line in concurrent_matches and other_line in concurrent_matches, (
        f"concurrent submission clobbered query: {concurrent_matches!r}"
    )
    for target in (pane, other):
        if tmux("display-message", "-p", "-t", target, "#{pane_in_mode}") == "1":
            tmux("send-keys", "-t", target, "-X", "cancel")
    tmux("select-window", "-t", pane)

    # 4. Startup/config failure still cleans up the per-submission query option.
    if second_done.exists():
        second_done.unlink()
    tmux("set-option", "-g", "@tmux_nexus_case", "invalid_case_mode")
    output.clear()
    os.write(master, b"\x02g")
    wait_until(lambda: b"history search:" in output, "config-error prompt")
    os.write(master, b"secret-query\r")
    wait_until(lambda: second_done.exists(), "config-error search exited")
    wait_until(
        lambda: "@tmux_nexus_last_query_" not in tmux("show-options", "-g"),
        "config-error query option cleanup",
    )
    tmux("set-option", "-gu", "@tmux_nexus_case")
    # Nonzero run-shell output opens tmux view-mode on the active pane; dismiss it.
    if tmux("display-message", "-p", "-t", pane, "#{pane_in_mode}") == "1":
        tmux("send-keys", "-t", pane, "-X", "cancel")

    # 5. Closing the originating pane while the pane-search prompt is open must
    #    end the search instead of falling back to another pane.
    ephemeral = tmux("new-window", "-P", "-F", "#{pane_id}", "sleep 60")
    if log_file.exists():
        log_file.unlink()
    output.clear()
    os.write(master, b"\x02/")
    wait_until(lambda: b"pane history search:" in output, "ephemeral pane search prompt")
    tmux("kill-pane", "-t", ephemeral)
    drain(0.1)
    os.write(master, query.encode("utf-8") + b"\r")
    drain(0.3)
    assert not log_file.exists(), f"closed-pane search unexpectedly ran against fallback pane: {log_file.read_text()!r}"
    assert tmux("display-message", "-p", "-t", pane, "#{pane_in_mode}") == "0"
    assert tmux("display-message", "-p", "-t", other, "#{pane_in_mode}") == "0"
    tmux("select-window", "-t", pane)

    # 6. Empty prompt submission and Escape cancel cleanly without invoking fzf.
    for key, payload in [(b"g", b"\r"), (b"/", b"\r"), (b"g", b"\x1b")]:
        if log_file.exists():
            log_file.unlink()
        output.clear()
        os.write(master, b"\x02" + key)
        wait_until(lambda: b"history search:" in output, "cancel prompt")
        os.write(master, payload)
        drain(0.25)
        assert not log_file.exists(), f"cancel/empty submission ({key!r}, {payload!r}) unexpectedly ran search"
        assert tmux("display-message", "-p", "-t", pane, "#{pane_in_mode}") == "0"
finally:
    subprocess.run(
        [real_tmux, "-S", sock, "kill-server"], env=env,
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=5,
    )
    if attached is not None:
        attached.wait(timeout=5)
    os.close(master)
    os.close(slave)
PY

echo "tmux integration tests passed"
