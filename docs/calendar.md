# Calendar

ewsbridge can serve your Exchange calendars to local CalDAV clients. It is **read-only**:
the server has no code path that changes an event, answers an invitation or sends anything.

Enable it with `caldav = "127.0.0.1:2080"` and restart.

| Client setting | Value |
|---|---|
| URL | `http://127.0.0.1:2080/` |
| User | anything |
| Password | the local password (`ewsbridge show-token`) |

## Limits

- Each occurrence of a recurring event is a separate event. Times are in UTC, all-day
  events are dates, and your client shows both in local time.
- All-day events use the date nearest to midnight in this computer's time zone.
- Attachments, tasks, free/busy and other people's calendars are not available.
- `sync-collection` is refused; clients fall back to comparing ETags.
- Exchange does not report your own answer in the attendee list, so you may appear as
  not having answered.
- A range may not exceed six years.

## Mailspring

Mailspring has no CalDAV address setting. For IMAP accounts it uses the domain of your email
address, and follows a redirect from `http://<domain>/.well-known/caldav`. If that domain
has no DNS address and no CalDAV server of its own, it can be pointed at ewsbridge. This
needs root once. **Do not do this if the domain has a website you use**, as it would become
unreachable from this computer.

1. Use the same local password for Mailspring's IMAP account (it always is, unless you
   changed it): Mailspring sends it to the CalDAV server.
2. Add `127.0.0.2 your-email-domain.example` to `/etc/hosts`.
3. Copy [the socket](../contrib/ewsbridge-caldav.socket) and
   [its service](../contrib/ewsbridge-caldav@.service) to `/etc/systemd/system`, then run
   `systemctl daemon-reload` and `systemctl enable --now ewsbridge-caldav.socket`. They answer
   127.0.0.2:80 with a fixed redirect to `http://127.0.0.1:2080/`; nothing else passes
   through port 80. Edit the address in the service if you use another one.
4. Restart Mailspring. The calendar appears after its first sync.

The redirect names a loopback address, so calendar requests and the password do not go to
your email domain. Mailspring also looks for contacts there, which fails harmlessly. To undo, disable the socket and remove the `/etc/hosts` line.
