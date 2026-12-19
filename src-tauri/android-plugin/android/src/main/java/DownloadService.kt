package dev.vista.android

import android.app.Notification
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
import androidx.core.app.NotificationManagerCompat
import androidx.core.app.ServiceCompat
import androidx.core.content.ContextCompat

/**
 * Keeps Vista running while downloads.rs works through its queue, so a
 * download carries on with the screen off, in the background or with Vista
 * swiped away from recent apps. Android only allows that for an app showing
 * a notification: it says what's downloading, how far along, and has a
 * Cancel button. Rust sends `update` as things change (and every second
 * while downloading); Cancel is passed back as the answer to the next one.
 */
class DownloadService : Service() {
    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        synchronized(Companion) {
            if (intent?.action == ACTION_CANCEL) {
                // Only while something downloads; a late tap mustn't cancel the next ones.
                if (instance != null && current != null) cancelAsked = true
                // Not while a start is on its way: that has to reach startForeground.
                if (instance == null && !starting) stopSelf(startId)
                return START_NOT_STICKY
            }
            starting = false
            instance = this
            // Android ends the app unless this comes first, even when the
            // downloads were done before the service got going.
            try {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                    startForeground(PROGRESS_ID, progress(this, current ?: DownloadArgs()), ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC)
                } else {
                    startForeground(PROGRESS_ID, progress(this, current ?: DownloadArgs()))
                }
            } catch (e: Exception) {
                // Not allowed right now (Vista was in the background, or the
                // daily allowance is used up); the download still goes on for
                // as long as Android keeps Vista. Not tried again until it's done.
                refused = true
                finish()
                return START_NOT_STICKY
            }
            if (current == null) finish()
        }
        return START_NOT_STICKY
    }

    /** Android 15 and newer allow a few hours a day of this; then it has to stop. */
    override fun onTimeout(startId: Int, fgsType: Int) {
        synchronized(Companion) {
            refused = true
            finish()
        }
    }

    override fun onDestroy() {
        synchronized(Companion) {
            if (instance === this) instance = null
        }
        super.onDestroy()
    }

    private fun finish() {
        if (instance === this) instance = null
        ServiceCompat.stopForeground(this, ServiceCompat.STOP_FOREGROUND_REMOVE)
        stopSelf()
    }

    companion object {
        private const val CHANNEL = "downloads"
        private const val PROGRESS_ID = 7301
        private const val DONE_ID = 7302
        private const val ACTION_CANCEL = "dev.vista.android.CANCEL_DOWNLOADS"

        /** The running service, once it's in the foreground. */
        private var instance: DownloadService? = null

        /** Asked to start, and not there yet. */
        private var starting = false

        /** Android refused to let it run this time. */
        private var refused = false

        private var cancelAsked = false

        /** What's downloading; null once it's done. */
        private var current: DownloadArgs? = null

        /**
         * Shows how the downloads are going, or with no `title`, that they're
         * done. Returns true once after Cancel was tapped.
         */
        @Synchronized
        fun update(context: Context, args: DownloadArgs): Boolean {
            val app = context.applicationContext
            val before = current
            if (args.title == null) {
                current = null
                cancelAsked = false
                refused = false
                // A service still starting stops itself once it's up (onStartCommand).
                instance?.finish()
                if (before != null && (args.finished > 0 || args.failed > 0)) post(app, DONE_ID, done(app, args))
                return false
            }
            current = args
            val service = instance
            if (service != null) {
                if (before == null || !same(before, args)) post(app, PROGRESS_ID, progress(app, args))
            } else if (!starting && !refused) {
                starting = true
                try {
                    ContextCompat.startForegroundService(app, Intent(app, DownloadService::class.java))
                } catch (e: Exception) {
                    starting = false
                    refused = true
                }
            }
            val cancel = cancelAsked
            cancelAsked = false
            return cancel
        }

        private fun same(a: DownloadArgs, b: DownloadArgs) =
            a.title == b.title && a.percent == b.percent && a.waiting == b.waiting

        private fun post(context: Context, id: Int, notification: Notification) {
            try {
                NotificationManagerCompat.from(context).notify(id, notification)
            } catch (e: SecurityException) {
                // Notifications are off; the downloads go on anyway.
            }
        }

        private fun channel(context: Context) {
            val manager = context.getSystemService(NotificationManager::class.java)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O && manager.getNotificationChannel(CHANNEL) == null) {
                manager.createNotificationChannel(NotificationChannel(CHANNEL, "Downloads", NotificationManager.IMPORTANCE_LOW).apply {
                    description = "How downloads for offline watching are going"
                })
            }
        }

        /** Tapping a notification opens Vista. */
        private fun openApp(context: Context): PendingIntent? {
            val intent = context.packageManager.getLaunchIntentForPackage(context.packageName) ?: return null
            return PendingIntent.getActivity(context, 0, intent, PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT)
        }

        private fun progress(context: Context, args: DownloadArgs): Notification {
            channel(context)
            val cancel = PendingIntent.getService(
                context,
                1,
                Intent(context, DownloadService::class.java).setAction(ACTION_CANCEL),
                PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
            )
            val parts = listOfNotNull(
                if (args.percent >= 0) "${args.percent}%" else "Starting…",
                if (args.waiting > 0) "${args.waiting} more waiting" else null,
            )
            return NotificationCompat.Builder(context, CHANNEL)
                .setSmallIcon(R.drawable.ic_stat_vista)
                .setContentTitle(args.title ?: "Downloading")
                .setContentText(parts.joinToString(" · "))
                .setProgress(100, args.percent.coerceIn(0, 100), args.percent < 0)
                .setOngoing(true)
                .setOnlyAlertOnce(true)
                .setSilent(true)
                .setContentIntent(openApp(context))
                .addAction(0, "Cancel", cancel)
                .setForegroundServiceBehavior(NotificationCompat.FOREGROUND_SERVICE_IMMEDIATE)
                .build()
        }

        private fun done(context: Context, args: DownloadArgs): Notification {
            channel(context)
            fun videos(n: Int) = if (n == 1) "1 video" else "$n videos"
            val title = if (args.finished > 0) "Downloaded ${videos(args.finished)}" else "Downloads stopped"
            val text = if (args.failed > 0) "${videos(args.failed)} couldn't be downloaded" else "Ready to watch offline"
            return NotificationCompat.Builder(context, CHANNEL)
                .setSmallIcon(R.drawable.ic_stat_vista)
                .setContentTitle(title)
                .setContentText(text)
                .setContentIntent(openApp(context))
                .setAutoCancel(true)
                .build()
        }
    }
}
