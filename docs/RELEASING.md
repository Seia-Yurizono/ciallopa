# Releasing

For routine validation, run the **release** workflow manually on `main`
(`workflow_dispatch`). This dry run checks, builds and smoke-tests the packages
and container image, then saves the packages as workflow artifacts. It publishes
nothing. Reserve Git release tags for builds you intend to distribute.

## Prepare a release

1. Commit the changes and migration instructions in [RELEASE_NOTES.md](RELEASE_NOTES.md)
   and get them onto `origin/main`. The workflow supplies the title from the tag.
2. Start on a clean `main` with Python 3.11+ and Cargo. Run the following with a
   SemVer version without the `v` prefix.

   ```sh
   python3 scripts/release.py <version>
   ```

   The script permits a local untracked `AGENTS.md`. It fetches `origin main`,
   requires matching local and remote heads and rejects an existing local or remote
   `v<version>` tag. Release notes must differ from the nearest reachable version
   tag, falling back to the last `release: prepare` commit when no tag is available.
   Use `--allow-unchanged-notes` only when intentionally reusing the notes.
3. Review the local `release: prepare v<version>` commit and annotated tag.
   The script prints the publication command and stops by default.

   ```sh
   git show --stat HEAD
   python3 scripts/release-version.py --check
   git push origin main v<version>
   ```

   To prepare and publish in one invocation, pass `--push` to the original
   `release.py` command. A tag push triggers publication. The tag must match the
   workspace version. Tags containing a hyphen produce GitHub prereleases and
   leave the Latest release unchanged. See [image tags](DEPLOYMENT.md#image-tags-and-upgrades)
   for the Docker alias policy.

## Version synchronization

[Cargo.toml](../Cargo.toml) supplies `workspace.package.version`. The script edits
this field, runs `cargo update --workspace` to synchronize `Cargo.lock`, then runs
`python3 scripts/release-version.py` to update download links and package names
in `README.md` and the exact Compose image tag. CI checks those references with
`--check`. Provider versions and database schema versions are independent.
Run `python3 scripts/release-test.py` to exercise release preparation offline.

## Registry

Docker publication and registry cleanup share a concurrency group. See
[container cleanup](CONTAINER_CLEANUP.md) for retention and
[deployment recovery](DEPLOYMENT.md#backup-and-restore) for offline backups.

The workflow pushes to GHCR with the job's `GITHUB_TOKEN` (`packages: write`).
A new package is private. To make it public, open Packages → `ciallopa` →
Package settings → Change visibility. Later pushes keep that visibility.
The image's `org.opencontainers.image.source` label links it to this repository.
