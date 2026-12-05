from pathlib import Path
import tempfile
import unittest

import verify_file_sizes as file_sizes


class FileSizeVerificationTests(unittest.TestCase):
    def test_rust_prod_filter_skips_test_and_example_paths(self):
        self.assertTrue(file_sizes.is_rust_prod_file("crates/wings-vm/src/timer.rs"))
        self.assertFalse(file_sizes.is_rust_prod_file("crates/wings-vm/src/tests.rs"))
        self.assertFalse(file_sizes.is_rust_prod_file("crates/wings-vm/src/scheduler/tests.rs"))
        self.assertFalse(file_sizes.is_rust_prod_file("crates/wings-compile/src/lower/lowering_tests.rs"))
        self.assertFalse(file_sizes.is_rust_prod_file("crates/wings-vm/tests/runtime.rs"))
        self.assertFalse(file_sizes.is_rust_prod_file("crates/wings-vm/examples/beam_open_loop.rs"))

    def test_count_rust_prod_lines_excludes_cfg_test_blocks_and_mod_decls(self):
        source = """\
fn a() -> i32 {
    1
}

#[cfg(test)]
mod tests;

fn b() -> i32 {
    2
}

#[cfg(test)]
mod inline_tests {
    #[test]
    fn sample() {
        let s = "not a closing brace }";
        assert_eq!(s.len(), 23);
    }
}
"""
        self.assertEqual(file_sizes.count_rust_prod_lines(source), 9)

    def test_check_files_reports_violations_for_rust_and_site(self):
        with tempfile.TemporaryDirectory(prefix="wings-file-sizes-") as tmp:
            root = Path(tmp)
            rust_file = root / "crates/wings-vm/src/big.rs"
            rust_file.parent.mkdir(parents=True)
            rust_file.write_text("fn f() {}\n" * 10 + "#[cfg(test)]\nmod tests {\n" + "fn t() {}\n" * 50 + "}\n")

            site_file = root / "site/src/components/Big.astro"
            site_file.parent.mkdir(parents=True)
            site_file.write_text("<div>hi</div>\n" * 12)

            self.assertEqual(file_sizes.check_files(root, max_rust_lines=10, max_site_lines=12), [])
            violations = file_sizes.check_files(root, max_rust_lines=8, max_site_lines=10)
            self.assertEqual(
                violations,
                [
                    ("crates/wings-vm/src/big.rs", 10, 8),
                    ("site/src/components/Big.astro", 12, 10),
                ],
            )


if __name__ == "__main__":
    unittest.main()
