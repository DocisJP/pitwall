# Security

## Reporting a vulnerability

Please report vulnerabilities privately through GitHub's private vulnerability reporting:
[open a report](https://github.com/DocisJP/pitwall/security/advisories/new) (or the repository's
**Security** tab, then **Report a vulnerability**). Do not open a public issue for a security
problem.

Include the version or commit, your platform, the steps to reproduce and what an attacker gains.

## Trust model

pitwall runs as you, with your permissions, and controls agents that can run commands. It is a
convenience layer over tmux, **not a sandbox**.

### Workspaces

A workspace is one name from which the config file, the state folder and the tmux server derive
([README](README.md#workspaces), [design](docs/design/workspaces.md)). Workspaces keep one setup's
agents, labels and events from being mixed up with another's by mistake. They are **not a security
boundary**: every agent runs as you, so it can read and change any workspace's files and pass
`-w <name>` to any command.

### Every workspace config is trusted code

The configs are `$XDG_CONFIG_HOME/pitwall/workspaces/<name>.toml`, else
`~/.config/pitwall/workspaces/<name>.toml`. These run verbatim:

- The `command` of every kind (`kind.claude`, `kind.antigravity`, `kind.codex`, `kind.opencode` and
  each `kind.generic.<name>`), run by a shell inside tmux.
- `kind.generic.<name>.clear`, typed into an idle agent.
- `secret_env` commands, run in the agent's pane as a program and its arguments, with no shell.
- `env` tables, set in the agents' environment through tmux, where other processes can see them.
- `PITWALL_CLAUDE_CMD`, which replaces the Claude command.
- `PITWALL_TMUX`, which replaces the `tmux` binary.
- `[github] gh`, the program run as `gh`.
- `PITWALL_CODEGRAPH`, the program `graph` runs as `codegraph`.

`XDG_CONFIG_HOME` chooses which folder of configs is read. Treat every workspace config and these
variables like your shell profile: anyone who can change them can run code as you. Never use a
config you have not read, including one you pass to `workspace new --from`, which copies it. `tmux`,
`sqlite3`, `git`, `gh` (unless `[github] gh` is a path) and the programs `secret_env` names without
a path are found on `PATH`, so `PATH` is trusted too. So is `codegraph`, but never in a relative
folder of `PATH`: it runs in the worktree, where the repository could supply it.

`PITWALL_CONFIG`, `PITWALL_STATE_DIR` and their older `AG_` names are no longer read. While one is
set, every command except `workspace new` stops with an error that says how to turn that setup into
a workspace.

### Which server a command reaches

A workspace's agents run on its own tmux server, socket `pitwall-<name>` (`tmux -L`), which tmux
keeps in `$TMUX_TMPDIR`, else `/tmp`, under `tmux-<uid>/`. A config's `[tmux] socket` line replaces
it, to reach agents already running elsewhere. It may not be empty, so it cannot name the default
server by leaving it blank. `workspace new`, `list` and `show` refuse two workspaces on one socket;
other commands do not check.

From v0.1: the first `start` on a server tags it with the workspace's name (the tmux option
`@pitwall_workspace`), and every command reads the tag before touching the server. Another
workspace's name is an error. A server that has agent sessions and no tag is adopted only by
`workspace new --socket`.

### Project files

A `.pitwall` file in the current folder or above it picks the workspace, unless `--workspace` is
given. It holds only a name, so it cannot add a config or a command, but a repository can carry one
and so choose **which of your workspaces** a command acts on. A name you do not have is an error,
and so is a disagreement with the tmux server the command runs in. `status` prints which workspace
it used and why.

With `repo_settings = true` in `[kind.antigravity]`, which is off by default, an agent that starts
or restarts in a folder that has `.agents/settings.json` gets that file, passed to `agy` with
`--settings`. A repository can then change the agent's settings, so turn it on only for
repositories you trust.

`graph` runs codegraph on the worktree's files. A repository's `codegraph.json` can change which of
them are indexed and how they rank, so it can hide code from an answer. It names no program. The
index is `.codegraph/` in the worktree. One that git tracks is refused, since its answers would be
the repository's, and so is a symlink, which codegraph would write through.

### Agent output is untrusted

Messages and screen text come from agents, which may have read hostile content.

- pitwall detects working and waiting agents partly by matching text on screen. That is a
  best-effort check, not a security boundary: it can be wrong.
- `assign` rejects briefs that contain control characters, pastes with bracketed paste, and does
  not press Enter if it sees a question on screen. With tmux 3.7 or later it also refuses a program
  that has not asked for bracketed paste. An older tmux cannot show that, so `assign` pastes on the
  proof that the pane runs the idle agent, not a shell, and prints a note saying so.
- A `generic` agent's state comes only from the marks in your config: an agent that prints its own
  idle mark at the bottom of its pane passes for idle.
- A program an agent runs can set the terminal title. pitwall calls a `codex` agent idle only when
  Codex's empty prompt is on screen too, with no turn above it.

### API keys

A key given through `secret_env` goes from the command that prints it to the agent's process. It is
in no command line, tmux environment, log or error, and pitwall does not keep it. If the command
fails, the agent does not start. A key that you move from `env` to `secret_env` stays in the agent's
tmux session until you `stop` it, so replace that key.

**An agent can read its own key**, and so can whatever it runs and any program running as you. Text
the agent reads can ask it to send the key somewhere. If it prints the key, pitwall shows and stores
that text like any other: it does not know the value and cannot remove it. Use a key made for
agents, with a spending limit.

### Issues assigned from GitHub

`assign --issue` writes the issue's title, labels, author and body, cleaned, into `<state dir>/briefs/`
(mode 0600), and pastes that file into the agent. The briefs stay there until `workspace rm --purge`.
It trusts your workspace config, the `rules` file (pasted verbatim), your clone and its remote, the
repository's files on the base branch, which the agent works in, and what your `gh` answers,
including the author's permission. It does not trust the issue's text: it goes inside a marked block
as data, and an author without write access also needs `--untrusted <VERSION>`. The markers make
prompt injection harder, not impossible, for any author; what the agent is allowed to run is the
real limit.

### What it reads

- Claude Code: `sessions/<pid>.json` and transcripts under `projects/` in `config_dir`. It never
  reads the `<pid>.<hash>.key` session key files.
- Antigravity: the SQLite databases in `data_dir`, read only.
- Codex: rollout files under `sessions/` in `home`, read only, and the title and the screen of
  its pane. It never opens `auth.json`, `history.jsonl` or the `memories*` files.
- opencode: named columns of the agent's own session in `opencode.db` in `data_dir`, read only. It
  never reads the `credential` table or `service.json`.
- `graph`: codegraph reads the source files of the worktree it is run in.
- The first line each `secret_env` command prints, read only by the launcher in the agent's pane.
- The text of agent tmux panes. For a `generic` agent, nothing else.

### Where state lives

Each workspace's labels and events are in `$XDG_STATE_HOME/pitwall/<name>/`, else
`~/.local/state/pitwall/<name>/`:

| File | Content |
| --- | --- |
| `labels.json` | Labels, including the first line of assigned briefs |
| `events.jsonl` | The newest 500 events, including text from agents' messages and questions, and each GitHub write's target and error |
| `assignments.json` | Each agent's assigned issue, branch, worktree and owned files |
| `briefs/` | The briefs `assign --issue` writes: the issue's cleaned title, labels, author and body |
| `*.lock` | Lock files |

The same folder holds `gh-cwd/`, the empty folder `gh` runs in; pitwall removes whatever it finds
there. `workspace rm` leaves all of it unless you pass `--purge`.

Whatever your `umask`, pitwall creates the state folder and the configs' `workspaces` folder with
mode 0700, and the files above and a new config with mode 0600. A state folder or file with a wider
mode is narrowed when pitwall next writes it. pitwall never rewrites an existing config (which may
hold secrets in `env` tables, though keys belong in `secret_env`), so one that others can read stays
that way: run `chmod 600` on it.
pitwall also keeps each agent's folder, model, effort, Antigravity settings file and opencode session
id in tmux session options, and a mark from the start of an agent with a key until it has it; a
failed start leaves the mark until the next one. Anyone with access to a workspace's tmux socket can
change them and control its agents.

### Network

pitwall makes no network calls of its own and has no telemetry. With a `[github]` section,
`diff --pr` and `assign --issue` reach GitHub through your `gh` and run `git fetch` on your clone's
remote. The agents
it starts make their own calls, and so may a `secret_env` command, such as `op read`.
codegraph has telemetry and an update check. `graph` always turns both off (`DO_NOT_TRACK=1`,
`CODEGRAPH_TELEMETRY=0`), and never runs its `upgrade`, `install` or `serve` commands.

## Contributing securely

These rules apply to every pull request. A change that needs an exception must say so in its issue
and be agreed there first.

Most pull requests merge with no human approval, once the required checks pass. Those that touch a
path in [CODEOWNERS](.github/CODEOWNERS) also wait for the maintainer, because an automated check
cannot be trusted to judge a change to itself or to what reaches users: workflows decide what the
checks run and what token they get, dependencies (`Cargo.toml`, `Cargo.lock`, `deny.toml`) bring
other people's code into the binary, and releases are built from what both of them say. The same
holds for the lint and format settings, the scripts and this file. The rest of the code, including
the code that runs commands, relies on the required checks: see
[CONTRIBUTING.md](CONTRIBUTING.md#review-and-merge).

### Code that runs commands

- Run programs with an argument vector (`Command::new(..).args(..)`), never a shell string built
  from data.
- Do not add shell-string commands. Where an existing interface takes one (tmux pane commands,
  the configured agent command, AppleScript), do not widen what reaches it. A value inserted into
  it must be quoted with the existing helpers (such as `shell_quote`) or restricted to a safe set
  of characters, with a test using hostile input.
- The user's config and environment choose what runs. Add no way for a repository file, a
  transcript, screen text or GitHub content to do so (see [Project files](#project-files) for the
  ones that exist).
- Do not type into or press Enter on an agent that may be waiting on a question.

### Code that reads transcripts and screen text

- Treat all of it as hostile input: never run it, never take it as an instruction, and do not let
  it choose a path to read or write.
- Parse defensively: no panics on malformed, huge or partial files. What cannot be read is
  `unknown` with the reason.
- Read only what a feature needs, read other tools' files read only, and never read session key
  files or other credentials. The one exception is the launcher (`src/launch.rs`), which reads what
  a `secret_env` command prints.
- Do not add places where agent text reaches a terminal with control characters intact, or gets
  stored or sent anywhere new without saying so in the README and here.

### Code that touches GitHub

The `gh` wrapper (`src/github/gh.rs`) is the only place that runs `gh`;
[the design](docs/design/github.md), section 9, describes it and binds new code.

- Go through the user's `gh`, with an argument vector. pitwall never stores or asks for a GitHub
  token, and refuses one in `secret_env`. One that the user puts in `env` reaches the agents like
  any other value there.
- Every `gh` call passes the wrapper's checks: its allowlist, or for GraphQL a fixed query, with no
  mutation, that reads this repository alone. There is no `--search`, and `--jq`, `--template` and
  GraphQL queries take only text fixed in the source, through `gh_literal!`.
- `gh` runs in an empty folder of pitwall's own, with a timeout and an output cap.
- Every write to GitHub or a remote is shown first, confirmed by the user and logged. Never merge
  or force-push.
- A write is confirmed as its full argument vector plus the content on stdin, and `gh` receives
  those bytes. `--body-file` and `--input` take `-` only. An `-attempted` event is recorded before
  a write runs.
- Issue, pull request and comment text is untrusted data, never instructions.

### Network and dependencies

- pitwall makes no network calls of its own and has no telemetry. Do not add either.
- Every new dependency is justified in the pull request: why the standard library or a current
  dependency is not enough, and what it pulls in. Enable only the features used.
- It must pass `cargo deny check --warn=unmaintained`. Do not relax `deny.toml` to make it pass
  without agreement in the issue.
- Commit `Cargo.lock` changes with the change that causes them. GitHub Actions are pinned to a full
  commit SHA.

### Fixtures, logs and images

- Fixtures are synthetic, written by hand or by a script. Never copy a real transcript, database,
  session file or screen capture, not even a redacted one.
- Use obviously made-up values (`acme`, `/home/x`, `E1`, zeroed or patterned ids). No real people,
  companies, projects, hosts, paths, emails or tokens, including strings shaped like real keys.
- The same applies to code, comments, tests, commit messages, screenshots and recordings.

Git history is public and keeps what was once pushed. If a secret gets in, revoke it first, then
tell the maintainer privately.
