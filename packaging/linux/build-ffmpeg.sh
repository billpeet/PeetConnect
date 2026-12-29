#!/bin/sh
# Builds the FFmpeg that the Linux download brings along: only what PeetConnect uses, under the
# LGPL (no x264), as shared libraries.
#
#   packaging/linux/build-ffmpeg.sh PREFIX
#
# Afterwards build with PKG_CONFIG_PATH=PREFIX/lib/pkgconfig. The source goes to PREFIX/source,
# to be published with every release that has these libraries.
set -eu

prefix=${1:?usage: build-ffmpeg.sh PREFIX}
version=8.1.4
sha256=8155bdaf6640bfcec206d543a152832d1737a225eb64edf7d9e4f912f0f04bac
# The headers decide the oldest NVIDIA driver that works; 12.1 takes 530 and later.
nv_version=12.1.14.1
nv_sha256=043e46265517855f13bcb98b3a225b2761b2a83983b1645fa1d05876f1c3a781

mkdir -p "$prefix/source"
prefix=$(cd "$prefix" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

fetch() { # URL SHA256 FILE
    [ -e "$3" ] || curl -fsSL --retry 3 -o "$3" "$1"
    echo "$2  $3" | sha256sum -c --quiet -
}
source=$prefix/source/ffmpeg-$version.tar.xz
fetch "https://ffmpeg.org/releases/ffmpeg-$version.tar.xz" $sha256 "$source"
fetch "https://github.com/FFmpeg/nv-codec-headers/releases/download/n$nv_version/nv-codec-headers-$nv_version.tar.gz" \
    $nv_sha256 "$work/nv.tar.gz"

mkdir "$work/nv" "$work/ffmpeg"
tar -xf "$work/nv.tar.gz" -C "$work/nv" --strip-components=1
make -C "$work/nv" -s install PREFIX="$work/headers"
tar -xf "$source" -C "$work/ffmpeg" --strip-components=1

cd "$work/ffmpeg"
export PKG_CONFIG_PATH="$work/headers/lib/pkgconfig:${PKG_CONFIG_PATH:-}"
./configure --prefix="$prefix" --enable-shared --disable-static --enable-pic \
    --disable-autodetect --disable-everything --disable-programs --disable-doc --disable-network \
    --disable-avdevice --disable-avfilter --disable-avformat --disable-swresample --disable-debug \
    --enable-pthreads --enable-ffnvcodec --enable-nvenc --enable-nvdec --enable-cuvid \
    --enable-vaapi --enable-libdrm \
    --enable-encoder=h264_nvenc,h264_vaapi --enable-decoder=h264 --enable-parser=h264 \
    --enable-hwaccel=h264_nvdec,h264_vaapi
make -j"$(nproc)" -s
make -s install
# The libraries find each other wherever the folder ends up.
for library in "$prefix"/lib/lib*.so; do
    patchelf --set-rpath '$ORIGIN' "$(readlink -f "$library")"
done
cp COPYING.LGPLv2.1 "$prefix/"
