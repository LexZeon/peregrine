#!/bin/sh
# 构建「用电脑的输入法」peregrine-ime.apk。产物提交在仓库里（peregrine-runtime 用 include_bytes! 带上它，
# 开机整备时装进安卓），改了这里的代码之后重新跑一遍。
#
# 需要下面这些，都是官方发布的，放在哪都行，用环境变量告诉脚本：
#   JAVA_HOME      JDK 17 以上（比如 Eclipse Temurin 21）
#   R8_JAR         Google Maven 上的 com.android.tools:r8（里面有 d8）
#   AAPT2          Google Maven 上的 com.android.tools.build:aapt2（按系统选 osx / windows / linux 那个 jar，解出 aapt2）
#   APKSIG_JAR     Google Maven 上的 com.android.tools.build:apksig
#   FRAMEWORK_RES  安卓的 framework-res.apk（开着一台安卓时
#                  peregrine pull /system/framework/framework-res.apk framework-res.apk）
# 不需要安卓 SDK：编译时用 stubs/ 里几个框架类的空壳，运行时用安卓里真的那些。
set -eu
cd "$(dirname "$0")"
: "${JAVA_HOME:?}" "${R8_JAR:?}" "${AAPT2:?}" "${APKSIG_JAR:?}" "${FRAMEWORK_RES:?}"
OUT=../../crates/peregrine-runtime/assets/peregrine-ime.apk
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
mkdir -p "$WORK/stubs" "$WORK/classes" "$WORK/dex"

"$JAVA_HOME/bin/javac" --release 8 -nowarn -encoding UTF-8 -d "$WORK/stubs" $(find stubs -name '*.java')
"$JAVA_HOME/bin/javac" --release 8 -encoding UTF-8 -cp "$WORK/stubs" -d "$WORK/classes" $(find src -name '*.java')
(cd "$WORK/stubs" && "$JAVA_HOME/bin/jar" cf ../stubs.jar .)
"$JAVA_HOME/bin/java" -cp "$R8_JAR" com.android.tools.r8.D8 --release --min-api 29 \
    --lib "$JAVA_HOME" --classpath "$WORK/stubs.jar" --output "$WORK/dex" $(find "$WORK/classes" -name '*.class')

"$AAPT2" compile --dir res -o "$WORK/res.zip"
"$AAPT2" link -I "$FRAMEWORK_RES" --manifest AndroidManifest.xml -R "$WORK/res.zip" \
    --min-sdk-version 29 --target-sdk-version 35 --version-code 1 --version-name 1.0 -o "$WORK/unsigned.apk"
(cd "$WORK/dex" && zip -q -X ../unsigned.apk classes.dex)

# 每次现生成一把签名用的钥匙，不进仓库：输入法没有要保留的数据，主机发现签名对不上就先卸再装。
"$JAVA_HOME/bin/keytool" -genkeypair -keystore "$WORK/key.p12" -storetype PKCS12 -storepass peregrine \
    -alias peregrine -keyalg EC -groupname secp256r1 -validity 36500 -dname "CN=Peregrine" >/dev/null 2>&1
"$JAVA_HOME/bin/java" -cp "$APKSIG_JAR" Sign.java "$WORK/key.p12" peregrine peregrine "$WORK/unsigned.apk" "$OUT"
ls -l "$OUT"
