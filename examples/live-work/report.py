"""CSV-to-HTML repair exercise. Fix load_rows, not the acceptance checks."""
import argparse
import csv
import html
from pathlib import Path


def load_rows(path):
    path = Path(path)
    # Intentional exercise bug: a CSV record is not necessarily one physical line.
    return [line.split(",") for line in path.read_text(encoding="utf-8").splitlines()]


def render_html(rows):
    if not rows:
        raise ValueError("CSV input is empty")
    page = ['<!doctype html><html lang="en"><meta charset="utf-8">',
            '<title>CSV acceptance report</title>',
            '<style>body{font:16px system-ui;margin:3em;color:#183044}table{border-collapse:collapse}th,td{padding:.7em 1em;border:1px solid #ccd8df;text-align:left}th{background:#e9f1f5}td{white-space:pre-wrap}</style>',
            '<h1>CSV acceptance report</h1><table>']
    for index, row in enumerate(rows):
        tag = "th" if index == 0 else "td"
        page.append("<tr>" + "".join(f"<{tag}>{html.escape(cell)}</{tag}>" for cell in row) + "</tr>")
    return "\n".join(page + ["</table></html>\n"])


def main():
    parser = argparse.ArgumentParser(description="Export a CSV as escaped static HTML.")
    parser.add_argument("input", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    page = render_html(load_rows(args.input))
    with args.output.open("x", encoding="utf-8") as output:
        output.write(page)


if __name__ == "__main__":
    main()
