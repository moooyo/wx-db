#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/../.." && pwd)"
APP_SRC="$ROOT_DIR/macos/WxDbSync"
OUT_APP="${1:-/Applications/WxDbSync.app}"
STAGE_DIR="$(mktemp -d)"
trap 'rm -rf "$STAGE_DIR"' EXIT

if [ -d "/Applications/Xcode.app/Contents/Developer" ]; then
  export DEVELOPER_DIR="/Applications/Xcode.app/Contents/Developer"
fi

if [ "${SKIP_TESTS:-0}" != "1" ]; then
  echo "1. Running headless SwiftUI & state unit tests..."
  swift test --package-path "$APP_SRC"
else
  echo "1. Skipping Swift unit tests (SKIP_TESTS=1)..."
fi

echo "2. Ensuring release wx-db-sync collector binary is built..."
export PATH="$HOME/.cargo/bin:$PATH"
(cd "$ROOT_DIR" && cargo build --release --locked --offline -p wx-collector --bin wx-db-sync)

APP_BUNDLE="$STAGE_DIR/WxDbSync.app"
mkdir -p "$APP_BUNDLE/Contents/MacOS" "$APP_BUNDLE/Contents/Resources"
cp "$APP_SRC/Info.plist" "$APP_BUNDLE/Contents/Info.plist"
install -m 755 "$ROOT_DIR/target/release/wx-db-sync" "$APP_BUNDLE/Contents/MacOS/wx-db"

echo "3. Compiling macOS 26 Light/Dark AppIcon (.icon) and Assets.car..."
ICON_BUNDLE="$STAGE_DIR/AppIcon.icon"
mkdir -p "$ICON_BUNDLE/Assets"
cp "$APP_SRC/Assets.xcassets/AppLogo.imageset/AppIcon-Light-1024.png" "$ICON_BUNDLE/Assets/light.png"
cp "$APP_SRC/Assets.xcassets/AppLogo.imageset/AppIcon-Dark-1024.png" "$ICON_BUNDLE/Assets/dark.png"
cat > "$ICON_BUNDLE/icon.json" << 'JSON'
{
  "fill": "automatic",
  "groups": [
    {
      "layers": [
        {
          "image-name": "light.png",
          "name": "light",
          "opacity": 1,
          "opacity-specializations": [
            {
              "appearance": "dark",
              "value": 0
            }
          ]
        },
        {
          "image-name": "dark.png",
          "name": "dark",
          "opacity": 0,
          "opacity-specializations": [
            {
              "appearance": "dark",
              "value": 1
            }
          ]
        }
      ],
      "shadow": {
        "kind": "none",
        "opacity": 0
      },
      "translucency": {
        "enabled": false,
        "value": 0
      }
    }
  ],
  "supported-platforms": {
    "squares": ["macOS"]
  }
}
JSON

xcrun actool \
  "$ICON_BUNDLE" \
  "$APP_SRC/Assets.xcassets" \
  --compile "$APP_BUNDLE/Contents/Resources" \
  --platform macosx \
  --minimum-deployment-target 26.0 \
  --app-icon AppIcon \
  --output-partial-info-plist "$STAGE_DIR/assetcatalog_info.plist" >/dev/null

echo "4. Compiling SwiftUI Liquid Glass desktop app..."
PLUGIN_FLAGS=()
if [ -n "${DEVELOPER_DIR:-}" ]; then
  PLUGIN_DIR="$DEVELOPER_DIR/Platforms/MacOSX.platform/Developer/usr/lib/swift/host/plugins"
  if [ -d "$PLUGIN_DIR" ]; then
    PLUGIN_FLAGS=(-plugin-path "$PLUGIN_DIR")
  fi
fi

SWIFT_FILES=()
while IFS= read -r f; do
  SWIFT_FILES+=("$f")
done < <(find "$APP_SRC/Sources" -maxdepth 1 -name '*.swift' | sort)

xcrun swiftc -O -parse-as-library \
  -target arm64-apple-macosx26.0 \
  -sdk "$(xcrun --show-sdk-path)" \
  "${PLUGIN_FLAGS[@]}" \
  "${SWIFT_FILES[@]}" \
  -o "$APP_BUNDLE/Contents/MacOS/WxDbSync"

echo "5. Signing bundle..."
IDENTITY="${SIGN_IDENTITY:-}"
if [ -z "$IDENTITY" ]; then
  IDENTITY="$(security find-identity -v -p codesigning 2>/dev/null \
    | awk -F'"' '/Developer ID Application:|Apple Development:/ {print $2; exit}')"
fi
if [ -n "$IDENTITY" ]; then
  echo "   Using signing identity: $IDENTITY"
  codesign --force --options runtime --sign "$IDENTITY" "$APP_BUNDLE/Contents/MacOS/wx-db"
  codesign --force --options runtime --sign "$IDENTITY" "$APP_BUNDLE"
else
  echo "   No Apple signing certificate found; falling back to ad-hoc signature"
  codesign --force --deep --sign - "$APP_BUNDLE"
fi

echo "6. Installing to $OUT_APP..."
rm -rf "$OUT_APP"
cp -R "$APP_BUNDLE" "$OUT_APP"
echo "Done: $OUT_APP"
