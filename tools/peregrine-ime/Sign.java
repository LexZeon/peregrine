import com.android.apksig.ApkSigner;

import java.io.File;
import java.io.FileInputStream;
import java.io.InputStream;
import java.security.KeyStore;
import java.security.PrivateKey;
import java.security.cert.X509Certificate;
import java.util.Collections;

/** 用 apksig 给 APK 签 v2 + v3 名：java -cp apksig.jar Sign.java 密钥库 口令 别名 输入 输出 */
public class Sign {
    public static void main(String[] args) throws Exception {
        char[] password = args[1].toCharArray();
        KeyStore store = KeyStore.getInstance("PKCS12");
        try (InputStream in = new FileInputStream(args[0])) {
            store.load(in, password);
        }
        PrivateKey key = (PrivateKey) store.getKey(args[2], password);
        X509Certificate cert = (X509Certificate) store.getCertificate(args[2]);
        ApkSigner.SignerConfig signer =
                new ApkSigner.SignerConfig.Builder("peregrine", key, Collections.singletonList(cert)).build();
        new ApkSigner.Builder(Collections.singletonList(signer))
                .setInputApk(new File(args[3]))
                .setOutputApk(new File(args[4]))
                .setMinSdkVersion(29)
                .setV1SigningEnabled(false)
                .setV2SigningEnabled(true)
                .setV3SigningEnabled(true)
                .build()
                .sign();
    }
}
