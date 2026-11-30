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

The image has no shell (distroless: only the m3usort binary), so `docker exec -it … sh`
and an Arcane/Portainer console don't work. Run a command directly instead:

```bash
docker exec m3usort-rs m3usort reset-admin          # app running
docker exec m3usort-rs m3usort locked-ips
docker compose run --rm m3usort rotate-key          # app stopped first: docker compose stop
docker run --rm incmve/m3usort:rust gen-key         # no container needed
```

`m3usort-rs` is the default container name (`M3USORT_CONTAINER_NAME` in `.env`).

```
m3usort serve         Run the web app (default)
m3usort gen-key       Print a new random M3USORT_KEY
m3usort rotate-key    Re-encrypt stored credentials with a new key (app must be stopped)
m3usort reset-admin   New random admin password, logs out all admin sessions
m3usort reset-ip IP   Clear a login lockout (or --all)
m3usort locked-ips    List IPs that are locked out
m3usort restore FILE  Check a backup and put it in place at the next start
                      (--without-credentials for a backup made with another key)
m3usort version       Print version and commit
m3usort healthcheck   Used by the Docker HEALTHCHECK
```

## Development

```bash
cargo test
cargo clippy --all-targets -- -D warnings
# Without Docker: M3USORT_DATA_DIR (default /data) and M3USORT_PORT (default 5050)
M3USORT_DATA_DIR=./dev-data M3USORT_PORT=5099 cargo run
```
