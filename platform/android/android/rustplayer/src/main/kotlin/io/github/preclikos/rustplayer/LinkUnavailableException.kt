package io.github.preclikos.rustplayer

/**
 * Thrown from [RustPlayerProvider.onRequest] when the URL cannot be turned
 * into one to fetch: the app's link service is down, refuses, or the title
 * has no link. The player sends nothing and reports `link_unavailable` with
 * [reason] instead of a network error about a placeholder URL.
 */
class LinkUnavailableException(val reason: String) : Exception(reason)
