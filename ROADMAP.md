# Roadmap

Direction, not a promise: this is a spare-time project and there are no dates. Work is
tracked in [milestones](https://github.com/umitaltintas/ewsbridge/milestones). To propose a
change, open a [feature request](https://github.com/umitaltintas/ewsbridge/issues/new/choose).
To help, comment on an issue before starting; those labeled
[`good first issue`](https://github.com/umitaltintas/ewsbridge/labels/good%20first%20issue)
are a good place to begin.

## Goal

A small, safe mail bridge for on-premises Exchange: correct first, then compatible, then
convenient.

## 0.1: usable by one person (current)

- [x] IMAP reading with cheap envelopes and incremental sync
- [x] Allowlisted writes with verified outcomes
- [x] SMTP submission with recipient checks and duplicate protection
- [x] `BODYSTRUCTURE`, parts, search
- [x] Tests against a fake Exchange server

## 0.2: usable by others

- [ ] Compatibility tested with Thunderbird, Geary, K-9/Thunderbird for Android via a tunnel, and mutt
- [x] A configuration file, and a `doctor` command that explains setup problems
- [x] Structured, privacy-safe logs
- [x] Recover automatically when Exchange invalidates the sync state
- [x] Verify `COPY` after a lost response
- [x] Prebuilt archives with checksums and provenance, from the first release on

## 0.3: broader mail support

- Stored `BODYSTRUCTURE` (done)
- Push notifications (`GetStreamingEvents`) instead of polling in `IDLE` (done)
- Keywords mapped to Exchange categories, `\Draft` and `$Forwarded` (done)
- Folder rename, and delete to trash (done)
- Read-only calendars over CalDAV (done)
- Kerberos and shared mailboxes

## 1.0: dependable

- Several independent users and Exchange versions (2016, 2019, SE) reporting success
- Fuzzing of the IMAP, MIME and calendar parsers (done, weekly)
- Encrypted or disabled on-disk cache as an option
- Stable configuration and database migrations
- OpenSSF Best Practices passing badge

## Not planned

- **Exchange Online.** Microsoft is retiring EWS there; Graph would be a different program.
- **Changing calendars, and contacts.** DavMail and Evolution already do this well.
- **Permanent deletion, or sending by default.**
- **Listening on the network.** Use an SSH tunnel.
- **A graphical interface.**
