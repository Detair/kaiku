package io.wolftown.kaiku.data.auth

import io.wolftown.kaiku.data.local.OwedWrite
import io.wolftown.kaiku.data.local.TokenStorage
import io.wolftown.kaiku.data.ws.RealtimeConnectionManager
import io.wolftown.kaiku.di.AuthCoroutineScope
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.util.concurrent.atomic.AtomicBoolean
import javax.inject.Inject
import javax.inject.Singleton

/**
 * Gets into storage soon what [TokenStorage] could not write ([TokenStorage.owed]). An app that
 * ends before rotated tokens are stored starts with a refresh token the server has seen already,
 * and the server then ends the session. So the write is tried again at the pace of an owed
 * refresh for as long as it is owed, by every request before it goes out, and when the app goes
 * to the background ([now]).
 */
@Singleton
class OwedWriter internal constructor(
    private val tokenStorage: TokenStorage,
    private val scope: CoroutineScope,
    private val io: CoroutineDispatcher,
) {
    @Inject
    constructor(tokenStorage: TokenStorage, @AuthCoroutineScope scope: CoroutineScope) : this(tokenStorage, scope, Dispatchers.IO)

    private val started = AtomicBoolean(false)

    /** Starts watching; idempotent. */
    fun start() {
        if (!started.compareAndSet(false, true)) return
        scope.launch {
            tokenStorage.owed.collectLatest { owed ->
                if (owed == OwedWrite.NONE) return@collectLatest
                var tries = 0
                while (true) {
                    delay(
                        if (tries++ < RealtimeConnectionManager.REFRESH_QUICK_RETRIES) {
                            RealtimeConnectionManager.REFRESH_RETRY_MS
                        } else {
                            RealtimeConnectionManager.REFRESH_SLOW_RETRY_MS
                        },
                    )
                    if (withContext(io) { tokenStorage.writeOwed() }) break
                }
            }
        }
    }

    /** Tries at once, without making the caller wait. */
    fun now() {
        if (tokenStorage.isWriteOwed()) scope.launch(io) { tokenStorage.writeOwed() }
    }
}
