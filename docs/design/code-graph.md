# Design: code graph

Status: accepted, for issue #84. Nothing here is built.

## Goal

An agent asks who calls a symbol, what a change can affect and which tests reach a file, and gets
the answer in one command instead of rebuilding it from grep and file reads. The answer is about
the worktree the agent is in, as it is now, uncommitted edits included.

Two rules hold everywhere:

- **What cannot be answered is an error with the reason, never an empty list.** It is the rule of
  the kinds, "`unknown`, never `idle`": an agent that reads "no callers" may delete the function.
- **pitwall indexes nothing itself.** It drives an engine the user installs, as it drives `tmux`,
  `git`, `gh` and `sqlite3`.

How each claim about the engine was checked is marked like this:

- **[ran]**: seen with codegraph 1.6.7 on Linux, in throwaway clones and a throwaway home.
- **[source]** / **[docs]**: read in that release's code or in its README, not run.

## 1. The engine

[codegraph](https://github.com/colbymchenry/codegraph), MIT. It parses with tree-sitter, resolves
names across files and keeps the graph in a SQLite file in the project. It covers more than 30
languages **[docs]**, updates only what changed, and installs with its own runtime (about 300 MB).

| Need | Command | Seen |
| --- | --- | --- |
| Make the index | `init --yes --local-only` | 70 files of pitwall in 1.6 s, 14 MB **[ran]** |
| Bring it up to date | `sync --quiet` | 0.25 s with no change, 0.55 s after an edit **[ran]** |
| Rebuild it | `index --quiet` | also repairs one that was cut short **[ran]** |
| Is it whole | `status --json` | `index.state`, `index.reindexRecommended` **[ran]** |
| Who calls it | `callers <symbol> --json` | definitions, callers, lines, `truncated` **[ran]** |
| What it affects | `impact <symbol> --json` | the same shape **[ran]** |
| Which tests | `affected <files> --json` | `affectedTests` **[ran]** |
| Anything else | `explore <question>` | source, call paths and uses, as text **[ran]** |

Three behaviours shape the code:

- **An unknown symbol exits 0**, with a sentence where the JSON should be **[ran]**. The exit status
  does not say whether there is an answer; the JSON does.
- **Two runs at once in one worktree: one fails** on the engine's lock **[ran]**. pitwall takes a
  lock of its own first and waits.
- **A run killed halfway leaves a damaged or partial index** **[ran]**. `status` says so, and pitwall
  rebuilds it.

## 2. The command

```text
pitwall graph ask <question>
pitwall graph callers <symbol> [--file PATH]
pitwall graph impact <symbol> [--file PATH]
pitwall graph tests <files...>
pitwall graph status
pitwall graph skill
```

It acts on the git worktree of the current folder. It needs no workspace, no tmux server and no
config, so it works in any kind, in the panes of agents whose sandbox hides tmux, and outside
pitwall.

A subcommand rather than an MCP server: every kind has a shell, and nothing has to be set up per
agent or per worktree. The engine has an MCP server of its own for those who want one.

- `callers` and `impact` print one line per result, `path:line kind name`, under each definition of
  that name. Two functions with one name stay apart. `--file` picks one definition; a path that
  matches none is an error, where the engine would show them all.
- A list the engine cut short says so, with the total.
- `tests` refuses a path that does not exist or is outside the worktree.
- Every answer ends with a line on what a graph cannot see (section 5).

## 3. The index

It is `.codegraph/` at the root of each worktree, where the engine puts it. The folder ignores
itself in git, so `assign --issue` still finds the worktree clean, and it goes away with the
worktree. The state folder would be tidier, but an agent whose sandbox lets it write only in its
worktree could not update it.

It is made on the first question and synced before every answer. No daemon and no watcher: nothing
is left running when the agent stops, and an answer cannot be older than the question.

Each worktree has a whole index of its own. Copying one from another worktree would save the first
build; it is left out until that build is slow enough to matter.

## 4. Telling the agents

An agent does not use a tool it has not heard of. Two ways, neither of which edits the user's or
the repository's files:

- The brief of `assign --issue` gets two lines naming the command, outside the issue's block, when
  the engine is installed.
- `pitwall graph skill` prints a `SKILL.md`. The user puts it in `.claude/skills/code-graph/` for
  Claude Code or `.agents/skills/code-graph/` for Codex, Antigravity and opencode **[docs]**.

## 5. What it cannot see

- Calls through a table of function pointers. pitwall's own `Kind` rows are one: the engine finds no
  caller of any kind's `start` **[ran]**.
- Some calls it has seen. `callers` left out a call that `explore` listed, in a test **[ran]**.
- Reflection, some macros, and generated code that is not in the worktree.
- Links over HTTP, queues or SQL that the engine does not recognise.
- `affected` follows imports. In a crate whose tests share a helper it names nearly all of them: 19
  of pitwall's 20 test files for one source file **[ran]**.

So the graph says where to look first. It does not prove that code is unused.

## 6. Security

**What runs.** One more program: `codegraph` on `PATH`, or the path in `PITWALL_CODEGRAPH`. No
repository file and no workspace marker chooses it. It gets an argument vector, with `--` before
what the agent typed, a time limit and an output cap, and it is killed with its whole process group.

**Network.** The engine sends usage statistics unless told not to, and its MCP server checks for
updates. `DO_NOT_TRACK=1` turns both off **[source]**. pitwall always sets it, with
`CODEGRAPH_TELEMETRY=0`, and offers no switch. With them set, `init`, `sync`, `status`, `callers`,
`impact`, `affected` and `explore` all worked with no network, and a hook on the runtime's socket,
DNS and fetch calls saw no attempt; the same hook did see the engine's `upgrade --check` **[ran]**.
pitwall never calls `upgrade`, `install` or `serve`.

**What a repository can do.** It is hostile input to the engine, as it is to the agent.

- *`codegraph.json`* can leave files out, add ignored ones, map extensions to languages, name a web
  root and lower the rank of folders **[source]**. It names no program. Patterns and symlinks that
  led outside the worktree added nothing **[ran]**. A repository can so hide code from the graph,
  but not from grep.
- *`.codegraph` as a symlink* makes the engine write wherever it points **[ran]**. pitwall refuses it.
- *`.codegraph` committed* would answer with whatever its author put there. pitwall refuses a
  worktree where git tracks it.
- *Names and source text* in an answer lose their control characters before they are printed.

An agent can write its own `.codegraph/`, as it can write any file of its worktree. It then misleads
only itself.

## 7. Order of work

| Step | What | Touches |
| --- | --- | --- |
| 1 | This document | `docs/design/code-graph.md` |
| 2 | `pitwall graph` except `skill`, tested against a stand-in engine | `src/graph.rs`, `src/main.rs`, SECURITY.md |
| 3 | The brief's lines and `pitwall graph skill` | `src/github/brief.rs`, `src/graph.rs` |

No step adds a dependency.

## 8. Alternatives

- **An indexer in pitwall**, on tree-sitter: no program to install, but a grammar and a name resolver
  to maintain per language, which is most of the work.
- **Language servers**: more precise, but one per language, slow to warm up, and each agent reaches
  them in its own way or not at all.
- **SCIP indexes**: a compiler's precision, but one indexer per language and a build that passes. It
  could be added later behind the same command.
