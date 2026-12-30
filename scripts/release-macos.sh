#!/usr/bin/env bash
# Builds the app signed with Developer ID, notarizes, staples, and zips it.
#
# One-time setup: a Developer ID Application certificate for the team in the
# keychain, and notarization credentials stored under $KEYCHAIN_PROFILE:
#   xcrun notarytool store-credentials "$KEYCHAIN_PROFILE" \
#     --apple-id <apple-id> --team-id "$TEAM_ID" --password <app-specific-password>
set -euo pipefail

TEAM_ID="${TEAM_ID:-Z74U5327X4}"
KEYCHAIN_PROFILE="${KEYCHAIN_PROFILE:-alluja-notary}"
SPARKLE_VERSION="${SPARKLE_VERSION:-2.11.1}"
SPARKLE_SHA256="${SPARKLE_SHA256:-d1ab0b72bb04127d1bc3c530a65521a69399149c772d18937e4b5a18a73ade98}"
SPARKLE_KEYCHAIN_ACCOUNT="${SPARKLE_KEYCHAIN_ACCOUNT:-alluja}"
RELEASE_NOTES_FILE="${RELEASE_NOTES_FILE:-}"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --notes-file)
      RELEASE_NOTES_FILE="${2:?missing path for --notes-file}"
      shift 2
      ;;
    *)
      echo "usage: $0 [--notes-file <path>]" >&2
      exit 2
      ;;
  esac
done

root="$(cd "$(dirname "$0")/.." && pwd)"
app="$root/target/macos/Rekord Ripper.app"
zip="$root/target/macos/RekordRipper-macos-arm64.zip"
appcast="$root/updates/appcast.xml"

ensure_sign_update() {
  if command -v sign_update >/dev/null 2>&1; then
    command -v sign_update
    return
  fi
  local tool="$root/target/sparkle-tools/$SPARKLE_VERSION/bin/sign_update"
  if [[ ! -x "$tool" ]]; then
    local dir="$root/target/sparkle-tools/$SPARKLE_VERSION"
    local archive="$root/target/sparkle-tools/Sparkle-$SPARKLE_VERSION.tar.xz"
    mkdir -p "$dir"
    curl -fsSL -o "$archive" \
      "https://github.com/sparkle-project/Sparkle/releases/download/$SPARKLE_VERSION/Sparkle-$SPARKLE_VERSION.tar.xz"
    echo "$SPARKLE_SHA256  $archive" | shasum -a 256 -c - >/dev/null
    tar -xJf "$archive" -C "$dir" ./bin
    rm -f "$archive"
  fi
  echo "$tool"
}

echo "==> Building"
"$root/scripts/build-macos-app.sh"
# The build falls back to ad hoc signing, which notarization rejects.
sig_info="$(codesign -dv "$app" 2>&1)"
if ! grep -q "TeamIdentifier=$TEAM_ID" <<<"$sig_info"; then
  echo "error: $app is not signed by team $TEAM_ID" >&2
  exit 1
fi

echo "==> Notarizing"
rm -f "$zip"
ditto -c -k --keepParent "$app" "$zip"
xcrun notarytool submit "$zip" --keychain-profile "$KEYCHAIN_PROFILE" --wait

echo "==> Stapling"
xcrun stapler staple "$app"
xcrun stapler validate "$app"
# Re-zip so the distributed copy carries the ticket.
rm "$zip"
ditto -c -k --keepParent "$app" "$zip"

echo "==> Verifying"
codesign --verify --deep --strict --verbose=2 "$app"
spctl --assess --type execute --verbose=2 "$app"

echo "==> Updating appcast"
sign_update_bin="$(ensure_sign_update)"
notes_args=()
if [[ -n "$RELEASE_NOTES_FILE" ]]; then
  notes_args=(--notes-file "$RELEASE_NOTES_FILE")
fi
python3 "$root/scripts/update-appcast.py" \
  --appcast "$appcast" \
  --plist "$root/macos/app/Resources/Info.plist" \
  --zip "$zip" \
  --sign-update "$sign_update_bin" \
  --account "$SPARKLE_KEYCHAIN_ACCOUNT" \
  "${notes_args[@]}"

echo "==> Done: $zip"
echo "==> Appcast updated: $appcast (push main to deploy to https://rr.alluja.com/appcast.xml)"
