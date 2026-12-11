package com.shady.downhaul

import android.content.Intent
import android.os.Bundle
import androidx.activity.enableEdgeToEdge
import androidx.core.app.ActivityCompat

class MainActivity : TauriActivity() {
  override fun onCreate(savedInstanceState: Bundle?) {
    enableEdgeToEdge()
    // A share can start the app: keep the link for the webview.
    ShareRelay.offer(intent)
    super.onCreate(savedInstanceState)
    askForNotifications()
  }

  // The app was already open when another app shared a link.
  override fun onNewIntent(intent: Intent) {
    ShareRelay.offer(intent)
    super.onNewIntent(intent)
    setIntent(intent)
  }

  private fun askForNotifications() {
    val permission =
      if (android.os.Build.VERSION.SDK_INT >= android.os.Build.VERSION_CODES.TIRAMISU) {
        android.Manifest.permission.POST_NOTIFICATIONS
      } else if (android.os.Build.VERSION.SDK_INT <= android.os.Build.VERSION_CODES.P) {
        android.Manifest.permission.WRITE_EXTERNAL_STORAGE
      } else {
        return
      }
    if (ActivityCompat.checkSelfPermission(this, permission) !=
      android.content.pm.PackageManager.PERMISSION_GRANTED
    ) {
      ActivityCompat.requestPermissions(this, arrayOf(permission), 1)
    }
  }
}
