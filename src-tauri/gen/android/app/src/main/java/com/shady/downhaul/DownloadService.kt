package com.shady.downhaul

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.os.IBinder
import androidx.core.app.NotificationCompat
import androidx.core.content.ContextCompat

/**
 * Foreground service for the downloads.
 *
 * The service keeps the process alive while files download, and shows one low
 * priority notification with the progress. Rust updates it once per second.
 */
class DownloadService : Service() {
  override fun onBind(intent: Intent?): IBinder? = null

  override fun onCreate() {
    super.onCreate()
    val channel = NotificationChannel(
      CHANNEL,
      getString(R.string.notification_channel),
      NotificationManager.IMPORTANCE_LOW,
    )
    channel.setShowBadge(false)
    getSystemService(NotificationManager::class.java).createNotificationChannel(channel)
  }

  override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
    val title = intent?.getStringExtra(EXTRA_TITLE) ?: getString(R.string.app_name)
    val text = intent?.getStringExtra(EXTRA_TEXT).orEmpty()
    val progress = intent?.getIntExtra(EXTRA_PROGRESS, -1) ?: -1
    startForeground(NOTIFICATION_ID, build(title, text, progress))
    return START_NOT_STICKY
  }

  private fun build(title: String, text: String, progress: Int): Notification {
    val open = PendingIntent.getActivity(
      this,
      0,
      Intent(this, MainActivity::class.java).apply {
        flags = Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP
      },
      PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
    )
    val builder = NotificationCompat.Builder(this, CHANNEL)
      .setSmallIcon(R.drawable.ic_stat_download)
      .setContentTitle(title)
      .setContentText(text)
      .setContentIntent(open)
      .setOngoing(true)
      .setOnlyAlertOnce(true)
      .setCategory(NotificationCompat.CATEGORY_PROGRESS)
      .setPriority(NotificationCompat.PRIORITY_LOW)
    if (progress in 0..100) {
      builder.setProgress(100, progress, false)
    } else {
      builder.setProgress(0, 0, true)
    }
    return builder.build()
  }

  companion object {
    private const val CHANNEL = "downhaul_downloads"
    private const val NOTIFICATION_ID = 71
    private const val EXTRA_TITLE = "title"
    private const val EXTRA_TEXT = "text"
    private const val EXTRA_PROGRESS = "progress"

    /** Start the service, or update its notification when it already runs. */
    fun show(context: Context, title: String, text: String, progress: Int) {
      val intent = Intent(context, DownloadService::class.java).apply {
        putExtra(EXTRA_TITLE, title)
        putExtra(EXTRA_TEXT, text)
        putExtra(EXTRA_PROGRESS, progress)
      }
      ContextCompat.startForegroundService(context, intent)
    }

    fun stop(context: Context) {
      context.stopService(Intent(context, DownloadService::class.java))
    }
  }
}
