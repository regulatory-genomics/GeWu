"""Run real acceptance against frozen inputs; optionally hold an explicit demo gate."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

FILES = ("report.py", "test_report.py", "input.csv")
TESTS = tuple("test_report.CsvReportTests." + name for name in (
    "test_csv_quoting_and_multiline_cells", "test_html_escape_and_unicode",
    "test_empty_input_is_rejected", "test_command_line_report",
))


def update_record(path, record):
    temporary = None
    try:
        with tempfile.NamedTemporaryFile(mode="w", dir=path.parent, encoding="utf-8", delete=False) as handle:
            temporary = Path(handle.name)
            json.dump(record, handle, indent=2)
            handle.write("\n")
        os.replace(temporary, path)
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, default=Path("report.html"))
    parser.add_argument("--wait-for", type=Path, help="Demo only: hold up to 120 s for this release file, then run real checks.")
    args = parser.parse_args()
    output = args.output.resolve()
    record_path = output.with_suffix(".acceptance.json")
    if output.suffix.lower() != ".html" or output.exists() or record_path.exists():
        parser.error("choose a fresh .html output (existing reports and acceptance records are not overwritten)")
    source = Path(__file__).resolve().parent
    inputs = {name: (source / name).read_bytes() for name in FILES}
    digest = hashlib.sha256()
    for name, data in inputs.items():
        digest.update(name.encode() + b"\0" + str(len(data)).encode() + b"\0" + data)
    record = {"schema_version": 1, "status": "captured", "snapshot_sha256": digest.hexdigest(),
              "inputs": {name: hashlib.sha256(data).hexdigest() for name, data in inputs.items()},
              "tests": TESTS}
    with tempfile.TemporaryDirectory(prefix="live-work-snapshot-") as directory:
        frozen = Path(directory)
        for name, data in inputs.items():
            (frozen / name).write_bytes(data)
        with record_path.open("x", encoding="utf-8") as handle:
            json.dump(record, handle, indent=2)
        try:
            print(f"snapshot_sha256={record['snapshot_sha256']}", flush=True)
            if args.wait_for:
                gate = args.wait_for.resolve()
                deadline = time.monotonic() + 120
                print(f"DEMO_GATE_READY pid={os.getpid()} release={gate} (120 s maximum)", flush=True)
                while not gate.exists():
                    if time.monotonic() >= deadline:
                        raise TimeoutError("demo release file was not created within 120 seconds")
                    time.sleep(0.02)
            result = subprocess.run([sys.executable, "-m", "unittest", "-v", *TESTS], cwd=frozen)
            if result.returncode:
                raise RuntimeError(f"acceptance tests exited {result.returncode}")
            generated = frozen / "report.html"
            subprocess.run([sys.executable, str(frozen / "report.py"), str(frozen / "input.csv"), str(generated)], cwd=frozen, check=True)
            page = generated.read_bytes()
            with output.open("xb") as handle:
                handle.write(page)
            record.update(status="passed", output={"path": str(output), "sha256": hashlib.sha256(page).hexdigest()})
        except Exception as error:
            record.update(status="failed", error=str(error))
            update_record(record_path, record)
            raise
    update_record(record_path, record)
    print(f"ACCEPTED snapshot={record['snapshot_sha256']} output={output}", flush=True)


if __name__ == "__main__":
    main()
