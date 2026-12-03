#!/usr/bin/env python3
"""Check that the signing public key committed here is the one wayhouse pins.

`check_signing_key.py <registry_keys.rs> [<key file>]` reads `OFFICIAL_PUBKEY` from wayhouse's
`crates/wayhouse-ui/src/registry_keys.rs` and exits non-zero unless it equals the one line in
`.github/signing-key.pub`. The release job runs it before it signs anything, and verifies every
new signature against that same key before it publishes, so a wrong `SIGNING_KEY` secret (the
backup key pasted by mistake, a typo) stops the job instead of publishing a release nobody can
verify. Published releases are immutable, so that is the only place to catch it.
"""
import pathlib
import re
import sys

DEFAULT_KEY = pathlib.Path(__file__).resolve().parents[1] / ".github" / "signing-key.pub"
PINNED = re.compile(
    r'pub const OFFICIAL_PUBKEY:\s*Option<&str>\s*=\s*Some\(\s*"(wayhouse-pk1:ml-dsa-65:[A-Za-z0-9+/=]+)"\s*\)',
    re.S,
)


def pinned_key(source):
    m = PINNED.search(source)
    if not m:
        raise ValueError("no pinned OFFICIAL_PUBKEY found in registry_keys.rs")
    return m.group(1)


def check(source, committed):
    want = pinned_key(source)
    have = committed.strip()
    if have != want:
        raise ValueError(".github/signing-key.pub is not the key wayhouse pins as OFFICIAL_PUBKEY")


if __name__ == "__main__":
    if len(sys.argv) not in (2, 3):
        sys.exit(__doc__)
    key_file = pathlib.Path(sys.argv[2]) if len(sys.argv) == 3 else DEFAULT_KEY
    try:
        check(pathlib.Path(sys.argv[1]).read_text(), key_file.read_text())
    except (ValueError, OSError) as e:
        sys.exit(f"error: {e}")
    print("signing key matches the key wayhouse pins")
