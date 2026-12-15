# Releasing

How to publish the fmgrep crates to crates.io: `msbwt`, `docfm-bits`,
`docfm`, `fmgrep-watchman`, `fmgrep-vcs`, `fmgrep-index` and `fmgrep`.

## First upload

Once, before the first release:

1. Create the GitHub repository and make `workspace.package.repository`
   in `Cargo.toml` its URL.
2. Push `main`. Enable Actions if the repository has them off, and watch
   the first `ci.yml` run to green on both Linux and macOS.
3. Dispatch `bench.yml` once on `main` (Actions, Benchmark, Run workflow), so
   pull requests start from a warm cache.
4. Enable private vulnerability reporting (Settings, Security):
   `SECURITY.md` points reporters to it.

## Each release

1. Version. Set `workspace.package.version` in `Cargo.toml` and the
   `version` of every path dependency between the crates to the same value
   (`fmgrep index .`, then `fmgrep -n '\{ path = "\.\./' crates -g Cargo.toml`
   lists them; `bench` has `publish = false` and needs none), then refresh
   `Cargo.lock` for the workspace crates: `cargo update -p serde` and the
   like when `cargo package` warns that a locked version is yanked. Check
   `workspace.package.repository`. In `CHANGELOG.md`, the release PR turns
   the top heading, `## Unreleased`, into `## X.Y.Z (YYYY-MM-DD)`, the
   release date.

2. Gates, all clean:

   ```sh
   scripts/check.sh --all
   RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --workspace
   for p in msbwt docfm-bits docfm fmgrep-watchman fmgrep-vcs fmgrep-index fmgrep; do
     cargo package --list -p $p
   done
   cargo publish --dry-run --workspace
   ```

   Each list holds `LICENSE`, `README.md`, `Cargo.lock`, the manifests,
   `.cargo_vcs_info.json`, `src/` and (fmgrep) `tests/`: no scripts, no
   query sets, no file over 1 MB. The dry run packages each crate in
   dependency order and builds the next against the packaged ones; bench
   has `publish = false`. `cargo publish --dry-run -p fmgrep` alone fails
   until the versions it depends on are on crates.io.

3. Publish, each crate after the ones it depends on, since each resolves them
   from crates.io:

   ```sh
   for p in msbwt docfm-bits docfm fmgrep-watchman fmgrep-vcs fmgrep-index fmgrep; do
     cargo publish -p $p
   done
   ```

   `cargo publish --workspace` does the same in dependency order. A published
   version cannot be replaced, only yanked: if a crate fails after the ones
   below it are up, fix and re-run from that crate.

4. Check the crates.io page of every published crate: the README renders and
   its links resolve. `fmgrep`, `fmgrep-watchman`, `fmgrep-vcs` and
   `fmgrep-index` share the root README, whose relative links resolve under
   the crate's own folder there: a link that 404s is a link to make absolute.

5. Tag the published commit `v<version>` and push the tag.
