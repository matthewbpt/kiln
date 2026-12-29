#!/bin/sh
# Builds Linux packages of Kiln: a .deb and an AppImage, in target/release/packages/.
#
#   scripts/package-linux.sh                 build both
#   scripts/package-linux.sh --deb           only the .deb
#   scripts/package-linux.sh --appimage      only the AppImage
#   scripts/package-linux.sh --skip-build    reuse target/release/kiln and kiln-server
#
# Both ship `kiln` (the desktop app) and `kiln-server` beside it, which the app starts (from an
# AppImage it starts a copy, in the Kiln home), kiln.desktop and the hicolor icons. Needs dpkg-deb
# and dpkg-shlibdeps (.deb), mksquashfs (AppImage) and curl the first time, to fetch AppImage's
# static type2 runtime (pinned, checked against its sha256, cached under target/). Respects
# CARGO_TARGET_DIR.
set -eu

die() { echo "package-linux: $*" >&2; exit 1; }

[ "$(uname -s)" = Linux ] || die "Linux only"

repo=$(cd "$(dirname "$0")/.." && pwd)
want_deb=1
want_appimage=1
build=1
while [ $# -gt 0 ]; do
  case $1 in
    --deb) want_appimage= ;;
    --appimage) want_deb= ;;
    --skip-build) build= ;;
    -h|--help) sed -n '2,13p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) die "unknown argument: $1" ;;
  esac
  shift
done
[ -n "$want_deb$want_appimage" ] || die "--deb and --appimage together mean both: pass neither"

need() { command -v "$1" >/dev/null 2>&1 || die "$1 not found ($2)"; }
[ -z "$want_deb" ] || { need dpkg-deb "apt install dpkg-dev"; need dpkg-shlibdeps "apt install dpkg-dev"; }
[ -z "$want_appimage" ] || need mksquashfs "apt install squashfs-tools"

cd "$repo"
target=${CARGO_TARGET_DIR:-$repo/target}
if [ -n "$build" ]; then
  # Built-in Tailscale (TSN1) is compiled from Go: on when Go (or $KILN_GO) is found.
  features=
  if command -v "${KILN_GO:-go}" >/dev/null 2>&1; then
    features="--features kiln-app/tailscale,kiln-server/tailscale"
  else
    echo "note: Go not found, so this build has no built-in Tailscale (https://go.dev/dl/)" >&2
  fi
  # Every package is a build of its own, also from the same commit (crates/kiln-build).
  KILN_BUILD_TIME=$(date +%s)
  export KILN_BUILD_TIME
  # shellcheck disable=SC2086
  cargo build --release -p kiln-app --bin kiln -p kiln-server --bin kiln-server $features
fi
for bin in kiln kiln-server; do
  [ -x "$target/release/$bin" ] || die "$target/release/$bin not found (build it, or drop --skip-build)"
done

# kiln-app's version (inherited from the workspace): path+file:///…/kiln-app#0.1.0
version=$(cargo pkgid -p kiln-app | sed 's/.*[#@]//')
[ -n "$version" ] || die "could not read kiln-app's version"

case $(uname -m) in
  x86_64) deb_arch=amd64 appimage_arch=x86_64
    runtime_sha=2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d ;;
  aarch64) deb_arch=arm64 appimage_arch=aarch64
    runtime_sha=00cbdfcf917cc6c0ff6d3347d59e0ca1f7f45a6df1a428a0d6d8a78664d87444 ;;
  *) die "unsupported architecture $(uname -m)" ;;
esac

out=$target/release/packages
work=$target/release/package-linux
rm -rf "$work"
mkdir -p "$out" "$work"

# The installed tree under a prefix (/usr for the .deb and the AppImage alike). libghostty-vt is
# linked statically, so the two binaries are all there is to ship besides the desktop files.
stage() { # stage ROOT
  root=$1
  mkdir -p "$root/usr/bin" "$root/usr/share/applications" "$root/usr/share/metainfo" \
    "$root/usr/share/icons/hicolor/scalable/apps" "$root/usr/share/doc/kiln"
  install -m 0755 "$target/release/kiln" "$target/release/kiln-server" "$root/usr/bin/"
  strip --strip-unneeded "$root/usr/bin/kiln" "$root/usr/bin/kiln-server"
  install -m 0644 assets/kiln.desktop "$root/usr/share/applications/kiln.desktop"
  for dir in assets/hicolor/*x*; do
    size=$(basename "$dir")
    mkdir -p "$root/usr/share/icons/hicolor/$size/apps"
    install -m 0644 "$dir/apps/kiln.png" "$root/usr/share/icons/hicolor/$size/apps/kiln.png"
  done
  install -m 0644 assets/icon.svg "$root/usr/share/icons/hicolor/scalable/apps/kiln.svg"
  install -m 0644 assets/linux/dev.kiln.Kiln.metainfo.xml "$root/usr/share/metainfo/"
  cat > "$root/usr/share/doc/kiln/copyright" <<EOF
Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/
Upstream-Name: kiln

Files: *
License: MIT
EOF
}

if [ -n "$want_deb" ]; then
  root=$work/deb
  stage "$root"

  # Shared libraries the binaries link (libghostty-vt is static), as Debian package names with
  # minimum versions. gpui also dlopens libvulkan.so.1 (wgpu) and libwayland-client.so.0, which
  # ldd can't see: those are added by hand (seen in /proc/<pid>/maps under Wayland and X11). wgpu
  # also probes EGL for its GL fallback, so Mesa's EGL and Vulkan drivers are recommended.
  shlib=$work/shlibdeps
  mkdir -p "$shlib/debian"
  printf 'Source: kiln\n\nPackage: kiln\nArchitecture: any\n' > "$shlib/debian/control"
  linked=$(cd "$shlib" && dpkg-shlibdeps -O -e"$root/usr/bin/kiln" -e"$root/usr/bin/kiln-server" 2>/dev/null |
    sed -n 's/^shlibs:Depends=//p')
  [ -n "$linked" ] || die "dpkg-shlibdeps found no dependencies"
  depends="$linked, libvulkan1, libwayland-client0"

  installed_size=$(du -sk "$root/usr" | cut -f1)
  mkdir -p "$root/DEBIAN"
  cat > "$root/DEBIAN/control" <<EOF
Package: kiln
Version: $version
Architecture: $deb_arch
Maintainer: matthewbpt <matthewbpt@users.noreply.github.com>
Installed-Size: $installed_size
Depends: $depends
Recommends: git, xdg-utils, libegl1, mesa-vulkan-drivers
Suggests: chromium | google-chrome-stable
Section: devel
Priority: optional
Homepage: https://github.com/matthewbpt/kiln
Description: Desktop GUI for coding agents
 Kiln runs and orchestrates coding agents (Claude Code, Codex, Antigravity)
 in a native desktop app with terminals, worktrees and diffs. It is
 wire-compatible with T3 Code: the T3 Code mobile app and T3 environments
 can connect to it. Ships the desktop app (kiln) and the headless server
 (kiln-server).
EOF
  # No maintainer scripts: the icon cache and desktop database are refreshed by the dpkg triggers
  # of hicolor-icon-theme and desktop-file-utils.

  deb=$out/kiln_${version}_$deb_arch.deb
  rm -f "$deb"
  dpkg-deb --root-owner-group -Zxz --build "$root" "$deb" >/dev/null
  echo "built $deb"
fi

if [ -n "$want_appimage" ]; then
  runtime=$target/appimage-runtime-20251108-$appimage_arch
  if ! echo "$runtime_sha  $runtime" | sha256sum -c --status >/dev/null 2>&1; then
    command -v curl >/dev/null 2>&1 || die "curl not found (needed once for the AppImage runtime)"
    curl -fsSL -o "$runtime.part" \
      "https://github.com/AppImage/type2-runtime/releases/download/20251108/runtime-$appimage_arch"
    echo "$runtime_sha  $runtime.part" | sha256sum -c --status ||
      { rm -f "$runtime.part"; die "AppImage runtime checksum mismatch"; }
    mv "$runtime.part" "$runtime"
  fi

  appdir=$work/Kiln.AppDir
  stage "$appdir"
  # The AppDir root carries the entry, its icon and AppRun, as appimagetool lays it out. The
  # Exec line stays `kiln`: AppRun puts usr/bin first on PATH.
  cp assets/kiln.desktop "$appdir/kiln.desktop"
  cp assets/hicolor/256x256/apps/kiln.png "$appdir/kiln.png"
  ln -s kiln.png "$appdir/.DirIcon"
  cat > "$appdir/AppRun" <<'EOF'
#!/bin/sh
here=$(dirname "$(readlink -f "$0")")
PATH=$here/usr/bin:$PATH
export PATH
exec "$here/usr/bin/kiln" "$@"
EOF
  chmod 0755 "$appdir/AppRun"

  appimage=$out/Kiln-$version-$appimage_arch.AppImage
  rm -f "$appimage" "$work/squashfs"
  mksquashfs "$appdir" "$work/squashfs" -root-owned -noappend -comp zstd -quiet >/dev/null
  cat "$runtime" "$work/squashfs" > "$appimage"
  chmod 0755 "$appimage"
  echo "built $appimage"
fi
