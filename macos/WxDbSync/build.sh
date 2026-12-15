#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/../.." && pwd)"
APP_SRC="$ROOT_DIR/macos/WxDbSync"
OUT_APP="${1:-/Applications/WxDbSync.app}"
STAGE_DIR="$(mktemp -d)"
trap 'rm -rf "$STAGE_DIR"' EXIT

echo "1. Ensuring release wx-db CLI binary is built..."
export PATH="$HOME/.cargo/bin:$PATH"
(cd "$ROOT_DIR" && cargo build --release --locked --offline --bin wx-db)

APP_BUNDLE="$STAGE_DIR/WxDbSync.app"
mkdir -p "$APP_BUNDLE/Contents/MacOS" "$APP_BUNDLE/Contents/Resources"
cp "$APP_SRC/Info.plist" "$APP_BUNDLE/Contents/Info.plist"
install -m 755 "$ROOT_DIR/target/release/wx-db" "$APP_BUNDLE/Contents/MacOS/wx-db"

echo "2. Generating native macOS app icon..."
ICONSET="$STAGE_DIR/AppIcon.iconset"
mkdir -p "$ICONSET"
swift - "$ICONSET" << 'SWIFT'
import AppKit
import Foundation

let outDir = CommandLine.arguments[1]
let specs: [(String, Int)] = [
    ("icon_16x16.png", 16),
    ("icon_16x16@2x.png", 32),
    ("icon_32x32.png", 32),
    ("icon_32x32@2x.png", 64),
    ("icon_128x128.png", 128),
    ("icon_128x128@2x.png", 256),
    ("icon_256x256.png", 256),
    ("icon_256x256@2x.png", 512),
    ("icon_512x512.png", 512),
    ("icon_512x512@2x.png", 1024),
]

for (name, px) in specs {
    let rep = NSBitmapImageRep(
        bitmapDataPlanes: nil,
        pixelsWide: px,
        pixelsHigh: px,
        bitsPerSample: 8,
        samplesPerPixel: 4,
        hasAlpha: true,
        isPlanar: false,
        colorSpaceName: .deviceRGB,
        bytesPerRow: 0,
        bitsPerPixel: 0
    )!
    NSGraphicsContext.saveGraphicsState()
    NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
    let rect = NSRect(x: 0, y: 0, width: px, height: px)
    let inset = CGFloat(px) * 0.08
    let card = rect.insetBy(dx: inset, dy: inset)
    let radius = CGFloat(px) * 0.22
    let path = NSBezierPath(roundedRect: card, xRadius: radius, yRadius: radius)

    let grad = NSGradient(colors: [
        NSColor(calibratedRed: 0.05, green: 0.76, blue: 0.42, alpha: 1.0),
        NSColor(calibratedRed: 0.03, green: 0.52, blue: 0.56, alpha: 1.0),
    ])!
    grad.draw(in: path, angle: -55)

    // Soft glass top sheen
    let sheen = NSBezierPath(roundedRect: NSRect(
        x: card.minX + card.width * 0.06,
        y: card.midY,
        width: card.width * 0.88,
        height: card.height * 0.44
    ), xRadius: radius * 0.75, yRadius: radius * 0.75)
    NSColor.white.withAlphaComponent(0.18).setFill()
    sheen.fill()

    // Crisp archive + sync symbol
    if let sym = NSImage(systemSymbolName: "tray.and.arrow.up.fill", accessibilityDescription: nil) {
        let cfg = NSImage.SymbolConfiguration(pointSize: CGFloat(px) * 0.40, weight: .semibold)
        if let styled = sym.withSymbolConfiguration(cfg) {
            let s = styled.size
            let dst = NSRect(
                x: (CGFloat(px) - s.width) / 2,
                y: (CGFloat(px) - s.height) / 2,
                width: s.width,
                height: s.height
            )
            NSColor.white.set()
            styled.draw(in: dst, from: .zero, operation: .sourceOver, fraction: 0.96)
        }
    }
    NSGraphicsContext.restoreGraphicsState()
    let data = rep.representation(using: .png, properties: [:])!
    try data.write(to: URL(fileURLWithPath: "\(outDir)/\(name)"))
}
SWIFT
iconutil -c icns "$ICONSET" -o "$APP_BUNDLE/Contents/Resources/AppIcon.icns"

echo "3. Compiling SwiftUI Liquid Glass desktop app..."
PLUGIN_FLAGS=()
if [ -d "/Applications/Xcode.app/Contents/Developer" ]; then
  export DEVELOPER_DIR="/Applications/Xcode.app/Contents/Developer"
  PLUGIN_DIR="$DEVELOPER_DIR/Platforms/MacOSX.platform/Developer/usr/lib/swift/host/plugins"
  if [ -d "$PLUGIN_DIR" ]; then
    PLUGIN_FLAGS=(-plugin-path "$PLUGIN_DIR")
  fi
fi
xcrun swiftc -O -parse-as-library \
  -target arm64-apple-macosx26.0 \
  -sdk "$(xcrun --show-sdk-path)" \
  "${PLUGIN_FLAGS[@]}" \
  "$APP_SRC/Sources/Models.swift" \
  "$APP_SRC/Sources/SyncManager.swift" \
  "$APP_SRC/Sources/Views.swift" \
  -o "$APP_BUNDLE/Contents/MacOS/WxDbSync"

echo "4. Signing bundle..."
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

echo "5. Installing to $OUT_APP..."
rm -rf "$OUT_APP"
cp -R "$APP_BUNDLE" "$OUT_APP"
echo "Done: $OUT_APP"
