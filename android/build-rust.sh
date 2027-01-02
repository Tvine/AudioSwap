#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
ndk="${ANDROID_NDK_HOME:-${ANDROID_HOME:?Set ANDROID_HOME}/ndk/27.2.12479018}"
tools="$ndk/toolchains/llvm/prebuilt/linux-x86_64/bin"
export PATH="$tools:$PATH"
build() {
  local target=$1 abi=$2 clang=$3
  local key=${target//-/_}
  export "CC_$key=${clang}29-clang" "AR_$key=llvm-ar"
  export "CARGO_TARGET_${key^^}_LINKER=${clang}29-clang"
  export "CARGO_TARGET_${key^^}_RUSTFLAGS=-C link-arg=-Wl,-z,max-page-size=16384"
  cargo build --locked --release --lib --target "$target"
  install -Dm755 "${CARGO_TARGET_DIR:-target}/$target/release/libaudioswap.so" "android/app/build/rust/$abi/libaudioswap.so"
}
build aarch64-linux-android arm64-v8a aarch64-linux-android
build armv7-linux-androideabi armeabi-v7a armv7a-linux-androideabi
build x86_64-linux-android x86_64 x86_64-linux-android
