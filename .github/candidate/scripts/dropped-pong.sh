#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
root=$PWD
engine=$root/libuwebsockets-sys/uWebSockets
src=$engine/uSockets/src
build=$(mktemp -d)
trap 'rm -rf "$build"' EXIT
cd "$build"
flags="-DLIBUS_USE_LIBUV -DLIBUS_NO_SSL -DUWS_WITH_PROXY -funsigned-char -pthread"
"${CC:-cc}" "$@" $flags -I"$src" ${LIBUV_DIR:+-I"$LIBUV_DIR/include"} $(pkg-config --cflags libuv) \
    -c "$src"/*.c "$src/eventing/libuv.c"
"${CXX:-c++}" "$@" $flags -std=c++17 -I"$engine/src" -I"$src" ${LIBUV_DIR:+-L"$LIBUV_DIR/lib"} \
    "$root/scripts/dropped-pong.cpp" ./*.o $(pkg-config --cflags --libs libuv zlib) -o dropped-pong
./dropped-pong
