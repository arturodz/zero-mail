#!/bin/sh
# UI key-flow test against the built frontend with a fake backend. Headless: nothing appears on screen.
# First time: npx playwright-core install webkit
set -eu
cd "$(dirname "$0")/.."
npm run build >/dev/null
npx vite preview --port 4179 --strictPort >/dev/null 2>&1 & PID=$!
trap 'kill "$PID" 2>/dev/null || true' EXIT
for _ in 1 2 3 4 5 6 7 8 9 10; do nc -z localhost 4179 2>/dev/null && break; sleep 0.5; done
node scripts/ui-smoke.mjs http://localhost:4179
