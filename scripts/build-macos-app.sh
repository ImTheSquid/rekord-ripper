#!/usr/bin/env bash
# Builds "target/macos/Rekord Ripper.app": Rust staticlib → SwiftPM → bundle.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
app_pkg="$root/macos/app"
out="$root/target/macos/Rekord Ripper.app"

# C dependencies otherwise target the SDK's macOS, newer than the app's minimum.
# Not MACOSX_DEPLOYMENT_TARGET: that also reaches proc-macro dylibs, and rustc
# then fails to load them. Its own target dir, because changed CFLAGS rebuild
# the C dependencies and would invalidate the CLI's release cache.
# Prefer full Xcode when the system selection points at Command Line Tools.
if [[ -z "${DEVELOPER_DIR:-}" && "$(xcode-select -p 2>/dev/null || true)" == "/Library/Developer/CommandLineTools" && -d /Applications/Xcode.app/Contents/Developer ]]; then
  export DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer
fi
export CLANG_MODULE_CACHE_PATH="$root/target/swift-module-cache"
mkdir -p "$CLANG_MODULE_CACHE_PATH"

export CFLAGS="-mmacosx-version-min=14.0"
rust_target="$root/target/macos-rust"
cargo build --manifest-path "$root/Cargo.toml" --locked -p rekord-ripper-macos -p rekord-ripper --release --target-dir "$rust_target"
mkdir -p "$app_pkg/.rust"
cp "$rust_target/release/librekord_ripper_macos.a" "$app_pkg/.rust/"

# SwiftPM doesn't track the archive passed via -L. Change a build setting
# when its bytes change so an incremental build still links the new library.
# Swift Build also invokes swiftc without SDKROOT, which causes clang's link
# step to fall back to sdk_version=14.0 unless we pass -platform_version.
digest="$(shasum -a 256 "$app_pkg/.rust/librekord_ripper_macos.a" | cut -c1-24)"
sdk_version="$(xcrun --show-sdk-version)"
swift_flags=(--package-path "$app_pkg" --scratch-path "$root/target/swift-xcode"
  --manifest-cache local --disable-sandbox -c release -Xswiftc "-DRustArchive_$digest"
  -Xlinker -rpath -Xlinker @executable_path/../Frameworks
  -Xlinker -platform_version -Xlinker macos -Xlinker 14.0 -Xlinker "$sdk_version")
xcrun swift build "${swift_flags[@]}" --product RekordRipper
bin="$(xcrun swift build "${swift_flags[@]}" --show-bin-path)/RekordRipper"

sparkle_fw="$(find "$root/target/swift-xcode/artifacts" -path '*/Sparkle.xcframework/macos-*/Sparkle.framework' -type d | head -n 1)"
if [[ -z "$sparkle_fw" || ! -d "$sparkle_fw" ]]; then
  echo "error: Sparkle.framework not found under $root/target/swift-xcode/artifacts" >&2
  exit 1
fi

staging="$(mktemp -d "$root/target/macos-build.XXXXXX")"
trap 'rm -rf "$staging"' EXIT
bundle="$staging/Rekord Ripper.app"
mkdir -p "$bundle/Contents/MacOS" "$bundle/Contents/Frameworks" "$bundle/Contents/Helpers" "$bundle/Contents/Resources"
cp "$bin" "$bundle/Contents/MacOS/RekordRipper"
ditto "$sparkle_fw" "$bundle/Contents/Frameworks/Sparkle.framework"
cp "$rust_target/release/rekord-ripper" "$bundle/Contents/Helpers/rekord-ripper"
cp "$app_pkg/Resources/Info.plist" "$bundle/Contents/Info.plist"
cp "$app_pkg/Resources/AppIcon.icns" "$bundle/Contents/Resources/"
# Keep the fallback icon even when actool is available but produces no asset.
if xcrun --find actool >/dev/null 2>&1; then
  if ! xcrun actool "$app_pkg/Resources/AppIcon.icon" --compile "$bundle/Contents/Resources" \
    --platform macosx --minimum-deployment-target 14.0 --app-icon AppIcon \
    --output-partial-info-plist "$staging/icon.plist" --errors >"$staging/actool.log" 2>&1 ||
    [[ ! -f "$bundle/Contents/Resources/Assets.car" ]]; then
    echo "Using the bundled AppIcon.icns."
  fi
fi
cp "$app_pkg/Resources/Credits.html" "$bundle/Contents/Resources/"
cp "$root/THIRD_PARTY_NOTICES.md" "$bundle/Contents/Resources/"

# Alluja LLC's Developer ID when it is in the keychain, otherwise ad hoc.
# Sign Sparkle's nested binaries inside-out without --deep so Hardened Runtime
# and Downloader.xpc's embedded entitlements survive notarization.
identity="${CODESIGN_IDENTITY:-Developer ID Application: Alluja LLC (Z74U5327X4)}"
sparkle_dest="$bundle/Contents/Frameworks/Sparkle.framework"
sign_sparkle() {
  local extra=("$@")
  for xpc in "$sparkle_dest/Versions/B/XPCServices/"*.xpc; do
    [[ -d "$xpc" ]] || continue
    if [[ "$(basename "$xpc")" == "Downloader.xpc" ]]; then
      codesign --force "${extra[@]}" --preserve-metadata=entitlements "$xpc"
    else
      codesign --force "${extra[@]}" "$xpc"
    fi
  done
  codesign --force "${extra[@]}" "$sparkle_dest/Versions/B/Autoupdate"
  codesign --force "${extra[@]}" "$sparkle_dest/Versions/B/Updater.app"
  codesign --force "${extra[@]}" "$sparkle_dest"
}

if security find-identity -v -p codesigning | grep -qF "$identity"; then
  sign_sparkle --options runtime --timestamp --sign "$identity"
  codesign --force --options runtime --timestamp --sign "$identity" "$bundle/Contents/Helpers/rekord-ripper"
  codesign --force --options runtime --timestamp --sign "$identity" "$bundle"
else
  sign_sparkle --sign -
  codesign --force --sign - "$bundle/Contents/Helpers/rekord-ripper"
  codesign --force --sign - "$bundle"
fi

codesign --verify --deep --strict "$bundle"
mkdir -p "$(dirname "$out")"
rm -rf "$out"
mv "$bundle" "$out"
echo "built $out"
