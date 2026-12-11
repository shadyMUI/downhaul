package com.shady.downhaul

import android.content.Intent

/**
 * Holds the link that another app shared until the webview asks for it.
 *
 * MainActivity calls [offer] from onCreate and onNewIntent. The Rust side calls
 * [take] through the plugin command `takeShare`.
 */
object ShareRelay {
  private val link = Regex("""https?://\S+""", RegexOption.IGNORE_CASE)

  private var pending: String? = null

  @Synchronized
  fun offer(intent: Intent?) {
    if (intent == null) return
    if (intent.action != Intent.ACTION_SEND) return
    if (!intent.type.orEmpty().startsWith("text/")) return

    val text = intent.getStringExtra(Intent.EXTRA_TEXT) ?: return
    val url = link.find(text.trim())?.value?.trimEnd('.', ',', ')', ']', '"', '\'') ?: return
    if (url.startsWith("http://") || url.startsWith("https://")) {
      pending = url
    }
  }

  /** Return the pending link and forget it. */
  @Synchronized
  fun take(): String? {
    val url = pending
    pending = null
    return url
  }
}
