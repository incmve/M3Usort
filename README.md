# M3Usort (Rust)

> **Work in progress.** This branch is a from-scratch rewrite in Rust.
> For the working Python version, see the `main` branch.

IPTV playlist manager and `.strm` catalog builder for Jellyfin. Same features as the
Python version, rebuilt on Rust + SQLite. Design and milestones: [docs/DESIGN.md](docs/DESIGN.md).

## Quick start

```bash
cp .env.example .env          # set paths/port if needed; leave M3USORT_KEY empty for now
docker compose up -d
```

`docker-compose.yml` takes everything from `.env`: host paths (`M3USORT_DATA_PATH`,
`MOVIES_PATH`, `SERIES_PATH`), host port, image tag and container name. You don't
need to edit the compose file.

Open `http://<host>:5051` (or your `M3USORT_HOST_PORT`). Step 1 shows a generated `M3USORT_KEY`:

1. Put it in `.env` **and in your password manager**.
2. Recreate the container: `docker compose up -d` (Arcane: *Redeploy*).
3. The setup wizard starts. It asks for the **setup code** printed in the container
   log (`Setup code: XXXXXXXX`), so nobody else on your network can claim the admin
   account first.
4. Admin password → provider/proxy: server, username, password (Xtream API login tested) → then **Skip to finish** or go
   on with folders (write-tested), Jellyfin (tested), TMDB (tested), schedules.
   Only the admin password and the provider/proxy are required; the playlist
   password and everything after the provider can be set later under
   **Admin → Settings**, which reuses the same forms and tests. Nothing is saved
   before Finish.

After setup, guests use the app without logging in. Admin pages (`/admin`) need the
admin password. 5 wrong passwords from one IP lock that IP out for 30 minutes.
Lockouts are stored in the database (they survive a restart); clear one with
`docker exec m3usort-rs m3usort reset-ip 192.168.1.20`.

**Guest networks:** guests only need no login from your own networks (LAN, Tailscale
by default; set `M3USORT_GUEST_NETWORKS` to change). From anywhere else every page
asks for the admin password. Behind a reverse proxy, put its IP in
`M3USORT_TRUSTED_PROXIES` so the real client address is used.

**Gluetun (optional):** Admin → Settings → Gluetun with your control server URL
(e.g. `http://192.168.0.58:8001`) shows a VPN card with public IP, city and country
on the dashboard; it turns red when Gluetun is unreachable or the VPN is down.
M3Usort only reads `GET /v1/publicip/ip`. If your Gluetun protects that route
(newer versions do by default), give M3Usort a read-only key in Gluetun's
`/gluetun/auth/config.toml` and fill it in as API key:

```toml
[[roles]]
name = "m3usort"
routes = ["GET /v1/publicip/ip"]
auth = "apikey"
apikey = "generate with: docker run --rm qmcgaw/gluetun genkey"
```

**Backups:** daily to `/data/backups` (inside the data volume, newest 7 kept), optionally
also to an SMB share; restore under Admin → Backups or on a fresh install from the
wizard's first page. **Logs:** Admin → Logs (files in `/data/logs`, 14 days).

Everything about the key (rotation, backup and restore, what happens when it's wrong):
[docs/KEY-MANAGEMENT.md](docs/KEY-MANAGEMENT.md).

All environment settings: [.env.example](.env.example).
Versions and update check: [docs/RELEASING.md](docs/RELEASING.md).

## Commands

The image has no shell: it holds only the `m3usort` program. So `sh`, `bash`, `ls`
and the Arcane/Portainer console don't work in this container. Type the commands below
on the Docker host as shown (`m3usort-rs` is the default container name,
`M3USORT_CONTAINER_NAME` in `.env`; run `docker compose` in the folder with
`docker-compose.yml`).

| What | Type on the Docker host |
|---|---|
| New random admin password, logs out all admin sessions | `docker exec m3usort-rs m3usort reset-admin` |
| List IPs that are locked out | `docker exec m3usort-rs m3usort locked-ips` |
| Clear a login lockout | `docker exec m3usort-rs m3usort reset-ip 192.168.1.20` (or `--all`) |
| Check a backup and put it in place at the next start | `docker exec m3usort-rs m3usort restore /data/backups/<file>` (add `--without-credentials` for a backup made with another key) |
| Version and commit | `docker exec m3usort-rs m3usort version` |
| Re-encrypt stored credentials with a new key | `docker compose stop m3usort` then `docker compose run --rm m3usort rotate-key` (prints the new key; see [KEY-MANAGEMENT](docs/KEY-MANAGEMENT.md)) |
| Print a new random key (no container needed) | `docker run --rm incmve/m3usort:rust gen-key` |

`serve` (the web app) and `healthcheck` (used by Docker's HEALTHCHECK) run by
themselves; you never type them.

**Looking at files:** the data is a normal folder on the host (`M3USORT_DATA_PATH`:
database, `backups/`, `logs/`). In the app: Admin → Files and Admin → Logs. For a
throwaway shell with the same folders:
`docker run --rm -it --volumes-from m3usort-rs busybox sh` (`/data` is the same as in
M3Usort; gone on `exit`).

## Development

```bash
cargo test
cargo clippy --all-targets -- -D warnings
# Without Docker: M3USORT_DATA_DIR (default /data) and M3USORT_PORT (default 5050)
M3USORT_DATA_DIR=./dev-data M3USORT_PORT=5099 cargo run
```
