# Release Process

This document describes how to create a new release of Rotary Club.

## Automated Release Workflow

Releases are automated via GitHub Actions. When you push a version
tag, the workflow automatically:

1. Builds release binaries for amd64 and arm64
2. Runs tests to verify correctness
3. Creates Debian packages (.deb) for both architectures
4. Creates a GitHub release for the tag
5. Attaches the .deb packages to the release
6. Generates release notes from the merged pull requests
7. Runs each package on an emulated baseline CPU, then triggers the APT
   repository update

## Creating a Release

### 1. Update Version Number

Edit `Cargo.toml` and update the version:

```toml
[package]
name = "rotaryclub"
version = "1.3.0"  # Update this
```

### 2. Update Cargo.lock

```bash
cargo build --release
```

### 3. Open a Pull Request

`main` is protected, so the version bump goes through a pull request like
any other change:

```bash
git switch -c release-1.3.0
git add Cargo.toml Cargo.lock
git commit -m "Bump version to 1.3.0"
git push -u origin release-1.3.0
gh pr create --fill
```

### 4. Merge When CI Is Green

```bash
gh pr checks --watch
gh pr merge --rebase
```

### 5. Create and Push Tag

Merging rewrites the commit, so tag `main` after pulling it, not the
release branch. Pushing the tag triggers the automated release workflow:

```bash
git switch main
git pull --ff-only
git tag v1.3.0
git push origin v1.3.0
```

This triggers the GitHub Actions workflow which automatically:
- Builds release binaries for amd64 and arm64
- Runs tests
- Creates .deb packages
- Creates a GitHub release with auto-generated release notes
- Attaches the .deb packages to the release

### 6. Check the release

The tag push is the whole release: the workflow builds the binaries, runs
the tests, builds the .deb for amd64 and arm64, and attaches them to a
GitHub release. It also audits the dependency tree first and will not
publish a release if an advisory is outstanding.

The workflow then runs each package on an emulated baseline CPU and, if
that passes, triggers the APT repository update. The GitHub release is
published without waiting for that check, so confirm that the whole run
succeeded:

```bash
gh run list --workflow build-deb.yml --limit 1
```

The APT repository also updates daily from the published release, whether
or not that check passed, so delete a release that fails it. To update the
repository by hand:

```bash
gh workflow run update-repo.yml -R charlieh0tel/apt-repo
```

This crate is not published to crates.io. A `cargo publish` step used to
be documented here, but `rotaryclub` has never existed on crates.io, so
the step has never run.

## Version Format

- **Format**: `vMAJOR.MINOR.PATCH`
- **Examples**: `v1.0.0`, `v1.2.3`

## Manual Testing Before Release

Before creating a release, test locally:

```bash
# Run all tests
cargo test

# Check for warnings
cargo clippy

# Check formatting
cargo fmt --check

# Build release binary
cargo build --release
```

## Troubleshooting

### Release Already Exists

If you need to recreate a release:

```bash
# Delete the release (keeps the tag)
gh release delete v1.3.0

# Delete the tag locally and remotely
git tag -d v1.3.0
git push origin --delete v1.3.0

# Recreate and push the tag to trigger the workflow again
git tag v1.3.0
git push origin v1.3.0
```
