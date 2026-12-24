#!/usr/bin/env python3
"""Collect notices for jQuery and the Rust dependencies used in a build for one target or, without one, all targets."""
import json
from pathlib import Path
import subprocess
import sys


def main(target=None):
    data = subprocess.check_output([
        "cargo", "metadata", "--format-version", "1", "--locked",
        "--offline", *(["--filter-platform", target] if target else []),
    ])
    packages = json.loads(data)["packages"]
    print("--- jQuery (MIT) ---")
    print((Path(__file__).parent.parent / "assets/jquery-license.txt").read_text(encoding="utf-8"))
    for package in sorted(packages, key=lambda p: (p["name"], p["version"])):
        if not package["source"]:
            continue
        root = Path(package["manifest_path"]).parent
        print(f'\n--- {package["name"]} {package["version"]} ({package["license"]}) ---')
        notices = [p for p in root.iterdir()
                   if p.is_file() and p.name.startswith(("LICENSE", "COPYING", "NOTICE"))]
        for path in sorted(notices):
            print(path.relative_to(root))
            print(path.read_text(encoding="utf-8", errors="replace"))


if __name__ == "__main__":
    main(*sys.argv[1:])
