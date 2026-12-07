# Versions, releases and the update check

## Where the version comes from

- **Version:** `version` in `Cargo.toml` (semver, e.g. `3.0.0`).
- **Commit:** the git commit, baked in by CI as build arg `M3USORT_GIT_SHA`.
  Local builds show `dev`.

Shown in the page footer, in the log at start, with `m3usort version`, and as JSON:

```
GET /api/version
{"version":"3.0.0","commit":"b83609d…","enabled":true,"beta":false,"latest":"3.1.0",
 "update_available":true,"release_url":"https://github.com/…","checked_at":"…","error":null}
```

## Docker image tags

| Tag | What |
|---|---|
| `incmve/m3usort:latest` | Latest build of `main` |
| `incmve/m3usort:X.Y.Z` | Fixed release, never changes |
| `incmve/m3usort:beta` | Latest build of the `beta` branch (tests, never `latest`) |
| `incmve/m3usort:python` | The frozen Python version (2.0.6), never changes |

Every tag is also on GitHub's registry: `ghcr.io/incmve/m3usort:<tag>`.
The Python tag `alpha` is no longer built; `beta` is now the Rust beta.

## Version numbers

`MAJOR.MINOR.PATCH` (semantic versioning):

- **Fixes only** → raise the last number: 3.2.0 → 3.2.1 → 3.2.2.
- **New features** → raise the middle number, last back to 0: 3.2.2 → 3.3.0.
  A release with features and fixes counts as a feature release.
- **Breaking change** → raise the first number: 4.0.0. Breaking means people
  must do something by hand when updating (e.g. a new required setting), or
  going back to the previous image no longer works.

With beta:

- The number is decided by everything on beta **since the last release**, not
  per commit. The first change after a release raises it (a fix → 3.2.1); a
  feature that follows before the release raises it further (→ 3.3.0).
- A fix to something not released yet doesn't raise it again (a bug found in
  3.2.0 on beta before 3.2.0 is released stays 3.2.0).
- The bump goes in the same commit as the change, together with its line in
  `CHANGELOG.md`. Pushing beta to main then releases it automatically.

## Making a release

Versions start at **3.0.0** (the Python version ended at 2.0.6; old Python image
tags like `1.0.0` stay on Docker Hub).

Releases are automatic:

1. Bump `version` in `Cargo.toml` (run `cargo build` once so `Cargo.lock` follows)
   and add a `## X.Y.Z` section to `CHANGELOG.md`.
2. Merge or push to `main`.
3. CI sees there is no release `vX.Y.Z` yet and:
   - runs tests and clippy,
   - builds and pushes `latest` and `X.Y.Z` (Docker Hub and ghcr.io),
   - creates tag `vX.Y.Z` and a GitHub release with that CHANGELOG section as
     its text (GitHub's own list if the section is missing).

A push to `main` without a version bump only updates `latest`: no release, no
update notice.

By hand still works: push a tag `vX.Y.Z`, or GitHub → Releases → *Draft a new
release* (tag `vX.Y.Z`, target `main`). CI then **fails if the tag doesn't match
`Cargo.toml`**.

A tag with a suffix (`v3.1.0-beta.1`) becomes a pre-release, and only gets its
own image tag (`3.1.0-beta.1`).

The old image tag `rust` is no longer published.

## Update check

- Every 12 hours (first check 30 s after start) the app asks the GitHub API for
  this repo's releases and picks the highest `vX.Y.Z` tag. Other tags are ignored.
- The `:beta` image (built with `M3USORT_CHANNEL=beta`) shows "beta" in the
  footer and checks the newest **successful build of the beta branch** instead
  of releases: "New beta build available (abc1234) · Changes" when it differs
  from the running commit. Beta is never behind main (all work goes through
  beta), so it doesn't check releases.
- Tapping the version in the footer checks right away (anyone can; the app asks
  GitHub at most once a minute, a second tap shows the last result).
- Pre-releases only count if you are running a pre-release yourself.
- If the newest release is higher than the running version, the UI shows a banner
  on the Dashboard (for everyone) with a link to the changelog.
- It **only reports**. Updating is your choice: pull the new image in Arcane, or
  pin `X.Y.Z` in compose.
- Unauthenticated GitHub API calls are limited to 60 per hour per IP; two calls a
  day stays far below that.
- Turn it off with `M3USORT_UPDATE_CHECK=false`. The app then never contacts GitHub.
- A failed check (no internet, GitHub down) is logged as a warning and shown in
  `/api/version` as `error`. The app keeps working.
