#!/bin/bash
# Сборка выпуска из коммита (не из рабочей копии) и подпись модулей ТЕСТОВЫМ ключом.
#   wsl -d Ubuntu -- bash /mnt/e/claude/homectl/tools/dist.sh КАТАЛОГ_WINDOWS [КОММИТ]
# Настоящим ключом подписывает release.sh: он задаёт HOMECTL_DIST_KEY и передаёт пароль первой строкой stdin.
# Итог: КАТАЛОГ/{linux,windows}/: сервер, агент, modules/<имя>/{бинарник,manifest.json,manifest.sig}
set -euo pipefail
out=$1; rev=${2:-HEAD}; cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH" CARGO_TERM_COLOR=never CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}"
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc
base="$HOME/.cache/homectl-target/dist"; key="$HOME/.homectl/test-sign.key"; password=
if [ -n "${HOMECTL_DIST_KEY:-}" ]; then
  base="$HOME/.cache/homectl-target/release"; key=$HOMECTL_DIST_KEY; IFS= read -r password
fi
src="$base/src"; mkdir -p "$base/tmp" "$HOME/.homectl"; rm -rf "$src"; mkdir "$src"
# /tmp в WSL лежит в памяти, и нескольким сборкам сразу его не хватает.
export TMPDIR="$base/tmp"
git -c safe.directory='*' archive "$rev" | tar x -C "$src"
cd "$src"
CARGO_TARGET_DIR="$base/tool" cargo build -q --release -p homectl-manifest --features cli --bin homectl-sign
sign="$base/tool/release/homectl-sign"
with_key() { "$sign" "$@" < <(printf '%s\n' "$password"); }
[ -n "${HOMECTL_DIST_KEY:-}" ] || [ -e "$key" ] || "$sign" keygen --out "$key" --no-passphrase >/dev/null
export HOMECTL_SIGN_PUBKEY; HOMECTL_SIGN_PUBKEY=$(with_key pubkey --key "$key")
build() { CARGO_TARGET_DIR="$base/$1" cargo build -q --release --workspace --target "$1"; }
build x86_64-unknown-linux-musl </dev/null & a=$!; build x86_64-pc-windows-gnu </dev/null & b=$!; wait $a; wait $b
for os in linux windows; do
  if [ $os = linux ]; then t=x86_64-unknown-linux-musl; e=; else t=x86_64-pc-windows-gnu; e=.exe; fi
  r="$base/$t/$t/release"; d="$out/$os"; rm -rf "$d.new"; mkdir -p "$d.new"
  for b in homectl-server homectl-agent homectl; do [ -e "$r/$b$e" ] && cp "$r/$b$e" "$d.new/"; done
  for m in exec files processes screenshot; do
    [ -e "modules/$m/manifest.template.json" ] || continue
    mkdir -p "$d.new/modules/$m"; cp "$r/$m$e" "$d.new/modules/$m/"
    with_key sign --key "$key" --binary "$r/$m$e" --template "modules/$m/manifest.template.json" \
      --version "$(sed -n 's/^version = "\(.*\)"/\1/p' modules/$m/Cargo.toml | head -1)" --target $t --out "$d.new/modules/$m" >/dev/null
    "$sign" verify --manifest "$d.new/modules/$m/manifest.json" --signature "$d.new/modules/$m/manifest.sig" \
      --binary "$d.new/modules/$m/$m$e" --component module --name "$m" --pubkey "$HOMECTL_SIGN_PUBKEY" >/dev/null
  done
  rm -rf "$d"; mv "$d.new" "$d"
done
git -C "$OLDPWD" -c safe.directory='*' rev-parse --short "$rev" > "$out/COMMIT" 2>/dev/null || true
find "$out" -type f \( -name '*.exe' -o -perm -u+x \) ! -name '*.json' ! -name '*.sig' ! -name COMMIT -printf '%s %P\n' | sort -k2
