package io.wolftown.kaiku.data.keydevice

import io.wolftown.kaiku.data.api.ApprovalApi
import io.wolftown.kaiku.data.auth.RemovedPhonePush
import io.wolftown.kaiku.data.auth.dropAfterKeyGone
import io.wolftown.kaiku.data.repository.AuthRepository
import io.wolftown.kaiku.domain.model.KeyDeviceStatus
import java.util.logging.Logger
import javax.inject.Inject
import javax.inject.Singleton
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull

/** How "Set this phone up again" ended. Only [DONE] and [NOT_FORGOTTEN] changed anything; after both the app is signed out. */
enum class SetUpAgain {
    /** Removed from the account, key and record deleted, signed out. */
    DONE,
    /** Android shows this phone's key again: there is no reason to give it up. */
    KEY_FOUND,
    /** The server did not confirm the removal: everything stays. */
    NOT_REMOVED,
    /** Removed from the account, but the phone could not delete its record; the next try does only that ([KeyInvalidation.deletionOwed]). */
    NOT_FORGOTTEN,
    /** No active key of a signed-in account on this phone, or the Keystore gives no answer at all. */
    NOT_POSSIBLE,
}

/**
 * B.1: Android invalidated K_approve (the screen lock was removed); a key that merely cannot be
 * found or used right now never comes here. Wherever a
 * signature found out, the device is reported while a session still works (the
 * unsigned `invalidated` route; the server revokes it and notifies), and the key
 * and its metadata are forgotten. Never replaced silently: the phone is set up again.
 *
 * Only the key the signature was asked for is forgotten, and only while the stored record still
 * names it: a record made for another key meanwhile is not touched.
 *
 * [setUpAgain] takes the same way for a key that stays missing, only on the person's own word.
 */
@Singleton
class KeyInvalidation @Inject constructor(
    private val approvalApi: ApprovalApi,
    private val keyDevices: KeyDeviceRepository,
    private val authRepository: AuthRepository,
    private val removedPush: RemovedPhonePush = RemovedPhonePush { },
) {
    /**
     * The record of a phone the server has removed for [setUpAgain] while the phone could not
     * delete it. In memory: after a restart "Confirm it's you" asks the server and deletes it.
     */
    @Volatile
    private var removedAtServer: StoredKeyDevice? = null

    private companion object {
        val logger: Logger = Logger.getLogger("KeyInvalidation")
        const val REPORT_TIMEOUT_MS = 5_000L
    }

    /**
     * [keyId]: the key the failed signature named (null: its record named none). Runs to the end
     * even when the screen that found out is left meanwhile: the report is bounded.
     */
    suspend fun handle(keyId: String?) = withContext(NonCancellable) {
        val about = keyDevices.record.value?.takeIf { it.keyId == keyId } ?: return@withContext
        try {
            val id = about.device.keyDeviceId
            if (id != null && about.phase == KeyDevicePhase.ACTIVE && authRepository.hasLiveSession()) {
                try {
                    withTimeoutOrNull(REPORT_TIMEOUT_MS) { approvalApi.reportInvalidated(id) }
                } catch (e: Exception) {
                    logger.warning("Invalidated key not reported: ${e.javaClass.simpleName}")
                }
            }
        } finally {
            keyDevices.forget(about, Forget.KEY_INVALIDATED)
        }
    }

    /**
     * Whether [setUpAgain] can work now: the report that removes this phone from the account needs
     * no signature, but a running session. Signed out, only the key itself could remove it.
     */
    fun canSetUpAgain(): Boolean = deletionOwed() || removable() != null

    /** The server has removed this phone, and only its own record is still to be deleted; no session is needed for that. */
    fun deletionOwed(): Boolean = removed() != null

    private fun removed(): StoredKeyDevice? = removedAtServer?.let { gone -> keyDevices.record.value?.takeIf { it sameAs gone } }

    private fun removable(): StoredKeyDevice? = keyDevices.record.value
        ?.takeIf {
            it.phase == KeyDevicePhase.ACTIVE && it.device.keyDeviceId != null &&
                keyDevices.current() is KeyDeviceState.Active && authRepository.hasLiveSession()
        }

    /**
     * The person decided to give up a key that Android does not find any more: this phone is
     * removed from the account, its record and what is left of the key are deleted, and the app
     * signs out, so that the phone can be set up again. Unlike [handle], where the key is known to
     * be dead, each step needs the one before: a key that is there again, or a server that does
     * not confirm the removal, leaves everything as it is. Runs to the end once started.
     */
    suspend fun setUpAgain(): SetUpAgain = withContext(NonCancellable) {
        removed()?.let { gone ->
            if (!keyDevices.forget(gone, Forget.KEY_INVALIDATED).done) return@withContext SetUpAgain.NOT_FORGOTTEN
            // The sign-out back then kept the push registration, as for any key that is still stored.
            removedPush.dropAfterKeyGone(gone.device.userId)
            return@withContext SetUpAgain.DONE
        }
        val about = removable() ?: return@withContext SetUpAgain.NOT_POSSIBLE
        val id = about.device.keyDeviceId ?: return@withContext SetUpAgain.NOT_POSSIBLE
        when (keyDevices.keyPresent(about)) {
            true -> return@withContext SetUpAgain.KEY_FOUND
            null -> return@withContext SetUpAgain.NOT_POSSIBLE
            false -> Unit
        }
        val removed = try {
            withTimeoutOrNull(REPORT_TIMEOUT_MS) { approvalApi.reportInvalidated(id) }
        } catch (e: Exception) {
            logger.warning("Missing key not reported: ${e.javaClass.simpleName}")
            null
        }
        if (removed?.id != id || removed.state != KeyDeviceStatus.REVOKED) return@withContext SetUpAgain.NOT_REMOVED
        val forgotten = keyDevices.forget(about, Forget.KEY_INVALIDATED).done
        if (!forgotten) removedAtServer = about
        // The server ended this session with the removal; the app follows, whatever the phone could delete.
        authRepository.logout()
        if (forgotten) SetUpAgain.DONE else SetUpAgain.NOT_FORGOTTEN
    }
}
