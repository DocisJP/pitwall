# Releasing pitwall

The maintainer checklist for a release. `X.Y.Z` stands for the new version. On crates.io the
crate is `pitwall-cli`; the binary and the library are `pitwall`.

Pushing a `vX.Y.Z` tag runs [`.github/workflows/release.yml`](../.github/workflows/release.yml).
It checks that the tag matches `version` in `Cargo.toml`, builds the four archives, verifies their
checksums, and creates a **draft** GitHub Release with the `## [X.Y.Z]` section of
`CHANGELOG.md` as its notes. Nothing is public until you publish the draft. A tag with a `-`
(`v0.2.0-rc.1`) makes a pre-release.

## 1. Prepare

- [ ] `main` is green in CI and has everything that should ship.
- [ ] On a branch from `main`, set `version = "X.Y.Z"` in `Cargo.toml`, then run `cargo check` so
      `Cargo.lock` follows.
- [ ] In `CHANGELOG.md`, turn `## [X.Y.Z] - Unreleased` (or `## [Unreleased]`) into
      `## [X.Y.Z] - YYYY-MM-DD` with today's date. Check it lists every user-visible change since
      the last release (`git log vPREVIOUS..main --oneline`) and resolve any `TODO` comment.
      Add the link at the bottom:
      `[X.Y.Z]: https://github.com/DocisJP/pitwall/releases/tag/vX.Y.Z`.
- [ ] If the README's install example names a version, update it.
- [ ] If `Cargo.toml` still says `publish = false`, remove that line, then check the package
      builds as crates.io will get it: `cargo publish --dry-run --locked`.
- [ ] `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` pass.
- [ ] Merge the branch through a pull request.

## 2. First release only: make the repository public

Do this before tagging: GitHub refuses build-provenance attestations on a private user-owned
repository, so the release workflow fails until the repository is public. Make it public first,
then set up the rest in **Settings**:

- [ ] **General > Danger Zone > Change visibility** to public. Then open the repository signed out
      and check the README and `SECURITY.md`.
- [ ] **General**: description "A terminal pit wall for coding agents", website empty, topics
      `tmux`, `cli`, `tui`, `rust`, `ai-agents`, `claude-code`; social preview a
      1280×640 image made from `docs/assets/panel.png`; leave Wikis and Projects off.
- [ ] **Actions > General**: allow only selected actions, with these publishers: `actions/*`,
      `dtolnay/rust-toolchain`, `EmbarkStudios/cargo-deny-action`, `Swatinem/rust-cache` and
      `taiki-e/install-action`; tick **Require actions to be pinned to a full-length commit
      SHA**; workflow permissions **Read repository contents**. **Require approval for all
      external contributors** for fork pull requests can only be set once the repository is
      public.
- [ ] **Advanced Security**: Dependabot alerts and security updates on. Secret scanning with push
      protection and **Private vulnerability reporting** (`SECURITY.md` links to it) can only be
      turned on once the repository is public; check the Security tab's **Report a
      vulnerability** afterwards.
- [ ] **General > Releases**: **Immutable releases** on.
- [ ] **Rules**: the `protect main` ruleset requires `test (ubuntu-latest)`,
      `test (macos-latest)`, `msrv`, `cargo-deny` and `lint`; `protect release tags` is active.

## 3. Tag

From an up-to-date `main`:

```sh
git switch main
git pull --ff-only
grep '^version' Cargo.toml          # must say X.Y.Z
git tag -a vX.Y.Z -m "pitwall vX.Y.Z"
git push origin vX.Y.Z
```

Push only the tag, not `--tags`, so no stray local tag starts a release.

If the workflow fails before it creates the draft, fix the cause on `main`, then move the tag:
`git tag -d vX.Y.Z && git push origin :refs/tags/vX.Y.Z`, and tag again. Never move a tag
once its release is published.

## 4. Verify the draft

On the Releases page, open the draft `pitwall vX.Y.Z`:

- [ ] It has eight assets: `pitwall-vX.Y.Z-<target>.tar.gz` and its `.sha256` for
      `aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-unknown-linux-musl` and
      `aarch64-unknown-linux-musl`.
- [ ] The notes are the changelog section, with nothing missing or left over.
- [ ] Download at least the archive for your own machine and check it:

  ```sh
  gh release download vX.Y.Z --repo DocisJP/pitwall --dir /tmp/pitwall-vX.Y.Z
  cd /tmp/pitwall-vX.Y.Z
  shasum -a 256 -c ./*.sha256        # every line must say OK
  tar -xzf pitwall-vX.Y.Z-<target>.tar.gz
  ./pitwall-vX.Y.Z-<target>/pitwall --version   # prints pitwall X.Y.Z
  ```

- [ ] Each archive holds `pitwall`, `LICENSE-APACHE`, `LICENSE-MIT` and `README.md`
      (`tar -tzf <archive>`).
- [ ] On Linux, `file pitwall` says it is statically linked.

## 5. Publish

- [ ] Publish the draft. Mark it as the latest release unless it is a pre-release.
- [ ] Publish the crate from a clean checkout of the tag. This cannot be undone: a version on
      crates.io can be yanked, never replaced.

  ```sh
  git switch --detach vX.Y.Z
  cargo publish --locked            # needs a crates.io token: `cargo login`
  git switch main
  ```

- [ ] Follow the install steps in the README on a clean machine or container.
- [ ] Close the release issue and the milestone, if any.
- [ ] Open the next cycle: add `## [Unreleased]` at the top of `CHANGELOG.md`.
