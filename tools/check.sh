#!/bin/bash
# Проверка проекта. Запуск из Windows:
#   wsl -d Ubuntu -- bash /mnt/e/claude/homectl/tools/check.sh [linux|windows|clippy|fmt|size ...]
# Без аргументов: fmt, clippy, linux и windows параллельно. Каталоги сборки в WSL, у каждой цели свой.
set -u
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH" CARGO_TERM_COLOR=never
base="$HOME/.cache/homectl-target"; logs="$base/logs"; mkdir -p "$logs"
WIN=x86_64-pc-windows-gnu; MUSL=x86_64-unknown-linux-musl
# Windows-тесты запускаются на самой Windows через interop WSL.
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}"
fmt()     { cargo fmt --all --check; }
clippy()  { CARGO_TARGET_DIR="$base/clippy" cargo clippy -q --workspace --all-targets -- -D warnings; }
linux()   { CARGO_TARGET_DIR="$base/linux" cargo test -q --workspace; }
windows() { CARGO_TARGET_DIR="$base/windows" cargo test -q --workspace --target $WIN; }
size()    { CARGO_TARGET_DIR="$base/size" cargo build -q --release --workspace --target $MUSL &&
            CARGO_TARGET_DIR="$base/size" cargo build -q --release --workspace --target $WIN &&
            find "$base/size"/*/release -maxdepth 1 -type f \( -perm -u+x -o -name '*.exe' \) -printf '%s %P %h\n'; }
[ $# -eq 0 ] && set -- fmt clippy linux windows
declare -A pid; rc=0
for t in "$@"; do case $t in fmt|clippy|linux|windows|size) "$t" >"$logs/$t.log" 2>&1 & pid[$t]=$!;; *) echo "нет цели $t"; exit 2;; esac; done
for t in "$@"; do
  if wait "${pid[$t]}"; then echo "OK $t"; grep -E '^test result|^[0-9]+ .*release' "$logs/$t.log"
  else rc=1; echo "FAILED $t"; tail -n 60 "$logs/$t.log"; fi
done
exit $rc
