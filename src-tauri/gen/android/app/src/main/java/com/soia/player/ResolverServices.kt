package com.soia.player

import android.content.Context
import android.net.wifi.WifiManager
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.Base64
import androidx.annotation.Keep
import java.security.KeyStore
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

@Keep
class ResolverServices(private val context: Context) {
    private val lock by lazy {
        checkNotNull(context.getSystemService(WifiManager::class.java)).createMulticastLock("Soia:YtResolver")
    }

    fun multicast(active: Boolean) {
        if (active) lock.acquire() else lock.release()
    }

    private val alias = "Soia.YtResolver"
    private val store by lazy { KeyStore.getInstance("AndroidKeyStore").apply { load(null) } }
    private val prefs by lazy { context.getSharedPreferences(alias, Context.MODE_PRIVATE) }

    private fun createKey(): SecretKey {
        val generator = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore")
        generator.init(KeyGenParameterSpec.Builder(alias,
            KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
            .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
            .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
            .build())
        return generator.generateKey()
    }

    // Bind the encrypted entry to both the confirmed base URL and the resolver instance.
    @Synchronized
    fun token(action: String, account: String, value: String): String? {
        if (action == "remove") {
            check(prefs.edit().remove(account).commit())
            return null
        }
        val key = store.getKey(alias, null) as? SecretKey
        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        if (action == "load") {
            val entry = prefs.getString(account, null) ?: return null
            if (key == null) return null
            val data = Base64.decode(entry, Base64.NO_WRAP)
            cipher.init(Cipher.DECRYPT_MODE, key, GCMParameterSpec(128, data, 0, 12))
            cipher.updateAAD(account.toByteArray())
            return String(cipher.doFinal(data, 12, data.size - 12), Charsets.UTF_8)
        }
        require(action == "store")
        cipher.init(Cipher.ENCRYPT_MODE, key ?: createKey())
        cipher.updateAAD(account.toByteArray())
        check(cipher.iv.size == 12)
        val entry = Base64.encodeToString(cipher.iv + cipher.doFinal(value.toByteArray()), Base64.NO_WRAP)
        check(prefs.edit().putString(account, entry).commit())
        return null
    }
}
