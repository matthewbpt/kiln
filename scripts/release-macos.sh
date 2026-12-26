#!/bin/sh
# Builds a Kiln disk image that other Macs will open: target/release/packages/Kiln-<version>-arm64.dmg,
# signed with a Developer ID Application certificate, notarised and stapled, with its .sha256.
#
#   scripts/release-macos.sh                 sign, notarise and check the image
#   scripts/release-macos.sh --publish       …then tag v<version> and draft a GitHub release of it
#   scripts/release-macos.sh --rehearse      no Apple account: ad-hoc signed, not notarised, named
#                                            …-UNNOTARISED.dmg, not for distribution
#   --allow-dirty                            build with uncommitted changes (not with --publish)
#
#   KILN_SIGN_IDENTITY    the certificate's name or SHA-1; needed only if the keychain has several
#   KILN_NOTARY_PROFILE   the `notarytool store-credentials` profile (default kiln-notary)
#
# The one-off Apple setup, and what to do when a release fails: docs/releasing-macos.md.
set -eu

die() { echo "release-macos: $*" >&2; exit 1; }

repo=$(cd "$(dirname "$0")/.." && pwd)
rehearse=
publish=
allow_dirty=
while [ $# -gt 0 ]; do
  case $1 in
    --rehearse) rehearse=1 ;;
    --publish) publish=1 ;;
    --allow-dirty) allow_dirty=1 ;;
    -h|--help) sed -n '2,14p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) die "unknown argument: $1" ;;
  esac
  shift
done
[ -z "$publish" ] || [ -z "$rehearse" ] || die "a rehearsal is never published"
[ -z "$publish" ] || [ -z "$allow_dirty" ] || die "--publish tags the commit it built: no --allow-dirty"

cd "$repo"
target=${CARGO_TARGET_DIR:-$repo/target}
profile=${KILN_NOTARY_PROFILE:-kiln-notary}

# ---- preflight: every problem at once, before the build ------------------------------------------

problems=
problem() { problems="$problems
  - $*"; }
have() { command -v "$1" >/dev/null 2>&1; }

[ "$(uname -s)" = Darwin ] || problem "macOS only"
[ "$(uname -m)" = arm64 ] || problem "needs an Apple silicon (arm64) Mac: the release is arm64 only"
for tool in cargo git codesign hdiutil ditto plutil otool lipo shasum diskutil; do
  have "$tool" || problem "$tool not found"
done

identity=-
if [ -z "$rehearse" ]; then
  have spctl || problem "spctl not found"

  if have security; then
    # "<sha1> <name>" per certificate.
    identities=$(security find-identity -v -p codesigning 2>/dev/null |
      sed -n 's/^ *[0-9]*) \([0-9A-F]\{40\}\) "\(Developer ID Application: .*\)"$/\1 \2/p' | sort -u)
    wanted=${KILN_SIGN_IDENTITY:-Developer ID Application}
    matches=$(printf '%s\n' "$identities" | grep -iF -- "$wanted" || true)
    listed=$(printf '%s\n' "$identities" | sed 's/^/      /')
    case $(printf '%s\n' "$matches" | grep -c . || true) in
      1) identity=${matches%% *} ;;
      0)
        if [ -z "$identities" ]; then
          problem "no Developer ID Application identity in the keychain"
        else
          problem "KILN_SIGN_IDENTITY '$wanted' matches no Developer ID Application identity. Found:
$listed"
        fi ;;
      *) problem "several Developer ID Application identities match: set KILN_SIGN_IDENTITY to one's SHA-1. Found:
$listed" ;;
    esac
  else
    problem "security not found"
  fi

  if have xcrun && xcrun --find notarytool >/dev/null 2>&1 && xcrun --find stapler >/dev/null 2>&1; then
    # Reading the submission history is harmless and fails if the credentials do.
    message=$(xcrun notarytool history --keychain-profile "$profile" 2>&1 >/dev/null) ||
      problem "notary profile '$profile' does not work: $message"
  else
    problem "notarytool and stapler not found (xcode-select --install)"
  fi
fi

# Untracked files too, whatever status.showUntrackedFiles says: cargo would build them in.
changes() { git status --porcelain --untracked-files=normal; }
if ! git rev-parse -q --verify HEAD >/dev/null 2>&1; then
  problem "not a git checkout with a commit"
elif [ -z "$allow_dirty" ] && [ -n "$(changes)" ]; then
  problem "uncommitted changes (commit them, or pass --allow-dirty)"
fi

# kiln-app's version (inherited from the workspace): path+file:///…/kiln-app#0.1.0
version=$(cargo pkgid -p kiln-app 2>/dev/null | sed 's/.*[#@]//') || version=
case $version in
  [0-9]*.[0-9]*.[0-9]*) ;;
  *) problem "could not read kiln-app's version (cargo pkgid -p kiln-app)"; version= ;;
esac
tag=v$version

if [ -n "$publish" ]; then
  if ! have gh; then
    problem "gh not found (brew install gh)"
  elif ! gh auth status >/dev/null 2>&1; then
    problem "gh is not signed in (gh auth login)"
  fi
  if [ -n "$version" ]; then
    if git rev-parse -q --verify "refs/tags/$tag" >/dev/null 2>&1; then
      problem "tag $tag already exists (raise the version in Cargo.toml)"
    fi
    if ! remote_tag=$(git ls-remote --tags origin "refs/tags/$tag" 2>/dev/null); then
      problem "cannot read the tags of origin"
    elif [ -n "$remote_tag" ]; then
      problem "tag $tag already exists on origin (raise the version in Cargo.toml)"
    fi
    # A draft release has no tag yet, so look for it too. --repo: the repository the tag goes to,
    # not whichever one gh would pick among several remotes.
    origin=$(git remote get-url origin 2>/dev/null) || origin=
    if have gh && gh release view "$tag" --repo "$origin" >/dev/null 2>&1; then
      problem "release $tag already exists on GitHub"
    fi
  fi
fi

[ -z "$problems" ] || die "not ready:$problems
See docs/releasing-macos.md."

# ---- build and sign ------------------------------------------------------------------------------

name=Kiln-$version-arm64
timestamp=--timestamp
if [ -n "$rehearse" ]; then
  name=$name-UNNOTARISED
  timestamp=
fi
out=$target/release/packages
work=$target/release/release-macos
mkdir -p "$out"
rm -rf "$work" "$out/$name.dmg" "$out/$name.dmg.sha256"
mkdir -p "$work/dmg"
commit=$(git rev-parse HEAD)

# Only what this run builds: bundle-macos.sh takes $target/release/kiln, so a Cargo setting that
# builds elsewhere (build.target) must fail rather than ship an executable left from before.
rm -f "$target/release/kiln"
CARGO_TARGET_DIR=$target "$repo/scripts/bundle-macos.sh"
if [ -z "$allow_dirty" ]; then
  [ "$(git rev-parse HEAD)" = "$commit" ] && [ -z "$(changes)" ] ||
    die "the checkout changed during the build (an out-of-date Cargo.lock?)"
fi

# bundle-macos.sh's bundle, signed again for release: inside out, never --deep.
app=$work/Kiln.app
ditto "$target/release/Kiln.app" "$app"
find "$app/Contents" -type f -perm -u+x ! -path "$app/Contents/MacOS/kiln" | while IFS= read -r nested; do
  codesign --force --options runtime $timestamp --sign "$identity" "$nested"
done
codesign --force --options runtime $timestamp \
  --entitlements "$repo/assets/macos/Kiln.entitlements" --sign "$identity" "$app"
codesign --verify --strict "$app"

# ---- notarise, image, notarise -------------------------------------------------------------------

# notarise FILE: submit it and wait; anything but Accepted ends the release with Apple's log.
# (The status decides, not notarytool's exit code.)
notarise() {
  echo "notarising $(basename "$1") (usually a few minutes)…"
  result=$work/notary.json
  xcrun notarytool submit "$1" --keychain-profile "$profile" --wait --output-format json > "$result" || true
  status=$(plutil -extract status raw -o - "$result" 2>/dev/null) || status=
  [ "$status" != Accepted ] || return 0
  cat "$result" >&2
  if id=$(plutil -extract id raw -o - "$result" 2>/dev/null); then
    xcrun notarytool log "$id" --keychain-profile "$profile" >&2 || true
  fi
  die "$(basename "$1") was not notarised (status: ${status:-none})"
}

# The app is notarised and stapled on its own first, so that the copy a user drags out of the image
# opens without a network connection.
if [ -z "$rehearse" ]; then
  ditto -c -k --keepParent "$app" "$work/Kiln.zip"
  notarise "$work/Kiln.zip"
  xcrun stapler staple "$app"
fi

ditto "$app" "$work/dmg/Kiln.app"
ln -s /Applications "$work/dmg/Applications"
image=$work/$name.dmg
hdiutil create -quiet -volname Kiln -srcfolder "$work/dmg" -fs HFS+ -format UDZO "$image"
codesign --force $timestamp --sign "$identity" "$image"

if [ -z "$rehearse" ]; then
  notarise "$image"
  xcrun stapler staple "$image"
fi

# Only a checked image reaches packages/.
"$repo/scripts/check-macos-release.sh" ${rehearse:+--rehearsal} "$image"
mv "$image" "$out/$name.dmg"
(cd "$out" && shasum -a 256 "$name.dmg" > "$name.dmg.sha256")
echo "built $out/$name.dmg"
if [ -n "$rehearse" ]; then
  echo "This is a rehearsal: NOT notarised, do not distribute it."
fi

# ---- publish -------------------------------------------------------------------------------------

if [ -n "$publish" ]; then
  notes="Apple silicon, macOS 12 or later. Open the image and drag Kiln to Applications."
  git tag -a "$tag" -m "Kiln $version" "$commit"
  git push origin "refs/tags/$tag" || { git tag -d "$tag"; die "could not push $tag to origin"; }
  gh release create "$tag" "$out/$name.dmg" "$out/$name.dmg.sha256" \
    --repo "$origin" --draft --verify-tag --title "Kiln $version" --notes "$notes" ||
    die "$tag is pushed but the release was not created. Finish by hand:
  gh release create $tag '$out/$name.dmg' '$out/$name.dmg.sha256' --repo '$origin' --draft --verify-tag --title 'Kiln $version' --notes '$notes'"
  echo "drafted release $tag: try its download, then publish it on GitHub"
fi
