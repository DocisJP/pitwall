# Contributing

pitwall runs commands on your machine and reads your agents' conversations, so changes are
reviewed strictly. This guide says what a pull request needs to be merged.

Report security problems as described in [SECURITY.md](SECURITY.md), never in a public issue.

## Propose first

Open an [issue](https://github.com/DocisJP/pitwall/issues/new/choose) before writing anything
non-trivial: a feature, a change in behaviour or output, a new dependency, or anything that runs
commands, reads new files or touches the network. Agree on the approach there. Every pull request
must link an issue with `Closes #N`, so a small fix needs a short one too.

## Branches and pull requests

- Fork the repository and branch from an up to date `main`.
- Name the branch `<type>/<issue>-<short-slug>`, for example `fix/42-retry-the-poll`. The types are
  those of the commit subjects below.
- One concern per pull request. Do not mix a fix with a refactor or with unrelated formatting.
- Keep it small enough to review in one sitting. Split large work into steps that each leave `main`
  working.

## Rules on `main`

Nobody pushes to `main`, maintainers and agents included. A repository ruleset enforces these:

| Rule | Why |
| --- | --- |
| No direct pushes, force-pushes or deletion; every change is a pull request | All code is tested and reviewed before it lands, and history stays put. |
| `test (ubuntu-latest)`, `test (macos-latest)`, `msrv`, `cargo-deny` and `lint` pass, on a branch up to date with `main` | It works on both platforms and on Rust 1.90, with acceptable dependencies, against the code it joins. |
| A code owner's approval when [CODEOWNERS](.github/CODEOWNERS) lists a changed path; no approval otherwise | A person reads the changes that could weaken the checks or the releases. |
| An approval must cover the last push and come from someone other than whoever pushed it | Nothing slips in after the review. |
| Every review thread resolved | Comments are answered, not left behind. |
| Squash merge only | One commit per pull request: easy to read and to revert. |

Only the repository admin can bypass them, and only through a pull request.

## Review and merge

1. Open the pull request and fill in every section of the template. Write its title as a commit
   subject, because it becomes one.
2. Someone with write access turns on auto-merge with `gh pr merge --auto --squash`. Agents do
   this for the pull requests they open; on one from a fork, a maintainer does.
3. CI must be green. For a first contribution, GitHub may wait for a maintainer to start it.
4. Answer every comment with a change or a reason, and resolve a thread only once it is settled.
   If `main` has moved on, update the branch (`gh pr update-branch`): auto-merge does not.
5. GitHub squash-merges it once every rule above holds.

What merges on its own, and what waits for a person:

- **Automatic:** a pull request that touches no path in [CODEOWNERS](.github/CODEOWNERS), once
  auto-merge is on, the checks pass and the threads are resolved.
- **Maintainer approval:** a pull request that touches one, such as workflows, dependencies,
  scripts or [SECURITY.md](SECURITY.md) ([why](SECURITY.md#contributing-securely)). A new push
  needs a new approval.

Release tags (`v*`) are for maintainers only: creating, moving or deleting one is restricted,
because pushing one starts the release workflow.

Maintainers may close, without a full review, a pull request that lacks the required evidence or a
linked issue, mixes unrelated changes, or whose author cannot explain it.

## Evidence

Every pull request shows that it works:

- **Visible changes** (the panel or CLI output): screenshots or an asciinema recording or GIF,
  before and after. Text output can be pasted in a code block.
- **Behaviour changes**: a reproducible end-to-end test, and the command that runs it.
- **Neither** (docs only, for example): say so and why.

### Reproducible end-to-end tests

Such a test lives in `tests/`, drives the built binary (`env!("CARGO_BIN_EXE_pitwall")`) against a
private tmux server with shell stand-ins for the agents, and asserts on what a user would see. It
passes on a clean machine with only `tmux` and `sqlite3`, and needs no real agent, account or
network.

It never touches your tmux server, config or files. [`tests/common/mod.rs`](tests/common/mod.rs)
does that: `common::Home` is a temporary folder used as `HOME`, `XDG_CONFIG_HOME`,
`XDG_STATE_HOME` and `TMUX_TMPDIR`, holding one workspace, so its tmux socket lives there too. Its
`Drop` kills the server, even when the test fails. Use it rather than building the environment by
hand:

```rust
mod common;

let home = common::Home::new();
home.write_config(&config_toml);
let tmux = home.tmux(); // start stand-in agents on this server
let out = home.pitwall(&["status"]).output().unwrap();
```

Good examples are [`tests/watch.rs`](tests/watch.rs) (the shortest),
[`tests/assign.rs`](tests/assign.rs) (a reusable fixture) and [`tests/panel.rs`](tests/panel.rs)
(the panel itself, in a pane of a second private server).

### Screenshots

For panel changes, `scripts/screenshots.sh` renders the panel with made-up agents on private tmux
servers into `docs/assets/panel.png` and `themes.png`. It needs tmux, Python 3.10 or newer and
Chrome (set `CHROME` if it is not in the macOS default place; without it the script skips).

Run it on `main` for "before" and on your branch for "after", copying the images elsewhere each
time, and attach them to the pull request. Commit changes under `docs/assets/` only when the README
images should change.

No image or recording may show a real name, path, project, host or conversation. Use neutral ones
such as `acme` and `/home/x`, and check the shell prompt and window title too.

## Build and test

You need Rust 1.90 or newer, `tmux` and `sqlite3`. Before every push, run:

```sh
scripts/check.sh           # everything CI checks
scripts/check.sh --quick   # the lints only, without tests and cargo-deny
```

It runs, in this order, what CI runs and stops at the first failure with the command to rerun:

| Check | Tool | Config |
| --- | --- | --- |
| Formatting | `cargo fmt --check` | `rustfmt.toml` |
| No absolute home path or private email in tracked files | `scripts/check-public-text.sh` | the script |
| Spelling | [typos](https://github.com/crate-ci/typos) | `_typos.toml` |
| Shell scripts | [shellcheck](https://www.shellcheck.net) | |
| Workflows | [actionlint](https://github.com/rhysd/actionlint), [zizmor](https://docs.zizmor.sh) | |
| Duplicated code | [jscpd](https://github.com/kucherenko/jscpd) (through `npx`) | `.jscpd.json` |
| Unused dependencies | [cargo-machete](https://github.com/bnjbvr/cargo-machete) | |
| Lints, denied as errors | `cargo clippy --all-targets -- -D warnings` | `[lints]` in `Cargo.toml`, `clippy.toml` |
| Tests, every target | `cargo test --no-fail-fast` | |
| Dependencies: advisories, licenses, sources | [cargo-deny](https://github.com/EmbarkStudios/cargo-deny) | `deny.toml` |

So a reviewer never checks these by hand. Among the lints: no `unsafe`, no `unwrap`/`expect` outside
tests, no `let _ =` on a `Result`, no `.ok()` or `map_err(|_| ..)` that drops an error, no
truncating or sign-changing `as` cast, and every `#[allow]`/`#[expect]` says why with
`reason = "..."`. When the code is right and a lint is not, use `#[expect(lint, reason = "...")]`.

The tool versions are pinned in `scripts/check.sh`, which refuses others because they can report
different things; `scripts/check.sh --tools` lists them. Install them once, for example:

```sh
cargo install --locked typos-cli@<version> zizmor@<version> cargo-machete@<version> cargo-deny@<version>
brew install actionlint shellcheck   # or your system's packages, at the pinned versions
```

jscpd needs Node.js for `npx`, which fetches the pinned version itself.

A test whose tool is missing prints `skipped: … is not installed` and passes locally, but CI fails
the run when any test prints `skipped:`. Use `cargo test --no-fail-fast -- --nocapture` locally to
find which one.

To try changes by hand without launching a real agent or touching your own setup, give the built
binary a throwaway home and tmux folder:

```sh
cargo build
d=$(mktemp -d)
try() {
  env -u TMUX -u PITWALL_CONFIG -u PITWALL_STATE_DIR -u AG_CONFIG -u AG_STATE_DIR \
    HOME="$d" XDG_CONFIG_HOME="$d/config" XDG_STATE_HOME="$d/state" TMUX_TMPDIR="$d" \
    PITWALL_CLAUDE_CMD='sleep 600' ./target/debug/pitwall "$@"
}
try workspace new demo
mkdir -p "$d/code/my-project"   # the folder the built-in setup starts agents in
try -w demo up claude 2
try -w demo                     # the panel
TMUX_TMPDIR="$d" tmux -L pitwall-demo kill-server
```

`scripts/panel-capture.sh` drives and captures the panel on throwaway servers (Linux and WSL only).

### Snapshots

The panel's rendering is tested with [insta](https://insta.rs) snapshots in `tests/snapshots/`.
When a change to the UI is intended, review the new output and commit the updated `.snap` files:

```sh
cargo install cargo-insta   # once
cargo test
cargo insta review
```

Never accept snapshots without reading the diff.

## Code

- Read [Contributing securely](SECURITY.md#contributing-securely).
- Report errors explicitly. What cannot be read shows as `unknown` with the reason, never as idle.
- Readers of other tools' internal formats need a fixture test that pins every field they use.
- Comments say why, not what.
- Update the README and `CHANGELOG.md` when users would notice the change.

## Commit style

Commit subjects follow [Conventional Commits](https://www.conventionalcommits.org): `feat:`,
`fix:`, `docs:`, `test:`, `refactor:`, `chore:`, with an optional scope such as `fix(guide):`. Keep
the subject short, in the imperative or as a plain statement of what changed, and use the body for
the why.

## AI-assisted contributions

They are welcome, on the same terms as any other. You are the author and are responsible for every
line: read it, run the tests yourself, and be able to explain what the change and its tests do.
Disclose the assistance in the pull request. Do not submit generated text, test results or
screenshots that you have not verified. Never give an agent real credentials or other people's data
to work on a contribution.

## License

Contributions are accepted under the project's license, MIT OR Apache-2.0.
