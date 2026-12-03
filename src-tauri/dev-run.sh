#!/bin/sh
# Cargo runner (see .cargo/config.toml): sign the app binary with your development certificate, then run it.
# Test binaries and machines without a certificate run untouched.
if [ "$(basename "$1")" = "zero" ]; then
  ID=$(security find-identity -v -p codesigning | awk -F'"' '/Apple Development|Developer ID Application/ {print $2; exit}')
  [ -n "$ID" ] && codesign --force --sign "$ID" --identifier com.arturodiaz.zero "$1" 2>/dev/null
fi
exec "$@"
