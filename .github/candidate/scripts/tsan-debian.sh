#!/bin/sh
# Debian 13 with deb-src enabled. Keep all dependency builds under target.
set -eu
cd "$(dirname "$0")/.."
mkdir -p target
build=$(mktemp -d "$PWD/target/tsan-deps.XXXXXXXX")
export LIBUV_DIR="$build/uv" OPENSSL_DIR="$build/ssl"
(
    cd "$build"
    if [ -n "${TSAN_SOURCES:-}" ]; then
        cp -R "$TSAN_SOURCES"/libuv1-*/ "$TSAN_SOURCES"/openssl-*/ .
    else
        apt-get source libuv1 openssl
    fi
    # Debian's regular libuv closes descriptors via syscall. Its TSan build
    # explicitly tells the runtime about close so it can track fd reuse.
    CC=clang cmake -S libuv1-*/ -B uv-build -DTSAN=ON \
        -DCMAKE_C_FLAGS=-D__SANITIZE_THREAD__=1 -DLIBUV_BUILD_SHARED=OFF \
        -DLIBUV_BUILD_TESTS=OFF -DCMAKE_INSTALL_PREFIX="$LIBUV_DIR" \
        -DCMAKE_INSTALL_LIBDIR=lib
    cmake --build uv-build -j4
    cmake --install uv-build
    nm -u "$LIBUV_DIR/lib/libuv.a" | grep __sanitizer_syscall_pre_impl_close

    cd openssl-*/
    CC=clang ./Configure no-shared no-tests no-docs no-apps -O1 -g1 \
        -fsanitize=thread -fno-omit-frame-pointer --prefix="$OPENSSL_DIR" --libdir=lib
    make -s -j4 build_libs
    mkdir -p "$OPENSSL_DIR/lib"
    cp libssl.a libcrypto.a "$OPENSSL_DIR/lib/"
    ln -s "$PWD/include" "$OPENSSL_DIR/include"
)
sh scripts/sanitize.sh thread
