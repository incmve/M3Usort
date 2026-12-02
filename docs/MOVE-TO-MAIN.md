# Checklist: the Rust version becomes `main`

Do these in order. Nothing here is done yet.

## Before

- [ ] Python users (3, all on `:alpha`) know about the move and have
      [MOVING-FROM-PYTHON.md](MOVING-FROM-PYTHON.md).
- [ ] Copy the frozen Python image `incmve/m3usort:alpha` (no rebuild) to Docker Hub as
      `:python` and to GitHub's registry as a second copy:
      ```bash
      echo <GitHub token with write:packages> | docker login ghcr.io -u incmve --password-stdin
      docker buildx imagetools create -t incmve/m3usort:python \
        -t ghcr.io/incmve/m3usort:python incmve/m3usort:alpha
      ```
      Then on GitHub: your profile → Packages → `m3usort` → Package settings → change
      visibility to **public** (a first push is private) and connect it to the
      `M3Usort` repository.

## Branches (GitHub → Settings → Branches)

1. [ ] Rename `alpha` → `python`, tag it `python-final`. This is the frozen Python
       version (2.0.6, with the crash fixes). Lock it (*Lock branch*).
2. [ ] Make `rust` the default branch (the default branch can't be deleted).
3. [ ] Delete the old `main` (2.0.5; everything in it is in `python` except a CI
       action bump), `beta` and `fix/provider-user-agent`.
4. [ ] Rename `rust` → `main`, the default branch. GitHub redirects old links to
       `rust`.

Old Docker images (`:latest` = Python 2.0.5, `:alpha`, `:beta`) stay on Docker Hub
until `:latest` is overwritten below. The Python workflow only builds for branches
`main`, `beta` and `alpha`; on `python` it never runs again.

## Workflow (`.github/workflows/docker-image.yml`)

- [ ] `on.push.branches` and `on.pull_request.branches`: `rust` → `main`.
- [ ] Name: `Docker Image CI` (drop "(rust)").
- [ ] Image tags on a push to `main`: **`latest`**, plus `rust` for a while so
      existing installs (`M3USORT_IMAGE_TAG=rust`) keep updating.
- [ ] Image tags on a release tag: `latest`, `X.Y.Z` and `rust-X.Y.Z`.
- [ ] Release job: `--latest=false` → mark the release as latest (pre-releases
      excepted).
- [ ] Keep the release tag prefix `rust-v`: installed versions only look for
      `rust-v*` releases (`src/version.rs`). Switching to `v*` would need a release that
      understands both first.
- [ ] Publish to **both registries**: every tag also as `ghcr.io/incmve/m3usort:<tag>`.
      Add `permissions: packages: write` to the build job, a second
      `docker/login-action` step with `registry: ghcr.io`, `username: ${{ github.actor }}`,
      `password: ${{ secrets.GITHUB_TOKEN }}`, and the ghcr.io names to the tags.
      Add `LABEL org.opencontainers.image.source=https://github.com/incmve/M3Usort` to the
      Dockerfile so the package is linked to the repo automatically.
- [ ] Add `cargo audit`: on every push and PR, and weekly via `on.schedule` (schedules
      only run on the default branch). The build job already skips anything that
      isn't a push.

## Repository files

- [ ] **Image tag `latest`** instead of `rust`: `docker-compose.yml`
      (`M3USORT_IMAGE_TAG` default), `.env.example`, README commands.
- [ ] **Default port 5050** instead of 5051 (`docker-compose.yml`, `.env.example`,
      README). MOVING-FROM-PYTHON.md: side by side, the new one needs another port
      (Python uses 5050).
- [ ] Links to `blob/rust` / `tree/rust` → `main`: README, MOVING-FROM-PYTHON.md, the
      "Python setup" stop page in `src/web.rs`. Remove the "Work in progress" banner.
- [ ] Release `rust-v1.0.0`.

## After

- [ ] **Dependabot** (`.github/dependabot.yml`): `cargo` and `github-actions`, weekly,
      grouped into one PR. Turn on *Dependabot alerts* and *security updates*
      (Settings → Code security). Its PRs only run the test job (no secrets needed).

## Can be done today (doesn't depend on the default branch)

- [ ] **Secret scanning alerts** and **push protection**: Settings → Code security →
      *Secret Protection*. Free for public repositories; it scans every branch and the
      whole history.
