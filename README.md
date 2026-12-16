# M3Usort

> **Coming from the Python version?** Install this one next to it and take over your
> settings in the setup wizard: [docs/MOVING-FROM-PYTHON.md](docs/MOVING-FROM-PYTHON.md).

IPTV playlist manager and `.strm` builder for Jellyfin, on Rust + SQLite.
The old Python version is frozen on the
[`python`](https://github.com/incmve/M3Usort/tree/python) branch.

## What it does

- **Movies and series** from your provider as `.strm` files for Jellyfin: browse,
  add, and new episodes arrive by themselves. A deleted episode comes back on the
  next run.
- **Wanted list**: titles your provider doesn't have yet are added as soon as they
  show up.
- **Playlist**: your provider's live channels filtered and sorted into your own
  M3U; **Live TV** to watch them in the browser.
- **Jellyfin**: see what's watched by whom and remove items, manage
  collections, and have Jellyfin read audio and subtitle tracks before the first
  play (so a Chromecast starts with subtitles).
- **Notifications** to Telegram or Home Assistant, daily backups, logs.

## Install

```bash
cp .env.example .env      # set paths and port; leave M3USORT_KEY empty
docker compose up -d
```

All settings for the container are in `.env` ([.env.example](.env.example) explains
each one); you don't edit `docker-compose.yml`.

1. Open `http://<host>:5050` (your `M3USORT_HOST_PORT`). It shows a generated
   `M3USORT_KEY`. Put it in `.env` **and in your password manager**.
2. Run `docker compose up -d` again (Arcane: *Redeploy*). A restart is not enough.
3. The setup wizard is open for **10 minutes** after the container starts, so nobody
   else can claim the admin account. Missed it? Restart the container.
4. Set the admin password and the provider/proxy. Everything else (folders,
   Jellyfin, TMDB, schedules, backups, Gluetun) is optional: *Skip to finish* and set
   it later under **Admin → Settings** (backups: **Admin → Backups**).

## Who can do what

- **Guests** (no login, only from your own networks): browse Movies, Series and New,
  add titles to the library, manage the Wanted list, watch Live TV (the admin can
  turn that off on the Playlist page).
- **Admin**: also Library, Playlist, Jellyfin and Admin. On your own networks the
  admin password is enough.
- **Users** (Admin → Users): accounts for logging in from outside. A user can do what
  a guest can.
- **From outside your networks** everyone logs in with a name, a password and a
  6-digit code from an authenticator app (Google Authenticator, Microsoft
  Authenticator, Aegis, …), with 10 recovery codes for a lost phone. The admin logs
  in as `admin`, after setting up the admin code once on your own network
  (Admin → Users).
- By default your networks are the private LAN ranges and Tailscale addresses
  (100.x); change with `M3USORT_GUEST_NETWORKS`. Through a Tailscale subnet router
  you arrive with the router's LAN address, so that counts as LAN.
- **Behind a reverse proxy** (zoraxy, nginx, …) set `M3USORT_TRUSTED_PROXIES` to the
  proxy's IP. Without it, everything through the proxy counts as outside (so it
  always asks for a login) and M3Usort only sees the proxy's address. **Admin →
  Access** shows the address M3Usort sees for you.
- **Or let your reverse proxy do the login** (Admin → Users → Login from outside →
  Your reverse proxy). Everyone your proxy logged in (e.g. zoraxy's own login with
  passkeys) is a guest in M3Usort; the admin adds the admin password, no code.
  M3Usort reads the username from the `Remote-User` header (zoraxy 3.3.5+ sends it;
  the header name can be changed) and only from `M3USORT_TRUSTED_PROXIES`, which
  must be set. Requests without it get "log in via your reverse proxy". Switching
  to this deletes all local users (not the admin).
  **In zoraxy, the M3Usort site must use Zoraxy Auth:** only then does zoraxy remove
  a `Remote-User` header a visitor sends along. With no login or basic auth on that
  site, anyone can make up a name and get in as a guest.
- 5 wrong passwords or codes lock that IP out for 30 minutes; 5 wrong codes for one
  account (from any address) lock that account's code step for 30 minutes.

## Backups and logs

- Daily backup to `backups/` in the data folder (newest 7 kept), optionally also to an
  SMB share. **Admin → Backups**: back up now, download, restore, and *Edit settings*
  for the time, how many to keep and the SMB share. On a fresh install you can also
  restore from the wizard's first page.
- Logs: **Admin → Logs** (14 days, in `logs/` in the data folder). Logins are
  purple, failed logins magenta; search for `Login` to see only those.
- The key, backups and restoring with another key:
  [docs/KEY-MANAGEMENT.md](docs/KEY-MANAGEMENT.md).

## Commands

Type these on the Docker host. The container has no shell, so `sh`, `bash`, `ls`
and the Arcane console don't work in it. `m3usort-rs` is the default container name.

```bash
docker exec m3usort-rs m3usort version                  # version and commit
docker exec m3usort-rs m3usort reset-admin              # new admin password
docker exec m3usort-rs m3usort locked-ips               # IPs that are locked out
docker exec m3usort-rs m3usort reset-ip 192.168.1.20    # unlock one IP (or --all)
docker exec m3usort-rs m3usort reset-mfa admin          # remove a login code (admin or a user name)
docker exec m3usort-rs m3usort restore /data/backups/<file>   # then: docker restart m3usort-rs
```

Changing the key (`rotate-key`) needs the app stopped: see
[docs/KEY-MANAGEMENT.md](docs/KEY-MANAGEMENT.md).

To look at the files: they are in `M3USORT_DATA_PATH` on the host, or use
**Admin → Files**.

## Optional: Gluetun card

**Admin → Settings → Gluetun**: fill in the control server URL (e.g.
`http://192.168.0.58:8001`) and the dashboard shows the VPN's IP, city and country;
red when Gluetun or the VPN is down. If your Gluetun asks for a key, allow M3Usort
only this route in Gluetun's `/gluetun/auth/config.toml`:

```toml
[[roles]]
name = "m3usort"
routes = ["GET /v1/publicip/ip"]
auth = "apikey"
apikey = "<generate with: docker run --rm qmcgaw/gluetun genkey>"
```

## Updates

- Image tags: `latest` (newest release), `X.Y.Z` (a fixed version), `beta` (test
  builds). Also on `ghcr.io/incmve/m3usort`. The old Python version is `python`.
- The app checks GitHub for a new release every 12 hours and shows a notice on the
  Dashboard with a link to the changelog. Tap the version at the bottom of a page
  to check right away. It never updates by itself: pull the new image yourself.
- The `beta` image shows "beta" next to the version and tells you when a newer beta
  build is ready instead of a new release. Beta is always the same as or newer than
  `latest`. The `alpha` image works the same way, for features that aren't in beta yet.
- Turn the check off with `M3USORT_UPDATE_CHECK=false` in `.env`; the app then
  never contacts GitHub.
- What changed per version: [CHANGELOG.md](CHANGELOG.md).

## More

- Notifications (Telegram, Home Assistant): [docs/NOTIFICATIONS.md](docs/NOTIFICATIONS.md)
- Development: `cargo test`, `cargo clippy --all-targets -- -D warnings`, and
  `M3USORT_DATA_DIR=./dev-data M3USORT_PORT=5099 cargo run`
