# Design: any coding agent

Status: built. All of section 7 is in: the `generic`, `codex` and `opencode` kinds, `secret_env` with
its launcher, and the README's examples. The text is the design as it was agreed, corrected where the
work showed otherwise; the README says how to use the result. SECURITY.md is changed on its own, by
the maintainer. Line numbers are those of `c06faf3`.

## Goal

pitwall drives Claude Code and Antigravity today. This adds, in order: a `generic` kind that works
with any terminal agent from config alone, a `codex` kind and an `opencode` kind that also read what
those tools write, and a way to give an agent an API key without the key passing through tmux.

One rule holds everywhere: what pitwall cannot prove is `unknown` with the reason, never `idle`.

How each claim about another tool was checked is marked like this:

- **[ran]**: seen on the real CLI, with a scratch home, a private tmux server and a fake or local
  model, on macOS: `codex-cli 0.179.0`, `opencode 2.5.1`, tmux 3.8, ollama 0.40.25.
- **[source]** / **[docs]**: read, not run. Codex at tag [`rust-v0.179.0`][cx], opencode at tag
  [`v2.6.6`][oc], one minor series newer than the binary that was run.

## 1. What a kind provides today

A kind is a row of functions, `Kind` in `src/kinds/mod.rs`, listed in `KINDS`.

| Part | Required | Claude Code | Antigravity |
| --- | --- | --- | --- |
| Name and prefix | yes | `claude` | `antigravity` |
| Start command | yes | must hold `{name}`; `{model}`, `{effort}` optional | must hold `{model}` |
| State (`read`, never fails) | yes | session file, then screen | bottom of the screen |
| Working | yes | file says `busy`, or busy mark | busy mark |
| Idle | yes, to receive work | file says `idle` | idle mark |
| Waiting | yes | question marks on screen | question marks on screen |
| Proof of idle | yes, to receive work | the file only (`screen_idle_is_proof: false`) | the idle mark (`true`) |
| Question marks (`prompt_marks`) | yes | built in | built in, plus `approval_mark` |
| Bracketed paste | yes, to receive work | tmux reports it (3.7 or later) | same |
| Folder trust question | if the CLI asks one | reported, never answered | reported, never answered |
| Last message | no | transcript | SQLite, through `sqlite3` |
| Model | no | transcript | status line |
| Cost | no | estimate from tokens | none |
| Session id | no | session file | conversation id |
| `clear` | no | types `/clear` | types `/clear` |
| `restart` | no | same name, folder, model, effort | same folder and model |
| Resume a conversation | no | not offered | not offered |

An optional part that is missing costs a feature, and pitwall must say so rather than fill it in: no
last message means no «terminado» event, no `clear` means `assign --issue` needs `--keep-context` or
a restart.

**Kind-specific code outside `src/kinds`.** Every new kind would add a branch to each of these, so
step 1 moves them behind the `Kind` row first:

- `src/config.rs`: `KindsConfig`, home expansion, the prefix overlap check, the template.
- `src/kinds/mod.rs`: `prompt_marks` names both kinds; `clear_if_idle` types `/clear` itself.
- `src/workspace_cmd.rs`: `mask_env` lists the kinds whose `env` it hides. A kind left out would
  **print its values**, so this must walk all kinds, not a list.
- `src/tui/app.rs`: the new-agents form shows Model only for `"antigravity"`.
- `src/service.rs`: `TRUST_QUESTION` is Claude Code's. Codex asks with the same words **[ran]**.
- `src/main.rs`: help text.

## 2. The `generic` kind

Config and screen only. Any program that keeps a prompt on screen works: aider, a local model REPL,
a CLI released tomorrow.

```toml
[kind.generic.aider]
prefix = "A"
dir = "~/work/acme"
command = "aider --model {model}"
model = "ollama_chat/qwen3-coder"        # needs {model} in command
busy_marks = ["Waiting for"]
idle_marks = ["> "]                      # matched against a whole trimmed line
question_marks = ["(Y)es/(N)o"]
clear = "/clear"                         # typed only when idle; leave it out if there is none
env = {}
```

The marks above are an example, not checked against aider.

Tables are named (`generic.aider`, `generic.repl`) so two such tools can run side by side. A single
`[kind.generic]` table is less code, but changing to named tables later would break every config that
uses it. The kind's functions already receive the agent's name, so they find their table by prefix;
`AgentState.kind` stops being `&'static str`.

State comes from the last non-empty lines of the pane, first match wins:

| On screen | State |
| --- | --- |
| A question mark | `waiting` |
| A busy mark | `working` |
| An idle mark, and nothing above | `idle`, and it counts as proof |
| None of them | `unknown`: "no configured mark on screen" |
| No `idle_marks` configured | never `idle`; `unknown`: "no idle_marks configured" |

What it cannot know, and shows as empty: last message, cost, session id, the model in use (it shows
the one it was started with). Therefore no «terminado» event: scraping the last line of a screen
would let any text on it, such as a quoted brief, announce that work is done.

Limits to document: a mark that also appears in ordinary output gives a wrong state, so marks should
come from the CLI's footer; a CLI that does not turn on bracketed paste is refused by `assign`, as
today. Empty marks are refused when the config loads, because an empty string matches every line.
`clear` is one line of printable text.

## 3. The `codex` kind

### Start

```toml
[kind.codex]
prefix = "C"
dir = "~/work/acme"
home = "~/.codex"          # always passed as CODEX_HOME
command = '''codex --no-daemon -m {model} -c model_reasoning_effort={effort} -c 'tui.terminal_title=["activity","run-state","thread-id","model"]' '''
model = "gpt-6.1-sol"
effort = "high"
```

- `--no-daemon` is needed. Without it Codex can start a shared background server; one was still
  running after its tmux server had gone **[ran]**. An agent would then outlive `stop`, and would
  use the server's environment instead of its own.
- `-m`, `-c`, `-s` (sandbox), `-a` (approvals), `--oss` and `--local-provider` are in `--help`
  **[ran]**. Effort is a config key, `model_reasoning_effort` **[source]**.
- pitwall adds no sandbox or approval flag. Those are the user's choice, in `command`.

### State: the terminal title

The title setting above makes Codex say what it is doing in a fixed form, which pitwall reads with
tmux's `#{pane_title}`. All of these were seen **[ran]**:

| Title | Meaning | State |
| --- | --- | --- |
| `Ready \| 01a298f5-863e-7ac2-b4ef-ef4f2... \| <model>` | at the prompt | `idle`, and it is proof |
| `⠴ Working \| …` | a turn runs | `working` |
| `[ . ] Action Required \| …` (the dot blinks) | an approval is open | `waiting` |
| anything else | setting missing, starting up, a dialog | the screen's question marks, else `unknown` |

`Starting`, `Thinking` and `Waiting` also exist **[source]**. `Waiting` means "waiting for a
background terminal", so it is `working`, not a question.

Why the title and not the alternatives:

- **The rollout file** has no record of an approval request **[ran]**, does not exist until the first
  turn **[ran]**, and a killed Codex leaves a turn open in it for ever **[ran]**.
- **Screen text** changes with width, theme and what is typed. It stays as the fallback for questions
  only: "Would you like to run the following command?", "Press enter to confirm or esc to cancel",
  "Trust this folder?" **[ran]**.
- **Hooks and `notify`** need changes to the user's Codex config, and hooks need a trust decision.

Do not add `thread-name` to the title: a model writes it.

### Last message, model, tokens: the rollout

`$CODEX_HOME/sessions/YYYY/MM/DD/rollout-<time>-<thread id>.jsonl` **[ran]**, one JSON object per
line: `{timestamp, type, payload}`. Fields used, all **[ran]**:

| Line | Used for |
| --- | --- |
| `session_meta`: `id`, `cwd` | check that the file is this agent's |
| `turn_context`: `model` | model |
| `event_msg` / `task_complete`: `last_agent_message` | last message, «terminado» |
| `event_msg` / `task_started`, `turn_aborted` | whether the last message is from the last turn |
| `token_usage_record`: `usage`, `model` | tokens |

The title carries the first 29 characters of the thread id. pitwall checks them against
`[0-9a-f-]`, and uses the file only if exactly one name matches and its `cwd` is the agent's folder.
Otherwise state still works and the last message is empty. Old files may be compressed to
`.jsonl.zst` or moved to `archived_sessions` **[source]**; a live one is not, so pitwall ignores
both. Codex also keeps SQLite files with a version in the name (`state_5.sqlite`); not used.

### Clear, restart, resume

- Clear: `/clear`, when idle. It starts a new thread, and the title shows the new id **[ran]**.
- Restart: same folder, model and effort.
- `codex resume <id>` exists **[ran, `--help`]**. Not offered, as for the other kinds.
- Bracketed paste is on, and a pasted three-line brief stayed one message **[ran]**.

### Local model

```sh
codex --no-daemon --oss --local-provider ollama -m <model>
```

This ran a full turn with `qwen3:1.7b` **[ran]**. Conditions:

- **Ollama 0.13.4 or newer.** With 0.8.0 Codex exits: "Ollama 0.8.0 is too old" **[ran]**.
- **The Responses API** (`/v1/responses`). `wire_api = "chat"` is refused **[ran]**, so an
  OpenAI-compatible server that has only `/v1/chat/completions` does not work with Codex.
- **Context: 64k tokens** is what [Ollama recommends][ol-cx]. A one-line prompt already sent about
  4,900 tokens, so Ollama's 4,096 default (under 24 GiB of VRAM, [docs][ol-ctx]) fails on the first
  turn, with Codex showing `Reconnecting...` **[ran]**. 32k was enough for that one turn **[ran]**.
  Codex assumed a 258,400 token window whatever the server had **[ran]**, so its "context left" is
  wrong unless `model_context_window` is set.

For another server, define `[model_providers.<id>]` with `base_url` and `wire_api = "responses"`
([docs][cx-adv]). `ollama`, `lmstudio` and `openai` are reserved ids.

## 4. The `opencode` kind

### Start

```toml
[kind.opencode]
prefix = "O"
dir = "~/work/acme"
data_dir = "~/.local/share/opencode"
command = "opencode --standalone --session {session}"
```

- `--standalone` runs a private server for this agent. The default is one background service shared
  by all, with its own environment ([docs][oc-prov]); a key or a stop would then not be per agent.
- `--session <id>`: "to continue, or to create if it does not exist". pitwall makes the id
  (`ses_` and 26 random letters and digits) and keeps it in a tmux option, `@pitwall_session`, so it
  knows which row is this agent's. An id of our own was accepted and used **[ran]**. Two agents in one
  folder therefore never get mixed up, unlike Antigravity's match by folder.
- **There is no `--model` flag** on the interactive command **[ran, `--help`]**. The model is the
  config's `"model": "provider/model"`. To choose one per agent, the user writes
  `"model": "{env:OPENCODE_MODEL}"` in their opencode config and pitwall sets that variable from
  `--model`. Without that line pitwall refuses `--model`, as it does today when `{model}` is missing.
  Substitution is **[docs]**; try it on the real CLI in step 5. There is no effort option at that level.

### State: SQLite, with the screen for questions

`<data_dir>/opencode.db`, WAL mode, table `session_v2`, one row by primary key **[ran]**:

| Columns | Meaning |
| --- | --- |
| `time_busy > coalesce(time_idle, -1)` | a turn runs |
| `idle_outcome` | `succeeded`, `failed` or `interrupted` |
| `cost`, `tokens_*` | totals for the session |
| `model` | JSON with `id` and `providerID` |

The last message is the newest `assistant` row of `session_message` and its `text` parts.

| Database | Screen | State |
| --- | --- | --- |
| not running | no question, no busy mark | `idle`, and it is proof |
| not running | `esc interrupt` | `unknown`: another session is open in this pane (see Clear) |
| not running, or no row yet | the prompt's `Ask anything…` | `idle`, and it is proof |
| running | `esc interrupt` | `working` |
| running | `Permission required` | `waiting` |
| running | neither | `unknown` |
| unreadable, or a column is missing | any | the screen's question and busy marks, else `unknown` |

Both sources are needed: a permission request is not in the database, which says "running" while the
question is open **[ran]**; and a killed opencode leaves its row "running" for ever **[ran]**. A dead
pane is `stopped` before any of this is read.

### Clear, restart, resume

- **Clear is a restart with a new session id.** `/new` works, but opencode then picks the id itself
  **[ran]**, and pitwall would read the old conversation. If the user types `/new` in the pane, the
  row stays idle while the screen works: that is the `unknown` row in the table above.
- Restart also starts a new session. Resume would be the same `--session` id; not offered yet.
- Bracketed paste is on; a multi-line paste shows as `[Pasted ~3 lines]` **[ran]**, so the check
  before Enter must not look for the brief's text.
- The title is `OC | <title>`, written by a model. Not used.
- No folder trust question appeared **[ran]**. Project config and plugins in a cloned repository are
  therefore loaded without asking; the README should say so.

### Local model

Ollama on its default port is found by itself; `"model": "ollama/qwen3:1.7b"` ran turns with Ollama
0.8.0 and with 0.40.25 **[ran]**. It uses `/v1/chat/completions`, so any OpenAI-compatible server
works through a provider with a `baseURL` **[ran, with a fake server]**.

**Context: 64k or higher**, [says Ollama][ol-oc]. A one-line prompt was 4,299 tokens. With 4,096 Ollama
cut it to 2,050 and answered as if nothing had happened, which only its log says; 32k was enough for
that one turn **[ran]**.

## 5. API keys

### What each CLI reads

| Kind | Key | Login and key both present | Prompt |
| --- | --- | --- | --- |
| `claude` | `ANTHROPIC_API_KEY`; `ANTHROPIC_AUTH_TOKEN` for a gateway; `apiKeyHelper`, a setting that names a command | **The key wins**, once approved; so does the auth token, with no question **[ran]**. Order: auth token, API key, helper, login ([docs][cl-auth]) | Asks once to approve `ANTHROPIC_API_KEY`, with `No (recommended)` marked **[ran]**, and remembers the answer |
| `codex` | A provider's `env_key`, or its `auth` command ([docs][cx-adv]). **Not `OPENAI_API_KEY` by itself**: with it set and no login, the sign-in screen appears **[ran]**; the variable only fills in the key form there **[source]**. The interactive CLI also ignores `CODEX_API_KEY` **[ran]** | **`env_key` wins** over a saved API key or ChatGPT login, also with `requires_openai_auth`. **The login wins** with the `openai` provider: a saved API key was sent, not the variable's **[ran, made-up logins and a fake server]** | Sign-in screen when the provider wants a login and there is none |
| `opencode` | The provider's variable, such as `ANTHROPIC_API_KEY`; or `{env:NAME}` and `{file:path}` in its config | **The saved account wins** over the variable ([docs][oc-prov]) | None seen |
| `generic` | Whatever that CLI reads | Its own rule | Add its text to `question_marks` |

Two consequences. For Codex the user needs a provider entry with `env_key = "OPENAI_API_KEY"` under a
name of their own, since `openai` is reserved. And for opencode, a saved account **silently** beats
the key, so work can be billed to the wrong account; the README must say so.

Claude Code's approval question must be added to its question marks, or an agent started with a key
hangs as `unknown`. Its text was seen with a dummy key **[ran]**.

### How a key gets in

`env` cannot carry it. Its values are arguments of the `tmux` command, and `new-session -e` also
leaves them in `tmux show-environment` **[ran]**.

All three options need the same piece: a small launcher, `pitwall launch`, that runs **inside the
pane** in place of the agent's command, gets the key, sets the variable in its own process, and
replaces itself (`exec`) with the command. A stand-in for it showed the value in no argv, in no
tmux environment, and not in the pane's start command **[ran]**. They differ in where the launcher
gets the value:

| | (a) variable of pitwall's own environment | (b) command that prints the key | (c) file with mode 0600 |
| --- | --- | --- | --- |
| Config holds | a variable name | a command and its arguments | a path |
| argv, `ps` arguments | no | the command, never the value | no |
| `tmux show-environment` | **yes** (`-g`), if the variable was set when the tmux server started **[ran]** | no | no |
| Log, event, error | no, if errors name the variable only | no, if stdout and stderr are never quoted | no, if errors name the path only |
| `config`, `workspace show` | the name | program name, arguments as `***` | the path |
| Reaches the launcher | **not by itself**: the pane inherits the tmux server's environment, not pitwall's **[ran]**. Needs a second channel, a pipe or a temporary file | a pipe from the child | reads the file |
| Restart from another terminal or the panel | fails if that shell lacks the variable | works | works |
| At rest | in a shell profile, usually | in the Keychain or a password manager | plain text on disk |

**Recommendation: (b).**

```toml
[kind.codex.secret_env]
OPENAI_API_KEY = ["security", "find-generic-password", "-s", "acme-openai", "-w"]
```

- One mechanism covers the rest: `["pass", "show", "acme/openai"]`, `["op", "read", "op://…"]`, and
  a file with `["cat", "/home/x/.keys/openai"]`.
- (a) looks simplest and is not: it depends on which shell started the tmux server, and works or
  leaks accordingly. (c) alone would be fine but serves fewer people; if it is wanted later, for the
  mode check, it is a small addition.
- The cost of (b) is one more thing in the config that runs a program. The config already chooses
  what runs, so it is not a new kind of trust.

Rules for the launcher:

- The command is an argument vector, never a shell string. An absolute program path is advised.
- Value: the first line of stdout, at most 8 KiB, not empty, no control characters. Time limit 60
  seconds, enough to unlock a password manager; the terminal stays connected for that.
- On failure it prints the variable's name, the program's name and the exit status, and exits. Never
  stdout or stderr. The agent is not started without its key, since it could fall back to a login and
  bill someone else.
- The tmux argv carries the config file's path and the agent's name; the launcher reads the config
  itself. The workspace's name would not do: the kind's `env` is already set there, and may change
  `XDG_CONFIG_HOME`.
- A name in both `env` and `secret_env` is refused. So are names that choose what runs: `PATH`,
  `LD_*`, `DYLD_*`, `PITWALL_*`; and the variables `gh` takes a token from.
- It acts only as the process of the agent's own pane, and ends only the launching mark of its own
  start.
- pitwall does not keep the value, and its other processes never see it.

**A tighter choice that needs no pitwall code.** Claude Code's `apiKeyHelper` and Codex's
`[model_providers.<id>.auth]` run the same kind of command themselves, so the key is never in the
agent's environment. The README should recommend them first for those two kinds; `secret_env` is for
opencode, `generic` and anyone who wants one way for all. `apiKeyHelper` asked nothing and sent its key
as both `x-api-key` and a bearer token **[ran, dummy key]**; Codex's `auth` was not tried.

### The threat that stays

**An agent can read its own key.** The variable is in its environment, and whatever it runs inherits
it. With a dummy value, a command run by Codex and one run by opencode both read it **[ran]**. Text it
read from a web page or an issue can ask it to send the key somewhere. Also:

- Any program running as the same user can read it: `ps -E` shows Codex's environment on macOS
  **[ran]**, `/proc/<pid>/environ` does on Linux.
- An agent runs as you, so it can run the same `security` or `pass` command, or read the file.
- If an agent prints its key, it is in its transcript and pane, and pitwall shows and stores agent
  text (last message, events). pitwall does not know the value, so it cannot remove it.

What reduces it, none of it a guarantee: a key of its own for agents, with a spending limit; for
Codex, `shell_environment_policy.ignore_default_excludes = false`, which hid the variable from the
commands it ran **[ran]** (the default does not); for Claude Code,
`CLAUDE_CODE_SUBPROCESS_ENV_SCRUB=1` ([docs][cl-env]). No equivalent was found for opencode.

### Cost

With a key the money is real, so a wrong figure matters more.

| Kind | What pitwall can show |
| --- | --- |
| `claude` | Today's estimate at list prices, marked `~`. The amount billed is in the Claude Console |
| `codex` | Tokens only: the rollout has no dollars **[ran]**. An estimate if the user fills a `prices` table; no built-in one, which would go stale |
| `opencode` | Its own `cost` column, marked `~`: it is opencode's calculation, not the bill. 0 for a local model **[ran]** and for subscription plans **[source]**, so 0 is shown as "not shown", not `$0.00` |
| `generic` | Nothing |

pitwall enforces no limit. Limits belong in the provider's console, and the README should say so.

### Sentences to change in SECURITY.md

The maintainer approves that file; this only lists them.

| Today | Why it changes |
| --- | --- |
| "pitwall stores, reads and passes on no token." (Code that touches GitHub) | Still true for GitHub. Say "no GitHub token", and point to the launcher for keys |
| "never read session key files or other credentials" (rules for hostile input) | Add the exception: the launcher reads what a `secret_env` command prints, and nothing else does |
| "These run verbatim:" and its list | Add `secret_env` commands, and the `command` of each new kind |
| "`env` tables, set in the agents' environment." | Add that `secret_env` is set there too, by the launcher |
| "`tmux`, `sqlite3`, `git` and `gh` … are found on `PATH`" | Add the programs that `secret_env` names |
| "What it reads" and its list | Add Codex rollouts, opencode's database, pane titles, and what is never read (section 6) |
| "(which may hold secrets in `env` tables)" | Say that keys belong in `secret_env` |
| "pitwall also keeps each agent's folder and model in tmux session options" | Add the opencode session id |

New there: the threat that stays, above. "pitwall makes no network calls of its own" stays true,
though a command such as `op read` may make one. Outside that file: the README's "`env` is not for
secrets" paragraph, and the comment at `src/config.rs:15`.

## 6. Security of the new readers

Everything these agents write is hostile, as today: they may have read hostile text. The existing
rules apply without change: `display_safe` before any terminal, size caps on files, lines and child
output, regular files only, ids checked against a closed alphabet before they touch a path or a
query, no shell, private modes on pitwall's own files. What is new:

- **Pane titles** (codex). A string the program chooses. It must match the whole expected form or it
  is ignored; it is never shown. It names a file only through the checked id.
- **opencode's SQLite.** Reuse Antigravity's reader (`sqlite3 -safe -readonly`, fixed statements,
  `sql_text`), moved to a shared module, with a time limit and `substr` on text columns so that one
  huge message cannot fill memory. The same file has a `credential` table: pitwall names the columns
  it reads and never uses `SELECT *`.
- **Files never opened:** Codex's `auth.json`, `history.jsonl` and `memories*`; opencode's
  `service.json`, which holds the server's password.
- **Local HTTP: not used.** opencode's server would answer "is a permission open?" better than the
  screen does, but using it means reading that password and giving pitwall a network client. The
  answer is not worth either.
- **Approval flags.** No default command contains `--auto`,
  `--dangerously-bypass-approvals-and-sandbox` or the like.
- **Trust.** Codex's folder question is reported and never answered, like Claude Code's.

These are internal formats that a release can change. When a field is missing the state is `unknown`
and the reason names the version-dependent source.

## 7. Order of work

One issue and one PR each. End-to-end tests run the built binary on a private tmux server against
shell stand-ins, like `tests/antigravity.rs`. No real CLI, model or key in CI. Fixtures are made up,
never copied from a real session.

| # | Issue | Done when | End-to-end test |
| --- | --- | --- | --- |
| 1 | Move the kind-specific code of section 1 behind the `Kind` row | No behaviour change; adding a kind touches `src/kinds`, its config struct and one list | The existing suite, unchanged; plus: `workspace show` hides `env` for every kind |
| 2 | `generic` kind | An agent set up from config alone starts, takes a brief, clears and stops; README section | A stand-in prints each mark in turn: `working`, `waiting`, `idle`, `unknown`. `assign` is refused without `idle_marks` and with a question open |
| 3 | `codex`: start, state, clear | The four title rows of section 3 give the right state; trust question reported | A stand-in sets the title with `printf '\033]2;…\007'`. Hostile titles: wrong form, escape codes, an id with `../` |
| 4 | `codex`: last message, model, tokens | «terminado» event for a Codex agent; the state still works with no rollout | Made-up rollout: two files with one prefix, another `cwd`, a 64 MB line, a cut last line, a symlink |
| 5 | `opencode` kind | State, last message and cost for two agents in one folder; clear gives a new id | Made-up database from a `.sql` fixture: running with and without a question, row left running, missing column, `/new` typed by hand |
| 6 | `secret_env` and the launcher, all kinds; README and SECURITY.md | The key reaches the agent and nothing else | A stand-in key command prints a dummy; the agent stand-in writes its length. The dummy is absent from `ps` arguments, `show-environment` (session and global), events, `config`, and errors when the command fails, hangs, or prints 1 MB |
| 7 | README: local models and API keys, per kind | The commands of sections 3 to 5, with the context sizes | None: documentation. Say so in the PR |

Step 6 does not depend on 3 to 5 and can go right after 2. It comes later because `apiKeyHelper` and
Codex's `auth` command already work without it, and because it is the step that needs the maintainer
to approve SECURITY.md.

## 8. To check on the real CLI

Not confirmed here, because it needs a login, a key, a newer binary or Linux:

- Codex: `env_key` against the real OpenAI API, and its `openai` provider with a ChatGPT login; the
  "Hooks need review" and "Update available" dialogs; a title in a very narrow pane.
- opencode: a saved account together with a key; everything above on 2.6.6; the text of the question a
  tool can ask, which is not a permission; real `cost` values.
- All: the same on Linux.

## 9. Questions for the maintainer

1. Named tables for `generic` (recommended) or a single one?
2. Is a command that prints the key acceptable as the only source, without a separate file option?
3. If Codex's title setting is missing from the user's `command`, pitwall reports `unknown` and names
   it. Should it add the setting itself instead? Recommended: no, `command` runs as written.

[cx]: https://github.com/openai/codex/tree/rust-v0.179.0/codex-rs
[oc]: https://github.com/anomalyco/opencode/tree/v2.6.6
[cx-adv]: https://learn.chatgpt.com/docs/config-file/config-advanced
[cx-auth]: https://learn.chatgpt.com/docs/auth
[oc-prov]: https://github.com/anomalyco/opencode/blob/v2.6.6/services/site/src/docs/content/cli/providers.mdx
[cl-auth]: https://code.claude.com/docs/en/authentication#authentication-precedence
[cl-env]: https://code.claude.com/docs/en/env-vars
[ol-cx]: https://docs.ollama.com/integrations/codex
[ol-oc]: https://docs.ollama.com/integrations/opencode
[ol-ctx]: https://docs.ollama.com/context-length
