# Design: isolated workspaces

Status: implemented, issue #3, steps 1-9 of section 5. Sections 1-5 are the design as it was
agreed; where the implementation differs, a note says so and
[section 6](#6-where-the-implementation-diverged) says how and why. User documentation: the
README's "Workspaces" section.

Line numbers in section 1 are those of `f7192ed` on `main`, before the work began. The binary was
called `ag` then; the rename to `pitwall` has since landed, so `ag-view`, `@ag_dir` and
`~/.config/ag/` below are today's `pitwall-view`, `@pitwall_dir` and `~/.config/pitwall/`.

## Goal

Several managers run their own agents side by side, even with the same agent names (each has an
`E1`), and never see or touch each other's agents, labels or events. Picking the right one must
not depend on an environment variable someone has to remember.

## 1. Today's behaviour, and every place that leaks

### How a command finds its world today

Two independent lookups, made in different places, decide what a command sees:

- **Config**: `AG_CONFIG`, else `$XDG_CONFIG_HOME/ag/config.toml`, else `~/.config/ag/config.toml`
  (`src/config.rs:240-245`). No file means the built-in config (`src/config.rs:156-173`), whose
  `[tmux] socket` is empty (`src/config.rs:124`), which means the **default tmux server**
  (`src/config.rs:23-26`, `src/tmux.rs:321-327`). The built-in also reads `CLAUDE_CONFIG_DIR`
  (`src/config.rs:166-168`).
- **State dir**: `AG_STATE_DIR`, else `$XDG_STATE_HOME/ag`, else `~/.local/state/ag`
  (`src/config.rs:248-253`). It is computed separately from the config, in `main`
  (`src/main.rs:153`, `src/main.rs:162`, `src/main.rs:266-268`), so nothing ties a state dir to
  the config it belongs with.

Today's managers each run a wrapper that sets both `AG_CONFIG` (with its own socket and prefixes)
and `AG_STATE_DIR`. Forget one and the command silently uses another manager's half.

### Leak inventory

| # | What | Where | Leaks when | Effect |
|---|---|---|---|---|
| L1 | `labels.json` | `src/labels.rs:15-17`, path from `src/main.rs:266-268`, panel `src/tui/mod.rs:78` | state dir shared | Labels are keyed by bare name (`"E1"`). Manager A's label for its E1 shows on B's E1, and `label` in B overwrites A's. |
| L2 | Labelled names listed as agents | `src/kinds/mod.rs:237-244` | state dir shared | `agent_names` adds every labelled name, so B's `status`, `snapshot` and panel list A's labelled agents (as `stopped` if B has no such session). |
| L3 | `events.jsonl` | `src/events.rs:42-44`, `src/main.rs:163-164`, `src/main.rs:170-175` | state dir shared | `events` prints the other manager's «terminado» and waiting lines. |
| L4 | Event de-duplication | `src/events.rs:125-131` | state dir shared | An event with the same name, kind and text within 60 s counts as "already logged by another watcher". A's `E1: waiting` and B's `E1: waiting` within a minute become one: **B's event is dropped**, not just mixed. |
| L5 | Lock files | `src/lock.rs:11-31` (`<file>.lock` beside the file) | state dir shared | Harmless on their own (they follow the file), but A's watcher and B's label writer contend on one lock. They are isolated once L1/L3 are. |
| L6 | tmux socket default | `src/config.rs:124`, `src/tmux.rs:35-47` | config forgotten, or two configs leave `socket` empty | Both managers drive the **same server**. `start E1` in B says "already runs" (`src/kinds/claude.rs:300-301`); `stop E1` in B kills A's agent (`src/kinds/mod.rs:151-157`); `assign` pastes into A's pane; `status` shows A's agents. It is also the user's own interactive tmux server. |
| L7 | tmux user options on agent sessions | `@ag_dir` `src/kinds/claude.rs:47`, `src/kinds/antigravity.rs:37`; `@ag_model` `src/kinds/antigravity.rs:38`; `@ag_guide` `src/guide.rs:24`; `@ag_back` `src/guide.rs:26` | server shared (L6) | They live on the session, so they leak exactly when sessions do: a `restart` in B restarts A's E1 in A's folder. Not an independent leak. |
| L8 | Root key binding | `src/guide.rs:121-139` (`bind-key -T root F12`) | server shared, or default server | Server-wide. Harmless between managers (the binding is guarded by `@ag_back`), but on the default server it changes the user's own F12. |
| L9 | The view session | `src/views.rs:19` (`ag-view`), `src/views.rs:60-62` | server shared | One fixed name per server: B's `open --split` kills A's view and rebuilds it with B's agents. |
| L10 | View pane border title | `src/views.rs:108-111` (`#(ag title #{@ag_agent})`) | always, for any non-default manager | tmux runs `#()` with the **server's** environment and cwd, not the manager's. `ag title` reloads the config without `AG_CONFIG` unless the server happened to inherit it, so the title reads the default config: another socket, possibly another manager's E1. (`follow` is safe: it gets `--socket`, `src/views.rs:67`, `src/main.rs:158-160`.) |
| L11 | `open --tabs` | `src/views.rs:273-311` (each tab runs `ag attach <name>`) | always, for any non-default manager | A new terminal tab has a fresh environment: no `AG_CONFIG`, so `attach E1` attaches to the **default** config's E1, another manager's agent. |
| L12 | Assign paste buffer | `src/service.rs:229-235` (`ag-assign-<name>-<pid>-<nanos>`) | server shared | Buffers are server-wide, but the pid and nanoseconds make the name unique and the buffer is deleted with the paste (`src/tmux.rs:239-257`). **No real leak**; listed because the brief asked. |
| L13 | Config discovery | `src/config.rs:240-245`, `src/config.rs:156-173` | `AG_CONFIG` forgotten | Falls back to the default file or the built-in, silently. There is no record of which manager a shell, a pane or a tab belongs to. |
| L16 | antigravity conversations | `src/kinds/antigravity.rs:158-175` | two agents in the same `--dir` share `data_dir` | The conversation is found by folder, newest first, so two G1s in one folder read each other's last message. Same as two agents of one manager in one folder today; noted, not a workspace leak. |
| L17 | Claude session files | `src/kinds/claude.rs:3-5`, `:73` | — | Keyed by pane pid (`sessions/<pid>.json`). Sharing `config_dir` between managers is **safe**. |

Two rows, and the passages that went with them, were removed with the code they described
(#20). Their IDs are not reused.

Root cause: L1-L5 and L13 come from the state dir and config being chosen separately by two
environment variables; L6-L9 from the default socket being a shared server; L10-L11 from child
processes that re-run the binary without carrying the choice along.

## 2. Options

All three share one rule that fixes the root cause: **a workspace is one name, and the config
file, state dir and tmux socket are all derived from it**, so they cannot drift apart. The options
differ in how a command learns which workspace it is in.

### Option A: `pitwall.toml` discovered upward from cwd, like `.git`

**UX.** `cd ~/work/acme && pitwall status` finds `acme/pitwall.toml`. The
workspace identity is the canonical path of that file; socket `pitwall-<hash8>`, state dir
`~/.local/state/pitwall/by-path/<hash8>/`.

**Code.** `config.rs`: replace `config_path`/`state_dir` with a walk up from `current_dir`.
`main.rs`, `tui/mod.rs`: use the found paths. `views.rs`: children must still carry the choice
(L10, L11), since tmux `#()` runs in the server's cwd and a new tab starts in `$HOME`, so a
`--config <path>` flag is needed anyway.

**Migration.** Move each wrapper's config into its project root as `pitwall.toml`.

**What breaks it.**
- The answer depends on cwd, and managers and agents work in worktrees elsewhere
  (`~/work/acme-worktrees/E1` is not under the project that owns it). An agent pane, a tab,
  a cron job or a shell in `$HOME` finds nothing or the wrong file.
- Moving or renaming the folder changes the hash: running agents are left on the old socket,
  labels and events on the old state dir.
- The file sits in a repo but holds machine-local paths (`config_dir`, `script`), so it is either
  committed by mistake or gitignored and lost.
- Two managers on one project (the situation that started this issue) cannot be expressed: one
  folder, one workspace.

### Option B: named workspaces, selected by `--workspace` only

**UX.** `~/.config/pitwall/workspaces/<name>.toml`, one per manager.
`pitwall -w acme status`. No flag: the single workspace if there is exactly one, else an error
listing them.

**Code.** New `workspace.rs` (names, paths, list); `config.rs` loads a given path; `main.rs`
global `--workspace`; `views.rs` passes `--workspace <name>` to `title`, `follow` and tab
commands; `tui/mod.rs` takes the workspace.

**Migration.** `pitwall workspace new <name> --from <old config> --state-from <old state dir>`
per wrapper; the wrapper shrinks to an alias or disappears.

**What breaks it.** Only the flag says where you are, so every command line needs it: in skills,
briefs, scripts and by hand. Forgetting it with more than one workspace is an error (good), but
it is still something to remember, which is what the issue wants gone. An agent inside a pane
that runs `pitwall status` must also be told its workspace.

### Option C: named workspaces, plus implicit signals that cannot be wrong silently

Option B's storage and derivation, with the workspace taken, in this order, from:

1. `--workspace <name>` (or `-w`), when given. Always wins.
2. **The tmux server you are in.** If `$TMUX` points at a socket named `pitwall-<name>`, you are
   inside that workspace: an agent's pane, the view, the panel started inside tmux. This needs
   nothing remembered and is right by construction, because the socket is derived from the name.
3. **A `.pitwall` marker** found walking up from cwd, holding `workspace = "<name>"`. Optional,
   for a manager that always works from one folder. It holds only a name, no paths, so it is safe
   to commit or to leave untracked.
4. **The only workspace**, when exactly one exists.

Signals 2 and 3 disagreeing is an **error that names both**, never a silent pick. No signal with
several workspaces is an error listing them. Children (title, follow, tabs, attach) always get
`--workspace <name>` explicitly, so they never guess.

**UX.** A manager's shell: `pitwall workspace use acme` once in its folder (writes `.pitwall`),
then plain `pitwall status`. Inside any pane of the workspace: plain `pitwall status`. Scripts and
skills: `pitwall -w acme …`, which always works. `pitwall status` and `workspace show` print
which workspace was picked and why.

**Code.** Option B plus the resolution (pure function of flag, `$TMUX`, cwd and the workspace
list), the marker, and a server tag (section 3.3).

**Migration.** As B.

**What breaks it.**
- A tmux server started by hand with `-L pitwall-<name>` is taken as that workspace. Acceptable:
  the server tag (3.3) refuses one that `pitwall` did not start.
- `$TMUX` from a nested or forwarded shell that points at another workspace's server, while the
  marker says otherwise: the conflict error catches it.
- A legacy socket kept for migration (3.2) does not carry the name, so signal 2 does not fire for
  it until the agents are restarted on the derived socket. The server tag still identifies it.
  *Implemented differently:* signal 2 matches `$TMUX` against every workspace's effective socket,
  override included, so it fires on a legacy server too (section 6).

## 3. Recommendation: Option C

C keeps B's guarantee (one name derives everything; the flag is always available and always
wins) and removes the "remember the flag" cost in the two places it hurts: inside the
workspace's own panes, where the answer is free and certain, and in a manager's own folder.
Every ambiguity is an error, in line with "explicit errors before silent ones". A loses on cwd
fragility and on not being able to express two managers on one project.

The reason not to go further (for example an environment variable `PITWALL_WORKSPACE` as a fourth
signal): it is exactly the forgettable, invisible state the issue wants gone, and a stale one
inherited by a child process would pick silently.

### 3.1 CLI surface

```
pitwall [-w|--workspace <name>] <command> …     # global flag, every command

pitwall workspace new <name> [--from <config.toml>] [--state-from <dir>] [--socket <legacy>]
pitwall workspace list [--json]
pitwall workspace show [<name>]
pitwall workspace use <name> [<dir>]
pitwall workspace rm <name> [--purge]
```

- `new`: validates the name, refuses an existing one, writes
  `~/.config/pitwall/workspaces/<name>.toml` from the built-in template (or a copy of `--from`,
  with `~` and `CLAUDE_CONFIG_DIR` resolved into the file so nothing depends on the environment
  later), creates the state dir, and with `--state-from` copies `labels.json` and `events.jsonl`
  there (copy, never move). Runs the collision checks (3.3).
- `list`: name, socket, state dir, running agents, and a `*` on the one this shell resolves to,
  with the reason (`flag`, `tmux`, `marker`, `only`). `--json` for the desktop app
  (`docs/desktop.md`).
- `show`: today's `config` command plus the derived paths and the reason it was picked. `pitwall
  config` stays as an alias of `workspace show`.
- `use`: writes `<dir>/.pitwall` (default cwd). Refuses an unknown name.
- `rm`: refuses while the workspace's server has sessions; removes the config file; `--purge`
  also removes the state dir.

Names: `[a-z0-9][a-z0-9-]{0,31}`, so a name is always safe in a socket name, a path and a tmux
format.

`status` (table) gets one header line `workspace acme (marker ~/work/acme/.pitwall)`;
`snapshot --json` and `events --json` get a top-level `"workspace"` field, so a reader always
knows which one it saw.

### 3.2 Derived paths

| Thing | Derived as |
|---|---|
| Config | `$XDG_CONFIG_HOME/pitwall/workspaces/<name>.toml` (else `~/.config/…`) |
| State dir | `$XDG_STATE_HOME/pitwall/<name>/` (else `~/.local/state/…`), holding `labels.json`, `events.jsonl` and their locks |
| tmux socket | name `pitwall-<name>`, used with `-L`, so it lives in `$TMUX_TMPDIR` (else `/tmp`)`/tmux-<uid>/` |
| View session | `pitwall-view`, one per server, so one per workspace |

The config file keeps `[tmux] socket` as an **optional legacy override**, written only by
`new --socket`, so a manager's live agents stay reachable on their old server during migration.
Once they are restarted, deleting the line moves the workspace to its derived socket. The empty
string (the default server) is refused: no workspace ever drives the user's own server.
*As built:* the config field is optional and `""` is refused when the file is parsed; the resolved
workspace carries its effective socket as a plain string, a name or a path (section 6).

`AG_CONFIG` and `AG_STATE_DIR` stop being read. For one release, a command that sees either
prints an error naming the `workspace new --from … --state-from …` line that replaces it,
rather than being ignored silently. The existing XDG variables keep working, which is also what
lets tests stay hermetic (section 4).

### 3.3 Collision checks

- **Socket.** Derived sockets cannot collide (names are unique). An override is checked by
  `new`, `list` and `show` against every other workspace's effective socket; a clash is an
  error naming both files.
- **Server tag, at runtime.** The first `start` on a server sets the global user option
  `@pitwall_workspace <name>` (`set-option -g`). Every command that touches the server first
  reads it: another name is an error (`socket pitwall-x belongs to workspace y`); unset on a
  server that already has agent sessions (a legacy server) is adopted only by `workspace new
  --socket`. This catches hand-edited configs that the static check cannot see.
  *Implemented differently:* an untagged server, new or legacy, is accepted by every command and
  tagged by its next `start` (section 6).
- **Prefixes.** Two workspaces may share prefixes: same names are the point. Prefixes only clash
  on one server, which the two checks above already forbid. Within one workspace the existing
  overlap check stays (`src/config.rs:190-210`).
- **Shared outside folders.** `new` and `list` warn (not refuse) when two workspaces share
  `kind.antigravity.data_dir` and `dir` (L16).

### 3.4 Out of scope

- The `ag` to `pitwall` rename. If the rename lands later, the paths above are still the
  `pitwall` ones; `workspace new --from ~/.config/ag/config.toml` is the bridge.

## 4. Test plan

Hermetic setup for every integration test: a temp dir as `HOME`, `XDG_CONFIG_HOME`,
`XDG_STATE_HOME` and **`TMUX_TMPDIR`** (so the derived `-L pitwall-<name>` sockets live in the
temp dir and never meet the user's servers), `TMUX` removed, `AG_CLAUDE_CMD` set to a shell
stand-in as `tests/assign.rs` and `tests/watch.rs` do today, and a `Drop` guard that kills both
servers.

Fixture: workspaces `a` and `b` made with `pitwall workspace new`, both with `kind.claude`,
prefix `E`, separate `config_dir` fixtures. Each starts **E1**.

| # | Case | Expect |
|---|---|---|
| T1 | `-w a start E1`, then `-w b start E1` | both succeed; `tmux -L pitwall-a has-session -t =E1` and the same for `b` are both true. |
| T2 | `-w a status --json`, `-w b status --json` | each lists one E1; the `dir` and pane are its own. |
| T3 | `-w a label E1 alpha`; `-w a label E7 later` (E7 not running) | `a` shows E1 `alpha` and E7 stopped; `b` shows E1 with no label and **no E7** (L1, L2). `b`'s `labels.json` does not exist or lacks both. |
| T4 | `a`'s E1 shows a permission dialog; `-w b watch` runs in the background | `b`'s watch does not return within 8 s; `-w b events --json` is empty (L3). Then `b`'s E1 shows the **same** dialog text: `b`'s watch returns `E1: waiting …`, and both `a`'s and `b`'s `events` hold one event each (L4 regression: same name and text within 60 s are not merged across workspaces). |
| T5 | `-w a assign E1 brief.md` | `a`'s E1 pane shows the brief; `b`'s E1 capture is unchanged; label set in `a` only. |
| T6 | `-w a stop E1` | `b`'s E1 still runs. |
| T7 | `-w a open --split` (no attach: build only, through the library call) | `pitwall-view` exists on `a`'s server only; its border format contains `--workspace a`; each pane's command contains `follow --workspace a`. Unit test: `tab_commands` lines contain `--workspace a` (L10, L11). |
| T8 | Resolution, unit tests on the pure function | flag beats everything; `$TMUX` at `…/pitwall-a,123,0` gives `a`; marker gives its name; `$TMUX` and marker disagree is an error naming both; no signal with one workspace gives it, with two is an error listing both; unknown name and bad names are errors. |
| T9 | Collisions | `workspace new c --socket <a's effective socket>` refuses; a config edited by hand to point `b` at `a`'s socket makes `-w b status` fail on the server tag. |
| T10 | Inside a pane | `pitwall status` run inside `a`'s E1 pane (via `send-keys`, output to a file) lists `a`'s agents with no flag. |
| T11 | Legacy env | with `AG_CONFIG` set, any command fails with the `workspace new --from` hint. |

The existing unit tests in `labels.rs`, `events.rs` and `config.rs` keep passing unchanged: they
take paths, not environment.

## 5. Implementation steps

Each step is one lane, leaves `main` green, and owns the files listed. Steps on one line of the
dependency column can run in parallel.

| Step | What | Owns | After |
|---|---|---|---|
| 1 | **Workspace core.** `Workspace { name, config, state_dir, socket }`; name validation; path derivation from XDG; listing the workspace dir; the pure `resolve(flag, tmux_env, cwd, list) -> Result<(Workspace, Reason)>` with marker lookup; unit tests T8. No wiring. | `src/workspace.rs` (new), `src/lib.rs` (one `mod` line) | — |
| 2 | **Config by path.** `Config::load_from(&Path)`; `[tmux] socket` becomes `Option` and refuses `""`; the built-in becomes a template that `new` writes with `CLAUDE_CONFIG_DIR` resolved. Keep `config_path`/`state_dir` for now. | `src/config.rs` | — (parallel with 1) |
| 3 | **Wire the CLI and panel.** Global `--workspace`; resolve once in `main`; config, state dir and socket from the workspace everywhere (`src/main.rs:153,162,259-268`); panel takes the workspace; `AG_CONFIG`/`AG_STATE_DIR` produce the migration error (T11); `status` header and `"workspace"` in `snapshot`/`events` JSON. | `src/main.rs`, `src/tui/mod.rs`, `src/service.rs` (snapshot field) | 1, 2 |
| 4 | **Children carry the workspace.** `title`, `follow` (replaces `--socket`) and tab commands get `--workspace <name>`; view renamed `pitwall-view`. Unit test for `tab_commands`. | `src/views.rs`, the `Title`/`Follow` arms of `src/main.rs` | 3 |
| 5 | **Server tag.** `tmux.rs` helpers for global user options; tag on first start; check before any command touches the server (T9 runtime half). | `src/tmux.rs`, `src/kinds/mod.rs` (`start_if_missing`), a `check_server` fn in `src/workspace.rs` | 3 (parallel with 4) |
| 6 | **`workspace` subcommands.** `new` (with `--from`, `--state-from`, `--socket`), `list`, `show`, `use`, `rm`; static collision checks including antigravity (T9 static half). | `src/workspace_cmd.rs` (new), the `Workspace` arm of `src/main.rs` | 3 (parallel with 4, 5) |
| 7 | **Migrate the existing tests and script** off `AG_CONFIG`/`AG_STATE_DIR` onto temp XDG dirs, `TMUX_TMPDIR` and `-w`. | `tests/assign.rs`, `tests/guide.rs`, `tests/watch.rs`, `tests/panel.rs`, `tests/views.rs`, `scripts/panel-capture.sh` | 3, 4 |
| 8 | **Isolation test suite** T1-T7, T9-T10. | `tests/workspaces.rs` (new) | 4, 5, 6 |
| 9 | **Docs and the managers' wrappers.** A usage section (there is no README yet), `docs/desktop.md` mention of `workspace list --json`, and the one-line `workspace new --from … --state-from … --socket …` per existing manager. | docs only | 6 |

Steps 3 and 7 are the only wide ones; 3 touches `main.rs` in one place (where paths are picked),
and 7 is mechanical. If step 3 lands while legacy wrappers still run, those managers break loudly
(T11) until step 6's `workspace new --from` is run for each: land 3 and 6 in the same release.

## Open questions

All were settled as recommended.

1. **`$TMUX` before the marker?** Recommended: they are equal and a disagreement is an error.
   The alternative, "the pane you are in wins", is friendlier inside a view opened from another
   project's folder, at the cost of a silent pick.
2. **No signal, one workspace: use it, or always ask?** Recommended: use it (keeps the
   one-manager setup zero-friction). Strict mode would make every first command of a second
   workspace's creation start failing, which is arguably the right moment to learn the flag.
3. **Legacy env vars: error now, or warn for a release?** Recommended: error with the exact
   replacement command. A warning that scrolls past is the silent failure this issue is about.
4. **Keep the `socket` override after migration?** Recommended: keep it only as a migration aid,
   and have `workspace list` flag workspaces still on an override.

## 6. Where the implementation diverged

| Topic | Design | As built | Why |
|---|---|---|---|
| Untagged servers (3.3) | A server with agents and no tag is adopted only by `workspace new --socket`. | Every command accepts an untagged server, new or legacy; the next `start` or `up` tags it. Only a tag naming another workspace is refused. | Requiring adoption by `new` would make the first command of every migrated manager fail on its own server. The static socket check already refuses two configs on one server when they are made or listed, and once a server is tagged a hand-edited config is still refused at runtime. Tested in `tests/server_tag.rs`. |
| `[tmux] socket` (3.2, step 2) | Becomes `Option`, and refuses `""`. | The config field is `Option<String>`; `""` is a parse error that says to remove the line. The resolved `Workspace` carries its effective socket as a plain `String`: `pitwall-<name>`, or the override, a name for `tmux -L` or, with a `/`, a path for `tmux -S`. | One string keeps the config, `$TMUX` matching, `workspace list` and the tmux handle on the same spelling, with no second type for "name or path". |
| Signal 2 on a legacy socket (option C) | Does not fire until the agents are restarted on the derived socket. | Fires: `$TMUX` is matched against every listed workspace's effective socket, override included, and only then against the `pitwall-<name>` pattern. | A manager mid-migration works inside its old server's panes with no flag, which is where the agents that would need one run. |
| No workspace at all (3, signal 4) | An error. | With no workspace and no flag, the built-in template becomes workspace `default`, written the first time it is picked. A config from before workspaces on disk is refused instead, with its `workspace new` line. | A fresh install works with no setup; a second `workspace new` makes the choice explicit. |
| Legacy variables (3.2) | `AG_CONFIG` and `AG_STATE_DIR` are refused. | Those and `PITWALL_CONFIG` / `PITWALL_STATE_DIR` are refused, except by `workspace new` itself, which is what the error tells you to run. | The rename to `pitwall` landed first, so both generations exist. |
| `events --json` (3.1) | Gets a top-level `"workspace"` field. | It is now an object, `{"workspace": …, "events": […]}`, instead of a bare array. | A field needs an object around the list. |

Where the tests are: T8 is the unit tests of `src/workspace.rs`; T1-T7, T9 and T10 are
`tests/workspaces.rs`, two workspaces each with an `E1` on private servers; the halves of T9 are
also covered on their own in `tests/workspace_cmd.rs` (static) and `tests/server_tag.rs`
(runtime); T11 is in `tests/workspace_cmd.rs`. T7 builds each view through the library call on
both servers at once, since `open --split` attaches a terminal.
