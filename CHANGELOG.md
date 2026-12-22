# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.2.0] - 2026-12-22

### Breaking

- `restart` refuses an antigravity session with no saved folder when its live pane is somewhere other
  than `config.dir`, or the pane's path cannot be read (#68). It used to restart in the pane's
  folder. Stop the agent and start it again with `--dir`. `start` saves the folder, so this is about
  sessions made another way.

### Added

- `generic` kind (#48): any terminal agent that keeps a prompt on screen, from config alone, in
  named tables such as `[kind.generic.aider]`. Its state comes from `busy_marks`, `idle_marks` and
  `question_marks`; with none on screen it is `unknown`, never `idle`.
- The `opencode` kind. Each agent starts with a session id of its own (`--session`), so two agents
  in one folder never mix. The state comes from that session's row in opencode's SQLite database
  and from the screen, which alone shows a permission question and whether the pane still is that
  session; what cannot be proved is `unknown`. `clear` is a restart in a new session. Shows the
  last turn's words (so a «terminado» line announces only the turn that wrote it), the model and
  opencode's cost figure marked `~`. `--model` sets `OPENCODE_MODEL`, which works when opencode's
  config says `"model": "{env:OPENCODE_MODEL}"` (checked on opencode 2.5.1).
- A `codex` kind for the Codex CLI (#49): start, `clear`, `assign`, `restart` with `--model` and
  `--effort`, and its state, read from the terminal title that the default `kind.codex.command`
  makes Codex set. A title pitwall does not recognise is `unknown` with the reason. `idle` also
  needs Codex's empty prompt on screen, so a draft, an open menu, dialog or editor, or a title that
  something else in the pane set, never gives it.
- The `codex` kind reads its last message, so «terminado» events work, its model and its tokens from
  Codex's rollout files (#50). `status --json` has a new `tokens` field, `null` for the other kinds,
  and the panel's detail pane shows it.
- `secret_env` (#52): API keys for the agents of any kind, each given as the command that prints it
  (`security`, `pass`, `op`, `cat`). The key goes from that command to the agent's process, and is in
  no command line, tmux environment, log or error. An agent whose key cannot be read does not start.
  GitHub tokens are refused.
- `pitwall graph` (#84): who calls a symbol, what a change can affect and which tests reach a file, in
  the git worktree it is run in. It drives [codegraph](https://github.com/colbymchenry/codegraph),
  which you install, with its telemetry off, and syncs the index before every answer. When it is
  installed, the brief of `assign --issue` names the command. `pitwall graph skill` prints a skill
  file that teaches it to an agent.
- Claude Code's question about a custom API key shows as `waiting`.
- Named agents (#83): an `[agent.Manager]` table gives one claude agent its own name, command and
  folder. It is listed first, also when stopped; `up` never touches it, `restart` runs its command
  again, and `clear` and `assign --issue` are not offered for it.
- List prices for Claude Opus 5.6 and Sonnet 5.6. A workspace whose config already has a
  `kind.claude.prices` table, as `workspace new` writes, keeps that table: add the models there.
- `pitwall eval check <suite>…` (#72), the first step of evals: suites can be checked, not run yet.
  It reads a suite's `suite.toml` and every case's `case.toml`, `files/` and `fixtures/`, and prints
  the plan or every problem with its file and key, never the offending value. It starts no program
  and needs no workspace. A synthetic suite is in `evals/smoke`, and `scripts/check.sh` checks every
  committed suite. `evals/local/` and `evals/<suite>/local/` are for real data: `eval check` does
  not scan them for secrets when the repository's `.gitignore` has the lines `/evals/local/` and
  `/evals/*/local/`, as pitwall's has.

### Changed

- What `clear`, `assign --issue` and the panel say about a clear is what the agent's kind does, no
  longer always `/clear`. `assign --issue` to an agent idle in its worktree whose kind has no clear
  is refused without `--keep-context`.
- An open panel reads the config file again for each start, restart and clear, and does nothing if the
  file cannot be used. It used to act on the config it was opened with.
- `up` with a kind the config does not have lists the ones it has.
- SQLite reads (`antigravity` and `opencode`) stop after 5 seconds and keep at most 1 MiB of
  output.

### Fixed

- `list-panes` stays parseable in the C locale (#42): its fields are separated by a space, the
  session's name last.
- The refusal to type into a pane that runs a shell says to put `exec` before the agent in `command`
  (#42). Where tmux's shell is dash, that is needed for every kind, the default commands included:
  pitwall still runs `command` as written.
- An antigravity agent keeps its folder (#42): `start` saves it before agy runs, so a `restart` at
  the same time finds it. `restart` never takes the folder from the pane's path: see Breaking.
- A start whose command tmux could not launch leaves no session behind (#68).
- A claude agent whose turn has ended while a shell it started still runs in the background reads as
  `idle`, with a note, no longer `unknown` (#82). `assign` and `clear` take it, and `watch` reports
  its «terminado» without waiting for the shell.
- Starting or restarting an agent (`new-session`, `respawn-pane`) on macOS tries again, up to three
  times in at most 350 ms, when tmux says `fork failed: Device not configured` or `fork failed:
  Unknown error: -6`: the kernel refused a pseudo-terminal for an instant, with no limit reached
  (#64). Nothing has started when tmux says so, so no try can start a second agent. If it keeps
  failing, the error stays, as tmux worded it; so does any other message.
- A tmux server or pane that is closing no longer fails a command: it reads as no sessions, or as a
  dead pane. A tmux socket that may not be opened is now an error, no longer "no sessions" (#59).
- A tmux server that does not answer no longer hangs pitwall: each tmux call stops after 10 seconds,
  with an error that names the tmux command and what to do (#70).
- `restart` clears the old agent's screen and scrollback, so an old idle prompt no longer passes for
  the new agent's and `assign` does not paste too early. In a split window it restarts the agent's
  own pane, not the active one (#70).
- Antigravity (#62): `workspace new --from` says on stderr when the copied config has an
  `antigravity` table without `repo_settings` and its `dir` holds `.agents/settings.json`, which
  older versions always passed to `agy`; the default and the copy stay as they were. A permission
  dialog such as `Accept this file edit?` reads as `waiting`, found by its shape and not by its
  words; a finished answer with a numbered list stays `idle`. The model is read up to the effort,
  so footer items such as `1 needs you` and `alt+[ agents` no longer end up in it; when the effort
  cannot be found, no model shows.
- Antigravity, with agy 1.6.1 (#69): a dialog whose options wrap in a narrow pane, or quote text that
  looks like an option or a rule, reads as `waiting`, no longer `working`, and so does the question
  tool. A dialog is numbered options with the cursor on one and no input box right above the footer,
  however tall it is; `idle` now needs that input box, else the state is `unknown`. The model also
  shows when agy leaves its mode out of the footer, and what agy asks stays in the note when its
  conversation cannot be read.
- `assign` presses no Enter on a dialog that opens during the paste and that only the agent's kind
  can tell, such as an Antigravity dialog known by its shape or a Codex approval known by the title.
  Its last look at the screen now comes after the agent's database is read, so a slow read no longer
  hides a dialog (#69).
- `assign` and `clear` decide on one last capture of the pane, with nothing read after it, so a dialog
  that opens in between gets no Enter. For `antigravity`, `codex` and `opencode`, `assign` also needs
  to see the agent's input box, else it refuses and leaves the brief there. `claude` and `generic`
  cannot tell their input box: a dialog that no mark names still gets the Enter (#79).

## [0.1.0] - 2026-12-20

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
- Works with any locale: tmux output is read as UTF-8 even under `LANG=C` (#42).

[0.2.0]: https://github.com/DocisJP/pitwall/releases/tag/v0.2.0
[0.1.0]: https://github.com/DocisJP/pitwall/releases/tag/v0.1.0
