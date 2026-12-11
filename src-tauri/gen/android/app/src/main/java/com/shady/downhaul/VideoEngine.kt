package com.shady.downhaul

import android.content.Context
import com.yausername.ffmpeg.FFmpeg
import com.yausername.youtubedl_android.YoutubeDL
import com.yausername.youtubedl_android.YoutubeDLRequest
import java.io.File
import java.util.concurrent.ConcurrentHashMap

/**
 * yt-dlp inside the app: Python and ffmpeg come from youtubedl-android.
 *
 * A job runs on its own thread. Rust polls [status] for the progress and the
 * final path, so the queue, the notification and the copy to Download/ work
 * the same way as for direct files.
 */
object VideoEngine {
  private val lock = Any()
  private val jobs = ConcurrentHashMap<String, Job>()

  private const val PREFS = "downhaul.video"
  private const val KEY_UPDATED = "ytdlp.updated"
  private const val UPDATE_EVERY_MS = 24L * 60 * 60 * 1000
  private const val KEEP_FINISHED_MS = 30L * 60 * 1000
  private const val PROGRESS_PREFIX = "dh|"
  private const val PROGRESS_TEMPLATE =
    "download:dh|%(progress.downloaded_bytes)s|%(progress.total_bytes_estimate)s|" +
      "%(progress.total_bytes)s|%(progress.speed)s|%(progress._percent_str)s|" +
      "%(progress.fragment_index)s|%(progress.fragment_count)s"
  private val FORMATS = Regex("Downloading (\\d+) format\\(s\\): (.+)")

  @Volatile
  private var ready = false

  /** Shared state of one yt-dlp job. */
  class Job {
    @Volatile
    var state = "starting"

    /** Bytes of the streams already finished in this job. */
    @Volatile
    var base = 0L

    /** Streams started so far, and how many the link has in total. */
    @Volatile
    var started = 0

    @Volatile
    var streams = 0

    @Volatile
    var downloaded = 0L

    @Volatile
    var total = -1L

    @Volatile
    var speed = 0L

    @Volatile
    var percent = 0

    @Volatile
    var path: String? = null

    @Volatile
    var error: String? = null

    @Volatile
    var finishedAt = 0L
  }

  /** Prepare Python, ffmpeg and a current yt-dlp. Safe to call many times. */
  fun init(context: Context) {
    if (ready) return
    synchronized(lock) {
      if (ready) return
      YoutubeDL.getInstance().init(context)
      runCatching { FFmpeg.getInstance().init(context) }
      updateOnceADay(context)
      runCatching { writePlugin(context) }
      runCatching { pruneSolverCache(context) }
      ready = true
    }
  }

  fun version(context: Context): String = runCatching {
    YoutubeDL.getInstance().versionName(context) ?: ""
  }.getOrDefault("")

  /**
   * A new yt-dlp comes out often and the sites change. One check per day keeps
   * the bundled copy usable without hitting GitHub's rate limit.
   */
  private fun updateOnceADay(context: Context) {
    val prefs = context.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
    val last = prefs.getLong(KEY_UPDATED, 0L)
    if (System.currentTimeMillis() - last < UPDATE_EVERY_MS) return
    runCatching { YoutubeDL.getInstance().updateYoutubeDL(context, YoutubeDL.UpdateChannel.STABLE) }
    prefs.edit().putLong(KEY_UPDATED, System.currentTimeMillis()).apply()
  }

  /**
   * yt-dlp plugin that keeps YouTube's preprocessed player between runs.
   *
   * YouTube links need a JavaScript challenge solved. On the phone QuickJS
   * does it, and preparing the player takes about 35 seconds. yt-dlp can save
   * that work in its cache but keeps the option off, because the files are
   * large (about 4 MB per player). With it on, only the first link after a
   * YouTube player update is slow. [pruneSolverCache] keeps the size down.
   */
  private const val PLUGIN = """# Written by Downhaul, see VideoEngine.kt.
try:
    from yt_dlp.extractor.youtube.jsc._builtin.ejs import EJSBaseJCP

    EJSBaseJCP._ENABLE_PREPROCESSED_PLAYER_CACHE = True
except Exception:
    pass
"""

  /** Folder for `--plugin-dirs`: yt-dlp looks for `<name>/yt_dlp_plugins` in it. */
  private fun pluginDir(context: Context): File = File(context.noBackupFilesDir, "ytdlp-plugins")

  private fun writePlugin(context: Context) {
    val file = File(pluginDir(context), "downhaul/yt_dlp_plugins/extractor/downhaul_jsc.py")
    if (file.isFile && file.readText() == PLUGIN) return
    file.parentFile?.mkdirs()
    file.writeText(PLUGIN)
  }

  /**
   * Keep the four newest preprocessed players: YouTube changes the player every
   * few days and may serve two versions at once.
   */
  private fun pruneSolverCache(context: Context) {
    val files = File(cacheDir(context), "challenge-solver").listFiles() ?: return
    files.filter { it.isFile }
      .sortedByDescending { it.lastModified() }
      .drop(4)
      .forEach { it.delete() }
  }

  /** Options every yt-dlp call gets. */
  private fun addCommonOptions(context: Context, request: YoutubeDLRequest) {
    request.addOption("--cache-dir", cacheDir(context))
    request.addOption("--plugin-dirs", pluginDir(context).absolutePath)
  }

  /**
   * Cache folder for yt-dlp. Without one the library adds `--no-cache-dir`,
   * and yt-dlp then solves YouTube's JavaScript challenge with QuickJS on every
   * link: about 40 seconds each time on a phone.
   */
  private fun cacheDir(context: Context): String =
    File(context.cacheDir, "yt-dlp").apply { mkdirs() }.absolutePath

  /** The full metadata JSON of a link. */
  fun probe(context: Context, url: String): String {
    init(context)
    val request = YoutubeDLRequest(url)
    addCommonOptions(context, request)
    request.addOption("--dump-single-json")
    request.addOption("--no-playlist")
    request.addOption("--no-warnings")
    request.addOption("--skip-download")
    val response = YoutubeDL.getInstance().execute(request)
    return response.out ?: ""
  }

  /**
   * Start the download in the background. Returns at once.
   *
   * [selector] is a `yt-dlp -f` selector; empty means the real best quality.
   * [audioOnly] keeps the sound only and converts it to [audioFormat].
   * [infoJson] is the metadata already read: yt-dlp starts from it and does
   * not read the site again. The file is deleted when the job ends.
   */
  fun start(
    context: Context,
    id: String,
    url: String,
    template: String,
    selector: String = "",
    audioOnly: Boolean = false,
    audioFormat: String = "",
    audioQuality: String = "",
    infoJson: String = "",
  ) {
    val job = Job()
    jobs.entries.removeIf { entry ->
      entry.value.finishedAt > 0 &&
        System.currentTimeMillis() - entry.value.finishedAt > KEEP_FINISHED_MS
    }
    jobs[id] = job

    Thread {
      val report = File(context.cacheDir, "downhaul-video-$id.txt")
      try {
        init(context)
        report.delete()
        val info = infoJson.takeIf { it.isNotBlank() }?.let(::File)?.takeIf { it.isFile }
        val request = if (info != null) {
          YoutubeDLRequest(emptyList()).addOption("--load-info-json", info.absolutePath)
        } else {
          YoutubeDLRequest(url)
        }
        addCommonOptions(context, request)
        request.addOption("-f", selector.ifBlank { "bv*+ba/b" })
        if (audioOnly) {
          request.addOption("-x")
          if (audioFormat.isNotBlank()) {
            request.addOption("--audio-format", audioFormat)
          }
          if (audioQuality.isNotBlank()) {
            request.addOption("--audio-quality", audioQuality)
          }
        } else {
          request.addOption("--merge-output-format", "mp4")
          request.addOption("--remux-video", "mp4")
        }
        request.addOption("--no-playlist")
        request.addOption("--newline")
        request.addOption("--continue")
        request.addOption("--no-mtime")
        request.addOption("--progress-template", PROGRESS_TEMPLATE)
        request.addOption("-o", template)
        request.addCommands(
          listOf("--print-to-file", "after_move:filepath", report.absolutePath)
        )

        job.state = "running"
        val response = YoutubeDL.getInstance().execute(request, id) { _, _, line ->
          onLine(job, line)
        }
        if (response.exitCode == 0) {
          job.path = readReport(report) ?: job.path
          if (job.total > 0) job.downloaded = job.total
          job.percent = 100
          job.state = "done"
        } else {
          job.state = "failed"
          job.error = response.err?.trim()?.takeLast(500) ?: "yt-dlp exit ${response.exitCode}"
        }
      } catch (cancelled: YoutubeDL.CanceledException) {
        job.state = "cancelled"
      } catch (error: Exception) {
        job.state = "failed"
        job.error = error.message ?: error.toString()
      } finally {
        report.delete()
        if (infoJson.isNotBlank()) File(infoJson).delete()
        job.finishedAt = System.currentTimeMillis()
      }
    }.start()
  }

  fun status(id: String): Job? = jobs[id]

  /** Stop a running job. */
  fun cancel(id: String): Boolean = runCatching {
    YoutubeDL.getInstance().destroyProcessById(id)
  }.getOrDefault(false)

  /**
   * Progress of the whole job: a video and an audio stream add up, so the bar
   * grows once and not from 0 to 100 twice.
   */
  fun onLine(job: Job, line: String) {
    if (job.streams == 0) {
      val formats = FORMATS.find(line)
      if (formats != null) job.streams = formats.groupValues[2].split('+').size
    }
    if (line.contains("Destination:")) {
      // A new stream starts: keep the bytes of the one before it.
      if (job.total > job.base) job.base = job.total
      job.started += 1
      job.percent = progressPercent(job, 0f)
      return
    }
    if (line.startsWith(PROGRESS_PREFIX)) parseProgress(job, line)
  }

  private fun parseProgress(job: Job, line: String) {
    val parts = line.trim().split('|')
    if (parts.size < 5) return
    val downloaded = parts[1].toLongOrNull() ?: return
    // The estimate is there until the server sends the real size.
    // yt-dlp prints it as a float: "34868736.0".
    val estimate = parts[2].toDoubleOrNull()?.toLong()
    val exact = parts[3].toLongOrNull()
    val speed = parts[4].toDoubleOrNull()?.toLong()
    // yt-dlp counts fragments on HLS and its own percent stays at 0.0% until
    // the end, so the fragment index is the real position.
    val index = parts.getOrNull(6)?.toLongOrNull()
    val count = parts.getOrNull(7)?.toLongOrNull()
    // A total smaller than what is already there comes from a fragment.
    val streamTotal = listOfNotNull(exact, estimate).firstOrNull { it > downloaded }
    val streamPercent = parts.getOrNull(5)
      ?.filter { it.isDigit() || it == '.' }
      ?.toFloatOrNull()

    job.downloaded = job.base + downloaded
    if (streamTotal != null) {
      job.total = job.base + streamTotal
    } else if (index != null && count != null && count > 0 && index > 0) {
      // The bytes so far scale up to the whole stream.
      job.total = job.base + downloaded * count / index
    } else if (job.total < job.downloaded) {
      job.total = 0
    }
    val fraction = when {
      index != null && count != null && count > 0 && index in 1..count -> index * 100f / count
      streamTotal != null -> downloaded * 100f / streamTotal
      streamPercent != null -> streamPercent
      else -> 0f
    }
    job.percent = progressPercent(job, fraction)
    if (speed != null) job.speed = speed
  }

  private fun progressPercent(job: Job, current: Float): Int {
    val streams = job.streams.coerceAtLeast(1)
    val finished = (job.started - 1).coerceAtLeast(0)
    return ((finished * 100f + current) / streams).toInt().coerceIn(0, 100)
  }

  private fun readReport(report: File): String? {
    if (!report.isFile) return null
    return report.readLines()
      .map { it.trim() }
      .lastOrNull { it.isNotEmpty() && File(it).isFile }
  }
}
