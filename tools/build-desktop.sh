#!/usr/bin/env bash
#
# Build the Cluster Flock desktop packages for Linux x86_64: a Debian package
# and an AppImage, both from one release build of the `gameflock` binary.
#
# The binary embeds its assets and links only glibc and ALSA; the window
# system, the GPU driver and Bluetooth are opened at run time. So a package is
# the stripped binary, the desktop entry (app/linux) and the launcher icons
# (the Android mipmaps), and no library is bundled. Game data stays in
# $XDG_DATA_HOME/gameflock (~/.local/share/gameflock), as for `cargo run`.
#
# Usage:
#   tools/build-desktop.sh                    # both packages
#   FORMATS=deb tools/build-desktop.sh        # just one: deb or appimage
#
# Outputs (outside the repo):
#   ${OUT:-~/.cache/flock-desktop/out}/gameflock_<version>_amd64.deb
#   ${OUT:-~/.cache/flock-desktop/out}/gameflock_<version>_x86_64.AppImage
#
# Needs cargo; dpkg-deb and dpkg-shlibdeps for the .deb; appimagetool for the
# AppImage (https://github.com/AppImage/appimagetool: on PATH, or name it in
# APPIMAGETOOL; where FUSE is missing, APPIMAGE_EXTRACT_AND_RUN=1 lets its own
# AppImage run).
#
# The packages are not signed. They need a glibc at least as new as the newest
# symbol version the binary requires, which the script prints at the end (2.35
# when built on Ubuntu 24.04: Ubuntu 22.04 and Debian 12 onwards). Weak
# references don't count: Rust's std looks those up at run time and does
# without them, and the loader skips a version only they ask for.
#
# Environment (all optional): FORMATS, OUT, JOBS (default 4), NICE (default
# 10), APPIMAGETOOL, CARGO_TARGET_DIR (default ~/.cache/twangthang-target, the
# target directory tools/build-apk.sh shares with the sibling workspaces).

set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$HERE/.." && pwd)"
BIN=gameflock
APP_ID=org.decented.gameflock
HOMEPAGE=https://github.com/decented/clusterflock
MAINTAINER="decented <261957695+decented@users.noreply.github.com>"

FORMATS="${FORMATS:-deb appimage}"
JOBS="${JOBS:-4}"
NICE="${NICE:-10}"
CACHE="${XDG_CACHE_HOME:-$HOME/.cache}/flock-desktop"
OUT="${OUT:-$CACHE/out}"

WANT_DEB=0
WANT_APPIMAGE=0
for f in $FORMATS; do
    case "$f" in
        deb) WANT_DEB=1 ;;
        appimage) WANT_APPIMAGE=1 ;;
        *) echo "ERROR: FORMATS takes deb and appimage, got '$f'" >&2; exit 1 ;;
    esac
done
[ "$WANT_DEB" = 1 ] || [ "$WANT_APPIMAGE" = 1 ] || { echo "ERROR: FORMATS is empty" >&2; exit 1; }

[ "$(uname -s)" = "Linux" ] && [ "$(uname -m)" = "x86_64" ] || { echo "ERROR: the desktop packages are built on x86_64 Linux" >&2; exit 1; }
command -v cargo >/dev/null || { echo "ERROR: cargo not on PATH" >&2; exit 1; }
for tool in strip objdump; do command -v "$tool" >/dev/null || { echo "ERROR: $tool not on PATH (binutils)" >&2; exit 1; }; done
if [ "$WANT_DEB" = 1 ]; then
    for tool in dpkg-deb dpkg-shlibdeps; do command -v "$tool" >/dev/null || { echo "ERROR: $tool not on PATH (dpkg-dev)" >&2; exit 1; }; done
fi
if [ "$WANT_APPIMAGE" = 1 ]; then
    APPIMAGETOOL="${APPIMAGETOOL:-$(command -v appimagetool || true)}"
    [ -n "$APPIMAGETOOL" ] && [ -x "$APPIMAGETOOL" ] || { echo "ERROR: appimagetool not found (put it on PATH or set APPIMAGETOOL; FORMATS=deb skips the AppImage)" >&2; exit 1; }
fi
case "$OUT" in "$REPO"|"$REPO"/*) echo "ERROR: OUT must be outside the repo (packages are never committed)" >&2; exit 1 ;; esac

VERSION="$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"/\1/p' "$REPO/Cargo.toml" | head -1)"
[ -n "$VERSION" ] || { echo "ERROR: no [workspace.package] version in Cargo.toml" >&2; exit 1; }
SUMMARY="$(sed -n 's/^Comment=//p' "$REPO/app/linux/$APP_ID.desktop")"
[ -n "$SUMMARY" ] || { echo "ERROR: no Comment in app/linux/$APP_ID.desktop" >&2; exit 1; }

mkdir -p "$OUT"
STAGE="$OUT/stage"
rm -rf "$STAGE"
umask 022

# ── 1. Build the binary ─────────────────────────────────────────────────────
# Same strip setting as tools/build-apk.sh, so both share one Cargo cache; the
# copy that ships is stripped below.
echo ">>> [1/4] cargo build (release, version $VERSION)"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/.cache/twangthang-target}"
export CARGO_PROFILE_RELEASE_STRIP=false
( cd "$REPO" && nice -n "$NICE" cargo build --release -p gameflock --bin "$BIN" -j "$JOBS" )
BUILT="$CARGO_TARGET_DIR/release/$BIN"
[ -x "$BUILT" ] || { echo "ERROR: no binary at $BUILT" >&2; exit 1; }

# ── 2. The installed tree, shared by both packages ──────────────────────────
echo ">>> [2/4] staging /usr"
ROOT="$STAGE/root"
install -D -m 755 "$BUILT" "$ROOT/usr/bin/$BIN"
strip "$ROOT/usr/bin/$BIN"
install -D -m 644 "$REPO/app/linux/$APP_ID.desktop" "$ROOT/usr/share/applications/$APP_ID.desktop"
if command -v desktop-file-validate >/dev/null; then
    desktop-file-validate "$ROOT/usr/share/applications/$APP_ID.desktop"
fi
for pair in mdpi:48 hdpi:72 xhdpi:96 xxxhdpi:192; do
    install -D -m 644 "$REPO/app/android/res/mipmap-${pair%%:*}/ic_launcher.png" \
        "$ROOT/usr/share/icons/hicolor/${pair##*:}x${pair##*:}/apps/$APP_ID.png"
done
DOC="$ROOT/usr/share/doc/$BIN"
install -D -m 644 "$REPO/LICENSE" "$DOC/copyright"
install -D -m 644 "$REPO/app/NOTICE" "$DOC/NOTICE"
GLIBC="$(objdump -T "$ROOT/usr/bin/$BIN" | awk '$2 != "w"' | grep -o 'GLIBC_[0-9.]*' | sort -uV | tail -1)"
GLIBC="${GLIBC#GLIBC_}"
[ -n "$GLIBC" ] || { echo "ERROR: no glibc symbol versions in $BIN" >&2; exit 1; }
echo "    $BIN: $(du -h "$ROOT/usr/bin/$BIN" | cut -f1), needs glibc >= $GLIBC"

# ── 3. Debian package ───────────────────────────────────────────────────────
if [ "$WANT_DEB" = 1 ]; then
    echo ">>> [3/4] dpkg-deb"
    DEB_ROOT="$STAGE/deb"
    cp -a "$ROOT" "$DEB_ROOT"
    # Depends from the libraries the binary links. Ubuntu 24.04 renamed
    # libasound2 to libasound2t64; either satisfies it. dpkg-shlibdeps counts
    # the weak glibc references too, so libc6 takes the version found above.
    mkdir -p "$STAGE/shlibs/debian"
    printf 'Source: %s\n\nPackage: %s\nArchitecture: amd64\n' "$BIN" "$BIN" > "$STAGE/shlibs/debian/control"
    DEPENDS="$( cd "$STAGE/shlibs" && dpkg-shlibdeps -O -e "$DEB_ROOT/usr/bin/$BIN" 2>/dev/null | sed -n 's/^shlibs:Depends=//p' )"
    [ -n "$DEPENDS" ] || { echo "ERROR: dpkg-shlibdeps found no dependencies" >&2; exit 1; }
    DEPENDS="$(printf '%s' "$DEPENDS" | sed -E -e 's/libasound2t64( \([^)]*\))?/& | libasound2\1/' -e "s/libc6 \(>= [^)]*\)/libc6 (>= $GLIBC)/")"
    mkdir -p "$DEB_ROOT/DEBIAN"
    cat > "$DEB_ROOT/DEBIAN/control" <<CONTROL
Package: $BIN
Version: $VERSION
Architecture: amd64
Maintainer: $MAINTAINER
Installed-Size: $(du -sk --exclude=DEBIAN "$DEB_ROOT" | cut -f1)
Depends: $DEPENDS
Recommends: libvulkan1 | libgl1, libx11-6 | libwayland-client0, libxkbcommon0
Suggests: bluez
Section: games
Priority: optional
Homepage: $HOMEPAGE
Description: Cluster Flock: $SUMMARY
 Floppy, jockey-less ostriches charge through a farm in a three-lane endless
 runner. Solo is a classic runner. In multiplayer (2-6 players) everyone
 shares one course, and eliminated birds come back as ghosts dropping hay,
 beams, mud and coin lures ahead of the survivors.
 .
 This is the phone game in a portrait window: arrows or WASD and Space.
CONTROL
    ( cd "$DEB_ROOT" && find usr -type f -exec md5sum {} + | sort -k 2 > DEBIAN/md5sums )
    chmod 644 "$DEB_ROOT/DEBIAN/control" "$DEB_ROOT/DEBIAN/md5sums"
    DEB="$OUT/${BIN}_${VERSION}_amd64.deb"
    dpkg-deb --root-owner-group -Zxz --build "$DEB_ROOT" "$DEB" >/dev/null
else
    echo ">>> [3/4] dpkg-deb (skipped)"
fi

# ── 4. AppImage ─────────────────────────────────────────────────────────────
# AppRun is a link to the binary, so arguments, the environment and stdin
# (JOYSTICK_PIPE=1) reach the game untouched.
if [ "$WANT_APPIMAGE" = 1 ]; then
    echo ">>> [4/4] appimagetool"
    APPDIR="$STAGE/$BIN.AppDir"
    mkdir -p "$APPDIR"
    cp -a "$ROOT/usr" "$APPDIR/usr"
    ln -s "usr/bin/$BIN" "$APPDIR/AppRun"
    ln -s "usr/share/applications/$APP_ID.desktop" "$APPDIR/$APP_ID.desktop"
    ln -s "usr/share/icons/hicolor/192x192/apps/$APP_ID.png" "$APPDIR/$APP_ID.png"
    ln -s "$APP_ID.png" "$APPDIR/.DirIcon"
    APPIMAGE="$OUT/${BIN}_${VERSION}_x86_64.AppImage"
    rm -f "$APPIMAGE"
    ARCH=x86_64 "$APPIMAGETOOL" --no-appstream "$APPDIR" "$APPIMAGE"
    chmod 755 "$APPIMAGE"
else
    echo ">>> [4/4] appimagetool (skipped)"
fi

rm -rf "$STAGE"

echo
[ "$WANT_DEB" = 1 ] && echo "BUILT: $DEB ($(du -h "$DEB" | cut -f1))"
[ "$WANT_APPIMAGE" = 1 ] && echo "BUILT: $APPIMAGE ($(du -h "$APPIMAGE" | cut -f1))"
echo "needs glibc >= $GLIBC"
echo
[ "$WANT_DEB" = 1 ] && echo "  sudo apt install $DEB"
[ "$WANT_APPIMAGE" = 1 ] && echo "  $APPIMAGE"
exit 0
