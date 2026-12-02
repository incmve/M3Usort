# Checklist: the Rust version becomes `main`

## Done

- [x] Frozen Python image copied (no rebuild, same digest `sha256:9acc100c…` as
      `:alpha`): `incmve/m3usort:python` and `ghcr.io/incmve/m3usort:python`.
- [x] Workflow: builds on `main`; tag `latest` on every push, `X.Y.Z` on a
      release (the `rust` image tag is no longer published); everything also on `ghcr.io`; releases marked as
      latest; `cargo audit` on push/PR and weekly; manual *Run workflow* button.
      Release tags are plain `vX.Y.Z`.
- [x] Dockerfile label linking the image to the repo.
- [x] Default image tag `latest` and port 5050 (compose, `.env.example`, README,
      docs). Links to `main`/`python`, "Work in progress" banner removed.
- [x] `.github/dependabot.yml`: cargo, GitHub Actions and the Docker base images,
      weekly, grouped.
- [x] `sha2` 0.11.2 was yanked: updated to 0.11.3.

## For Marcel (GitHub settings; not possible from Claude's session)

In this order:

1. [ ] Inform the 3 Python users (they run `:alpha`, which never changes; send them
       [MOVING-FROM-PYTHON.md](MOVING-FROM-PYTHON.md)).
2. [ ] Settings → General → Default branch: switch to **`rust`**.
3. [ ] Branches page: rename **`alpha` → `python`**.
4. [ ] Branches page: delete **`main`** (old 2.0.5), **`beta`**,
       **`fix/provider-user-agent`** and **`ops/copy-python-image`**.
5. [ ] Branches page: rename **`rust` → `main`** (stays the default branch).
6. [ ] Settings → Rules → Rulesets → New branch ruleset for `python`: *Restrict
       updates* + *Restrict deletions* (locks the frozen version).
7. [ ] Actions → Docker Image CI → **Run workflow** on `main`: the first build of
       `:latest` (Rust) on Docker Hub and ghcr.io. (Renaming doesn't trigger a build.)
8. [ ] Profile → Packages → `m3usort` → Package settings: visibility **public**, and
       *Connect repository* → `M3Usort`. (A first push to ghcr.io is private.)
9. [ ] Settings → Code security: turn on **Dependabot alerts**, **Dependabot security
       updates**, **Secret Protection** (secret scanning) and **Push protection**.
10. [ ] Optional: tag the frozen version on your PC:
        `git fetch && git tag python-final origin/python && git push origin python-final`
        (the locked branch already keeps it; the tag is just a fixed name).
11. [ ] Your own install: `M3USORT_IMAGE_TAG=latest` in `.env`, then
        `docker compose up -d`. The `rust` tag no longer gets updates.
12. [ ] Optional: delete the old `rust` tag on Docker Hub (Tags). On ghcr.io `rust`
        and `latest` are one version: leave it, the next build moves `latest` away.

## Later

- [ ] First release **`v3.0.0`** when you're happy with the tests (3.0.0: a new major
      version after Python 2.0.6, and no clash with old Python image tags such as
      `1.0.0`). See [RELEASING.md](RELEASING.md).
