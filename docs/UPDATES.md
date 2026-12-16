# Updates and images

[← README](../README.md)

## Image tags

| Tag | What |
|---|---|
| `latest` | Newest release |
| `X.Y.Z` | A fixed version, e.g. `3.4.1` |
| `beta` | Test builds; always the same as or newer than `latest` |
| `alpha` | Features that aren't in beta yet |
| `python` | The old Python version (frozen) |

Set the tag with `M3USORT_IMAGE_TAG` in `.env`. All images are also on `ghcr.io/incmve/m3usort`.

## Update check

- Every 12 hours the app checks GitHub for a new release and shows a notice on the Dashboard with a link to the changelog. Tap the version at the bottom of a page to check right away.
- It never updates by itself: pull the new image yourself.
- `beta` and `alpha` show their name next to the version and report a newer build of their own channel instead.
- Turn the check off with `M3USORT_UPDATE_CHECK=false`; the app then never contacts GitHub.

What changed per version: [CHANGELOG.md](../CHANGELOG.md).
