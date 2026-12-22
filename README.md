# pitwall

A terminal pit wall for coding agents.

pitwall shows every coding agent you run in tmux on one panel: whether it is working, waiting on
a question or idle, what it is on, its last message and, where known, its cost. From the same
place you start, attach to, brief, clear, restart and stop agents. Run `pitwall` for the panel, or
use the subcommands from a shell or a script.

![The pitwall panel with three agents: one working, one waiting on a question, one idle](docs/assets/panel.png)

## Requirements

- macOS or Linux (including WSL).
- `tmux`: every agent is a tmux session. Before tmux 3.7, `assign` cannot check that the agent
  asked for bracketed paste, so it relies on the other checks and prints a note.
- The CLI of each agent you want to run: Claude Code, Antigravity CLI `agy`, Codex CLI `codex`,
  `opencode`, or any other that keeps a prompt on screen, through a [`generic`](#kindgenericname)
  table.
- `sqlite3` (3.37 or newer, the first with `-safe`) for the `antigravity` and `opencode` kinds,
  which read their conversations through it.
- Rust 1.90 or newer to build.
- For [GitHub issues and diffs](#github-issues-and-diffs): `git`, and the
  [GitHub CLI](https://cli.github.com) `gh` 2.40.0 or newer, logged in with `gh auth login`.
- For the [code graph](#code-graph): `git` and
  [codegraph](https://github.com/colbymchenry/codegraph), checked with 1.6.7.

## Install

### From a release

Every [release](https://github.com/DocisJP/pitwall/releases) has an archive per platform, with
its SHA-256 checksum next to it:

| Platform | Target |
| --- | --- |
| macOS, Apple silicon | `aarch64-apple-darwin` |
| macOS, Intel | `x86_64-apple-darwin` |
| Linux, x86_64 | `x86_64-unknown-linux-musl` |
| Linux, arm64 | `aarch64-unknown-linux-musl` |

The Linux binaries are statically linked, so they run on any distribution.

```sh
version=v0.1.0
target=aarch64-apple-darwin   # pick yours from the table
base=https://github.com/DocisJP/pitwall/releases/download/$version
curl -fLO "$base/pitwall-$version-$target.tar.gz"
curl -fLO "$base/pitwall-$version-$target.tar.gz.sha256"
shasum -a 256 -c "pitwall-$version-$target.tar.gz.sha256"   # or sha256sum -c on Linux
tar -xzf "pitwall-$version-$target.tar.gz"
install -m 755 "pitwall-$version-$target/pitwall" ~/.local/bin/
```

The checksum only catches a corrupted download: whoever could replace the archive could replace
the `.sha256` beside it too. To check that the archive was built by this repository's release
workflow, verify its provenance attestation with the [GitHub CLI](https://cli.github.com) before
you extract it:

```sh
gh attestation verify "pitwall-$version-$target.tar.gz" --repo DocisJP/pitwall
```

Any folder on your `PATH` will do in place of `~/.local/bin`. The macOS binaries are not signed:
`curl` leaves them runnable, but one downloaded with a browser needs
`xattr -d com.apple.quarantine pitwall` before macOS lets it run.

### From crates.io

```sh
cargo install pitwall-cli --locked
```

The crate is `pitwall-cli`; the command it installs is `pitwall`. (The crate named `pitwall` on
crates.io is a different project.)

### From source

```sh
cargo install --git https://github.com/DocisJP/pitwall --locked
```

`--locked`, here and above, builds with the dependency versions the project tests with.

## Quick start

1. Create a workspace:

   ```sh
   pitwall workspace new acme
   ```

2. Edit `~/.config/pitwall/workspaces/acme.toml` to taste, for example:

   ```toml
   [kind.claude]
   prefix = "E"
   dir = "~/work/acme"
   config_dir = "~/.claude"
   command = "claude -n {name}"
   busy_mark = "esc to interrupt"
   ```

3. Start two agents and open the panel:

   ```sh
   pitwall up claude 2    # E1 and E2
   pitwall                # the panel
   ```

4. Press `Enter` on an agent to attach to its terminal. `F12` (or your tmux prefix then `d`)
   brings you back.

With no workspace at all, the first command creates one called `default` with the built-in setup.
`pitwall config` prints the configuration in effect and says where it came from.

## Workspaces

A workspace is one name from which the config file, the state folder and the tmux server all
derive, so several people or projects can each have their own `E1` without seeing each other's
agents, labels or events.

| Thing | Where |
| --- | --- |
| Config | `$XDG_CONFIG_HOME/pitwall/workspaces/<name>.toml`, else under `~/.config` |
| Labels and events | `$XDG_STATE_HOME/pitwall/<name>/`, else under `~/.local/state` |
| tmux server | socket `pitwall-<name>` (`tmux -L pitwall-<name>`) |

A name is 1 to 32 of `a-z`, `0-9` and `-`, starting with a letter or digit.

### Which workspace a command uses

In this order:

1. `-w <name>` (or `--workspace`), on any command. It always wins.
2. The tmux server the command runs in, if it is a workspace's.
3. A `.pitwall` file in the current folder or above it, written by `pitwall workspace use`.
4. The only workspace, when there is just one.

If 2 and 3 disagree, or nothing picks one among several, it is an error that says so: a command
never guesses. `status` prints which workspace it used and why, as its first line:

```text
workspace acme (marker /home/x/work/acme/.pitwall)
```

`snapshot --json` and `events --json` carry the same name in a top-level `"workspace"` field.

Signal 2 needs nothing remembered: inside an agent's pane, the split view or a panel started in
tmux, `$TMUX` already names the workspace's server. It also works for a workspace that still uses
a legacy `socket` (see [below](#coming-from-a-config-file-and-state-folder)). Processes that
`pitwall` starts itself, such as the view's panes, their titles and `open --tabs`, are always
given `--workspace <name>` and never resolve it on their own.

With no workspace at all and no `-w`, the first command creates one called `default`.

### When it cannot pick

| Message | What to do |
| --- | --- |
| ``2 workspaces exist (acme, beta) and nothing picks one: pass --workspace <name>, or run `pitwall workspace use <name>` in this folder`` | Pass `-w`, or write a marker for this folder. |
| `--workspace names workspace nope, which does not exist (known: acme, beta)` | A typo, or `workspace new` first. A marker naming an unknown workspace says the same, with the marker's path. |
| `invalid workspace name "Bad": use 1 to 32 of a-z, 0-9 and -, starting with a letter or digit` | Names are lower case. |
| `tmux socket …/pitwall-acme says workspace acme, but marker …/.pitwall says beta: pass --workspace <name>, or fix the marker` | You are in one workspace's tmux server and another one's folder. Pass `-w`, or fix the marker. |
| `tmux socket pitwall-beta belongs to workspace beta, not acme: two workspaces reach one server. …` | Two configs point at one server, usually through a hand-edited `socket`. `pitwall workspace list` names the clash. |
| `socket = "" (the default tmux server) is not allowed: remove the line to use the workspace's own socket` | No workspace drives your own default tmux server. |
| `PITWALL_CONFIG is set, but pitwall no longer reads it: …` | See [below](#coming-from-a-config-file-and-state-folder): the message gives the exact `workspace new` line. |

### Which server is whose

The first `start` (or `up`) on a workspace's server tags it with the workspace's name, in the tmux
global option `@pitwall_workspace`. Every command checks the tag before it touches the server, and
refuses a server tagged with another name, so a stray `socket` line can never let one workspace
stop or type into another's agents. A server with no tag, such as one started before tags
existed, is accepted and tagged by its next `start`.

### Managing them

| Command | What it does |
| --- | --- |
| `pitwall workspace new <name> [--from FILE] [--state-from DIR] [--socket NAME]` | Creates a workspace from the built-in setup, or from a copy of `--from`. `--state-from` copies labels and events. |
| `pitwall workspace list [--json]` | Name, socket, state folder and running agents of each; `*` marks the one this shell picks. |
| `pitwall workspace show [<name>]` | The config and paths of a workspace. `pitwall config` is the same command. |
| `pitwall workspace use <name> [<dir>]` | Writes `<dir>/.pitwall` (default: the current folder). It holds only the name. |
| `pitwall workspace rm <name> [--purge]` | Removes the config; `--purge` also removes labels and events. Refuses while its server has sessions. |

Two workspaces may use the same agent prefixes, but never the same tmux socket: `new`, `list` and
`show` refuse that. `new` and `list` warn when two share an `antigravity` `data_dir` and `dir`,
since each can then show the other's last message.

### Coming from a config file and state folder

Earlier versions read `config.toml`, `PITWALL_CONFIG` and `PITWALL_STATE_DIR` (`AG_CONFIG` and
`AG_STATE_DIR` before the rename). The variables are now refused. Turn each setup into a
workspace once, then unset them:

```sh
pitwall workspace new acme --from ~/.config/pitwall/config.toml --state-from ~/.local/state/pitwall
```

The originals are copied, not moved; comments in the config are not carried over.

- A config with its own `socket` keeps it, so running agents stay reachable, and a shell inside
  that server already resolves to the workspace. Once they are restarted, delete the line to move
  to `pitwall-<name>`. `workspace list` marks a workspace still on such a socket with
  `(override)`.
- A config with no `socket`, or `socket = ""`, used your default tmux server, which no workspace
  drives. Agents left there are not listed: attach with `tmux attach -t <name>`, and start them
  again in the workspace.

## Agent names

An agent's name is its kind's prefix followed by a number: `E1`, `E2`, `G3`. The name is also the
name of its tmux session.

One agent with a fixed role can have a name and a command of its own, such as `Manager`, in an
[`[agent.<Name>]`](#agentname-optional) table.

## Commands

| Command | What it does |
| --- | --- |
| `pitwall` | Opens the panel. |
| `pitwall status [--json] [NAMES...]` | Prints one line per agent: state, what it is on, last message and cost. |
| `pitwall snapshot --json` | Prints every agent at this moment as one JSON document. |
| `pitwall up <KIND> <COUNT> [--dir D] [--model M] [--effort E]` | Makes sure the first COUNT agents of a kind run, starting only the missing ones. A `generic` kind is named with its table: `pitwall up generic.aider 2`. |
| `pitwall start <NAMES...> [--dir D] [--model M] [--effort E]` | Starts agents by name. |
| `pitwall attach <NAME>` | Opens an agent's terminal here. |
| `pitwall open [NAMES...] [--split \| --tabs \| --here] [--panels N]` | Opens agents side by side in one tmux view, in terminal tabs, or here. |
| `pitwall watch` | Waits until an agent finishes with a «terminado» line or stops on a question, prints it and exits. |
| `pitwall events [--json]` | Prints the log of «terminado» and waiting events, oldest first. |
| `pitwall clear <NAME>` | Gives an idle agent an empty context, the way its kind does: `/clear` for `claude`, `antigravity` and `codex`, a restart on a new session for `opencode` (it says so), the table's `clear` for `generic`. |
| `pitwall assign <NAME> <BRIEF> [--label TEXT]` | Pastes a brief file into an idle agent as its next turn and labels it. |
| `pitwall assign <NAME> --issue N` | Puts an agent on a [GitHub issue](#assigning-an-issue), in a worktree and branch of its own. |
| `pitwall diff <NAME>` / `pitwall diff --pr N` | Prints the [diff](#reading-a-diff) of an agent's branch, or of a pull request. |
| `pitwall restart <NAME>` | Ends the agent's process and starts a fresh one, same name, folder, model and effort. |
| `pitwall stop <NAME>` | Ends the agent's tmux session. |
| `pitwall label <NAME> <TEXT>` | Sets what an agent is on, shown in place of its first prompt; `--clear` removes it. |
| `pitwall graph ...` | Answers who calls a symbol, what a change can affect and which tests reach a file: [code graph](#code-graph). |
| `pitwall workspace ...` | Creates, lists, shows, picks and removes [workspaces](#workspaces). |
| `pitwall config` | The same as `pitwall workspace show`. |

Notes:

- `--dir` is the folder to start in. `--model` picks the model: for `antigravity` agents always,
  for the `claude`, `codex` and `generic` kinds when their `command` has `{model}`. `--effort`
  needs `{effort}` in the `command`, for `claude` (`low`, `medium`, `high`, `xhigh`, `max`) and
  `codex` (a word its model takes). A flag whose placeholder the command lacks is an error, not
  ignored. For `opencode` agents `--model` is [a variable](#kindopencode), and `--effort` is refused.
- `open` with no names takes every running agent, or the first N with `--panels`. One agent is
  attached here; several are split. `--tabs` works with Windows Terminal on WSL, and with iTerm2 or
  Terminal.app on macOS.
- `assign` refuses while the agent works or waits on a question, when its pane is in copy mode, or
  when the brief contains control characters. Without `--label`, the brief's first line is the
  label.
- After the paste, `assign` looks at the pane one last time and presses Enter only if it sees no
  question and, for `antigravity`, `codex` and `opencode`, the agent's input box. For `claude` and
  `generic` it cannot tell the input box, so a dialog that no mark names gets the Enter. When
  `assign` refuses here, the brief stays in the agent's input. `clear` looks for a question too
  before its Enter.
- `watch` and `events` recognise a line starting with `terminado` (Spanish for "finished") in the
  agent's last message. Tell your agents to end their handoff with it if you want the event.
- `title` and `follow` are hidden commands that pitwall's own tmux views call.
- `launch` is a hidden command that runs in the pane of an agent with a
  [`secret_env`](#api-keys-secret_env), and becomes the agent.

## Panel keys

| Key | Action |
| --- | --- |
| `j` / `k`, arrows | Move the selection (`g` / `G` for first / last) |
| `Enter` / `a` | Attach |
| `m` | Mark an agent; actions then apply to the marked ones |
| `s` / `t` | Split view / terminal tabs |
| `n` | New agents |
| `c` / `r` / `x` | Clear / restart / stop |
| `L` | Edit the label |
| `l` | Taller detail pane |
| `/` | Filter |
| `Space` | Action menu |
| `?` | Help |
| `q` / `Esc` | Quit |

## States

`working`, `waiting` (on a question only you can answer), `idle`, `stopped` (no tmux session) and
`unknown` (it could not be read, with the reason). `snapshot` also reports `dead`: the process
exited and its pane stayed. `status` marks a state with `(screen)` when it was read from the pane
rather than from files.

## GitHub issues and diffs

These need a [`[github]`](#github-optional) section in the workspace's config. pitwall reaches
GitHub through your own `gh` and never merges, pushes, comments or opens pull requests.

### Assigning an issue

```sh
pitwall assign E1 --issue 42 --dry-run   # the plan and the brief; no agent or worktree is touched
pitwall assign E1 --issue 42             # the plan, then [y/N]
```

pitwall reads the issue, fetches the base branch, and prints a plan: the issue, its author and
their permission on the repository, the worktree, the branch, the size of the brief and what
happens to the agent. It goes ahead on `y`, or with `--yes`; with no terminal and no `--yes` it
refuses.

Then it makes the worktree and branch, writes the brief to `briefs/` in the workspace's state
folder, records the assignment, and pastes the brief into the agent, labelled `#42 <title>`. The
brief holds your `rules` file and the issue's title, labels, author and body, cleaned and inside a
marked block that tells the agent to treat it as data. The issue's comments are left out. When
codegraph is installed, the brief also names [`pitwall graph`](#code-graph).

| The agent is | What happens |
| --- | --- |
| not running | It is started in its worktree. |
| idle in its worktree | It is cleared the way its kind does (`/clear` for `claude`; a restart on a new session for `opencode`, which waits until the new session shows it is idle), then briefed. `--keep-context` skips the clear, and is required for a kind with none. |
| idle in another folder | It is stopped and started in the worktree, so its conversation ends. |
| working or waiting | Refused. |

An agent pitwall starts this way gets the config's model and effort, not the ones it was started
with before.

| Flag | Does |
| --- | --- |
| `--dry-run` | Prints the plan and the brief and stops. It still fetches the base branch. |
| `--yes` | Goes ahead without asking. |
| `--base <BRANCH>` | The branch on the remote to start from. Default: `[github] base`, else the repository's default branch. |
| `--type <TYPE>` | The branch type. Default: from the labels (`bug` is `fix`, `documentation` is `docs`, `needs-design` is `design`, `chore` is `chore`), else `feat`. |
| `--owns <FILES>` | Comma separated paths, folders or globs the agent is expected to change, for `diff --owned`. Default: the issue's `Owned files:` line. |
| `--keep-context` | Leaves the agent's context when it is idle in its worktree already. |
| `--untrusted <VERSION>` | Needed when the author has no write access, see below. |

**Authors without write access.** `write`, `maintain` or `admin` permission on the repository
counts as write access. For anyone else, bots and unknown permissions included, the plan warns
that the text is untrusted, the branch gets no slug from the title, the issue's `Owned files:`
line is ignored, and you must name the version of the issue you read: run `--dry-run`, read the
brief, and pass the version the plan prints.

```sh
pitwall assign E1 --issue 42 --dry-run
pitwall assign E1 --issue 42 --untrusted <the version the plan printed>
```

`--untrusted` does not replace the confirmation. If the issue has changed since, the assignment
is refused.

**Folders and branches.** Each agent has one worktree, `<worktrees>/<workspace>/<agent>`, and each
issue one branch, `<type>/<N>-<slug>` (`fix/42-retry-the-poll`), or `<type>/<N>` without write
access or when the title has no ASCII word. Nothing is stashed or reset: a dirty worktree, a
worktree on another branch with commits no remote has, or an existing branch that is not the one
recorded for this agent and issue is refused. Running the same command again resumes the branch,
from the base recorded the first time.

**The folder trust question.** Claude Code asks before it works in a folder with no trusted folder
above it. pitwall never answers that: it stops and says so. Trust the `worktrees` folder once,
which covers every folder below it, or answer in the agent's pane (`pitwall attach E1`), then hand
over the brief with the `pitwall assign E1 <brief>` line the error prints.

### Reading a diff

```sh
pitwall diff E1            # the agent's branch against the base it was assigned from
pitwall diff --pr 57       # a pull request of the workspace's repository
```

`diff <NAME>` reads the record `assign --issue` wrote and runs `git diff` in the agent's worktree:
the commits on its branch, and its uncommitted changes to tracked files as a separate group. It
needs no network, and an agent with no record is an error. `diff --pr N` asks `gh` for the pull
request, fetches its head into `refs/pitwall/pr/N` in your clone (no local branch), and marks one
from a fork.

`--stat` lists the files without their hunks, `--json` prints the same as one JSON document, and
`--owned` marks with `!` the changed files outside the assignment's owned files and lists the
owned ones with no change. With no owned files recorded, it says so.

## Code graph

An agent that needs to know who calls a function can ask, instead of reading files to find out. The
command runs in any git worktree, from any agent's shell or yours, and needs no workspace:

```sh
pitwall graph callers retry_poll               # who calls it, as path:line
pitwall graph callers new --file src/poll.rs   # only the `new` defined in that file
pitwall graph impact retry_poll                # its callers, and theirs
pitwall graph tests src/poll.rs                # the test files that import it, directly or not
pitwall graph ask "how does a retry reach the queue"   # source and call paths
pitwall graph status                           # the engine, and the state of the index
```

pitwall indexes nothing itself. It runs [codegraph](https://github.com/colbymchenry/codegraph), which
you install, with its telemetry and update check turned off. pitwall never uses its `install`
command, so your agents' settings stay as they are.

The index is `.codegraph/` at the root of the worktree. The first question makes it, which takes
seconds, or minutes in a large repository, and every later one syncs it first, uncommitted edits
included. The folder ignores itself in git. Delete it to start over. A repository that commits a
`.codegraph`, or ships it as a symlink, is refused.

**Telling your agents.** An agent does not use a command it has not heard of. When codegraph is
installed, the brief of [`assign --issue`](#assigning-an-issue) names it. For every other session,
`pitwall graph skill` prints a skill file, and you choose where it goes:

```sh
mkdir -p ~/.claude/skills/code-graph ~/.agents/skills/code-graph
pitwall graph skill > ~/.claude/skills/code-graph/SKILL.md   # Claude Code, opencode
pitwall graph skill > ~/.agents/skills/code-graph/SKILL.md   # Codex, Antigravity, opencode
```

Those folders are from each tool's documentation. A `claude` agent with another `config_dir` reads
`<config_dir>/skills`. The same folders at the root of a repository work for that repository alone.

What cannot be answered is an error: no engine, an unknown symbol, a sync that failed. But **"no
callers found" does not mean unused.** A graph misses calls through function pointers, reflection,
some macros, HTTP, queues and SQL. `tests` follows imports, so where every test shares a helper it
lists nearly all of them.

## Configuration

Each [workspace](#workspaces) has one config file. Unknown keys are errors, and a file that does
not parse is never silently replaced by defaults.

The file needs a `[kind]` table with one sub-table per kind you use; a kind left out is not offered.
A leading `~` is expanded in every folder path.

### `[tmux]` (optional)

| Key | Default | Example | Meaning |
| --- | --- | --- | --- |
| `socket` | `pitwall-<name>` | `"agents"` | Overrides the workspace's socket, to reach agents already running elsewhere. A value with `/` is a socket path (`tmux -S`), anything else a socket name (`tmux -L`). `""` is refused. |

### Keys common to every kind

| Key | Default | Example | Meaning |
| --- | --- | --- | --- |
| `prefix` | required | `"E"` | Capital letters. No kind's prefix may start another's. |

Every kind also has a `command`, which tmux gives to a shell exactly as you wrote it. pitwall types
nothing into a pane whose program is a shell, so `assign` and `clear` refuse an agent whose shell
stays in front of it. Where tmux's shell is dash (its `default-shell`, taken from `$SHELL`) that can
happen with any `command`, the default ones included. Put `exec` before the agent, for every kind:
`command = "exec claude -n {name}"`, or `"cd x && exec agent"`. With `exec` the shell looks for a
program: an alias or a shell function does not work there.

### `[kind.claude]`

| Key | Default | Example | Meaning |
| --- | --- | --- | --- |
| `dir` | required | `"~/code/my-project"` | Where an agent starts unless `--dir` says otherwise. |
| `config_dir` | required | `"~/.claude"` | Claude Code's config folder. It is passed as `CLAUDE_CONFIG_DIR` unless it is `~/.claude`. |
| `command` | required | `"claude -n {name} --model {model}"` | The command to run. Must contain `{name}`. `{model}` and `{effort}` are optional; without them the command runs as written. |
| `model` | none | `"opus"` | What `{model}` becomes unless `--model` says otherwise. Needs `{model}` in `command`. |
| `effort` | none | `"high"` | What `{effort}` becomes unless `--effort` says otherwise: `low`, `medium`, `high`, `xhigh` or `max`. Needs `{effort}` in `command`. |
| `busy_mark` | required | `"esc to interrupt"` | Text on screen while a turn runs. Only used when the state files cannot be read. |
| `env` | `{}` | `{ ANTHROPIC_BASE_URL = "http://localhost:8080" }` | Extra environment for every agent. |
| `secret_env` | `{}` | see [API keys](#api-keys-secret_env) | API keys, each as the command that prints it. |
| `prices` | built-in list prices | see below | Dollars per million tokens by model id. Giving it replaces the whole built-in table. |

```toml
[kind.claude.prices.claude-sonnet-5-5]
input = 2.0
output = 10.0
cache_write_5m = 2.5
cache_write_1h = 4.0
cache_read = 0.1
```

### `[agent.<Name>]` (optional)

One claude agent with its own name and command, for a session with a fixed role:

```toml
[agent.Manager]
kind = "claude"
dir = "~/code/my-project"
command = "claude --resume 00000000-0000-4000-8000-000000000001 -n {name}"
```

| Key | Default | Example | Meaning |
| --- | --- | --- | --- |
| `kind` | required | `"claude"` | Only `claude` for now. The rest comes from `[kind.claude]`: `config_dir`, `env`, `secret_env`, `prices` and the others. |
| `dir` | the kind's `dir` | `"~/code/my-project"` | Where it starts unless `--dir` says otherwise. |
| `command` | required | `"claude -n {name}"` | The command to run. `{name}`, `{model}` and `{effort}` are optional. |

A name is a capital letter, then letters, digits, `-` or `_`, 32 at most. One that reads as a prefix
and a number, such as `E9`, is refused.

- The panel, `status` and `snapshot` list it first, also when it is stopped. `watch` reports it like
  any agent.
- `up` and the panel's new-agents form never start or touch it: use `pitwall start Manager`.
- `restart` runs its command again. With `--resume` the conversation comes back.
- `clear` and `assign --issue` are not offered. After a `/clear` typed by hand Claude Code has a new
  session id: put it in `command`, or the next restart brings the old conversation back.
- Before the first start, end the session you resume if it runs elsewhere, so that two processes do
  not share one conversation.

### `[kind.antigravity]`

| Key | Default | Example | Meaning |
| --- | --- | --- | --- |
| `dir` | required | `"~/code/my-project"` | Where an agent starts unless `--dir` says otherwise. |
| `command` | `"agy --mode auto --model {model}"` | `"agy --mode accept-edits --model {model}"` | The command to run. Must contain `{model}`. |
| `model` | `"gemini-4-neon-high"` | `"gemini-4-carbon-high"` | An id from `agy models`, used unless `--model` says otherwise. |
| `busy_mark` | `"esc to cancel"` | `"esc to cancel"` | Text at the bottom of the pane while a turn runs. agy keeps it in the last line under a dialog too, and a dialog that no mark names is found only when this text is in that last line. |
| `approval_mark` | `"Run this command?"` | `"Run this command?"` | Text on screen while a command waits for approval. |
| `data_dir` | `"~/.gemini/antigravity-cli"` | `"~/.gemini/antigravity-cli"` | The CLI's folder with its conversation databases. |
| `env` | `{}` | `{ MY_VAR = "1" }` | Extra environment for every agent. |
| `secret_env` | `{}` | see [API keys](#api-keys-secret_env) | API keys, each as the command that prints it. |
| `repo_settings` | `false` | `true` | Pass the start folder's `.agents/settings.json` to `agy`. The file comes with the repository, so turn this on only for repositories you trust. |

### `[kind.codex]`

```toml
[kind.codex]
prefix = "C"
dir = "~/work/acme"
model = "gpt-6.1-sol"
effort = "high"
```

| Key | Default | Example | Meaning |
| --- | --- | --- | --- |
| `dir` | required | `"~/work/acme"` | Where an agent starts unless `--dir` says otherwise. |
| `home` | `"~/.codex"` | `"~/.codex-acme"` | Codex's own folder, which must exist: Codex makes it when you log in. Always passed as `CODEX_HOME`, so that variable is refused in `env` and `secret_env`. |
| `command` | see below | | The command to run, as written: pitwall adds no flag to it. `{model}` and `{effort}` are optional. |
| `model` | none | `"gpt-6.1-sol"` | What `{model}` becomes unless `--model` says otherwise. |
| `effort` | none | `"high"` | What `{effort}` becomes unless `--effort` says otherwise. |
| `env` | `{}` | `{ MY_VAR = "1" }` | Extra environment for every agent. |
| `secret_env` | `{}` | see [API keys](#api-keys-secret_env) | API keys, each as the command that prints it. Codex takes one only through a provider's `env_key`: [example](#local-models-and-keys-by-kind). |

The default command is:

```sh
codex --no-daemon -m {model} -c model_reasoning_effort={effort} -c 'tui.terminal_title=["activity","run-state","thread-id","model"]'
```

If you write your own, keep two parts of it:

- `tui.terminal_title`, exactly as above. Codex then says in the terminal title what it is doing, and
  that is where pitwall reads the state. Without it every agent is `unknown`, and the reason names
  the setting.
- `--no-daemon`. Without it Codex may start a background server that keeps running after
  `pitwall stop`. The agent's row has a note when it is missing.

The sandbox (`-s`) and approvals (`-a`) are yours to choose in `command`; the default leaves Codex's
own. An agent is `idle` only while the title says so and Codex's empty prompt, `Ask Codex to do
anything`, is on screen with the cursor in it. With a draft in the prompt, or a menu, dialog or
editor open, it is `unknown`, and `clear` and `assign` type nothing. Codex asks whether to trust a
repository it has not worked in: pitwall reports it as `waiting` and never answers.

The last message, the model in use and the tokens come from the thread's rollout file under
`home`'s `sessions`, which Codex writes on the first turn. pitwall uses it only when a single file
matches the thread in the title and it ran in the agent's folder. If not, the state still works and
the row's note says why there is no last message. Codex records no price, so there is no cost: the
panel's detail pane and `status --json` show the tokens of the whole thread.

For a local model or an API key, see [the examples](#local-models-and-keys-by-kind).

`pitwall stop` ends Codex, but a shell command its turn was running can go on: press Esc in the
agent's pane first to end it too.

### `[kind.generic.<name>]`

Any other terminal agent that keeps a prompt on screen, set up from this file alone. Each tool gets
a table with a name and a prefix of its own, and its agents show the kind as `generic.<name>`. This
one was checked with Ollama 0.40.25:

```toml
[kind.generic.ollama]
prefix = "L"
dir = "~/work/acme"
command = "ollama run {model}"
model = "qwen3:1.7b"
idle_marks = [">>> Send a message (/? for help)"]
clear = "/clear"
```

| Key | Default | Example | Meaning |
| --- | --- | --- | --- |
| `dir` | required | `"~/code/my-project"` | Where an agent starts unless `--dir` says otherwise. |
| `command` | required | `"aider --model {model}"` | The command to run, as written but for `{model}`, which is optional. |
| `model` | none | `"ollama_chat/qwen3-coder"` | What `{model}` becomes unless `--model` says otherwise. Needs `{model}` in `command`. |
| `busy_marks` | `[]` | `["Waiting for"]` | Text in the last 3 lines while a turn runs. |
| `idle_marks` | `[]` | `["> "]` | A whole line among the last 3, spaces around it aside, while the tool waits at its prompt. |
| `question_marks` | `[]` | `["(Y)es/(N)o"]` | Text in the last 15 lines while the tool asks you something. |
| `clear` | none | `"/clear"` | The line that empties the tool's context, typed only when it is idle. Leave it out if it has none. |
| `env` | `{}` | `{ MY_VAR = "1" }` | Extra environment for every agent. |
| `secret_env` | `{}` | see [API keys](#api-keys-secret_env) | API keys, each as the command that prints it. |

The state is the first mark found, in this order: a question is `waiting`, a busy mark `working`, an
idle mark `idle`. With none of them it is `unknown`, and the reason names a list left empty. Blank
lines do not count, and an empty mark is refused.

- **Without `idle_marks` an agent is never `idle`**, so `assign` and `clear` refuse it.
- A mark that also shows in ordinary output gives a wrong state. Take marks from the tool's prompt
  or footer, and list every question it can ask: one that is not listed can pass for `idle`.
- pitwall looks for `question_marks` in the pane of every agent, of any kind, before it types there.
  Use text that only a question has.
- An answered question that stays on screen keeps the agent `waiting` until 15 lines have passed.
- pitwall does not know what the tool's input box looks like, and pasted text may hide the idle
  mark. So after the paste only a question mark, copy mode or a shell stops the Enter: with a dialog
  missing from `question_marks`, `assign` answers it.
- `assign` needs a tool that asks for bracketed paste, as with any kind, and a `command` that does
  [not leave a shell in the foreground](#keys-common-to-every-kind): end a wrapper script with
  `exec`.
- pitwall cannot know such a tool's last message, cost or session, nor a model switched inside it:
  `model` is the one it started with. With no last message there is no «terminado» event.

### API keys: `secret_env`

`env` is not for secrets. Its values are passed to tmux on the command line, where other processes
can see them, and stay in the session's environment. A key goes in `secret_env`, a table that any
kind takes, as the command that prints it:

```toml
[kind.opencode.secret_env]
OPENAI_API_KEY = ["/usr/bin/security", "find-generic-password", "-s", "acme-openai", "-w"]
```

`["pass", "show", "acme/openai"]`, `["op", "read", "op://acme/openai/key"]` or
`["cat", "/home/x/.keys/openai"]` work the same way.

Each time an agent starts or restarts, from any terminal or the panel, pitwall runs the command in
the agent's pane, sets the variable there and becomes the agent. The key is in no command line, no
tmux environment, no log and no error, and pitwall does not keep it.

- The command is a program and its arguments, not a shell line: no `~`, `$VAR` or pipes. It runs
  with the environment of the workspace's tmux server, except `PATH`, which is that of the shell
  or panel that asked for the start. Give the program's full path if those may differ. A `start`
  also takes `SSH_AUTH_SOCK` and `DISPLAY` from that shell, and a `restart` keeps the ones of the
  start. The command also sees the kind's `env`, so a `HOME` set there for the agent is the
  command's too. A `PATH` set there is not: the shell's replaces it.
- The key is the first line it prints: at most 8 KiB, not empty, no control characters.
- It has 60 seconds, and can ask for a password in the pane, on the terminal (`/dev/tty`). What it
  writes to stderr is dropped, so a prompt written there does not show. Meanwhile the agent is
  `unknown`, with a reason that says so, and takes no work.
- **Type in the pane only what the command asks for.** What it does not read goes to the agent as
  soon as it starts, so a password typed too late can end up at the model's provider.
- If it fails, the agent does not start: with no key it could fall back to a login and bill another
  account. `start` has already returned by then, so the agent shows as `stopped`, and its pane
  (`pitwall attach <NAME>`) names the variable, the program and its exit status. Run the command
  yourself to see what it says.
- A name may not be in both `env` and `secret_env`, nor be one that chooses what runs: `PATH`,
  `LD_*`, `DYLD_*` or `PITWALL_*`. `GH_TOKEN`, `GITHUB_TOKEN`, `GH_ENTERPRISE_TOKEN` and
  `GITHUB_ENTERPRISE_TOKEN` are refused too: these four names, not a token under another.
- Every start, restart and clear reads the config file again, also from a panel that was already
  open. If the file cannot be used, nothing is started and the running agent stays as it is.

**If the key was in `env` before**, move it to `secret_env`, then `pitwall stop` and `pitwall start`
each agent. A `restart` is not enough: the old value stays in the tmux session's environment until
the session ends. Then replace the key at the provider, since other processes could see the old one.

`workspace show` and `config` print each `env` name with `***` for its value, and each `secret_env`
command as its program with `***` for its arguments. That hides them from your screen and nowhere
else. pitwall creates a new config readable by you alone (0600), and keeps its state folder at 0700
and its state files at 0600.

**With Claude Code, prefer its own `apiKeyHelper` setting.** It runs the same kind of command, and
the key is then never in the agent's environment. With `ANTHROPIC_API_KEY` in `secret_env`, Claude
Code asks once whether to use the key (the agent shows as `waiting`). The option it marks is
`No (recommended)`: choose `Yes`, and from then on the key wins over your login.

**With Codex, `OPENAI_API_KEY` alone does nothing.** Its own `openai` provider ignores the variable:
a saved login is used instead, and with none the sign-in screen appears. A provider of your own with
`env_key` takes the key, and then the key wins over a saved login.

**With opencode, a saved account beats the key**, by its documentation (not tried here). If you once
logged in to that provider in opencode, its agents would go on using, and billing, that account,
whatever `secret_env` gives them. Remove the saved account first.

**An agent can read its own key.** The variable is in its environment, so whatever it runs can read
it, and text it reads on a web page or in an issue can ask it to send the key somewhere. Any program
running as you can read it too. If the agent prints the key, it is in its transcript and pane, which
pitwall shows and stores: pitwall does not know the value and cannot remove it. Give agents a key of
their own, with a spending limit set at the provider; pitwall enforces none. For Claude Code,
`CLAUDE_CODE_SUBPROCESS_ENV_SCRUB=1` in `env` is documented to keep such variables from the commands
it runs.

### Local models and keys, by kind

Each example ran through pitwall on macOS: the local ones with `qwen3:1.7b` on Ollama 0.40.25, the
ones with a key against a local server that recorded which key arrived, never a real provider.

**Give Ollama a larger context first.** Its default can be 4,096 tokens (it depends on the machine's
memory), and these agents send more than that before you type anything:

```sh
OLLAMA_CONTEXT_LENGTH=32768 ollama serve
```

| Kind | First message | With 4,096 | With 32,768 |
| --- | --- | --- | --- |
| `claude` | 11,800 tokens | Ollama drops most of it and **says nothing**: the agent works without its instructions | works |
| `codex` | 4,900 tokens | an error: `exceeds the available context size` | works |
| `opencode` | 4,300 tokens | drops half of it and **says nothing** | works |
| `generic`, `ollama run` | your text only | works | works |

That is room for one short turn. For real work Ollama recommends 64k for Codex and opencode, which
needs a model that takes it: `qwen3:1.7b` stops at 40,960. `ollama ps` shows the context in use. A
model this small only shows that the setup works.

**claude** (2.1.353). The token is any text, and not a secret. Do not leave it out: Claude Code then
sends your saved login's token to that address.

```toml
[kind.claude]
prefix = "E"
dir = "~/work/acme"
config_dir = "~/.claude"
command = "claude -n {name} --model {model}"
model = "qwen3:1.7b"
busy_mark = "esc to interrupt"
env = { ANTHROPIC_BASE_URL = "http://localhost:11434", ANTHROPIC_AUTH_TOKEN = "ollama" }
```

With a key, replace `env` and `model` by the line below. For a gateway that wants a bearer token, name
`ANTHROPIC_AUTH_TOKEN` in it instead: that one wins over a login with no question.

```toml
secret_env = { ANTHROPIC_API_KEY = ["pass", "show", "acme/anthropic"] }
```

**codex** (0.179.0). Ollama must have the Responses API (0.13.4 or later).

```toml
[kind.codex]
prefix = "C"
dir = "~/work/acme"
model = "qwen3:1.7b"
command = '''codex --no-daemon --oss --local-provider ollama -m {model} -c 'tui.terminal_title=["activity","run-state","thread-id","model"]' '''
```

With a key, use the default `command` and a Codex folder of its own, so your own Codex stays as it is:

```toml
[kind.codex]
prefix = "C"
dir = "~/work/acme"
home = "~/.codex-acme"
model = "gpt-6.1-sol"
effort = "low"
secret_env = { OPENAI_API_KEY = ["pass", "show", "acme/openai"] }
```

and in `~/.codex-acme/config.toml`, where the provider's name may not be `openai` and its server must
have the Responses API:

```toml
model_provider = "acme"

[model_providers.acme]
name = "Acme"
base_url = "https://llm.acme.example/v1"
wire_api = "responses"
env_key = "OPENAI_API_KEY"
```

**opencode** (2.5.1). It finds Ollama on its default port by itself. Both need the
`"model": "{env:OPENCODE_MODEL}"` line in [opencode's own config](#kindopencode).

```toml
[kind.opencode]
prefix = "O"
dir = "~/work/acme"
model = "ollama/qwen3:1.7b"
```

With a key, name the provider's variable:

```toml
model = "openai/gpt-5"
secret_env = { OPENAI_API_KEY = ["pass", "show", "acme/openai"] }
```

**generic**. `ollama run` needs no key: the `[kind.generic.ollama]` table [above](#kindgenericname) is
the whole example. A tool that wants one takes it from the variable its own manual names, in the same
`secret_env` line; pitwall cannot say whether a login saved in that tool wins over it.

### `[github]` (optional)

```toml
[github]
clone = "~/work/acme"
rules = "~/work/acme-rules.md"
```

| Key | Default | Example | Meaning |
| --- | --- | --- | --- |
| `clone` | required | `"~/work/acme"` | Your main checkout. Agents' worktrees are added from it. |
| `repo` | from the remote | `"acme/widgets"` | `[HOST/]OWNER/NAME`, for GitHub Enterprise, forks or SSH aliases. A remote URL that names another repository is an error. |
| `remote` | `"origin"` | `"upstream"` | The remote pitwall fetches from. |
| `base` | the default branch | `"main"` | The branch issue branches start from. |
| `worktrees` | `<clone>-wt` | `"~/work/acme-wt"` | Where the agents' worktrees go. Must be an absolute path. |
| `rules` | none | `"~/work/acme-rules.md"` | A file put verbatim in every issue brief, at most 256 KiB. Its text is yours and trusted. |
| `gh` | `"gh"` | `"/usr/local/bin/gh"` | The `gh` binary: a name on `PATH` or a path. |

### Environment variables

| Variable | Effect |
| --- | --- |
| `PITWALL_TMUX` | Path of the `tmux` binary. Default: the first on `PATH`, else the Homebrew and system locations. |
| `PITWALL_CODEGRAPH` | Absolute path of the `codegraph` binary. Default: the first on `PATH`, relative folders left out. |
| `PITWALL_CLAUDE_CMD` | Replaces `kind.claude.command`, for dry runs: `PITWALL_CLAUDE_CMD='sleep 600' pitwall up claude 2`. |

## Themes

The panel and the tmux pane titles share one theme. A theme changes colours and glyphs, never the
layout.

| Name | Look |
| --- | --- |
| `neon-rain` (default) | Magenta and cyan on deep violet, heavy borders |
| `sodium` | Amber and chartreuse on umber, double borders |
| `black-ice` | Phosphor green on black, single borders |
| `white-noise` | Ink, magenta and teal on bleached lavender, single borders; light, and paints its own background |
| `classic` | Rounded borders on your terminal's own background |
| `mono` | No colour: bold, dim and reverse only |

![The panel in each built-in theme: neon-rain, sodium, black-ice, white-noise, classic and mono](docs/assets/themes.png)

Pick one in the config file, and override any colour of it as `"#rrggbb"`:

```toml
[theme]
name = "sodium"

[theme.colors]
accent = "#00f0ff"
```

The colour slots are `working`, `waiting`, `idle`, `stopped`, `unknown`, `accent`, `border`,
`text`, `muted`, `surface` and `background`. An unknown theme, an unknown slot or a bad colour is
an error. `mono` takes no overrides.

[`NO_COLOR`](https://no-color.org), set to any non-empty value, forces `mono`.

The line shown while you are attached to an agent keeps the `neon-rain` colours whatever the theme.

### `[kind.opencode]`

| Key | Default | Example | Meaning |
| --- | --- | --- | --- |
| `dir` | required | `"~/code/my-project"` | Where an agent starts unless `--dir` says otherwise. |
| `command` | `"opencode --standalone --session {session}"` | same | The command to run. Must contain `{session}`: pitwall makes an id for each start and reads that session's row, so two agents in one folder never mix. `--standalone` gives each agent a private server; without it they share one background service, with an environment of its own. |
| `model` | none | `"ollama/qwen3:1.7b"` | `provider/model`, used unless `--model` says otherwise. See below. |
| `data_dir` | `"~/.local/share/opencode"` | same | opencode's folder, with `opencode.db`. |
| `env` | `{}` | `{ MY_VAR = "1" }` | Extra environment for every agent. `OPENCODE_MODEL` is refused here: use `model`. |
| `secret_env` | `{}` | see [API keys](#api-keys-secret_env) | API keys, each as the command that prints it. `OPENCODE_MODEL` is refused here too. A saved opencode account beats the key. |

opencode's interactive command has no `--model` flag. pitwall sets the variable `OPENCODE_MODEL`
from `--model` (or `model`), and it only does something when your opencode config says so:

```json
{ "model": "{env:OPENCODE_MODEL}" }
```

Checked on opencode 2.5.1 with a local Ollama model. Without that line opencode ignores the
variable and runs its own default; pitwall then shows the model it really runs, and a note says it
is not the one asked for. Only pitwall sets `OPENCODE_MODEL` for its agents, but a variable already in
the tmux server's own environment reaches an agent started with no model, and the row shows the
model it really runs only after its first turn.

How the state is read: pitwall gives each start a session id of its own (`ses_…`, kept in the tmux
option `@pitwall_session`) and reads that one row of `opencode.db`, together with the screen. The
database says whether a turn runs, the screen whether a permission question is open and whether
this pane is that session at all. What it cannot prove is `unknown` with the reason, never `idle`:
a killed opencode leaves its row running, and a `/new` typed by hand starts a session pitwall does
not follow, so the row says idle while the screen works. `clear` is therefore a restart in a new
session, not a `/new`, and says so. `assign` knows the input box by the corner (`╹`) under its left
border, which a theme with a transparent background does not draw: there it refuses. The cost is
opencode's own figure, marked `~`; it is not the bill, and it is `0` (not shown) for a local model
and for a subscription.

A repository's own opencode config and plugins load **without a trust question**. Start agents
only in folders you trust.

For a local model or an API key, see [the examples](#local-models-and-keys-by-kind).

Colours are exact where `COLORTERM` is `truecolor` or `24bit`, else the nearest of the 256.

## Supported kinds

| Kind | Runs | State read from | Cost |
| --- | --- | --- | --- |
| `claude` | Claude Code | Its session and transcript files; the screen as a fallback and for questions | Estimate at API list prices, marked `~` |
| `antigravity` | Antigravity CLI (`agy`) | The screen; last message from its SQLite files | Not shown |
| `codex` | Codex CLI (`codex`) | The terminal title; the screen for questions; last message from its rollout files | Tokens only |
| `generic.<name>` | Any CLI that keeps a prompt on screen | The screen, by the marks in your config; no last message | Not shown |
| `opencode` | `opencode` | Its SQLite database and the screen | opencode's own figure, marked `~`; not shown when 0 |

The `claude`, `antigravity`, `codex` and `opencode` readers depend on internal file formats and screen text of those
tools, not on a public API. A new release of either can break them.

A repository's `.agents/settings.json` is passed to `agy` only when you choose it: with
`repo_settings = true` in `[kind.antigravity]`, an agent that starts or restarts in a folder that has
the file gets it with `--settings` (unless `command` already has one), and its row's note says so.
See [SECURITY.md](SECURITY.md).

## Privacy

To show what each agent is doing, pitwall reads its transcripts and conversation databases, including the **last
message** and the **first prompt**, and captures the text of its tmux pane. For Claude Code it opens
`sessions/<pid>.json` and the transcripts under `projects/`. For a `generic` agent it reads the pane and nothing else. It **never reads the session key
files** (`<pid>.<hash>.key`). For opencode it reads named columns of one session's rows in
`opencode.db`, and never its `credential` table or its `service.json`. For Codex it opens the
rollout files under `sessions/` and never `auth.json`, `history.jsonl` or its memories.

pitwall makes no network calls of its own and sends no telemetry. With a `[github]` section, its
GitHub commands reach the network through your `gh` and `git`. It stores labels and events
locally, and `assign --issue` also keeps each brief, with the issue's text, and the assignment
record in the workspace's state folder. `graph` has codegraph read the source of the worktree it runs
in and keep an index there. The output of `status`, `snapshot`, `watch` and `events` can contain text from your agents'
conversations, so check it before pasting it anywhere. Details are in [SECURITY.md](SECURITY.md).

## Contributing

Contributions are welcome. Open an issue before anything non-trivial, and expect to show evidence
that a change works: the rules are in [CONTRIBUTING.md](CONTRIBUTING.md). Report vulnerabilities
privately, as [SECURITY.md](SECURITY.md) describes.

## License

Licensed under either of

- [Apache License, Version 2.0](LICENSE-APACHE)
- [MIT license](LICENSE-MIT)

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in
this work by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without
any additional terms or conditions.
