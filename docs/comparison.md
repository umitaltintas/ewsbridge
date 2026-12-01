# Comparison with DavMail

[DavMail](https://davmail.sourceforge.net/) is the established gateway for Exchange. It is
mature, widely used and does far more. **Use DavMail unless you specifically want what
ewsbridge does differently.**

Compared: DavMail 7.1.0 and ewsbridge 0.1, November 2026. DavMail entries come from its
[site](https://davmail.sourceforge.net/), [settings](https://davmail.sourceforge.net/serversetup.html)
and [FAQ](https://davmail.sourceforge.net/faq.html), except those marked †, which we observed.
"—" means we found no documentation and did not test it. Corrections are welcome.

## Scope

| | DavMail | ewsbridge |
|---|---|---|
| IMAP, SMTP | Yes | Yes (SMTP off by default) |
| POP3 | Yes | No |
| Calendar (CalDAV) | Read and write, free/busy | [Read-only](calendar.md) |
| Contacts (CardDAV) | Yes | No |
| Global address book (LDAP) | Yes | No |
| On-premises Exchange (EWS) | Yes | Yes |
| Exchange Online / Microsoft 365 | Yes | No |
| Microsoft Graph | Experimental | No |
| Shared mailboxes, public folders | Yes | No |
| Several users in one process | Yes | No |
| Platforms | Windows, Linux, macOS, others with Java | Linux (glibc, x86-64; aarch64 built in CI), macOS on Apple silicon (experimental) |
| License | GPL-2.0 | MIT or Apache-2.0 |
| Maturity | Many years, many users | New, one tester |

## Login and network

| | DavMail | ewsbridge |
|---|---|---|
| NTLM | Yes | Yes |
| Kerberos, OAuth, client certificates | Yes | No |
| Proxy settings | Yes | No |
| Listen on the network, TLS for clients | Yes | No, loopback only |
| Exchange password | Not stored by DavMail; every mail client holds it | In the system keyring; clients use a separate local password |
| After a rejected login (401) | Next client attempt reaches Exchange † | All attempts stop; a password that worked before is tried twice more, after 15 minutes and an hour later |

## Mail

| | DavMail | ewsbridge |
|---|---|---|
| Envelope listing (`FETCH ENVELOPE`) | Downloads each full message † | Header fields only, 100 per request |
| `BODYSTRUCTURE` | Yes | Yes, downloads each full message |
| Folder state across restarts | — | SQLite, incremental sync |
| Message body cache | In memory † | On disk, unencrypted, size-bounded |
| Server-side body search | Yes | Yes |
| Folder rename and delete | Yes | Allowlisted, without subfolders; delete moves to trash |
| Read-only by default, per-folder write allowlist | No such setting documented | Yes |
| `\Deleted` messages | Deleted immediately by default (`imapAutoExpunge`) | Deleted on `EXPUNGE`, recoverable |
| Outcome check after a lost response | — | Move, copy, flags, expunge, append, send |
| Envelope and header recipients differ | — | Refused, or sent as Bcc |

## What we measured

One mailbox, one client (Mailspring), first sync of an inbox with about 1,700 messages and
800 MB. This is an observation, not a controlled benchmark.

| | DavMail 7.1.0 | ewsbridge |
|---|---|---|
| Downloaded before the first message appeared | More than 1,150 MB, still none after 15 minutes | 1,024 envelopes in 5.2 s |
| Cause | Stack samples show `appendEnvelope` loading full messages | |
| Process memory | About 470 MB (RSS) | 54 MB peak in a separate 171 MB body download test |

Other clients may request different data and behave differently. DavMail's `folderSizeLimit`
setting reduces this cost.
