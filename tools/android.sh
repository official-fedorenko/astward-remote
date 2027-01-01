#!/bin/bash
# Приложение для Android без Gradle: cargo, aapt2, javac, d8, zipalign, apksigner (docs/android.md).
#   wsl -d Ubuntu -- bash /mnt/e/claude/homectl/tools/android.sh КАТАЛОГ    собрать APK
#   wsl -d Ubuntu -- bash /mnt/e/claude/homectl/tools/android.sh --clippy   только проверить Rust для Android
# Подпись ПРОБНАЯ: приложение с настоящим ключом поверх пробного не ставится, его сначала удаляют.
# Сам ничего не скачивает. SDK в $ANDROID_HOME, JDK в $JAVA_HOME, NDK внутри SDK.
set -euo pipefail
usage() { sed -n '2,4s/^# \{0,1\}//p' "$0" >&2; exit 2; }
fail() { echo "$*" >&2; exit 1; }
[ $# -eq 1 ] || usage
only=; out=
case $1 in --clippy) only=clippy;; -*|"") usage;; *) out=$1;; esac
if [ -n "$out" ]; then mkdir -p "$out"; out=$(cd "$out" && pwd); fi
cd "$(dirname "$0")/.."

TARGET=aarch64-linux-android; MIN=26; SDK=35; PAGE=16384
export PATH="$HOME/.cargo/bin:$PATH" CARGO_TERM_COLOR=never CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}"
export ANDROID_HOME="${ANDROID_HOME:-$HOME/android/sdk}" JAVA_HOME="${JAVA_HOME:-$HOME/android/jdk}"
# Самая новая из установленных версий.
newest() { [ -d "$1" ] && find "$1" -mindepth 1 -maxdepth 1 -type d | sort -V | tail -1; }
ndk=$(newest "$ANDROID_HOME/ndk") || fail "нет NDK в $ANDROID_HOME/ndk (sdkmanager \"ndk;<версия>\")"
bin="$ndk/toolchains/llvm/prebuilt/linux-x86_64/bin"
[ -x "$bin/$TARGET$MIN-clang" ] || fail "в NDK нет $TARGET$MIN-clang: $bin"
[ -d "$(rustc --print sysroot)/lib/rustlib/$TARGET" ] || fail "нет цели Rust: rustup target add $TARGET"

export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$bin/$TARGET$MIN-clang"
export CC_aarch64_linux_android="$bin/$TARGET$MIN-clang" AR_aarch64_linux_android="$bin/llvm-ar"
# С Android 15 бывают телефоны со страницами памяти 16 КБ: библиотека с шагом 4 КБ там не грузится.
# Без remap имя пользователя этого компьютера попало бы в библиотеку вместе с путями исходников.
export CARGO_TARGET_AARCH64_LINUX_ANDROID_RUSTFLAGS="-C link-arg=-Wl,-z,max-page-size=$PAGE --remap-path-prefix=$HOME=/build"
base="$HOME/.cache/homectl-target/android"; export CARGO_TARGET_DIR="$base/droid"
mkdir -p "$base"; exec 7>"$base/droid.lock"; flock -n 7 || { echo "идёт другая сборка, ждём" >&2; flock 7; }

if [ "$only" = clippy ]; then
  cargo clippy -q -p homectl-agent -p homectl-android --lib --target $TARGET -- -D warnings
  echo "OK clippy $TARGET"; exit
fi

tools=$(newest "$ANDROID_HOME/build-tools") || fail "нет $ANDROID_HOME/build-tools (sdkmanager \"build-tools;<версия>\")"
jar="$ANDROID_HOME/platforms/android-$SDK/android.jar"
[ -f "$jar" ] || fail "нет $jar (sdkmanager \"platforms;android-$SDK\")"
for t in aapt2 d8 zipalign apksigner; do [ -x "$tools/$t" ] || fail "нет $tools/$t"; done
for t in java javac jar keytool; do [ -x "$JAVA_HOME/bin/$t" ] || fail "нет $JAVA_HOME/bin/$t: нужен JDK, путь в JAVA_HOME"; done
export PATH="$JAVA_HOME/bin:$PATH"
version=$(tr -d ' \r\n' < android/version)
[[ $version =~ ^(0|[1-9][0-9]?)\.(0|[1-9][0-9]?)\.(0|[1-9][0-9]?)$ ]] || fail "android/version: нужна версия вида 1.2.3, каждое число меньше 100"
code=$((BASH_REMATCH[1] * 10000 + BASH_REMATCH[2] * 100 + BASH_REMATCH[3]))

# Только cdylib: вместе с rlib cargo не сжимает библиотеку целиком (LTO).
cargo rustc -q --release -p homectl-android --lib --crate-type cdylib --target $TARGET
work="$base/work"; rm -rf "$work"; mkdir -p "$work"/{lib/arm64-v8a,assets,gen,classes,dex}
so="$work/lib/arm64-v8a/libhomectl_android.so"
cp "$CARGO_TARGET_DIR/$TARGET/release/libhomectl_android.so" "$so"
"$bin/llvm-readelf" -lW "$so" | awk -v page="$(printf '0x%x' $PAGE)" '
  $1 == "LOAD" { n++; if ($NF != page) bad = 1 } END { exit bad || !n }' ||
  fail "библиотека не годится для страниц памяти 16 КБ"

# Манифесты встроенных модулей: хеш от той самой библиотеки, что в APK. Подписи у пробной сборки нет.
# `files` тот же, что у компьютеров.
for m in phone screen files; do
  from=crates/android/manifests/$m.json; [ $m = files ] && from=modules/files/manifest.template.json
  mkdir "$work/assets/$m"
  { printf '{"version":"%s","target":"%s","size":%s,"sha256":"%s",' \
    "$version" "$TARGET" "$(stat -c %s "$so")" "$(sha256sum "$so" | cut -d' ' -f1)"
    tr -d '\r' < "$from" | sed '1s/^{//'; } > "$work/assets/$m/manifest.json"
done

"$tools/aapt2" compile --dir android/res -o "$work/res.zip"
"$tools/aapt2" link -o "$work/app.apk" -I "$jar" --manifest android/AndroidManifest.xml --java "$work/gen" \
  -A "$work/assets" --min-sdk-version $MIN --target-sdk-version $SDK \
  --version-code "$code" --version-name "$version" "$work/res.zip"
# Java 8 и классы из android.jar: иначе javac пропустил бы то, чего в Android нет.
# Заглушки нужны javac для лямбд, d8 превращает их в обычные классы.
find android/java "$work/gen" -name '*.java' -print0 |
  xargs -0 javac -encoding UTF-8 -source 8 -target 8 -bootclasspath "$jar:$tools/core-lambda-stubs.jar" \
    -Xlint:all,-options,-serial -Werror -d "$work/classes"
find "$work/classes" -name '*.class' -print0 |
  xargs -0 "$tools/d8" --release --min-api $MIN --lib "$jar" --output "$work/dex"
jar ufM "$work/app.apk" -C "$work/dex" classes.dex
# Без сжатия: библиотека грузится прямо из APK (extractNativeLibs=false).
jar uf0M "$work/app.apk" -C "$work" lib
"$tools/zipalign" -f -P 16 4 "$work/app.apk" "$work/aligned.apk"

key="$HOME/.homectl/android-test.jks"; pass=homectl-test
if [ ! -e "$key" ]; then
  mkdir -p "$HOME/.homectl"
  (umask 077; keytool -genkeypair -keystore "$key" -storetype PKCS12 -storepass $pass -alias test \
    -keyalg RSA -keysize 3072 -validity 10000 -dname "CN=Astward Remote test" 2>/dev/null) || fail "пробный ключ не создан"
fi
apk="$out/astward-remote-$version-test.apk"
"$tools/apksigner" sign --ks "$key" --ks-pass pass:$pass --v1-signing-enabled false \
  --v2-signing-enabled true --v3-signing-enabled true --v4-signing-enabled false --out "$work/signed.apk" "$work/aligned.apk"
"$tools/zipalign" -c -P 16 4 "$work/signed.apk" || fail "APK не выровнен"
"$tools/apksigner" verify --min-sdk-version $MIN "$work/signed.apk"
cp "$work/signed.apk" "$apk.part"; mv "$apk.part" "$apk"
echo "версия $version ($code), ключ: ПРОБНЫЙ"
stat -c '%s %n' "$apk"
