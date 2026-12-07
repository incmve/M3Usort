# M3Usort

> **Coming from the Python version?** Install this one next to it and take over your
> settings in the setup wizard: [docs/MOVING-FROM-PYTHON.md](docs/MOVING-FROM-PYTHON.md).

IPTV playlist manager and `.strm` builder for Jellyfin, on Rust + SQLite.
The old Python version is frozen on the
[`python`](https://github.com/incmve/M3Usort/tree/python) branch.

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
   it later under **Admin → Settings**.

## Who can do what

- **Guests** (no login, only from your own networks): browse Movies, Series and New,
  add titles to the library, manage the Wanted list, watch Live TV (the admin can
  turn that off on the Playlist page).
- **Admin**: also Library, Playlist, Jellyfin and Admin.
- Outside your networks every page asks for the admin password. By default your
  networks are the private LAN ranges and Tailscale addresses (100.x); change with
  `M3USORT_GUEST_NETWORKS`. Through a Tailscale subnet router you arrive with the
  router's LAN address, so that counts as LAN. Behind a reverse proxy, set
  `M3USORT_TRUSTED_PROXIES`. **Admin → Access** shows the address M3Usort sees for you.
- 5 wrong passwords lock that IP out for 30 minutes.

## Backups and logs

- Daily backup to `backups/` in the data folder (newest 7 kept), optionally also to an
  SMB share. Restore under **Admin → Backups**, or on a fresh install from the
  wizard's first page.
- Logs: **Admin → Logs** (14 days, in `logs/` in the data folder).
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
- Turn the check off with `M3USORT_UPDATE_CHECK=false` in `.env`; the app then
  never contacts GitHub.
- What changed per version: [CHANGELOG.md](CHANGELOG.md).

## More

- Notifications (Telegram, Home Assistant): [docs/NOTIFICATIONS.md](docs/NOTIFICATIONS.md)
- Development: `cargo test`, `cargo clippy --all-targets -- -D warnings`, and
  `M3USORT_DATA_DIR=./dev-data M3USORT_PORT=5099 cargo run`
