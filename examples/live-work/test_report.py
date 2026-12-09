"""Real acceptance checks; the checked-in repair exercise intentionally fails."""
from html.parser import HTMLParser
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

import report

ROOT = Path(__file__).resolve().parent
ROWS = [
    ["name", "note", "value"],
    ["Han, Gilbert", "line one\nline two", "7"],
    ["微胶质细胞", '<script>alert("x")</script> & data', "3"],
]


class Cells(HTMLParser):
    def __init__(self):
        super().__init__()
        self.cells = []
        self.current = None
        self.scripts = 0

    def handle_starttag(self, tag, attrs):
        if tag in ("td", "th"):
            self.current = []
        if tag == "script":
            self.scripts += 1

    def handle_data(self, data):
        if self.current is not None:
            self.current.append(data)

    def handle_endtag(self, tag):
        if tag in ("td", "th") and self.current is not None:
            self.cells.append("".join(self.current))
            self.current = None


class CsvReportTests(unittest.TestCase):
    def test_csv_quoting_and_multiline_cells(self):
        self.assertEqual(report.load_rows(ROOT / "input.csv"), ROWS)

    def test_html_escape_and_unicode(self):
        page = report.render_html(ROWS)
        parsed = Cells()
        parsed.feed(page)
        self.assertEqual(parsed.cells, [cell for row in ROWS for cell in row])
        self.assertEqual(parsed.scripts, 0)
        self.assertIn("&lt;script&gt;", page)

    def test_empty_input_is_rejected(self):
        with self.assertRaisesRegex(ValueError, "empty"):
            report.render_html([])

    def test_command_line_report(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "report.html"
            subprocess.run(
                [sys.executable, str(ROOT / "report.py"), str(ROOT / "input.csv"), str(output)],
                check=True, capture_output=True, text=True,
            )
            parsed = Cells()
            parsed.feed(output.read_text(encoding="utf-8"))
            self.assertEqual(parsed.cells, [cell for row in ROWS for cell in row])


if __name__ == "__main__":
    unittest.main()
