# Changelog

## 3.6.2

### 🐛 Fixes

- Wanted titles picked from TMDB are also found while the provider's new entry has no TMDB id yet, and when the provider's year differs from TMDB's or is missing

## 3.6.1

### 🧹 Other changes

- "Refresh catalog now" also checks the wanted list right after, so new titles at the provider don't wait for the next VOD run

## 3.6.0

### ✨ New features

- Wanted list can search TMDB: pick the right title (poster, year) and it is found by its TMDB id, whatever the provider calls it; titles not out yet show their release date (Admin → Settings → TMDB, off by default)
- Discover page: trending, popular and coming-soon titles from TMDB, showing what your provider has, what is in your library and what is on your wanted list; add or put on the wanted list in one click (Admin → Settings → TMDB, off by default; only in the menu when on)
- Import your TMDB watchlist into the wanted list: connect your TMDB account once, each VOD run adds new titles (Admin → Settings → TMDB, off by default)

## 3.5.3

### 🐛 Fixes

- Movies the provider re-adds under a new id keep playing: M3Usort finds the same film again (TMDB id, or title and year) and fixes the .strm; movies without a replacement are reported once in the log

## 3.5.2

### 🧹 Other changes

- The log says who added a movie or show and who added or removed a wanted title: guests by IP, logged-in users by name and IP

## 3.5.1

### 🐛 Fixes

- Auto-refresh on the log page stays on after switching tabs, filtering or changing the date

## 3.5.0

### ✨ New features

- Log in from outside your home network with a name, a password and a 6-digit code from an authenticator app
- User accounts (Admin → Users): create, block, reset a code, give a new temporary password
- 10 recovery codes per account for a lost phone
- `m3usort reset-mfa NAME` removes a code from the command line (also for the admin)
- 5 wrong codes for one account lock its code step for 30 minutes, from any address
- Notification when logins from outside are locked after 5 wrong attempts
- Login from outside can also be left to your reverse proxy (e.g. zoraxy with passkeys); its users are guests, the admin adds the admin password
- Logins and failed logins are logged with "Login:" / "Login failed:" and colored in Admin → Logs
- Choose what guests can do (Admin → Users): Dashboard, Refresh catalog, Browse, Add titles, Wanted list, Live TV
- Wanted list asks "Add anyway?" when a similar title is already on it
- Wanted titles are found regardless of capitals, punctuation, accents or how a number is written ("Dune Part 3" finds "Dune: Part Three"); a year in the term, like "Dune (1984)", only finds that year

**Note:** behind a reverse proxy, set `M3USORT_TRUSTED_PROXIES` to the proxy's IP.

### 🐛 Fixes

- A show whose folder was deleted outside M3Usort (Jellyfin, Sonarr, JellyClean, a file manager) now leaves the library instead of being fetched again every run; when many folders are missing at once, M3Usort assumes the share isn't mounted and leaves them alone

### 🧹 Other changes

- Everything through an untrusted proxy now counts as outside and needs a login (before: guests through the proxy got in without one)
- From outside, the menu only shows "Log in" until you are logged in
- The "Guests can watch Live TV" switch moved from the Playlist page to Admin → Users (your setting is kept)
- Guests can only refresh the catalog when you allow it (off by default)
- Everyone is logged out once after updating
- New `:alpha` image for trying out features before beta; it shows "alpha" in the footer and reports newer alpha builds
- README is short now; the details moved to pages in `docs/`
- `.env.example` has one short line and an example per setting
- The VOD job log line says when it was started by hand and how many wanted titles were checked

### 🔒 Security

- Provider username and password are masked in the "Last refresh" message on the dashboard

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
