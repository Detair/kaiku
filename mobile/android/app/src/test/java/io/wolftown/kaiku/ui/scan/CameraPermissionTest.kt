package io.wolftown.kaiku.ui.scan

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class CameraPermissionTest {
    @Test fun `the settings are offered only once Android stopped asking`() {
        assertTrue(cameraBlocked(granted = false, mayAskAgain = false))
        assertFalse(cameraBlocked(granted = false, mayAskAgain = true))
        assertFalse(cameraBlocked(granted = true, mayAskAgain = false))
    }

    @Test fun `a phone without any settings screen is not an error`() {
        val none = { throw android.content.ActivityNotFoundException() }
        var opened = 0
        assertFalse(startFirst(none, none))
        assertTrue(startFirst(none, { opened++ }))
        assertTrue(startFirst({ opened++ }, { opened += 10 }))
        assertEquals(2, opened)
    }
}
