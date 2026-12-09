#!/bin/sh
# Build libVLC 4 into $REPO/.deps/usr.
# The commit and the meson line below are the build. Do not swap in Autotools.
set -eu

# videolan/vlc master, 2026-12-09.
VLC_COMMIT=112cf6260aecf04b15ca3b5f0b622e4518693d26

ROOT=$(CDPATH= cd -- "$(dirname "$0")/.." && pwd)
PREFIX="$ROOT/.deps/usr"
SRC="$ROOT/.deps/src/vlc"
BUILD="$SRC/build-graft"

mkdir -p "$ROOT/.deps/src"
export PKG_CONFIG_PATH="$PREFIX/lib64/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"

# This host has no ffmpeg-devel and no root install. Build a shared FFmpeg
# into the same prefix so the pinned meson line can enable avcodec.
if ! pkg-config --exists libavcodec libavformat libswscale; then
    FF_COMMIT=n7.1.1
    FF_SRC="$ROOT/.deps/src/ffmpeg"
    if [ ! -x "$FF_SRC/configure" ]; then
        rm -rf "$FF_SRC"
        git clone --depth 1 --branch "$FF_COMMIT" https://github.com/FFmpeg/FFmpeg.git "$FF_SRC"
    fi
    if [ ! -e "$PREFIX/lib64/libavcodec.so" ]; then
        cd "$FF_SRC"
        ASM_FLAG=--disable-x86asm
        if command -v nasm >/dev/null 2>&1; then
            ASM_FLAG=--enable-x86asm
        fi
        ./configure \
            --prefix="$PREFIX" \
            --libdir="$PREFIX/lib64" \
            --enable-shared \
            --disable-static \
            --disable-programs \
            --disable-doc \
            --disable-avdevice \
            --enable-pic \
            "$ASM_FLAG"
        make -j"$(nproc)"
        make install
        cd "$ROOT"
    fi
fi

if [ ! -d "$SRC/.git" ]; then
    git clone --filter=blob:none https://github.com/videolan/vlc.git "$SRC"
fi
git -C "$SRC" fetch --depth 1 origin "$VLC_COMMIT"
git -C "$SRC" checkout --detach "$VLC_COMMIT"

# Confirmed against this commit's meson_options.txt.
# --libdir=lib64 keeps the install on the path build.rs links.
meson setup "$BUILD" "$SRC" \
    --prefix="$PREFIX" \
    --libdir=lib64 \
    --buildtype=release \
    -Dvlc=false \
    -Dtests=disabled \
    -Dnls=disabled \
    -Dqt=disabled \
    -Dskins2=disabled \
    -Dwayland=auto \
    -Dx11=auto \
    -Dxcb=auto \
    -Davcodec=enabled \
    -Davformat=enabled \
    -Dswscale=enabled \
    -Dgles2=disabled \
    -Dlua=disabled \
    -Dupdate-check=disabled \
    -Dvideolan_manager=false \
    -Daddon_manager=false

ninja -C "$BUILD" install

PLUGINS=$(find "$PREFIX" -type d -name plugins | head -n 1)
echo "libvlc plugins: ${PLUGINS:-missing}"
test -e "$PREFIX/lib64/libvlc.so"

# libvlc and the plugins must find the sibling libvlccore and FFmpeg we just
# installed. The system libvlccore.so.9 is VLC 3 and is not this library.
if ! command -v patchelf >/dev/null 2>&1; then
    echo "patchelf is required to set \$ORIGIN on the installed libraries" >&2
    exit 1
fi
for lib in "$PREFIX"/lib64/lib*.so*; do
    if [ -L "$lib" ]; then
        continue
    fi
    case "$lib" in
        *.so|*.so.*) patchelf --set-rpath '$ORIGIN' "$lib" ;;
    esac
done
find "$PREFIX/lib64/vlc/plugins" -type f -name '*.so' -exec patchelf --set-rpath '$ORIGIN/../../..' {} +
