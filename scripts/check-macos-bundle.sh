#!/bin/sh
# Inspects a Kiln.app that scripts/bundle-macos.sh built. Exits non-zero on the first failure.
#
#   scripts/check-macos-bundle.sh          check target/release/Kiln.app
#   scripts/check-macos-bundle.sh APP      check this one
#
# Checks: Info.plist, that `kiln` and `kiln-server` are there for the same architecture and signed ad
# hoc, that the bundle's signature covers both, and that the server works (check-server-program.sh).
set -eu

fail() { echo "check-macos-bundle: FAIL: $*" >&2; exit 1; }
ok() { echo "  ok: $*"; }

scripts=$(cd "$(dirname "$0")" && pwd)
app=${1:-${CARGO_TARGET_DIR:-$scripts/../target}/release/Kiln.app}
programs=$app/Contents/MacOS
echo "$app"

plutil -lint "$app/Contents/Info.plist" >/dev/null || fail "Info.plist is not valid"
[ "$(plutil -extract CFBundleExecutable raw "$app/Contents/Info.plist")" = kiln ] ||
  fail "the bundle does not start kiln"
ok "Info.plist, which starts kiln"

for bin in kiln kiln-server; do
  [ -x "$programs/$bin" ] || fail "Contents/MacOS/$bin missing or not executable"
  codesign --verify --strict "$programs/$bin" || fail "$bin is not signed properly"
  codesign -dv "$programs/$bin" 2>&1 | grep -qx 'Signature=adhoc' || fail "$bin is not signed ad hoc"
done
codesign --verify --deep --strict "$app" || fail "the bundle's signature does not match its contents"
ok "kiln and kiln-server present and signed ad hoc, and the bundle with them"

archs=$(lipo -archs "$programs/kiln")
[ "$(lipo -archs "$programs/kiln-server")" = "$archs" ] || fail "kiln-server is not built for $archs"
ok "both for $archs"

"$scripts/check-server-program.sh" "$programs/kiln" "$programs/kiln-server"
echo "all checks passed"
