package io.wolftown.kaiku.data.voice

import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.webrtc.DefaultVideoDecoderFactory
import org.webrtc.EglBase
import org.webrtc.PeerConnectionFactory
import org.webrtc.SoftwareVideoDecoderFactory

/**
 * Watching a screen share needs a decoder for the codec the sharer sends. The WebRTC library loads
 * its native part at run time, so a release whose two halves do not match builds fine and then
 * brings the app down when the share arrives. Only a device can tell.
 *
 * Manual, on an emulator or phone (not in CI):
 * `./gradlew :app:connectedDebugAndroidTest --tests '*VideoDecoderTest*'` (removes the installed app)
 */
@RunWith(AndroidJUnit4::class)
class VideoDecoderTest {

    @Test
    fun everyOfferedCodecHasADecoder() {
        val context = InstrumentationRegistry.getInstrumentation().targetContext
        PeerConnectionFactory.initialize(
            PeerConnectionFactory.InitializationOptions.builder(context).createInitializationOptions()
        )
        val egl = EglBase.create()
        try {
            val software = SoftwareVideoDecoderFactory()
            assertTrue(software.supportedCodecs.any { it.name == "VP8" })
            for (codec in software.supportedCodecs) {
                assertNotNull(codec.name, software.createDecoder(codec))
            }
            val offered = DefaultVideoDecoderFactory(egl.eglBaseContext)
            for (codec in offered.supportedCodecs) assertNotNull(codec.name, offered.createDecoder(codec))
        } finally {
            egl.release()
        }
    }
}
