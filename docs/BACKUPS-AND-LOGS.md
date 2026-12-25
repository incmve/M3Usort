# Backups and logs

[← README](../README.md)

## Backups

- A daily backup goes to `backups/` in the data folder; the newest 7 are kept. Optionally also to an SMB share.
- **Admin → Backups**: back up now, download, restore, and *Edit settings* for the time, how many to keep and the SMB share.
- On a fresh install you can also restore from the setup wizard's first page.
- Backups are encrypted with your `M3USORT_KEY`. Restoring with another key: [Key management](KEY-MANAGEMENT.md).

## Logs

- **Admin → Logs**: 14 days, also in `logs/` in the data folder. Passwords in URLs are masked.
- Logins are purple, failed logins magenta. Search for `Login` to see only those.
- Adding a title and changing the wanted list say who did it: `— by guest (192.168.1.20)`, `— by 'marcel' via reverse proxy (…)`, `— by admin (…)`.
- The VOD job line says when it was started by hand, how many wanted titles were checked, and which movies were repaired (`Repaired: …`) or are gone at the provider.
- More detail: `M3USORT_LOG_LEVEL=debug` in `.env`, then recreate the container.
