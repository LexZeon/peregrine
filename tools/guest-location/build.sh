#!/bin/sh
# 构建定位模拟的验证工具 locprobe.apk（不进仓库）。工具链和 tools/peregrine-ime/build.sh 一样，用同样的环境变量：
#   JAVA_HOME、R8_JAR、AAPT2、APKSIG_JAR、FRAMEWORK_RES
# 用法：
#   sh build.sh                                   → ./locprobe.apk
#   peregrine install -g locprobe.apk
#   peregrine shell am start -n io.github.lexzeon.peregrine.locprobe/.Probe
#   peregrine location 31.2304 121.4737           → 几秒内 logcat -s PeregrineLoc 里出现这个位置
set -e
: "${JAVA_HOME:?}" "${R8_JAR:?}" "${AAPT2:?}" "${APKSIG_JAR:?}" "${FRAMEWORK_RES:?}"
cd "$(dirname "$0")"
OUT=$PWD/locprobe.apk
WORK=$(mktemp -d)
"$JAVA_HOME/bin/javac" --release 8 -nowarn -encoding UTF-8 -d "$WORK/stubs" $(find stubs -name '*.java')
"$JAVA_HOME/bin/javac" --release 8 -encoding UTF-8 -cp "$WORK/stubs" -d "$WORK/classes" $(find src -name '*.java')
(cd "$WORK/stubs" && "$JAVA_HOME/bin/jar" cf ../stubs.jar .)
mkdir "$WORK/dex"
"$JAVA_HOME/bin/java" -cp "$R8_JAR" com.android.tools.r8.D8 --release --min-api 29 \
    --lib "$JAVA_HOME" --classpath "$WORK/stubs.jar" --output "$WORK/dex" $(find "$WORK/classes" -name '*.class')
"$AAPT2" link -I "$FRAMEWORK_RES" --manifest AndroidManifest.xml \
    --min-sdk-version 29 --target-sdk-version 35 --version-code 1 --version-name 1.0 -o "$WORK/unsigned.apk"
(cd "$WORK/dex" && zip -q -X ../unsigned.apk classes.dex)
"$JAVA_HOME/bin/keytool" -genkeypair -keystore "$WORK/key.p12" -storetype PKCS12 -storepass peregrine \
    -alias peregrine -keyalg EC -groupname secp256r1 -validity 36500 -dname "CN=Peregrine" >/dev/null 2>&1
"$JAVA_HOME/bin/java" -cp "$APKSIG_JAR" ../peregrine-ime/Sign.java "$WORK/key.p12" peregrine peregrine "$WORK/unsigned.apk" "$OUT"
rm -rf "$WORK"
ls -l "$OUT"
