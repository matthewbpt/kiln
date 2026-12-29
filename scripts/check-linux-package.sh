#!/bin/sh
# Inspects the packages scripts/package-linux.sh built. Exits non-zero on the first failure.
#
#   scripts/check-linux-package.sh                  check target/release/packages/*.deb and *.AppImage
#   scripts/check-linux-package.sh FILE...          check these .deb / .AppImage files
#
# Checks: control fields, the files shipped (binaries, kiln.desktop, every hicolor icon, metainfo),
# that the desktop entry validates and ties to the window's app id, that the AppImage is an ELF
# runtime followed by a squashfs holding the same tree plus AppRun, that `ldd` resolves every
# library the binaries link, and that kiln-server works (check-server-program.sh). Needs dpkg-deb, desktop-file-validate,
# appstreamcli (optional) and unsquashfs (AppImage).
set -eu

fail() { echo "check-linux-package: FAIL: $*" >&2; exit 1; }
ok() { echo "  ok: $*"; }

repo=$(cd "$(dirname "$0")/.." && pwd)
target=${CARGO_TARGET_DIR:-$repo/target}
if [ $# -eq 0 ]; then
  for file in "$target"/release/packages/*.deb "$target"/release/packages/*.AppImage; do
    [ -e "$file" ] && set -- "$@" "$file"
  done
fi

sizes="16x16 24x24 32x32 48x48 64x64 128x128 256x256 512x512"
app_id=$(sed -n 's/^pub const APP_ID: &str = "\(.*\)";$/\1/p' "$repo/crates/kiln-app/src/icon.rs")
[ -n "$app_id" ] || fail "could not read APP_ID from crates/kiln-app/src/icon.rs"

# check_tree ROOT: the installed files, under ROOT/usr.
check_tree() {
  root=$1
  for bin in kiln kiln-server; do
    [ -x "$root/usr/bin/$bin" ] || fail "usr/bin/$bin missing or not executable"
    if ldd "$root/usr/bin/$bin" | grep -q 'not found'; then
      fail "usr/bin/$bin has unresolved libraries: $(ldd "$root/usr/bin/$bin" | grep 'not found')"
    fi
    ! ldd "$root/usr/bin/$bin" | grep -q ghostty || fail "$bin links libghostty dynamically"
  done
  ok "kiln and kiln-server present; every linked library resolves; libghostty-vt is static"
  "$repo/scripts/check-server-program.sh" "$root/usr/bin/kiln" "$root/usr/bin/kiln-server" || exit 1

  desktop=$root/usr/share/applications/$app_id.desktop
  [ -f "$desktop" ] || fail "usr/share/applications/$app_id.desktop missing"
  desktop-file-validate "$desktop" || fail "desktop-file-validate rejected $app_id.desktop"
  for line in "Exec=kiln" "Icon=$app_id" "StartupWMClass=$app_id" "Type=Application"; do
    grep -qx "$line" "$desktop" || fail "$app_id.desktop lacks $line"
  done
  grep -q '^Categories=.*Development;' "$desktop" || fail "$app_id.desktop is not in Development"
  ok "$app_id.desktop validates (Exec=kiln, Icon/StartupWMClass=$app_id = the window app id)"

  for size in $sizes; do
    png=$root/usr/share/icons/hicolor/$size/apps/$app_id.png
    [ -f "$png" ] || fail "icon $size missing"
    file "$png" | grep -q "PNG image data, ${size%x*} x ${size#*x}" || fail "icon $size is not a ${size} PNG"
  done
  [ -f "$root/usr/share/icons/hicolor/scalable/apps/$app_id.svg" ] || fail "scalable icon missing"
  ok "hicolor icons $sizes and scalable"

  metainfo=$root/usr/share/metainfo/dev.kiln.Kiln.metainfo.xml
  [ -f "$metainfo" ] || fail "metainfo missing"
  if command -v appstreamcli >/dev/null 2>&1; then
    appstreamcli validate --no-net --pedantic "$metainfo" >/dev/null 2>&1 ||
      appstreamcli validate --no-net "$metainfo" >&2 || fail "metainfo does not validate"
    ok "metainfo validates"
  fi
}

check_deb() {
  deb=$1
  echo "$deb"
  for field in Package Version Architecture Maintainer Depends Description Section Installed-Size; do
    [ -n "$(dpkg-deb -f "$deb" "$field")" ] || fail "control lacks $field"
  done
  [ "$(dpkg-deb -f "$deb" Package)" = kiln ] || fail "Package is not kiln"
  arch=$(dpkg-deb -f "$deb" Architecture)
  [ "$arch" = "$(dpkg --print-architecture)" ] || fail "Architecture $arch is not this machine's"
  depends=$(dpkg-deb -f "$deb" Depends)
  for dep in libc6 libvulkan1 libxkbcommon0 libwayland-client0; do
    echo "$depends" | grep -Eq "(^|, )$dep( |,|$)" || fail "Depends lacks $dep: $depends"
  done
  ok "control: $(dpkg-deb -f "$deb" Package) $(dpkg-deb -f "$deb" Version) $arch, depends on libc6, xkbcommon, the Vulkan loader and Wayland"

  # Owned by root, nothing outside /usr, no world-writable files.
  bad=$(dpkg-deb -c "$deb" | awk '$2 != "root/root" || $1 ~ /^.......w/ { print $6 }')
  [ -z "$bad" ] || fail "files not root-owned or world-writable: $bad"
  outside=$(dpkg-deb -c "$deb" | awk '{ print $6 }' | grep -v '^\./$' | grep -v '^\./usr/' || true)
  [ -z "$outside" ] || fail "files outside /usr: $outside"
  ok "root-owned, all under /usr"

  tmp=$(mktemp -d)
  dpkg-deb -x "$deb" "$tmp"
  check_tree "$tmp"
  rm -rf "$tmp"
}

check_appimage() {
  image=$1
  echo "$image"
  [ -x "$image" ] || fail "not executable"
  file "$image" | grep -q 'ELF 64-bit' || fail "does not start with an ELF runtime"
  command -v unsquashfs >/dev/null 2>&1 || fail "unsquashfs not found (apt install squashfs-tools)"
  offset=$("$image" --appimage-offset) || fail "--appimage-offset failed"
  tmp=$(mktemp -d)
  unsquashfs -q -o "$offset" -d "$tmp/root" "$image" >/dev/null || fail "no squashfs after the runtime"
  ok "type2 runtime + squashfs at offset $offset"
  [ -x "$tmp/root/AppRun" ] || fail "AppRun missing"
  [ -f "$tmp/root/$app_id.desktop" ] && [ -f "$tmp/root/$app_id.png" ] && [ -e "$tmp/root/.DirIcon" ] ||
    fail "AppDir root lacks $app_id.desktop, $app_id.png or .DirIcon"
  ok "AppRun, $app_id.desktop, $app_id.png and .DirIcon at the root"
  check_tree "$tmp/root"
  rm -rf "$tmp"
}

[ $# -gt 0 ] || fail "no packages found (run scripts/package-linux.sh first)"
for file in "$@"; do
  case $file in
    *.deb) check_deb "$file" ;;
    *.AppImage) check_appimage "$file" ;;
    *) fail "$file is neither a .deb nor an .AppImage" ;;
  esac
done
echo "all checks passed"
