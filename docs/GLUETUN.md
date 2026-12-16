# Gluetun card

[← README](../README.md)

**Admin → Settings → Gluetun**: fill in the control server URL (e.g. `http://192.168.0.58:8001`) and the dashboard shows the VPN's IP, city and country; red when Gluetun or the VPN is down.

If your Gluetun asks for a key, allow M3Usort only this route in Gluetun's `/gluetun/auth/config.toml`:

```toml
[[roles]]
name = "m3usort"
routes = ["GET /v1/publicip/ip"]
auth = "apikey"
apikey = "<generate with: docker run --rm qmcgaw/gluetun genkey>"
```
