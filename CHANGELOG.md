# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.1.0] - Unreleased

First release.

### Added

- The panel (`pitwall` with no arguments): every agent with its state, what it is on, its last
  message and, for `claude` agents, an estimated cost; a detail pane, a filter, marks, an action
  menu and key help. `Enter` attaches to an agent's terminal and `F12` brings you back.
- States: `working`, `waiting` (on a question only you can answer), `idle`, `stopped` and
  `unknown` with its reason; `snapshot` also reports `dead`.
- Reading commands: `status [--json]`, `snapshot --json`, `watch` (waits for an agent to finish
  with a «terminado» line or stop on a question) and `events [--json]`.
- Control commands: `start`, `up`, `restart`, `stop`, `clear`, `assign` (pastes a brief into an
  idle agent and labels it), `label`, `attach`, and `open` (split view, terminal tabs or here).
- `status` shows each agent's model in a `MODEL` column, `—` where the kind does not know it
  (#4).
- Two agent kinds: `claude` (Claude Code) and `antigravity` (Antigravity CLI).
- Per-agent model and effort for the `claude` kind: `{model}` and `{effort}` in
  `kind.claude.command`, filled from `--model` / `--effort` or the `model` / `effort` defaults, and
  kept across `restart`.
- Themes: `neon-rain` (default), `sodium`, `black-ice`, `classic` and `mono`, with per-colour
  overrides in `[theme]`; `NO_COLOR` forces `mono`.
- `white-noise`, a light theme that paints its own background, so it reads on dark terminals too
  (#19).
- The way-back line shown while attached to an agent is drawn in the workspace's theme too, and
  without colours under `NO_COLOR` or `mono`.
- Workspaces (#3): one name from which a config file, a state folder (labels and events) and a
  private tmux server `pitwall-<name>` all derive, so several managers can each run an `E1` without
  seeing or touching each other's. `-w`/`--workspace` on every command; without it, the tmux
  server the command runs in, a `.pitwall` marker from `workspace use`, or the only workspace, and
  any ambiguity is an error. `workspace new|list [--json]|show|use|rm`. The first start tags a
  server with its workspace, and a server tagged as another's is refused.
- Configuration per workspace, strict about unknown keys, and `pitwall config` (the same as
  `workspace show`) to print what is in effect and why that workspace was picked.
- GitHub through your own `gh` (2.40.0 or newer), set up by an optional `[github]` config section.
  pitwall never merges, pushes, comments or opens pull requests.
- `assign <agent> --issue N` (#22): one worktree per agent and one branch per issue, a plan you
  confirm (`--dry-run`, `--yes`), a brief made from the issue and the workspace's rules with the
  issue's text marked as data, and `--base`, `--type`, `--owns` and `--keep-context`. An issue by
  an author without write access needs `--untrusted <VERSION>`, the version the plan prints.
  Claude Code's folder trust question stops the assignment and is never answered.
- `diff <agent>` and `diff --pr N` (#23): an agent's branch against the base it was assigned from,
  with its uncommitted changes, or a pull request's diff; `--stat`, `--owned` and `--json`.
- CI on Linux and macOS: `cargo fmt --check`, `clippy -D warnings`, tests with `tmux` and
  `sqlite3` installed, a build at the minimum supported Rust version (1.90), `cargo-deny`, and a
  lint job (typos, shellcheck, actionlint, zizmor, jscpd, cargo-machete and a check for private
  paths and email addresses).
- Release archives for macOS (x86_64, aarch64) and Linux (x86_64, aarch64, static musl) with
  SHA-256 checksums.
- Published on crates.io as `pitwall-cli`; the installed command is `pitwall`.

### Migrating from a pre-release build

Builds before workspaces read `~/.config/pitwall/config.toml`, `PITWALL_CONFIG` and
`PITWALL_STATE_DIR` (`AG_CONFIG` and `AG_STATE_DIR` before the rename). The variables are now
refused, and the file is no longer read (with no workspace yet, a command refuses to start beside
it); both errors give the exact line to run instead. Turn each setup into a workspace once:

```sh
pitwall workspace new acme --from ~/.config/pitwall/config.toml --state-from ~/.local/state/pitwall
```

then unset the variables and pass `-w acme` (or run `pitwall workspace use acme` in the project's
folder). The config is copied with `~` resolved, and labels and events are copied, never
moved. A `[tmux] socket` line is kept, so running agents stay reachable; delete it
once they are restarted. `socket = ""` (your default tmux server) is no longer allowed: agents
left there must be started again in the workspace. `events --json` is now an object with
`"workspace"` and `"events"`.

[0.1.0]: https://github.com/DocisJP/pitwall/releases/tag/v0.1.0
