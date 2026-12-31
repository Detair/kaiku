package io.wolftown.kaiku.data.auth

import io.wolftown.kaiku.data.local.TokenStorage
import io.wolftown.kaiku.data.ws.RealtimeConnectionManager
import io.wolftown.kaiku.testutil.InMemorySharedPreferences
import io.wolftown.kaiku.testutil.saveTokens
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.advanceTimeBy
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

@OptIn(ExperimentalCoroutinesApi::class)
class OwedWriterTest {

    private val disk = InMemorySharedPreferences()
    private val tokens = TokenStorage(disk).apply { saveTokens("access-1", "refresh-1", 900, "u1") }

    private fun TestScope.writer() = OwedWriter(tokens, backgroundScope, StandardTestDispatcher(testScheduler))

    private fun rotateOnFullDisk() {
        disk.failingCommits = 1
        assertTrue(tokens.saveTokensIfRefreshTokenIs("refresh-1", "access-2", "refresh-2", 900, "u1"))
        assertTrue(tokens.isWriteOwed())
    }

    private fun afterRestart(): String? {
        disk.restart()
        return TokenStorage(disk).getRefreshToken()
    }

    @Test fun `rotated tokens that could not be written are written soon without any request`() = runTest {
        writer().start()
        runCurrent()
        rotateOnFullDisk()
        // The first try fails as well (its write and the write-back), the second one gets through.
        disk.failingCommits = 2
        advanceTimeBy(RealtimeConnectionManager.REFRESH_RETRY_MS + 1)
        assertTrue(tokens.isWriteOwed())
        advanceTimeBy(RealtimeConnectionManager.REFRESH_RETRY_MS)
        runCurrent()
        assertFalse(tokens.isWriteOwed())
        assertEquals("refresh-2", afterRestart())
    }

    @Test fun `a sign-out that could not be written is written soon`() = runTest {
        writer().start()
        disk.failingCommits = 1
        assertFalse(tokens.clear())
        advanceTimeBy(RealtimeConnectionManager.REFRESH_RETRY_MS + 1)
        runCurrent()
        assertFalse(tokens.isWriteOwed())
        assertEquals(null, afterRestart())
    }

    @Test fun `the app going to the background writes at once`() = runTest {
        val writer = writer()
        rotateOnFullDisk()
        writer.now()
        runCurrent()
        assertEquals("refresh-2", afterRestart())
    }
}
