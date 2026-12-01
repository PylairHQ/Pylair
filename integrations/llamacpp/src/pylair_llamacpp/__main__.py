"""`python -m pylair_llamacpp` helpers for app setup.

presets   print the [tool.pylair.binaries.*] block to paste into the
          app's pyproject.toml
licenses  write the license files those declarations reference into
          ./licenses/ (llama.cpp MIT text + the libgomp copyright the
          linux units need)
"""

import argparse
import sys
from importlib import resources
from pathlib import Path


def _presets_text() -> str:
    return resources.files("pylair_llamacpp").joinpath("presets.toml").read_text()


def _write_licenses(dest: Path) -> list[Path]:
    lic_dir = resources.files("pylair_llamacpp").joinpath("licenses")
    written = []
    for entry in lic_dir.iterdir():
        out = dest / entry.name
        out.write_bytes(entry.read_bytes())
        written.append(out)
    return written


def main() -> None:
    parser = argparse.ArgumentParser(prog="python -m pylair_llamacpp")
    sub = parser.add_subparsers(dest="cmd", required=True)
    sub.add_parser("presets", help="print the pyproject binaries block")
    p_lic = sub.add_parser("licenses", help="write bundled license files")
    p_lic.add_argument(
        "--dest", default="licenses", help="output dir (default ./licenses)"
    )
    args = parser.parse_args()
    if args.cmd == "presets":
        sys.stdout.write(_presets_text())
        if not _presets_text().endswith("\n"):
            sys.stdout.write("\n")
    elif args.cmd == "licenses":
        dest = Path(args.dest)
        dest.mkdir(parents=True, exist_ok=True)
        for p in _write_licenses(dest):
            print(f"wrote {p}")


if __name__ == "__main__":
    main()
