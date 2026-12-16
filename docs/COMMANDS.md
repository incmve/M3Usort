# Commands

[← README](../README.md)

Type these on the Docker host. The container has no shell, so `sh`, `bash`, `ls` and the Arcane console don't work in it. `m3usort-rs` is the default container name (`M3USORT_CONTAINER_NAME`).

```bash
docker exec m3usort-rs m3usort version                  # version and commit
docker exec m3usort-rs m3usort reset-admin              # new admin password
docker exec m3usort-rs m3usort locked-ips               # IPs that are locked out
docker exec m3usort-rs m3usort reset-ip 192.168.1.20    # unlock one IP (or --all)
docker exec m3usort-rs m3usort reset-mfa admin          # remove a login code (admin or a user name)
docker exec m3usort-rs m3usort restore /data/backups/<file>   # then: docker restart m3usort-rs
```

Changing the key (`rotate-key`) needs the app stopped: see [Key management](KEY-MANAGEMENT.md).

To look at the files: they are in `M3USORT_DATA_PATH` on the host, or use **Admin → Files**.
