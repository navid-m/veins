#!/bin/sh
# Build the native hot-path objects and combine them for spectre -link-obj.
set -e

out="${1:-.sxb/native}"
arch_arg="${2:-auto}"
cc="${CC:-cc}"
mkdir -p "$out"

crypto="src/crypto"
b3="$crypto/blake3"

# Locate OpenSSL. Homebrew installs it keg-only on macOS, so neither the
# headers nor the static archives are in the default compiler search paths.
# An explicit OPENSSL_PREFIX always wins; otherwise ask brew/pkg-config.
openssl_prefix="${OPENSSL_PREFIX:-}"
if [ -z "$openssl_prefix" ] && [ "$(uname -s)" = "Darwin" ] &&
    command -v brew >/dev/null 2>&1; then
    for formula in openssl@3 openssl; do
        candidate=$(brew --prefix "$formula" 2>/dev/null || true)
        if [ -n "$candidate" ] && [ -d "$candidate/include/openssl" ]; then
            openssl_prefix=$candidate
            break
        fi
    done
fi
if [ -z "$openssl_prefix" ] && command -v pkg-config >/dev/null 2>&1; then
    candidate=$(pkg-config --variable=prefix openssl 2>/dev/null || true)
    if [ -n "$candidate" ] && [ -d "$candidate/include/openssl" ]; then
        openssl_prefix=$candidate
    fi
fi
openssl_cflags=""
if [ -n "$openssl_prefix" ] && [ -d "$openssl_prefix/include" ]; then
    openssl_cflags="-I$openssl_prefix/include"
fi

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
# shellcheck disable=SC2086
"$cc" -O3 $openssl_cflags -c "$crypto/openssl_c.c" -o "$out/openssl_c.o"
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
#
# Debian/Ubuntu build libcrypto.a with the JITTER entropy source enabled, so
# the archive contains undefined jent_* references. Spectre emits link flags
# before the native object, which means a plain `link "-ljitterentropy"` in the
# source is searched too early (and is dropped under --as-needed). Embed the
# jitter archive into the relocatable object instead, where ordering no longer
# matters.
ssl_a=""
crypto_a=""
if [ -n "$openssl_prefix" ]; then
    if [ -f "$openssl_prefix/lib/libssl.a" ]; then
        ssl_a="$openssl_prefix/lib/libssl.a"
    fi
    if [ -f "$openssl_prefix/lib/libcrypto.a" ]; then
        crypto_a="$openssl_prefix/lib/libcrypto.a"
    fi
fi
if [ -z "$ssl_a" ]; then
    ssl_a=$("$cc" -print-file-name=libssl.a)
fi
if [ -z "$crypto_a" ]; then
    crypto_a=$("$cc" -print-file-name=libcrypto.a)
fi
jit_a=$("$cc" -print-file-name=libjitterentropy.a)
if [ ! -f "$jit_a" ]; then
    for cand in /usr/lib/*/libjitterentropy.a /usr/lib/libjitterentropy.a \
                /usr/local/lib/libjitterentropy.a \
                /usr/local/lib/*/libjitterentropy.a; do
        if [ -f "$cand" ]; then
            jit_a=$cand
            break
        fi
    done
fi
if [ -f "$ssl_a" ] && [ -f "$crypto_a" ]; then
    if [ "$(uname -s)" = "Darwin" ]; then
        # ld64 has no --start-group/--whole-archive. A plain relocatable link
        # pulls only the archive members needed by openssl_c.o, which keeps the
        # binary independent of the keg-only Homebrew dylibs.
        "$cc" -r "$out/openssl_c.o" "$ssl_a" "$crypto_a" \
            -o "$out/openssl_embed.o"
    else
        # GNU ld: resolve the OpenSSL archive dependencies in one group. This
        # pulls only referenced members instead of every object in libcrypto.a.
        if [ -f "$jit_a" ]; then
            "$cc" -r "$out/openssl_c.o" -Wl,--start-group \
                "$ssl_a" "$crypto_a" "$jit_a" -Wl,--end-group \
                -o "$out/openssl_embed.o"
        else
            "$cc" -r "$out/openssl_c.o" -Wl,--start-group \
                "$ssl_a" "$crypto_a" -Wl,--end-group \
                -o "$out/openssl_embed.o"
        fi
        if command -v nm >/dev/null 2>&1 &&
            nm -u "$out/openssl_embed.o" 2>/dev/null | grep -q 'jent_'; then
            echo "build-native.sh: libcrypto.a needs libjitterentropy; install libjitterentropy3-dev (Debian/Ubuntu) or libjitterentropy-devel (Fedora)" >&2
            exit 1
        fi
    fi
    objects="$objects $out/openssl_embed.o"
else
    echo "build-native.sh: OpenSSL static libraries not found under ${openssl_prefix:-the compiler search path}; TLS will fail to link" >&2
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
