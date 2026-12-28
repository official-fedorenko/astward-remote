#!/bin/bash
# Выпуск настоящим ключом владельца. Запуск из Windows:
#   wsl -d Ubuntu -- bash /mnt/e/claude/homectl/tools/release.sh КАТАЛОГ [КОММИТ]
#   wsl -d Ubuntu -- bash /mnt/e/claude/homectl/tools/release.sh --tool    программа для создания ключа
# Ключ: %USERPROFILE%\.homectl\sign.key, другой путь (в виде /mnt/c/...) задаёт HOMECTL_KEY_FILE.
# Пароль спрашивается один раз и дальше идёт только через каналы: ни в аргументах, ни в окружении,
# ни в файлах его нет. Собирает и подписывает dist.sh, итог такой же.
set -euo pipefail
usage() { sed -n '2,5p' "$0" | cut -c3-; exit 2; }
[ $# -ge 1 ] && [ $# -le 2 ] || usage
root=$(cd "$(dirname "$0")/.." && pwd)
home() { local p; p=$(cd /mnt/c && cmd.exe /d /c 'echo %USERPROFILE%' 2>/dev/null | tr -d '\r'); wslpath -u "$p"; }

if [ "$1" = --tool ]; then
  export PATH="$HOME/.cargo/bin:$PATH" CARGO_TERM_COLOR=never CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}"
  export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc CARGO_TARGET_DIR="$HOME/.cache/homectl-target/release/tool"
  cd "$root"
  cargo build -q --release -p homectl-manifest --features cli --bin homectl-sign --target x86_64-pc-windows-gnu
  d="$(home)/.homectl"; mkdir -p "$d"
  cp "$CARGO_TARGET_DIR/x86_64-pc-windows-gnu/release/homectl-sign.exe" "$d/"
  echo "Готово: %USERPROFILE%\\.homectl\\homectl-sign.exe"
  echo 'Создать ключ, в PowerShell: cd ~\.homectl; .\homectl-sign.exe keygen --out sign.key'
  exit
fi
case $1 in -*) usage;; esac

key=${HOMECTL_KEY_FILE:-$(home)/.homectl/sign.key}
[ -f "$key" ] || { echo "нет ключа $key; как создать, написано в docs/deploy.md" >&2; exit 1; }
[ -z "$(git -c safe.directory='*' -C "$root" status --porcelain)" ] ||
  echo "внимание: есть незакоммиченные правки, в выпуск они не войдут" >&2
if [ -t 0 ]; then IFS= read -rsp 'Пароль ключа: ' password; echo >&2; else IFS= read -r password; fi
# printf встроен в bash, поэтому в списке процессов пароля нет.
HOMECTL_DIST_KEY="$key" bash "$root/tools/dist.sh" "$@" < <(printf '%s\n' "$password")
