# Configuration

Settings are read from `~/.config/ewsbridge/config.toml` (or `$XDG_CONFIG_HOME`, or the file
named by `EWSBRIDGE_CONFIG`). Environment variables override the file. Unknown settings and
secrets in the file are errors.

```toml
url = "https://mail.example.com/EWS/Exchange.asmx"
user = 'DOMAIN\user'
write = ["INBOX", "Deleted Items"]
smtp = "127.0.0.1:2025"
```

| Setting | Variable | Default | Meaning |
|---|---|---|---|
| `url` | `EWSBRIDGE_URL` | required | EWS endpoint. https only. |
| `user` | `EWSBRIDGE_USER` | required | Login, usually `DOMAIN\user`. |
| `listen` | `EWSBRIDGE_LISTEN` | `127.0.0.1:2143` | Must be a loopback address. |
| `smtp` | `EWSBRIDGE_SMTP` | off | Loopback address for the SMTP server. Enables sending. |
| `caldav` | `EWSBRIDGE_CALDAV` | off | Loopback address for the read-only [calendar](calendar.md). |
| `move_from` | `EWSBRIDGE_MOVE_FROM` | none | Folders that messages may be moved out of, but not otherwise changed. Messages from the last hour stay. Meant for the sent folder. |
| `merge_copies` | `EWSBRIDGE_MERGE_COPIES` | `false` | See [tracking](#open-and-link-tracking). |
| `write` | `EWSBRIDGE_WRITE` | none | Writable folders; `*` allows all. The variable is comma-separated. |
| `data` | `EWSBRIDGE_DATA` | `~/.local/share/ewsbridge` | Database and cache. One process per directory. |
| `cache_mb` | `EWSBRIDGE_CACHE_MB` | `200` | Body cache limit, least recently used first out. |

An empty variable turns `smtp`, `caldav` or `write` off even if the file sets it.

## Allowing writes

Names are exact, case-sensitive paths as printed by `ewsbridge sync`, with `/` between
levels; the inbox is always `INBOX`. Subfolders are not included. Use the file
for a folder whose name contains a comma.

1. Create a test folder in another client and allow only that.
2. Add the trash folder, so that deleting (a move to trash) works. Note that "empty
   trash" in your client then affects real messages.
3. Add `INBOX`.

Keep the sent folder read-only if your client replaces the server's sent copy. To move
conversations that contain your own replies, list it in `move_from` instead.

## Sending

The SMTP server takes the same local password (AUTH PLAIN or LOGIN, no TLS, loopback only).
Exchange stores the sent copy. Replies a client may show:

| Code | Meaning |
|---|---|
| 250 | Sent, or this exact message was already sent within a day |
| 451 | Server unreachable before anything was transmitted; safe to retry |
| 550 | Refused locally, e.g. To/Cc list someone the message is not addressed to. Usually open or link tracking, which sends each recipient a separate copy. |
| 554 rejected | Exchange refused it; nothing was sent |
| 554 outcome unknown | The response was lost and no sent copy was found. **Check with the recipient or the sent folder before sending again.** |

## Open and link tracking

With tracking on, Mailspring sends every recipient a separate copy, each listing everyone in
To and Cc. Exchange delivers a message to all listed recipients, so passing the copies on
would deliver it to everyone several times. They are refused, unless `merge_copies = true`:
the first copy then goes to everyone in To and Cc once, and the others are accepted without
being sent.

- The one message carries the tracking links of the first recipient, so opens and clicks by
  anyone are attributed to that person.
- Bcc is refused. If other copies were accepted before it, To and Cc have received the message.
- A second attempt to send the same message within a day is refused.
- Only single-recipient copies whose `X-Mailer` is `Mailspring` are merged.

## Data on disk

Delete the data directory to start over; clients will then resync everything. The Exchange
password and the local IMAP password are in the keyring under the service `ewsbridge`.

## macOS

Build with `OPENSSL_STATIC=1 cargo build --release` (needs Homebrew's `openssl@3` and
`pkgconf`), copy the binary to `~/.local/bin`, and run `set-password`, `init` and `doctor` in
a terminal. Passwords are kept in the login keychain. The items are created by `security`, so
other programs of the same user can read them through it, as with `secret-tool` on Linux.

To start ewsbridge at login, replace `USER` in `contrib/io.github.ewsbridge.plist`, copy it to
`~/Library/LaunchAgents` and run
`launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/io.github.ewsbridge.plist`.

## Troubleshooting

Run `ewsbridge doctor` first. It checks the configuration, keyring, network, TLS, NTLM and
folder names, and makes at most one login attempt.

- **login is blocked**: Exchange rejected the login. If the password worked before, ewsbridge
  tries again after 15 minutes and once more an hour later. To intervene, run
  `ewsbridge set-password` if the password changed, delete `login-blocked` in the data
  directory, and restart. With `notify-send` installed, desktop notifications report this.
- **password changed**: run `ewsbridge set-password` and restart; it is read at startup.
- **`is not supported`**: the client needs a missing feature. Please open an issue with that
  log line. Log lines have the form `level=warn area=imap msg="..."`, and contain command
  names, FETCH attributes and errors. Words with an `@` are redacted.
- **no NTLM in this libcurl**: build from a checkout (see the README). Only x86-64 and
  aarch64 glibc targets are configured.
