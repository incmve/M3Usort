# Notifications

Admin → Notifications. Fill in Telegram, Home Assistant or both; an empty
channel is not used. "Save & send test" checks the channels.

## Telegram

1. In Telegram, talk to **@BotFather**, send `/newbot` and follow the steps.
   Copy the token it gives you.
2. Paste the token in M3Usort and press **Save**.
3. Send your new bot any message in Telegram (e.g. "hi").
4. Press **Find my chat**, then **Save & send test**.

For a group: add the bot to the group, write a message there, then Find my chat.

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
        image: "{{ trigger.json.poster }}"
mode: queued
```

The webhook URL for M3Usort is then
`http://<home-assistant>:8123/api/webhook/m3usort-change-this-id`.
`local_only: true` (the default) means only devices in your own network can
call it, which includes M3Usort.
