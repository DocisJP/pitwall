#!/usr/bin/env bash
# Makes the README images: docs/assets/panel.png (neon-rain) and docs/assets/themes.png (all six).
# It runs the panel on private tmux servers, in an empty environment with a throwaway HOME, against
# made-up agents. It never touches the default tmux server, the real agents or ~/.claude.
#
#   scripts/screenshots.sh [path/to/pitwall]
#
# Default: a fresh `cargo build`. Needs tmux, python3 (3.10 or newer) and Chrome; set CHROME to the
# browser binary if it is not in the macOS default place.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
CHROME="${CHROME:-/Applications/Google Chrome.app/Contents/MacOS/Google Chrome}"
if [[ ! -x "$CHROME" ]]; then
  echo "skipping screenshots: no Chrome at $CHROME (set CHROME to its binary)" >&2
  exit 0
fi
if [[ $# -gt 0 ]]; then
  PITWALL="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
else
  cargo build --quiet --manifest-path "$ROOT/Cargo.toml"
  PITWALL="${CARGO_TARGET_DIR:-$ROOT/target}/debug/pitwall"
fi

# `cd && pwd` folds the double slash macOS's TMPDIR leaves, so that HOME matches as a prefix.
R=$(cd "$(mktemp -d)" && pwd)
H="$R/home"
# One workspace, `demo`, seen through one config folder per theme: the name, the state folder and
# TMUX_TMPDIR are shared, so every theme's panel derives the same socket and reads the same agents.
S="$R/tmux-$(id -u)/pitwall-demo"
cleanup() {
  local sock
  for sock in "$S" "$R"/host-*; do
    tmux -S "$sock" kill-server 2>/dev/null || true
  done
  rm -rf "$R"
}
trap cleanup EXIT
mkdir -p "$H/work/acme" "$R/claude/sessions" "$R/claude/projects/demo" "$R/state" "$ROOT/docs/assets"

clean() { # theme command...
  local theme="$1"
  shift
  env -i PATH="$PATH" HOME="$H" LANG=en_US.UTF-8 TERM=xterm-256color COLORTERM=truecolor \
    XDG_CONFIG_HOME="$R/config-$theme" XDG_STATE_HOME="$R/state" TMUX_TMPDIR="$R" "$@"
}

# The configured command is itself a stand-in, so nothing here can start a real agent.
write_config() { # theme
  mkdir -p "$R/config-$1/pitwall/workspaces"
  cat >"$R/config-$1/pitwall/workspaces/demo.toml" <<EOF
[theme]
name = "$1"

[kind.claude]
prefix = "E"
dir = "$H/work/acme"
config_dir = "$R/claude"
command = "sh $R/agent.sh {name}"
busy_mark = "esc to interrupt"
EOF
}

cat >"$R/agent.sh" <<'EOF'
case $1 in
  E1) echo "Running the upload tests (esc to interrupt)" ;;
  E2) printf 'Bash command: cargo sqlx migrate run\n\nDo you want to proceed?\n  1. Yes\n  2. No\n' ;;
  *) echo "Ready." ;;
esac
exec sleep 600
EOF

# One agent: its session file (named by the pane's pid) and a transcript with the first prompt,
# which becomes ON, and the last message.
agent() { # name status minutes model output_tokens task last
  local id="00000000-0000-4000-8000-00000000000${1#E}" pid ms
  clean neon-rain "$PITWALL" -w demo start "$1" >/dev/null
  pid=$(tmux -S "$S" list-panes -t "=$1:" -F '#{pane_pid}')
  ms=$((($(date +%s) - $3 * 60) * 1000))
  printf '{"sessionId":"%s","cwd":"%s","status":"%s","statusUpdatedAt":%s}\n' \
    "$id" "$H/work/acme" "$2" "$ms" >"$R/claude/sessions/$pid.json"
  {
    printf '{"type":"user","isSidechain":false,"message":{"role":"user","content":"%s"}}\n' "$6"
    printf '{"type":"assistant","isSidechain":false,"message":{"id":"msg_%s","model":"%s","role":"assistant","content":[{"type":"text","text":"%s"}],"usage":{"input_tokens":42000,"output_tokens":%s,"cache_read_input_tokens":900000}}}\n' \
      "$1" "$4" "$7" "$5"
  } >"$R/claude/projects/demo/$id.jsonl"
}

themes=(neon-rain sodium black-ice white-noise classic mono)
for theme in "${themes[@]}"; do write_config "$theme"; done
agent E1 busy 4 claude-opus-5-5 61000 "API-12: retry uploads" \
  'Added retry with backoff.\nTesting the timeout path now.'
agent E2 busy 2 claude-sonnet-5-5 18000 "review: schema migration" \
  'It drops a column still in use.\nI want to try it on a scratch database first.'
agent E3 idle 11 claude-sonnet-5-5 9000 "docs: config reference" \
  'All keys are listed.\nterminado'

capture() { # theme cols rows
  local host="$R/host-$1-$2" out="$R/$1-$2.ansi" tries
  clean "$1" tmux -u -S "$host" -f /dev/null new-session -d -x "$2" -y "$3" -s host "$PITWALL" -w demo
  # The first read fills every row at once, so the last agent's name says the panel is up.
  for ((tries = 0; tries < 50; tries++)); do
    sleep 0.2
    tmux -u -S "$host" capture-pane -e -p -N -t =host: >"$out"
    if grep -q 'E3' "$out"; then
      tmux -S "$host" kill-server
      return
    fi
  done
  echo "the panel did not come up for theme $1:" >&2
  cat "$out" >&2
  return 1
}

render() { # png per_row capture...
  local png="$1" per_row="$2" size name
  shift 2
  name=$(basename "$png" .png)
  size=$(python3 "$ROOT/scripts/ansi2html.py" --per-row "$per_row" -o "$R/$name.html" "$@")
  # Chrome rounds `left` and `width` apart, so two backgrounds that only touch can leave a pixel
  # column of the page between them: a dark tick on a light theme. Each one reaches its row's end.
  if grep -oE '<span style="[^"]*background:[^"]*"' "$R/$name.html" | grep -v 'right:0'; then
    echo "$name.html: the backgrounds above stop before the end of their row" >&2
    return 1
  fi
  "$CHROME" --headless=new --hide-scrollbars --force-device-scale-factor=1 \
    --user-data-dir="$R/chrome-$name" --window-size="${size/ /,}" --screenshot="$png" \
    "file://$R/$name.html" >"$R/$name.log" 2>&1 || { cat "$R/$name.log" >&2; return 1; }
  [[ -s "$png" ]] || { echo "Chrome wrote no $png" >&2; cat "$R/$name.log" >&2; return 1; }
  echo "wrote ${png#"$ROOT"/} (${size/ /x})"
}

# A bare `wait` drops the exit codes, so each job is waited for by its id.
wait_all() {
  local job
  for job in "$@"; do wait "$job"; done
}

jobs_=()
capture neon-rain 120 19 &
jobs_+=($!)
tiles=()
for theme in "${themes[@]}"; do
  capture "$theme" 90 18 &
  jobs_+=($!)
  tiles+=("$theme=$R/$theme-90.ansi")
done
wait_all "${jobs_[@]}"

render "$ROOT/docs/assets/panel.png" 1 "$R/neon-rain-120.ansi" &
panel_job=$!
render "$ROOT/docs/assets/themes.png" 2 "${tiles[@]}" &
wait_all "$panel_job" $!
