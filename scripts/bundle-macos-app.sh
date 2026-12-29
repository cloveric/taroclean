#!/usr/bin/env bash
set -euo pipefail

# Build and install the native macOS desktop bundle (~/Applications/TaroClean.app)
# Pure Rust GPUI binary + generated crisp macOS Retina .icns icon + Info.plist.

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
APP_DIR="${1:-$HOME/Applications/TaroClean.app}"
BIN_NAME="taroclean-app"

echo "==> Building release binary ($BIN_NAME)..."
cargo build --manifest-path "$REPO_ROOT/Cargo.toml" --release -p taroclean-app

BIN_SRC="$REPO_ROOT/target/release/$BIN_NAME"
if [[ ! -x "$BIN_SRC" ]]; then
  echo "error: release binary not found at $BIN_SRC" >&2
  exit 1
fi

echo "==> Packaging $APP_DIR..."
mkdir -p "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources"
cp -f "$BIN_SRC" "$APP_DIR/Contents/MacOS/$BIN_NAME"
chmod +x "$APP_DIR/Contents/MacOS/$BIN_NAME"

# Generate a crisp 1024x1024 macOS squircle app icon using native CoreGraphics (zero external deps)
if command -v swift >/dev/null 2>&1 && command -v iconutil >/dev/null 2>&1; then
  TMP_ICON_DIR="$(mktemp -d)"
  trap 'rm -rf "$TMP_ICON_DIR"' EXIT
  ICONSET="$TMP_ICON_DIR/TaroClean.iconset"
  mkdir -p "$ICONSET"

  swift - "$TMP_ICON_DIR/icon_1024.png" <<'SWIFT'
import Cocoa
import CoreGraphics

let outPath = CommandLine.arguments[1]
let size = 1024
let rep = NSBitmapImageRep(
    bitmapDataPlanes: nil,
    pixelsWide: size,
    pixelsHigh: size,
    bitsPerSample: 8,
    samplesPerPixel: 4,
    hasAlpha: true,
    isPlanar: false,
    colorSpaceName: .deviceRGB,
    bytesPerRow: 0,
    bitsPerPixel: 0
)!

NSGraphicsContext.saveGraphicsState()
let ctx = NSGraphicsContext(bitmapImageRep: rep)!
NSGraphicsContext.current = ctx
let cg = ctx.cgContext
cg.setAllowsAntialiasing(true)
cg.setShouldAntialias(true)

// macOS Big Sur+ squircle safe inset (100px margin on 1024 canvas)
let rect = CGRect(x: 92, y: 92, width: 840, height: 840)
let radius: CGFloat = 196
let squircle = CGPath(roundedRect: rect, cornerWidth: radius, cornerHeight: radius, transform: nil)

// Subtle drop shadow
cg.saveGState()
cg.setShadow(offset: CGSize(width: 0, height: -18), blur: 36, color: CGColor(red: 0.04, green: 0.12, blue: 0.28, alpha: 0.30))
cg.addPath(squircle)
cg.setFillColor(CGColor(red: 0.05, green: 0.35, blue: 0.85, alpha: 1.0))
cg.fillPath()
cg.restoreGState()

// Satin deep cobalt -> oceanic slate gradient inside squircle
cg.saveGState()
cg.addPath(squircle)
cg.clip()

let cs = CGColorSpaceCreateDeviceRGB()
let colors = [
    CGColor(red: 0.04, green: 0.44, blue: 0.94, alpha: 1.0), // Top bright Apple Cobalt
    CGColor(red: 0.03, green: 0.27, blue: 0.72, alpha: 1.0), // Mid deep sapphire
    CGColor(red: 0.05, green: 0.16, blue: 0.45, alpha: 1.0), // Bottom obsidian cobalt
] as CFArray
let grad = CGGradient(colorsSpace: cs, colors: colors, locations: [0.0, 0.55, 1.0])!
cg.drawLinearGradient(
    grad,
    start: CGPoint(x: 512, y: 932),
    end: CGPoint(x: 512, y: 92),
    options: []
)

// Soft radial glow behind emblem
let glowColors = [
    CGColor(red: 0.35, green: 0.78, blue: 1.0, alpha: 0.34),
    CGColor(red: 0.35, green: 0.78, blue: 1.0, alpha: 0.0),
] as CFArray
let glow = CGGradient(colorsSpace: cs, colors: glowColors, locations: [0.0, 1.0])!
cg.drawRadialGradient(
    glow,
    startCenter: CGPoint(x: 512, y: 620),
    startRadius: 0,
    endCenter: CGPoint(x: 512, y: 560),
    endRadius: 360,
    options: [.drawsBeforeStartLocation]
)

// Subtle top inner rim highlight
cg.setStrokeColor(CGColor(red: 1.0, green: 1.0, blue: 1.0, alpha: 0.22))
cg.setLineWidth(4.0)
cg.addPath(CGPath(roundedRect: rect.insetBy(dx: 2, dy: 2), cornerWidth: radius - 2, cornerHeight: radius - 2, transform: nil))
cg.strokePath()
cg.restoreGState()

// Minimalist translucent frosted shield emblem
let shield = CGMutablePath()
shield.move(to: CGPoint(x: 512, y: 760))
shield.addCurve(to: CGPoint(x: 710, y: 690), control1: CGPoint(x: 590, y: 752), control2: CGPoint(x: 660, y: 725))
shield.addLine(to: CGPoint(x: 710, y: 512))
shield.addCurve(to: CGPoint(x: 512, y: 264), control1: CGPoint(x: 710, y: 376), control2: CGPoint(x: 604, y: 300))
shield.addCurve(to: CGPoint(x: 314, y: 512), control1: CGPoint(x: 420, y: 300), control2: CGPoint(x: 314, y: 376))
shield.addLine(to: CGPoint(x: 314, y: 690))
shield.addCurve(to: CGPoint(x: 512, y: 760), control1: CGPoint(x: 364, y: 725), control2: CGPoint(x: 434, y: 752))
shield.closeSubpath()

cg.saveGState()
cg.setShadow(offset: CGSize(width: 0, height: -10), blur: 24, color: CGColor(red: 0.0, green: 0.08, blue: 0.25, alpha: 0.35))
cg.addPath(shield)
cg.setFillColor(CGColor(red: 1.0, green: 1.0, blue: 1.0, alpha: 0.16))
cg.fillPath()
cg.restoreGState()

cg.addPath(shield)
cg.setStrokeColor(CGColor(red: 1.0, green: 1.0, blue: 1.0, alpha: 0.92))
cg.setLineWidth(26.0)
cg.setLineJoin(.round)
cg.strokePath()

// Crisp checkmark inside shield (Zero Accidental Deletion promise)
let check = CGMutablePath()
check.move(to: CGPoint(x: 430, y: 520))
check.addLine(to: CGPoint(x: 492, y: 456))
check.addLine(to: CGPoint(x: 606, y: 582))
cg.addPath(check)
cg.setStrokeColor(CGColor(red: 1.0, green: 1.0, blue: 1.0, alpha: 0.98))
cg.setLineWidth(34.0)
cg.setLineCap(.round)
cg.setLineJoin(.round)
cg.strokePath()

// Tiny cyan APFS sparkle dot top-right
let sparkle = CGMutablePath()
let sx: CGFloat = 716, sy: CGFloat = 746, sr: CGFloat = 34
sparkle.move(to: CGPoint(x: sx, y: sy + sr))
sparkle.addQuadCurve(to: CGPoint(x: sx + sr, y: sy), control: CGPoint(x: sx + 4, y: sy + 4))
sparkle.addQuadCurve(to: CGPoint(x: sx, y: sy - sr), control: CGPoint(x: sx + 4, y: sy - 4))
sparkle.addQuadCurve(to: CGPoint(x: sx - sr, y: sy), control: CGPoint(x: sx - 4, y: sy - 4))
sparkle.addQuadCurve(to: CGPoint(x: sx, y: sy + sr), control: CGPoint(x: sx - 4, y: sy + 4))
sparkle.closeSubpath()
cg.addPath(sparkle)
cg.setFillColor(CGColor(red: 0.45, green: 0.92, blue: 1.0, alpha: 0.96))
cg.fillPath()

NSGraphicsContext.restoreGraphicsState()

let pngData = rep.representation(using: .png, properties: [:])!
try pngData.write(to: URL(fileURLWithPath: outPath))
SWIFT

  for sz in 16 32 128 256 512; do
    sips -z "$sz" "$sz" "$TMP_ICON_DIR/icon_1024.png" --out "$ICONSET/icon_${sz}x${sz}.png" >/dev/null
    sz2=$((sz * 2))
    sips -z "$sz2" "$sz2" "$TMP_ICON_DIR/icon_1024.png" --out "$ICONSET/icon_${sz}x${sz}@2x.png" >/dev/null
  done
  iconutil -c icns "$ICONSET" -o "$APP_DIR/Contents/Resources/TaroClean.icns"
fi

cat >"$APP_DIR/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>zh_CN</string>
  <key>CFBundleDisplayName</key>
  <string>TaroClean</string>
  <key>CFBundleExecutable</key>
  <string>taroclean-app</string>
  <key>CFBundleIconFile</key>
  <string>TaroClean</string>
  <key>CFBundleIdentifier</key>
  <string>dev.cloveric.taroclean</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>TaroClean</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>0.2.0</string>
  <key>CFBundleVersion</key>
  <string>2</string>
  <key>LSMinimumSystemVersion</key>
  <string>13.0</string>
  <key>NSHighResolutionCapable</key>
  <true/>
  <key>NSSupportsAutomaticGraphicsSwitching</key>
  <true/>
</dict>
</plist>
PLIST

echo "==> Installed: $APP_DIR"
echo "    Launch via Spotlight / Finder or: open \"$APP_DIR\""
