# Changelog

## 0.5.0 (2026-12-20)

LocalSend compatibility.

- New: `nirushare localsend` speaks the LocalSend protocol v2, so phones and
  computers with the stock LocalSend app see this machine and send files,
  folders and text to it, and NIRU Share sends to them
  (`nirushare localsend send --to DEVICE FILE...|--text|--clipboard`).
  Multicast discovery on 224.0.0.167:53317, HTTPS with a self-signed
  certificate, register, prepare-upload, upload and cancel; tested against
  the LocalSend 1.18.2 app and CLI (docs/LOCALSEND.md).
- Trust: `accept = known` (default: known devices at once, others asked in a
  notification with Accept, Always accept and Decline), `ask` or `known-only`,
  and an optional PIN with a lockout after three wrong ones. Known devices are
  identified by the certificate they present in the TLS handshake.
- Received transfers become inbox items (image, file, or "N files", and text
  messages) with a notification; files go to Downloads or `folder`, never
  overwrite, never hidden, checked against size and SHA-256.
- Off until turned on: `nirushare localsend on|off|status|devices|announce|known|set`
  and `~/.config/nirushare/localsend.toml` (also in NIRU Settings). The service
  runs inside `nirushare serve`, steps aside while the LocalSend app is open,
  and accepts connections only from the LAN, link-local and Tailscale
  addresses.
- `nirushare serve` keeps running without Tailscale when LocalSend is on and
  binds the Tailscale address once it appears (retried every minute).
- Inbox items gained `files` and `via`; Copy on a file item copies its paths.

## 0.4.1 (2026-12-06)

Stricter sender checks.

- A transfer is accepted only from an untagged Tailscale node of the same
  user as the receiving device, so a shared or tagged node cannot send even
  with a leaked token.
- The sender is identified by the names the tailnet assigns (MagicDNS and
  computed name), no longer by the hostname a device reports about itself.
- The node a trusted host first sends from is remembered (its StableID);
  another node with the same name is refused. `nirushare trust` again after
  reinstalling a device.

## 0.4.0 (2026-11-07)

Discord webhooks.

- New: send clipboard text, links, screenshots, images and files to Discord
  channels through webhooks configured in `~/.config/nirushare/webhooks.toml`.
  No webhook exists by default. Several named webhooks are allowed, each with
  an optional `username`, `avatar_url`, `embeds = false` (no link previews) and
  `max_file_mb`. See README, "Discord webhooks", and
  `docs/webhooks.example.toml`.
- The webhook URL is treated as a credential. It is never printed, logged,
  queued, passed on a command line or shown in an error. webhooks.toml must be
  a private regular file: a readable one is set to 0600 with a warning, a
  symlink or another user's file is refused. Only https://discord.com webhook
  URLs are accepted.
- Nothing is sent without a preview naming the target:
  `nirushare send --to discord:NAME [FILE|-|--clipboard]` shows it and asks, or
  needs `--yes` without a terminal. `nirushare discord preview ... --json`
  stages content for other programs, `discord confirm ID` sends exactly the
  staged content, and `discord cancel ID` discards it.
- Undo: messages are posted with `?wait=true`; the notification's Undo action,
  or `nirushare discord undo ID`, deletes them within 5 minutes.
- Text longer than 4 messages of 2000 characters is attached as a `.txt` file;
  shorter text is split at line breaks. Mentions are never parsed.
- Delivery uses the outbox: HTTP 429 waits for `Retry-After`, 5xx and network
  errors back off, other 4xx fail at once with a clear reason. A text cut off
  half-way continues with the next part and never posts a part twice. The
  service and a CLI never work on the same entry at once.
- `nirushare discord list [--json]` (names only) and
  `nirushare discord check [--online]` (validates the file; `--online` asks
  Discord whether each webhook exists, with a GET; never posts).
- `nirushare status` lists the webhook names.
- `send` also takes a file as a plain argument and `-` for stdin.
- The HTTP client now has TLS (rustls, bundled roots) for Discord; device
  transfers still use plain HTTP inside Tailscale, as before.
- Requires NIRU Launcher 0.4.0 for the Discord rows in the Share view (older
  launchers keep working without them).
