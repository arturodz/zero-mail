#!/bin/zsh
# One command per release:  scripts/release.sh 0.2.0
# Tests, builds a universal app, has Apple sign and notarize it, then publishes a GitHub release holding
# Zero.dmg (the download), Zero.app.tar.gz + latest.json (what installed copies update themselves from).
# Needs: Xcode signed in to the Apple developer team, the update key at ~/.tauri/zero.key, `gh` logged in.
set -e
cd "$(dirname $0)/.."
V=$1; [ -n "$V" ] || { echo "usage: scripts/release.sh <version>"; exit 1; }
TEAM=${APPLE_TEAM_ID:-SN576XL2Z5}
REPO=${ZERO_REPO:-arturodz/zero-mail}
# Release notes come from CHANGELOG.md: the lines under "## <version>".
NOTES=$(awk -v v="$V" '$0=="## "v{f=1;next} /^## /{f=0} f' CHANGELOG.md)
[ -n "$NOTES" ] || { echo "add a '## $V' section to CHANGELOG.md first"; exit 1; }
[ -z "$(git status --porcelain)" ] || { echo "commit or stash your changes first"; exit 1; }

# The version lives in Cargo.toml only (tauri.conf.json has none, so Tauri reads it from there).
sed -i '' "1,/^version = /s/^version = .*/version = \"$V\"/" src-tauri/Cargo.toml
npm test
npm run test:ui

# Hardened runtime needs some signature at build time; Apple replaces it with the Developer ID one below.
DEV=$(security find-identity -v -p codesigning | awk -F'"' '/Apple Development|Developer ID Application/ {print $2; exit}')
APPLE_SIGNING_IDENTITY="$DEV" npm run tauri build -- --target universal-apple-darwin
APP=src-tauri/target/universal-apple-darwin/release/bundle/macos/Zero.app

# ponytail: no local Developer ID certificate, so the app rides in a hand-made Xcode archive and Xcode's
# cloud-managed certificate signs it. With a local certificate this whole block is `tauri build` + notarytool.
R=build/release; rm -rf $R; mkdir -p $R/Zero.xcarchive/Products/Applications
ditto $APP $R/Zero.xcarchive/Products/Applications/Zero.app
cat > $R/Zero.xcarchive/Info.plist <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>ApplicationProperties</key><dict>
  <key>ApplicationPath</key><string>Applications/Zero.app</string>
  <key>CFBundleIdentifier</key><string>com.arturodiaz.zero</string>
  <key>CFBundleShortVersionString</key><string>$V</string>
  <key>CFBundleVersion</key><string>$V</string>
  <key>SigningIdentity</key><string>$DEV</string>
  <key>Team</key><string>$TEAM</string>
</dict>
<key>ArchiveVersion</key><integer>2</integer>
<key>CreationDate</key><date>$(date -u +%Y-%m-%dT%H:%M:%SZ)</date>
<key>Name</key><string>Zero</string>
<key>SchemeName</key><string>Zero</string>
</dict></plist>
PLIST
cat > $R/export.plist <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>method</key><string>developer-id</string>
<key>signingStyle</key><string>automatic</string>
<key>teamID</key><string>$TEAM</string>
<key>destination</key><string>upload</string>
</dict></plist>
PLIST
xcodebuild -exportArchive -archivePath $R/Zero.xcarchive -exportOptionsPlist $R/export.plist -exportPath $R/upload -allowProvisioningUpdates -quiet
echo "uploaded for notarization; waiting…"
for i in {1..90}; do
  sleep 20
  xcodebuild -exportNotarizedApp -archivePath $R/Zero.xcarchive -exportPath $R/notarized >/dev/null 2>&1 && break
done
APP=$R/notarized/Zero.app
spctl -a -vv $APP
xcrun stapler validate $APP

# The download. Built with hdiutil alone: no Finder scripting, nothing appears on screen.
mkdir $R/dmg && ditto $APP $R/dmg/Zero.app && ln -s /Applications $R/dmg/Applications
hdiutil create -quiet -volname Zero -srcfolder $R/dmg -format UDZO $R/Zero.dmg

# The update: the same app, packed and signed with the update key that the installed copies trust.
# No extended attributes: macOS tar would add "._" companion files, which the updater refuses to unpack.
COPYFILE_DISABLE=1 tar --no-xattrs --no-mac-metadata -czf $R/Zero.app.tar.gz -C $R/notarized Zero.app
python3 -c "import tarfile,sys; sys.exit(any(n.split('/')[-1].startswith('._') for n in tarfile.open('$R/Zero.app.tar.gz').getnames()))" # macOS tar hides them when listing
npm run -s tauri signer sign -- -f ~/.tauri/zero.key -p "" $R/Zero.app.tar.gz >/dev/null
SIG=$(cat $R/Zero.app.tar.gz.sig)
URL=https://github.com/$REPO/releases/download/v$V/Zero.app.tar.gz
cat > $R/latest.json <<JSON
{
  "version": "$V",
  "notes": "https://github.com/$REPO/releases/tag/v$V",
  "pub_date": "$(date -u +%Y-%m-%dT%H:%M:%SZ)",
  "platforms": {
    "darwin-aarch64": { "signature": "$SIG", "url": "$URL" },
    "darwin-x86_64": { "signature": "$SIG", "url": "$URL" }
  }
}
JSON

git commit -qam "Zero $V" || true
git tag v$V
git push -q origin HEAD v$V
gh release create v$V $R/Zero.dmg $R/Zero.app.tar.gz $R/latest.json --repo $REPO --title "Zero $V" --notes "$NOTES"
echo "released: https://github.com/$REPO/releases/tag/v$V"
