#!/usr/bin/env python3
"""Collect notices for the Rust dependencies used in a native build."""
import json
from pathlib import Path
import subprocess
import sys


def main(host):
    data = subprocess.check_output([
        "cargo", "metadata", "--format-version", "1", "--locked",
        "--offline", "--filter-platform", host,
    ])
    packages = json.loads(data)["packages"]
    for package in sorted(packages, key=lambda p: (p["name"], p["version"])):
        if not package["source"]:
            continue
        root = Path(package["manifest_path"]).parent
        print(f'\n--- {package["name"]} {package["version"]} ({package["license"]}) ---')
        notices = [p for p in root.iterdir()
                   if p.is_file() and p.name.startswith(("LICENSE", "COPYING", "NOTICE"))]
        if package["name"] == "btls-sys":
            notices.append(root / "deps/boringssl/LICENSE")
        for path in sorted(notices):
            print(path.relative_to(root))
            print(path.read_text(encoding="utf-8", errors="replace"))


if __name__ == "__main__":
    main(sys.argv[1])
