# Changelog

## 3.4.0

- **Jellyfin: read tracks.** Jellyfin only knows a .strm item's audio and subtitle tracks after the first play, so a Chromecast can start without subtitles. M3Usort can ask Jellyfin to read them beforehand:
  - automatically for all items (Library page, off by default): new movies and episodes first (up to 10 a minute), then everything already in the library (5 a minute, so ~5,000 items in about 17 hours while nothing plays). The status shows what's left. Items that fail 3 times are skipped for 30 days.
  - for one movie or show first, with the new **Read tracks** button on the Jellyfin page (works even when the automatic part is off). The button only shows when Jellyfin doesn't have the tracks yet (M3Usort keeps track of that: after every read, and once a day it asks Jellyfin).

  A read opens the stream at the provider a few times in a row, which can make the provider drop a stream someone is watching. So reads only happen when nothing has been playing for 10 minutes in a row: nothing in Jellyfin, no Live TV, and the provider (asked before every read) reports 0 connections in use. Each one shows in the logs as "Probed: …".
- Daily summary: new part **New at your provider** (on by default), the movies and series the provider added in the last 24 hours, as on the New page. The library parts now say "Movies added", "Series added" and "New episodes". The log always says whether the summary was sent or there was nothing new.
- Read tracks: switching it off and on again no longer retries items that already failed 3 times.
- Backup settings moved from Admin → Settings to the **Backups** tab ("Edit settings"), next to "Back up now" and the downloads.
- The "Changelog" link of an update notice opens in a new tab.
- Jellyfin page: no more "added 0001-01-01" (Jellyfin's placeholder for no date).
- Jellyfin page on a phone: the buttons (Seasons / Hide seasons, Remove) sit on their own row, so the title and text no longer get squeezed.

## 3.3.0

- **Jellyfin collections**, managed by hand (admin): Jellyfin → Collections lists all collections, makes new ones, shows what's in them and removes movies from them. Collections you made in M3Usort can be deleted there; Jellyfin's own (like "Die Hard Collection") can't.
- On a movie in your library: **Add to collection** (or a new one). A movie Jellyfin doesn't have yet (just added) goes into the collection by itself after Jellyfin's next scan.

## 3.2.0

- **Notifications** to Telegram and/or Home Assistant (Admin → Notifications): Wanted found (with poster), a daily summary of what's new (choose the parts: movies, series, episodes, wanted found), update available, subscription expires soon, and problems (the same problem at most once a day). Each can be switched off.
- Logs: one line per .strm file with its name ("Added: …", "Put back: …", "Overwritten: …") in light blue, notable events (start, wanted found/added/removed, added to library) in green, warnings and errors coloured in full — like the Python version.
- Admin page: a row of links at the top to jump to each section.
- Security: serde_json updated to 1.0.157 (RUSTSEC-2026-0649 and -0650).
- The `:beta` image shows "beta" in the footer and tells you when a newer beta build is ready.

## 3.1.0

- New **Live TV** page: watch the channels of your playlist in the browser. Same groups and order as the playlist; search; shows how many provider connections are in use. Guests can watch too (switch that off on the Playlist page). Every viewer uses one provider connection.
- A deleted episode of a show in the library comes back on the next run (or with "Start download now"). To remove a show for good, delete its whole folder.
- The old "Live TV" menu item is now called **Playlist**.
- Browsers can't play every channel: Dolby (AC3) audio doesn't work in Chrome and Firefox, HEVC needs hardware support, and an iPhone needs iOS 17.1 or newer. Such a channel shows a clear message and is marked in the list.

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
