# Changelog

## 3.4.2

### 🐛 Fixes

- Posters and channel logos load from outside your home network: images on a LAN address (e.g. rewritten by an IPTV proxy) now go through M3Usort, instead of timing out in the browser
- Tiles show the TMDB poster first and the provider's image as fallback, like the detail page

### 🧹 Other changes

- The version is only shown to logged-in visitors and guests on your home network, no longer on the login page

## 3.4.1

### 🐛 Fixes

- New titles without an image from the provider get their poster within the hour, instead of only after the nightly jobs or after opening them

## 3.4.0

### ✨ New features

- Read audio and subtitle tracks of .strm items in Jellyfin before the first play, so a Chromecast starts with subtitles (Library page, off by default)
- **Read tracks** button on the Jellyfin page to do one movie or show first
- Daily summary part **New at your provider**: what the provider added in the last 24 hours, as on the New page (on by default)

**Note:** a read opens the stream at the provider a few times, so it only runs when nothing has played for 10 minutes. Expect a few nights for a large library.

### 🐛 Fixes

- Jellyfin page no longer shows "added 0001-01-01"
- Jellyfin page on a phone: buttons no longer squeeze the title and text
- Changelog link of an update notice opens in a new tab

### 🧹 Other changes

- Backup settings moved to the **Backups** tab
- Daily summary parts renamed to "Movies added", "Series added" and "New episodes"
- The log always says whether the daily summary was sent or there was nothing new

## 3.3.0

### ✨ New features

- Manage Jellyfin collections: list, create, see what's in them, remove movies, delete your own (Jellyfin → Collections)
- **Add to collection** on a movie in your library; a movie Jellyfin doesn't have yet is added after its next scan

## 3.2.0

### ✨ New features

- Notifications to Telegram and/or Home Assistant: Wanted found, daily summary, update available, subscription expiry and problems (Admin → Notifications)
- Logs show one line per .strm file in light blue and notable events in green
- Admin page: links at the top to jump to each section
- The `:beta` image shows "beta" in the footer and reports newer beta builds

### 🔒 Security

- serde_json updated to 1.0.157 (RUSTSEC-2026-0649, RUSTSEC-2026-0650)

## 3.1.0

### ✨ New features

- **Live TV** page: watch your playlist's channels in the browser, also as a guest (can be switched off on the Playlist page)
- A deleted episode of a show in your library comes back on the next run

**Note:** browsers can't play every channel (Dolby audio in Chrome and Firefox, HEVC without hardware support, iOS older than 17.1). Those channels are marked in the list.

### 🧹 Other changes

- The old "Live TV" menu item is now called **Playlist**

## 3.0.1

### ✨ New features

- TV shows without a TMDB id are found by searching TMDB on title and year
- Eye button on every password field; a stored one asks for the admin password first
- Tap the version at the bottom of a page to check for an update

### 🐛 Fixes

- Stored passwords and keys show as dots instead of an empty field
- Unticking a "Use" checkbox no longer silently removes a stored key: Jellyfin and the SMB copy are used when filled in
- Dashboard shows connections in use fresh from the provider (was up to 6 hours old)

### 🧹 Other changes

- Files: one search for movies and series, as you type
- Dependency cleanup: cargo audit is clean

## 3.0.0

- First Rust release of M3Usort
