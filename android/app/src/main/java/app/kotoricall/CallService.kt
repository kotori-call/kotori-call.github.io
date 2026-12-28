package app.kotoricall

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.content.res.Configuration
import android.graphics.PixelFormat
import android.graphics.Point
import android.util.DisplayMetrics
import android.view.Display
import android.view.WindowManager
import android.hardware.display.DisplayManager
import android.hardware.display.VirtualDisplay
import android.media.ImageReader
import android.media.projection.MediaProjection
import android.media.projection.MediaProjectionManager
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.os.IBinder
import android.os.SystemClock
import kotlin.math.max
import kotlin.math.min

/**
 * 通話中の前面サービス。
 *
 * - 音声のみの通話でも microphone 種別で前面サービス化する
 *   （画面を閉じてもマイクが止まらず、プロセスも落とされにくい）。
 * - 画面共有中は mediaProjection 種別を追加し、VirtualDisplay +
 *   ImageReader で画面フレームを取得して Rust コアへ渡す。
 * - 共有を止めても通話中なら microphone のみへ戻してサービスは残す。
 * - 通知タップで MainActivity へ戻れる。
 *
 * Android 9 (API 28) で動く形にする:
 * - startForeground(id, notification, type) は API 29+ のみ。それ未満は
 *   型なしの startForeground(id, notification) を使う。
 * - ServiceInfo.FOREGROUND_SERVICE_TYPE_* はコンパイル時定数なので
 *   API 28 の端末でも参照自体は安全（実行は API 29+ の分岐内だけ）。
 * - 通知チャンネルは API 26+、PendingIntent.FLAG_IMMUTABLE は API 23+。
 */
class CallService : Service() {
    private var projection: MediaProjection? = null
    private var virtualDisplay: VirtualDisplay? = null
    private var imageReader: ImageReader? = null
    private var captureThread: HandlerThread? = null
    private var captureHandler: Handler? = null

    // フレーム詰め直し用バッファ（キャプチャスレッドでのみ触る）。
    // 保持フレーム再送用に2枚を交互に使う（書き込み中のバッファと
    // 保持中のバッファを分けて、再送で古い画面に戻さない）。
    private var frameBuffer: ByteArray? = null
    private var lastFrameBuffer: ByteArray? = null
    private var lastFrameWidth = 0
    private var lastFrameHeight = 0
    // 実フレームを最後に送った時刻（60fps間引き用）と、keepalive含め
    // 何かしら最後に送った時刻（再送間隔用）は分ける。混ぜると
    // keepalive直後に変わって静止した画面の最終フレームを間引きで
    // 捨てて、古い画面を送り続けてしまう。
    private var lastRealFrameAtMs = 0L
    private var lastSentAtMs = 0L
    // 間引きで今は送れない最新フレーム。捨てずに保持して後で送る。
    private var pendingFrameBuffer: ByteArray? = null
    private var pendingFrameWidth = 0
    private var pendingFrameHeight = 0
    // 共有の世代。停止で進め、停止前に取得し始めたフレームを
    // 停止後に送らない（停止直後の画面が相手へ届く競合防止）。
    @Volatile private var shareGeneration = 0

    /**
     * 静止画面の保持フレーム再送。MediaProjection は画面が変わらないと
     * フレームを出さないため、共有中は1〜2秒間隔で最後のフレームを
     * 送り直す（受信側の NO INPUT SIGNAL 誤判定と後入り者対策。
     * Rust 側でも同じ再送をする二重の保険）。
     */
    private val keepaliveRunnable = object : Runnable {
        override fun run() {
            val handler = captureHandler ?: return
            if (!isSharing) return
            val generation = shareGeneration
            val frame = lastFrameBuffer
            if (frame != null && lastFrameWidth > 0 && lastFrameHeight > 0 &&
                SystemClock.uptimeMillis() - lastSentAtMs >= KEEPALIVE_INTERVAL_MS
            ) {
                if (generation != shareGeneration || !isSharing) return
                NativeBridge.sendScreenFrame(frame, lastFrameWidth, lastFrameHeight)
                // 実フレームの間引き時刻は更新しない（直後の実フレームを捨てない）
                lastSentAtMs = SystemClock.uptimeMillis()
            }
            handler.postDelayed(this, KEEPALIVE_CHECK_MS)
        }
    }

    /** 間引きで保持した最新フレームを、間隔が空いたら送る。 */
    // 投稿時点の世代を控え、停止後に実行されても保持フレームを復活させない
    private var pendingFlushGeneration = -1
    private val pendingFlushRunnable = object : Runnable {
        override fun run() {
            if (!isSharing || pendingFlushGeneration != shareGeneration) return
            val frame = pendingFrameBuffer ?: return
            val width = pendingFrameWidth
            val height = pendingFrameHeight
            pendingFrameBuffer = null
            pendingFrameWidth = 0
            pendingFrameHeight = 0
            if (width <= 0 || height <= 0) return
            NativeBridge.sendScreenFrame(frame, width, height)
            val now = SystemClock.uptimeMillis()
            lastRealFrameAtMs = now
            lastSentAtMs = now
            // 保持フレームとして残し、次フレームはもう1枚へ書く
            val previous = lastFrameBuffer
            lastFrameBuffer = frame
            lastFrameWidth = width
            lastFrameHeight = height
            if (frameBuffer == null && previous != null && previous.size == frame.size) {
                frameBuffer = previous
            }
        }
    }

    // 現在のキャプチャ寸法。回転で変わるので固定値として握らない。
    @Volatile private var captureWidth = 0
    @Volatile private var captureHeight = 0
    private var displayManager: DisplayManager? = null

    /**
     * 共有中の回転・画面サイズ変更に追従する。
     * VirtualDisplay を作り直すのではなく resize + 新しい
     * ImageReader の Surface への差し替えで済ませる
     * （同意の取り直しが要らず、共有が途切れにくい）。
     * 処理はキャプチャスレッドへ寄せてフレーム処理と直列化する。
     */
    private val displayListener = object : DisplayManager.DisplayListener {
        override fun onDisplayAdded(displayId: Int) {}
        override fun onDisplayRemoved(displayId: Int) {}
        override fun onDisplayChanged(displayId: Int) {
            if (displayId != Display.DEFAULT_DISPLAY) return
            captureHandler?.post { resizeCaptureIfNeeded() }
        }
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        when (intent?.action) {
            ACTION_START_CALL -> {
                // 音声のみ通話: microphone 種別だけで前面サービス化する。
                // 万一共有中なら mediaProjection 種別を落とさない。
                if (startForegroundWithTypes(sharing = isSharing)) {
                    clearError()
                } else {
                    isInCall = false
                    setError(
                        "⚠ 通話中の前面サービスを開始できませんでした。" +
                            "画面を閉じると音声が切れる場合があります"
                    )
                    stopSelf()
                }
            }
            ACTION_START_SHARE -> {
                // 同意画面の間に切断・退出していたら共有を始めない
                // （MainActivity 側の確認後に状態が変わる競合対策）。
                if (!NativeBridge.isJoined()) {
                    failShare("⚠ 部屋に入っていないため画面共有を始めませんでした")
                    return START_NOT_STICKY
                }
                isShareStarting = true
                // Android 14+ では getMediaProjection より前に前面サービス化が必要。
                // 共有中は microphone に mediaProjection を追加する。
                if (!startForegroundWithTypes(sharing = true)) {
                    failShare(
                        "⚠ 画面共有を開始できませんでした" +
                            "（前面サービスを開始できません）。もう一度試してね"
                    )
                    return START_NOT_STICKY
                }
                val resultCode = intent.getIntExtra(EXTRA_RESULT_CODE, 0)
                @Suppress("DEPRECATION")
                val data: Intent? = intent.getParcelableExtra(EXTRA_DATA)
                if (resultCode == 0 || data == null) {
                    // 同意結果なしでは共有できない（再起動時など）
                    failShare("⚠ 画面共有を開始できませんでした（同意結果がありません）。もう一度試してね")
                    return START_NOT_STICKY
                }
                if (!startSharing(resultCode, data)) {
                    failShare("⚠ 画面共有を開始できませんでした。もう一度「画面を共有」を押してね")
                    return START_NOT_STICKY
                }
                isShareStarting = false
                // 共有できている＝通話中。共有停止後も microphone の
                // 前面サービスを残せるよう通話中として扱う。
                isInCall = true
            }
            ACTION_STOP_SHARE -> {
                stopSharing()
                isShareStarting = false
                downgradeOrStop()
            }
            ACTION_STOP_CALL -> {
                stopSharing()
                isShareStarting = false
                isInCall = false
                clearError()
                stopForeground(STOP_FOREGROUND_REMOVE)
                stopSelf()
            }
            else -> {
                // 再起動などで意図不明の起動が来ても、通話状態が無いので残さない。
                if (!isInCall && !isSharing) {
                    stopSelf()
                }
            }
        }
        // 通話状態はプロセス内だけのものなので、再起動で勝手に復活させない。
        return START_NOT_STICKY
    }

    override fun onDestroy() {
        stopSharing()
        isSharing = false
        isShareStarting = false
        isInCall = false
        super.onDestroy()
    }

    override fun onConfigurationChanged(newConfig: Configuration) {
        super.onConfigurationChanged(newConfig)
        // 回転の取りこぼし防止（DisplayListener と二重でも寸法が
        // 同じなら何もしないので安全）。
        if (isSharing) {
            captureHandler?.post { resizeCaptureIfNeeded() }
        }
    }

    /**
     * 前面サービス化する。失敗（Android 12+ のバックグラウンド開始制限や
     * Android 14+ の種別権限不足など）は例外になるので捕捉して false を返す。
     * 呼び出し側が UI へ表示する。
     */
    private fun startForegroundWithTypes(sharing: Boolean): Boolean {
        return try {
            val notification = buildNotification(sharing)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                var types = ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE
                if (sharing) {
                    types = types or ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION
                }
                startForeground(NOTIFICATION_ID, notification, types)
            } else {
                // Android 9 (API 28) には種別付き startForeground が無い。
                startForeground(NOTIFICATION_ID, notification)
            }
            true
        } catch (e: Exception) {
            // ForegroundServiceStartNotAllowedException (API 31+) や
            // SecurityException 等。握りつぶさず呼び出し側で表示する。
            false
        }
    }

    /** 共有開始に失敗した時: 通話中なら microphone のみへ戻し、そうでなければ止める。 */
    private fun failShare(message: String) {
        stopSharing()
        isShareStarting = false
        setError(message)
        // 直前に置いた共有失敗メッセージは消さない。
        downgradeOrStop(clearStaleError = false)
    }

    /** 共有を止めた後、通話中なら microphone のみの前面サービスを維持する。 */
    private fun downgradeOrStop(clearStaleError: Boolean = true) {
        if (isInCall) {
            if (startForegroundWithTypes(sharing = false)) {
                // 共有停止・通話継続が成立したら、UIが破棄中に溜まった
                // 古い失敗メッセージを後から表示しない。
                if (clearStaleError) clearError()
            } else {
                isInCall = false
                setError(
                    "⚠ 通話中の前面サービスを維持できませんでした。" +
                        "画面を閉じると音声が切れる場合があります"
                )
                stopForeground(STOP_FOREGROUND_REMOVE)
                stopSelf()
            }
        } else {
            stopForeground(STOP_FOREGROUND_REMOVE)
            stopSelf()
        }
    }

    private fun startSharing(resultCode: Int, data: Intent): Boolean {
        stopSharing() // 前回の共有が残っていたら片付ける

        val manager = getSystemService(MediaProjectionManager::class.java)
        // 同意トークンの再利用などでは例外になる（Android 14+）ので握りつぶして失敗を返す
        val mediaProjection = try {
            manager.getMediaProjection(resultCode, data)
        } catch (e: Exception) {
            null
        } ?: return false
        projection = mediaProjection

        val thread = HandlerThread("kotori-screen-capture")
        thread.start()
        captureThread = thread
        val handler = Handler(thread.looper)
        captureHandler = handler

        // Android 14+ では createVirtualDisplay 前のコールバック登録が必須。
        mediaProjection.registerCallback(object : MediaProjection.Callback() {
            override fun onStop() {
                // ユーザーがシステムUIから共有を止めた場合など。
                // 自分で止めた古い projection の通知で新しい共有を殺さないよう同一性を見る。
                handler.post {
                    if (projection === mediaProjection) {
                        stopSharing()
                        isShareStarting = false
                        // 通話自体は続いているので microphone のみへ戻す。
                        downgradeOrStop()
                    }
                }
            }
        }, handler)

        // 長辺1280pxまで縮小して取得する（720pプロファイル相当・偶数寸法）。
        val size = captureSizeForDisplay() ?: run {
            stopSharing()
            return false
        }
        val (width, height, densityDpi) = size

        val reader = ImageReader.newInstance(width, height, PixelFormat.RGBA_8888, 2)
        imageReader = reader
        reader.setOnImageAvailableListener({ onFrameAvailable(it) }, handler)

        virtualDisplay = try {
            mediaProjection.createVirtualDisplay(
                "kotori-call",
                width,
                height,
                densityDpi,
                DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR,
                reader.surface,
                null,
                handler
            )
        } catch (e: Exception) {
            null
        }
        if (virtualDisplay == null) {
            stopSharing()
            return false
        }
        captureWidth = width
        captureHeight = height
        frameBuffer = ByteArray(width * height * 4)
        lastRealFrameAtMs = 0L
        lastSentAtMs = 0L
        pendingFrameBuffer = null
        pendingFrameWidth = 0
        pendingFrameHeight = 0
        // 前回の保持フレームを新しい共有へ持ち越さない
        lastFrameBuffer = null
        lastFrameWidth = 0
        lastFrameHeight = 0
        isSharing = true
        // 共有中の回転に追従する（解除は stopSharing）。
        val dm = getSystemService(DisplayManager::class.java)
        displayManager = dm
        try {
            dm.registerDisplayListener(displayListener, handler)
        } catch (e: Exception) {
            // 登録できなくても共有自体は続ける（回転時は寸法が古いまま）
        }
        NativeBridge.setSharing(true)
        clearError()
        // 静止画面でも保持フレームを定期再送する。
        handler.removeCallbacks(keepaliveRunnable)
        handler.postDelayed(keepaliveRunnable, KEEPALIVE_CHECK_MS)
        return true
    }

    /**
     * 現在の実画面サイズからキャプチャ寸法を決める。
     * resources.displayMetrics は Service では回転に追従しないことが
     * あるため、WindowManager の実サイズ（getRealSize）を見る。
     * 戻り値は (width, height, densityDpi)。取得できなければ null。
     */
    private fun captureSizeForDisplay(): Triple<Int, Int, Int>? {
        return try {
            val windowManager = getSystemService(WindowManager::class.java)
            @Suppress("DEPRECATION")
            val display = windowManager.defaultDisplay
            val realSize = Point()
            @Suppress("DEPRECATION")
            display.getRealSize(realSize)
            val metrics = DisplayMetrics()
            @Suppress("DEPRECATION")
            display.getRealMetrics(metrics)
            val displayWidth = if (realSize.x > 0) realSize.x else metrics.widthPixels
            val displayHeight = if (realSize.y > 0) realSize.y else metrics.heightPixels
            if (displayWidth <= 0 || displayHeight <= 0) return null
            val scale = min(
                1f,
                MAX_CAPTURE_LONG_SIDE.toFloat() / max(displayWidth, displayHeight)
            )
            val width = max(2, (displayWidth * scale).toInt() and 1.inv())
            val height = max(2, (displayHeight * scale).toInt() and 1.inv())
            Triple(width, height, metrics.densityDpi)
        } catch (e: Exception) {
            null
        }
    }

    /**
     * 回転などで画面寸法が変わっていたら、VirtualDisplay と
     * ImageReader を新しい寸法へ合わせる（キャプチャスレッドで実行）。
     * 同意トークンはそのまま使えるので共有は途切れない。
     * 失敗したら古い寸法のまま共有を続ける（止めるよりまし）。
     */
    private fun resizeCaptureIfNeeded() {
        val display = virtualDisplay ?: return
        val handler = captureHandler ?: return
        if (!isSharing) return
        val size = captureSizeForDisplay() ?: return
        val (width, height, densityDpi) = size
        if (width == captureWidth && height == captureHeight) return

        val newReader = try {
            ImageReader.newInstance(width, height, PixelFormat.RGBA_8888, 2)
        } catch (e: Exception) {
            return
        }
        newReader.setOnImageAvailableListener({ onFrameAvailable(it) }, handler)
        try {
            // 先に VirtualDisplay の寸法を変えてから Surface を差し替える。
            display.resize(width, height, densityDpi)
            display.surface = newReader.surface
        } catch (e: Exception) {
            // 差し替えに失敗したら新しい Reader を捨てて旧寸法で続ける。
            // Surface が中途半端な場合はフレームが来なくなるだけなので、
            // 次の回転/再共有で回復できるよう状態は旧寸法のままにする。
            try {
                newReader.close()
            } catch (e2: Exception) {
                // 閉じるものが無いだけ
            }
            return
        }
        val oldReader = imageReader
        imageReader = newReader
        captureWidth = width
        captureHeight = height
        frameBuffer = ByteArray(width * height * 4)
        // 寸法が変わったら古い寸法の保持フレームは再送しない。
        lastFrameBuffer = null
        lastFrameWidth = 0
        lastFrameHeight = 0
        handler.removeCallbacks(pendingFlushRunnable)
        pendingFrameBuffer = null
        pendingFrameWidth = 0
        pendingFrameHeight = 0
        // 旧 Reader は Surface 差し替え後に閉じる（先に閉じると
        // VirtualDisplay の描画先が無くなる瞬間ができる）。
        try {
            oldReader?.close()
        } catch (e: Exception) {
            // 既に閉じている場合
        }
    }

    /**
     * ImageReader のコールバック（キャプチャスレッド）。最大60fpsに間引く。
     * 寸法は開始時の固定値ではなく Image 自体から取る（回転で
     * Reader を差し替えた直後の旧寸法フレームでも壊れないため）。
     */
    private fun onFrameAvailable(reader: ImageReader) {
        val generation = shareGeneration
        if (!isSharing) return
        val image = try {
            reader.acquireLatestImage()
        } catch (e: IllegalStateException) {
            null
        } ?: return
        try {
            val width = image.width
            val height = image.height
            if (width <= 0 || height <= 0) return
            val now = SystemClock.uptimeMillis()

            val plane = image.planes.firstOrNull() ?: return
            val buffer = plane.buffer
            // 回転直後はバッファ寸法が合わないことがあるので合わせ直す。
            var out = frameBuffer
            if (out == null || out.size != width * height * 4) {
                out = ByteArray(width * height * 4)
                frameBuffer = out
            }
            // ストライド計算がバッファ容量を超える異常フレームは捨てる。
            if (plane.rowStride.toLong() * (height - 1) + width * 4L >
                buffer.capacity()
            ) {
                return
            }
            val rowBytes = width * 4
            if (plane.pixelStride == 4 && plane.rowStride == rowBytes) {
                buffer.rewind()
                buffer.get(out, 0, min(out.size, buffer.remaining()))
            } else if (plane.pixelStride == 4) {
                // 行ストライドに詰め物がある場合は行ごとに詰め直す
                for (row in 0 until height) {
                    buffer.position(row * plane.rowStride)
                    buffer.get(out, row * rowBytes, rowBytes)
                }
            } else {
                // pixelStride が4でない珍しいケースは1ピクセルずつ詰め直す
                var dst = 0
                for (row in 0 until height) {
                    var src = row * plane.rowStride
                    for (col in 0 until width) {
                        buffer.position(src)
                        buffer.get(out, dst, 4)
                        src += plane.pixelStride
                        dst += 4
                    }
                }
            }
            if (!isSharing || generation != shareGeneration) return
            if (now - lastRealFrameAtMs < MIN_FRAME_INTERVAL_MS) {
                // 間引きで今は送らないが、最新フレームとして保持して
                // 後で送る（変わって静止した画面の最終フレームを
                // 取りこぼして古い画面を送り続けないため）。
                val oldPending = pendingFrameBuffer
                pendingFrameBuffer = out
                pendingFrameWidth = width
                pendingFrameHeight = height
                frameBuffer = if (oldPending != null && oldPending.size == out.size) {
                    oldPending
                } else {
                    null
                }
                val handler = captureHandler
                if (handler != null) {
                    handler.removeCallbacks(pendingFlushRunnable)
                    // Rust側の60fps間引きにも引っかからないよう少し余分に空ける
                    val delayMs = MIN_FRAME_INTERVAL_MS - (now - lastRealFrameAtMs) + 4L
                    pendingFlushGeneration = generation
                    handler.postDelayed(pendingFlushRunnable, delayMs)
                }
                return
            }
            // 実フレームを送るので、保持中の古いフレームは不要
            captureHandler?.removeCallbacks(pendingFlushRunnable)
            val oldPending = pendingFrameBuffer
            pendingFrameBuffer = null
            pendingFrameWidth = 0
            pendingFrameHeight = 0
            if (!isSharing || generation != shareGeneration) return
            NativeBridge.sendScreenFrame(out, width, height)
            lastRealFrameAtMs = now
            lastSentAtMs = now
            // 保持フレームとして残し、次フレームはもう1枚へ書く。
            val previous = lastFrameBuffer
            lastFrameBuffer = out
            lastFrameWidth = width
            lastFrameHeight = height
            frameBuffer = when {
                previous != null && previous.size == out.size -> previous
                oldPending != null && oldPending.size == out.size -> oldPending
                else -> null
            }
        } finally {
            image.close()
        }
    }

    private fun stopSharing() {
        val wasSharing = isSharing
        isSharing = false
        shareGeneration++
        // 後片付けより先にRust側へ停止を伝える（処理中のフレームが
        // 停止後に送られる窓を閉じる）。
        if (wasSharing) {
            NativeBridge.setSharing(false)
        }
        captureHandler?.removeCallbacks(keepaliveRunnable)
        captureHandler?.removeCallbacks(pendingFlushRunnable)
        lastFrameBuffer = null
        lastFrameWidth = 0
        lastFrameHeight = 0
        pendingFrameBuffer = null
        pendingFrameWidth = 0
        pendingFrameHeight = 0
        lastRealFrameAtMs = 0L
        lastSentAtMs = 0L
        try {
            displayManager?.unregisterDisplayListener(displayListener)
        } catch (e: Exception) {
            // 登録されていないだけ
        }
        displayManager = null
        captureWidth = 0
        captureHeight = 0
        virtualDisplay?.release()
        virtualDisplay = null
        imageReader?.close()
        imageReader = null
        val oldProjection = projection
        projection = null
        oldProjection?.stop()
        frameBuffer = null
        captureThread?.quitSafely()
        captureThread = null
        captureHandler = null
    }

    private fun buildNotification(sharing: Boolean): Notification {
        val manager = getSystemService(NotificationManager::class.java)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            manager.createNotificationChannel(
                NotificationChannel(CHANNEL_ID, "通話中", NotificationManager.IMPORTANCE_LOW)
            )
        }
        // 通知タップで通話画面へ戻る。既存の MainActivity を前面へ持ってくる。
        val openIntent = Intent(this, MainActivity::class.java).apply {
            flags = Intent.FLAG_ACTIVITY_NEW_TASK or
                Intent.FLAG_ACTIVITY_CLEAR_TOP or
                Intent.FLAG_ACTIVITY_SINGLE_TOP
        }
        val contentIntent = PendingIntent.getActivity(
            this,
            0,
            openIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
        )
        val builder = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            Notification.Builder(this, CHANNEL_ID)
        } else {
            @Suppress("DEPRECATION")
            Notification.Builder(this)
        }
        return builder
            .setContentTitle("Kotori Call")
            .setContentText(if (sharing) "画面を共有中" else "通話中")
            .setSmallIcon(android.R.drawable.sym_call_outgoing)
            .setContentIntent(contentIntent)
            .setOngoing(true)
            .setCategory(Notification.CATEGORY_CALL)
            .build()
    }

    companion object {
        private const val CHANNEL_ID = "call"
        private const val NOTIFICATION_ID = 1
        private const val MAX_CAPTURE_LONG_SIDE = 1280
        private const val MIN_FRAME_INTERVAL_MS = 16L // 60fps上限
        private const val KEEPALIVE_INTERVAL_MS = 1_200L // 静止画面の再送間隔
        private const val KEEPALIVE_CHECK_MS = 500L

        const val ACTION_START_CALL = "app.kotoricall.START_CALL"
        const val ACTION_START_SHARE = "app.kotoricall.START_SHARE"
        const val ACTION_STOP_SHARE = "app.kotoricall.STOP_SHARE"
        const val ACTION_STOP_CALL = "app.kotoricall.STOP_CALL"
        const val EXTRA_RESULT_CODE = "resultCode"
        const val EXTRA_DATA = "data"

        /** MainActivity がボタン表示を同期するための共有状態。 */
        @Volatile
        var isSharing: Boolean = false
            private set

        /** 共有開始処理中（連打防止用）。成功・失敗・停止で必ず下りる。 */
        @Volatile
        var isShareStarting: Boolean = false
            private set

        /** 音声通話の前面サービスが動いている（開始要求済み含む）か。 */
        @Volatile
        var isInCall: Boolean = false
            private set

        /** サービス側で起きた失敗の UI 表示待ちメッセージ。 */
        @Volatile
        private var pendingError: String? = null

        @Synchronized
        fun setError(message: String) {
            pendingError = message
        }

        /** 成功したら古い失敗メッセージを消す。 */
        @Synchronized
        fun clearError() {
            pendingError = null
        }

        /** 失敗メッセージを1回だけ取り出す（MainActivity が定期更新で拾う）。 */
        @Synchronized
        fun consumeError(): String? {
            val message = pendingError
            pendingError = null
            return message
        }

        /** 開始要求が長時間返らない場合の固まり解除（MainActivity の見張り用）。 */
        fun resetShareStarting() {
            isShareStarting = false
        }

        /**
         * 入室時に音声通話の前面サービスを開始する。
         * 既に開始済みなら何もしない。開始要求自体が例外になったら
         * false を返し、理由は consumeError() で取れる。
         */
        fun startCall(context: Context): Boolean {
            if (isInCall) return true
            isInCall = true
            val intent = Intent(context, CallService::class.java).apply {
                action = ACTION_START_CALL
            }
            return try {
                startForegroundServiceCompat(context, intent)
                true
            } catch (e: Exception) {
                isInCall = false
                setError(
                    "⚠ 通話中の前面サービスを開始できませんでした。" +
                        "画面を閉じると音声が切れる場合があります"
                )
                false
            }
        }

        /** 退出時に前面サービスを止める（共有中でも一緒に止まる）。 */
        fun stopCall(context: Context) {
            // 通話終了後は溜まった失敗メッセージを表示しない。
            clearError()
            if (!isInCall && !isSharing && !isShareStarting) {
                // 動いていないはずだが、念のため残骸だけ片付ける。
                try {
                    context.stopService(Intent(context, CallService::class.java))
                } catch (e: Exception) {
                    // 止めるものが無いだけ
                }
                return
            }
            val intent = Intent(context, CallService::class.java).apply {
                action = ACTION_STOP_CALL
            }
            try {
                context.startService(intent)
            } catch (e: Exception) {
                // バックグラウンド開始制限等。その場合は直接止める。
                try {
                    context.stopService(Intent(context, CallService::class.java))
                } catch (e2: Exception) {
                    // 止めるものが無いだけ
                }
                // 停止に失敗してもフラグは落とす。残すと次回入室で
                // 「開始済み」と誤判定して前面サービスが始まらない。
                isInCall = false
                isSharing = false
                isShareStarting = false
            }
        }

        /**
         * 画面共有を開始する。連打防止のため開始中フラグを即座に立てる。
         * 開始要求自体が例外になったら false を返し、理由は consumeError() で取れる。
         */
        fun startShare(context: Context, resultCode: Int, data: Intent): Boolean {
            if (isSharing || isShareStarting) return true
            isShareStarting = true
            val intent = Intent(context, CallService::class.java).apply {
                action = ACTION_START_SHARE
                putExtra(EXTRA_RESULT_CODE, resultCode)
                putExtra(EXTRA_DATA, data)
            }
            return try {
                startForegroundServiceCompat(context, intent)
                true
            } catch (e: Exception) {
                isShareStarting = false
                setError("⚠ 画面共有を開始できませんでした。もう一度「画面を共有」を押してね")
                false
            }
        }

        /** 画面共有だけ止める（通話中なら microphone のみの前面サービスが残る）。 */
        fun stopShare(context: Context): Boolean {
            if (!isSharing && !isShareStarting) return true
            val intent = Intent(context, CallService::class.java).apply {
                action = ACTION_STOP_SHARE
            }
            return try {
                context.startService(intent)
                true
            } catch (e: Exception) {
                setError("⚠ 画面共有を止められませんでした。もう一度押してね")
                false
            }
        }

        private fun startForegroundServiceCompat(context: Context, intent: Intent) {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                context.startForegroundService(intent)
            } else {
                context.startService(intent)
            }
        }
    }
}
