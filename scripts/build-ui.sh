#!/bin/sh
# Builds the Next.js UI and copies the static export to src/ui/next, where the server serves it.
set -e
UI="${GEMINICODE_UI_SRC:-$(cd "$(dirname "$0")/../ui" && pwd)}"
(cd "$UI" && { [ -d node_modules ] || npm ci; } && npm run build)
rm -rf "$(dirname "$0")/../src/ui/next"
cp -R "$UI/out" "$(dirname "$0")/../src/ui/next"
echo "UI copied to src/ui/next"
