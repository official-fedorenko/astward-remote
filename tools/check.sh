#!/bin/bash
# Проверка проекта. Запуск из Windows:
#   wsl -d Ubuntu -- bash /mnt/e/claude/homectl/tools/check.sh [linux|windows|clippy|fmt|size ...]
# Без аргументов: fmt, clippy, linux и windows параллельно. Каталоги сборки в WSL, у каждой цели свой.
#   -s ИМЯ    отдельный слот сборки (у каждого параллельного исполнителя свой)
#   -p ПАКЕТ  только этот пакет, можно повторять; по умолчанию весь workspace
# Одновременно работают не более двух проверок, остальные ждут: в WSL мало памяти.
set -u
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH" CARGO_TERM_COLOR=never
slot=main; pk=()
while getopts s:p: o; do case $o in s) slot=$OPTARG;; p) pk+=(-p "$OPTARG");; *) exit 2;; esac; done; shift $((OPTIND-1))
[[ $slot =~ ^[a-z0-9-]+$ ]] || exit 2
[ ${#pk[@]} -eq 0 ] && pk=(--workspace)
# homectl-sign собирается только с feature `cli`; в `size` её нет, чтобы не менять размер остальных.
ft=(); case " ${pk[*]} " in *" --workspace "*|*" homectl-manifest "*) ft=(--features homectl-manifest/cli);; esac
root="$HOME/.cache/homectl-target"; base="$root/$slot"; logs="$base/logs"; mkdir -p "$logs"
exec 8>"$root/lock1" 9>"$root/lock2"
until flock -n 8 || flock -n 9; do sleep 1; done
# Слоты, которые сутки никто не трогал, удаляются: иначе за два дня набегает 50 ГБ.
for old in "$root"/*/logs; do
  [ "$old" != "$logs" ] && [ -z "$(find "$old" -mmin -1440 -print -quit)" ] && [ -d "${old%/logs}/linux" ] && rm -rf "${old%/logs}"
done
WIN=x86_64-pc-windows-gnu; MUSL=x86_64-unknown-linux-musl
# Windows-тесты запускаются на самой Windows через interop WSL.
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}"
fmt()     { if [ "${pk[0]}" = --workspace ]; then cargo fmt --all --check; else cargo fmt "${pk[@]}" --check; fi; }
clippy()  { CARGO_TARGET_DIR="$base/clippy" cargo clippy -q "${pk[@]}" "${ft[@]}" --all-targets -- -D warnings; }
linux()   { CARGO_TARGET_DIR="$base/linux" cargo test -q --no-fail-fast "${pk[@]}" "${ft[@]}"; }
windows() { CARGO_TARGET_DIR="$base/windows" cargo test -q --no-fail-fast "${pk[@]}" "${ft[@]}" --target $WIN; }
size()    { CARGO_TARGET_DIR="$base/size" cargo build -q --release "${pk[@]}" --target $MUSL &&
            CARGO_TARGET_DIR="$base/size" cargo build -q --release "${pk[@]}" --target $WIN &&
            find "$base/size"/*/release -maxdepth 1 -type f \( -perm -u+x -o -name '*.exe' \) -printf '%s %P %h\n'; }
[ $# -eq 0 ] && set -- fmt clippy linux windows
declare -A pid; rc=0
for t in "$@"; do case $t in fmt|clippy|linux|windows|size) "$t" >"$logs/$t.log" 2>&1 & pid[$t]=$!;; *) echo "нет цели $t"; exit 2;; esac; done
for t in "$@"; do
  if wait "${pid[$t]}"; then echo "OK $t"; grep -E '^test result|^[0-9]+ .*release' "$logs/$t.log"
  else rc=1; echo "FAILED $t"; tail -n 60 "$logs/$t.log"; fi
done
# Обойти каталоги (`du`) на жёстком диске это минуты, поэтому занятое всей файловой системой.
gb=$(df --output=used -BG "$root" | tail -1 | tr -dc 0-9); [ "$gb" -gt 60 ] && echo "ВНИМАНИЕ: в WSL занято $gb ГБ, сборки лежат в $root"
exit $rc
