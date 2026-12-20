# Design note: a desktop app over `pitwall`

Status: design only. Nothing here is built yet.

## Goal

`pitwall` runs coding agents (`claude`, `antigravity`) in tmux sessions and shows them
in a CLI and a ratatui TUI. With several lanes running at once, a terminal makes you go looking
for the one that needs you. A desktop app would keep them in sight:

- every lane in a fixed order, with its kind, state (`working`, `waiting`, `idle`, `stopped`,
  `unknown` with a reason), label, model, age and cost;
- enter a lane (open a terminal on `pitwall attach <name>`) and leave it without stopping the agent;
- clear a lane, or assign it a brief;
- the pull request of each lane's branch;
- a notification when a lane finishes a turn or starts waiting for approval.

## One core, no second implementation

The app never reimplements `pitwall`. It does not parse agent transcripts or databases, call tmux
itself or write `labels.json`. Everything it does goes through the `pitwall` library, and every
action it offers also exists in the CLI. Most of that core is in place: `pitwall snapshot --json`,
`pitwall assign`, `pitwall watch` and `pitwall events` share one service layer with the TUI. Still
missing for a desktop app:

- `pitwall prs`: the open PR per lane, resolved by repository and branch in a background worker with
  a hard timeout, so a missing `gh`, network or login leaves the field empty with a note and never
  blocks the UI;
- `pitwall serve --stdio`: the snapshot and the actions as NDJSON, for a front end that cannot link
  the crate (a Windows app driving `pitwall` inside WSL);
- a way to pin the terminal and the `pitwall` binary in the config, since an app launched from the
  Finder has no `TERM_PROGRAM` and no shell `PATH`.

## Workspaces

Agents live in [workspaces](../README.md#workspaces): one name per manager or project, each with
its own config, labels, events and tmux server, and each free to have its own `E1`. An app started
from the Finder or a desktop launcher has no `$TMUX` and no meaningful folder, so it cannot rely on
the implicit signals a shell uses. It finds the workspaces with:

```sh
pitwall workspace list --json
```

```json
{
  "workspaces": [
    {
      "name": "acme",
      "socket": "pitwall-acme",
      "socket_override": false,
      "config": "/home/x/.config/pitwall/workspaces/acme.toml",
      "state_dir": "/home/x/.local/state/pitwall/acme",
      "agents": ["E1", "E2"],
      "picked": null
    }
  ]
}
```

- `agents` are the agents with a live pane on the workspace's server right now, so the app can
  show a count per workspace without one `snapshot` each.
- `socket_override` is true while the workspace still reaches a legacy server through its config's
  `[tmux] socket`; the app can show it as "migrating".
- `picked` is why the app's own process would pick that workspace (`flag`, `tmux`, `marker` or
  `only`), else `null`. The app should not depend on it.

Every other call names its workspace explicitly, `pitwall -w <name> snapshot --json` and so on,
and a lane is identified by the pair (workspace, name), never by the name alone. `snapshot --json`
and `events --json` carry a top-level `"workspace"` field, so a reply can be checked against the
workspace it was asked for. A terminal the app opens on a lane runs `pitwall -w <name> attach
<agent>`, as `open --tabs` does.

## Options

| | Tauri v2 | SwiftUI menu bar app | Local web UI (`pitwall ui`) |
|---|---|---|---|
| Desktop presence | window, tray, native notifications | native menu bar, macOS only | a browser tab |
| macOS and WSL | yes (WSL through `pitwall serve`) | macOS only | yes |
| Link to the core | the crate directly, or NDJSON | subprocess, NDJSON | same binary |
| First effort | medium-high | low-medium | low |
| Weight | heavy build, ~60-100 MB RAM | ~15 MB RAM, needs Xcode | a few MB in `pitwall` |
| Upkeep | Rust plus a small web UI | two toolchains | one binary |

## Recommendation

Tauri v2 with a plain HTML/CSS/TS front end, as a sibling package in a Cargo workspace. It gives an
always-visible tray icon counting lanes that wait or finished, which a browser tab cannot, and it
stays in one Cargo repository, which a SwiftUI app does not. Build `pitwall prs` and `pitwall serve`
first: they are useful from the CLI on their own and they are what the app needs.
