package io.wolftown.kaiku.di

import android.content.Context
import android.content.SharedPreferences
import androidx.security.crypto.EncryptedSharedPreferences
import androidx.security.crypto.MasterKey
import dagger.Module
import dagger.Provides
import dagger.hilt.InstallIn
import dagger.hilt.android.qualifiers.ApplicationContext
import dagger.hilt.components.SingletonComponent
import io.wolftown.kaiku.data.local.KeystoreValueCipher
import io.wolftown.kaiku.data.local.KeystoreWrappedPreferences
import io.wolftown.kaiku.data.local.LegacyTokenMigration
import io.wolftown.kaiku.data.local.TokenStorage
import java.io.File
import javax.inject.Singleton

@Module
@InstallIn(SingletonComponent::class)
object StorageModule {

    /** Plain file holding only Keystore-encrypted values (`MODE_PRIVATE`; backups are off). */
    private const val SESSION_FILE = "kaiku_session_v2"

    /** The old `security-crypto` store, read once for the move and then deleted. */
    private const val LEGACY_FILE = "kaiku_secure_prefs"

    /** The key-device record, encrypted under the same Keystore key; it outlives sign-outs and lapses. */
    internal const val KEY_DEVICE_FILE = "kaiku_key_device"

    /** Whether anything is stored that only the present storage key can read. */
    internal fun holdsEncryptedValues(context: Context): Boolean =
        listOf(SESSION_FILE, KEY_DEVICE_FILE).any { context.getSharedPreferences(it, Context.MODE_PRIVATE).all.isNotEmpty() }

    private const val APP_STATE_FILE = "kaiku_app_state"

    private fun legacyFile(context: Context) = File(context.applicationInfo.dataDir, "shared_prefs/$LEGACY_FILE.xml")

    /** Starts whose session move failed on the write side (bounded retry, LegacyTokenMigration). */
    private const val KEY_MIGRATION_FAILED_WRITES = "legacy_migration_failed_writes"

    /**
     * The session store: values encrypted under the AndroidKeyStore key
     * `kaiku_storage_v1`. On first open after the upgrade, an existing
     * `kaiku_secure_prefs` is opened once with `security-crypto`, its session
     * copied over, and deleted; a damaged one is dropped and the person signs in
     * again (as before). `security-crypto` stays one release for this read only
     * (coordinator call 4) and is removed in the release after v1.0.
     */
    @Provides
    @Singleton
    fun provideSessionPreferences(
        @ApplicationContext context: Context
    ): SharedPreferences {
        val prefs = KeystoreWrappedPreferences(
            context.getSharedPreferences(SESSION_FILE, Context.MODE_PRIVATE),
            KeystoreValueCipher(context) { holdsEncryptedValues(context) },
        )
        val appState = context.getSharedPreferences(APP_STATE_FILE, Context.MODE_PRIVATE)
        val migrated = LegacyTokenMigration.run(
            legacyExists = legacyFile(context).exists(),
            openLegacy = { openLegacy(context) },
            deleteLegacy = { context.deleteSharedPreferences(LEGACY_FILE) },
            target = prefs,
            keys = TokenStorage.STORED_KEYS,
            failedWrites = appState.getInt(KEY_MIGRATION_FAILED_WRITES, 0),
            recordFailedWrites = { n -> appState.edit().putInt(KEY_MIGRATION_FAILED_WRITES, n).commit() },
        )
        if (!migrated) {
            // Flag for the UI to say "Please sign in again" on next launch.
            context.getSharedPreferences(APP_STATE_FILE, Context.MODE_PRIVATE)
                .edit()
                .putBoolean(TokenStorage.KEY_RESET_NOTICE, true)
                .apply()
        }
        return prefs
    }

    private fun openLegacy(context: Context): SharedPreferences {
        val masterKey = MasterKey.Builder(context)
            .setKeyScheme(MasterKey.KeyScheme.AES256_GCM)
            .build()
        return EncryptedSharedPreferences.create(
            context,
            LEGACY_FILE,
            masterKey,
            EncryptedSharedPreferences.PrefKeyEncryptionScheme.AES256_SIV,
            EncryptedSharedPreferences.PrefValueEncryptionScheme.AES256_GCM
        )
    }

    @Provides
    @Singleton
    fun provideTokenStorage(
        prefs: SharedPreferences,
        @ApplicationContext context: Context
    ): TokenStorage {
        // The app-state flag is also set above when the old store was lost at the move.
        val appState = context.getSharedPreferences(APP_STATE_FILE, Context.MODE_PRIVATE)
        return TokenStorage(prefs, appState) {
            // A sign-in or logout voids a move still pending after a failed write (durably: commit).
            LegacyTokenMigration.discardPending(
                legacyExists = legacyFile(context).exists(),
                deleteLegacy = { context.deleteSharedPreferences(LEGACY_FILE) },
                failedWrites = appState.getInt(KEY_MIGRATION_FAILED_WRITES, 0),
                recordFailedWrites = { n -> appState.edit().putInt(KEY_MIGRATION_FAILED_WRITES, n).commit() },
            )
        }
    }
}
