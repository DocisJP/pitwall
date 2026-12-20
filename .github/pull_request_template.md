<!--
Read CONTRIBUTING.md first. Fill in every section. Write "none" or "not applicable" with a reason
rather than deleting one. Pull requests without the required evidence may be closed.
The pull request is public: no real names, paths, tokens or conversation text anywhere in it.
-->

## What and why

<!-- What changes, and what problem it solves. -->

## Linked issue (required)

<!-- Write the issue number after the #. -->

Closes #

## How it was tested

<!-- The exact commands you ran, and their result. -->

```sh
```

## Evidence (required)

<!--
- A change visible in the panel or in CLI output: screenshots or an asciinema/GIF, before and after.
  scripts/screenshots.sh makes panel images from made-up agents.
- A behaviour change: a reproducible end-to-end test in tests/ that drives the pitwall binary on a
  private tmux server, and the command that runs it.
- Neither applies (docs only, say): state why.
-->

| Before | After |
| --- | --- |
|        |       |

End-to-end test and the command to run it:

```sh
cargo test --test <file> <test_name>
```

## Security checklist

<!-- See "Contributing securely" in SECURITY.md. Explain any box you cannot tick. -->

- [ ] No new network calls
- [ ] No new shell-string commands
- [ ] Untrusted input (agent output, transcripts, screen text, repository files, GitHub text) is handled as data
- [ ] No secrets, tokens or real data in code, fixtures or screenshots
- [ ] No new dependencies, or each one is justified above and passes cargo-deny

## Breaking changes

<!-- Commands, flags, output, JSON fields, config keys or state files that change. Else "none". -->

## AI assistance

<!-- Which tool, and for what. "none" if none. -->

## Checklist

- [ ] `cargo fmt`
- [ ] `cargo clippy --all-targets -- -D warnings`
- [ ] `cargo test --no-fail-fast`, with no test reporting `skipped:`
- [ ] Snapshot changes reviewed, one by one
- [ ] Docs and CHANGELOG.md updated
- [ ] I have read, run and understood everything in this pull request
