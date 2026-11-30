# Contributing

Bug reports, client compatibility reports and pull requests are welcome, in English.
For larger changes, open an issue first. By participating you agree to the
[code of conduct](CODE_OF_CONDUCT.md).

## Never post private data

Remove real names, addresses, host names, subjects, message IDs and tokens from logs and
examples. Do not attach databases or `.eml` files. Use `example.com` / `example.invalid`.

## Checks

```sh
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
cargo deny check
cargo build --release --locked && python3 tests/mock/run.py target/release/ewsbridge
```

The mock suite runs the real binary against a fake Exchange server, including sending. It
needs no account and sends no mail.

New behavior needs a test. A bug fix needs a test that fails without it. Read
"Rules the code must keep" in [docs/design.md](docs/design.md) before changing writes.

## Live tests

`tests/live/run.py` runs against a real mailbox, including simulated network failures. It
creates two folders, `ewsbridge-test` and `ewsbridge-test-2`, refuses to run if they contain
anything but its own messages, and **deletes the messages inside them**. It never runs in
CI. Set `EWSBRIDGE_URL` and `EWSBRIDGE_USER`, then:

```sh
cargo build --release
python3 tests/live/run.py target/release/ewsbridge
```

## Releases

Update `CHANGELOG.md` and the version, merge, then push a `vX.Y.Z` tag. The release
workflow builds, attests provenance and publishes the archive.

## Fuzzing

```sh
cargo install cargo-fuzz
RUSTC_BOOTSTRAP=1 cargo fuzz run -s none mime -- -max_total_time=60
```

Targets: `imap`, `mime`, `outgoing`, `calendar`.
