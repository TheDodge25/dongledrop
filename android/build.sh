#!/bin/sh
# Builds the APK without Gradle: hopbench, usbfwd and wirdrop-cli for arm64 (Rust + NDK),
# then aapt2, javac, d8, zipalign and apksigner. Needs ANDROID_NDK (an NDK, r27 or later), BUILD_TOOLS (an Android SDK
# build-tools directory) and ANDROID_JAR (platform android.jar, API 33 or later).
# Output: out/dongledrop.apk, signed with the key in out/dongledrop.keystore, which the first build
# makes. Keep that file: Android installs an update only if it is signed with the same key.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/.." && pwd)
out="$here/out"
: "${ANDROID_NDK:?set ANDROID_NDK}" "${BUILD_TOOLS:?set BUILD_TOOLS}" "${ANDROID_JAR:?set ANDROID_JAR}"
rm -rf "$out/stage" "$out/classes" "$out/gen" "$out/assets"
mkdir -p "$out/stage/lib/arm64-v8a" "$out/classes" "$out/gen" "$out/assets"

ndk_bin="$ANDROID_NDK/toolchains/llvm/prebuilt/linux-x86_64/bin"
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$ndk_bin/aarch64-linux-android31-clang"
# ring (rustls's crypto) compiles C.
export CC_aarch64_linux_android="$ndk_bin/aarch64-linux-android31-clang" AR_aarch64_linux_android="$ndk_bin/llvm-ar"
# No path of this computer in the programs (they come up in panic messages).
export RUSTFLAGS="--remap-path-prefix=$root=dongledrop --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=cargo --remap-path-prefix=$(rustc --print sysroot)=rust"
export CFLAGS_aarch64_linux_android="-ffile-prefix-map=${CARGO_HOME:-$HOME/.cargo}=cargo"
(cd "$root" && cargo build --release --target aarch64-linux-android -p wirdrop-radio --bin hopbench --bin usbfwd \
    && cargo build --release --target aarch64-linux-android -p wirdrop --example wirdrop-cli)
# Executables ride in the APK as lib*.so, the one place Android lets an app run its own binaries.
rel="$root/target/aarch64-linux-android/release"
for pair in hopbench:libhopbench.so usbfwd:libusbfwd.so examples/wirdrop-cli:libwirdrop.so; do
    "$ndk_bin/llvm-strip" -o "$out/stage/lib/arm64-v8a/${pair#*:}" "$rel/${pair%%:*}"
done

sh "$here/licences.sh" "$out/assets/licences.txt"
"$BUILD_TOOLS/aapt2" compile --dir "$here/res" -o "$out/res.zip"
"$BUILD_TOOLS/aapt2" link -o "$out/base.apk" -I "$ANDROID_JAR" --manifest "$here/AndroidManifest.xml" -A "$out/assets" \
    --min-sdk-version 33 --target-sdk-version 37 \
    --java "$out/gen" "$out/res.zip"
javac --release 17 -nowarn -classpath "$ANDROID_JAR" -d "$out/classes" \
    $(find "$here/src" "$out/gen" -name '*.java')
"$BUILD_TOOLS/d8" --release --min-api 33 --lib "$ANDROID_JAR" --output "$out/stage" $(find "$out/classes" -name '*.class')
cp "$out/base.apk" "$out/unaligned.apk"
(cd "$out/stage" && zip -q -r "$out/unaligned.apk" classes.dex lib)
"$BUILD_TOOLS/zipalign" -f -P 16 4 "$out/unaligned.apk" "$out/aligned.apk"
key="$out/dongledrop.keystore"
if [ ! -f "$key" ]; then
    # Whoever has this file can sign as you: its password only keeps the tools happy.
    keytool -genkeypair -keystore "$key" -storepass android -keypass android -alias dongledrop \
        -keyalg RSA -keysize 4096 -validity 18250 -dname "CN=DongleDrop" >/dev/null 2>&1
fi
"$BUILD_TOOLS/apksigner" sign --ks "$key" --ks-pass pass:android --key-pass pass:android \
    --out "$out/dongledrop.apk" "$out/aligned.apk"
"$BUILD_TOOLS/apksigner" verify "$out/dongledrop.apk"
ls -l "$out/dongledrop.apk"
