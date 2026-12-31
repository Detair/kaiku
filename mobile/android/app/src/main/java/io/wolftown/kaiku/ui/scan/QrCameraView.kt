package io.wolftown.kaiku.ui.scan

import android.Manifest
import android.content.ActivityNotFoundException
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.provider.Settings
import androidx.activity.compose.LocalActivity
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.camera.core.CameraSelector
import androidx.camera.core.ExperimentalGetImage
import androidx.camera.core.ImageAnalysis
import androidx.camera.core.Preview
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.camera.view.PreviewView
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.content.ContextCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LifecycleEventEffect
import androidx.lifecycle.compose.LocalLifecycleOwner
import com.google.mlkit.vision.barcode.BarcodeScanning
import com.google.mlkit.vision.barcode.common.Barcode
import com.google.mlkit.vision.common.InputImage
import io.wolftown.kaiku.R
import io.wolftown.kaiku.ui.shared.KeyBody
import io.wolftown.kaiku.ui.shared.KeyPrimaryButton
import io.wolftown.kaiku.ui.shared.KeyScreen
import io.wolftown.kaiku.ui.shared.KeySecondaryButton
import java.util.concurrent.Executors
import java.util.logging.Level
import java.util.logging.Logger

/**
 * The shared camera (L2-A7; stays in `src/main` for the simple app): CameraX
 * preview + ML Kit QR detection. Asks for CAMERA itself and shows its own
 * permission and camera errors. [onCode] gets every distinct raw code, on the
 * main thread; the caller decides what a code means.
 */
// ImageProxy.image is a CameraX opt-in API (androidx marker, checked by lint).
@androidx.annotation.OptIn(ExperimentalGetImage::class)
@Composable
fun QrCameraView(onCode: (String) -> Unit, modifier: Modifier = Modifier) {
    val context = LocalContext.current
    val lifecycleOwner = LocalLifecycleOwner.current
    val currentOnCode by rememberUpdatedState(onCode)
    fun permissionGranted() =
        ContextCompat.checkSelfPermission(context, Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED
    var hasCameraPermission by remember { mutableStateOf(permissionGranted()) }
    /** Android no longer shows its question: only the app's settings can still allow the camera. */
    var askInSettings by remember { mutableStateOf(false) }
    val activity = LocalActivity.current
    var cameraFailed by remember { mutableStateOf(false) }
    val logger = remember { Logger.getLogger("QrCameraView") }
    val barcodeScanner = remember { BarcodeScanning.getClient() }
    val analysisExecutor = remember { Executors.newSingleThreadExecutor() }
    val lastCode = remember { java.util.concurrent.atomic.AtomicReference<String?>(null) }
    /** What this view bound, so leaving composition releases the camera at once (Argon part7 #6). */
    val bound = remember { CameraBinding() }

    DisposableEffect(Unit) {
        onDispose {
            // The destination may stay resumed (the scanner swapped for the setup or a refusal):
            // the lifecycle alone would keep the camera open.
            bound.dispose()
            barcodeScanner.close()
            analysisExecutor.shutdown()
        }
    }

    val permissionLauncher = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
        hasCameraPermission = granted
        askInSettings = cameraBlocked(granted, activity?.shouldShowRequestPermissionRationale(Manifest.permission.CAMERA) == true)
    }
    // Back from the settings (or another app) with the permission changed there.
    LifecycleEventEffect(Lifecycle.Event.ON_RESUME) { hasCameraPermission = permissionGranted() }
    LaunchedEffect(Unit) {
        if (!hasCameraPermission) permissionLauncher.launch(Manifest.permission.CAMERA)
    }

    when {
        cameraFailed -> KeyScreen(modifier) { KeyBody(stringResource(R.string.qr_scanner_camera_failed)) }
        !hasCameraPermission -> KeyScreen(modifier) {
            KeyBody(stringResource(R.string.qr_scanner_permission_required))
            val ask = { permissionLauncher.launch(Manifest.permission.CAMERA) }
            if (askInSettings) {
                KeyBody(stringResource(R.string.qr_scanner_permission_in_settings), secondary = true)
                KeyPrimaryButton(stringResource(R.string.qr_scanner_open_settings), onClick = { openAppSettings(context) })
                // Android also answers like this after its question was only dismissed.
                KeySecondaryButton(stringResource(R.string.qr_scanner_grant_permission), onClick = ask)
            } else {
                KeyPrimaryButton(stringResource(R.string.qr_scanner_grant_permission), onClick = ask)
            }
        }
        else -> Box(modifier) {
            AndroidView(
                factory = { ctx ->
                    val previewView = PreviewView(ctx)
                    val providerFuture = ProcessCameraProvider.getInstance(ctx)
                    providerFuture.addListener({
                        if (bound.disposed) return@addListener
                        val provider = providerFuture.get()
                        val preview = Preview.Builder().build().also { it.surfaceProvider = previewView.surfaceProvider }
                        val analysis = ImageAnalysis.Builder()
                            .setBackpressureStrategy(ImageAnalysis.STRATEGY_KEEP_ONLY_LATEST)
                            .build()
                        analysis.setAnalyzer(analysisExecutor) { imageProxy ->
                            val mediaImage = imageProxy.image
                            if (mediaImage == null) {
                                imageProxy.close()
                                return@setAnalyzer
                            }
                            val input = InputImage.fromMediaImage(mediaImage, imageProxy.imageInfo.rotationDegrees)
                            barcodeScanner.process(input)
                                .addOnSuccessListener { barcodes ->
                                    barcodes.firstOrNull { it.format == Barcode.FORMAT_QR_CODE }?.rawValue?.let { raw ->
                                        // The same code stays in view for many frames: report it once.
                                        if (lastCode.getAndSet(raw) != raw) currentOnCode(raw)
                                    }
                                }
                                .addOnFailureListener { e -> logger.log(Level.FINE, "Frame analysis failed: ${e.javaClass.simpleName}") }
                                .addOnCompleteListener { imageProxy.close() }
                        }
                        try {
                            provider.unbindAll()
                            provider.bindToLifecycle(lifecycleOwner, CameraSelector.DEFAULT_BACK_CAMERA, preview, analysis)
                            bound.set { provider.unbind(preview, analysis) }
                        } catch (e: Exception) {
                            logger.warning("Camera bind failed: ${e.javaClass.simpleName}")
                            cameraFailed = true
                        }
                    }, ContextCompat.getMainExecutor(ctx))
                    previewView
                },
                modifier = Modifier.fillMaxSize(),
            )
        }
    }
}

/**
 * After an answer to the camera question: without a grant and without a reason to explain
 * ([mayAskAgain]), Android does not show the question again.
 */
internal fun cameraBlocked(granted: Boolean, mayAskAgain: Boolean): Boolean = !granted && !mayAskAgain

private fun openAppSettings(context: Context) {
    startFirst(
        { context.startActivity(Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS, Uri.fromParts("package", context.packageName, null))) },
        { context.startActivity(Intent(Settings.ACTION_SETTINGS)) },
    )
}

/** Runs the first of [starts] that finds an activity; false when none does (a locked-down phone without settings). */
internal fun startFirst(vararg starts: () -> Unit): Boolean = starts.any { start ->
    try {
        start()
        true
    } catch (_: ActivityNotFoundException) {
        false
    }
}

/** The camera use cases one [QrCameraView] bound; [dispose] unbinds them once (main thread). */
internal class CameraBinding {
    var disposed = false
        private set
    private var unbind: (() -> Unit)? = null

    fun set(u: () -> Unit) {
        if (disposed) u() else unbind = u
    }

    fun dispose() {
        disposed = true
        unbind?.invoke()
        unbind = null
    }
}
