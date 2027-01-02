package ru.volna.volna

import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder
import androidx.core.app.NotificationCompat

/// Foreground service, который держит процесс приложения (и постоянное
/// подключение личного чата) живым, пока приложение свёрнуто.
class VolnaBackgroundService : Service() {
    companion object {
        const val BACKGROUND_CHANNEL = "volna_background"
        const val MESSAGES_CHANNEL = "volna_messages"
        const val ONGOING_ID = 1001

        fun ensureChannels(context: Context) {
            if (Build.VERSION.SDK_INT < Build.VERSION_CODES.O) return
            val manager = context.getSystemService(NotificationManager::class.java) ?: return
            val background = NotificationChannel(
                BACKGROUND_CHANNEL,
                "Работа в фоне",
                NotificationManager.IMPORTANCE_LOW,
            ).apply {
                description = "Постоянное подключение к личным чатам"
                setShowBadge(false)
            }
            val messages = NotificationChannel(
                MESSAGES_CHANNEL,
                "Сообщения",
                NotificationManager.IMPORTANCE_HIGH,
            ).apply {
                description = "Уведомления о новых сообщениях"
            }
            manager.createNotificationChannel(background)
            manager.createNotificationChannel(messages)
        }
    }

    override fun onCreate() {
        super.onCreate()
        ensureChannels(this)
        startForegroundCompat()
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        startForegroundCompat()
        return START_NOT_STICKY
    }

    private fun startForegroundCompat() {
        val openIntent = Intent(this, MainActivity::class.java).apply {
            flags = Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP
        }
        val pending = PendingIntent.getActivity(
            this,
            0,
            openIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
        val notification = NotificationCompat.Builder(this, BACKGROUND_CHANNEL)
            .setSmallIcon(R.mipmap.ic_launcher)
            .setContentTitle("Волна работает в фоне")
            .setContentText("Сообщения и уведомления приходят, пока приложение свёрнуто")
            .setOngoing(true)
            .setPriority(NotificationCompat.PRIORITY_LOW)
            .setContentIntent(pending)
            .build()
        when {
            Build.VERSION.SDK_INT >= 34 -> startForeground(
                ONGOING_ID,
                notification,
                ServiceInfo.FOREGROUND_SERVICE_TYPE_REMOTE_MESSAGING,
            )
            Build.VERSION.SDK_INT >= 29 -> startForeground(ONGOING_ID, notification, 0)
            else -> startForeground(ONGOING_ID, notification)
        }
    }

    override fun onBind(intent: Intent?): IBinder? = null
}
