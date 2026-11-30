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
- Configuration file, and `ewsbridge doctor`.
- Recovery when Exchange invalidates the sync state, keeping UIDs.
- Outcome checks for `COPY`, and recognition of interrupted `COPY` and `APPEND` on retry.
