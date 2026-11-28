# Contributing to PriorityWipe

Thank you for helping. PriorityWipe is a media-sanitization utility for the owner's own drives; every change must keep
the safety model intact (system-disk refusal, typed-serial confirmation, dry-run, no network, no telemetry).

## Developer Certificate of Origin (DCO)

Every commit must be signed off, which certifies the [Developer Certificate of Origin 1.1](https://developercertificate.org/):
you wrote the change or have the right to submit it under the project licence (GPL-3.0-or-later).

Add the sign-off with `git commit -s`, which appends a line like:

    Signed-off-by: Your Name <you@example.com>

Pull requests with unsigned commits are not merged.

## Licence of contributions

The core is licensed under the GNU General Public License, version 3 or later (`LICENSE`). Its author also offers a
paid Pro edition under separate terms, which needs the right to use every part of the core in it. A sign-off alone
does not grant that, so code contributions to the core will need a short contributor licence agreement; it will be
published here before the first outside pull request is merged. Until then, please open an issue first. Bug reports,
test results and documentation fixes are welcome at any time.

## Ground rules

- Keep the free edition complete; no feature caps, nags or bundled software.
- Never add a code path that writes to a disk without going through the engine's plan → confirm → execute flow.
- Prefer small pull requests with a test. Run `cargo fmt`, `cargo clippy --workspace --all-targets` and
  `cargo test --workspace` before pushing.
- Use the vocabulary of NIST SP 800-88 / IEEE 2883 in code comments and docs: sanitize, overwrite, erase, Clear, Purge.

## Reporting a safety problem

If PriorityWipe selected or touched the wrong disk, or a safety check failed, open an issue titled `SAFETY:` with the
report file (`*.json`) attached, the OS version and the disk model. These are handled before anything else.
