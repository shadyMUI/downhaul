package com.shady.downhaul

import android.content.ContentUris
import android.content.ContentValues
import android.content.Context
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.provider.MediaStore
import android.webkit.MimeTypeMap
import java.io.File

/**
 * Copy a finished download from the app folder to the public `Download/`.
 *
 * Android 10 and newer go through the MediaStore: no storage permission, and
 * the file shows up in the Files app at once. Older versions write the file
 * directly and need WRITE_EXTERNAL_STORAGE.
 */
object Downloads {
  /** Where the copy went: a path for the window, a handle to delete it later. */
  class Saved(val path: String, val handle: String)

  fun publish(context: Context, source: String, name: String): Saved? {
    val file = File(source)
    if (!file.isFile || name.isBlank()) return null
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
      return throughMediaStore(context, file, name)
    }
    return writeDirectly(file, name)
  }

  /**
   * Delete the copy in `Download/`. [handle] comes from [publish]; a copy made
   * before the app kept handles is looked up by name among the app's own files.
   */
  fun remove(context: Context, handle: String, name: String): Boolean {
    if (handle.startsWith("content://")) {
      return runCatching {
        context.contentResolver.delete(Uri.parse(handle), null, null) > 0
      }.getOrDefault(false)
    }
    if (handle.isNotBlank()) return File(handle).delete()
    if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q || name.isBlank()) return false
    val resolver = context.contentResolver
    val table = MediaStore.Downloads.EXTERNAL_CONTENT_URI
    val selection =
      "${MediaStore.MediaColumns.DISPLAY_NAME} = ? AND ${MediaStore.MediaColumns.OWNER_PACKAGE_NAME} = ?"
    return runCatching {
      resolver.query(
        table,
        arrayOf(MediaStore.MediaColumns._ID),
        selection,
        arrayOf(name, context.packageName),
        "${MediaStore.MediaColumns.DATE_ADDED} DESC",
      )?.use { cursor ->
        if (!cursor.moveToFirst()) return@use false
        val item = ContentUris.withAppendedId(table, cursor.getLong(0))
        resolver.delete(item, null, null) > 0
      } ?: false
    }.getOrDefault(false)
  }

  private fun throughMediaStore(context: Context, file: File, name: String): Saved? {
    val resolver = context.contentResolver
    val values = ContentValues().apply {
      put(MediaStore.MediaColumns.DISPLAY_NAME, name)
      put(MediaStore.MediaColumns.MIME_TYPE, mime(name))
      put(MediaStore.MediaColumns.RELATIVE_PATH, Environment.DIRECTORY_DOWNLOADS)
      put(MediaStore.MediaColumns.IS_PENDING, 1)
    }
    val uri = resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values) ?: return null
    var copied = false
    try {
      resolver.openOutputStream(uri)?.use { output ->
        file.inputStream().use { input -> input.copyTo(output) }
        copied = true
      }
      if (!copied) return null
      val done = ContentValues().apply { put(MediaStore.MediaColumns.IS_PENDING, 0) }
      resolver.update(uri, done, null, null)
      file.delete()
      return Saved("Download/$name", uri.toString())
    } catch (error: Exception) {
      resolver.delete(uri, null, null)
      return null
    } finally {
      if (!copied) resolver.delete(uri, null, null)
    }
  }

  @Suppress("DEPRECATION")
  private fun writeDirectly(file: File, name: String): Saved? {
    val folder = Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS)
    if (!folder.exists() && !folder.mkdirs()) return null
    var target = File(folder, name)
    var index = 1
    while (target.exists()) {
      val dot = name.lastIndexOf('.')
      val base = if (dot > 0) name.substring(0, dot) else name
      val ext = if (dot > 0) name.substring(dot) else ""
      target = File(folder, "$base ($index)$ext")
      index += 1
    }
    return try {
      file.inputStream().use { input -> target.outputStream().use { input.copyTo(it) } }
      file.delete()
      Saved(target.absolutePath, target.absolutePath)
    } catch (error: Exception) {
      null
    }
  }

  private fun mime(name: String): String {
    val ext = name.substringAfterLast('.', "").lowercase()
    return MimeTypeMap.getSingleton().getMimeTypeFromExtension(ext)
      ?: "application/octet-stream"
  }
}
