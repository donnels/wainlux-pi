import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from DOCS_html_check import HandbookParser


class RenderedDocsTests(unittest.TestCase):
    def test_resolves_forward_and_encoded_fragments(self):
        parser = HandbookParser()
        parser.feed('<a href="#build%20test">Build</a><h2 id="build test">Build</h2>'
                    '<img src="data:image/png;base64,AAAA"><a href="https://example.com">External</a>')
        self.assertEqual(parser.problems(), [])

    def test_rejects_missing_fragment_and_duplicate_ids(self):
        parser = HandbookParser()
        parser.feed('<a href="#build-and-test-the-rust-service">Build</a>'
                    '<h2 id="repeat">First</h2><h2 id="repeat">Second</h2>')
        self.assertEqual(parser.problems(), [
            "Missing fragment: #build-and-test-the-rust-service",
            "Duplicate ID: repeat",
        ])

    def test_rejects_local_links_and_unembedded_images(self):
        parser = HandbookParser()
        parser.feed('<a href="guide.adoc">Guide</a><img src="images/rig.png">')
        self.assertEqual(parser.problems(), [
            "Non-self-contained a href: guide.adoc",
            "Non-self-contained img src: images/rig.png",
            "Image is not embedded as a data URI",
        ])

    def test_checks_fragments_in_sibling_pages(self):
        parser = HandbookParser({"UserManual.html": {"first-card"}})
        parser.feed('<a href="UserManual.html">Manual</a><a href="UserManual.html#first-card">Card</a>'
                    '<a href="UserManual.html#gone">Gone</a><a href="Other.html">Other</a>')
        self.assertEqual(parser.problems(), [
            "Non-self-contained a href: Other.html",
            "Missing fragment: UserManual.html#gone",
        ])
