#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
cargo fmt --all -- --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
if command -v node >/dev/null; then
    for file in web/public/js/*.js; do
        node --check "$file"
    done
    node --input-type=commonjs <<'JS'
const fs = require('fs')
const vm = require('vm')
for (const file of ['web/public/index.html', 'web/public/settings.html']) {
    const html = fs.readFileSync(file, 'utf8')
    for (const match of html.matchAll(/<script>([\s\S]*?)<\/script>/gi)) {
        new vm.Script(match[1], {filename: file})
    }
}
JS
    if node -e "require.resolve('jsdom')" >/dev/null 2>&1; then
        node tests/ui.cjs
    else
        printf 'jsdom not installed, DOM tests skipped.\n'
    fi
fi
