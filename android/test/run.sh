#!/bin/sh
# Runs the app's tests on this computer, without a phone: Flow drives a stand-in engine through
# transfers, and Shots draws every state of the screen into android/out/screens. Needs what
# ../build.sh needs, except the NDK, plus Maven and a JDK 21. The first run downloads about 300 MB.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
app=$(cd "$here/.." && pwd)
work="$app/out/test"
: "${BUILD_TOOLS:?set BUILD_TOOLS}" "${ANDROID_JAR:?set ANDROID_JAR}"
android=17-robolectric-16653203-i7
monitor=1.8.0

if [ ! -f "$work/lib/.done" ]; then
    mkdir -p "$work/lib" "$work/sdk"
    mvn -q -f "$here/pom.xml" dependency:copy-dependencies "-DoutputDirectory=$work/lib"
    curl -sSfL -o "$work/monitor.aar" "https://dl.google.com/dl/android/maven2/androidx/test/monitor/$monitor/monitor-$monitor.aar"
    unzip -p "$work/monitor.aar" classes.jar > "$work/lib/androidx-monitor.jar"
    # Google's mirror of Maven Central.
    curl -sSfL -o "$work/sdk/android-all-instrumented-$android.jar" \
        "https://maven-central.storage-download.googleapis.com/maven2/org/robolectric/android-all-instrumented/$android/android-all-instrumented-$android.jar"
    touch "$work/lib/.done"
fi

rm -rf "$work/classes" "$work/gen" "$work/assets" "$app/out/screens"
mkdir -p "$work/classes/com/android/tools" "$work/gen" "$work/assets" "$app/out/screens"
sh "$app/licences.sh" "$work/assets/licences.txt"
"$BUILD_TOOLS/aapt2" compile --dir "$app/res" -o "$work/res.zip"
"$BUILD_TOOLS/aapt2" link -o "$work/app.apk" -I "$ANDROID_JAR" --manifest "$app/AndroidManifest.xml" -A "$work/assets" \
    --min-sdk-version 33 --target-sdk-version 37 --java "$work/gen" "$work/res.zip"
cat > "$work/classes/com/android/tools/test_config.properties" <<EOF
android_merged_manifest=$app/AndroidManifest.xml
android_resource_apk=$work/app.apk
android_merged_assets=$work/assets
android_custom_package=app.dongledrop
EOF
cp="$work/classes:$(find "$work/lib" -name '*.jar' | sort | tr '\n' ':')$ANDROID_JAR"
javac -nowarn -d "$work/classes" -classpath "$cp" $(find "$app/src" "$work/gen" "$here/src" -name '*.java')
opens=
for p in java.base/java.lang java.base/java.lang.reflect java.base/java.util java.base/java.io java.base/java.net \
    java.base/java.security java.base/java.text java.base/jdk.internal.access java.desktop/java.awt.font; do
    opens="$opens --add-opens $p=ALL-UNNAMED"
done
[ $# -gt 0 ] || set -- Flow Shots
java $opens -Drobolectric.offline=true "-Drobolectric.dependency.dir=$work/sdk" "-Dscreens=$app/out/screens" \
    -classpath "$cp" org.junit.runner.JUnitCore $(printf 'app.dongledrop.%s ' "$@")
