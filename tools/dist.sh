#!/bin/bash
# Сборка выпуска из коммита (не из рабочей копии) и подпись модулей ТЕСТОВЫМ ключом.
#   wsl -d Ubuntu -- bash /mnt/e/claude/homectl/tools/dist.sh КАТАЛОГ_WINDOWS [КОММИТ]
# Итог: КАТАЛОГ/{linux,windows}/: сервер, агент, modules/<имя>/{бинарник,manifest.json,manifest.sig}
set -euo pipefail
out=$1; rev=${2:-HEAD}; cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH" CARGO_TERM_COLOR=never CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}"
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc
base="$HOME/.cache/homectl-target/dist"; src="$base/src"; key="$HOME/.homectl/test-sign.key"
mkdir -p "$base" "$HOME/.homectl"; rm -rf "$src"; mkdir "$src"
git -c safe.directory='*' archive "$rev" | tar x -C "$src"
cd "$src"
CARGO_TARGET_DIR="$base/tool" cargo build -q --release -p homectl-manifest --features cli --bin homectl-sign
sign="$base/tool/release/homectl-sign"
[ -e "$key" ] || "$sign" keygen --out "$key" --no-passphrase >/dev/null
export HOMECTL_SIGN_PUBKEY; HOMECTL_SIGN_PUBKEY=$("$sign" pubkey --key "$key" | tail -1)
build() { CARGO_TARGET_DIR="$base/$1" cargo build -q --release --workspace --target "$1"; }
build x86_64-unknown-linux-musl & a=$!; build x86_64-pc-windows-gnu & b=$!; wait $a; wait $b
for os in linux windows; do
  if [ $os = linux ]; then t=x86_64-unknown-linux-musl; e=; else t=x86_64-pc-windows-gnu; e=.exe; fi
  r="$base/$t/$t/release"; d="$out/$os"; rm -rf "$d.new"; mkdir -p "$d.new"
  for b in homectl-server homectl-agent homectl; do [ -e "$r/$b$e" ] && cp "$r/$b$e" "$d.new/"; done
  for m in exec files processes screenshot; do
    [ -e "modules/$m/manifest.template.json" ] || continue
    mkdir -p "$d.new/modules/$m"; cp "$r/$m$e" "$d.new/modules/$m/"
    "$sign" sign --key "$key" --binary "$r/$m$e" --template "modules/$m/manifest.template.json" \
      --version "$(sed -n 's/^version = "\(.*\)"/\1/p' modules/$m/Cargo.toml | head -1)" --target $t --out "$d.new/modules/$m" >/dev/null
  done
  rm -rf "$d"; mv "$d.new" "$d"
done
git -C "$OLDPWD" -c safe.directory='*' rev-parse --short "$rev" > "$out/COMMIT" 2>/dev/null || true
find "$out" -type f \( -name '*.exe' -o -perm -u+x \) ! -name '*.json' ! -name '*.sig' ! -name COMMIT -printf '%s %P\n' | sort -k2
