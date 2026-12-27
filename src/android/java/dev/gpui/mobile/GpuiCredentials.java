package dev.gpui.mobile;

import android.content.Context;
import android.content.SharedPreferences;
import android.security.keystore.KeyGenParameterSpec;
import android.security.keystore.KeyProperties;
import android.util.Base64;
import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.security.KeyStore;
import javax.crypto.Cipher;
import javax.crypto.KeyGenerator;
import javax.crypto.SecretKey;
import javax.crypto.spec.GCMParameterSpec;

/**
 * Stores GPUI's credentials in private preferences, encrypted with an AES-GCM key that never leaves
 * the Android Keystore. Called from Rust.
 */
public final class GpuiCredentials {
    private static final String NAME = "gpui-credentials";
    private static final String CIPHER = "AES/GCM/NoPadding";

    private GpuiCredentials() {}

    private static SharedPreferences preferences(Context context) {
        return context.getSharedPreferences(NAME, Context.MODE_PRIVATE);
    }

    private static SecretKey key() throws Exception {
        KeyStore store = KeyStore.getInstance("AndroidKeyStore");
        store.load(null);
        SecretKey key = (SecretKey) store.getKey(NAME, null);
        if (key != null) {
            return key;
        }
        KeyGenerator generator =
                KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore");
        generator.init(
                new KeyGenParameterSpec.Builder(
                                NAME,
                                KeyProperties.PURPOSE_ENCRYPT | KeyProperties.PURPOSE_DECRYPT)
                        .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                        .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                        .setKeySize(256)
                        .build());
        return generator.generateKey();
    }

    /** Replaces the secret of {@code service}, or removes it when {@code secret} is null. */
    public static void write(Context context, String service, byte[] secret) throws Exception {
        SharedPreferences.Editor editor = preferences(context).edit();
        if (secret == null) {
            editor.remove(service);
        } else {
            Cipher cipher = Cipher.getInstance(CIPHER);
            cipher.init(Cipher.ENCRYPT_MODE, key());
            // Binds the ciphertext to its service, so entries cannot be swapped.
            cipher.updateAAD(service.getBytes(StandardCharsets.UTF_8));
            byte[] encrypted = cipher.doFinal(secret);
            editor.putString(
                    service,
                    Base64.encodeToString(cipher.getIV(), Base64.NO_WRAP)
                            + ":"
                            + Base64.encodeToString(encrypted, Base64.NO_WRAP));
        }
        if (!editor.commit()) {
            throw new IOException("could not save the credentials");
        }
    }

    /** Returns the secret of {@code service}, or null when there is none. */
    public static byte[] read(Context context, String service) throws Exception {
        String stored = preferences(context).getString(service, null);
        if (stored == null) {
            return null;
        }
        String[] parts = stored.split(":");
        Cipher cipher = Cipher.getInstance(CIPHER);
        cipher.init(
                Cipher.DECRYPT_MODE,
                key(),
                new GCMParameterSpec(128, Base64.decode(parts[0], Base64.NO_WRAP)));
        cipher.updateAAD(service.getBytes(StandardCharsets.UTF_8));
        return cipher.doFinal(Base64.decode(parts[1], Base64.NO_WRAP));
    }
}
