package io.wolftown.kaiku.ui.auth

import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.launch
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

@OptIn(ExperimentalCoroutinesApi::class)
class StorageGateRetryTest {

    @Test fun `the button and the automatic try share one try and open the app once`() = runTest {
        var tries = 0
        var opened = 0
        val retry = StorageGateRetry({ tries++; true }, { opened++ }, {}, StandardTestDispatcher(testScheduler))
        launch { retry.attempt() }
        launch { retry.attempt() }
        runCurrent()
        // The app opens: a tap meanwhile, and a late automatic try, do nothing more.
        assertTrue(retry.running)
        retry.attempt()
        assertEquals(1, tries)
        assertEquals(1, opened)
    }

    @Test fun `a try that fails says why and lets the next one start`() = runTest {
        var open = false
        val log = mutableListOf<String>()
        val retry = StorageGateRetry({ open }, { log += "open" }, { log += "closed" }, StandardTestDispatcher(testScheduler))
        retry.attempt()
        assertFalse(retry.running)
        open = true
        retry.attempt()
        assertEquals(listOf("closed", "open"), log)
    }

    /** The caller is the main thread: the try itself must not run there. */
    @Test fun `the store is read off the calling thread`() = runTest {
        val caller = Thread.currentThread()
        var reader: Thread? = null
        var opener: Thread? = null
        StorageGateRetry({ reader = Thread.currentThread(); true }, { opener = Thread.currentThread() }, {}).attempt()
        assertTrue(reader !== caller)
        assertEquals(caller, opener)
    }
}
