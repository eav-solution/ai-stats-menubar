#!/bin/sh
# Build "AI Stats Menubar.app" (menu bar only, no Dock icon).
#   ./make-app.sh             build; signed with Developer ID if that certificate is in the keychain, else ad-hoc
#   ./make-app.sh --install   build, copy to /Applications, start at login (LaunchAgent)
#   ./make-app.sh --release   build, sign (hardened runtime), notarize, staple, and package dist/*.dmg
# --release needs, once:
#   1. a "Developer ID Application" certificate (Xcode > Settings > Accounts > Manage Certificates > +)
#   2. notary credentials:  xcrun notarytool store-credentials ai-stats-notary --apple-id <you> --team-id <team>
set -e
cd "$(dirname "$0")"

NAME="AI Stats Menubar"
BIN="ai-stats-menubar"
BUNDLE_ID="io.github.eav-solution.ai-stats-menubar"
LABEL="$BUNDLE_ID"
NOTARY_PROFILE="${NOTARY_PROFILE:-ai-stats-notary}"
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
APP="$NAME.app"
IDENTITY=$(security find-identity -v -p codesigning | sed -n 's/.*) \([0-9A-F]\{40\}\) "Developer ID Application.*/\1/p' | head -1)

# Keep local paths (user name, folders) out of the shipped binary.
CARGO_ENCODED_RUSTFLAGS=$(printf -- '--remap-path-prefix=%s=/home\037--remap-path-prefix=%s=/src' "$HOME" "$PWD")
export CARGO_ENCODED_RUSTFLAGS
cargo build --release
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS"
cp "target/release/$BIN" "$APP/Contents/MacOS/"
cat > "$APP/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleName</key><string>$NAME</string>
  <key>CFBundleDisplayName</key><string>$NAME</string>
  <key>CFBundleIdentifier</key><string>$BUNDLE_ID</string>
  <key>CFBundleExecutable</key><string>$BIN</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$VERSION</string>
  <key>CFBundleVersion</key><string>$VERSION</string>
  <key>LSMinimumSystemVersion</key><string>14.0</string>
  <key>LSApplicationCategoryType</key><string>public.app-category.developer-tools</string>
  <key>LSUIElement</key><true/>
  <key>NSHumanReadableCopyright</key><string>Provider logos: LobeHub Icons (MIT)</string>
</dict></plist>
EOF

if [ -n "$IDENTITY" ]; then
  # Hardened runtime + secure timestamp: both required for notarization.
  codesign --force --options runtime --timestamp --sign "$IDENTITY" "$APP"
  echo "Built $APP (Developer ID)"
else
  [ "$1" = "--release" ] && { echo "No 'Developer ID Application' certificate in the keychain"; exit 1; }
  codesign --force --sign - "$APP"
  echo "Built $APP (ad-hoc signed)"
fi

if [ "$1" = "--release" ]; then
  mkdir -p dist
  # 1. Notarize the app itself and staple the ticket, so it opens offline once copied out of the DMG.
  ditto -c -k --keepParent "$APP" "dist/$BIN.zip"
  xcrun notarytool submit "dist/$BIN.zip" --keychain-profile "$NOTARY_PROFILE" --wait
  xcrun stapler staple "$APP"
  rm "dist/$BIN.zip"
  # 2. DMG with an Applications shortcut; sign, notarize and staple it too.
  DMG="dist/AI-Stats-Menubar-$VERSION.dmg"
  STAGE=$(mktemp -d)
  ditto "$APP" "$STAGE/$APP"
  ln -s /Applications "$STAGE/Applications"
  rm -f "$DMG"
  hdiutil create -volname "$NAME" -srcfolder "$STAGE" -fs HFS+ -format UDZO -ov "$DMG" >/dev/null
  rm -rf "$STAGE"
  codesign --force --timestamp --sign "$IDENTITY" "$DMG"
  xcrun notarytool submit "$DMG" --keychain-profile "$NOTARY_PROFILE" --wait
  xcrun stapler staple "$DMG"
  spctl -a -vvv -t install "$DMG"
  spctl -a -vvv -t exec "$APP"
  echo "Release: $DMG"
fi

# --install: copy to /Applications (works before external drives mount) and start at login via a
# LaunchAgent (System Settings > General > Login Items > Allow in the Background).
# Uninstall: launchctl bootout gui/$(id -u)/$LABEL; rm ~/Library/LaunchAgents/$LABEL.plist
if [ "$1" = "--install" ]; then
  # Remove the pre-1.0 "Token Usage" install (moved to the Trash, not deleted).
  launchctl bootout "gui/$(id -u)/local.token-usage" 2>/dev/null || true
  rm -f "$HOME/Library/LaunchAgents/local.token-usage.plist"
  [ -d "/Applications/Token Usage.app" ] && mv "/Applications/Token Usage.app" "$HOME/.Trash/Token Usage $(date +%s).app"
  PLIST="$HOME/Library/LaunchAgents/$LABEL.plist"
  launchctl bootout "gui/$(id -u)/$LABEL" 2>/dev/null || true
  pkill -f "$APP/Contents/MacOS/$BIN" 2>/dev/null || true
  rm -rf "/Applications/$APP"
  ditto "$APP" "/Applications/$APP"
  mkdir -p "$HOME/Library/LaunchAgents"
  cat > "$PLIST" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>$LABEL</string>
  <key>ProgramArguments</key><array><string>/Applications/$APP/Contents/MacOS/$BIN</string></array>
  <key>RunAtLoad</key><true/>
  <key>ProcessType</key><string>Interactive</string>
</dict></plist>
EOF
  launchctl bootstrap "gui/$(id -u)" "$PLIST"
  echo "Installed to /Applications and set to start at login"
fi
