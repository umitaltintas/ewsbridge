# Configuration

All settings are environment variables.

| Variable | Default | Meaning |
|---|---|---|
| `EWSBRIDGE_URL` | required | EWS endpoint, usually `https://host/EWS/Exchange.asmx`. https only. |
| `EWSBRIDGE_USER` | required | Login, usually `DOMAIN\user`. |
| `EWSBRIDGE_LISTEN` | `127.0.0.1:2143` | Must be a loopback address. |
| `EWSBRIDGE_WRITE` | none | Comma-separated writable folders; `*` allows all. |
| `EWSBRIDGE_SMTP` | off | Loopback address for the SMTP server, e.g. `127.0.0.1:2025`. Enables sending. |
| `EWSBRIDGE_DATA` | `~/.local/share/ewsbridge` | Database and cache. One process per directory. |
| `EWSBRIDGE_CACHE_MB` | `200` | Body cache limit, least recently used first out. |

## Allowing writes

Names are exact, case-sensitive paths as printed by `ewsbridge sync`, with `/` between
levels; the inbox is always `INBOX`. Subfolders are not included. A folder whose name
contains a comma can only be allowed with `*`.

1. Create a test folder in another client and allow only that.
2. Add the trash folder, so that deleting (a move to trash) works. Note that "empty
   trash" in your client then affects real messages.
3. Add `INBOX`.

Keep the sent folder read-only if your client replaces the server's sent copy.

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

## Data on disk

Delete the data directory to start over; clients will then resync everything. The Exchange
password and the local IMAP password are in the keyring under the service `ewsbridge`.

## Troubleshooting

- **login is blocked**: Exchange rejected the password once. Run `ewsbridge set-password`,
  delete `login-blocked` in the data directory, and restart.
- **password changed**: run `ewsbridge set-password` and restart; it is read at startup.
- **`is not supported`**: the client needs a missing feature. Please open an issue with that
  log line. Logs contain command names, FETCH attributes and errors, no message content.
- **no NTLM in this libcurl**: build from a checkout (see the README). Only x86-64 and
  aarch64 glibc targets are configured.
