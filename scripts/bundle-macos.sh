#!/bin/sh
# Builds a release Kiln.app (target/release/Kiln.app), ad-hoc signed, and optionally installs it.
#
#   scripts/bundle-macos.sh                     build target/release/Kiln.app
#   scripts/bundle-macos.sh --install           …and copy it to /Applications (quit Kiln first)
#   scripts/bundle-macos.sh --install-dir DIR   …and copy it to DIR instead
#   scripts/bundle-macos.sh --skip-build        reuse target/release/kiln
#
# No notarisation: an ad-hoc signature is enough for a bundle built on this Mac.
set -eu

die() { echo "bundle-macos: $*" >&2; exit 1; }

[ "$(uname -s)" = Darwin ] || die "macOS only"

repo=$(cd "$(dirname "$0")/.." && pwd)
install_dir=
build=1
while [ $# -gt 0 ]; do
  case $1 in
    --install) install_dir=/Applications ;;
    --install-dir) [ $# -ge 2 ] || die "--install-dir needs a directory"; install_dir=$2; shift ;;
    --skip-build) build= ;;
    -h|--help) sed -n '2,9p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) die "unknown argument: $1" ;;
  esac
  shift
done

cd "$repo"
target=${CARGO_TARGET_DIR:-$repo/target}
if [ -n "$build" ]; then
  # Built-in Tailscale (TSN1) is compiled from Go: on when Go (or $KILN_GO) is found.
  features=
  if command -v "${KILN_GO:-go}" >/dev/null 2>&1; then
    features="--features kiln-app/tailscale"
  else
    echo "note: Go not found, so this build has no built-in Tailscale (https://go.dev/dl/)" >&2
  fi
  # Every package is a build of its own, also from the same commit (crates/kiln-build).
  KILN_BUILD_TIME=$(date +%s)
  export KILN_BUILD_TIME
  # shellcheck disable=SC2086
  cargo build --release -p kiln-app --bin kiln $features
fi
exe=$target/release/kiln
[ -x "$exe" ] || die "$exe not found (build it, or drop --skip-build)"

# kiln-app's version (inherited from the workspace): path+file:///…/kiln-app#0.1.0
version=$(cargo pkgid -p kiln-app | sed 's/.*[#@]//')
[ -n "$version" ] || die "could not read kiln-app's version"

app=$target/release/Kiln.app
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$exe" "$app/Contents/MacOS/kiln"
cp assets/AppIcon.icns "$app/Contents/Resources/AppIcon.icns"

# LSMinimumSystemVersion: gpui builds its Metal shaders with -mmacosx-version-min=12.0.
cat > "$app/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleDevelopmentRegion</key>
	<string>en</string>
	<key>CFBundleDisplayName</key>
	<string>Kiln</string>
	<key>CFBundleExecutable</key>
	<string>kiln</string>
	<key>CFBundleIconFile</key>
	<string>AppIcon</string>
	<key>CFBundleIdentifier</key>
	<string>dev.kiln.Kiln</string>
	<key>CFBundleInfoDictionaryVersion</key>
	<string>6.0</string>
	<key>CFBundleName</key>
	<string>Kiln</string>
	<key>CFBundlePackageType</key>
	<string>APPL</string>
	<key>CFBundleShortVersionString</key>
	<string>$version</string>
	<key>CFBundleVersion</key>
	<string>$version</string>
	<key>LSApplicationCategoryType</key>
	<string>public.app-category.developer-tools</string>
	<key>LSMinimumSystemVersion</key>
	<string>12.0</string>
	<key>NSHighResolutionCapable</key>
	<true/>
	<key>NSSupportsAutomaticGraphicsSwitching</key>
	<true/>
</dict>
</plist>
EOF
plutil -lint "$app/Contents/Info.plist" >/dev/null

codesign --force --deep --sign - "$app"
codesign --verify --strict "$app"
echo "built $app ($version)"

if [ -n "$install_dir" ]; then
  [ -d "$install_dir" ] || die "$install_dir is not a directory"
  dest=$install_dir/Kiln.app
  rm -rf "$dest"
  ditto "$app" "$dest"
  echo "installed $dest"
fi
