# ewsbridge

[![CI](https://github.com/umitaltintas/ewsbridge/actions/workflows/ci.yml/badge.svg)](https://github.com/umitaltintas/ewsbridge/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue)](#license)

A small local IMAP server in front of an **on-premises Microsoft Exchange** mailbox.
It speaks Exchange Web Services (EWS) with NTLM on one side and IMAP on the other, so
ordinary mail clients can read, search, organize and optionally send mail when the server
does not offer IMAP and SMTP.

> **Status: experimental.** Tested by one person, against one Exchange server, with one
> mail client (Mailspring), on Linux x86-64. Back up what you cannot afford to lose, and
> start read-only.

## Why

- **Headers without bodies.** Envelopes are fetched in batches of 100 without
  downloading messages or attachments.
- **Incremental and persistent.** UIDs, flags and envelopes live in SQLite;
  `SyncFolderItems` transfers only changes.
- **Read-only by default.** Writes work only in folders you allowlist. Moves need both
  ends allowed.
- **Cautious writes.** Deletes are recoverable, there is no code to delete permanently,
  and a lost response is checked against the server before success or failure is reported.
- **Cautious sending.** Off by default. Never resends on its own, and refuses messages
  that Exchange would deliver to anyone other than the envelope recipients.
- **Your Exchange password stays in the keyring.** Mail clients get a separate local
  password, and one rejected login (401) stops all client requests so a typo does not
  lock your account. A password that worked before is tried at most twice more.

## What it does not do

- [Calendars](docs/calendar.md) are read-only. No contacts or address book.
- No Exchange Online. It supports NTLM only, and
  [Microsoft is retiring EWS there](https://learn.microsoft.com/en-us/exchange/clients-and-mobile-in-exchange-online/deprecation-of-ews-exchange-online).
  EWS in Exchange Server is not affected.
- No shared mailboxes or POP3.
- `BODYSTRUCTURE` is computed from the full message, so clients that request it for whole
  folders download those messages.

## Compared with DavMail

| | [DavMail](https://davmail.sourceforge.net/) | ewsbridge |
|---|---|---|
| IMAP and SMTP | Yes | Yes |
| Calendar | Yes | Read-only |
| Contacts, address book, POP3 | Yes | No |
| Exchange Online, OAuth, Kerberos | Yes | No |
| Windows | Yes | No |
| macOS | Yes | Experimental |
| Maturity | Many years, many users | New, one tester |
| Listing messages without downloading them | No (observed in 7.1.0) | Yes |
| Read-only by default, per-folder write allowlist | Not documented | Yes |
| Mail clients never see the Exchange password | No | Yes |
| Language, license | Java, GPL-2.0 | Rust, MIT or Apache-2.0 |

DavMail is mature and covers far more. Evolution with `evolution-ews` and Thunderbird can
talk to Exchange directly. Try those first. Details, sources and measurements:
[docs/comparison.md](docs/comparison.md).

## Before you use it

Make sure you are allowed to. Your organization may restrict third-party clients or
keeping mail on this machine: ewsbridge stores envelopes, headers and recently opened
messages **unencrypted** in `~/.local/share/ewsbridge` (mode 0700).

## Install

Requires Rust 1.89+, a C compiler, OpenSSL headers and `secret-tool`
(Fedora: `openssl-devel libsecret`; Debian/Ubuntu: `libssl-dev libsecret-tools pkg-config`).

```sh
git clone https://github.com/umitaltintas/ewsbridge
cd ewsbridge
cargo build --release --locked
install -Dm755 target/release/ewsbridge ~/.local/bin/ewsbridge
```

Build from a checkout: `cargo install --git` ignores `.cargo/config.toml` and produces a
binary without NTLM.

## Set up

```sh
ewsbridge set-password   # Exchange password, prompted, stored in the keyring
ewsbridge init           # creates the local IMAP password
install -Dm600 contrib/config.toml ~/.config/ewsbridge/config.toml
$EDITOR ~/.config/ewsbridge/config.toml
ewsbridge doctor         # explains problems, at most one login attempt
install -Dm644 contrib/ewsbridge.service ~/.config/systemd/user/ewsbridge.service
systemctl --user daemon-reload
systemctl --user enable --now ewsbridge
```

In the mail client: IMAP server `127.0.0.1`, port `2143`, no encryption (loopback only),
any user name, and the password from `ewsbridge show-token`. To send as well, set
`smtp = "127.0.0.1:2025"` and use that as the SMTP server with the same password.
Turn off open and link tracking in the client.

See [docs/configuration.md](docs/configuration.md) for settings, allowing writes, and
troubleshooting, and [docs/design.md](docs/design.md) for how it works and its known risks.

## Contributing

Plans are in [ROADMAP.md](ROADMAP.md). See [CONTRIBUTING.md](CONTRIBUTING.md). Please report vulnerabilities privately, as
described in [SECURITY.md](SECURITY.md).

## License

[MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option. Unless you state
otherwise, contributions you submit are dual licensed as above, without additional terms.

Not affiliated with or endorsed by Microsoft. Microsoft and Exchange are trademarks of
the Microsoft group of companies.
