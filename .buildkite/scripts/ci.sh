#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
repo_dir="$(cd -- "$script_dir/../.." && pwd)"
work="${BUILDKITE_BUILD_CHECKOUT_PATH:-$PWD}"
build_dir="$work/build"
stage_dir="$work/stage"
release_dir="$work/release"

version="${VEINSFORGE_TAG:-${BUILDKITE_TAG:-}}"
version="${version#v}"
if [ -z "$version" ]; then
    version="0.0.0-dev"
fi

report() {
    bash "$script_dir/report-status.sh" "$1" || true
}

trap 'status=$?; if [ "$status" -ne 0 ]; then report failed; fi' EXIT
report running

missing=0
for tool in cmake ninja g++ zip unzip curl jq; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "missing build tool: $tool" >&2
        missing=1
    fi
done
if [ "$missing" -ne 0 ]; then
    exit 1
fi

rm -rf "$build_dir" "$stage_dir" "$release_dir"
mkdir -p "$release_dir"

cmake -S "$repo_dir/xveins" -B "$build_dir" -G Ninja \
    -DCMAKE_BUILD_TYPE=Release \
    -DVN_VERSION="$version"
cmake --build "$build_dir" -j "$(nproc)"
ctest --test-dir "$build_dir" --output-on-failure

mkdir -p "$stage_dir/bin"
install -m 0755 "$build_dir/vn" "$stage_dir/bin/vn"
cp "$repo_dir/LICENSE" "$stage_dir/LICENSE" 2>/dev/null || true
cp "$repo_dir/README.adoc" "$stage_dir/README.adoc" 2>/dev/null || true
(cd "$stage_dir" && zip -qr "$release_dir/vn-${version}-linux-x86_64.zip" .)

if [ -n "${VEINSFORGE_TAG:-${BUILDKITE_TAG:-}}" ]; then
    bash "$script_dir/release.sh"
fi

report passed
trap - EXIT
