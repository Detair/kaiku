import java.util.Properties
import org.jetbrains.kotlin.gradle.dsl.JvmTarget

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.plugin.compose")
    id("org.jetbrains.kotlin.plugin.serialization")
    id("com.google.dagger.hilt.android")
    id("com.google.devtools.ksp")
}

// FCM is compiled in but stays off unless the build has a Firebase config:
// without app/google-services.json no FirebaseApp exists and the app never picks FCM.
if (file("google-services.json").exists()) {
    apply(plugin = "com.google.gms.google-services")
}

val versionPropsFile = rootProject.file("version.properties")
val versionProps = Properties().apply {
    if (versionPropsFile.exists()) versionPropsFile.inputStream().use { load(it) }
}
if (versionProps["versionName"] == null || versionProps["versionCode"] == null) {
    throw GradleException("mobile/android/version.properties missing versionName/versionCode")
}

android {
    namespace = "io.wolftown.kaiku"
    compileSdk {
        version = release(37) { minorApiLevel = 1 }
    }

    defaultConfig {
        applicationId = "io.wolftown.kaiku"
        minSdk = 26
        targetSdk = 35
        versionCode = versionProps["versionCode"].toString().toInt()
        versionName = versionProps["versionName"].toString()

        testInstrumentationRunner = "androidx.test.runner.AndroidJUnitRunner"

        // Server the app starts with; override with -Pkaiku.defaultServerUrl=https://...
        val defaultServerUrl = providers.gradleProperty("kaiku.defaultServerUrl")
            .getOrElse("https://kaiku.pmind.de")
        buildConfigField("String", "DEFAULT_SERVER_URL", "\"$defaultServerUrl\"")
    }

    // Release signing sources, in priority order:
    //   1. KAIKU_ANDROID_KEYSTORE_PATH/_PASSWORD, KAIKU_ANDROID_KEY_ALIAS/_PASSWORD (all four non-empty)
    //   2. keystore.properties (local development)
    //   3. none -> unsigned release; fails when -Pkaiku.requireReleaseSigning=true
    val releaseEnvKeys = listOf(
        "KAIKU_ANDROID_KEYSTORE_PATH",
        "KAIKU_ANDROID_KEYSTORE_PASSWORD",
        "KAIKU_ANDROID_KEY_ALIAS",
        "KAIKU_ANDROID_KEY_PASSWORD",
    )
    val releaseEnvSigning = releaseEnvKeys.all { !System.getenv(it).isNullOrEmpty() }
    val keystorePropertiesFile = rootProject.file("keystore.properties")
    val releaseSigningAvailable = releaseEnvSigning || keystorePropertiesFile.exists()
    val requireReleaseSigning =
        providers.gradleProperty("kaiku.requireReleaseSigning").orNull == "true"
    if (requireReleaseSigning && !releaseSigningAvailable) {
        throw GradleException(
            "Release signing required but no keystore configured: " +
                "set KAIKU_ANDROID_KEYSTORE_PATH/_PASSWORD, KAIKU_ANDROID_KEY_ALIAS/_PASSWORD"
        )
    }

    signingConfigs {
        if (releaseEnvSigning) {
            create("release") {
                storeFile = file(System.getenv("KAIKU_ANDROID_KEYSTORE_PATH"))
                storePassword = System.getenv("KAIKU_ANDROID_KEYSTORE_PASSWORD")
                keyAlias = System.getenv("KAIKU_ANDROID_KEY_ALIAS")
                keyPassword = System.getenv("KAIKU_ANDROID_KEY_PASSWORD")
            }
        } else if (keystorePropertiesFile.exists()) {
            val keystoreProperties = Properties().apply {
                keystorePropertiesFile.inputStream().use { load(it) }
            }
            create("release") {
                storeFile = file(keystoreProperties["storeFile"] as String)
                storePassword = keystoreProperties["storePassword"] as String
                keyAlias = keystoreProperties["keyAlias"] as String
                keyPassword = keystoreProperties["keyPassword"] as String
            }
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = true
            isShrinkResources = true
            proguardFiles(
                getDefaultProguardFile("proguard-android-optimize.txt"),
                "proguard-rules.pro"
            )
            if (releaseSigningAvailable) {
                signingConfig = signingConfigs.getByName("release")
            } else {
                logger.warn("Kaiku: release APK is UNSIGNED (no keystore configured)")
            }
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    buildFeatures {
        buildConfig = true
        compose = true
    }

    lint {
        lintConfig = file("lint.xml")
        abortOnError = true
        checkDependencies = false
        // Print every issue to the CI log (the HTML report is not uploaded).
        textReport = true
        textOutput = file("stdout")
    }
}

kotlin {
    compilerOptions {
        jvmTarget.set(JvmTarget.JVM_17)
    }
}

// Hilt's annotation processors bring a reader for Kotlin 2.4 metadata; the app is built with 2.5.
// Remove when Hilt ships 2.5 support.
configurations.configureEach {
    resolutionStrategy.force("org.jetbrains.kotlin:kotlin-metadata-jvm:2.5.0")
}

dependencies {
    // Custom lint checks (build-time only, see mobile/android/lint-rules)
    lintChecks(project(":lint-rules"))

    // Compose BOM
    val composeBom = platform("androidx.compose:compose-bom:2026.12.00")
    implementation(composeBom)
    androidTestImplementation(composeBom)

    // Compose
    implementation("androidx.compose.material3:material3")
    // material3 no longer brings the icons; 1.7.8 is their last release.
    implementation("androidx.compose.material:material-icons-core:1.7.8")
    implementation("androidx.compose.ui:ui")
    implementation("androidx.compose.ui:ui-tooling-preview")
    debugImplementation("androidx.compose.ui:ui-tooling")
    debugImplementation("androidx.compose.ui:ui-test-manifest")

    // Navigation
    implementation("androidx.navigation:navigation-compose:2.10.2")

    // Material (Android Views theme for manifest)
    implementation("com.google.android.material:material:1.14.0")

    // Activity
    implementation("androidx.activity:activity-compose:1.13.0")

    // Lifecycle
    implementation("androidx.lifecycle:lifecycle-runtime-compose:2.11.1")
    implementation("androidx.lifecycle:lifecycle-viewmodel-compose:2.11.1")

    // Hilt
    implementation("com.google.dagger:hilt-android:2.61")
    ksp("com.google.dagger:hilt-android-compiler:2.61")
    implementation("androidx.hilt:hilt-navigation-compose:1.4.0")

    // WorkManager (push wake fetch) with Hilt workers
    implementation("androidx.work:work-runtime-ktx:2.12.0")
    implementation("androidx.hilt:hilt-work:1.4.0")
    ksp("androidx.hilt:hilt-compiler:1.4.0")

    // Firebase Cloud Messaging (push transport; inactive without google-services.json)
    implementation(platform("com.google.firebase:firebase-bom:35.3.0"))
    implementation("com.google.firebase:firebase-messaging")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-play-services:1.11.0")
    // UnifiedPush connector (push transport for phones without Google services).
    // Pulls in Tink (Apache-2.0) for Web Push decryption.
    implementation("org.unifiedpush.android:connector:3.3.6") {
        // Tink ships as `tink` (JVM) and `tink-android` with the same classes; security-crypto already
        // brings tink-android, so the connector's `tink` is swapped for it (duplicate classes otherwise).
        exclude(group = "com.google.crypto.tink", module = "tink")
    }
    // Single Tink for security-crypto (wants 1.8.0) and the connector (built against 1.17.0); released 2025-03-13.
    implementation("com.google.crypto.tink:tink-android:1.24.0")

    // Ktor
    implementation("io.ktor:ktor-client-okhttp:3.6.2")
    implementation("io.ktor:ktor-client-content-negotiation:3.6.2")
    implementation("io.ktor:ktor-serialization-kotlinx-json:3.6.2")

    // OkHttp
    implementation("com.squareup.okhttp3:okhttp:5.5.1")
    implementation("com.squareup.okhttp3:logging-interceptor:5.5.1")

    // Serialization
    implementation("org.jetbrains.kotlinx:kotlinx-serialization-json:1.13.0")

    // Coil (image loading)
    implementation("io.coil-kt.coil3:coil-compose:3.7.0")
    implementation("io.coil-kt.coil3:coil-network-okhttp:3.7.0")

    // Passkeys through Credential Manager (C29; Apache-2.0; the play-services
    // backend pulls Play services client libraries like firebase-messaging)
    implementation("androidx.credentials:credentials:1.6.0")
    implementation("androidx.credentials:credentials-play-services-auth:1.6.0")

    // Browser (Chrome Custom Tabs)
    implementation("androidx.browser:browser:1.10.0")

    // Security
    implementation("androidx.security:security-crypto:1.1.0")
    implementation("com.google.android.gms:play-services-base:18.11.1")

    // WebRTC
    // Not below 1.3.4: up to 1.3.2 the software video decoder is missing in the native library, and
    // the app crashes when a screen share arrives (VideoDecoderTest).
    implementation("io.getstream:stream-webrtc-android:1.3.10")

    // ML Kit Barcode Scanning (QR code login)
    implementation("com.google.mlkit:barcode-scanning:17.3.0")

    // Biometric / screen-lock prompt with a CryptoObject for the approval key (spec B.1)
    implementation("androidx.biometric:biometric:1.4.0")

    // QR code rendering for setup codes (encoder only)
    implementation("com.google.zxing:core:3.5.4")

    // CameraX (for QR scanner camera preview)
    implementation("androidx.camera:camera-camera2:1.7.0")
    implementation("androidx.camera:camera-lifecycle:1.7.0")
    implementation("androidx.camera:camera-view:1.7.0")

    // Testing
    testImplementation("junit:junit:4.13.2")
    testImplementation("io.mockk:mockk:1.14.13")
    testImplementation("io.mockk:mockk-agent-jvm:1.14.13")  // Final/abstract class mocking (e.g., EglBase)
    testImplementation("app.cash.turbine:turbine:1.2.1")
    testImplementation("org.jetbrains.kotlinx:kotlinx-coroutines-test:1.11.0")
    testImplementation("io.ktor:ktor-client-mock:3.6.2")
    testImplementation("com.squareup.okhttp3:mockwebserver:5.5.1")
    testImplementation("org.jetbrains.kotlin:kotlin-test:2.5.0")
    androidTestImplementation("androidx.test.ext:junit:1.3.0")
    androidTestImplementation("androidx.compose.ui:ui-test-junit4")
}

// App Links for setup links (C29, L2-A15): `-PkaikuAppLinkHosts=chat.example.com,other.example.org`
// adds one autoVerify filter for https://<host>/setup per host to MainActivity through a generated
// manifest overlay. Empty (the default) adds none; the kaiku://setup filter in src/main always works.
abstract class GenerateAppLinkManifest : DefaultTask() {
    @get:Input
    abstract val hosts: ListProperty<String>

    @get:OutputFile
    abstract val output: RegularFileProperty

    @TaskAction
    fun generate() {
        val hostRe = Regex("^[a-z0-9]([a-z0-9-]*[a-z0-9])?(\\.[a-z0-9]([a-z0-9-]*[a-z0-9])?)+$")
        val list = hosts.get().map { it.trim().lowercase() }.filter { it.isNotEmpty() }
        list.forEach { require(hostRe.matches(it)) { "kaikuAppLinkHosts: not a host name: $it" } }
        val filters = list.joinToString("\n") { host ->
            """            <intent-filter android:autoVerify="true">
                <action android:name="android.intent.action.VIEW" />
                <category android:name="android.intent.category.DEFAULT" />
                <category android:name="android.intent.category.BROWSABLE" />
                <data android:scheme="https" android:host="$host" android:path="/setup" />
            </intent-filter>"""
        }
        val body = if (list.isEmpty()) {
            ""
        } else {
            """    <application>
        <activity android:name="io.wolftown.kaiku.ui.MainActivity" android:exported="true">
$filters
        </activity>
    </application>
"""
        }
        output.get().asFile.writeText(
            """<?xml version="1.0" encoding="utf-8"?>
<!-- Generated by GenerateAppLinkManifest from -PkaikuAppLinkHosts; do not edit. -->
<manifest xmlns:android="http://schemas.android.com/apk/res/android">
$body</manifest>
"""
        )
    }
}

val appLinkHosts: List<String> = providers.gradleProperty("kaikuAppLinkHosts").getOrElse("")
    .split(',').map { it.trim() }.filter { it.isNotEmpty() }

androidComponents {
    onVariants { variant ->
        val task = tasks.register<GenerateAppLinkManifest>("generate${variant.name.replaceFirstChar { it.uppercase() }}AppLinkManifest") {
            hosts.set(appLinkHosts)
            output.set(layout.buildDirectory.file("generated/appLinks/${variant.name}/AndroidManifest.xml"))
        }
        variant.sources.manifests.addGeneratedManifestFile(task, GenerateAppLinkManifest::output)
    }
}

// Print every test result so CI logs show which unit tests actually passed
// (the CI step is still continue-on-error).
tasks.withType<Test>().configureEach {
    testLogging {
        events("passed", "skipped", "failed")
        exceptionFormat = org.gradle.api.tasks.testing.logging.TestExceptionFormat.FULL
    }
}
