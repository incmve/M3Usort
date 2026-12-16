# Moving from the Python M3Usort

[← README](../README.md)

Install the new version **next to** your Python install, take over your settings in
its setup wizard, test it, and only then switch the Python one off. Your Python
install is never changed, so you can always go back.

> Don't just change the image tag in your Python compose: the new version needs its
> own compose and `.env`. If you try, it stops with a page that says so.

## 1. Install the new version

Use the compose and `.env` from this repository (see the [README](../README.md)), with
its **own data folder** (`M3USORT_DATA_PATH`) and a **free port**
(`M3USORT_HOST_PORT`): the default 5050 is the Python port too, so use e.g. 5051
while both run.

Point `MOVIES_PATH` and `SERIES_PATH` at the same folders as your Python install:
the existing `.strm` folders are recognised as titles already in your library.

Start it and follow the first page: put the generated `M3USORT_KEY` in `.env`, store it
in your password manager, and recreate the container (`docker compose up -d`).

## 2. Take over your settings

On the wizard's start page click **Coming from the Python version?** and give it:

- your Python `config.py`: in the folder you mounted as `/data/M3Usort` in the Python
  compose;
- the `SECRET_KEY` from the Python `.env`. Python encrypted the provider, Jellyfin,
  TMDB and SMB settings with it. Without it the rest is still taken over and you
  fill those in yourself. It is only used for the import, not stored.

The wizard is then filled in. Every step is still tested; check the values as you go.

| Taken over | Not taken over |
|---|---|
| Provider, admin and playlist password, folders, Jellyfin, TMDB key, schedules, matching, backups and SMB | `GLUETUN_URL` (in the Python `.env`): fill it in at step 8 |
| At **Finish**: playlist groups, custom channels, wanted movies and series | A password that is still Python's default `IPTV`: choose a new one |

Your passwords stay the same, so the playlist link
(`/m3u/sorted.m3u?password=…`) keeps working in TiviMate and Jellyfin; only the
port changes if you use a new one. They are converted to the new format at first use.

## 3. Test, then switch

1. Check Movies, Series, the Playlist and your library in the new version.
2. Point your players at the new port, or give the new version the old port once the
   Python one is stopped.
3. Stop the Python container. Keep its folder until you're sure; going back is just
   starting it again.

Both versions write `.strm` files: don't let both run their schedules for long, or
each one creates the titles the other is busy with.
