#!/usr/bin/env bash
# Runs the `pitwall` panel against throwaway agents on a private tmux server, inside an outer private
# server that sends it keys and captures it. Both servers and the temp folder go afterwards.
# It never touches the default tmux server, the real agents or ~/.claude.
#
#   scripts/panel-capture.sh [path/to/pitwall] [path/to/tests/fixtures]
#
# Defaults: target/debug/pitwall and tests/fixtures of this repo. Linux and WSL only: the guard reads
# the panel's environment from /proc.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
PITWALL="${1:-$ROOT/target/debug/pitwall}"; FIX="${2:-$ROOT/tests/fixtures}"
# Every claude this script or the panel starts runs this instead of the real binary.
export PITWALL_CLAUDE_CMD="sh -c 'echo started by the panel; exec sleep 600'"
# Guard: refuse before anything starts unless the dry-run command is exported.
grep -q '^PITWALL_CLAUDE_CMD=.' <<<"$(env)" || { echo "refusing: PITWALL_CLAUDE_CMD is not exported" >&2; exit 1; }
R=$(mktemp -d)
# One workspace, `demo`, whose config, state and derived socket all live in the temp folder.
export XDG_CONFIG_HOME="$R/config" XDG_STATE_HOME="$R/state" TMUX_TMPDIR="$R"
unset PITWALL_CONFIG PITWALL_STATE_DIR AG_CONFIG AG_STATE_DIR
S="$R/tmux-$(id -u)/pitwall-demo"; PW=("$PITWALL" -w demo)
trap 'tmux -S "$R/host" kill-server 2>/dev/null || true; tmux -S "$S" kill-server 2>/dev/null || true; rm -rf "$R"' EXIT
mkdir -p "$R/claude/sessions" "$XDG_CONFIG_HOME/pitwall/workspaces"
cp -R "$FIX/claude/projects" "$R/claude/"
printf '[kind.claude]\nprefix = "E"\ndir = "%s"\nconfig_dir = "%s"\ncommand = "claude -n {name}"\nbusy_mark = "esc to interrupt"\n' "$R" "$R/claude" > "$XDG_CONFIG_HOME/pitwall/workspaces/demo.toml"
PITWALL_CLAUDE_CMD="sh -c 'echo E1 at work; exec sleep 600'" "${PW[@]}" start E1 >/dev/null
PITWALL_CLAUDE_CMD="sh -c 'echo Ready to be cleared.; exec sleep 600'" "${PW[@]}" start E2 E3 >/dev/null
"${PW[@]}" stop E3 >/dev/null
"${PW[@]}" label E3 "waiting on the schema"
"${PW[@]}" label E2 "upload retries review"
# E1 reads from files: a session file named by its pane's pid, pointing at the fixture transcript.
pid=$(tmux -S "$S" list-panes -t =E1: -F '#{pane_pid}')
ms=$(( ($(date +%s) - 190) * 1000 ))
printf '{"sessionId":"11111111-aaaa-4bbb-8ccc-000000000001","cwd":"/home/test/work","status":"busy","statusUpdatedAt":%s}\n' "$ms" > "$R/claude/sessions/$pid.json"

tmux -S "$R/host" new-session -d -x 110 -y 30 -s host "env -u TMUX COLORTERM=truecolor PITWALL_CLAUDE_CMD=\"$PITWALL_CLAUDE_CMD\" $PITWALL -w demo"
shot() { echo "----- $1"; tmux -S "$R/host" capture-pane -p -t =host:; }
key() { tmux -S "$R/host" send-keys -t =host: "$@"; sleep "${WAIT:-0.6}"; }
sleep 2.5
# Guard, second half: the dry-run command must have reached the panel process itself.
panel_pid=$(tmux -S "$R/host" list-panes -t =host: -F '#{pane_pid}')
if ! grep -qx "PITWALL_CLAUDE_CMD=$PITWALL_CLAUDE_CMD" <<<"$(tr '\0' '\n' < "/proc/$panel_pid/environ")"; then
  echo "refusing: the panel (pid $panel_pid) runs without the dry-run PITWALL_CLAUDE_CMD" >&2; exit 1
fi
echo "----- guard: the panel's own environment has the dry-run PITWALL_CLAUDE_CMD"
shot "open"
tmux -S "$R/host" capture-pane -e -p -t =host: > "$R/colour.txt"
echo "----- colour check: truecolor working green present: $(grep -c '38;2;126;231;135' "$R/colour.txt") lines, surface bg: $(grep -c '48;2;33;38;45' "$R/colour.txt") lines"
key j; key j
shot "j j: E3 selected, stopped, with its label"
key k; key Enter; WAIT=1 key ""
shot "enter on E2: attached to E2 (outside tmux), the way back on its status line"
echo "----- E2 during the attach: @pitwall_back=$(tmux -S "$S" show-options -qv -t =E2: @pitwall_back) key-table=$(tmux -S "$S" show-options -qv -t =E2: key-table) status=$(tmux -S "$S" show-options -qv -t =E2: status)"
key F12; WAIT=1.2 key ""
shot "F12: back in the panel"
local_opts() { tmux -S "$S" show-options -t "=$1:" | tr '\n' ';'; }
echo "----- E2's own options after F12 (expect status off, as pitwall started it): [$(local_opts E2)]"
key Enter; WAIT=1 key ""; key C-b d; WAIT=1.2 key ""
echo "----- Ctrl-B d also returns: panel shown again: $(tmux -S "$R/host" capture-pane -p -t =host: | grep -c 'read .* ago')"
echo "----- E2's own options after Ctrl-B d: [$(local_opts E2)]"
after=$(tmux -S "$R/host" capture-pane -p -t =host:)
echo "----- nothing leaked into the panel around the attach: popup=$(grep -c 'actions\|stop E2?' <<<"$after") marks=$(grep -c '◆' <<<"$after") filter=$(grep -v '^\s*$' <<<"$after" | tail -2 | head -1 | grep -c '/')"
key " "
shot "space: the leader menu"
key m
echo "----- m inside the leader marks: $(tmux -S "$R/host" capture-pane -p -t =host: | grep -c '◆')"
key j; key k; key m
key x
shot "x: confirm stop E2"
key n; key n; key 4
shot "n then 4: new agents"
key Enter; WAIT=1.5 key ""
shot "enter: E1..E4 asked for, missing ones started"
key q; sleep 0.8
echo "----- the root table F12 binding is conditional on @pitwall_back: $(tmux -S "$S" list-keys -T root F12)"

# Inside tmux: the panel runs in a session of the agents' own server, so an attach is a
# switch-client and the way back is the last session.
tmux -S "$S" new-session -d -x 110 -y 30 -s panel env COLORTERM=truecolor "PITWALL_CLAUDE_CMD=$PITWALL_CLAUDE_CMD" "${PW[@]}"
sleep 2
panel_pid=$(tmux -S "$S" list-panes -t =panel: -F '#{pane_pid}')
grep -qx "PITWALL_CLAUDE_CMD=$PITWALL_CLAUDE_CMD" <<<"$(tr '\0' '\n' < "/proc/$panel_pid/environ")" || { echo "refusing: the inside panel runs without the dry-run PITWALL_CLAUDE_CMD" >&2; exit 1; }
tmux -S "$R/host" new-session -d -x 110 -y 30 -s host2 env -u TMUX tmux -S "$S" attach -t =panel
sleep 1.5
key2() { tmux -S "$R/host" send-keys -t =host2: "$@"; sleep "${WAIT:-0.6}"; }
shot2() { echo "----- $1"; tmux -S "$R/host" capture-pane -p -t =host2:; }
key2 j; key2 Enter; WAIT=1 key2 ""
shot2 "inside tmux, enter on E2: switch-client, the way back on its status line"
key2 F12; WAIT=1 key2 ""
echo "----- inside tmux, F12: the client is on $(tmux -S "$S" list-clients -F '#{client_session}')"
sleep 3.5
echo "----- the poll took the guide off E2 once no client was on it: [$(local_opts E2)]"
echo "----- after q: panel process alive? $(tmux -S "$R/host" list-panes -t =host: -F '#{pane_dead} #{pane_current_command}' 2>&1 || echo 'host session ended (q quit the panel)')"
echo "----- agents still running on the private server: $(tmux -S "$S" list-sessions -F '#S' | tr '\n' ' ')"
echo "----- what E4 runs: $(tmux -S "$S" capture-pane -p -t =E4: | head -1)"; echo "----- E4 pane command: $(tmux -S "$S" list-panes -t =E4: -F "#{pane_start_command}")"
