package io.wolftown.kaiku.ui.auth

import io.ktor.http.HttpStatusCode
import io.wolftown.kaiku.R
import io.wolftown.kaiku.data.api.ApiErrorFields
import io.wolftown.kaiku.data.api.ApiException
import io.wolftown.kaiku.data.repository.AlreadySignedInException
import org.junit.Assert.assertEquals
import org.junit.Test
import java.io.IOException

class AuthErrorMapperTest {

    @Test
    fun `invalid credentials maps by code`() {
        val e = ApiException(HttpStatusCode.Unauthorized, "server text", "INVALID_CREDENTIALS")
        assertEquals(R.string.auth_login_invalid_credentials, AuthErrorMapper.login(e))
    }

    @Test
    fun `lowercase codes map like uppercase ones`() {
        val credentials = ApiException(HttpStatusCode.Unauthorized, "server text", "invalid_credentials")
        val mfa = ApiException(HttpStatusCode.Unauthorized, "server text", "invalid_mfa")
        val closed = ApiException(HttpStatusCode.Forbidden, "server text", "registration_disabled")
        assertEquals(R.string.auth_login_invalid_credentials, AuthErrorMapper.login(credentials))
        assertEquals(R.string.auth_login_mfa_invalid, AuthErrorMapper.login(mfa))
        assertEquals(R.string.auth_register_closed, AuthErrorMapper.register(closed))
    }

    @Test
    fun `feature disabled maps to its own copy in any case`() {
        val upper = ApiException(HttpStatusCode.NotFound, "server text", "FEATURE_DISABLED")
        val lower = ApiException(HttpStatusCode.BadRequest, "server text", "feature_disabled")
        assertEquals(R.string.errors_feature_disabled, AuthErrorMapper.login(upper))
        assertEquals(R.string.errors_feature_disabled, AuthErrorMapper.register(lower))
        assertEquals(R.string.errors_feature_disabled, AuthErrorMapper.oidc(upper))
    }

    @Test
    fun `401 without code maps to invalid credentials`() {
        val e = ApiException(HttpStatusCode.Unauthorized, "server text")
        assertEquals(R.string.auth_login_invalid_credentials, AuthErrorMapper.login(e))
    }

    @Test
    fun `invalid mfa code maps to mfa invalid`() {
        val e = ApiException(HttpStatusCode.Unauthorized, "server text", "INVALID_MFA")
        assertEquals(R.string.auth_login_mfa_invalid, AuthErrorMapper.login(e))
    }

    @Test
    fun `banned account maps to suspended copy`() {
        val e = ApiException(HttpStatusCode.Forbidden, "server text", "ACCOUNT_BANNED")
        assertEquals(R.string.auth_login_banned, AuthErrorMapper.login(e))
    }

    @Test
    fun `banned account code is matched case-insensitively`() {
        val e = ApiException(HttpStatusCode.Forbidden, "server text", "account_banned")
        assertEquals(R.string.auth_login_banned, AuthErrorMapper.login(e))
    }

    @Test
    fun `registration disabled maps to closed`() {
        val e = ApiException(HttpStatusCode.Forbidden, "server text", "REGISTRATION_DISABLED")
        assertEquals(R.string.auth_register_closed, AuthErrorMapper.register(e))
    }

    @Test
    fun `existing username and email map to their own copy`() {
        val user = ApiException(HttpStatusCode.Conflict, "server text", "USER_EXISTS")
        val email = ApiException(HttpStatusCode.Conflict, "server text", "EMAIL_TAKEN")
        assertEquals(R.string.auth_register_username_taken, AuthErrorMapper.register(user))
        assertEquals(R.string.auth_register_email_taken, AuthErrorMapper.register(email))
    }

    @Test
    fun `io exception maps to network`() {
        val e = IOException("timeout")
        assertEquals(R.string.errors_network, AuthErrorMapper.login(e))
        assertEquals(R.string.errors_network, AuthErrorMapper.register(e))
        assertEquals(R.string.errors_network, AuthErrorMapper.oidc(e))
    }

    @Test
    fun `timeouts map to network`() {
        val ktor = io.ktor.client.plugins.HttpRequestTimeoutException("https://s/auth/login", 1000L)
        val socket = java.net.SocketTimeoutException("read timed out")
        assertEquals(R.string.errors_network, AuthErrorMapper.login(ktor))
        assertEquals(R.string.errors_network, AuthErrorMapper.login(socket))
    }

    @Test
    fun `429 and 5xx map to rate limited and server`() {
        val limited = ApiException(HttpStatusCode.TooManyRequests, "server text")
        val broken = ApiException(HttpStatusCode.BadGateway, "server text")
        assertEquals(R.string.errors_rate_limited, AuthErrorMapper.login(limited))
        assertEquals(R.string.errors_rate_limited, AuthErrorMapper.register(limited))
        assertEquals(R.string.errors_server, AuthErrorMapper.login(broken))
        assertEquals(R.string.errors_server, AuthErrorMapper.oidc(broken))
    }

    @Test
    fun `unknown 418 maps to login failed`() {
        val e = ApiException(HttpStatusCode(418, "I'm a teapot"), "server text", "SOMETHING")
        assertEquals(R.string.auth_login_failed, AuthErrorMapper.login(e))
        assertEquals(R.string.auth_register_failed, AuthErrorMapper.register(e))
        assertEquals(R.string.auth_login_sso_failed, AuthErrorMapper.oidc(e))
    }

    @Test
    fun `unknown exception maps to the flow's failure copy`() {
        val e = IllegalArgumentException("boom")
        assertEquals(R.string.auth_login_failed, AuthErrorMapper.login(e))
        assertEquals(R.string.auth_register_failed, AuthErrorMapper.register(e))
        assertEquals(R.string.auth_login_sso_failed, AuthErrorMapper.oidc(e))
    }

    @Test
    fun `already signed in maps in every flow`() {
        val e = AlreadySignedInException()
        assertEquals(R.string.auth_login_already_signed_in, AuthErrorMapper.login(e))
        assertEquals(R.string.auth_login_already_signed_in, AuthErrorMapper.register(e))
        assertEquals(R.string.auth_login_already_signed_in, AuthErrorMapper.oidc(e))
    }

    @Test
    fun `C27 sign-in codes map to their own text and SSO's 401 is the neutral answer`() {
        assertEquals(R.string.auth_login_client_outdated,
            AuthErrorMapper.login(ApiException(HttpStatusCode.BadRequest, "server text", "CLIENT_OUTDATED")))
        assertEquals(R.string.auth_totp_unavailable,
            AuthErrorMapper.login(ApiException(HttpStatusCode.Forbidden, "server text", "TOTP_UNAVAILABLE")))
        assertEquals(R.string.auth_login_invalid_credentials,
            AuthErrorMapper.oidc(ApiException(HttpStatusCode.Unauthorized, "server text", "INVALID_CREDENTIALS")))
        assertEquals(R.string.auth_login_sso_failed, AuthErrorMapper.oidc(IllegalStateException("no server")))
    }

    @Test
    fun `a refused registration says what to change`() {
        fun refused(status: HttpStatusCode, code: String, reason: String? = null) =
            AuthErrorMapper.register(ApiException(status, "server text", code, ApiErrorFields(reason = reason)))

        assertEquals(R.string.auth_register_setup_code_needed, refused(HttpStatusCode.Forbidden, "SETUP_CODE_REQUIRED"))
        assertEquals(R.string.auth_register_method_off, refused(HttpStatusCode.Forbidden, "AUTH_METHOD_DISABLED"))
        assertEquals(R.string.auth_register_check_fields, refused(HttpStatusCode.BadRequest, "VALIDATION_ERROR"))
        assertEquals(R.string.security_password_rejected_length, refused(HttpStatusCode.BadRequest, "PASSWORD_REJECTED", "length"))
        assertEquals(R.string.security_password_rejected_breached, refused(HttpStatusCode.BadRequest, "PASSWORD_REJECTED", "breached"))
        assertEquals(R.string.security_password_rejected_context, refused(HttpStatusCode.BadRequest, "PASSWORD_REJECTED", "context"))
        assertEquals(R.string.security_password_rejected_generic, refused(HttpStatusCode.BadRequest, "PASSWORD_REJECTED", "new"))
    }

    @Test
    fun `an expired registration ticket says to register again`() {
        assertEquals(R.string.auth_register_ticket_expired,
            AuthErrorMapper.register(ApiException(HttpStatusCode.NotFound, "server text", "REGISTRATION_TICKET_INVALID")))
    }

    @Test
    fun `a sign-in refused for a key on another server says why on every screen`() {
        val e = io.wolftown.kaiku.data.repository.KeyOnOtherServerException()
        assertEquals(R.string.auth_key_on_other_server, AuthErrorMapper.login(e))
        assertEquals(R.string.auth_key_on_other_server, AuthErrorMapper.oidc(e))
        assertEquals(R.string.auth_key_on_other_server, passkeyErrorRes(e))
    }
}
