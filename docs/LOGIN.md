# Login and access

[← README](../README.md)

## Who can do what

| | Where | Login | Can |
|---|---|---|---|
| **Guest** | your own networks | none | what you allow (see below) |
| **User** | outside | name + password + code | same as a guest |
| **Admin** | anywhere | admin password (+ code from outside) | everything |

With [reverse-proxy login](#your-reverse-proxy-eg-zoraxy), people from outside are guests too, after your proxy's login.

### What guests can do

**Admin → Users → What guests can do**: Dashboard, Refresh catalog now, Browse (Movies, Series, New, and Discover when it is on), Add titles, Wanted list, Live TV. All on by default, except Refresh catalog now. This applies to guests at home, users and proxy users alike. Anything off is gone from the menu and its pages are blocked. With everything off, guests see "nothing here for guests".

## Your own networks

Set with `M3USORT_GUEST_NETWORKS` in `.env`: comma-separated, a network (CIDR) or a single IP.

| You want | Value |
|---|---|
| The default: private LAN ranges, Tailscale (100.x), loopback | leave it empty |
| Only your LAN and one laptop | `192.168.1.0/24,10.8.0.5` |
| Your LAN and Tailscale | `192.168.1.0/24,100.64.0.0/10` |
| Nobody, always log in | `none` |

Through a Tailscale subnet router you arrive with the router's LAN address, so that counts as LAN. **Admin → Access** shows the result and the address M3Usort sees for you.

> [!WARNING]
> With `none`, nobody is on "your own network", and some things only work there: the setup wizard, and setting up the admin code (**Admin → Users**). With M3Usort accounts the admin then can't log in at all. Set up the admin code first, and only then switch to `none`. With [reverse-proxy login](#your-reverse-proxy-eg-zoraxy) the admin needs no code, so this doesn't apply. Locked out? Remove `none` from `.env` and recreate the container.

## Behind a reverse proxy

Set `M3USORT_TRUSTED_PROXIES` to the proxy's IP, for example `192.168.1.3`. Without it, everything through the proxy counts as outside and M3Usort only sees the proxy's address (so one lockout would lock out everyone). Only list the proxy itself: anyone else could fake the headers.

## Logging in from outside

Two ways, chosen under **Admin → Users → Login from outside**.

### M3Usort accounts (default)

- Create users under **Admin → Users**; they get a temporary password (valid 7 days).
- At their first login they choose a password and set up a 6-digit code (Google Authenticator, Microsoft Authenticator, Aegis, …), plus 10 recovery codes for a lost phone.
- The admin logs in as `admin`, after setting up the admin code once on your own network (**Admin → Users**).

### Your reverse proxy (e.g. zoraxy)

- Everyone your proxy logged in (e.g. with passkeys) is a guest; the admin adds the admin password, no code.
- M3Usort reads the name from the `Remote-User` header (the name can be changed), and only from `M3USORT_TRUSTED_PROXIES`, which must be set.
- Requests without it get "log in via your reverse proxy".
- Switching to this deletes all local users (not the admin). Switching back logs out all admin sessions.

> [!IMPORTANT]
> In zoraxy, the M3Usort site must use **Zoraxy Auth** (zoraxy 3.3.5+). Only then does zoraxy remove a `Remote-User` header a visitor sends along. With no login or basic auth on that site, anyone can make up a name and get in as a guest.

## Lockouts

- 5 wrong passwords or codes lock that IP for 30 minutes.
- 5 wrong codes for one account (from any address) lock its code step for 30 minutes.
- Unlock with `reset-ip` or `reset-mfa`: see [Commands](COMMANDS.md).
- Logins and failed logins are colored in **Admin → Logs**: see [Backups and logs](BACKUPS-AND-LOGS.md).
