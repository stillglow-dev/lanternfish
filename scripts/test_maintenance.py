"""Fast maintenance checks, runnable under python3 -I without dependencies."""

import runpy
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent


class Maintenance(unittest.TestCase):
    def test_rust_counts(self):
        scan = runpy.run_path(str(SCRIPTS / "code-health.py"))["scan"]
        source = """fn first() {
    // TODO a.unwrap()
    unsafe { example().expect("reason"); }
}
#[cfg(test)]
mod tests {
    fn example() { value.unwrap(); }
}
#[allow(clippy::too_many_arguments)]
fn last() { value.unwrap(); }
"""
        counts, functions = scan("crates/demo/src/lib.rs", source)
        self.assertEqual(counts["source"], 6)
        self.assertEqual(counts["test"], 4)
        for name in ("unsafe", "unwrap", "expect", "clippy", "TODO"):
            self.assertEqual(counts[name], 1)
        self.assertEqual([f[0] for f in functions], [4, 1])
        for path in ("crates/demo/tests/a.rs", "crates/demo/src/foo/tests.rs",
                     "crates/demo/src/foo_tests.rs"):
            with self.subTest(path=path):
                counts, functions = scan(path, source)
                self.assertEqual(counts["source"], 0)
                self.assertEqual(counts["test"], 10)
                self.assertFalse(functions)

    def test_nextest(self):
        duration = runpy.run_path(str(SCRIPTS / "code-health.py"))["duration"]
        self.assertEqual(duration("   Summary [ 123.400s] 3 tests run: 3 passed"), 123.4)
        self.assertIsNone(duration("test interrupted"))


if __name__ == "__main__":
    unittest.main()
