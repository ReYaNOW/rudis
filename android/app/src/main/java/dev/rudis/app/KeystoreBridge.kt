package dev.rudis.app

import android.content.Context
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyPermanentlyInvalidatedException
import android.security.keystore.KeyProperties
import java.io.File
import java.io.FileOutputStream
import java.nio.file.Files
import java.nio.file.StandardCopyOption
import java.security.InvalidKeyException
import java.security.KeyStore
import java.security.MessageDigest
import java.security.UnrecoverableEntryException
import java.security.UnrecoverableKeyException
import javax.crypto.AEADBadTagException
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/**
 * Thrown when an encrypted secret or its AndroidKeyStore key is corrupted or invalidated.
 * The class name contains `"Corrupted"` so `classify_keystore_error` in `jni_entry.rs`
 * maps it directly to `SecretStoreError::Corrupted`.
 */
class KeystoreCorruptedException(
    message: String,
    cause: Throwable? = null,
) : RuntimeException(
    if (message.contains("Corrupted")) message else "Corrupted: $message",
    cause,
)

/**
 * Thrown when AndroidKeyStore itself is unavailable.
 * The class name contains `"Unavailable"` so `classify_keystore_error` in `jni_entry.rs`
 * maps it directly to `SecretStoreError::Unavailable`.
 */
class KeystoreUnavailableException(
    message: String,
    cause: Throwable? = null,
) : RuntimeException(
    if (message.contains("Unavailable")) message else "Unavailable: $message",
    cause,
)

/**
 * Abstract crypto/keystore backend so [KeystoreEngine] can be unit-tested on JVM
 * without AndroidKeyStore.
 */
internal interface KeystoreBackend {
    fun hasAlias(alias: String): Boolean
    fun deleteAlias(alias: String)
    fun encrypt(alias: String, plaintext: ByteArray): Pair<ByteArray, ByteArray>
    fun decrypt(alias: String, iv: ByteArray, ciphertext: ByteArray): ByteArray
}

/**
 * Pure JVM-testable AES-256-GCM secret storage engine.
 *
 * File format: `(iv[12] || ciphertext+tag)` stored in private `0600` files.
 * On `AEADBadTagException`, `KeyPermanentlyInvalidatedException`, missing alias for an
 * existing file, or truncated payload (`< IV_LEN + GCM_TAG_LEN_BYTES`), BOTH the file
 * and the keystore alias are deleted before throwing [KeystoreCorruptedException].
 */
internal class KeystoreEngine(
    private val storageDir: File,
    private val backend: KeystoreBackend,
) {
    companion object {
        const val IV_LEN = 12
        const val GCM_TAG_BITS = 128
        const val GCM_TAG_LEN_BYTES = GCM_TAG_BITS / 8
        const val MIN_PAYLOAD_BYTES = IV_LEN + GCM_TAG_LEN_BYTES
        private const val ALIAS_PREFIX = "rudis_secret_"

        fun aliasForKey(key: String): String = "$ALIAS_PREFIX${sha256Hex(key)}"

        fun fileNameForKey(key: String): String = "${sha256Hex(key)}.bin"

        private fun sha256Hex(input: String): String {
            val digest = MessageDigest.getInstance("SHA-256")
                .digest(input.toByteArray(Charsets.UTF_8))
            val sb = StringBuilder(digest.size * 2)
            for (b in digest) {
                sb.append(Character.forDigit((b.toInt() ushr 4) and 0xF, 16))
                sb.append(Character.forDigit(b.toInt() and 0xF, 16))
            }
            return sb.toString()
        }
    }

    private fun secretFile(key: String): File = File(storageDir, fileNameForKey(key))

    @Synchronized
    fun saveSecret(key: String, bytes: ByteArray) {
        require(key.isNotBlank()) { "Secret key must not be blank" }
        if (!storageDir.exists()) {
            storageDir.mkdirs()
            applyOwnerOnlyDirPermissions(storageDir)
        }
        val alias = aliasForKey(key)
        val (iv, ciphertext) = try {
            backend.encrypt(alias, bytes)
        } catch (e: Throwable) {
            if (isKeyCorruptedOrInvalidated(e)) {
                cleanupCorrupted(secretFile(key), alias)
                // Retry once with a fresh key on save after invalidation or corruption.
                backend.encrypt(alias, bytes)
            } else {
                throw e
            }
        }
        if (iv.size != IV_LEN) {
            throw IllegalStateException("Unexpected GCM IV length: ${iv.size}")
        }
        val target = secretFile(key)
        val tmp = File(storageDir, ".${target.name}.tmp")
        try {
            FileOutputStream(tmp).use { out ->
                out.write(iv)
                out.write(ciphertext)
                out.fd.sync()
            }
            applyOwnerOnlyFilePermissions(tmp)
            try {
                Files.move(
                    tmp.toPath(),
                    target.toPath(),
                    StandardCopyOption.REPLACE_EXISTING,
                    StandardCopyOption.ATOMIC_MOVE,
                )
            } catch (_: Exception) {
                Files.move(
                    tmp.toPath(),
                    target.toPath(),
                    StandardCopyOption.REPLACE_EXISTING,
                )
            }
            applyOwnerOnlyFilePermissions(target)
        } finally {
            if (tmp.exists()) {
                tmp.delete()
            }
        }
    }

    @Synchronized
    fun loadSecret(key: String): ByteArray? {
        require(key.isNotBlank()) { "Secret key must not be blank" }
        val file = secretFile(key)
        if (!file.exists()) {
            return null
        }
        val alias = aliasForKey(key)
        val raw = file.readBytes()
        if (raw.size < MIN_PAYLOAD_BYTES) {
            cleanupCorrupted(file, alias)
            throw KeystoreCorruptedException(
                "Corrupted secret payload for '$key': length ${raw.size} < $MIN_PAYLOAD_BYTES",
            )
        }
        if (!backend.hasAlias(alias)) {
            cleanupCorrupted(file, alias)
            throw KeystoreCorruptedException(
                "Corrupted keystore state for '$key': key alias missing",
            )
        }
        val iv = raw.copyOfRange(0, IV_LEN)
        val ciphertext = raw.copyOfRange(IV_LEN, raw.size)
        return try {
            backend.decrypt(alias, iv, ciphertext)
        } catch (e: AEADBadTagException) {
            cleanupCorrupted(file, alias)
            throw KeystoreCorruptedException(
                "Corrupted keystore secret (AEADBadTagException) for '$key'",
                e,
            )
        } catch (e: KeystoreCorruptedException) {
            cleanupCorrupted(file, alias)
            throw e
        } catch (e: Throwable) {
            if (isKeyCorruptedOrInvalidated(e)) {
                cleanupCorrupted(file, alias)
                throw KeystoreCorruptedException(
                    "Corrupted keystore key (${e.javaClass.simpleName}) for '$key'",
                    e,
                )
            }
            throw e
        }
    }

    private fun isKeyCorruptedOrInvalidated(e: Throwable): Boolean =
        e is KeyPermanentlyInvalidatedException ||
            e is UnrecoverableKeyException ||
            e is UnrecoverableEntryException ||
            e is InvalidKeyException ||
            e.javaClass.simpleName == "KeyPermanentlyInvalidatedException"

    @Synchronized
    fun deleteSecret(key: String) {
        require(key.isNotBlank()) { "Secret key must not be blank" }
        val file = secretFile(key)
        val alias = aliasForKey(key)
        cleanupCorrupted(file, alias)
    }

    private fun cleanupCorrupted(file: File, alias: String) {
        runCatching {
            if (file.exists()) {
                file.delete()
            }
        }
        runCatching {
            backend.deleteAlias(alias)
        }
    }

    private fun applyOwnerOnlyFilePermissions(file: File) {
        file.setReadable(false, false)
        file.setReadable(true, true)
        file.setWritable(false, false)
        file.setWritable(true, true)
        file.setExecutable(false, false)
    }

    private fun applyOwnerOnlyDirPermissions(dir: File) {
        dir.setReadable(false, false)
        dir.setReadable(true, true)
        dir.setWritable(false, false)
        dir.setWritable(true, true)
        dir.setExecutable(false, false)
        dir.setExecutable(true, true)
    }
}

private class AndroidKeystoreBackend : KeystoreBackend {
    companion object {
        private const val PROVIDER = "AndroidKeyStore"
        private const val TRANSFORMATION = "AES/GCM/NoPadding"
    }

    private fun loadKeyStore(): KeyStore = try {
        KeyStore.getInstance(PROVIDER).apply { load(null) }
    } catch (e: Exception) {
        throw KeystoreUnavailableException("AndroidKeyStore Unavailable: ${e.message}", e)
    }

    override fun hasAlias(alias: String): Boolean {
        val ks = loadKeyStore()
        return ks.containsAlias(alias)
    }

    override fun deleteAlias(alias: String) {
        val ks = loadKeyStore()
        if (ks.containsAlias(alias)) {
            ks.deleteEntry(alias)
        }
    }

    override fun encrypt(alias: String, plaintext: ByteArray): Pair<ByteArray, ByteArray> {
        val key = getOrCreateKey(alias)
        val cipher = Cipher.getInstance(TRANSFORMATION)
        cipher.init(Cipher.ENCRYPT_MODE, key)
        val ciphertext = cipher.doFinal(plaintext)
        return Pair(cipher.iv, ciphertext)
    }

    override fun decrypt(alias: String, iv: ByteArray, ciphertext: ByteArray): ByteArray {
        val ks = loadKeyStore()
        val key = ks.getKey(alias, null) as? SecretKey
            ?: throw KeystoreCorruptedException("Corrupted keystore entry: missing SecretKey for $alias")
        val cipher = Cipher.getInstance(TRANSFORMATION)
        cipher.init(Cipher.DECRYPT_MODE, key, GCMParameterSpec(KeystoreEngine.GCM_TAG_BITS, iv))
        return cipher.doFinal(ciphertext)
    }

    private fun getOrCreateKey(alias: String): SecretKey {
        val ks = loadKeyStore()
        if (ks.containsAlias(alias)) {
            val existing = ks.getKey(alias, null) as? SecretKey
            if (existing != null) {
                return existing
            }
            ks.deleteEntry(alias)
        }
        val generator = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, PROVIDER)
        val spec = KeyGenParameterSpec.Builder(
            alias,
            KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT,
        )
            .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
            .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
            .setKeySize(256)
            .setRandomizedEncryptionRequired(true)
            .setUserAuthenticationRequired(false)
            .build()
        generator.init(spec)
        return generator.generateKey()
    }
}

/**
 * Rust -> Kotlin JNI bridge for `AndroidSecretStore` (`crates/rudis-android/src/jni_entry.rs`).
 * Kept by `android/app/proguard-rules.pro`.
 */
object KeystoreBridge {

    private const val SECRETS_DIR_NAME = "keystore_secrets"
    private val backend: KeystoreBackend = AndroidKeystoreBackend()

    private fun engineFor(context: Context): KeystoreEngine =
        KeystoreEngine(File(context.filesDir, SECRETS_DIR_NAME), backend)

    @JvmStatic
    @Synchronized
    fun saveSecret(context: Context, key: String, bytes: ByteArray) {
        engineFor(context).saveSecret(key, bytes)
    }

    @JvmStatic
    @Synchronized
    fun loadSecret(context: Context, key: String): ByteArray? =
        engineFor(context).loadSecret(key)

    @JvmStatic
    @Synchronized
    fun deleteSecret(context: Context, key: String) {
        engineFor(context).deleteSecret(key)
    }
}
