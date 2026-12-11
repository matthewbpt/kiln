#!/bin/sh
# Tests scripts/release-macos.sh and scripts/check-macos-release.sh through their command lines, with
# no Apple account, no network and no cargo build.
#
#   scripts/test-release-macos.sh
#
# Each case runs the scripts in a throwaway repository (with a local bare `origin`) that has `uname`,
# `security`, `xcrun`, `gh`, `cargo`, `spctl` and `codesign` stubbed on PATH. codesign, hdiutil, git
# and plutil do real work: the codesign stub signs ad hoc whatever identity it is given, and only
# describes what was signed with an identity as Developer ID. Needs macOS and the Command Line Tools.
set -eu

[ "$(/usr/bin/uname -s)" = Darwin ] || { echo "test-release-macos: macOS only" >&2; exit 1; }

real_repo=$(cd "$(dirname "$0")/.." && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

failures=0
current=
case_() { current=$1; echo "case: $1"; }
bad() {
  failures=$((failures + 1))
  echo "  FAIL ($current): $*" >&2
  if [ -f "$tmp/out" ]; then sed 's/^/    | /' "$tmp/out" >&2; fi
}
expect_status() { [ "$status" "$1" 0 ] || bad "exit status $status, wanted $1 0"; }
expect_out() { grep -qF -- "$1" "$tmp/out" || bad "output lacks: $1"; }
refute_out() { ! grep -qF -- "$1" "$tmp/out" || bad "output has: $1"; }
expect_call() { grep -qE -- "$1" "$tmp/calls" || bad "never called: $1"; }
refute_call() { ! grep -qE -- "$1" "$tmp/calls" || bad "called: $1"; }
line_of() { grep -nE -- "$1" "$tmp/calls" | head -1 | cut -d: -f1; }
# expect_order A B…: the first call matching each comes after the first call matching the one before.
expect_order() {
  previous=0
  for pattern in "$@"; do
    at=$(line_of "$pattern")
    [ -n "$at" ] || { bad "never called: $pattern"; return; }
    [ "$at" -gt "$previous" ] || { bad "called too early: $pattern"; return; }
    previous=$at
  done
}

# ---- stubs ----------------------------------------------------------------------------------------

bin=$tmp/bin
mkdir -p "$bin"
stub() { cat > "$bin/$1"; chmod +x "$bin/$1"; }

stub uname <<'EOF'
#!/bin/sh
case $1 in -s) echo "${STUB_OS:-Darwin}" ;; -m) echo "${STUB_ARCH:-arm64}" ;; esac
EOF

stub security <<'EOF'
#!/bin/sh
echo "security $*" >> "$STUB_STATE/calls"
i=0
printf '%s\n' "${STUB_IDENTITIES-}" | while IFS= read -r name; do
  [ -n "$name" ] || continue
  i=$((i + 1))
  printf '  %d) %040d "%s"\n' "$i" "$i" "$name"
done
echo "     valid identities found"
EOF

stub xcrun <<'EOF'
#!/bin/sh
echo "xcrun $*" >> "$STUB_STATE/calls"
case "$1 ${2-}" in
  "--find "*) echo "/stub/$2" ;;
  "notarytool history")
    [ -z "${STUB_NO_PROFILE-}" ] || { echo "Error: No Keychain password item found for profile" >&2; exit 69; } ;;
  "notarytool submit")
    n=$(($(cat "$STUB_STATE/submissions" 2>/dev/null || echo 0) + 1))
    echo "$n" > "$STUB_STATE/submissions"
    status=Accepted
    [ "${STUB_REJECT-}" != "$n" ] || status=Invalid
    printf '{"id":"submission-%s","status":"%s","message":"Processing complete"}\n' "$n" "$status" ;;
  "notarytool log") echo "{\"issues\":[{\"message\":\"stub log for $3\"}]}" ;;
  "stapler staple") echo "The staple and validate action worked!" ;;
  "stapler validate")
    [ -z "${STUB_NOT_STAPLED-}" ] || { echo "does not have a ticket stapled to it." >&2; exit 65; } ;;
  *) echo "xcrun stub: unexpected $*" >&2; exit 2 ;;
esac
EOF

stub spctl <<'EOF'
#!/bin/sh
echo "spctl $*" >> "$STUB_STATE/calls"
[ "$1" != --status ] || { echo "${STUB_SPCTL_STATUS:-assessments enabled}"; exit 0; }
for last in "$@"; do :; done
if [ -n "${STUB_SPCTL_REJECT-}" ]; then
  echo "$last: rejected" >&2
  exit 3
fi
printf '%s: accepted\nsource=Notarized Developer ID\n' "$last" >&2
EOF

stub gh <<'EOF'
#!/bin/sh
echo "gh $*" >> "$STUB_STATE/calls"
case "$1 $2" in
  "auth status") [ -z "${STUB_GH_LOGGED_OUT-}" ] ;;
  "release view") [ -n "${STUB_RELEASE_EXISTS-}" ] ;;
  "release create")
    [ -z "${STUB_GH_CREATE_FAILS-}" ] || exit 1
    echo "https://github.invalid/releases/$3" ;;
  *) echo "gh stub: unexpected $*" >&2; exit 2 ;;
esac
EOF

stub cargo <<'EOF'
#!/bin/sh
echo "cargo $*" >> "$STUB_STATE/calls"
case $1 in
  pkgid) echo "path+file:///stub/crates/kiln-app#${STUB_VERSION-1.2.3}" ;;
  build)
    [ -z "${STUB_BUILDS_ELSEWHERE-}" ] || exit 0
    mkdir -p "$CARGO_TARGET_DIR/release" && cp "$STUB_STATE/kiln" "$CARGO_TARGET_DIR/release/kiln" ;;
  *) echo "cargo stub: unexpected $*" >&2; exit 2 ;;
esac
EOF

stub codesign <<'EOF'
#!/bin/sh
echo "codesign $*" >> "$STUB_STATE/calls"
for last in "$@"; do :; done
cdhash() { /usr/bin/codesign -d --verbose=3 "$1" 2>&1 | sed -n 's/^CDHash=//p'; }
case " $* " in
  *" --sign "*)
    identity= take=
    n=$#
    while [ "$n" -gt 0 ]; do
      arg=$1; shift; n=$((n - 1))
      if [ -n "$take" ]; then identity=$arg; arg=-; take=; fi
      case $arg in
        --sign) take=1 ;;
        --timestamp) continue ;;
      esac
      set -- "$@" "$arg"
    done
    /usr/bin/codesign "$@" || exit
    [ "$identity" = - ] || cdhash "$last" >> "$STUB_STATE/developer-id" ;;
  *" -d --verbose"*)
    hash=$(cdhash "$last")
    if [ -n "$hash" ] && grep -qx "$hash" "$STUB_STATE/developer-id" 2>/dev/null; then
      /usr/bin/codesign "$@" 2>&1 |
        sed -e 's/(adhoc,runtime)/(runtime)/' -e 's/(adhoc)/(none)/' \
            -e 's/^Signature=adhoc$/Authority=Developer ID Application: Stub (TEAM123456)\
Timestamp=11 Dec 2026 at 09:00:00/' >&2
    else
      exec /usr/bin/codesign "$@"
    fi ;;
  *) exec /usr/bin/codesign "$@" ;;
esac
EOF

# A real arm64 executable for codesign, otool and lipo to inspect, built once.
printf 'int main(void) { return 0; }\n' > "$tmp/kiln.c"
cc -arch arm64 -mmacosx-version-min=12.0 -o "$tmp/kiln" "$tmp/kiln.c"

identity="Developer ID Application: Stub (TEAM123456)"

# fresh: a new throwaway repository, stub state and default stub answers.
fresh() {
  repo=$tmp/repo
  rm -rf "$repo" "$tmp/origin.git" "$tmp/submissions" "$tmp/developer-id"
  : > "$tmp/calls"
  mkdir -p "$repo/scripts" "$repo/assets/macos"
  cp "$real_repo/scripts/bundle-macos.sh" "$real_repo/scripts/release-macos.sh" \
    "$real_repo/scripts/check-macos-release.sh" "$repo/scripts/"
  cp "$real_repo/assets/AppIcon.icns" "$repo/assets/"
  cp "$real_repo/assets/macos/Kiln.entitlements" "$repo/assets/macos/"
  echo /target > "$repo/.gitignore"
  git init -q --bare "$tmp/origin.git"
  git -C "$repo" init -q -b main
  git -C "$repo" config user.name test
  git -C "$repo" config user.email test@example.invalid
  git -C "$repo" config commit.gpgsign false
  git -C "$repo" config tag.gpgsign false
  git -C "$repo" remote add origin "$tmp/origin.git"
  git -C "$repo" add -A
  git -C "$repo" commit -qm initial
  packages=$repo/target/release/packages
  dmg=$packages/Kiln-1.2.3-arm64.dmg
  rehearsal=$packages/Kiln-1.2.3-arm64-UNNOTARISED.dmg
}

# run [VAR=value…] script args…: sets $status and $tmp/out.
run() {
  status=0
  env PATH="$bin:$PATH" STUB_STATE="$tmp" CARGO_TARGET_DIR="$repo/target" \
    STUB_IDENTITIES="$identity" KILN_SIGN_IDENTITY= KILN_NOTARY_PROFILE= \
    APPLE_APP_SPECIFIC_PASSWORD=canary-secret-value "$@" > "$tmp/out" 2>&1 || status=$?
}
release() { run "$@"; }

# ---- preflight ------------------------------------------------------------------------------------

case_ "preflight reports every problem at once and builds nothing"
fresh
echo change > "$repo/uncommitted"
release STUB_IDENTITIES= STUB_NO_PROFILE=1 "$repo/scripts/release-macos.sh"
expect_status -ne
expect_out "no Developer ID Application identity"
expect_out "notary profile 'kiln-notary'"
expect_out "uncommitted changes"
expect_out "docs/releasing-macos.md"
refute_call '^cargo build'

case_ "preflight: wrong platform and unreadable version"
fresh
release STUB_ARCH=x86_64 STUB_VERSION= "$repo/scripts/release-macos.sh"
expect_status -ne
expect_out "arm64"
expect_out "version"
refute_call '^cargo build'

case_ "preflight: several identities are listed, none chosen"
fresh
two="Developer ID Application: One (AAAAAAAAAA)
Developer ID Application: Two (BBBBBBBBBB)
Apple Development: Someone (CCCCCCCCCC)"
release STUB_IDENTITIES="$two" "$repo/scripts/release-macos.sh"
expect_status -ne
expect_out "KILN_SIGN_IDENTITY"
expect_out "One (AAAAAAAAAA)"
expect_out "Two (BBBBBBBBBB)"
refute_call '^cargo build'

case_ "preflight: KILN_SIGN_IDENTITY must name an identity in the keychain"
fresh
release KILN_SIGN_IDENTITY="Developer ID Application: Nobody" "$repo/scripts/release-macos.sh"
expect_status -ne
expect_out "matches no Developer ID Application identity"
expect_out "$identity"

case_ "preflight: KILN_SIGN_IDENTITY picks one of several, and signing uses its hash"
fresh
release STUB_IDENTITIES="$two" KILN_SIGN_IDENTITY="Two (BBBB" "$repo/scripts/release-macos.sh"
expect_status -eq
expect_call '^codesign .*--sign 0000000000000000000000000000000000000002 '

case_ "preflight: KILN_SIGN_IDENTITY ignores case (a SHA-1 copied in lower case)"
fresh
release STUB_IDENTITIES="Developer ID Application: Hex (AAAAAAAAAA)" \
  KILN_SIGN_IDENTITY="developer id application: hex" "$repo/scripts/release-macos.sh"
expect_status -eq

case_ "an executable left from an earlier build is never released"
fresh
mkdir -p "$repo/target/release" && cp "$tmp/kiln" "$repo/target/release/kiln"
release STUB_BUILDS_ELSEWHERE=1 "$repo/scripts/release-macos.sh"
expect_status -ne
refute_call 'notarytool submit'
[ ! -e "$dmg" ] || bad "released a stale binary"

case_ "untracked files count even when git status is told to hide them"
fresh
git -C "$repo" config status.showUntrackedFiles no
echo change > "$repo/uncommitted"
release "$repo/scripts/release-macos.sh"
expect_status -ne
expect_out "uncommitted changes"

# ---- release --------------------------------------------------------------------------------------

case_ "an accepted notarisation produces a stapled, verified image"
fresh
release KILN_NOTARY_PROFILE=other-profile "$repo/scripts/release-macos.sh"
expect_status -eq
[ -f "$dmg" ] || bad "no $dmg"
(cd "$packages" && shasum -a 256 -c "Kiln-1.2.3-arm64.dmg.sha256" >/dev/null 2>&1) || bad "checksum"
expect_order '^cargo build' '^codesign .*--options runtime --timestamp .*Kiln.app$' \
  'notarytool submit .*Kiln\.zip' 'stapler staple .*Kiln\.app' \
  'notarytool submit .*\.dmg' 'stapler staple .*\.dmg' '^spctl --assess'
expect_call 'notarytool submit .*--keychain-profile other-profile .*--wait'
refute_call '^codesign .*--deep.*--sign 0000'
refute_call '(--password|--apple-id|canary-secret-value)'
refute_out canary-secret-value
refute_call '^gh '
[ -z "$(git -C "$repo" tag)" ] || bad "tagged without --publish"

case_ "a rejected app notarisation fails and shows Apple's log"
fresh
release STUB_REJECT=1 "$repo/scripts/release-macos.sh" --publish
expect_status -ne
expect_out "stub log for submission-1"
expect_out "Invalid"
refute_call 'stapler staple'
refute_call '^gh release create'
[ ! -e "$dmg" ] || bad "left a release image behind"

case_ "a rejected image notarisation fails and leaves no image"
fresh
mkdir -p "$packages" && : > "$dmg"
release STUB_REJECT=2 "$repo/scripts/release-macos.sh"
expect_status -ne
expect_out "stub log for submission-2"
[ ! -e "$dmg" ] || bad "left an image behind"

case_ "a dirty tree is refused, unless --allow-dirty"
fresh
echo change > "$repo/uncommitted"
release "$repo/scripts/release-macos.sh"
expect_status -ne
release "$repo/scripts/release-macos.sh" --allow-dirty
expect_status -eq

# ---- publishing -----------------------------------------------------------------------------------

case_ "--publish tags and drafts a release, only after verification"
fresh
release "$repo/scripts/release-macos.sh" --publish
expect_status -eq
expect_order 'stapler staple .*\.dmg' 'stapler validate' '^spctl --assess' '^gh release create'
expect_call '^gh release create v1\.2\.3 .*Kiln-1\.2\.3-arm64\.dmg .*\.sha256 .*--draft --verify-tag'
# gh must look at the repository the tag goes to, not whichever one it would pick.
expect_call "^gh release view v1\.2\.3 --repo $tmp/origin.git\$"
expect_call "^gh release create .*--repo $tmp/origin.git "
[ "$(git -C "$tmp/origin.git" rev-parse 'v1.2.3^{commit}')" = "$(git -C "$repo" rev-parse HEAD)" ] ||
  bad "origin lacks the tag on HEAD"

case_ "--publish does nothing outward when verification fails"
fresh
release STUB_SPCTL_REJECT=1 "$repo/scripts/release-macos.sh" --publish
expect_status -ne
refute_call '^gh release create'
[ -z "$(git -C "$repo" tag)$(git -C "$tmp/origin.git" tag)" ] || bad "tagged"
[ ! -e "$dmg" ] || bad "left an unverified image behind"

case_ "--publish refuses an existing local tag, remote tag or release"
fresh
git -C "$repo" tag v1.2.3
release "$repo/scripts/release-macos.sh" --publish
expect_status -ne
expect_out "tag v1.2.3 already exists"
refute_call '^cargo build'
git -C "$repo" push -q origin v1.2.3
git -C "$repo" tag -d v1.2.3 >/dev/null
release "$repo/scripts/release-macos.sh" --publish
expect_status -ne
expect_out "tag v1.2.3 already exists on origin"
fresh
release STUB_RELEASE_EXISTS=1 STUB_GH_LOGGED_OUT= "$repo/scripts/release-macos.sh" --publish
expect_status -ne
expect_out "release v1.2.3 already exists"
refute_call '^gh release create'

case_ "--publish refuses a signed-out gh, --allow-dirty and --rehearse"
fresh
release STUB_GH_LOGGED_OUT=1 "$repo/scripts/release-macos.sh" --publish
expect_status -ne
expect_out "gh auth login"
release "$repo/scripts/release-macos.sh" --publish --allow-dirty
expect_status -ne
release "$repo/scripts/release-macos.sh" --publish --rehearse
expect_status -ne
refute_call '^(cargo build|gh release create)'

case_ "a failed gh release says how to finish by hand"
fresh
release STUB_GH_CREATE_FAILS=1 "$repo/scripts/release-macos.sh" --publish
expect_status -ne
expect_out "gh release create v1.2.3"
[ -f "$dmg" ] || bad "the verified image is gone"

# ---- rehearsal and verification -------------------------------------------------------------------

case_ "--rehearse needs no Apple credentials and marks the image"
fresh
release STUB_IDENTITIES= STUB_NO_PROFILE=1 "$repo/scripts/release-macos.sh" --rehearse
expect_status -eq
[ -f "$rehearsal" ] || bad "no $rehearsal"
[ ! -e "$dmg" ] || bad "a rehearsal made an unmarked image"
refute_call '(notarytool|stapler|^security|^gh )'
expect_call '^codesign .*--options runtime .*--entitlements .*Kiln\.entitlements .*--sign - '

case_ "the check refuses a rehearsal image unless asked to check it as one"
run "$repo/scripts/check-macos-release.sh" "$rehearsal"
expect_status -ne
expect_out "not distributable"
run "$repo/scripts/check-macos-release.sh" --rehearsal "$rehearsal"
expect_status -eq
expect_out "NOT distributable"

# image NAME: an image of $tmp/stage, made as the release makes one.
image() {
  rm -f "$tmp/$1"
  hdiutil create -quiet -volname Kiln -srcfolder "$tmp/stage" -fs HFS+ -format UDZO "$tmp/$1" 2>/dev/null
  /usr/bin/codesign --force --sign - "$tmp/$1"
}
# staged: $tmp/stage holding a copy of the rehearsal's app and the Applications link.
staged() {
  rm -rf "$tmp/stage"
  mkdir -p "$tmp/stage"
  ditto "$repo/target/release/release-macos/Kiln.app" "$tmp/stage/Kiln.app"
  ln -s /Applications "$tmp/stage/Applications"
}
resign() { /usr/bin/codesign --force "$@" --sign - "$tmp/stage/Kiln.app" 2>/dev/null; }
refused() {
  run "$repo/scripts/check-macos-release.sh" --rehearsal "$tmp/bad.dmg"
  expect_status -ne
  expect_out "$1"
}
entitlements=$real_repo/assets/macos/Kiln.entitlements

case_ "the check rejects an image without the Applications link"
staged; rm "$tmp/stage/Applications"; image bad.dmg
refused "Applications"

case_ "the check rejects hidden files in the image"
staged; echo secret > "$tmp/stage/.env"; image bad.dmg
refused "unexpected files"

case_ "the check says to eject an image that is already open"
staged; image bad.dmg
mkdir -p "$tmp/open"
hdiutil attach -readonly -nobrowse -noautoopen -mountpoint "$tmp/open" "$tmp/bad.dmg" >/dev/null 2>&1
refused "eject it first"
hdiutil detach "$tmp/open" >/dev/null 2>&1

case_ "the check rejects an app without the hardened runtime"
staged; resign --entitlements "$entitlements"; image bad.dmg
refused "hardened runtime"

case_ "the check rejects extra entitlements"
staged
cp "$entitlements" "$tmp/extra.entitlements"
plutil -insert 'com\.apple\.security\.get-task-allow' -bool true "$tmp/extra.entitlements"
resign --options runtime --entitlements "$tmp/extra.entitlements"; image bad.dmg
refused "get-task-allow"

case_ "the check rejects an app changed after signing"
staged; echo tampered >> "$tmp/stage/Kiln.app/Contents/Resources/AppIcon.icns"; image bad.dmg
refused "signature"

case_ "the check rejects another bundle id, and a missing usage description"
staged; plutil -replace CFBundleIdentifier -string com.example.Other "$tmp/stage/Kiln.app/Contents/Info.plist"
resign --options runtime --entitlements "$entitlements"; image bad.dmg
refused "bundle id"
staged; plutil -remove NSAppleEventsUsageDescription "$tmp/stage/Kiln.app/Contents/Info.plist"
resign --options runtime --entitlements "$entitlements"; image bad.dmg
refused "NSAppleEventsUsageDescription"

case_ "the check rejects a library from outside the system"
staged
printf 'int helper(void) { return 0; }\n' > "$tmp/helper.c"
cc -arch arm64 -dynamiclib -install_name /opt/homebrew/lib/libhelper.dylib -o "$tmp/libhelper.dylib" "$tmp/helper.c"
printf 'int helper(void); int main(void) { return helper(); }\n' > "$tmp/linked.c"
cc -arch arm64 -mmacosx-version-min=12.0 -o "$tmp/stage/Kiln.app/Contents/MacOS/kiln" "$tmp/linked.c" "$tmp/libhelper.dylib" 2>/dev/null  # warns: newer dylib
resign --options runtime --entitlements "$entitlements"; image bad.dmg
refused "/opt/homebrew/lib/libhelper.dylib"

case_ "the check rejects an executable that needs a newer macOS than the bundle declares"
staged
cc -arch arm64 -mmacosx-version-min=14.0 -o "$tmp/stage/Kiln.app/Contents/MacOS/kiln" "$tmp/kiln.c"
resign --options runtime --entitlements "$entitlements"; image bad.dmg
refused "macOS 14.0"

case_ "the check wants the ticket and Gatekeeper's yes for a distributable image"
fresh
release "$repo/scripts/release-macos.sh"
run STUB_NOT_STAPLED=1 "$repo/scripts/check-macos-release.sh" "$dmg"
expect_status -ne
expect_out "not distributable"
run STUB_SPCTL_REJECT=1 "$repo/scripts/check-macos-release.sh" "$dmg"
expect_status -ne
expect_out "not distributable"
run STUB_SPCTL_STATUS="assessments disabled" "$repo/scripts/check-macos-release.sh" "$dmg"
expect_status -ne
expect_out "Gatekeeper assessments are off"
run "$repo/scripts/check-macos-release.sh" "$dmg"
expect_status -eq
expect_out "distributable"

# ---------------------------------------------------------------------------------------------------

[ "$failures" = 0 ] || { echo "test-release-macos: $failures failure(s)" >&2; exit 1; }
echo "all cases passed"
