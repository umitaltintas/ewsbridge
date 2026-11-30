# Design

```
mail client --IMAP, loopback--> ewsbridge --EWS over TLS, NTLM--> Exchange
                                    |
                                    +-- SQLite (UIDs, flags, envelopes) + body cache
```

| File | Role |
|---|---|
| `src/imap.rs` | IMAP sessions, one thread each |
| `src/ews.rs` | EWS client and write grants |
| `src/store.rs` | SQLite store, folder sync, UID assignment |
| `src/smtp.rs` | SMTP submission, outbox, outcome checks |
| `src/mime.rs` | MIME structure, parts, outgoing recipients |
| `src/search.rs` | SEARCH parser |
| `src/proto.rs` | IMAP text formats |
| `src/config.rs`, `src/doctor.rs` | Settings and setup checks |
| `src/dav.rs`, `src/ics.rs` | Read-only CalDAV server, iCalendar output |
| `src/log.rs` | Log lines |
| `src/cache.rs` | Size-bounded body cache |

## Rules the code must keep

1. **Writes need a `Grant`**, created only by checking the allowlist. `move_from` grants
   moving out of a folder and nothing else.
2. **One send path, no hard delete.** Sending needs a `SendGrant`. A test checks `ews.rs`.
3. **Never resend a write.** libcurl silently retries requests on dropped connections,
   which duplicated messages. Write bodies therefore cannot be rewound.
4. **Report what happened, not what the request returned.** After a write the folder is
   synced and the desired state checked. Unreachable server: close the connection, because
   clients treat `NO` as permanent.
5. **UIDs never change.** Assignment is serialized, transactions start with
   `BEGIN IMMEDIATE`, and moved messages get ascending UIDs.
6. **One 401 stops everything.** If the password has worked since startup, one login request
   is sent after 15 minutes and a last one an hour later, because servers can answer 401
   during an outage. No client request is sent until one succeeds. After that, or with a
   password that never worked, the user has to intervene. A 401 before the server's NTLM
   challenge does not count: no password was sent, so it is treated as a network failure.
7. **Recipients must match.** Exchange delivers to the header recipients, SMTP to the envelope.
   A message goes out only if both are the same set; envelope-only recipients become Bcc.
   `merge_copies` is the one exception, and sends to exactly the To and Cc addresses.
8. **No message content or credentials in logs.**

## Known limits

- After a lost response, `COPY` and `APPEND` are verified by Message-ID, and an interrupted
  attempt is recognized when the client retries within an hour. Messages without a
  Message-ID, partly completed copies, and `APPEND` with changed content are not covered.
- A send whose response is lost, and which left no sent copy, is reported as unknown. Sending
  it again may duplicate it. The outbox remembers messages for a day.
- `BODYSTRUCTURE` downloads the message once; the result is stored, except for drafts.
- IMAP keywords are Exchange categories. Categories that are not IMAP atoms are invisible but
  preserved, and `Junk`, `NonJunk` and `$` keywords are ignored. Adding or removing one
  rewrites the category list, so a change made elsewhere in the same second can be lost.
  `$Forwarded` is read-only.
- Folders can be renamed, moved, or deleted to the trash if both names are allowlisted and
  there are no subfolders.
- `BODY` and `TEXT` searches match what the Exchange server's own search matches.
- `Resent-*` messages and non-ASCII addresses are refused.
- NTLM rests on MD4, DES-era primitives and HMAC-MD5. It is required for interoperability
  and is only sent over verified TLS.
- Any local process that knows the local password can read the mailbox, and can write to
  allowlisted folders. There is no defense against malware running as the same user.
- A response is held in memory while downloading, so peak memory follows the largest message.
- `\Deleted` is local until `EXPUNGE`, and unread/flag changes made elsewhere are noticed
  on `NOOP` or in `IDLE`: within seconds through streaming notifications, or every 30 seconds
  if the server does not offer them.
