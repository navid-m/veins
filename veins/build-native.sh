#!/bin/sh
# Build the native hot-path objects and combine them for spectre -link-obj.
set -e

out="${1:-.sxb/linux.x86_64}"
cc="${CC:-cc}"
mkdir -p "$out"

crypto="src/crypto"
b3="$crypto/blake3"

"$cc" -O3 -c "$crypto/blake3_c.c" -o "$out/blake3_c.o"
"$cc" -O3 -c "$b3/blake3.c" -o "$out/blake3_impl.o"
"$cc" -O3 -c "$b3/blake3_dispatch.c" -o "$out/blake3_dispatch.o"
"$cc" -O3 -c "$b3/blake3_portable.c" -o "$out/blake3_portable.o"
"$cc" -O3 -msse2 -c "$b3/blake3_sse2.c" -o "$out/blake3_sse2.o"
"$cc" -O3 -msse4.1 -c "$b3/blake3_sse41.c" -o "$out/blake3_sse41.o"
"$cc" -O3 -mavx2 -c "$b3/blake3_avx2.c" -o "$out/blake3_avx2.o"
"$cc" -O3 -mavx512f -mavx512vl -c "$b3/blake3_avx512.c" -o "$out/blake3_avx512.o"
"$cc" -O3 -c "src/chunking/fastcdc_c.c" -o "$out/fastcdc_c.o"

"$cc" -r \
    "$out/blake3_c.o" \
    "$out/blake3_impl.o" \
    "$out/blake3_dispatch.o" \
    "$out/blake3_portable.o" \
    "$out/blake3_sse2.o" \
    "$out/blake3_sse41.o" \
    "$out/blake3_avx2.o" \
    "$out/blake3_avx512.o" \
    "$out/fastcdc_c.o" \
    -o "$out/veins_native.o"
