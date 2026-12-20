# LocalSend compatibility

NIRU Share speaks the [LocalSend protocol v2](https://github.com/localsend/protocol)
(v2.1 on the wire), so phones and computers running the stock LocalSend app
see the NIRUX machine and can send to it, and NIRUX can send to them. No
LocalSend app is needed on the NIRUX side.

It is off until you turn it on (`nirushare localsend on`, NIRU Settings or the
Share view of NIRU Launcher).

## What runs

`nirushare serve` (started by the NIRUWM session) runs the LocalSend service
while `enabled = true`:

- **Discovery:** UDP multicast on 224.0.0.167, port 53317. Announcements of
  other devices are answered with an HTTPS `register` request pinned to the
  announced certificate fingerprint; if that fails, with a multicast answer.
  The service announces itself when it starts and when asked
  (`nirushare localsend announce`, `devices --scan`). The HTTP `register`
  route answers devices that find it by scanning.
- **Receiving:** HTTPS on TCP 53317 with a self-signed certificate (ECDSA
  P-256, made once, kept in `~/.config/nirushare/localsend-*.der`, 0600). The
  fingerprint is the uppercase hex SHA-256 of the certificate (DER), as in
  LocalSend. Routes: `info`, `register`, `prepare-upload`, `upload`, `cancel`.
  One session at a time (409 otherwise), as in LocalSend.
- **Sending:** `nirushare localsend send` discovers, then `prepare-upload`,
  `upload` per file and `cancel` on failure, pinned to the receiver's
  certificate and presenting this device's certificate.

The service steps aside while the LocalSend app itself runs on the same
machine (it needs the same port) and comes back when it closes. Only the local
network, link-local addresses and Tailscale (100.64.0.0/10) may connect;
anything else is closed at once.

## Trust

| `accept` | Known devices | Other devices |
|---|---|---|
| `known` (default) | accepted at once | asked in a notification |
| `ask` | asked | asked |
| `known-only` | accepted at once | declined, nobody is asked |

The question is a notification with **Accept**, **Always accept from NAME** and
**Decline**; no answer within 2 minutes, or no notification service, declines.

A device becomes known through **Always accept** (or
`nirushare localsend known add FINGERPRINT NAME`). Known devices are identified
by the certificate they present in the TLS handshake (LocalSend 1.15 and newer
do this), and the handshake proves they hold its key, so a known device cannot
be impersonated by another device that only claims its name or fingerprint.
A sender without a client certificate is never treated as known.

**PIN:** with `pin = "..."` every sender must enter the PIN first (LocalSend
asks for it). Three wrong PINs block that address for 10 minutes.

Other limits: at most 60 requests per address in 10 seconds (uploads of an
accepted session excepted), 16 connections at a time, 10 000 files per
transfer, `max_size_mb` when set, and 512 MB of free disk space always kept.

## Received files

Files go to `folder` (default: the XDG Downloads folder, like the LocalSend
app). File names are made safe: folders in the name stay below the receive
folder, `.`/`..` parts are dropped, leading dots are removed (no hidden
files), and an existing file is never overwritten (`name (1).ext`). Data is
written to a hidden part file, checked against the announced size and SHA-256
(422 on a mismatch) and renamed when complete.

Each transfer becomes one item in the NIRU Share inbox (`nirushare inbox`,
NIRU Launcher **Share** view) with a notification: an image, a file, or
"N files" (Open opens the folder). A text message becomes a text item
(Copy).

## Settings

`~/.config/nirushare/localsend.toml` (NIRU Settings edits it too):

```toml
enabled = true
alias = ""            # the name others see; empty: the host name
accept = "known"      # known | ask | known-only
pin = ""              # empty: no PIN
folder = ""           # empty: Downloads
max_size_mb = 0       # 0: only free disk space limits
https = true          # false: plain HTTP for devices with encryption off
```

`nirushare localsend set KEY VALUE` changes one line and tells the service.
The service also notices edits within 15 seconds.

## Firewall

With a firewall on, TCP and UDP 53317 must be open from the local network.
NIRUX opens them (LAN and link-local only) when LocalSend is on in NIRU Share;
NIRUSEC has the same rule as its LocalSend preset.

## Interoperability tests (2026-12-20)

Run on othala in two private network namespaces joined by a veth pair
(10.77.0.1 and 10.77.0.2, no other route), against the official
implementations at tag v1.18.2:

- **LocalSend 1.18.2 app** (the Linux release tarball, SHA-256
  287690a9...6d16 as pinned by NIRUX) on a private Xvfb, driven with xdotool:
  it listed NIRU Share under Nearby devices; it sent a text message (through
  the PIN prompt, PIN required by NIRU Share) and a clipboard image that NIRU
  Share stored; "Always accept" stored the app's certificate fingerprint; NIRU
  Share sent a 3 MB file that the app accepted and stored with the same
  SHA-256.
- **LocalSend CLI 1.18.2** (built from the same tag): it discovered NIRU Share
  and sent a 5 MB file (same SHA-256); NIRU Share sent a file and a folder
  (it accepted) and a text message; with `known-only` a remembered CLI was
  accepted and a forgotten one declined; the CLI reports "PIN required" for a
  PIN-protected NIRU Share.
- The ask notification was checked with NIRUNOTIFY on a private Xvfb:
  Accept, Always accept from NAME and Decline; Always accept stored the
  sender and the file arrived.

`tests/localsend.rs` repeats the protocol between two NIRU Share instances on
127.0.0.1 in CI (files, folders, text, ask/decline/remember, known-only, PIN,
lockout, off), plus bad requests (tokens, checksum, path names, second
session, cancel).

## Environment overrides

`NIRUSHARE_LOCALSEND_IFACE=IPV4` limits multicast to the interface with that
address, and `NIRUSHARE_LOCALSEND_BIND=IPV4` binds the TCP service to that
address only (both for unusual networks and tests).
