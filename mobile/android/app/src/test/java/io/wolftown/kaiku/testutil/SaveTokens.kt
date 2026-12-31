package io.wolftown.kaiku.testutil

import io.wolftown.kaiku.data.local.TokenStorage

/** Test set-up: a stored session on the server address that is already set. */
fun TokenStorage.saveTokens(accessToken: String, refreshToken: String?, expiresIn: Int, userId: String) {
    saveSession(null, accessToken, refreshToken, expiresIn, userId)
}
