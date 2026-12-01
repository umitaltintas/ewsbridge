# Changelog

Format: [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).
Versions follow [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added

- IMAP access to on-premises Exchange over EWS with NTLM: folders, envelopes, bodies, IDLE.
- Flags, move, copy, append, expunge and folder creation in allowlisted folders.
- Verification of write outcomes after network failures.
- Keyring storage, a separate local password, and login lockout protection.
- Size-bounded body cache.
- Optional SMTP submission with recipient checks and duplicate protection.
- `BODYSTRUCTURE`, MIME part fetches, and IMAP `SEARCH` including server-side body search.
- Non-ASCII folder creation.
- Read-only calendars over CalDAV.
- `BODYSTRUCTURE` is stored, so it survives body cache eviction.
- Optional `move_from` for folders that only allow moving messages out.
- Optional `merge_copies` for messages with open or link tracking.
- Experimental macOS support: login keychain, notifications and a launch agent.
- Cautious recovery after a rejected login, with desktop notifications.
- Structured log lines without addresses or Message-IDs.
- Streaming notifications in `IDLE`.
- Categories as keywords, `\Draft` and `$Forwarded`.
- Folder rename, move, and delete to trash.
- Configuration file, and `ewsbridge doctor`.
- Recovery when Exchange invalidates the sync state, keeping UIDs.
- Outcome checks for `COPY`, and recognition of interrupted `COPY` and `APPEND` on retry.
