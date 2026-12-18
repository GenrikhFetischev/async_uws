#!/bin/sh
set -eu
for arg do
    case "$arg" in
        native/adapter.cpp|*/native/adapter.cpp|native/capi/libuwebsockets.cpp|*/native/capi/libuwebsockets.cpp)
            exec clang++ -fsanitize=undefined -fno-omit-frame-pointer "$@" ;;
    esac
done
exec clang++ "$@"
