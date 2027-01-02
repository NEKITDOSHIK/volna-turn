package ru.volna.volna

import android.Manifest
import android.app.PendingIntent
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import androidx.core.app.NotificationCompat
import androidx.core.app.NotificationManagerCompat
import androidx.core.content.ContextCompat
import androidx.media3.common.MediaItem
import androidx.media3.common.MimeTypes
import androidx.media3.effect.Presentation
import androidx.media3.transformer.Composition
import androidx.media3.transformer.EditedMediaItem
import androidx.media3.transformer.Effects
import androidx.media3.transformer.ExportException
import androidx.media3.transformer.ExportResult
import androidx.media3.transformer.Transformer
import io.flutter.embedding.android.FlutterActivity
import io.flutter.embedding.engine.FlutterEngine
import io.flutter.plugin.common.MethodChannel
import java.io.File

class MainActivity : FlutterActivity() {
    private var pendingPermissionResult: MethodChannel.Result? = null
    private val notificationRequestCode = 4201
    private var activeTransformer: Transformer? = null

    override fun configureFlutterEngine(flutterEngine: FlutterEngine) {
        super.configureFlutterEngine(flutterEngine)
        VolnaBackgroundService.ensureChannels(this)
        MethodChannel(
            flutterEngine.dartExecutor.binaryMessenger,
            "ru.volna/background",
        ).setMethodCallHandler { call, result ->
            when (call.method) {
                "requestNotificationPermission" -> requestNotificationPermission(result)
                "isNotificationPermissionGranted" -> result.success(hasNotificationPermission())
                "startBackground" -> {
                    try {
                        val intent = Intent(this, VolnaBackgroundService::class.java)
                        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                            startForegroundService(intent)
                        } else {
                            startService(intent)
                        }
                        result.success(true)
                    } catch (_: Exception) {
                        result.success(false)
                    }
                }
                "stopBackground" -> {
                    stopService(Intent(this, VolnaBackgroundService::class.java))
                    result.success(null)
                }
                "showNotification" -> {
                    val title = call.argument<String>("title") ?: "Волна"
                    val body = call.argument<String>("body") ?: ""
                    val id = call.argument<Int>("id") ?: 2000
                    result.success(showMessageNotification(title, body, id))
                }
                else -> result.notImplemented()
            }
        }
        MethodChannel(
            flutterEngine.dartExecutor.binaryMessenger,
            "ru.volna/media",
        ).setMethodCallHandler { call, result ->
            when (call.method) {
                "compressVideo" -> compressVideo(call.argument<String>("path"), result)
                else -> result.notImplemented()
            }
        }
    }

    /// Сжимает видео до 720p H.264/AAC через Media3 Transformer.
    private fun compressVideo(path: String?, result: MethodChannel.Result) {
        if (path.isNullOrEmpty()) {
            result.error("bad_args", "Не передан путь к видео", null)
            return
        }
        val input = File(path)
        if (!input.exists()) {
            result.error("not_found", "Видеофайл не найден", null)
            return
        }
        if (activeTransformer != null) {
            result.error("busy", "Уже идёт сжатие другого видео", null)
            return
        }
        val output = File(cacheDir, "volna_video_${System.currentTimeMillis()}.mp4")
        if (output.exists()) output.delete()
        val effects = Effects(
            emptyList(),
            listOf(
                Presentation.createForWidthAndHeight(
                    1280,
                    720,
                    Presentation.LAYOUT_SCALE_TO_FIT,
                ),
            ),
        )
        val edited = EditedMediaItem.Builder(MediaItem.fromUri(Uri.fromFile(input)))
            .setEffects(effects)
            .build()
        val listener = object : Transformer.Listener {
            override fun onCompleted(composition: Composition, exportResult: ExportResult) {
                activeTransformer = null
                if (output.exists() && output.length() > 0) {
                    result.success(output.absolutePath)
                } else {
                    result.error("compress_failed", "Не удалось сжать видео", null)
                }
            }

            override fun onError(
                composition: Composition,
                exportResult: ExportResult,
                exportException: ExportException,
            ) {
                activeTransformer = null
                output.delete()
                result.error(
                    "compress_failed",
                    exportException.message ?: "Не удалось сжать видео",
                    null,
                )
            }
        }
        try {
            val transformer = Transformer.Builder(this)
                .setVideoMimeType(MimeTypes.VIDEO_H264)
                .setAudioMimeType(MimeTypes.AUDIO_AAC)
                .addListener(listener)
                .build()
            activeTransformer = transformer
            transformer.start(edited, output.absolutePath)
        } catch (error: Exception) {
            activeTransformer = null
            output.delete()
            result.error(
                "compress_failed",
                error.message ?: "Не удалось сжать видео",
                null,
            )
        }
    }

    private fun hasNotificationPermission(): Boolean {
        if (Build.VERSION.SDK_INT < 33) return true
        return ContextCompat.checkSelfPermission(
            this,
            Manifest.permission.POST_NOTIFICATIONS,
        ) == PackageManager.PERMISSION_GRANTED
    }

    private fun requestNotificationPermission(result: MethodChannel.Result) {
        if (hasNotificationPermission()) {
            result.success(true)
            return
        }
        if (pendingPermissionResult != null) {
            result.success(false)
            return
        }
        pendingPermissionResult = result
        requestPermissions(
            arrayOf(Manifest.permission.POST_NOTIFICATIONS),
            notificationRequestCode,
        )
    }

    override fun onRequestPermissionsResult(
        requestCode: Int,
        permissions: Array<out String>,
        grantResults: IntArray,
    ) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        if (requestCode == notificationRequestCode) {
            pendingPermissionResult?.success(hasNotificationPermission())
            pendingPermissionResult = null
        }
    }

    private fun showMessageNotification(title: String, body: String, id: Int): Boolean {
        if (!hasNotificationPermission()) return false
        VolnaBackgroundService.ensureChannels(this)
        val openIntent = Intent(this, MainActivity::class.java).apply {
            flags = Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP
        }
        val pending = PendingIntent.getActivity(
            this,
            id,
            openIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
        val notification = NotificationCompat.Builder(
            this,
            VolnaBackgroundService.MESSAGES_CHANNEL,
        )
            .setSmallIcon(R.mipmap.ic_launcher)
            .setContentTitle(title)
            .setContentText(body)
            .setStyle(NotificationCompat.BigTextStyle().bigText(body))
            .setAutoCancel(true)
            .setPriority(NotificationCompat.PRIORITY_HIGH)
            .setDefaults(NotificationCompat.DEFAULT_ALL)
            .setContentIntent(pending)
            .build()
        return try {
            NotificationManagerCompat.from(this).notify(id, notification)
            true
        } catch (_: SecurityException) {
            false
        }
    }
}
