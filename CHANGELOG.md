# Changelog

Each version's section becomes the text of its GitHub release.

## 3.0.1

- TV shows without a TMDB id are now found by searching TMDB on title plus start date or year (or the title alone when TMDB has only one show with that name). Settings and counts under Library.
- Jellyfin is used when a URL is filled in, the SMB copy when a host is filled in. The separate "Use" checkboxes are gone (unticking one silently removed the key).
- Stored passwords and keys show as dots instead of an empty field. Every password field has an eye button; for a stored one it asks for the admin password first.
- Files: the search looks in movies and series at the same time, as you type.
- Dashboard: "in use" connections are fresh from the provider when you open it and every minute while it's open (was up to 6 hours old).
- Tap the version at the bottom of any page to check for an update right away.
- Dependency cleanup: cargo audit is clean.

## 3.0.0

- First Rust release of M3Usort.
