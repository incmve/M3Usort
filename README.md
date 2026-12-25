# M3Usort

IPTV playlist manager and `.strm` builder for Jellyfin, on Rust + SQLite.

- **Movies and series** from your provider as `.strm` files; new episodes arrive by themselves.
- **Wanted list**: titles your provider doesn't have yet are added as soon as they show up; optionally picked from TMDB or imported from your TMDB watchlist.
- **Discover** (optional): trending and coming-soon titles from TMDB, checked against your provider.
- **Playlist**: your provider's live channels filtered and sorted into your own M3U, and **Live TV** in the browser.
- **Jellyfin**: who watched what, collections, subtitles ready before the first play.
- **Notifications** to Telegram or Home Assistant, daily backups, logs.

> **Coming from the Python version?** See [Moving from Python](docs/MOVING-FROM-PYTHON.md). The old version is frozen on the [`python`](https://github.com/incmve/M3Usort/tree/python) branch.

## Install

```bash
cp .env.example .env      # set paths and port; leave M3USORT_KEY empty
docker compose up -d
```

1. Open `http://<host>:5050` (your `M3USORT_HOST_PORT`). Copy the generated `M3USORT_KEY` into `.env` **and your password manager**.
2. Run `docker compose up -d` again (Arcane: *Redeploy*). A restart is not enough.
3. Finish the setup wizard within **10 minutes** of the container starting (missed it? restart). Only the admin password and the provider are needed; the rest can wait for **Admin → Settings**.

All settings for the container are in [.env.example](.env.example), one line each. You don't edit `docker-compose.yml`.

## Documentation

| Page | About |
|---|---|
| [Login and access](docs/LOGIN.md) | Guests, admin, users, codes, reverse proxy (zoraxy) |
| [Backups and logs](docs/BACKUPS-AND-LOGS.md) | Daily backups, SMB, restoring, the log page |
| [Commands](docs/COMMANDS.md) | `reset-admin`, `reset-ip`, `reset-mfa`, `restore`, … |
| [Key management](docs/KEY-MANAGEMENT.md) | `M3USORT_KEY`, rotating it, restoring with another key |
| [Notifications](docs/NOTIFICATIONS.md) | Telegram, Home Assistant |
| [TMDB features](docs/TMDB.md) | Wanted list search, Discover page, watchlist import |
| [Gluetun card](docs/GLUETUN.md) | VPN status on the dashboard |
| [Updates and images](docs/UPDATES.md) | `latest`, `beta`, `alpha`, the update check |
| [Changelog](CHANGELOG.md) | What changed per version |

Development: `cargo test`, `cargo clippy --all-targets -- -D warnings`, and `M3USORT_DATA_DIR=./dev-data M3USORT_PORT=5099 cargo run`.
