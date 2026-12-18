#!/bin/sh
# Requires nightly Rust with rust-src, Clang and the workspace native dependencies.
set -eu
cd "$(dirname "$0")/.."
mode=${1:-address}
case "$mode" in
    address) export ASAN_OPTIONS=detect_leaks=1:halt_on_error=1 ;;
    thread) export TSAN_OPTIONS=halt_on_error=1 ;;
    undefined|adapter) export UBSAN_OPTIONS=halt_on_error=1:print_stacktrace=1 ;;
    *) echo "usage: sh scripts/sanitize.sh [address|thread|undefined|adapter]" >&2; exit 2 ;;
esac
host=$(rustc -vV | sed -n 's/^host: //p')
suffix=$(printf '%s' "$host" | tr - _)
export CC=clang CXX=clang++
flags="-fsanitize=$mode -fno-omit-frame-pointer"
if [ "$mode" = adapter ]; then
    # Only instrument the two C++ translation units owned by libuwebsockets-sys.
    export "CXX_$suffix=$PWD/scripts/adapter-ubsan.sh"
else
    export "CFLAGS_$suffix=$flags" "CXXFLAGS_$suffix=$flags"
fi
export RUSTFLAGS="-Zsanitizer=$mode" CARGO_INCREMENTAL=0 CARGO_PROFILE_TEST_DEBUG=1
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}/sanitize-$mode"
if [ "$mode" = undefined ] || [ "$mode" = adapter ]; then
    # UBSan instruments native translation units only.
    export RUSTFLAGS="-Clinker=clang++ -Clink-arg=-fsanitize=undefined"
    # rustc passes -nodefaultlibs, suppressing Apple's automatic UBSan runtime.
    case "$host" in
        *-apple-darwin)
            runtime=$(clang++ -print-resource-dir)/lib/darwin
            export RUSTFLAGS="$RUSTFLAGS -Clink-arg=$runtime/libclang_rt.ubsan_osx_dynamic.dylib -Clink-arg=-Wl,-rpath,$runtime"
            ;;
    esac
fi
if [ "$host" = aarch64-unknown-linux-gnu ] && [ "$mode" = thread ]; then
    # TSan needs atomic operations before its own tracing is initialized.
    # Use libgcc's strong definitions instead of Rust's traced weak helpers.
    mkdir -p "$CARGO_TARGET_DIR"
    libgcc=$(gcc -print-libgcc-file-name)
    set -- $(nm -g --defined-only "$libgcc" 2>/dev/null |
        awk '$2 == "T" && $3 ~ /^__aarch64_(cas|swp|ldadd|ldclr|ldeor|ldset)[0-9]/ {print "-Wl,-u," $3}')
    test "$#" -gt 0
    gcc -nostdlib -r "$@" "$libgcc" -o "$CARGO_TARGET_DIR/atomics.o"
    export RUSTFLAGS="$RUSTFLAGS -Clink-arg=$CARGO_TARGET_DIR/atomics.o"
fi
# The dropped callback is only exposed by the C++ engine.
case "$mode" in
    address|thread|undefined) sh scripts/dropped-pong.sh $flags ;;
esac
for features in default plain; do
    set --
    if [ "$features" = plain ]; then
        set -- --no-default-features --features vendored
    fi
    echo "Testing $host with $mode sanitizer ($features)"
    if [ "$mode" = undefined ] || [ "$mode" = adapter ]; then
        cargo test --workspace --tests --locked --target "$host" "$@"
        continue
    fi
    # Inline compiler builtins to keep ASan startup out of instrumented core helpers.
    cargo test --config profile.test.package.compiler_builtins.opt-level=3 \
        -Zbuild-std --workspace --tests --locked --target "$host" "$@"
done
