#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"

host=$(rustc -vV | awk '/^host: / {print $2}')
cargo build --release --locked --bin numruster
version=$(target/release/numruster --version | awk '{print $2}')
name="NUMRuster-$version-$host"
mkdir -p dist
stage=$(mktemp -d "$PWD/dist/.build.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT
install -m 755 target/release/numruster "$stage/numruster"
install -m 644 LICENSE README.md config.example.yml numruster.service "$stage/"
install -D -m 755 scripts/smoke.py "$stage/scripts/smoke.py"
python3 scripts/notices.py "$host" > "$stage/THIRD-PARTY-NOTICES.txt"
(
    cd "$stage"
    sha256sum numruster > SHA256SUMS
    zip -q "$name.zip" numruster LICENSE config.example.yml README.md numruster.service scripts/smoke.py THIRD-PARTY-NOTICES.txt SHA256SUMS
)
mv "$stage/$name.zip" dist/
(
    cd dist
    sha256sum "$name.zip" > "$name.zip.sha256"
    sha256sum --check "$name.zip.sha256"
)
printf 'dist/%s.zip\n' "$name"
