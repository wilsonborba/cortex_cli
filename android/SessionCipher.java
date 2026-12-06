package com.asodya.cortex.cli;

import android.security.keystore.KeyGenParameterSpec;
import android.security.keystore.KeyProperties;
import java.io.ByteArrayOutputStream;
import java.security.KeyStore;
import java.security.Security;
import java.util.Arrays;
import javax.crypto.Cipher;
import javax.crypto.KeyGenerator;
import javax.crypto.SecretKey;
import javax.crypto.spec.GCMParameterSpec;

/** Runs as the Termux UID. The session key never leaves Android Keystore. */
public final class SessionCipher {
    private static final String PROVIDER = "AndroidKeyStore";
    private static final String ALIAS = "com.asodya.cortex.cli.session.v1";

    public static void main(String[] args) {
        try {
            // Keystore 1 (Android 8–11) obtains its application context from
            // ActivityThread. A standalone app_process has no application yet.
            if (android.os.Build.VERSION.SDK_INT < 31) {
                if (android.os.Looper.getMainLooper() == null) {
                    android.os.Looper.prepareMainLooper();
                }
                Class.forName("android.app.ActivityThread").getMethod("systemMain").invoke(null);
            }
            if (Security.getProvider(PROVIDER) == null) {
                String name = android.os.Build.VERSION.SDK_INT >= 31
                    ? "android.security.keystore2.AndroidKeyStoreProvider"
                    : "android.security.keystore.AndroidKeyStoreProvider";
                Class.forName(name).getMethod("install").invoke(null);
            }
            KeyStore store = KeyStore.getInstance(PROVIDER);
            store.load(null);
            boolean encrypt = args.length == 1 && "encrypt".equals(args[0]);
            if (!encrypt && !(args.length == 1 && "decrypt".equals(args[0]))) {
                throw new IllegalArgumentException();
            }
            SecretKey key = (SecretKey) store.getKey(ALIAS, null);
            if (key == null && encrypt) {
                KeyGenerator generator = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, PROVIDER);
                generator.init(new KeyGenParameterSpec.Builder(ALIAS,
                        KeyProperties.PURPOSE_ENCRYPT | KeyProperties.PURPOSE_DECRYPT)
                    .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                    .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                    .setKeySize(256).build());
                key = generator.generateKey();
            }
            ByteArrayOutputStream buffer = new ByteArrayOutputStream();
            byte[] chunk = new byte[2048];
            int count;
            while ((count = System.in.read(chunk)) != -1) {
                if (buffer.size() + count > 65536) throw new IllegalArgumentException();
                buffer.write(chunk, 0, count);
            }
            byte[] value = buffer.toByteArray();
            Cipher cipher = Cipher.getInstance("AES/GCM/NoPadding");
            if (encrypt) {
                cipher.init(Cipher.ENCRYPT_MODE, key);
                byte[] nonce = cipher.getIV();
                if (nonce.length != 12) throw new IllegalStateException();
                byte[] ciphertext = cipher.doFinal(value);
                System.out.write(nonce);
                System.out.write(ciphertext);
            } else {
                if (value.length < 28) throw new IllegalArgumentException();
                cipher.init(Cipher.DECRYPT_MODE, key, new GCMParameterSpec(128, Arrays.copyOf(value, 12)));
                System.out.write(cipher.doFinal(value, 12, value.length - 12));
            }
            System.out.flush();
            System.exit(0);
        } catch (Exception e) {
            System.exit(1);
        }
    }
}
