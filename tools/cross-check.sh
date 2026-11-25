#!/bin/sh
# Type-check the workspace for Linux and macOS from Windows (no linking, so no target SDKs needed).
# ring's C sources are compiled with MSYS2 clang against the stub libc headers in tools/cross/include.
#   rustup target add x86_64-unknown-linux-gnu aarch64-apple-darwin   (once)
set -e
cd "$(dirname "$0")/.."
export PATH="$USERPROFILE/.cargo/bin:$PATH"
AR=C:/tools/msys64/ucrt64/bin/ar.exe
CC_x86_64_unknown_linux_gnu="$(cygpath -aw tools/cross/clang-linux.cmd)" AR_x86_64_unknown_linux_gnu=$AR \
  cargo check --target x86_64-unknown-linux-gnu --workspace --all-targets
CC_aarch64_apple_darwin="$(cygpath -aw tools/cross/clang-mac.cmd)" AR_aarch64_apple_darwin=$AR \
  cargo check --target aarch64-apple-darwin --workspace --all-targets
