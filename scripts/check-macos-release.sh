#!/bin/sh
# Says whether a disk image from scripts/release-macos.sh may be given to other people. Exits
# non-zero on the first failure.
#
#   scripts/check-macos-release.sh DMG               distributable? (signed, notarised, stapled)
#   scripts/check-macos-release.sh --rehearsal DMG   check a --rehearse image as one
#
# Both: the image holds Kiln.app and an Applications link; signatures verify; hardened runtime;
# exactly the entitlements in assets/macos/Kiln.entitlements; bundle id, versions and minimum macOS;
# arm64; no libraries outside /usr/lib and /System. Without --rehearsal also: Developer ID signatures
# with a secure timestamp, stapled tickets, and Gatekeeper accepting the app and the image.
set -eu

repo=$(cd "$(dirname "$0")/.." && pwd)
rehearsal=
dmg=
while [ $# -gt 0 ]; do
  case $1 in
    --rehearsal) rehearsal=1 ;;
    -h|--help) sed -n '2,11p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    -*) echo "check-macos-release: unknown argument: $1" >&2; exit 2 ;;
    *) [ -z "$dmg" ] || { echo "check-macos-release: one image at a time" >&2; exit 2; }; dmg=$1 ;;
  esac
  shift
done
[ -n "$dmg" ] || { echo "check-macos-release: which image? (see --help)" >&2; exit 2; }

fail() {
  if [ -n "$rehearsal" ]; then
    echo "check-macos-release: FAIL: $*" >&2
  else
    echo "check-macos-release: not distributable: $*" >&2
  fi
  exit 1
}
ok() { echo "  ok: $*"; }
[ -f "$dmg" ] || fail "$dmg not found"

tmp=$(mktemp -d)
mnt=$tmp/mnt
mounted=
cleanup() {
  [ -z "$mounted" ] || hdiutil detach "$mnt" >/dev/null 2>&1 ||
    hdiutil detach -force "$mnt" >/dev/null 2>&1 || true
  rm -rf "$tmp" 2>/dev/null || true
}
trap cleanup EXIT
trap 'exit 130' INT TERM

echo "$dmg"
mkdir "$mnt"
hdiutil attach -readonly -nobrowse -noautoopen -mountpoint "$mnt" "$dmg" </dev/null >/dev/null 2>&1 ||
  fail "the image does not mount (if it is already open, eject it first)"
mounted=1
app=$mnt/Kiln.app

[ "$(diskutil info "$mnt" | sed -n 's/^ *Volume Name: *//p')" = Kiln ] || fail "the volume is not named Kiln"
[ -d "$app" ] && [ ! -L "$app" ] || fail "no Kiln.app in the image"
[ "$(readlink "$mnt/Applications")" = /Applications ] || fail "no Applications link to /Applications"
[ "$(ls -A "$mnt" | grep -cvx -e Kiln.app -e Applications)" = 0 ] || fail "unexpected files in the image"
ok "mounts read-only as Kiln: Kiln.app and Applications"

codesign --verify --strict --deep "$app" || fail "the app's signature does not verify"
codesign --verify --strict "$dmg" || fail "the image's signature does not verify"
ok "app and image signatures verify"

plist=$app/Contents/Info.plist
key() { plutil -extract "$1" raw -o - "$plist" 2>/dev/null || true; }
[ "$(key CFBundleIdentifier)" = dev.kiln.Kiln ] || fail "bundle id is not dev.kiln.Kiln"
version=$(key CFBundleShortVersionString)
[ -n "$version" ] && [ "$(key CFBundleVersion)" = "$version" ] ||
  fail "CFBundleVersion and CFBundleShortVersionString differ"
case $(basename "$dmg") in
  "Kiln-$version-arm64"*.dmg) ;;
  Kiln-*-arm64*.dmg) fail "the app is version $version, the file name says otherwise" ;;
esac
minimum=$(key LSMinimumSystemVersion)
[ "$minimum" = 12.0 ] || fail "LSMinimumSystemVersion is '$minimum', not 12.0"
[ -n "$(key NSAppleEventsUsageDescription)" ] || fail "no NSAppleEventsUsageDescription"
[ "$(key CFBundleExecutable)" = kiln ] && [ -x "$app/Contents/MacOS/kiln" ] || fail "no Contents/MacOS/kiln"
ok "dev.kiln.Kiln $version, macOS $minimum or later"

for exe in "$app/Contents/MacOS/"*; do
  bin=$(basename "$exe")
  codesign -d --verbose=4 "$exe" 2>&1 | grep -q '^CodeDirectory .*flags=0x[0-9a-f]*([a-z,-]*runtime' ||
    fail "$bin is signed without the hardened runtime"
  [ "$(lipo -archs "$exe")" = arm64 ] || fail "$bin is not arm64 only: $(lipo -archs "$exe")"
  foreign=$(otool -L "$exe" | sed 1d | awk '{ print $1 }' | grep -v -e '^/usr/lib/' -e '^/System/' || true)
  [ -z "$foreign" ] || fail "$bin links libraries a user's Mac may lack: $foreign"
  needs=$(otool -l "$exe" | awk '$2 == "LC_BUILD_VERSION" { found = 1 } found && $1 == "minos" { print $2; exit }')
  echo "$needs $minimum" | awk '{ split($1, a, "."); split($2, b, ".")
    exit !(NF == 2 && (a[1] + 0 < b[1] + 0 || (a[1] + 0 == b[1] + 0 && a[2] + 0 <= b[2] + 0))) }' ||
    fail "$bin needs macOS $needs, newer than the bundle's $minimum"
done
ok "arm64, hardened runtime, system libraries only"

codesign -d --entitlements - --xml "$app" > "$tmp/signed" 2>/dev/null || true
[ -s "$tmp/signed" ] || fail "the app has no entitlements"
plutil -convert xml1 -o "$tmp/actual" "$tmp/signed"
plutil -convert xml1 -o "$tmp/expected" "$repo/assets/macos/Kiln.entitlements"
! grep -q get-task-allow "$tmp/actual" || fail "the app has get-task-allow (a debug entitlement)"
cmp -s "$tmp/actual" "$tmp/expected" || fail "entitlements differ from assets/macos/Kiln.entitlements:
$(diff "$tmp/expected" "$tmp/actual" || true)"
ok "entitlements are exactly assets/macos/Kiln.entitlements"

if [ -n "$rehearsal" ]; then
  echo "rehearsal checks passed. This image is NOT distributable: Developer ID, notarisation and Gatekeeper were not checked."
  exit 0
fi

for item in "$app" "$dmg"; do
  info=$(codesign -d --verbose=4 "$item" 2>&1)
  echo "$info" | grep -q '^Authority=Developer ID Application:' ||
    fail "$(basename "$item") is not signed with a Developer ID Application certificate"
  echo "$info" | grep -q '^Timestamp=' || fail "$(basename "$item") has no secure timestamp"
done
ok "Developer ID signatures with secure timestamps"

for item in "$app" "$dmg"; do
  xcrun stapler validate "$item" >/dev/null || fail "$(basename "$item") has no valid stapled ticket"
done
ok "notarisation tickets stapled to the app and the image"

# With assessments off spctl accepts anything.
case $(spctl --status 2>&1) in
  *disabled*) fail "Gatekeeper assessments are off on this Mac, so spctl proves nothing" ;;
esac
# gatekeeper ITEM ARGS…
gatekeeper() {
  item=$1
  shift
  verdict=$(spctl --assess -vv "$@" "$item" 2>&1) || fail "Gatekeeper rejects $(basename "$item"): $verdict"
  echo "$verdict" | grep -qx 'source=Notarized Developer ID' ||
    fail "Gatekeeper does not see $(basename "$item") as notarised: $verdict"
}
gatekeeper "$app" --type execute
gatekeeper "$dmg" --type open --context context:primary-signature
ok "Gatekeeper accepts the app and the image"

echo "distributable"
