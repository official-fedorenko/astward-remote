#!/bin/bash
# Сборка выпуска из коммита (не из рабочей копии) и подпись агента и модулей ТЕСТОВЫМ ключом.
#   wsl -d Ubuntu -- bash /mnt/e/claude/homectl/tools/dist.sh КАТАЛОГ_WINDOWS [КОММИТ]
# Настоящим ключом подписывает release.sh: он задаёт HOMECTL_DIST_KEY и передаёт пароль первой строкой stdin.
# Итог: КАТАЛОГ/{linux,windows}/: сервер, агент, клиент; agent/ и modules/<имя>/ с подписью
# (бинарник, manifest.json, manifest.sig) для загрузки на сервер;
# файлы COMMIT (появляется последним: нет его, выпуск неполный) и KEY (чьим ключом подписано).
set -euo pipefail
out=$1; rev=${2:-HEAD}; cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH" CARGO_TERM_COLOR=never CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}"
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc
base="$HOME/.cache/homectl-target/dist"; key="$HOME/.homectl/test-sign.key"; password=
if [ -n "${HOMECTL_DIST_KEY:-}" ]; then
  base="$HOME/.cache/homectl-target/release"; key=$HOMECTL_DIST_KEY; IFS= read -r password
fi
if [ -z "${HOMECTL_DIST_KEY:-}" ] && grep -qsF настоящий "$out/KEY"; then
  echo "в $out лежит выпуск с настоящим ключом, тестовым он не заменяется: укажите другой каталог" >&2; exit 1
fi
# Без него программы Windows вышли бы без сведений о версии и значка.
command -v x86_64-w64-mingw32-windres >/dev/null || { echo "нет windres: sudo apt install mingw-w64" >&2; exit 1; }
commit=$(git -c safe.directory='*' rev-parse --short "$rev^{commit}")
# Время сборки в файлах Windows: из коммита, чтобы повторная сборка дала те же хеши.
export SOURCE_DATE_EPOCH; SOURCE_DATE_EPOCH=$(git -c safe.directory='*' log -1 --format=%ct "$commit")
src="$base/src"; mkdir -p "$base/tmp" "$HOME/.homectl"
# Вторая сборка стёрла бы исходники первой.
exec 7>"$base/lock"; flock -n 7 || { echo "идёт другая сборка, ждём" >&2; flock 7; }
rm -rf "$src"; mkdir "$src"
# /tmp в WSL лежит в памяти, и нескольким сборкам сразу его не хватает.
export TMPDIR="$base/tmp"
# -m: со временем коммита cargo счёл бы старый код уже собранным и оставил программы из нового.
git -c safe.directory='*' archive "$commit" | tar x -m -C "$src"
cd "$src"
CARGO_TARGET_DIR="$base/tool" cargo build -q --release -p homectl-manifest --features cli --bin homectl-sign
sign="$base/tool/release/homectl-sign"
with_key() { "$sign" "$@" < <(printf '%s\n' "$password"); }
[ -n "${HOMECTL_DIST_KEY:-}" ] || [ -e "$key" ] || "$sign" keygen --out "$key" --no-passphrase >/dev/null
export HOMECTL_SIGN_PUBKEY; HOMECTL_SIGN_PUBKEY=$(with_key pubkey --key "$key")
kind=ТЕСТОВЫЙ
if [ -n "${HOMECTL_DIST_KEY:-}" ]; then
  kind=настоящий; test_key="$HOME/.homectl/test-sign.key"
  if [ -e "$test_key" ] && [ "$("$sign" pubkey --key "$test_key" </dev/null)" = "$HOMECTL_SIGN_PUBKEY" ]; then
    echo "$key это тестовый ключ" >&2; exit 1
  fi
fi
build() { CARGO_TARGET_DIR="$base/$1" cargo build -q --release --workspace --target "$1"; }
build x86_64-unknown-linux-musl </dev/null & a=$!; build x86_64-pc-windows-gnu </dev/null & b=$!; wait $a; wait $b
version() { sed -n 's/^version = "\(.*\)"/\1/p' "$1/Cargo.toml" | head -1; }
# pack agent|module ИМЯ ПРОГРАММА ШАБЛОН ВЕРСИЯ КАТАЛОГ: рядом с программой манифест и подпись.
pack() {
  mkdir -p "$6"; cp "$3" "$6/"
  with_key sign --key "$key" --binary "$3" --template "$4" --version "$5" --target "$t" --out "$6" >/dev/null
  "$sign" verify --manifest "$6/manifest.json" --signature "$6/manifest.sig" --binary "$6/${3##*/}" \
    --component "$1" --name "$2" --pubkey "$HOMECTL_SIGN_PUBKEY" >/dev/null
}
echo '{"component":"agent","name":"agent"}' > "$base/agent.template.json"
new="$out/.new"; rm -rf "$new"; mkdir -p "$new"
for os in linux windows; do
  if [ $os = linux ]; then t=x86_64-unknown-linux-musl; e=; else t=x86_64-pc-windows-gnu; e=.exe; fi
  r="$base/$t/$t/release"; d="$new/$os"; mkdir "$d"
  for b in homectl-server homectl-agent homectl; do [ -e "$r/$b$e" ] && cp "$r/$b$e" "$d/"; done
  pack agent agent "$r/homectl-agent$e" "$base/agent.template.json" "$(version crates/agent)" "$d/agent"
  for m in exec files processes screenshot screen; do
    [ -e "modules/$m/manifest.template.json" ] || continue
    # Экраном управляет только Windows.
    [ "$m$os" = screenlinux ] && continue
    pack module "$m" "$r/$m$e" "modules/$m/manifest.template.json" "$(version "modules/$m")" "$d/modules/$m"
  done
  # Модуль подключения нейросети это сам клиент под другим именем (docs/connect.md).
  cp "$r/homectl$e" "$r/assistant$e"
  pack module assistant "$r/assistant$e" crates/cli/manifest.template.json "$(version crates/cli)" "$d/modules/assistant"
done
printf '%s\n' "$kind" "$HOMECTL_SIGN_PUBKEY" > "$new/KEY"; echo "$commit" > "$new/COMMIT"
rm -f "$out/COMMIT"; mv -f "$new/KEY" "$out/KEY"
for os in linux windows; do rm -rf "${out:?}/$os"; mv "$new/$os" "$out/$os"; done
mv "$new/COMMIT" "$out/COMMIT"; rmdir "$new"
echo "коммит $commit, ключ: $kind"
find "$out" -type f \( -name '*.exe' -o -perm -u+x \) ! -name '*.json' ! -name '*.sig' ! -name COMMIT ! -name KEY -printf '%s %P\n' | sort -k2
