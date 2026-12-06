import unittest

from verify_incremental import LANGUAGE_DOCS, ROOT


class LanguageDocs(unittest.TestCase):
    def test_complete_examples_match_the_compiled_session_example(self):
        source = (ROOT / "examples/session-service.wings").read_text(encoding="utf-8")
        for filename in LANGUAGE_DOCS:
            with self.subTest(filename=filename):
                document = (ROOT / filename).read_text(encoding="utf-8")
                _, example = document.split("```wings\n", maxsplit=1)
                self.assertEqual(example.split("\n```", maxsplit=1)[0], source.rstrip("\n"))
