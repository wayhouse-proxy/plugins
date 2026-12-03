#!/usr/bin/env python3
import pathlib
import sys
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import check_signing_key as c

KEY = "wayhouse-pk1:ml-dsa-65:AAAA+/=="
SRC = f'''
/// doc: `wayhouse-pk1:ml-dsa-65:...` is not a key
pub const OFFICIAL_PUBKEY: Option<&str> =
    Some("{KEY}");
pub const OFFICIAL_BACKUP_PUBKEY: Option<&str> =
    Some("wayhouse-pk1:ml-dsa-65:BBBB");
'''


class T(unittest.TestCase):
    def test_reads_the_active_key_not_the_backup(self):
        self.assertEqual(c.pinned_key(SRC), KEY)

    def test_match_and_trailing_newline(self):
        c.check(SRC, KEY + "\n")

    def test_backup_key_is_refused(self):
        with self.assertRaises(ValueError):
            c.check(SRC, "wayhouse-pk1:ml-dsa-65:BBBB\n")

    def test_no_pinned_key_is_refused(self):
        with self.assertRaises(ValueError):
            c.check("pub const OFFICIAL_PUBKEY: Option<&str> = None;", KEY)


if __name__ == "__main__":
    unittest.main()
