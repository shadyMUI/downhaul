package com.shady.downhaul

import android.app.Activity
import android.webkit.WebView
import app.tauri.annotation.Command
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin
import org.json.JSONObject

/**
 * The native side of `src-tauri/src/android.rs`.
 *
 * The Rust code calls these three commands. They run on the main thread, so a
 * copy to Download/ goes to a worker thread and resolves the call when it ends.
 */
class MobilePlugin(private val activity: Activity) : Plugin(activity) {
  /** Python and yt-dlp take a while to unpack: do it before the first link. */
  override fun load(webView: WebView) {
    super.load(webView)
    Thread { runCatching { VideoEngine.init(activity) } }.start()
  }

  @Command
  fun takeShare(invoke: Invoke) {
    val result = JSObject()
    result.put("url", ShareRelay.take() ?: JSONObject.NULL)
    invoke.resolve(result)
  }

  @Command
  fun showNotification(invoke: Invoke) {
    val args = invoke.getArgs()
    DownloadService.show(
      activity,
      args.optString("title", getString(R.string.app_name)),
      args.optString("text", ""),
      args.optInt("progress", -1),
    )
    invoke.resolve()
  }

  @Command
  fun stopService(invoke: Invoke) {
    DownloadService.stop(activity)
    invoke.resolve()
  }

  @Command
  fun videoVersion(invoke: Invoke) {
    invoke.resolveObject(VideoEngine.version(activity))
  }

  @Command
  fun videoProbe(invoke: Invoke) {
    val url = invoke.getArgs().optString("url", "")
    Thread {
      val result = JSObject()
      try {
        result.put("json", VideoEngine.probe(activity, url))
      } catch (error: Exception) {
        result.put("error", error.message ?: error.toString())
      }
      invoke.resolve(result)
    }.start()
  }

  @Command
  fun videoStart(invoke: Invoke) {
    val args = invoke.getArgs()
    val id = args.optString("id", "")
    val url = args.optString("url", "")
    val template = args.optString("template", "")
    VideoEngine.start(
      activity,
      id,
      url,
      template,
      selector = args.optString("selector", ""),
      audioOnly = args.optBoolean("audioOnly", false),
      audioFormat = args.optString("audioFormat", ""),
      audioQuality = args.optString("audioQuality", ""),
      infoJson = args.optString("infoJson", ""),
    )
    invoke.resolve()
  }

  @Command
  fun videoStatus(invoke: Invoke) {
    val id = invoke.getArgs().optString("id", "")
    val job = VideoEngine.status(id)
    val result = JSObject()
    if (job == null) {
      result.put("state", "missing")
    } else {
      result.put("state", job.state)
      result.put("percent", job.percent)
      result.put("downloaded", job.downloaded)
      result.put("total", if (job.total > 0) job.total else JSONObject.NULL)
      result.put("speed", job.speed)
      result.put("path", job.path ?: JSONObject.NULL)
      result.put("error", job.error ?: JSONObject.NULL)
    }
    invoke.resolve(result)
  }

  @Command
  fun videoCancel(invoke: Invoke) {
    val id = invoke.getArgs().optString("id", "")
    VideoEngine.cancel(id)
    invoke.resolve()
  }

  @Command
  fun publish(invoke: Invoke) {
    val args = invoke.getArgs()
    val path = args.optString("path", "")
    val name = args.optString("name", "")
    Thread {
      val saved = try {
        Downloads.publish(activity, path, name)
      } catch (error: Exception) {
        null
      }
      val result = JSObject()
      result.put("path", saved?.path ?: JSONObject.NULL)
      result.put("handle", saved?.handle ?: JSONObject.NULL)
      invoke.resolve(result)
    }.start()
  }

  @Command
  fun unpublish(invoke: Invoke) {
    val args = invoke.getArgs()
    val handle = args.optString("handle", "")
    val name = args.optString("name", "")
    Thread {
      val result = JSObject()
      result.put("deleted", Downloads.remove(activity, handle, name))
      invoke.resolve(result)
    }.start()
  }

  private fun getString(id: Int): String = activity.getString(id)
}
