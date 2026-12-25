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

echo "2. Building release wx-collector-ffi UniFFI static library & Swift bindings..."
export PATH="$HOME/.cargo/bin:$PATH"
export MACOSX_DEPLOYMENT_TARGET=26.0
(cd "$ROOT_DIR" && cargo build --release --locked -p wx-collector-ffi --lib)

UNIFFI_DIR="$STAGE_DIR/uniffi"
mkdir -p "$UNIFFI_DIR"
(
  cd "$ROOT_DIR" && cargo run --release --locked -p wx-collector-ffi \
    --features bindgen-cli --bin uniffi-bindgen -- \
    generate --library "$ROOT_DIR/target/release/libwx_collector_ffi.a" \
    --language swift --out-dir "$UNIFFI_DIR"
)

APP_BUNDLE="$STAGE_DIR/WxDbSync.app"
mkdir -p "$APP_BUNDLE/Contents/MacOS" "$APP_BUNDLE/Contents/Resources"
cp "$APP_SRC/Info.plist" "$APP_BUNDLE/Contents/Info.plist"

echo "3. Compiling macOS 26 Light/Dark AppIcon (.icon) and Assets.car..."
ICON_BUNDLE="$STAGE_DIR/AppIcon.icon"
mkdir -p "$ICON_BUNDLE/Assets"
cp "$APP_SRC/AppIconLayers/glyph-white.png" "$ICON_BUNDLE/Assets/glyph-white.png"
cp "$APP_SRC/AppIconLayers/glyph-green.png" "$ICON_BUNDLE/Assets/glyph-green.png"
cat > "$ICON_BUNDLE/icon.json" << 'JSON'
{
  "fill-specializations": [
    {
      "value": {
        "linear-gradient": [
          "srgb:0.31765,0.90588,0.52157,1.00000",
          "srgb:0.02745,0.70588,0.40392,1.00000"
        ]
      }
    },
    {
      "appearance": "dark",
      "value": {
        "linear-gradient": [
          "srgb:0.17255,0.20000,0.18431,1.00000",
          "srgb:0.05882,0.08627,0.07451,1.00000"
        ]
      }
    }
  ],
  "groups": [
    {
      "layers": [
        {
          "image-name-specializations": [
            {
              "value": "glyph-white.png"
            },
            {
              "appearance": "dark",
              "value": "glyph-green.png"
            }
          ],
          "name": "glyph"
        }
      ],
      "shadow": {
        "kind": "neutral",
        "opacity": 0.25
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

echo "4. Compiling SwiftUI Liquid Glass desktop app with embedded wx-collector-ffi..."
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
done < <(find "$APP_SRC/Sources" -name '*.swift' | sort)
SWIFT_FILES+=("$UNIFFI_DIR/wx_collector_ffi.swift")

xcrun swiftc -O -parse-as-library \
  -target arm64-apple-macosx26.0 \
  -sdk "$(xcrun --show-sdk-path)" \
  -I "$UNIFFI_DIR" \
  -Xcc -fmodule-map-file="$UNIFFI_DIR/wx_collector_ffiFFI.modulemap" \
  "${PLUGIN_FLAGS[@]}" \
  "${SWIFT_FILES[@]}" \
  "$ROOT_DIR/target/release/libwx_collector_ffi.a" \
  -Xlinker -dead_strip \
  -framework Security \
  -framework SystemConfiguration \
  -framework CoreServices \
  -liconv \
  -lz \
  -o "$APP_BUNDLE/Contents/MacOS/WxDbSync"

echo "5. Signing bundle..."
IDENTITY="${SIGN_IDENTITY:-}"
if [ -z "$IDENTITY" ]; then
  IDENTITY="$(security find-identity -v -p codesigning 2>/dev/null \
    | awk -F'"' '/Developer ID Application:|Apple Development:/ {print $2; exit}')"
fi
if [ -n "$IDENTITY" ]; then
  echo "   Using signing identity: $IDENTITY"
  codesign --force --options runtime --sign "$IDENTITY" "$APP_BUNDLE"
else
  echo "   No Apple signing certificate found; falling back to ad-hoc signature"
  codesign --force --deep --sign - "$APP_BUNDLE"
fi

echo "6. Installing to $OUT_APP..."
rm -rf "$OUT_APP"
cp -R "$APP_BUNDLE" "$OUT_APP"
echo "Done: $OUT_APP"
