package io.wolftown.kaiku.ui

import io.wolftown.kaiku.data.keydevice.AppEntry
import io.wolftown.kaiku.data.local.AuthSession
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

/** The navigation of a signed-out phone goes by its entry, at every route. */
class SignedOutRedirectTest {

    @Test fun `a setup link waits for a running ceremony`() {
        for (route in CEREMONY_ROUTES + SETUP_FLOW_ROUTE + OPEN_REQUEST_ROUTE) assertEquals(route, false, setupLinkOpensOver(route, false))
        assertEquals(false, setupLinkOpensOver(null, false))
        for (route in listOf("login", "home", SETUP_PENDING_ROUTE)) assertEquals(route, true, setupLinkOpensOver(route, false))
    }

    @Test fun `on the confirmation screen a setup link waits only while a confirmation runs`() {
        assertEquals(true, setupLinkOpensOver(CONFIRM_ROUTE, confirming = false))
        assertEquals(false, setupLinkOpensOver(CONFIRM_ROUTE, confirming = true))
    }

    @Test fun `a request to set the phone up ends with a sign-in and with any setup`() {
        for (route in routes) {
            assertEquals(route, true, setupRequestOver(AuthSession.LoggedIn("u1", 1), route))
            assertEquals(route, route in SETUP_ROUTES, setupRequestOver(AuthSession.LoggedOut, route))
        }
    }

    private val routes = listOf(
        "server_url", "login", "register", SCAN_SETUP_ROUTE, CONFIRM_ROUTE,
        SETUP_FLOW_ROUTE, SETUP_PENDING_ROUTE, "home", "settings", SECURITY_SETTINGS_ROUTE,
    )

    @Test fun `a stored setup that has not finished allows only its own routes`() {
        for (route in routes) {
            val expected = if (route in setOf(SCAN_SETUP_ROUTE, SETUP_FLOW_ROUTE, SETUP_PENDING_ROUTE)) null else SETUP_PENDING_ROUTE
            assertEquals(route, expected, signedOutRedirect(AppEntry.WAITING_SETUP, route))
        }
    }

    @Test fun `a lapsed key device never shows a sign-in without its key`() {
        for (route in routes) {
            val expected = if (route in setOf("server_url", "login", "register")) CONFIRM_ROUTE else null
            assertEquals(route, expected, signedOutRedirect(AppEntry.CONFIRM_ITS_YOU, route))
        }
    }

    @Test fun `a phone without a key or setup goes anywhere it is led`() {
        for (entry in listOf(AppEntry.SIGN_IN, AppEntry.SERVER_ADDRESS, AppEntry.HOME, AppEntry.UNREADABLE)) {
            for (route in routes) assertNull("$entry $route", signedOutRedirect(entry, route))
        }
        assertNull(signedOutRedirect(AppEntry.WAITING_SETUP, null))
    }

    @Test fun `a signed-out phone leaves every screen that needs a session`() {
        for (route in routes) {
            val allowed = route in setOf(
                "server_url", "login", "register", SCAN_SETUP_ROUTE, CONFIRM_ROUTE,
                SETUP_FLOW_ROUTE, SETUP_PENDING_ROUTE,
            )
            assertEquals(route, !allowed, needsSignIn(AuthSession.LoggedOut, route))
            assertEquals(route, false, needsSignIn(AuthSession.LoggedIn("u1", 1), route))
        }
    }

    /**
     * The session can end before the first route is known (a slow start with an expired session):
     * nothing to leave yet, so the guard has to look again when the route arrives.
     */
    @Test fun `the sign-in guard looks again when the route becomes known`() {
        assertEquals(false, needsSignIn(AuthSession.LoggedOut, null))
        assertEquals(true, needsSignIn(AuthSession.LoggedOut, "home"))
        val guard = navGraphSource().substringBefore("if (needsSignIn(").substringAfterLast("LaunchedEffect(")
        assertEquals("isLoggedIn, currentRoute", guard.substringBefore(")"))
    }

    @Test fun `the setup scanner opens only over the sign-in of a phone without a key`() {
        for (route in routes) assertEquals(route, route == "login", opensSetupScanner(false, AppEntry.SIGN_IN, route))
        assertEquals(false, opensSetupScanner(true, AppEntry.SIGN_IN, "login"))
        assertEquals(false, opensSetupScanner(false, AppEntry.CONFIRM_ITS_YOU, "login"))
        assertEquals(false, opensSetupScanner(false, AppEntry.SIGN_IN, null))
    }

    @Test fun `the start opens the route of the entry`() {
        assertEquals("home", entryRoute(AppEntry.HOME))
        assertEquals(CONFIRM_ROUTE, entryRoute(AppEntry.CONFIRM_ITS_YOU))
        assertEquals(SETUP_PENDING_ROUTE, entryRoute(AppEntry.WAITING_SETUP))
        assertEquals("login", entryRoute(AppEntry.SIGN_IN))
        assertEquals("server_url", entryRoute(AppEntry.SERVER_ADDRESS))
        assertNull(entryRoute(AppEntry.UNREADABLE))
    }

    /** The start and the navigation both go by the one function; neither looks at the phase itself. */
    @Test fun `the start and the navigation ask the one entry`() {
        val activity = java.io.File(sourceRoot(), "ui/MainActivity.kt").readText()
        val start = activity.substringAfter("private fun resolveStartDestination()").substringBefore("\n    }")
        assertEquals(true, start.contains("keyDevices.entry(") && start.contains("entryRoute(entry)"))
        val nav = navGraphSource()
        for (src in listOf(start, nav)) {
            assertEquals(false, src.contains("KeyDevicePhase.") || src.contains("KeyDeviceState."))
        }
        assertEquals(true, nav.contains("signedOutRedirect(entry, currentRoute)"))
    }

    private fun sourceRoot() = generateSequence(java.io.File("").absoluteFile) { it.parentFile }
        .map { java.io.File(it, "src/main/java/io/wolftown/kaiku") }
        .first { it.isDirectory }

    private fun navGraphSource() = java.io.File(sourceRoot(), "ui/KaikuNavGraph.kt").readText()
}
