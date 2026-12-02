# Checklist: the Rust version becomes `main`

Do these in order. Nothing here is done yet.

## Before

- [ ] Python users (3, all on `:alpha`) know about the move and have
      [MOVING-FROM-PYTHON.md](MOVING-FROM-PYTHON.md).
- [ ] Release Python 2.0.6 (crash fixes): merge `alpha` → `beta` → `main`, so `:latest`
      gets them before it changes.
- [ ] Freeze Python: branch `python` and tag `python-final` from that `main`; copy the
      image `incmve/m3usort:latest` to `incmve/m3usort:python` (no rebuild).
- [ ] Lock the `python`, `alpha` and `beta` branches (Settings → Branches → rule →
      *Lock branch*), so no push rebuilds `:alpha`.
- [ ] Delete `fix/provider-user-agent` (everything in it is already in `main`).

## The move

- [ ] On `rust`: `git merge -s ours --allow-unrelated-histories main`, so the Python
      history stays visible; then move `main` to `rust` (no force-push).
- [ ] Build workflow: build on `main` instead of `rust`.
- [ ] **Image tag `latest`** instead of `rust` (workflow, `docker-compose.yml`,
      `.env.example`, README). Keep publishing `:rust` for a while so existing
      installs (`M3USORT_IMAGE_TAG=rust`) keep updating; tell them to switch.
- [ ] **Default port 5050** instead of 5051 (`docker-compose.yml`, `.env.example`,
      README). MOVING-FROM-PYTHON.md: while both run side by side, the new one needs
      another port (Python uses 5050).
- [ ] Links: README, MOVING-FROM-PYTHON.md and the "Python setup" stop page in
      `src/web.rs` point at `blob/rust` / `tree/rust` → `main`. Remove the
      "Work in progress" banner.
- [ ] Release `rust-v1.0.0` (the update check reads the `rust-v*` releases).

## After

- [ ] **Dependabot** (`.github/dependabot.yml` on `main`): `cargo` and
      `github-actions`, weekly, grouped into one PR. Turn on *Dependabot alerts* and
      *security updates* (Settings → Code security).
- [ ] `cargo audit` in CI: on every push, plus a weekly scheduled run (schedules only
      run on the default branch).
- [ ] Delete the `rust` branch once nothing points at it anymore.

## Can be done today (doesn't depend on the default branch)

- [ ] **Secret scanning alerts** and **push protection**: Settings → Code security →
      *Secret Protection*. Free for public repositories; it scans every branch and the
      whole history, not only `main`.
