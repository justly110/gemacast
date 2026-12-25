package com.apir.gemacast

import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Intent
import android.content.pm.ServiceInfo
import android.media.AudioAttributes
import android.media.AudioFocusRequest
import android.media.AudioManager
import android.os.Binder
import android.os.Build
import android.os.IBinder
import android.os.PowerManager
import android.support.v4.media.MediaMetadataCompat
import android.support.v4.media.session.MediaSessionCompat
import android.support.v4.media.session.PlaybackStateCompat
import androidx.core.app.NotificationCompat
import androidx.media.app.NotificationCompat.MediaStyle

import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.cancel
import kotlinx.coroutines.launch
import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.InetAddress
import android.content.Context
import android.net.wifi.WifiManager

class GemaCastService : Service() {
    companion object {
        const val CHANNEL_ID = "GemaCastChannel"
        const val NOTIFICATION_ID = 1
        @Volatile
        var isRunning = false
            private set
    }

    inner class LocalBinder : Binder() {
        fun getService(): GemaCastService = this@GemaCastService
    }

    private val binder = LocalBinder()

    // Null between streams. `stopStreaming()` releases the session outright rather
    // than merely deactivating it, because `MainActivity` binds with
    // BIND_AUTO_CREATE and Android does not destroy a started+bound service on
    // `stopSelf()` — so `onDestroy()` (the old release site) never runs while the
    // app is in the foreground, and the panel kept rendering a dead session.
    // A released MediaSessionCompat cannot be reactivated, so each stream gets a
    // fresh one via `ensureMediaSession()`; null is the "no session held" guard.
    private var mediaSession: MediaSessionCompat? = null
    private lateinit var audioManager: AudioManager
    private var audioFocusRequest: AudioFocusRequest? = null
    private var wakeLock: PowerManager.WakeLock? = null
    private var highPerfWifiLock: WifiManager.WifiLock? = null
    private var lowLatencyWifiLock: WifiManager.WifiLock? = null
    private val scope = CoroutineScope(Dispatchers.IO)

    private var isPlayingState = true
    @Volatile private var isPlaybackActive = false
    @Volatile private var isMicrophoneActive = false

    private fun syncRunningFlag() {
        isRunning = isPlaybackActive || isMicrophoneActive
    }

    private fun activeForegroundTypes(): Int {
        var types = 0
        if (isPlaybackActive) {
            types = types or ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK
        }
        if (isMicrophoneActive) {
            types = types or ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE
        }
        return types
    }

    override fun onCreate() {
        super.onCreate()
        audioManager = getSystemService(AUDIO_SERVICE) as AudioManager
        createNotificationChannel()
    }

    // Creates the media session if this service is not currently holding one.
    // Idempotent — the START branch may arrive repeatedly for one stream.
    private fun ensureMediaSession(): MediaSessionCompat {
        mediaSession?.let { return it }
        val session = MediaSessionCompat(this, "GemaCastSession").apply {
            setCallback(object : MediaSessionCompat.Callback() {
                override fun onPlay() {
                    sendUdpCommand("RESUME")
                }

                override fun onPause() {
                    sendUdpCommand("STOP_STREAM")
                }

                override fun onStop() {
                    sendUdpCommand("DISCONNECT")
                }
            })
        }
        mediaSession = session
        return session
    }

    // Releases the session and drops it from the system's MediaSessionManager.
    // Null-guarded, so the `stopStreaming()` → `onDestroy()` double-release path
    // is a no-op on the second call.
    private fun releaseMediaSession() {
        val session = mediaSession ?: return
        mediaSession = null
        session.isActive = false
        // Clear the text the panel draws, and disarm the transport controls so a
        // stale panel cannot fire RESUME into a torn-down session.
        session.setMetadata(null)
        session.setCallback(null)
        session.release()
    }

    private fun updatePlaybackState(playing: Boolean) {
        // No session means no stream: nothing to render, nothing to update.
        val session = mediaSession ?: return
        isPlayingState = playing
        val state = if (playing) PlaybackStateCompat.STATE_PLAYING else PlaybackStateCompat.STATE_PAUSED
        session.setPlaybackState(
            PlaybackStateCompat.Builder()
                // 0f playback speed tells the system the seekbar shouldn't progress
                .setState(state, PlaybackStateCompat.PLAYBACK_POSITION_UNKNOWN, 0f)
                .setActions(
                    PlaybackStateCompat.ACTION_PLAY or
                    PlaybackStateCompat.ACTION_PAUSE or
                    PlaybackStateCompat.ACTION_PLAY_PAUSE or
                    PlaybackStateCompat.ACTION_STOP
                )
                .build()
        )
        // explicitly clearing duration and providing title/artist
        // to encourage the lockscreen to treat it as a live radio broadcast
        session.setMetadata(
            MediaMetadataCompat.Builder()
                .putString(MediaMetadataCompat.METADATA_KEY_TITLE, "Streaming audio from PC…")
                .putString(MediaMetadataCompat.METADATA_KEY_ARTIST, "Gemacast Live")
                .putLong(MediaMetadataCompat.METADATA_KEY_DURATION, -1L)
                .build()
        )
        if (isRunning) {
            buildAndShowNotification()
        }
    }

    private fun acquireWakeLock() {
        if (wakeLock?.isHeld != true) {
            val pm = getSystemService(POWER_SERVICE) as PowerManager
            wakeLock = pm.newWakeLock(
                PowerManager.PARTIAL_WAKE_LOCK,
                "GemaCast::StreamingWakeLock"
            ).also {
                it.acquire(4 * 60 * 60 * 1000L) // 4 hours max
            }
        }

        val wifiManager = applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            if (lowLatencyWifiLock?.isHeld != true) {
                lowLatencyWifiLock = wifiManager.createWifiLock(WifiManager.WIFI_MODE_FULL_LOW_LATENCY, "GemaCast::StreamingLowLatencyWifiLock").also {
                    it.acquire()
                }
            }
        } else {
            @Suppress("DEPRECATION")
            if (highPerfWifiLock?.isHeld != true) {
                highPerfWifiLock = wifiManager.createWifiLock(WifiManager.WIFI_MODE_FULL_HIGH_PERF, "GemaCast::StreamingHighPerfWifiLock").also {
                    it.acquire()
                }
            }
        }
    }

    private val audioFocusChangeListener = AudioManager.OnAudioFocusChangeListener { focusChange ->
        when (focusChange) {
            AudioManager.AUDIOFOCUS_LOSS -> {
                // A permanent loss of audio focus (e.g. another music player was manually started).
                sendUdpCommand("DISCONNECT")
                scope.launch {
                    kotlinx.coroutines.delay(300)
                    stopStreaming()
                }
            }
            AudioManager.AUDIOFOCUS_LOSS_TRANSIENT -> {
                // A phone call or strong interruption started, pause the stream safely.
                sendUdpCommand("STOP_STREAM")
            }
            AudioManager.AUDIOFOCUS_LOSS_TRANSIENT_CAN_DUCK -> {
                // Notification sound. Do nothing, just mix over it.
            }
            AudioManager.AUDIOFOCUS_GAIN -> {
                // The phone call ended or interruption finished. Resume playback.
                if (isPlaybackActive && !isPlayingState) {
                    sendUdpCommand("RESUME")
                }
            }
        }
    }

    private fun requestAudioFocus() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            val attrs = AudioAttributes.Builder()
                .setUsage(AudioAttributes.USAGE_MEDIA)
                .setContentType(AudioAttributes.CONTENT_TYPE_MUSIC)
                .build()
            audioFocusRequest = AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN)
                .setAudioAttributes(attrs)
                .setAcceptsDelayedFocusGain(true)
                .setOnAudioFocusChangeListener(audioFocusChangeListener)
                .build()
            audioManager.requestAudioFocus(audioFocusRequest!!)
        } else {
            @Suppress("DEPRECATION")
            audioManager.requestAudioFocus(audioFocusChangeListener, AudioManager.STREAM_MUSIC, AudioManager.AUDIOFOCUS_GAIN)
        }
    }

    private fun createNotificationChannel() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            val channel = NotificationChannel(
                CHANNEL_ID,
                "Gemacast 后台音频",
                NotificationManager.IMPORTANCE_LOW
            ).apply {
                description = "保持后台音频流处于活跃状态"
                setShowBadge(false)
            }
            (getSystemService(NOTIFICATION_SERVICE) as NotificationManager)
                .createNotificationChannel(channel)
        }
    }

    private var cachedIpcPort: Int? = null
    private var lastIpcPortFileTime: Long = 0L

    private fun sendUdpCommand(command: String) {
        scope.launch {
            try {
                val ipcPortFile = java.io.File(cacheDir, ".ipc_port")
                if (ipcPortFile.exists()) {
                    val lastModified = ipcPortFile.lastModified()
                    if (cachedIpcPort == null || lastModified > lastIpcPortFileTime) {
                        cachedIpcPort = ipcPortFile.readText().trim().toIntOrNull()
                        lastIpcPortFileTime = lastModified
                    }
                }
                val port = cachedIpcPort ?: return@launch
                
                DatagramSocket().use { socket ->
                    val data = command.toByteArray()
                    val packet = DatagramPacket(data, data.size, InetAddress.getByName("127.0.0.1"), port)
                    socket.send(packet)
                }
            } catch (e: Exception) {
                e.printStackTrace()
            }
        }
    }

    private fun buildMicrophoneNotification(): android.app.Notification {
        val openIntent = Intent(this, MainActivity::class.java).apply {
            flags = Intent.FLAG_ACTIVITY_SINGLE_TOP
        }
        val pendingOpenIntent = PendingIntent.getActivity(
            this, 0, openIntent,
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
        )

        val stopIntent = Intent(this, GemaCastService::class.java).apply { action = "USER_STOP_MICROPHONE" }
        val pendingStopIntent = PendingIntent.getService(
            this, 1, stopIntent,
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
        )

        return NotificationCompat.Builder(this, CHANNEL_ID)
            .setContentTitle("Gemacast 麦克风")
            .setContentText("手机麦克风正在向电脑传输声音")
            .setSmallIcon(R.mipmap.ic_launcher)
            .setContentIntent(pendingOpenIntent)
            .setOngoing(true)
            .setSilent(true)
            .addAction(android.R.drawable.ic_menu_close_clear_cancel, "停止", pendingStopIntent)
            .setPriority(NotificationCompat.PRIORITY_LOW)
            .build()
    }

    private fun startMicrophoneForeground() {
        if (androidx.core.content.ContextCompat.checkSelfPermission(
                this,
                android.Manifest.permission.RECORD_AUDIO
            ) != android.content.pm.PackageManager.PERMISSION_GRANTED
        ) {
            // Permission loss only ends the microphone direction; playback stays alive.
            sendUdpCommandSync("STOP_MICROPHONE")
            stopMicrophoneOnly()
            return
        }

        isMicrophoneActive = true
        syncRunningFlag()
        if (!isPlaybackActive) {
            isPlayingState = true
            releaseMediaSession()
            if (audioFocusRequest != null && Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                audioManager.abandonAudioFocusRequest(audioFocusRequest!!)
                audioFocusRequest = null
            } else {
                @Suppress("DEPRECATION")
                audioManager.abandonAudioFocus(audioFocusChangeListener)
            }
        }
        acquireWakeLock()

        try {
            val notification = buildMicrophoneNotification()
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                startForeground(NOTIFICATION_ID, notification, activeForegroundTypes())
            } else {
                startForeground(NOTIFICATION_ID, notification)
            }
        } catch (e: Exception) {
            e.printStackTrace()
            android.util.Log.e("GemaCastService", "Failed to start microphone foreground service", e)
            sendUdpCommandSync("STOP_MICROPHONE")
            isMicrophoneActive = false
            syncRunningFlag()
            if (isPlaybackActive) {
                buildAndShowNotification()
            } else {
                stopStreaming()
            }
        }
    }

    private fun sendUdpCommandSync(command: String) {
        try {
            val ipcPortFile = java.io.File(cacheDir, ".ipc_port")
            if (ipcPortFile.exists()) {
                val lastModified = ipcPortFile.lastModified()
                if (cachedIpcPort == null || lastModified > lastIpcPortFileTime) {
                    cachedIpcPort = ipcPortFile.readText().trim().toIntOrNull()
                    lastIpcPortFileTime = lastModified
                }
            }
            val port = cachedIpcPort ?: return

            DatagramSocket().use { socket ->
                val data = command.toByteArray()
                val packet = DatagramPacket(data, data.size, InetAddress.getByName("127.0.0.1"), port)
                socket.send(packet)
            }
        } catch (e: Exception) {
            e.printStackTrace()
        }
    }

    private fun buildAndShowNotification() {
        val notification = if (isMicrophoneActive) {
            buildMicrophoneNotification()
        } else {
            // `MediaStyle().setMediaSession(token)` captures the token at build time.
            // A fresh session per stream means a fresh token, and the START branch
            // calls `ensureMediaSession()` BEFORE `updatePlaybackState(true)` — that
            // order is load-bearing; inverting it would bind the notification to a
            // session that is not the one the panel controls.
            buildNotificationForPlaybackState(isPlayingState) ?: return
        }
        try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                startForeground(NOTIFICATION_ID, notification, activeForegroundTypes())
            } else {
                startForeground(NOTIFICATION_ID, notification)
            }
        } catch (e: Exception) {
            e.printStackTrace()
            if (isMicrophoneActive && !isPlaybackActive) {
                sendUdpCommandSync("STOP_MICROPHONE")
                isMicrophoneActive = false
                syncRunningFlag()
                stopStreaming()
            }
        }
    }

    private fun buildNotificationForPlaybackState(playing: Boolean): android.app.Notification? {
        val sessionToken = mediaSession?.sessionToken ?: return null
        val openIntent = Intent(this, MainActivity::class.java).apply {
            flags = Intent.FLAG_ACTIVITY_SINGLE_TOP
        }
        val pendingOpenIntent = PendingIntent.getActivity(
            this, 0, openIntent,
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
        )

        val disconnectIntent = Intent(this, GemaCastService::class.java).apply { action = "USER_DISCONNECT" }
        val pendingDisconnectIntent = PendingIntent.getService(this, 1, disconnectIntent, PendingIntent.FLAG_IMMUTABLE)

        val playPauseActionText = if (playing) "暂停" else "继续"
        val playPauseIcon = if (playing) android.R.drawable.ic_media_pause else android.R.drawable.ic_media_play
        val playPauseIntent = Intent(this, GemaCastService::class.java).apply { action = if (playing) "USER_PAUSE" else "USER_RESUME" }
        val pendingPlayPauseIntent = PendingIntent.getService(this, 4, playPauseIntent, PendingIntent.FLAG_MUTABLE or PendingIntent.FLAG_UPDATE_CURRENT)

        return NotificationCompat.Builder(this, CHANNEL_ID)
            .setContentTitle("Gemacast")
            .setContentText(if (playing) "正在接收电脑音频…" else "已暂停")
            .setSmallIcon(R.mipmap.ic_launcher)
            .setContentIntent(pendingOpenIntent)
            .setOngoing(playing)
            .setSilent(true)
            .addAction(playPauseIcon, playPauseActionText, pendingPlayPauseIntent)
            .addAction(android.R.drawable.ic_menu_close_clear_cancel, "断开连接", pendingDisconnectIntent)
            .setStyle(
                MediaStyle()
                    .setShowActionsInCompactView(0, 1)
                    .setMediaSession(sessionToken)
            )
            .setPriority(NotificationCompat.PRIORITY_LOW)
            .build()
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (isMicrophoneActive && androidx.core.content.ContextCompat.checkSelfPermission(
                this,
                android.Manifest.permission.RECORD_AUDIO
            ) != android.content.pm.PackageManager.PERMISSION_GRANTED
        ) {
            // The system revoked recording permission: drop only the microphone direction.
            sendUdpCommandSync("STOP_MICROPHONE")
            stopMicrophoneOnly()
            return START_NOT_STICKY
        }

        when (intent?.action) {
            "SYNC_MICROPHONE" -> {
                startMicrophoneForeground()
                return START_NOT_STICKY
            }
            "SYNC_MICROPHONE_STOP" -> {
                stopMicrophoneOnly()
                return START_NOT_STICKY
            }
            "USER_STOP_MICROPHONE" -> {
                sendUdpCommand("STOP_MICROPHONE")
                return START_NOT_STICKY
            }
        }

        val currentState = when {
            !isPlaybackActive -> PlaybackState.STOPPED
            isPlayingState -> PlaybackState.PLAYING
            else -> PlaybackState.PAUSED
        }
        val transition = PlaybackStateReducer.reduce(currentState, intent?.action)

        transition.command?.let { command ->
            sendUdpCommand(command)
            // Rust owns authoritative state. Keep the current MediaSession state
            // until the frontend acknowledges the command with a SYNC action.
            return START_NOT_STICKY
        }

        if (transition.cleanup) {
            stopPlaybackOnly()
            return START_NOT_STICKY
        }

        when (transition.state) {
            PlaybackState.PAUSED -> {
                if (isPlaybackActive) {
                    updatePlaybackState(false)
                } else if (isMicrophoneActive) {
                    buildAndShowNotification()
                }
            }
            PlaybackState.PLAYING -> {
                val isExclusive = intent?.getBooleanExtra("EXCLUSIVE_MODE", false) ?: false
                isPlaybackActive = true
                syncRunningFlag()
                // Must precede `updatePlaybackState(true)` below — see the token
                // note in `buildAndShowNotification()`.
                ensureMediaSession().isActive = true
                acquireWakeLock()
                if (isExclusive) {
                    requestAudioFocus()
                } else {
                    // If Exclusive is OFF, we abandon audio focus so the user can freely use Twitter/TikTok 
                    // without Android killing the audio stream.
                    if (audioFocusRequest != null && Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                        audioManager.abandonAudioFocusRequest(audioFocusRequest!!)
                    } else {
                        @Suppress("DEPRECATION")
                        audioManager.abandonAudioFocus(audioFocusChangeListener)
                    }
                }
                updatePlaybackState(true)
            }
            PlaybackState.STOPPED -> stopPlaybackOnly()
        }
        return START_NOT_STICKY
    }

    private fun releasePlaybackSession() {
        // Post the terminal state first so any attached controller observes
        // STATE_STOPPED, then drop the session entirely. Deactivating alone is
        // not enough: an unreleased session stays in MediaSessionManager and OEM
        // panels keep rendering its last-known metadata.
        mediaSession?.let { session ->
            session.isActive = false
            session.setPlaybackState(
                PlaybackStateCompat.Builder()
                    .setState(PlaybackStateCompat.STATE_STOPPED, PlaybackStateCompat.PLAYBACK_POSITION_UNKNOWN, 0f)
                    .build()
            )
        }
        releaseMediaSession()
    }

    private fun abandonAudioFocus() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            audioFocusRequest?.let { audioManager.abandonAudioFocusRequest(it) }
            audioFocusRequest = null
        } else {
            @Suppress("DEPRECATION")
            audioManager.abandonAudioFocus(audioFocusChangeListener)
        }
    }

    private fun stopPlaybackOnly() {
        isPlaybackActive = false
        syncRunningFlag()
        releasePlaybackSession()
        abandonAudioFocus()
        if (isMicrophoneActive) {
            // Playback stopped while the microphone is still streaming: keep the
            // foreground service, wake lock, and microphone notification alive.
            acquireWakeLock()
            buildAndShowNotification()
        } else {
            stopStreaming()
        }
    }

    private fun stopMicrophoneOnly() {
        isMicrophoneActive = false
        syncRunningFlag()
        if (isPlaybackActive) {
            // Microphone stopped while playback is still connected: keep the
            // MediaSession and restore the playback notification/foreground type.
            acquireWakeLock()
            buildAndShowNotification()
        } else {
            stopStreaming()
        }
    }

    private fun stopStreaming() {
        isPlaybackActive = false
        isMicrophoneActive = false
        syncRunningFlag()
        releasePlaybackSession()
        wakeLock?.let { if (it.isHeld) it.release() }
        wakeLock = null
        highPerfWifiLock?.let { if (it.isHeld) it.release() }
        highPerfWifiLock = null
        lowLatencyWifiLock?.let { if (it.isHeld) it.release() }
        lowLatencyWifiLock = null
        abandonAudioFocus()
        try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N) {
                stopForeground(STOP_FOREGROUND_REMOVE)
            } else {
                @Suppress("DEPRECATION")
                stopForeground(true)
            }
        } catch (e: Exception) {
            e.printStackTrace()
        }
        stopSelf()
    }

    override fun onBind(intent: Intent?): IBinder = binder

    override fun onTaskRemoved(rootIntent: Intent?) {
        // User swiped app from recents — stop the service cleanly.
        // Send the UDP command synchronously on a background thread and
        // block briefly so the packet is actually sent before we tear down.
        try {
            val ipcPortFile = java.io.File(cacheDir, ".ipc_port")
            if (ipcPortFile.exists()) {
                val port = ipcPortFile.readText().trim().toIntOrNull()
                if (port != null) {
                    DatagramSocket().use { socket ->
                        val data = "DISCONNECT".toByteArray()
                        val packet = DatagramPacket(data, data.size, InetAddress.getByName("127.0.0.1"), port)
                        socket.send(packet)
                    }
                }
            }
        } catch (_: Exception) {}
        stopStreaming()
        super.onTaskRemoved(rootIntent)
    }

    override fun onDestroy() {
        val wasMicrophone = isMicrophoneActive
        val wasPlayback = isPlaybackActive
        isMicrophoneActive = false
        isPlaybackActive = false
        syncRunningFlag()
        if (wasMicrophone || wasPlayback) {
            sendUdpCommandSync("DISCONNECT")
        }
        wakeLock?.let { if (it.isHeld) it.release() }
        wakeLock = null
        highPerfWifiLock?.let { if (it.isHeld) it.release() }
        highPerfWifiLock = null
        lowLatencyWifiLock?.let { if (it.isHeld) it.release() }
        lowLatencyWifiLock = null
        releaseMediaSession()
        scope.cancel()
        super.onDestroy()
    }
}
