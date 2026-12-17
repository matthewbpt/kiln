# CI1 — Linux and macOS CI

Run GitHub Actions on pull requests targeting `main` (Linux tests only) and pushes to `main` (tests and packages on both platforms). Give Linux and macOS separate job results so failures on either platform are visible.

## Acceptance criteria

- Both jobs run `cargo test --workspace --no-fail-fast`. A failing test fails its job, and each platform reports its own result.
- Clean runners install the toolchains and native dependencies needed by GPUI and libghostty, including the Zig version required by the checked-in dependencies. The workflow runs with standard repository permissions and without provider credentials.
- Linux builds the release `.deb` and AppImage using `scripts/package-linux.sh` and checks both with `scripts/check-linux-package.sh`. Choose and document the builder distribution and resulting glibc floor so the packages can run on the oldest Linux distribution Kiln targets.
- macOS builds an ad-hoc-signed release `Kiln.app` using `scripts/bundle-macos.sh` and verifies the bundle. Developer ID signing and notarization are tracked in [REL1](REL1-macos-signed-release.md).
- A successful run on `main` provides, for each platform, downloadable artifacts for that commit. Verify both jobs and their artifacts on a pull request.
