package io.wolftown.kaiku.ui.voice

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class PictureRatioTest {
    @Test fun `a frame keeps its shape`() = assertEquals(16f / 9f, pictureRatio(1280, 720, 0)!!, 0.001f)

    @Test fun `half a turn keeps the shape, a quarter turn swaps the sides`() {
        assertEquals(16f / 9f, pictureRatio(1280, 720, 180)!!, 0.001f)
        assertEquals(9f / 16f, pictureRatio(1280, 720, 90)!!, 0.001f)
        assertEquals(9f / 16f, pictureRatio(1280, 720, 270)!!, 0.001f)
    }

    @Test fun `an empty frame has no shape`() {
        assertNull(pictureRatio(0, 720, 0))
        assertNull(pictureRatio(1280, 0, 0))
    }
}
