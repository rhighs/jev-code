# Releasing

Only a maintainer cuts a tag.

## Product

One SemVer product version lives in `[workspace.package]` in `Cargo.toml`. All workspace crates (`jev-core`, `jev-tui`, `jev-code`) inherit `version.workspace = true`.

1. Run `python3 script/release-prepare.py X.Y.Z`. It checks for a clean working tree, bumps `[workspace.package]` in `Cargo.toml`, refreshes `Cargo.lock` via `cargo update --workspace`, and commits `chore(release): prepare X.Y.Z`.
2. Generate the changelog for the release tag with `git-cliff --tag vX.Y.Z -o CHANGELOG.md` and commit `docs(release): update changelog for X.Y.Z`.
3. Tag `vX.Y.Z` and push the tag. `.github/workflows/release.yml` verifies `Cargo.toml` matches the tag via `python3 script/release-prepare.py --check-tag`, builds and smokes `jev-code` across `darwin-arm64`, `darwin-x64`, `linux-arm64`, and `linux-x64`, writes `SHA256SUMS` and `latest.json`, and creates the GitHub Release.
4. When container images are enabled, `.github/workflows/image.yml` builds and publishes multi-arch `linux/amd64` and `linux/arm64` images to `ghcr.io/rhighs/jev-code:X.Y.Z`.
