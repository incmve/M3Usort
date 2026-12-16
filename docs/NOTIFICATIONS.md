# Notifications

[← README](../README.md)

Admin → Notifications. Fill in Telegram, Home Assistant or both; an empty
channel is not used. **Save & send test** saves and checks the channels.

## What is sent

Each can be switched off under *What to send*:

| Notification | When |
|---|---|
| Wanted found | As soon as a Wanted title is found and added, with its poster when it has one from TMDB |
| Daily summary | Once a day at the time you pick: what was new in the last 24 hours. Tick the parts you want: movies and series added to your library, new episodes of your shows, wanted found (off by default: each find already gets its own message), and new at your provider (what the New page shows, adult categories hidden). Nothing new in those parts: no message, and the log says "Daily summary: nothing new in the last 24 hours, not sent" |
| Update available | A new release (or, on the `:beta` image, a new beta build), once per version |
| Subscription expires soon | 7 days before your IPTV subscription ends, once per expiry date |
| Something failed | Catalog refresh, playlist download, library run, backup or provider check failed, or logins from outside were locked after 5 wrong attempts. The same problem at most once a day; logins are removed from the text |

If you turn the daily summary on after its time, today's summary is sent within
a minute (when something is new).

## Telegram

1. In Telegram, talk to **@BotFather**, send `/newbot` and follow the steps.
   Copy the token it gives you.
2. Paste the token in M3Usort and press **Save**.
3. Send your new bot any message in Telegram (e.g. "hi").
4. Press **Find my chat**, then **Save & send test**.

For a group: add the bot to the group, write a message there, then Find my chat.

**Bot also used by another program** (Home Assistant, another project)? That
program reads the bot's messages first, so Find my chat finds nothing. Sending
still works: type your chat id in the *Chat id* field instead. Send any
message to **@userinfobot** in Telegram to get your id (a number like
`482913377`; a group id starts with `-`). Or make a separate bot for M3Usort.

To stop using Telegram: tick *Remove the Telegram bot token* and save.

## Home Assistant

M3Usort posts JSON to a webhook:

```json
{"event": "wanted_found", "title": "Oppenheimer", "message": "Wanted found: Oppenheimer (movie)",
 "type": "movie", "poster": "https://image.tmdb.org/t/p/w500/....jpg"}
```

`event` is one of `wanted_found`, `daily_summary`, `update`, `expiry`,
`problem`, `test`. `type` and `poster` are only set for `wanted_found`.

A plain automation (Settings → Automations → Create → Edit in YAML); change
the webhook id and the notify action to yours:

```yaml
alias: M3Usort notification
triggers:
  - trigger: webhook
    webhook_id: m3usort-change-this-id
    allowed_methods: [POST]
    local_only: true
actions:
  - action: notify.mobile_app_your_phone
    data:
      title: "{{ trigger.json.title }}"
      message: "{{ trigger.json.message }}"
      data:
        image: "{{ trigger.json.poster or '' }}"
mode: queued
```

Paste the webhook URL in M3Usort:
`http://<home-assistant>:8123/api/webhook/m3usort-change-this-id`.
`local_only: true` (the default) means only devices in your own network can
call it, which includes M3Usort. Use a hard-to-guess webhook id: anyone who
knows it can trigger the automation from your network.
