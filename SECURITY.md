# Security policy

Only the latest release is supported.

Please report vulnerabilities **privately** through
[GitHub private vulnerability reporting](https://github.com/umitaltintas/ewsbridge/security/advisories/new),
not in public issues. Leave out real mailbox data and credentials.

This is a spare-time project. Expect a first response within 14 days. Fixes and an
advisory are published together, with credit if you want it, and we ask for up to 90 days
before public disclosure.

In scope: credential exposure, writes outside the allowlist, mail sent to unintended recipients, unauthenticated mailbox
access, data loss or duplication, TLS or login-lockout bypass. Attacks that need code
execution as the same user are out of scope; see [docs/design.md](docs/design.md).
