package io.wolftown.kaiku.ui.scan

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class CameraPermissionTest {
    @Test fun `the settings are offered only once Android stopped asking`() {
        assertTrue(cameraBlocked(granted = false, mayAskAgain = false))
        assertFalse(cameraBlocked(granted = false, mayAskAgain = true))
        assertFalse(cameraBlocked(granted = true, mayAskAgain = false))
    }
}
