#!/bin/sh
# Build the native hot-path objects and combine them for spectre -link-obj.
set -e

out="${1:-.sxb/native}"
arch_arg="${2:-auto}"
cc="${CC:-cc}"
mkdir -p "$out"

crypto="src/crypto"
b3="$crypto/blake3"

# sx.mod passes the target architecture; fall back to the compiler's target so
# the script also works standalone.
target="$arch_arg"
if [ "$target" = "auto" ] || [ -z "$target" ]; then
    target="${TARGET:-$("$cc" -dumpmachine 2>/dev/null || uname -m)}"
fi
case "$target" in
    arm64*|aarch64*) arch=arm64 ;;
    x86_64*|amd64*)  arch=x86_64 ;;
    i?86*)           arch=x86 ;;
    *)               arch=unknown ;;
esac

"$cc" -O3 -c "$crypto/blake3_c.c" -o "$out/blake3_c.o"
"$cc" -O3 -c "$crypto/openssl_c.c" -o "$out/openssl_c.o"
"$cc" -O3 -c "$b3/blake3.c" -o "$out/blake3_impl.o"
"$cc" -O3 -c "$b3/blake3_dispatch.c" -o "$out/blake3_dispatch.o"
"$cc" -O3 -c "$b3/blake3_portable.c" -o "$out/blake3_portable.o"

objects="
    $out/blake3_c.o
    $out/blake3_impl.o
    $out/blake3_dispatch.o
    $out/blake3_portable.o
"

# Link the OpenSSL static libraries into the native object so that the final
# link does not depend on library ordering.
ssl_a=$("$cc" -print-file-name=libssl.a)
crypto_a=$("$cc" -print-file-name=libcrypto.a)
if [ -f "$ssl_a" ] && [ -f "$crypto_a" ]; then
    "$cc" -r "$out/openssl_c.o" -Wl,--whole-archive "$ssl_a" "$crypto_a" \
        -Wl,--no-whole-archive -o "$out/openssl_embed.o"
    objects="$objects $out/openssl_embed.o"
else
    echo "build-native.sh: OpenSSL static libraries not found; TLS will fail to link" >&2
    objects="$objects $out/openssl_c.o"
fi

case "$arch" in
    arm64)
        # NEON is mandatory on AArch64, so no extra flags are needed.
        "$cc" -O3 -c "$b3/blake3_neon.c" -o "$out/blake3_neon.o"
        objects="$objects $out/blake3_neon.o"
        ;;
    x86_64|x86)
        "$cc" -O3 -msse2 -c "$b3/blake3_sse2.c" -o "$out/blake3_sse2.o"
        "$cc" -O3 -msse4.1 -c "$b3/blake3_sse41.c" -o "$out/blake3_sse41.o"
        "$cc" -O3 -mavx2 -c "$b3/blake3_avx2.c" -o "$out/blake3_avx2.o"
        "$cc" -O3 -mavx512f -mavx512vl -c "$b3/blake3_avx512.c" -o "$out/blake3_avx512.o"
        objects="$objects
            $out/blake3_sse2.o
            $out/blake3_sse41.o
            $out/blake3_avx2.o
            $out/blake3_avx512.o
        "
        ;;
    *)
        echo "build-native.sh: unknown target '$target'; building portable BLAKE3 only" >&2
        ;;
esac

"$cc" -O3 -c "src/chunking/fastcdc_c.c" -o "$out/fastcdc_c.o"
objects="$objects $out/fastcdc_c.o"

# shellcheck disable=SC2086
"$cc" -r $objects -o "$out/veins_native.o"
