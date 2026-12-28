package app.kotoricall

import android.Manifest
import android.app.Activity
import android.content.ActivityNotFoundException
import android.content.BroadcastReceiver
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.content.res.ColorStateList
import android.graphics.Bitmap
import android.graphics.Color
import android.media.AudioAttributes
import android.media.AudioDeviceCallback
import android.media.AudioDeviceInfo
import android.media.AudioFormat
import android.media.AudioManager
import android.media.AudioRecord
import android.media.AudioTrack
import android.media.MediaRecorder
import android.media.projection.MediaProjectionManager
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.provider.Settings
import android.text.InputType
import android.util.TypedValue
import android.view.GestureDetector
import android.view.MotionEvent
import android.view.ScaleGestureDetector
import android.view.View
import android.view.ViewGroup
import android.view.Gravity
import android.view.inputmethod.EditorInfo
import android.view.WindowInsets
import android.view.WindowInsetsController
import android.widget.Button
import android.widget.FrameLayout
import android.widget.EditText
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.SeekBar
import android.widget.TextView
import android.widget.Toast
import java.net.Inet4Address
import java.net.NetworkInterface
import java.nio.ByteBuffer
import java.lang.ref.WeakReference
import java.util.concurrent.atomic.AtomicInteger
import kotlin.math.max
import kotlin.math.min

/**
 * 最小限のKotlinシェル。Composeは使わず素のViewで軽く保つ。
 * 役割は「権限リクエスト」「マイク/スピーカー」「MediaProjection同意」と
 * 相手画面・ステータスの表示だけ。通話そのものは Rust コア (NativeBridge) が担当。
 *
 * Android 9 (API 28) で使えるAPIのみ使用（AudioRecord/AudioTrack の Builder は API 23+）。
 */
class MainActivity : Activity() {
    private lateinit var status: TextView
    private lateinit var serverInput: EditText
    private lateinit var roomInput: EditText
    private lateinit var nameInput: EditText
    private lateinit var createButton: Button
    private lateinit var roomCodeLabel: TextView
    private lateinit var copyButton: Button
    private lateinit var pasteInviteButton: Button
    private lateinit var joinButton: Button
    private lateinit var leaveButton: Button
    private lateinit var muteButton: Button
    private lateinit var speakerButton: Button
    private lateinit var shareButton: Button
    private lateinit var remoteView: ImageView
    private lateinit var noSignalView: TextView
    /** 入室・退出の通知（直近1件）。トーストと合わせて出す。 */
    private lateinit var noticeLabel: TextView
    /** チャットログ（最新50件）。実体は Rust 側にあり、再生成後も復元される。 */
    private lateinit var chatLogView: TextView
    private lateinit var chatScrollView: ScrollView
    private lateinit var chatInput: EditText
    private lateinit var chatSendButton: Button
    private val reactionButtons = mutableListOf<Button>()
    /** 前回表示したチャットログの世代。-1 は未表示（初回tickで読み込む）。 */
    private var lastChatRevision: Long = -1L
    // 自分が送った直後のチャット更新では最下部へスクロールする。
    // ログ文字列（「（自分）:」）での判定は長い表示名や相手の文面で誤る。
    private var chatScrollToBottomOnNextUpdate = false
    private lateinit var volumeLabel: TextView
    private lateinit var volumeSeekBar: SeekBar
    private lateinit var fullscreenButton: Button
    /** 相手画面の枠。全画面時は decorView へ付け替えるので保持する。 */
    private lateinit var remoteFrame: FrameLayout
    private lateinit var rootLayout: LinearLayout
    /** 全画面表示中か。付け替え先のオーバーレイと閉じるボタン。 */
    private var isFullscreen = false
    private var fullscreenOverlay: FrameLayout? = null
    /** 通常表示での remoteFrame の位置（全画面から戻す場所）。 */
    private var remoteFrameIndex = -1
    /**
     * 前回確認した相手の表示名一覧（同名が複数いても数で比べる）。
     * null は「基準未取得」で、入室直後の既存参加者を入室通知にしない。
     */
    private var knownPeers: List<String>?
        get() = stateKnownPeers
        set(v) { stateKnownPeers = v }
    /** 全体音量 0.0〜1.0。再生スレッドが AudioTrack へ反映する。
     *  companion に置き、再生成前後の再生スレッドとスライダーで共有する。 */
    private var playbackVolume: Float
        get() = statePlaybackVolume
        set(v) { statePlaybackVolume = v }
    /** 相手画面のズーム状態。View変換（scale/translation）だけで表現し、
     *  ビットマップ更新（setImageBitmap/invalidate）には一切触れない。 */
    private var remoteScale: Float
        get() = stateRemoteScale
        set(v) { stateRemoteScale = v }
    private var remoteTransX: Float
        get() = stateRemoteTransX
        set(v) { stateRemoteTransX = v }
    private var remoteTransY: Float
        get() = stateRemoteTransY
        set(v) { stateRemoteTransY = v }
    /** ドラッグ移動を追う指。ピンチ中・指の入れ替わりで跳ねないよう管理する。 */
    private var remoteDragPointerId = MotionEvent.INVALID_POINTER_ID
    private var remoteDragLastX = 0f
    private var remoteDragLastY = 0f
    /** 画面スロット世代の前回値。変わったら古い相手画面を消す。 */
    private var lastVideoEpoch: Long
        get() = stateLastVideoEpoch
        set(v) { stateLastVideoEpoch = v }
    /** 接続中のキャンセル要求。入室スレッド完了時に退出へ回す。 */
    private var joinCancelRequested: Boolean
        get() = stateJoinCancelRequested
        set(v) { stateJoinCancelRequested = v }
    /** 部屋作成失敗時に戻す前の招待情報（失敗で前の招待を消さない）。
     *  入室完了が再生成前のインスタンスへ届いても失わないよう companion。 */
    private var pendingRestoreServer: String?
        get() = statePendingRestoreServer
        set(v) { statePendingRestoreServer = v }
    private var pendingRestoreCode: String?
        get() = statePendingRestoreCode
        set(v) { statePendingRestoreCode = v }
    private var pendingRestoreLabel: String?
        get() = statePendingRestoreLabel
        set(v) { statePendingRestoreLabel = v }
    private lateinit var tailscaleLabel: TextView
    private lateinit var tailscaleButton: Button
    /** 権限エラー等のローカル案内。statusは定期更新で上書きされるので分ける。 */
    private lateinit var localMessage: TextView

    private var nativeOk = false
    private var nativeError: String? = null
    // 通話状態は companion（プロセス単位）に置く。Activity再生成で
    // 失うと、通話・マイク・共有が生きているのにミュート／退出／
    // 共有停止が押せなくなるため（プライバシー直結）。
    private var joined: Boolean
        get() = stateJoined
        set(v) { stateJoined = v }
    private var joining: Boolean
        get() = stateJoining
        set(v) { stateJoining = v }
    /** 退出処理中。完了前に再入室すると古い退出が新しい通話を殺すため止める。 */
    private var leaving: Boolean
        get() = stateLeaving
        set(v) { stateLeaving = v }
    /** マイク権限待ちの「部屋を作る」か（許可後に生成コードで入室する）。
     *  権限ダイアログ中に再生成されても結果を新しいインスタンスで
     *  受けられるよう companion に置く。 */
    private var pendingCreate: Boolean
        get() = statePendingCreate
        set(v) { statePendingCreate = v }
    /** 通知権限は1回の起動で1度だけ聞く（拒否後に毎回聞き直さない）。 */
    private var notificationPermissionAsked: Boolean
        get() = stateNotificationPermissionAsked
        set(v) { stateNotificationPermissionAsked = v }
    private var muted: Boolean
        get() = stateMuted
        set(v) { stateMuted = v }
    /**
     * 音声出力先。true=スピーカー、false=イヤホン系（Bluetooth/有線）。
     * 通話開始時はイヤホンが繋がっていればそちら、無ければスピーカー。
     * 通話中の接続/切断にも追従する（audioDeviceCallback）。
     */
    private var speakerOn: Boolean
        get() = stateSpeakerOn
        set(v) { stateSpeakerOn = v }
    /** 音声スレッドが動いている間だけ経路切替を適用する。 */
    private var audioActive: Boolean
        get() = stateAudioActive
        set(v) { stateAudioActive = v }
    /** Bluetooth許可待ちで保留中の経路切替（許可後に適用する）。 */
    private var pendingBluetoothRoute: Boolean
        get() = statePendingBluetoothRoute
        set(v) { statePendingBluetoothRoute = v }
    /** SCOが一度接続できたか（接続前のDISCONNECTED通知で誤って戻さない）。 */
    private var scoWasConnected: Boolean
        get() = stateScoWasConnected
        set(v) { stateScoWasConnected = v }
    /** 表示用キャッシュ（定期UI更新でデバイス列挙を繰り返さない）。 */
    private var cachedHasBluetooth: Boolean
        get() = stateCachedHasBluetooth
        set(v) { stateCachedHasBluetooth = v }
    private var cachedHasWired: Boolean
        get() = stateCachedHasWired
        set(v) { stateCachedHasWired = v }
    /**
     * 音声スレッドの世代番号。開始のたびに新しい世代を発行し、停止で
     * 世代を進めて古いスレッドを無効化する。退出→すぐ再入室しても
     * 古いマイク/再生スレッドが新しい通話へ混ざらない（読み取りで
     * ブロック中の古いスレッドも、戻った時点で世代不一致で捨てる）。
     */
    private val audioGeneration: AtomicInteger get() = stateAudioGeneration
    private var micThread: Thread? = null
    private var playbackThread: Thread? = null
    /** 画面共有の同意画面を表示中（連打で同意画面を重ねない）。
     *  同意画面・開始・停止の途中で再生成されても見張りを失わないよう
     *  companion に置く（失うと「共有を開始中…」のまま固まる）。 */
    private var shareConsentPending: Boolean
        get() = stateShareConsentPending
        set(v) { stateShareConsentPending = v }
    /** 共有停止を要求済みで、サービス側の停止完了を待っている。 */
    private var shareStopPending: Boolean
        get() = stateShareStopPending
        set(v) { stateShareStopPending = v }
    /** 共有開始の見張り期限（uptimeMillis）。過ぎても始まらなければ失敗扱い。 */
    private var shareStartDeadlineMs: Long
        get() = stateShareStartDeadlineMs
        set(v) { stateShareStartDeadlineMs = v }
    private var remoteBitmap: Bitmap? = null

    private val uiHandler = Handler(Looper.getMainLooper())

    /**
     * 通話中のイヤホン接続/切断に追従する。繋がったらイヤホンへ、
     * 外れたらスピーカーへ自動で切り替える（手動切替はボタンで上書き可）。
     * コールバックはメインスレッドで受ける。
     */
    private val audioDeviceCallback = object : AudioDeviceCallback() {
        override fun onAudioDevicesAdded(addedDevices: Array<out AudioDeviceInfo>) {
            if (!audioActive) return
            if (addedDevices.any { isHeadsetType(it.type) }) {
                speakerOn = false
                applyAudioRoute()
                toast("イヤホンに切り替えました")
                updateButtons()
            }
        }

        override fun onAudioDevicesRemoved(removedDevices: Array<out AudioDeviceInfo>) {
            if (!audioActive) return
            if (removedDevices.any { isHeadsetType(it.type) } && !hasHeadsetDevice()) {
                speakerOn = true
                // イヤホンが外れたら Bluetooth 系の古い警告は役目終了。
                clearLocalMessage(MSG_BLUETOOTH)
                applyAudioRoute()
                toast("スピーカーに切り替えました")
                updateButtons()
            }
        }
    }

    /**
     * Bluetooth SCO（通話用リンク）の状態変化を受ける。
     * 接続に失敗/切断したらスピーカーへ戻して無音のままにしない。
     */
    private val scoReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context?, intent: Intent?) {
            if (!audioActive) return
            val state = intent?.getIntExtra(
                AudioManager.EXTRA_SCO_AUDIO_STATE,
                AudioManager.SCO_AUDIO_STATE_ERROR
            ) ?: return
            if (state == AudioManager.SCO_AUDIO_STATE_CONNECTED) {
                scoWasConnected = true
                clearLocalMessage(MSG_BLUETOOTH)
            }
            if ((state == AudioManager.SCO_AUDIO_STATE_ERROR ||
                    (state == AudioManager.SCO_AUDIO_STATE_DISCONNECTED &&
                        scoWasConnected)) &&
                !speakerOn && hasBluetoothScoDevice()
            ) {
                scoWasConnected = false
                // SCOが落ちたのにイヤホン表示のままだと聞こえない。
                // 一度スピーカーへ逃がし、ボタンで再試行できるようにする。
                speakerOn = true
                applyAudioRoute()
                showLocalMessage(
                    MSG_BLUETOOTH,
                    "⚠ Bluetoothイヤホンに接続できませんでした。スピーカーで再生します"
                )
                updateButtons()
            } else {
                updateButtons()
            }
        }
    }

    /** ステータスと相手画面を定期更新する（約20fps）。 */
    private val uiTick = object : Runnable {
        override fun run() {
            refreshUi()
            uiHandler.postDelayed(this, UI_TICK_MS)
        }
    }

    /**
     * バックグラウンド中の終端切断監視。onPause で uiTick が止まるため、
     * そのままでは満員競合の後着退出などで切断されてもマイク録音と
     * 前面サービス（通話中通知）が前面復帰まで残ってしまう。
     * 軽量に isJoined だけ見て、終端切断なら音声と前面サービスを止める。
     * UI表示の後片付けは前面復帰時の refreshUi が行う（joined は残す）。
     * 自動再接続中は Rust 側 joined が立ったままなので誤停止しない。
     */
    private val bgDisconnectWatch = object : Runnable {
        override fun run() {
            if (nativeOk && joined && !joining && !leaving &&
                !NativeBridge.isJoined()
            ) {
                stopAudioThreads()
                CallService.stopCall(this@MainActivity)
                return
            }
            // 接続中にホームへ戻った場合も監視を続ける（入室完了後に
            // 終端切断したら上の条件で止まる）。
            if (joined || joining) uiHandler.postDelayed(this, 2_000L)
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)

        nativeOk = try {
            NativeBridge.version() != null
        } catch (e: Throwable) {
            // .so 未同梱/読込失敗。原因が見えるようエラーも表示する
            nativeError = e.message ?: e.javaClass.simpleName
            false
        }

        // Kotori本体に寄せた配色: 生成りの背景、墨の文字、葉っぱの緑
        val ink = Color.rgb(46, 42, 38)
        val muted = Color.rgb(122, 114, 104)
        val leaf = Color.rgb(95, 122, 94)
        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(48, 48, 48, 48)
            setBackgroundColor(Color.rgb(250, 246, 238))
        }
        rootLayout = root
        root.addView(TextView(this).apply {
            text = "🐦 Kotori Call v1.0.0-beta.21"
            textSize = 26f
            setTextColor(leaf)
        })
        root.addView(TextView(this).apply {
            text = "軽くて、静かな、みんなの巣。Kotoriの通話用だよ"
            textSize = 14f
            setTextColor(muted)
        })
        root.addView(TextView(this).apply {
            text = "ここは、あなたの巣。友達と軽く話そう"
            textSize = 13f
            setTextColor(Color.rgb(166, 124, 82))
        })
        // 入力欄には固定IDを付ける。IDが無いと再生成時に入力内容が
        // フレームワークの状態保存から復元されず、招待コード等が消えてしまう。
        serverInput = EditText(this).apply {
            id = ID_SERVER_INPUT
            // 既定はログイン不要モード（公開ブローカー）。友達は招待文を貼るだけ。
            setText(PUBLIC_SIGNALING_URL)
            hint = "サーバーURL（既定はログイン不要モード）"
            inputType = InputType.TYPE_TEXT_VARIATION_URI
            setSingleLine(true)
        }
        roomInput = EditText(this).apply {
            id = ID_ROOM_INPUT
            hint = "ルームコード"
            setSingleLine(true)
        }
        nameInput = EditText(this).apply {
            id = ID_NAME_INPUT
            hint = "テスト"
            setSingleLine(true)
        }
        pasteInviteButton = Button(this).apply {
            text = "招待文を貼り付け（サーバーとコードを自動入力）"
            setOnClickListener { onPasteInviteClicked() }
        }
        root.addView(pasteInviteButton)
        root.addView(serverInput)
        root.addView(roomInput)
        // 表示名欄は薄い「テスト」がプレースホルダ。何の欄か分かるよう
        // ラベルを付け、空欄で入ると「テスト」になることも明示する。
        root.addView(TextView(this).apply {
            text = "表示名（空欄なら「テスト」）"
            textSize = 13f
            setTextColor(muted)
        })
        root.addView(nameInput)

        createButton = Button(this).apply {
            text = "🐦 部屋を作る"
            textSize = 18f
            backgroundTintList = ColorStateList.valueOf(leaf)
            setTextColor(Color.WHITE)
            setOnClickListener { onCreateClicked() }
        }
        roomCodeLabel = TextView(this).apply {
            text = ""
            textSize = 32f
            setTextColor(ink)
            // 20文字コードが幅から溢れないよう1行のまま自動縮小する
            // (API 26+、minSdk 28)。幅が確定していないと縮小が効かない
            // ので MATCH_PARENT にする。
            setSingleLine(true)
            ellipsize = null
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT
            )
            setAutoSizeTextTypeUniformWithConfiguration(
                12, 32, 1, TypedValue.COMPLEX_UNIT_SP
            )
        }
        copyButton = Button(this).apply {
            text = "招待文をコピー"
            setOnClickListener { onCopyClicked() }
        }
        joinButton = Button(this).apply {
            text = "部屋に入る"
            setOnClickListener { onJoinClicked() }
        }
        leaveButton = Button(this).apply {
            text = "退出"
            setOnClickListener { onLeaveClicked() }
        }
        muteButton = Button(this).apply {
            text = "ミュート"
            setOnClickListener { onMuteClicked() }
        }
        speakerButton = Button(this).apply {
            text = "🔊 出力: スピーカー"
            setOnClickListener { onSpeakerClicked() }
        }
        shareButton = Button(this).apply {
            text = "画面を共有"
            setOnClickListener { onShareClicked() }
        }
        root.addView(createButton)
        root.addView(roomCodeLabel)
        root.addView(copyButton)
        root.addView(joinButton)
        root.addView(leaveButton)
        root.addView(muteButton)
        root.addView(speakerButton)
        root.addView(shareButton)
        // 全体音量（相手の声ぜんぶ）。AudioTrack.setVolume の範囲 0〜100%。
        // 端末の音量ボタンとは別に、アプリ内だけで効く。次回起動でも保持する。
        if (!stateVolumeLoaded) {
            stateVolumeLoaded = true
            playbackVolume = getSharedPreferences(PREFS_NAME, MODE_PRIVATE)
                .getFloat(PREF_VOLUME, 1f).coerceIn(0f, 1f)
        }
        volumeLabel = TextView(this).apply {
            text = volumeLabelText()
            textSize = 14f
            setTextColor(ink)
        }
        volumeSeekBar = SeekBar(this).apply {
            id = ID_VOLUME_SEEK_BAR
            max = 100
            progress = (playbackVolume * 100).toInt()
            contentDescription = "全体音量"
            setOnSeekBarChangeListener(object : SeekBar.OnSeekBarChangeListener {
                override fun onProgressChanged(
                    seekBar: SeekBar?, progress: Int, fromUser: Boolean
                ) {
                    playbackVolume = progress / 100f
                    volumeLabel.text = volumeLabelText()
                }

                override fun onStartTrackingTouch(seekBar: SeekBar?) {}

                override fun onStopTrackingTouch(seekBar: SeekBar?) {
                    getSharedPreferences(PREFS_NAME, MODE_PRIVATE).edit()
                        .putFloat(PREF_VOLUME, playbackVolume).apply()
                }
            })
        }
        root.addView(volumeLabel)
        root.addView(volumeSeekBar)
        // 署名が変わった版は上書きできないことがある。その時の案内を
        // インストール画面で困らないよう先に小さく出しておく。
        root.addView(TextView(this).apply {
            text = "更新で「インストールできません」なら、旧版を一度アンインストールしてから入れてね"
            textSize = 12f
            setTextColor(muted)
        })

        status = TextView(this).apply {
            text = if (nativeOk) {
                "未接続（ログイン不要モードが既定だよ）"
            } else {
                "未接続（ネイティブライブラリ読込失敗: ${nativeError ?: "不明"}）"
            }
        }
        root.addView(status)
        localMessage = TextView(this).apply {
            textSize = 13f
            setTextColor(Color.rgb(166, 124, 82))
            visibility = View.GONE
            isClickable = false
        }
        root.addView(localMessage)
        // 再生成前に出ていた案内（権限エラー等）を companion から戻す。
        renderLocalMessage()
        noticeLabel = TextView(this).apply {
            textSize = 14f
            setTextColor(leaf)
            text = stateNoticeText
            visibility = if (stateNoticeText.isEmpty()) View.GONE else View.VISIBLE
        }
        root.addView(noticeLabel)

        // チャット（最新50件）＋入力＋リアクション。ログ実体は Rust 側で、
        // refreshUi が chatRevision の変化を見てここへ反映する。
        root.addView(TextView(this).apply {
            text = "💬 チャット"
            textSize = 15f
            setTextColor(ink)
        })
        chatLogView = TextView(this).apply {
            text = "💬 チャットはまだないよ"
            textSize = 14f
            setTextColor(ink)
            setTextIsSelectable(true)
        }
        chatScrollView = ScrollView(this).apply {
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                (160f * resources.displayMetrics.density).toInt()
            )
            addView(
                chatLogView,
                ViewGroup.LayoutParams(
                    ViewGroup.LayoutParams.MATCH_PARENT,
                    ViewGroup.LayoutParams.WRAP_CONTENT
                )
            )
        }
        root.addView(chatScrollView)
        chatInput = EditText(this).apply {
            id = ID_CHAT_INPUT
            hint = "チャットを送る（200文字まで）"
            setSingleLine(true)
            imeOptions = EditorInfo.IME_ACTION_SEND
            setOnEditorActionListener { _, actionId, _ ->
                if (actionId == EditorInfo.IME_ACTION_SEND) {
                    onSendChatClicked()
                    true
                } else {
                    false
                }
            }
            layoutParams = LinearLayout.LayoutParams(
                0,
                ViewGroup.LayoutParams.WRAP_CONTENT,
                1f
            )
        }
        chatSendButton = Button(this).apply {
            text = "送信"
            setOnClickListener { onSendChatClicked() }
        }
        root.addView(LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            addView(chatInput)
            addView(chatSendButton)
        })
        val reactionRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
        }
        for (reaction in listOf("👍", "❤️", "😂", "🐦")) {
            val button = Button(this).apply {
                text = reaction
                textSize = 18f
                contentDescription = "リアクション $reaction"
                setOnClickListener { sendChatText(reaction) }
                layoutParams = LinearLayout.LayoutParams(
                    0,
                    ViewGroup.LayoutParams.WRAP_CONTENT,
                    1f
                )
            }
            reactionButtons.add(button)
            reactionRow.addView(button)
        }
        root.addView(reactionRow)

        // 予備方式（Tailscale）は普段の導線から外し、折りたたんで小さく置く。
        // 既定はログイン不要モードで「部屋を作る」一択。
        tailscaleLabel = TextView(this).apply {
            textSize = 13f
            setTextColor(muted)
            visibility = View.GONE
        }
        tailscaleButton = Button(this).apply {
            text = "Tailscaleをインストール（任意）"
            visibility = View.GONE
            setOnClickListener { openTailscaleInstall() }
        }
        val fallbackToggle = Button(this).apply {
            text = "予備の接続方法（通常は使わない）"
            setOnClickListener {
                val show = tailscaleLabel.visibility != View.VISIBLE
                tailscaleLabel.visibility = if (show) View.VISIBLE else View.GONE
                tailscaleButton.visibility =
                    if (show && tailscaleIp() == null) View.VISIBLE else View.GONE
            }
        }
        root.addView(fallbackToggle)
        root.addView(tailscaleLabel)
        root.addView(tailscaleButton)
        refreshTailscaleUi()

        remoteView = ImageView(this).apply {
            scaleType = ImageView.ScaleType.FIT_CENTER
            adjustViewBounds = true
            contentDescription = "相手の画面（ピンチで拡大、ドラッグで移動、ダブルタップで戻す）"
            // タッチは枠（remoteFrame）側でまとめて受ける
            isClickable = false
            setBackgroundColor(Color.rgb(17, 17, 17))
            layoutParams = FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.MATCH_PARENT
            )
        }
        noSignalView = TextView(this).apply {
            text = "NO INPUT SIGNAL"
            textSize = 22f
            setTextColor(Color.rgb(250, 246, 238))
            gravity = Gravity.CENTER
            setBackgroundColor(Color.rgb(17, 17, 17))
            // 初期表示は出さない。出す条件は refreshUi が Rust 判定で決める
            // （誰も共有していない間は出さない）。
            visibility = View.GONE
            // NO INPUT SIGNAL表示中も枠のズーム操作（特にリセット）を塞がない。
            // この表示自体はズーム対象外で、常に枠いっぱいに重なる。
            isClickable = false
            layoutParams = FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.MATCH_PARENT
            )
        }
        fullscreenButton = Button(this).apply {
            text = "⛶ 相手の画面を全画面で見る"
            setOnClickListener { enterFullscreen() }
        }
        root.addView(fullscreenButton)
        remoteFrame = FrameLayout(this).apply {
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                (240f * resources.displayMetrics.density).toInt()
            )
            // ズームで枠外へはみ出した相手画面はここでクリップする
            clipChildren = true
            clipToPadding = true
            addView(remoteView)
            addView(noSignalView)
        }
        setupRemoteZoom(remoteFrame)
        root.addView(remoteFrame)
        // 部品が増えて画面に収まらない端末でも下部まで見えるよう
        // 全体をスクロール可能にする。
        val scrollView = ScrollView(this).apply {
            isFillViewport = true
            setBackgroundColor(Color.rgb(250, 246, 238))
            addView(
                root,
                ViewGroup.LayoutParams(
                    ViewGroup.LayoutParams.MATCH_PARENT,
                    ViewGroup.LayoutParams.WRAP_CONTENT
                )
            )
        }
        setContentView(scrollView)
        // 通話中のイヤホン接続/切断とBluetooth SCO状態に追従する。
        val audioManager = getSystemService(AudioManager::class.java)
        audioManager.registerAudioDeviceCallback(audioDeviceCallback, uiHandler)
        registerReceiver(
            scoReceiver,
            IntentFilter(AudioManager.ACTION_SCO_AUDIO_STATE_UPDATED)
        )
        // 再生成で戻ってきた場合、最初の定期更新を待たずに通話中UIと
        // 音声スレッドを引き取る（ミュート／退出／共有停止をすぐ押せる）。
        restoreOngoingCall()
        updateButtons()
    }

    override fun onResume() {
        super.onResume()
        // 設定で許可して戻ったら古い警告を消す（マイク／Bluetooth）。
        if (checkSelfPermission(Manifest.permission.RECORD_AUDIO) ==
            PackageManager.PERMISSION_GRANTED &&
            stateLocalMessageCategory == MSG_MIC &&
            stateLocalMessageText.contains("許可")
        ) {
            // 許可不足の警告だけ消す（マイク初期化失敗は許可と無関係）。
            clearLocalMessage(MSG_MIC)
        }
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.S ||
            checkSelfPermission(Manifest.permission.BLUETOOTH_CONNECT) ==
            PackageManager.PERMISSION_GRANTED
        ) {
            // 許可が下りていれば「許可がないためスピーカー」は古い表示。
            // ただし SCO 接続失敗の警告は許可と無関係なので、
            // 許可不足の文面のときだけ消す。
            if (stateLocalMessageCategory == MSG_BLUETOOTH &&
                stateLocalMessageText.contains("許可がない")
            ) {
                clearLocalMessage(MSG_BLUETOOTH)
            }
        }
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU ||
            checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) ==
            PackageManager.PERMISSION_GRANTED
        ) {
            clearLocalMessage(MSG_NOTIFY)
        }
        // Playストア／Tailscaleから戻ってきた時に接続状態へ追従する
        if (::tailscaleLabel.isInitialized && ::tailscaleButton.isInitialized) {
            refreshTailscaleUi()
        }
        uiHandler.removeCallbacks(uiTick)
        uiHandler.removeCallbacks(bgDisconnectWatch)
        uiHandler.post(uiTick)
    }

    override fun onPause() {
        uiHandler.removeCallbacks(uiTick)
        uiHandler.removeCallbacks(bgDisconnectWatch)
        if (joined || joining) uiHandler.postDelayed(bgDisconnectWatch, 2_000L)
        super.onPause()
    }

    override fun onDestroy() {
        uiHandler.removeCallbacks(uiTick)
        uiHandler.removeCallbacks(bgDisconnectWatch)
        try {
            getSystemService(AudioManager::class.java)
                .unregisterAudioDeviceCallback(audioDeviceCallback)
        } catch (e: Exception) {
            // 登録されていないだけ
        }
        try {
            unregisterReceiver(scoReceiver)
        } catch (e: Exception) {
            // 登録されていないだけ
        }
        if (isFinishing) {
            shareConsentPending = false
            stopAudioThreads()
            // 音声のみでも前面サービスが動いているので必ず止める。
            CallService.stopCall(this)
            if (nativeOk && (joined || joining)) {
                Thread { NativeBridge.leaveRoom() }.start()
            }
            joined = false
            joining = false
        }
        super.onDestroy()
    }

    // ---- 相手画面のズーム（ピンチ / ドラッグ / ダブルタップ） ----

    /**
     * 相手画面にピンチズーム（1〜5倍）＋ドラッグ移動、ダブルタップで
     * リセットを付ける。拡大は remoteView の View変換だけで行うので、
     * フレーム更新（setImageBitmap/invalidate）や NO INPUT SIGNAL の
     * 重なり表示はそのまま動く。枠外は remoteFrame の clipChildren で切る。
     */
    private fun setupRemoteZoom(remoteFrame: FrameLayout) {
        val scaleDetector = ScaleGestureDetector(
            this,
            object : ScaleGestureDetector.SimpleOnScaleGestureListener() {
                override fun onScale(detector: ScaleGestureDetector): Boolean {
                    val oldScale = remoteScale
                    val newScale = (oldScale * detector.scaleFactor)
                        .coerceIn(REMOTE_MIN_SCALE, REMOTE_MAX_SCALE)
                    if (newScale != oldScale && remoteView.width > 0) {
                        // 指の中心（焦点）の下にある絵が動かないよう移動量を補正する。
                        // 変換の中心は remoteView 中央（pivot）なので、焦点も
                        // 中央からの相対座標で扱う。
                        val ratio = newScale / oldScale
                        val focusX = detector.focusX - remoteView.width / 2f
                        val focusY = detector.focusY - remoteView.height / 2f
                        remoteTransX = focusX - ratio * (focusX - remoteTransX)
                        remoteTransY = focusY - ratio * (focusY - remoteTransY)
                        remoteScale = newScale
                        applyRemoteZoom()
                    }
                    return true
                }
            }
        )
        val gestureDetector = GestureDetector(
            this,
            object : GestureDetector.SimpleOnGestureListener() {
                override fun onDown(e: MotionEvent): Boolean = true

                override fun onDoubleTap(e: MotionEvent): Boolean {
                    resetRemoteZoom()
                    return true
                }
            }
        )
        remoteFrame.setOnTouchListener { view, event ->
            scaleDetector.onTouchEvent(event)
            gestureDetector.onTouchEvent(event)
            when (event.actionMasked) {
                MotionEvent.ACTION_DOWN -> {
                    // 拡大中だけ親ScrollViewのスクロールを止めてパンに使う。
                    // 等倍のときまで止めると、相手画面の枠（画面幅いっぱい）
                    // から始めた指ではページをスクロールできなくなる
                    // （iOS版が等倍ドラッグを無効にしているのと同じ理由）。
                    if (remoteScale > REMOTE_MIN_SCALE) {
                        view.parent?.requestDisallowInterceptTouchEvent(true)
                    }
                    remoteDragPointerId = event.getPointerId(0)
                    remoteDragLastX = event.x
                    remoteDragLastY = event.y
                }
                MotionEvent.ACTION_POINTER_DOWN -> {
                    // 2本目の指が下りたらピンチなので、等倍からでも
                    // 親ScrollViewに横取りさせない。
                    view.parent?.requestDisallowInterceptTouchEvent(true)
                }
                MotionEvent.ACTION_MOVE -> {
                    // ピンチ中はドラッグ扱いしない（焦点補正に任せる）
                    if (!scaleDetector.isInProgress &&
                        remoteDragPointerId != MotionEvent.INVALID_POINTER_ID
                    ) {
                        val index = event.findPointerIndex(remoteDragPointerId)
                        if (index >= 0) {
                            val x = event.getX(index)
                            val y = event.getY(index)
                            if (remoteScale > REMOTE_MIN_SCALE) {
                                remoteTransX += x - remoteDragLastX
                                remoteTransY += y - remoteDragLastY
                                applyRemoteZoom()
                            }
                            remoteDragLastX = x
                            remoteDragLastY = y
                        }
                    }
                }
                MotionEvent.ACTION_POINTER_UP -> {
                    // 片指が離れたら残った指をドラッグ基準に付け替える。
                    // 付け替えないとピンチ終了直後に絵が跳ねる。
                    val upIndex = event.actionIndex
                    val upId = event.getPointerId(upIndex)
                    if (upId == remoteDragPointerId) {
                        val nextIndex = if (upIndex == 0) 1 else 0
                        if (nextIndex < event.pointerCount) {
                            remoteDragPointerId = event.getPointerId(nextIndex)
                            remoteDragLastX = event.getX(nextIndex)
                            remoteDragLastY = event.getY(nextIndex)
                        } else {
                            remoteDragPointerId = MotionEvent.INVALID_POINTER_ID
                        }
                    } else {
                        val index = event.findPointerIndex(remoteDragPointerId)
                        if (index >= 0) {
                            remoteDragLastX = event.getX(index)
                            remoteDragLastY = event.getY(index)
                        }
                    }
                }
                MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                    remoteDragPointerId = MotionEvent.INVALID_POINTER_ID
                    view.parent?.requestDisallowInterceptTouchEvent(false)
                }
            }
            true
        }
        // 回転などで枠の大きさが変わったら pivot と移動クランプを合わせ直す
        remoteFrame.addOnLayoutChangeListener { _, left, top, right, bottom,
                oldLeft, oldTop, oldRight, oldBottom ->
            if (right - left != oldRight - oldLeft ||
                bottom - top != oldBottom - oldTop
            ) {
                applyRemoteZoom()
            }
        }
    }

    /** ズーム倍率と移動量を remoteView へ反映する（移動量はここでクランプ）。 */
    private fun applyRemoteZoom() {
        if (!::remoteView.isInitialized) return
        clampRemoteTranslation()
        if (remoteView.width > 0 && remoteView.height > 0) {
            remoteView.pivotX = remoteView.width / 2f
            remoteView.pivotY = remoteView.height / 2f
        }
        remoteView.scaleX = remoteScale
        remoteView.scaleY = remoteScale
        remoteView.translationX = remoteTransX
        remoteView.translationY = remoteTransY
    }

    /**
     * 移動量を、拡大後の絵の端が枠の内側へ入り込まない範囲に収める。
     * FIT_CENTER のレターボックス分を除いた実際の映像矩形で計算するので、
     * 縦長/横長の画面でも黒帯側へ無駄に寄せられない。映像が枠より
     * 小さい方向（倍率が足りない方向）は中央固定になる。
     */
    private fun clampRemoteTranslation() {
        val viewWidth = remoteView.width
        val viewHeight = remoteView.height
        if (viewWidth <= 0 || viewHeight <= 0) return
        var contentWidth = viewWidth.toFloat()
        var contentHeight = viewHeight.toFloat()
        val bitmap = remoteBitmap
        if (bitmap != null && bitmap.width > 0 && bitmap.height > 0) {
            val fit = min(
                viewWidth.toFloat() / bitmap.width,
                viewHeight.toFloat() / bitmap.height
            )
            contentWidth = bitmap.width * fit
            contentHeight = bitmap.height * fit
        }
        val maxTransX = max(0f, (contentWidth * remoteScale - viewWidth) / 2f)
        val maxTransY = max(0f, (contentHeight * remoteScale - viewHeight) / 2f)
        remoteTransX = remoteTransX.coerceIn(-maxTransX, maxTransX)
        remoteTransY = remoteTransY.coerceIn(-maxTransY, maxTransY)
    }

    /** ダブルタップ／退出／切断で等倍・中央へ戻す。 */
    private fun resetRemoteZoom() {
        remoteScale = REMOTE_MIN_SCALE
        remoteTransX = 0f
        remoteTransY = 0f
        applyRemoteZoom()
    }

    // ---- 入室・退出の通知 / 接続状態の要約 / 全体音量 ----

    private fun volumeLabelText(): String =
        "🔊 全体音量: ${(playbackVolume * 100).toInt()}%"

    /**
     * Rust の statusText から相手一覧を取り出す。
     * 相手の行は必ず「名前・接続済」か「名前・接続中…」を含む
     * （発話中は先頭に 🟢 と名前の後に ・🎙話してます が付く）。
     * 自分の行・入室待ち・エラー行には付かないので、それで見分ける。
     * 戻り値は (表示名, 接続済か) の一覧。
     */
    private fun parsePeers(statusText: String): List<Pair<String, Boolean>> {
        val peers = mutableListOf<Pair<String, Boolean>>()
        for (line in statusText.lineSequence()) {
            val connectedIndex = line.lastIndexOf("・接続済")
            val connectingIndex = line.lastIndexOf("・接続中…")
            // 名前自体に「・接続済」が入っても消えないよう最後の出現を使う
            val index = maxOf(connectedIndex, connectingIndex)
            if (index < 0) continue
            // 発話マーカーは接頭辞と接尾辞の両方がある時だけ剥がす
            // （「🟢 」で始まる表示名を非発話時に削らないため）
            val rawName = line.substring(0, index)
            val name = if (rawName.startsWith("🟢 ") && rawName.endsWith("・🎙話してます")) {
                rawName.removePrefix("🟢 ").removeSuffix("・🎙話してます")
            } else {
                rawName
            }
            if (name.isNotEmpty()) {
                peers.add(name to (connectedIndex > connectingIndex))
            }
        }
        return peers
    }

    /**
     * 前回との参加者の差分を入室・退出として通知する。
     * 同名の人が複数いても人数の増減で判定できるよう多重集合で比べる。
     * 入室直後の初回（knownPeers == null）は基準取得だけで通知しない
     * （先に入っていた人を「入室しました」と誤報しないため）。
     */
    private fun checkPeerChanges(peers: List<Pair<String, Boolean>>) {
        val names = peers.map { it.first }
        val known = knownPeers
        knownPeers = names
        if (known == null) return
        val remaining = known.toMutableList()
        val joinedNames = names.filter { !remaining.remove(it) }
        val leftNames = remaining
        if (joinedNames.isEmpty() && leftNames.isEmpty()) return
        val messages = mutableListOf<String>()
        joinedNames.forEach { messages.add("${it}さんが入室しました") }
        leftNames.forEach { messages.add("${it}さんが退出しました") }
        val text = messages.joinToString("、")
        setNotice("🔔 $text")
        toast(text)
    }

    /**
     * 接続品質の要約。Rust 側に遅延（RTT）等の計測値は無いので、
     * 既存の「接続済／接続中…」から出せる範囲だけを正直に出す。
     */
    private fun connectionSummary(peers: List<Pair<String, Boolean>>): String {
        if (peers.isEmpty()) return "接続: 相手の入室待ち"
        val connected = peers.count { it.second }
        return if (connected == peers.size) {
            "接続: 🟢 全員接続済（${peers.size}人）"
        } else {
            "接続: 🟡 接続中…（$connected/${peers.size}人が接続済）"
        }
    }

    // ---- 相手画面の全画面表示 ----

    /**
     * 相手画面の枠を画面いっぱいのオーバーレイへ付け替え、
     * システムバーも隠す（immersive）。枠ごと移すのでズーム操作
     * （ピンチ/ドラッグ/ダブルタップ）と NO INPUT SIGNAL 表示は
     * そのまま使える。戻す時は元の位置へ差し戻す。
     */
    private fun enterFullscreen() {
        if (isFullscreen || !::remoteFrame.isInitialized) return
        remoteFrameIndex = rootLayout.indexOfChild(remoteFrame)
        rootLayout.removeView(remoteFrame)
        val overlay = FrameLayout(this).apply {
            setBackgroundColor(Color.BLACK)
        }
        remoteFrame.layoutParams = FrameLayout.LayoutParams(
            ViewGroup.LayoutParams.MATCH_PARENT,
            ViewGroup.LayoutParams.MATCH_PARENT
        )
        overlay.addView(remoteFrame)
        val closeButton = Button(this).apply {
            text = "✕ 全画面を閉じる"
            textSize = 18f
            setTextColor(Color.WHITE)
            setBackgroundColor(Color.argb(200, 40, 40, 40))
            setPadding(36, 20, 36, 20)
            elevation = 24f
            setOnClickListener { exitFullscreen() }
            layoutParams = FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
                Gravity.TOP or Gravity.END
            ).apply { setMargins(24, 24, 24, 24) }
        }
        overlay.addView(closeButton)
        closeButton.bringToFront()
        (window.decorView as ViewGroup).addView(
            overlay,
            ViewGroup.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.MATCH_PARENT
            )
        )
        fullscreenOverlay = overlay
        isFullscreen = true
        setImmersiveBars(true)
        // 枠の大きさが変わるのでズームの移動クランプを合わせ直す。
        applyRemoteZoom()
    }

    private fun exitFullscreen() {
        if (!isFullscreen) return
        val overlay = fullscreenOverlay
        fullscreenOverlay = null
        isFullscreen = false
        setImmersiveBars(false)
        if (overlay != null) {
            overlay.removeView(remoteFrame)
            (window.decorView as ViewGroup).removeView(overlay)
        }
        remoteFrame.layoutParams = LinearLayout.LayoutParams(
            ViewGroup.LayoutParams.MATCH_PARENT,
            (240f * resources.displayMetrics.density).toInt()
        )
        val index = if (remoteFrameIndex in 0..rootLayout.childCount) {
            remoteFrameIndex
        } else {
            rootLayout.childCount
        }
        rootLayout.addView(remoteFrame, index)
        applyRemoteZoom()
    }

    /** システムバーの表示/非表示。API 30+ は WindowInsetsController、
     *  Android 9〜10 は旧 systemUiVisibility フラグを使う。 */
    @Suppress("DEPRECATION")
    private fun setImmersiveBars(hide: Boolean) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            val controller = window.insetsController ?: return
            if (hide) {
                controller.systemBarsBehavior =
                    WindowInsetsController.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
                controller.hide(WindowInsets.Type.systemBars())
            } else {
                controller.show(WindowInsets.Type.systemBars())
            }
        } else {
            window.decorView.systemUiVisibility = if (hide) {
                View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY or
                    View.SYSTEM_UI_FLAG_FULLSCREEN or
                    View.SYSTEM_UI_FLAG_HIDE_NAVIGATION or
                    View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN or
                    View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION or
                    View.SYSTEM_UI_FLAG_LAYOUT_STABLE
            } else {
                View.SYSTEM_UI_FLAG_VISIBLE
            }
        }
    }

    @Suppress("DEPRECATION")
    override fun onBackPressed() {
        if (isFullscreen) {
            exitFullscreen()
        } else {
            super.onBackPressed()
        }
    }

    // ---- UI更新 ----

    /**
     * Activity再生成後の引き取り。configChanges で回転等は防げるが、
     * 「アクティビティを保持しない」やシステムによる破棄では再生成される。
     * その場合も通話・マイク・共有はプロセス側（Rust / CallService /
     * companion）に生きているので、新インスタンスが入力欄・ボタン・
     * 音声スレッドを張り替えてミュート／退出／共有停止を戻す。
     * onCreate と定期更新の両方から呼ぶ（冪等）。
     */
    private fun restoreOngoingCall() {
        if (!nativeOk || leaving || joining) return
        if (!NativeBridge.isJoined()) {
            // 破棄中に切断されていたら、古い音声スレッド（マイク含む）を
            // 止める。UI表示の後片付けは refreshUi の切断処理が行う。
            if (joined && audioOwner?.get() !== this) {
                stopAudioThreads()
            }
            return
        }
        if (audioOwner?.get() === this && joined) return
        joined = true
        if (savedServer.isNotEmpty()) serverInput.setText(savedServer)
        if (savedRoom.isNotEmpty()) {
            roomInput.setText(savedRoom)
            roomCodeLabel.text = savedRoom
        }
        if (savedName.isNotEmpty()) nameInput.setText(savedName)
        // knownPeers は companion 保持なので基準はそのまま使う
        // （再生成を挟んだ入退室も通知できる）。
        // ズームも companion 保持。破棄中に共有者が交代していたら
        // 古いズームを持ち越さず等倍へ戻し、そうでなければ復元する。
        val epochNow = NativeBridge.videoEpoch()
        if (lastVideoEpoch != -1L && epochNow != lastVideoEpoch) {
            resetRemoteZoom()
        } else {
            applyRemoteZoom()
        }
        lastVideoEpoch = epochNow
        NativeBridge.setMuted(muted)
        // 出力先の手動選択（speakerOn）も companion 保持なので、
        // 引き取りでは初期化せず現在の選択のまま張り替える。
        startAudioThreads(resetRoute = false)
    }

    private fun refreshUi() {
        if (!nativeOk) return
        restoreOngoingCall()
        // 前面サービスが立ったら開始失敗警告は役目終了。カテゴリで判定する
        // ので、「画面共有を開始できません（前面サービス…）」のような
        // 共有側の失敗表示を巻き添えで消さない。
        if (CallService.isInCall) clearLocalMessage(MSG_FOREGROUND)
        // サーバー側で切断されたら、入室中表示・ボタン・マイクを未接続へ戻す。
        // 戻さないと「退出」を押すまで再入室できないまま固まる。
        if (joined && !joining && !leaving && !NativeBridge.isJoined()) {
            joined = false
            // ミュート状態は再入室でも保持する（勝手に解除しない）。
            stopAudioThreads()
            CallService.stopCall(this)
            shareConsentPending = false
            shareStopPending = false
            shareStartDeadlineMs = 0L
            roomCodeLabel.text = ""
            remoteView.setImageBitmap(null)
            remoteBitmap = null
            noSignalView.visibility = View.GONE
            lastVideoEpoch = -1L
            resetRemoteZoom()
            knownPeers = null
            setNotice("")
            if (::chatInput.isInitialized) chatInput.setText("")
            // 通話が終わったら Bluetooth・共有・前面サービス等の警告は
            // すべて古い表示になるので消す（切断理由は status 側に出る）。
            clearLocalMessage()
            exitFullscreen()
            toast("切断されました")
        }
        // 前面サービス／画面共有の開始失敗はサービス側からここで拾って表示する。
        CallService.consumeError()?.let { message ->
            showLocalMessage(localMessageCategoryOf(message), message)
            toast("うまくいきませんでした")
        }
        // 共有停止が完了したら連打防止を解除する。
        if (shareStopPending && !CallService.isSharing && !CallService.isShareStarting) {
            shareStopPending = false
        }
        // 共有開始が長時間返らなければ失敗として表示し、ボタンを戻す。
        // 見張り期限は companion 保持なので、開始中に再生成されても効く。
        if (CallService.isShareStarting && !CallService.isSharing &&
            shareStartDeadlineMs > 0L &&
            SystemClock.uptimeMillis() > shareStartDeadlineMs
        ) {
            shareStartDeadlineMs = 0L
            CallService.resetShareStarting()
            showLocalMessage(
                MSG_SHARE,
                "⚠ 画面共有を開始できませんでした。もう一度「画面を共有」を押してね"
            )
            toast("画面共有を開始できませんでした")
        }
        if (CallService.isSharing) {
            shareStartDeadlineMs = 0L
            // 共有が始まったら前回の共有失敗表示は消す。
            clearLocalMessage(MSG_SHARE)
        }
        // ルームコード入力で招待コピーの有効/無効が追従するよう毎回更新する
        updateButtons()
        val statusText = NativeBridge.statusText() ?: ""
        if (joined) {
            // 参加者の変化（入室・退出）通知と接続状態の要約。
            val peers = parsePeers(statusText)
            checkPeerChanges(peers)
            status.text = statusText + "\n" + connectionSummary(peers)
        } else {
            status.text = statusText
        }
        refreshChatLog()
        // 再生成前のインスタンスが更新した案内・通知もここで同期する。
        renderLocalMessage()
        if (::noticeLabel.isInitialized &&
            noticeLabel.text.toString() != stateNoticeText
        ) {
            setNotice(stateNoticeText)
        }

        // 画面スロットの持ち主が変わったら古い画面（残像）を消す。
        val epoch = NativeBridge.videoEpoch()
        if (epoch != lastVideoEpoch) {
            lastVideoEpoch = epoch
            remoteView.setImageBitmap(null)
            remoteBitmap = null
            resetRemoteZoom()
        }
        // NO INPUT SIGNAL は Rust 判定どおりに出す:
        // 「共有中だがまだ映像なし」「共有中だがフレーム途絶」
        // 「共有が止まった後」だけ。誰も共有していない間や
        // 接続中・未入室では出さない（iOS/Web/Windows と統一）。
        // 以前は入室中ずっと（未共有でも）出ていた。
        noSignalView.visibility =
            if (joined && NativeBridge.noInputSignal()) {
                View.VISIBLE
            } else {
                View.GONE
            }
        val frame = NativeBridge.pollVideoFrame() ?: return
        // 先頭8バイトが幅・高さ（各4バイトBE）。寸法と本体を1回で
        // 受け取るので、共有停止・持ち主交代と競合して寸法だけずれない。
        if (frame.size < 8) return
        val width = ByteBuffer.wrap(frame, 0, 4).int
        val height = ByteBuffer.wrap(frame, 4, 4).int
        if (width <= 0 || height <= 0 ||
            frame.size - 8 < width.toLong() * height * 4
        ) {
            return
        }
        var bitmap = remoteBitmap
        if (bitmap == null || bitmap.width != width || bitmap.height != height) {
            bitmap = Bitmap.createBitmap(width, height, Bitmap.Config.ARGB_8888)
            remoteBitmap = bitmap
            remoteView.setImageBitmap(bitmap)
            // 解像度（縦横比）が変わったら移動クランプだけ合わせ直す。
            // ズーム自体は維持し、以降のフレーム更新にも影響しない。
            applyRemoteZoom()
        }
        // ARGB_8888 のメモリ配置は R,G,B,A なので RGBA をそのまま流し込める
        bitmap.copyPixelsFromBuffer(ByteBuffer.wrap(frame, 8, frame.size - 8))
        remoteView.invalidate()
        // 取り出したフレームが古い（UI停止中に溜まった）場合は
        // Rust 判定が途絶扱いになっているので、無条件には隠さない。
        noSignalView.visibility =
            if (joined && NativeBridge.noInputSignal()) {
                View.VISIBLE
            } else {
                View.GONE
            }
    }

    /** チャットログを Rust 側の世代変化に追従させる（再生成直後も読み込む）。 */
    private fun refreshChatLog() {
        if (!::chatLogView.isInitialized) return
        val revision = NativeBridge.chatRevision()
        if (revision == lastChatRevision) return
        lastChatRevision = revision
        val log = NativeBridge.chatLog().orEmpty()
        val child = chatScrollView.getChildAt(0)
        val nearBottom = child == null ||
            chatScrollView.scrollY + chatScrollView.height >= child.height - (60 * resources.displayMetrics.density)
        val ownLatest = chatScrollToBottomOnNextUpdate
        chatScrollToBottomOnNextUpdate = false
        chatLogView.text = if (log.isEmpty()) "💬 チャットはまだないよ" else log
        if (nearBottom || ownLatest) {
            chatScrollView.post { chatScrollView.fullScroll(View.FOCUS_DOWN) }
        }
    }

    /** 入力欄のチャットを送る。送れたら入力欄を空にし、失敗したら残す。 */
    private fun onSendChatClicked() {
        if (!::chatInput.isInitialized) return
        val text = chatInput.text.toString().trim()
        if (text.isEmpty()) return
        if (sendChatText(text)) {
            chatInput.setText("")
        }
    }

    /**
     * チャット／リアクションを送る。自分の分は Rust 側でログへ入り、
     * refreshChatLog が表示へ反映する。送れたら true。
     */
    private fun sendChatText(text: String): Boolean {
        if (!nativeOk || !joined || leaving) {
            toast("入室してから送ってね")
            return false
        }
        // 相手がまだいない間のチャット／リアクションは後入り者にも
        // 届かないので、送らずに入力を残して知らせる。再接続中は
        // 参加者一覧が保持され、保留分が再入室後に届くので塞がない。
        val statusText = NativeBridge.statusText() ?: ""
        if (parsePeers(statusText).isEmpty() && !statusText.contains("再接続")) {
            toast("相手がまだいないので届かないよ")
            return false
        }
        if (text.codePointCount(0, text.length) > 200) {
            toast("チャットは200文字までだよ。短くして送ってね")
            return false
        }
        val sent = try {
            NativeBridge.sendChat(text)
        } catch (e: Throwable) {
            false
        }
        if (!sent) {
            toast("チャットを送れませんでした")
        } else {
            chatScrollToBottomOnNextUpdate = true
        }
        return sent
    }

    private fun updateButtons() {
        createButton.isEnabled = nativeOk && !joined && !joining && !leaving
        // 招待コピーは入室成功後のみ（入室前のコードを招待として
        // 送ってしまう事故を防ぐ）。
        copyButton.isEnabled = joined &&
            normalizeRoomCode(roomInput.text.toString()).length >= 4
        joinButton.isEnabled = nativeOk && !joined && !joining && !leaving
        // 接続中もキャンセルできるようにする。
        leaveButton.isEnabled = nativeOk && (joined || joining) && !leaving &&
            !joinCancelRequested
        leaveButton.text = when {
            joinCancelRequested -> "キャンセル中…"
            joining && !joined -> "キャンセル"
            else -> "退出"
        }
        muteButton.isEnabled = nativeOk && joined && !leaving
        muteButton.text = if (muted) "ミュート解除" else "ミュート"
        speakerButton.isEnabled = nativeOk && joined && !leaving
        speakerButton.text = "🔊 出力: ${audioRouteLabel()}（タップで切替）"
        // 全画面は入室中のみ（未入室では映す相手画面が無い）。
        // 音量スライダーは入室前から調整できるよう常時有効。
        if (::fullscreenButton.isInitialized) {
            fullscreenButton.isEnabled = nativeOk && joined && !leaving
        }
        // 共有は同意画面表示中・開始中・停止中は連打できないようにする。
        // 共有状態はサービス側が正（システムUIから止められた場合に追従する）。
        shareButton.isEnabled = nativeOk && joined && !leaving &&
            !shareConsentPending && !CallService.isShareStarting && !shareStopPending
        shareButton.text = when {
            CallService.isShareStarting -> "共有を開始中…"
            shareStopPending -> "共有を止めています…"
            CallService.isSharing -> "画面共有を止める"
            else -> "画面を共有"
        }
        // 入室中（接続中含む）は接続先を変えられないよう入力欄と貼り付けを止める。
        val inputsEnabled = !joined && !joining && !leaving
        serverInput.isEnabled = inputsEnabled
        roomInput.isEnabled = inputsEnabled
        nameInput.isEnabled = inputsEnabled
        pasteInviteButton.isEnabled = inputsEnabled
        // チャットとリアクションは入室中のみ送れる。
        val chatEnabled = nativeOk && joined && !leaving
        if (::chatInput.isInitialized) chatInput.isEnabled = chatEnabled
        if (::chatSendButton.isInitialized) chatSendButton.isEnabled = chatEnabled
        for (button in reactionButtons) {
            button.isEnabled = chatEnabled
        }
    }

    // ---- ローカル案内（localMessage）のカテゴリ管理 ----
    //
    // 以前は文面の部分一致で「復旧したら消す」を判定していたため、
    // 「画面共有を開始できません（前面サービス…）」が前面サービス復旧で
    // 消えたり、Bluetooth 警告が接続し直しても残ったりした。
    // カテゴリを持たせ、復旧したカテゴリの表示だけを消す。
    // 実体は companion に置き、再生成後も表示とカテゴリを引き継ぐ。

    /** 案内を表示する。opensSettings はタップでアプリ設定を開く案内用。 */
    private fun showLocalMessage(
        category: String,
        text: String,
        opensSettings: Boolean = false
    ) {
        stateLocalMessageCategory = category
        stateLocalMessageText = text
        stateLocalMessageOpensSettings = opensSettings
        renderLocalMessage()
    }

    /** 指定カテゴリの表示だけ消す。category 省略時は無条件に消す。 */
    private fun clearLocalMessage(category: String? = null) {
        if (category != null && stateLocalMessageCategory != category) return
        stateLocalMessageCategory = ""
        stateLocalMessageText = ""
        stateLocalMessageOpensSettings = false
        renderLocalMessage()
    }

    /** 指定カテゴリ以外を消す（入室成功時に前面サービス警告だけ残す等）。 */
    private fun clearLocalMessageExcept(vararg categories: String) {
        if (stateLocalMessageCategory !in categories) {
            clearLocalMessage()
        }
    }

    /** 通知が未許可なら案内を出す（許可済み・対象外OSでは何もしない）。 */
    private fun showNotifyGuidanceIfNeeded() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) !=
            PackageManager.PERMISSION_GRANTED
        ) {
            showLocalMessage(
                MSG_NOTIFY,
                "⚠ 通知が許可されていないため、通話中の通知は表示されません。ここをタップして設定 > 権限 > 通知 を許可してね",
                opensSettings = true
            )
        }
    }

    /** companion の案内をこのインスタンスの表示へ反映する。 */
    private fun renderLocalMessage() {
        if (!::localMessage.isInitialized) return
        if (localMessage.text.toString() != stateLocalMessageText) {
            localMessage.text = stateLocalMessageText
        }
        localMessage.visibility =
            if (stateLocalMessageText.isEmpty()) View.GONE else View.VISIBLE
        localMessage.isClickable =
            stateLocalMessageOpensSettings && stateLocalMessageText.isNotEmpty()
        if (stateLocalMessageOpensSettings && stateLocalMessageText.isNotEmpty()) {
            localMessage.setOnClickListener {
                try {
                    startActivity(
                        Intent(
                            Settings.ACTION_APPLICATION_DETAILS_SETTINGS,
                            Uri.parse("package:$packageName")
                        )
                    )
                } catch (e: Exception) {
                    toast("設定を開けませんでした。設定 > アプリ > Kotori Call > 権限 で必要な許可をしてね")
                }
            }
        } else {
            localMessage.setOnClickListener(null)
        }
    }

    /** CallService からの失敗文面をカテゴリへ振り分ける（共有を優先）。 */
    private fun localMessageCategoryOf(message: String): String = when {
        message.contains("画面共有") -> MSG_SHARE
        message.contains("前面サービス") -> MSG_FOREGROUND
        message.contains("Bluetooth") -> MSG_BLUETOOTH
        else -> MSG_GENERIC
    }

    /** 入退室通知を表示する（companion 保持で再生成後も残す）。空で消す。 */
    private fun setNotice(text: String) {
        stateNoticeText = text
        if (::noticeLabel.isInitialized) {
            noticeLabel.text = text
            noticeLabel.visibility = if (text.isEmpty()) View.GONE else View.VISIBLE
        }
    }

    private fun toast(message: String) {
        Toast.makeText(this, message, Toast.LENGTH_SHORT).show()
    }

    // ---- 入室 / 退出 ----

    /**
     * 通話に必要な実行時権限が揃っているか確認し、足りなければまとめて
     * リクエストする。マイクに加え、Android 13+ では通話中通知のための
     * POST_NOTIFICATIONS もここで聞く（通知が拒否されても通話自体は続ける）。
     * 揃っていれば true（そのまま進んでよい）、リクエストしたら false。
     */
    private fun ensureCallPermissions(): Boolean {
        val missing = mutableListOf<String>()
        if (checkSelfPermission(Manifest.permission.RECORD_AUDIO) !=
            PackageManager.PERMISSION_GRANTED
        ) {
            missing.add(Manifest.permission.RECORD_AUDIO)
        }
        // POST_NOTIFICATIONS は Android 13 (API 33) 以降の実行時権限。
        // 定数はコンパイル時に埋め込まれるので古い端末でも参照は安全で、
        // 実際にリクエストするのは API 33+ の分岐内だけ。
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            !notificationPermissionAsked &&
            checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) !=
            PackageManager.PERMISSION_GRANTED
        ) {
            missing.add(Manifest.permission.POST_NOTIFICATIONS)
            notificationPermissionAsked = true
        }
        if (missing.isEmpty()) {
            // 前回聞いて拒否済みでも、入室のたびに案内は出し直す。
            showNotifyGuidanceIfNeeded()
            return true
        }
        requestPermissions(missing.toTypedArray(), REQ_CALL_PERMISSIONS)
        return false
    }

    /**
     * 表示名を確定する。空欄は「テスト」、32文字超は null（エラー表示済み）。
     * 招待情報を上書きする前に呼ぶこと（失敗で前の招待を消さないため）。
     */
    /**
     * 表示名入力から制御文字・ゼロ幅／書式文字（Cf系）を除いたもの
     * （空欄は空のまま）。Rust 側 validate_display_name の除去範囲と
     * 揃える。ゼロ幅文字だけの名前は除去後に空になり「テスト」になる。
     * 補助平面の書式文字（タグ文字等）も落とせるようコードポイント単位で見る。
     */
    private fun cleanedDisplayNameInput(): String {
        val raw = nameInput.text.toString()
        val cleaned = StringBuilder(raw.length)
        var index = 0
        while (index < raw.length) {
            val codePoint = Character.codePointAt(raw, index)
            if (!isDisplayNameFormatChar(codePoint)) {
                cleaned.appendCodePoint(codePoint)
            }
            index += Character.charCount(codePoint)
        }
        return cleaned.toString().trim()
    }

    /** 制御文字・ゼロ幅／書式文字（Cf系）か。Rust 側 is_format_character と同じ範囲。 */
    private fun isDisplayNameFormatChar(codePoint: Int): Boolean =
        codePoint < 0x20 || codePoint in 0x7F..0x9F ||
            codePoint == 0x00AD ||
            codePoint in 0x0600..0x0605 || codePoint == 0x061C ||
            codePoint == 0x06DD || codePoint == 0x070F ||
            codePoint in 0x0890..0x0891 || codePoint == 0x08E2 ||
            codePoint == 0x180E ||
            codePoint in 0x200B..0x200F ||
            codePoint in 0x202A..0x202E ||
            codePoint in 0x2060..0x2064 ||
            codePoint in 0x2066..0x206F ||
            codePoint == 0xFEFF ||
            codePoint in 0xFFF9..0xFFFB ||
            codePoint == 0x110BD || codePoint == 0x110CD ||
            codePoint in 0x13430..0x1343F ||
            codePoint in 0x1BCA0..0x1BCA3 ||
            codePoint in 0x1D173..0x1D17A ||
            codePoint == 0xE0001 ||
            codePoint in 0xE0020..0xE007F

    private fun validatedDisplayName(): String? {
        // 制御文字・ゼロ幅／書式文字は Rust 側（validate_display_name）でも
        // 除去されるが、自分の画面の参加者表示は入力そのまま出るため
        // ここでも除去して揃える。除去後に空なら「テスト」になる
        // （ゼロ幅文字だけの名前で入室が無言で失敗するのを防ぐ）。
        val name = cleanedDisplayNameInput().ifEmpty { "テスト" }
        if (name.codePointCount(0, name.length) > 32) {
            showLocalMessage(
                MSG_NAME,
                "⚠ 表示名は1〜32文字で入れてね（空欄なら「テスト」になるよ）"
            )
            toast("表示名が長すぎます")
            return null
        }
        return name
    }

    /** 部屋を作る: 秘密コードを生成し、ログイン不要モードでそのまま入室する。 */
    private fun onCreateClicked() {
        if (validatedDisplayName() == null) return
        if (!ensureCallPermissions()) {
            pendingCreate = true
            return
        }
        createRoom()
    }

    private fun createRoom() {
        if (!nativeOk || joined || joining || leaving) return
        if (validatedDisplayName() == null) return
        // 失敗したら前の招待情報へ戻せるよう控えておく。
        pendingRestoreServer = serverInput.text.toString()
        pendingRestoreCode = roomInput.text.toString()
        pendingRestoreLabel = roomCodeLabel.text.toString()
        serverInput.setText(PUBLIC_SIGNALING_URL)
        val code = NativeBridge.generateRoomCode()
        if (code.isNullOrEmpty()) {
            showLocalMessage(MSG_JOIN, "⚠ ルームコードを作れなかったよ。もう一度試してね")
            restorePendingInvite()
            return
        }
        roomInput.setText(code)
        // コード表示・招待文コピーは入室成功後にする。先に見せると
        // 入室失敗時に使えない招待を送ってしまう。
        joinRoom(createdRoom = true)
    }

    /** 部屋作成に失敗した時、前の招待情報へ戻す。 */
    private fun restorePendingInvite() {
        pendingRestoreServer?.let { serverInput.setText(it) }
        pendingRestoreCode?.let { roomInput.setText(it) }
        pendingRestoreLabel?.let { roomCodeLabel.text = it }
        pendingRestoreServer = null
        pendingRestoreCode = null
        pendingRestoreLabel = null
    }

    private fun onCopyClicked() {
        copyInvite()
        toast("招待文をコピーしました")
    }

    /**
     * 全角ASCII（英数字と ：／．等の記号）と全角スペースを半角へ寄せる。
     * 招待文が全角で書かれているとサーバーURL（mqtts：／／…）を
     * 読み取れず、コードだけ拾って既定サーバーの別部屋に入ってしまうため、
     * 記号も含めて変換する。日本語（かな・漢字）はそのまま残る。
     */
    private fun toHalfWidth(raw: String): String = raw.map { c ->
        when {
            c in '！'..'～' -> (c.code - 0xFEE0).toChar()
            c == '　' -> ' '
            else -> c
        }
    }.joinToString("")

    /** ルームコードの正規化: 全角→半角、小文字→大文字、ハイフンと空白を取り除く。 */
    private fun normalizeRoomCode(raw: String): String =
        toHalfWidth(raw).filter { !it.isWhitespace() && it != '-' }.uppercase()

    /**
     * 招待文からルームコードを取り出す。
     * 数字を1つも含まない20文字コードや、小文字・ハイフン区切りの
     * コードでも読めるようにする（生成側の文字集合では数字なしもありうる）。
     */
    private fun extractRoomCode(rawText: String): String? {
        // 全角で書かれた招待文も読めるよう先に半角化する
        val text = toHalfWidth(rawText)
        val codePattern = Regex("[A-Za-z0-9]+(?:-[A-Za-z0-9]+)*")
        // 「ルームコード: XXXX」のラベル付きを最優先する。
        val labeled = Regex("ルームコード\\s*[:：]?\\s*([A-Za-z0-9]+(?:-[A-Za-z0-9]+)*)")
            .find(text)?.groupValues?.getOrNull(1)
        if (labeled != null) {
            val normalized = normalizeRoomCode(labeled)
            if (normalized.length in 4..32) return normalized
        }
        // ラベルが無ければ候補を採点する。20文字コードを最優先し、
        // 数字なしの短い英単語（Call 等）は誤検出を避けて拾わない。
        var best: String? = null
        var bestScore = -1
        for (match in codePattern.findAll(text)) {
            val raw = match.value
            val normalized = normalizeRoomCode(raw)
            if (normalized.length !in 4..32) continue
            if (normalized == "KOTORI" || normalized == "CALL") continue
            val hasDigit = normalized.any { it.isDigit() }
            val hasLetter = normalized.any { it.isLetter() }
            val hyphenated = raw.contains('-')
            if (!hasDigit && normalized.length < 12 && !hyphenated) continue
            var score = normalized.length
            if (normalized.length == 20) score += 1000
            if (hasDigit && hasLetter) score += 100
            if (hyphenated) score += 50
            if (score > bestScore) {
                bestScore = score
                best = normalized
            }
        }
        return best
    }

    /** クリップボードの招待文からサーバーURLとルームコードを読み取る。 */
    private fun onPasteInviteClicked() {
        if (joined || joining || leaving) return
        val clipboard = getSystemService(CLIPBOARD_SERVICE) as ClipboardManager
        val rawText = clipboard.primaryClip?.getItemAt(0)?.coerceToText(this)?.toString() ?: ""
        if (rawText.isBlank()) {
            toast("クリップボードが空だよ。招待文をコピーしてからもう一度押してね")
            return
        }
        // 全角で書かれた招待文でもサーバーURLを読めるよう先に半角化する。
        val text = toHalfWidth(rawText)
        val server = Regex("(?:wss?|mqtts?)://[^\\s、。]+").find(text)?.value
            ?.trimEnd('。', '、', ',', '.', '）', ')', '】', '」', '"', '\'')
        val rest = if (server != null) text.replace(server, " ") else text
        val code = extractRoomCode(rest)
        if (code != null) {
            if (server != null) {
                serverInput.setText(server)
            }
            roomInput.setText(code)
            toast("招待を読み取りました。「部屋に入る」を押してね")
        } else {
            toast("招待文からコードを読み取れませんでした")
        }
        updateButtons()
    }

    private fun copyInvite() {
        val code = normalizeRoomCode(roomInput.text.toString())
        if (code.isEmpty()) return
        val serverUrl = serverInput.text.toString().trim()
        val invite = "Kotori Callで話そう🐦 サーバー: $serverUrl ルームコード: $code"
        val clipboard = getSystemService(ClipboardManager::class.java)
        clipboard.setPrimaryClip(ClipData.newPlainText("Kotori Call 招待", invite))
    }

    private fun onJoinClicked() {
        // 全角で入力されたURL（ｍｑｔｔｓ：／／…）も受け付ける。
        val server = toHalfWidth(serverInput.text.toString().trim())
        if (server.isEmpty()) {
            toast("サーバーURLを入力してください")
            return
        }
        if (!server.startsWith("ws://") && !server.startsWith("wss://") &&
            !server.startsWith("mqtt://") && !server.startsWith("mqtts://")
        ) {
            toast("サーバーURLは招待文にある接続先をそのまま入れてね")
            return
        }
        val code = normalizeRoomCode(roomInput.text.toString())
        if (code.isEmpty()) {
            toast("ルームコードを入力してください")
            return
        }
        if (code.length !in 4..32 || !code.all { it.isLetterOrDigit() && it.code < 128 }) {
            toast("ルームコードは4〜32文字の英数字で入れてね")
            return
        }
        if (validatedDisplayName() == null) return
        if (!ensureCallPermissions()) {
            pendingCreate = false
            return
        }
        joinRoom()
    }

    private fun joinRoom(createdRoom: Boolean = false) {
        if (!nativeOk || joined || joining || leaving) return
        // 全角URLを半角化して入力欄へも戻す（招待コピーに全角URLが
        // 混ざると友達側で読み取れないため）。
        val serverUrl = toHalfWidth(serverInput.text.toString().trim())
        serverInput.setText(serverUrl)
        val roomCode = normalizeRoomCode(roomInput.text.toString())
        roomInput.setText(roomCode)
        val displayName = validatedDisplayName() ?: run {
            if (createdRoom) restorePendingInvite()
            return
        }
        joining = true
        joinCancelRequested = false
        // 前回の接続失敗・Bluetooth等の警告は新しい入室では古い表示。
        // 前面サービス警告だけは、この入室でもまだ有効な可能性があるので残す。
        clearLocalMessageExcept(MSG_FOREGROUND, MSG_NOTIFY)
        savedServer = serverUrl
        savedRoom = roomCode
        // 再生成時の引き取り用には入力そのもの（空欄は空欄）を残す。
        // 確定名「テスト」を残すと、空欄だった欄に「テスト」が
        // 実入力として復元され、プレースホルダ表示と食い違う。
        savedName = cleanedDisplayNameInput()
        updateButtons()
        // 音声のみ通話でも前面サービス（microphone）を入室時から開始する。
        // 接続待ちの間に画面を閉じられてもプロセスとマイクを守るため、
        // 接続完了を待たず、まだ前面にいる今のうちに開始する。
        if (!CallService.startCall(this)) {
            showLocalMessage(
                MSG_FOREGROUND,
                CallService.consumeError()
                    ?: "⚠ 通話中の前面サービスを開始できませんでした。画面を閉じると音声が切れる場合があります"
            )
        }
        // joinRoom は接続完了までブロックするので別スレッドで呼ぶ
        Thread {
            val ok = NativeBridge.joinRoom(serverUrl, roomCode, displayName)
            runOnUiThread {
                joining = false
                if (isFinishing) {
                    // 接続中に本当に閉じられたら、通話も前面サービスも残さない。
                    // 再生成（isDestroyed のみ）は離脱ではないので殺さず、
                    // 新インスタンスが refreshUi で引き取る。
                    joined = false
                    CallService.stopCall(this)
                    if (ok) {
                        Thread { NativeBridge.leaveRoom() }.start()
                    }
                    return@runOnUiThread
                }
                if (joinCancelRequested) {
                    // 接続中のキャンセル: 入室できていても即退出する。
                    joinCancelRequested = false
                    joined = false
                    CallService.stopCall(this)
                    if (ok) {
                        Thread { NativeBridge.leaveRoom() }.start()
                    }
                    if (createdRoom) restorePendingInvite()
                    showLocalMessage(MSG_JOIN, "接続をキャンセルしました")
                    updateButtons()
                    return@runOnUiThread
                }
                joined = ok
                if (ok) {
                    // 前面サービス・通知の警告は入室成功で消さない。
                    // それ以外（前回の Bluetooth・共有等）は古い表示なので消す。
                    clearLocalMessageExcept(MSG_FOREGROUND, MSG_NOTIFY)
                    roomCodeLabel.text = roomCode
                    pendingRestoreServer = null
                    pendingRestoreCode = null
                    pendingRestoreLabel = null
                    // ミュート状態は再入室でも保持する。
                    NativeBridge.setMuted(muted)
                    // NO INPUT SIGNAL 状態を入室ごとにリセットする。
                    remoteView.setImageBitmap(null)
                    remoteBitmap = null
                    noSignalView.visibility = View.GONE
                    lastVideoEpoch = NativeBridge.videoEpoch()
                    resetRemoteZoom()
                    // 入室時点の参加者を基準にし、以降の増減だけ通知する。
                    knownPeers = null
                    setNotice("")
                    if (::chatInput.isInitialized) chatInput.setText("")
                    startAudioThreads()
                    if (createdRoom) {
                        // 入室できてから初めて招待文をコピー済みにする。
                        copyInvite()
                        toast("招待文をコピーしました。友達に送ってね（ログイン不要）")
                    }
                } else {
                    CallService.stopCall(this)
                    if (createdRoom) {
                        // 部屋を作れなかったら前の招待情報へ戻す
                        // （使えない新しい招待を見せない）。
                        restorePendingInvite()
                        showLocalMessage(
                            MSG_JOIN,
                            "⚠ 部屋を作れませんでした。招待文はコピーしていません。もう一度「部屋を作る」を押してね"
                        )
                    } else {
                        showLocalMessage(
                            MSG_JOIN,
                            "⚠ 接続できませんでした。招待文と回線を確認してもう一度試してね"
                        )
                    }
                    toast("接続できませんでした")
                }
                updateButtons()
            }
        }.start()
    }

    private fun onLeaveClicked() {
        if (joining && !joined) {
            // 接続中のキャンセル。入室処理は Rust 側で直列化されている
            // ので、完了後に即退出する（leaveRoom はその完了を待つ）。
            if (joinCancelRequested) return
            joinCancelRequested = true
            showLocalMessage(MSG_JOIN, "接続をキャンセルしています…")
            updateButtons()
            Thread { NativeBridge.leaveRoom() }.start()
            return
        }
        if (!joined || leaving) return
        joined = false
        leaving = true
        if (::chatInput.isInitialized) chatInput.setText("")
        clearLocalMessage()
        // ミュート状態は次回入室でも保持する。
        stopAudioThreads()
        // 退出で前面サービスも止める（共有中でも一緒に止まる）。
        CallService.stopCall(this)
        shareConsentPending = false
        shareStopPending = false
        shareStartDeadlineMs = 0L
        roomCodeLabel.text = ""
        remoteView.setImageBitmap(null)
        remoteBitmap = null
        noSignalView.visibility = View.GONE
        lastVideoEpoch = -1L
        resetRemoteZoom()
        knownPeers = null
        setNotice("")
        exitFullscreen()
        updateButtons()
        // 退出完了まで再入室を止める（先に再入室すると、遅れて終わる
        // 退出処理が新しい通話を切ってしまう）
        Thread {
            NativeBridge.leaveRoom()
            runOnUiThread {
                leaving = false
                updateButtons()
            }
        }.start()
    }

    private fun onMuteClicked() {
        muted = !muted
        NativeBridge.setMuted(muted)
        updateButtons()
    }

    // ---- 画面共有 ----

    private fun onShareClicked() {
        // 同意画面表示中・開始中・停止中の連打は受け付けない。
        if (shareConsentPending || CallService.isShareStarting || shareStopPending) return
        if (CallService.isSharing) {
            shareStopPending = true
            updateButtons()
            if (!CallService.stopShare(this)) {
                shareStopPending = false
                showLocalMessage(
                    MSG_SHARE,
                    CallService.consumeError()
                        ?: "⚠ 画面共有を止められませんでした。もう一度押してね"
                )
                updateButtons()
            }
            return
        }
        if (!joined || leaving) return
        shareConsentPending = true
        updateButtons()
        try {
            val manager = getSystemService(MediaProjectionManager::class.java)
            @Suppress("DEPRECATION")
            startActivityForResult(manager.createScreenCaptureIntent(), REQ_CAPTURE)
        } catch (e: Exception) {
            // 同意画面を開けないまま待ち状態に固まらないよう戻す。
            shareConsentPending = false
            showLocalMessage(
                MSG_SHARE,
                "⚠ 画面共有の同意画面を開けませんでした。もう一度「画面を共有」を押してね"
            )
            toast("画面共有の同意画面を開けませんでした")
            updateButtons()
        }
    }

    @Deprecated("最小シェルのため旧APIを使用")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        if (requestCode != REQ_CAPTURE) return
        shareConsentPending = false
        if (resultCode == RESULT_OK && data != null && joined && !leaving && NativeBridge.isJoined()) {
            // 許可が下りたら前回の共有エラー表示は消す。
            clearLocalMessage(MSG_SHARE)
            // 同意結果は前面サービスへ渡し、サービス側で VirtualDisplay を作る。
            // 開始失敗はサービス側から consumeError 経由で UI に出る。
            shareStartDeadlineMs = SystemClock.uptimeMillis() + SHARE_START_TIMEOUT_MS
            if (!CallService.startShare(this, resultCode, data)) {
                shareStartDeadlineMs = 0L
                showLocalMessage(
                    MSG_SHARE,
                    CallService.consumeError()
                        ?: "⚠ 画面共有を開始できませんでした。もう一度「画面を共有」を押してね"
                )
                toast("画面共有を開始できませんでした")
            }
        } else if (resultCode == RESULT_OK) {
            // 同意画面の間に退出していたら共有は始めない。
            showLocalMessage(MSG_SHARE, "⚠ 退出したため画面共有は開始しませんでした")
        } else {
            showLocalMessage(
                MSG_SHARE,
                "⚠ 画面共有が許可されませんでした。共有するには同意画面で「今すぐ開始」を選んでね"
            )
            toast("画面共有が許可されませんでした")
        }
        updateButtons()
    }

    override fun onRequestPermissionsResult(
        requestCode: Int,
        permissions: Array<out String>,
        grantResults: IntArray
    ) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        if (requestCode == REQ_BLUETOOTH_PERMISSION) {
            val granted = Build.VERSION.SDK_INT < Build.VERSION_CODES.S ||
                checkSelfPermission(Manifest.permission.BLUETOOTH_CONNECT) ==
                PackageManager.PERMISSION_GRANTED
            if (granted && pendingBluetoothRoute && audioActive) {
                clearLocalMessage(MSG_BLUETOOTH)
                applyAudioRoute()
            } else if (!granted) {
                speakerOn = true
                if (audioActive) applyAudioRoute()
                showLocalMessage(
                    MSG_BLUETOOTH,
                    "⚠ Bluetoothの許可がないためスピーカーで再生します。" +
                        "ここをタップして設定 > アプリ > Kotori Call > 権限 で許可するとイヤホンが使えます",
                    opensSettings = true
                )
            }
            pendingBluetoothRoute = false
            updateButtons()
            return
        }
        if (requestCode == REQ_CALL_PERMISSIONS) {
            // grantResults の並びに依存せず、現在の許可状態で判定する。
            val micGranted = checkSelfPermission(Manifest.permission.RECORD_AUDIO) ==
                PackageManager.PERMISSION_GRANTED
            val create = pendingCreate
            pendingCreate = false
            if (micGranted) {
                // 許可が下りたら前回のマイクエラー表示は消す。
                clearLocalMessage(MSG_MIC)
                // 通知だけ拒否されても通話は始める（通知が出ない旨だけ伝える）。
                showNotifyGuidanceIfNeeded()
                if (create) {
                    createRoom()
                } else {
                    joinRoom()
                }
            } else {
                // 恒久拒否後はダイアログが出ないので、設定へ直接飛べるようにする。
                showLocalMessage(
                    MSG_MIC,
                    "⚠ マイクの許可がないと声が届きません。ここをタップして設定 > 権限 > マイク を許可して、もう一度押してね",
                    opensSettings = true
                )
                toast("マイク権限が必要です")
            }
        }
    }

    // ---- マイク / スピーカー ----

    /**
     * 音声スレッドを開始する。resetRoute=true は新規入室時で、出力先を
     * イヤホン有無から決め直す。false は Activity再生成後の引き取りで、
     * 手動で選んだ出力先と SCO 接続状態をそのまま引き継ぐ。
     */
    private fun startAudioThreads(resetRoute: Boolean = true) {
        // 新しい世代を発行する。古い世代のスレッドは次に目覚めた時点で
        // 世代不一致となり、何も送らずに終わる（二重送信・二重再生防止）。
        val generation = audioGeneration.incrementAndGet()
        audioOwner = WeakReference(this)
        audioActive = true
        if (resetRoute) {
            scoWasConnected = false
            // イヤホンが繋がっていればそちら、無ければスピーカーから始める。
            // MODE_IN_COMMUNICATION の既定（受話口寄り）に任せると
            // タブレットでも小さく聞こえることがあるため明示する。
            speakerOn = !hasHeadsetDevice()
        }
        applyAudioRoute()
        micThread = Thread({ micLoop(generation) }, "kotori-mic").apply { start() }
        playbackThread = Thread({ playbackLoop(generation) }, "kotori-playback").apply { start() }
        updateButtons()
    }

    private fun stopAudioThreads() {
        if (audioOwner?.get() === this) audioOwner = null
        // 世代を進めて既存スレッドを無効化する（参照を切るだけでは
        // ブロック中の古いスレッドが生き残って二重化しうる）。
        audioGeneration.incrementAndGet()
        micThread = null
        playbackThread = null
        // 先に無効化してから経路を戻す（SCO切断通知で誤動作しないため）。
        audioActive = false
        pendingBluetoothRoute = false
        scoWasConnected = false
        // 通話が終われば Bluetooth・出力先の警告は古い表示になる。
        clearLocalMessage(MSG_BLUETOOTH)
        clearLocalMessage(MSG_AUDIO_ROUTE)
        val audioManager = getSystemService(AudioManager::class.java)
        try {
            @Suppress("DEPRECATION")
            audioManager.stopBluetoothSco()
            @Suppress("DEPRECATION")
            audioManager.isBluetoothScoOn = false
            @Suppress("DEPRECATION")
            audioManager.isSpeakerphoneOn = false
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                audioManager.clearCommunicationDevice()
            }
        } catch (e: Exception) {
            // 経路が既に戻っている場合など。モードだけは下で戻す。
        }
        if (audioManager.mode == AudioManager.MODE_IN_COMMUNICATION) {
            audioManager.mode = AudioManager.MODE_NORMAL
        }
    }

    // ---- 音声出力先（スピーカー / Bluetooth / 有線）----

    private fun onSpeakerClicked() {
        if (!joined || leaving) return
        speakerOn = !speakerOn
        if (speakerOn) {
            // 自分でスピーカーを選んだら Bluetooth 系の警告は役目終了。
            clearLocalMessage(MSG_BLUETOOTH)
            clearLocalMessage(MSG_AUDIO_ROUTE)
        }
        applyAudioRoute()
        updateButtons()
    }

    /** 現在の出力先表示。実際のデバイス有無と合わせて出す。 */
    private fun audioRouteLabel(): String = when {
        speakerOn -> "スピーカー"
        cachedHasBluetooth -> "Bluetoothイヤホン"
        cachedHasWired -> "有線イヤホン"
        else -> "イヤホン（未接続）"
    }

    private fun isHeadsetType(type: Int): Boolean =
        type == AudioDeviceInfo.TYPE_BLUETOOTH_SCO ||
            type == AudioDeviceInfo.TYPE_WIRED_HEADSET ||
            type == AudioDeviceInfo.TYPE_WIRED_HEADPHONES ||
            type == AudioDeviceInfo.TYPE_USB_HEADSET ||
            // TYPE_BLE_HEADSET は API 31+ の定数（値の比較だけなら旧端末でも安全）
            type == AudioDeviceInfo.TYPE_BLE_HEADSET

    private fun outputDevices(): Array<AudioDeviceInfo> = try {
        getSystemService(AudioManager::class.java)
            .getDevices(AudioManager.GET_DEVICES_OUTPUTS)
    } catch (e: Exception) {
        emptyArray()
    }

    private fun hasHeadsetDevice(): Boolean =
        outputDevices().any { isHeadsetType(it.type) }

    private fun hasBluetoothScoDevice(): Boolean = outputDevices().any {
        it.type == AudioDeviceInfo.TYPE_BLUETOOTH_SCO ||
            it.type == AudioDeviceInfo.TYPE_BLE_HEADSET
    }

    private fun hasWiredHeadsetDevice(): Boolean = outputDevices().any {
        it.type == AudioDeviceInfo.TYPE_WIRED_HEADSET ||
            it.type == AudioDeviceInfo.TYPE_WIRED_HEADPHONES ||
            it.type == AudioDeviceInfo.TYPE_USB_HEADSET
    }

    /**
     * speakerOn に合わせて AudioManager の経路を切り替える。
     * Android 12+ は setCommunicationDevice、Android 9〜11 は
     * isSpeakerphoneOn + Bluetooth SCO の旧APIを使う。
     * Bluetooth利用に許可が要る端末では、ここで許可を求めて
     * 許可後に再適用する（それまではスピーカーのまま）。
     */
    private fun applyAudioRoute() {
        if (!audioActive) return
        val audioManager = getSystemService(AudioManager::class.java)
        audioManager.mode = AudioManager.MODE_IN_COMMUNICATION
        cachedHasBluetooth = hasBluetoothScoDevice()
        cachedHasWired = hasWiredHeadsetDevice()
        val wantBluetooth = !speakerOn && cachedHasBluetooth
        if (wantBluetooth &&
            Build.VERSION.SDK_INT >= Build.VERSION_CODES.S &&
            checkSelfPermission(Manifest.permission.BLUETOOTH_CONNECT) !=
            PackageManager.PERMISSION_GRANTED
        ) {
            pendingBluetoothRoute = true
            requestPermissions(
                arrayOf(Manifest.permission.BLUETOOTH_CONNECT),
                REQ_BLUETOOTH_PERMISSION
            )
            // 許可が下りるまでは聞こえる方（スピーカー）にしておく。
            @Suppress("DEPRECATION")
            audioManager.isSpeakerphoneOn = true
            return
        }
        try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                // API 31+: 通信デバイスを明示指定するのが正規の方法。
                val targetType = when {
                    speakerOn -> AudioDeviceInfo.TYPE_BUILTIN_SPEAKER
                    wantBluetooth -> null // Bluetooth系は実デバイスから選ぶ
                    hasWiredHeadsetDevice() -> null
                    else -> AudioDeviceInfo.TYPE_BUILTIN_SPEAKER
                }
                val device = audioManager.availableCommunicationDevices.firstOrNull {
                    if (targetType != null) {
                        it.type == targetType
                    } else if (wantBluetooth) {
                        it.type == AudioDeviceInfo.TYPE_BLUETOOTH_SCO ||
                            it.type == AudioDeviceInfo.TYPE_BLE_HEADSET
                    } else {
                        it.type == AudioDeviceInfo.TYPE_WIRED_HEADSET ||
                            it.type == AudioDeviceInfo.TYPE_WIRED_HEADPHONES ||
                            it.type == AudioDeviceInfo.TYPE_USB_HEADSET
                    }
                }
                if (device != null) {
                    audioManager.setCommunicationDevice(device)
                } else {
                    audioManager.clearCommunicationDevice()
                }
                // 旧API側も合わせておく（機種差の吸収）。
                @Suppress("DEPRECATION")
                audioManager.isSpeakerphoneOn = speakerOn
                if (wantBluetooth) {
                    @Suppress("DEPRECATION")
                    audioManager.startBluetoothSco()
                    @Suppress("DEPRECATION")
                    audioManager.isBluetoothScoOn = true
                } else {
                    @Suppress("DEPRECATION")
                    audioManager.stopBluetoothSco()
                    @Suppress("DEPRECATION")
                    audioManager.isBluetoothScoOn = false
                }
            } else {
                // Android 9〜11: スピーカーフォンと SCO の組み合わせ。
                if (wantBluetooth) {
                    @Suppress("DEPRECATION")
                    audioManager.isSpeakerphoneOn = false
                    @Suppress("DEPRECATION")
                    audioManager.startBluetoothSco()
                    @Suppress("DEPRECATION")
                    audioManager.isBluetoothScoOn = true
                } else {
                    @Suppress("DEPRECATION")
                    audioManager.stopBluetoothSco()
                    @Suppress("DEPRECATION")
                    audioManager.isBluetoothScoOn = false
                    // 有線イヤホン選択時はスピーカーを切れば自動でそちらへ。
                    // イヤホンが無いのに speakerOn=false ならスピーカーへ逃がす。
                    @Suppress("DEPRECATION")
                    audioManager.isSpeakerphoneOn =
                        speakerOn || !hasWiredHeadsetDevice()
                }
            }
            // 経路が張れたら前回の切替失敗表示は消す。Bluetooth へ
            // 張れた場合は接続失敗・許可不足の警告も役目終了
            // （SCO の実接続失敗は scoReceiver が改めて出す）。
            clearLocalMessage(MSG_AUDIO_ROUTE)
            if (wantBluetooth) {
                clearLocalMessage(MSG_BLUETOOTH)
            }
        } catch (e: Exception) {
            // 経路切替に失敗しても通話自体は続ける。聞こえる方へ戻す。
            try {
                @Suppress("DEPRECATION")
                audioManager.isSpeakerphoneOn = true
            } catch (e2: Exception) {
                // ここまで失敗したら表示だけ出す
            }
            speakerOn = true
            showLocalMessage(
                MSG_AUDIO_ROUTE,
                "⚠ 音声の出力先を切り替えられませんでした。スピーカーで再生します"
            )
        }
    }

    private fun isCurrentGeneration(generation: Int): Boolean =
        audioGeneration.get() == generation

    /** マイク 48kHz モノラル PCM16 を 20ms 単位で Rust へ送る。 */
    private fun micLoop(generation: Int) {
        val minBuffer = AudioRecord.getMinBufferSize(
            SAMPLE_RATE,
            AudioFormat.CHANNEL_IN_MONO,
            AudioFormat.ENCODING_PCM_16BIT
        )
        if (minBuffer <= 0) {
            if (isCurrentGeneration(generation)) {
                runOnUiThread {
                    showLocalMessage(
                        MSG_MIC,
                        "⚠ マイクを初期化できません。設定 > アプリ > Kotori Call > 権限 > マイク を確認してね",
                        opensSettings = true
                    )
                    toast("マイクを初期化できません")
                }
            }
            return
        }
        val recorder = try {
            AudioRecord.Builder()
                .setAudioSource(MediaRecorder.AudioSource.VOICE_COMMUNICATION)
                .setAudioFormat(
                    AudioFormat.Builder()
                        .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                        .setSampleRate(SAMPLE_RATE)
                        .setChannelMask(AudioFormat.CHANNEL_IN_MONO)
                        .build()
                )
                .setBufferSizeInBytes(max(minBuffer, FRAME_SAMPLES * 2 * 4))
                .build()
        } catch (e: Exception) {
            if (isCurrentGeneration(generation)) {
                runOnUiThread {
                    showLocalMessage(
                        MSG_MIC,
                        "⚠ マイクを初期化できません。設定 > アプリ > Kotori Call > 権限 > マイク を確認してね",
                        opensSettings = true
                    )
                    toast("マイクを初期化できません")
                }
            }
            return
        }
        if (recorder.state != AudioRecord.STATE_INITIALIZED) {
            recorder.release()
            if (isCurrentGeneration(generation)) {
                runOnUiThread {
                    showLocalMessage(MSG_MIC, "⚠ マイクを初期化できません（48kHz非対応の可能性）")
                    toast("マイクを初期化できません")
                }
            }
            return
        }
        try {
            try {
                recorder.startRecording()
            } catch (e: Exception) {
                // 通話中にマイクが使えなくなったことを無言にしない。
                reportMicFailure(generation)
                return
            }
            val buffer = ShortArray(FRAME_SAMPLES)
            while (isCurrentGeneration(generation)) {
                val read = recorder.read(buffer, 0, buffer.size, AudioRecord.READ_BLOCKING)
                // 読み取りで待っている間に退出・再入室していたら捨てる。
                if (!isCurrentGeneration(generation)) break
                if (read > 0 && !muted) {
                    NativeBridge.sendAudioPcm(
                        if (read == buffer.size) buffer else buffer.copyOf(read)
                    )
                } else if (read < 0) {
                    reportMicFailure(generation)
                    break
                }
            }
        } catch (e: Exception) {
            // 退出時の停止などで起きうる。ステータス表示側で状態は分かる
        } finally {
            try {
                recorder.stop()
            } catch (e: Exception) {
                // 既に止まっている場合
            }
            recorder.release()
        }
    }

    /** 通話中にマイクが使えなくなったことを案内する（現行世代のみ）。 */
    private fun reportMicFailure(generation: Int) {
        if (!isCurrentGeneration(generation)) return
        runOnUiThread {
            // UIへ渡る間に退出・再入室していたら古い警告を出さない。
            if (!isCurrentGeneration(generation)) return@runOnUiThread
            showLocalMessage(
                MSG_MIC,
                "⚠ マイクを使えなくなりました。ここをタップして設定 > アプリ > Kotori Call > 権限 > マイク を確認して、一度退出して入り直してね",
                opensSettings = true
            )
            toast("マイクを使えなくなりました")
        }
    }

    /** 再生が使えないことを案内する（無言で無音にしない）。 */
    private fun reportPlaybackFailure(generation: Int) {
        if (!isCurrentGeneration(generation)) return
        runOnUiThread {
            showLocalMessage(
                MSG_PLAYBACK,
                "⚠ 相手の声を再生できません（スピーカー／音声出力の問題）。" +
                    "音量と出力先を確認して、一度退出して入り直してね"
            )
            toast("相手の声を再生できません")
        }
    }

    /** Rust から再生用PCMを取り出して 48kHz モノラルで鳴らす。 */
    private fun playbackLoop(generation: Int) {
        val minBuffer = AudioTrack.getMinBufferSize(
            SAMPLE_RATE,
            AudioFormat.CHANNEL_OUT_MONO,
            AudioFormat.ENCODING_PCM_16BIT
        )
        if (minBuffer <= 0) {
            reportPlaybackFailure(generation)
            return
        }
        val track = try {
            AudioTrack.Builder()
                .setAudioAttributes(
                    AudioAttributes.Builder()
                        .setUsage(AudioAttributes.USAGE_VOICE_COMMUNICATION)
                        .setContentType(AudioAttributes.CONTENT_TYPE_SPEECH)
                        .build()
                )
                .setAudioFormat(
                    AudioFormat.Builder()
                        .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                        .setSampleRate(SAMPLE_RATE)
                        .setChannelMask(AudioFormat.CHANNEL_OUT_MONO)
                        .build()
                )
                .setBufferSizeInBytes(max(minBuffer, FRAME_SAMPLES * 2 * 4))
                .setTransferMode(AudioTrack.MODE_STREAM)
                .build()
        } catch (e: Exception) {
            reportPlaybackFailure(generation)
            return
        }
        if (track.state != AudioTrack.STATE_INITIALIZED) {
            track.release()
            reportPlaybackFailure(generation)
            return
        }
        try {
            track.play()
            // 全体音量スライダーの値を AudioTrack へ反映する。
            // 変わった時だけ setVolume する（毎回呼ぶ必要はない）。
            var appliedVolume = -1f
            while (isCurrentGeneration(generation)) {
                if (playbackVolume != appliedVolume) {
                    appliedVolume = playbackVolume
                    track.setVolume(appliedVolume)
                }
                val pcm = NativeBridge.pollAudioPcm() ?: ShortArray(0)
                if (pcm.isEmpty()) {
                    Thread.sleep(10)
                } else {
                    val written =
                        track.write(pcm, 0, pcm.size, AudioTrack.WRITE_BLOCKING)
                    if (written < 0) {
                        reportPlaybackFailure(generation)
                        break
                    }
                }
            }
        } catch (e: Exception) {
            // 退出時の停止などで起きうる。現行世代のまま死んだら案内する
            reportPlaybackFailure(generation)
        } finally {
            try {
                track.stop()
            } catch (e: Exception) {
                // 既に止まっている場合
            }
            track.release()
        }
    }

    /** TailscaleのIP（100.64.0.0/10）が付いていれば返す。無ければnull。 */
    private fun tailscaleIp(): String? {
        return try {
            val interfaces = NetworkInterface.getNetworkInterfaces() ?: return null
            for (iface in interfaces) {
                if (!iface.isUp || iface.isLoopback) continue
                for (addr in iface.inetAddresses) {
                    if (addr is Inet4Address && isTailscaleIp(addr.address)) {
                        return addr.hostAddress
                    }
                }
            }
            null
        } catch (e: Exception) {
            null
        }
    }

    private fun refreshTailscaleUi() {
        val ip = tailscaleIp()
        if (ip != null) {
            tailscaleButton.visibility = View.GONE
        }
        tailscaleLabel.text = if (ip != null) {
            "✅ Tailscale接続済み: $ip（予備方式）"
        } else {
            "通常は上の「部屋を作る」だけでOK（ログイン・メール・ポート開放すべて不要）。" +
                "Tailscaleは全員がログインして同じtailnetに入る場合だけの予備方式だよ。" +
                "友達がログインできないなら使わないでね"
        }
    }

    /** Tailscale の Playストアページを開く。ストアアプリが無ければブラウザで開く。 */
    private fun openTailscaleInstall() {
        try {
            startActivity(
                Intent(Intent.ACTION_VIEW, Uri.parse("market://details?id=com.tailscale.ipn"))
            )
        } catch (e: ActivityNotFoundException) {
            try {
                startActivity(
                    Intent(
                        Intent.ACTION_VIEW,
                        Uri.parse(
                            "https://play.google.com/store/apps/details?id=com.tailscale.ipn"
                        )
                    )
                )
            } catch (e2: ActivityNotFoundException) {
                toast("Playストアを開けませんでした")
            }
        }
    }

    companion object {
        // プロセス単位の通話状態（Activity再生成で引き取る）。
        @Volatile private var stateJoined = false
        @Volatile private var stateJoining = false
        @Volatile private var stateLeaving = false
        @Volatile private var stateMuted = false
        @Volatile private var stateAudioActive = false
        @Volatile private var stateJoinCancelRequested = false
        private val stateAudioGeneration = AtomicInteger(0)
        @Volatile private var savedServer = ""
        @Volatile private var savedRoom = ""
        @Volatile private var savedName = ""
        @Volatile private var audioOwner: WeakReference<MainActivity>? = null
        // 以下も再生成で失うと操作不能・古い表示・誤通知につながるため
        // プロセス単位で保持する。
        @Volatile private var stateKnownPeers: List<String>? = null
        // ズーム状態も再生成で失わない（通話は companion で引き継がれるため）
        @Volatile private var stateRemoteScale = 1f
        @Volatile private var stateRemoteTransX = 0f
        @Volatile private var stateRemoteTransY = 0f
        @Volatile private var stateLastVideoEpoch: Long = -1L
        @Volatile private var statePlaybackVolume = 1f
        @Volatile private var stateVolumeLoaded = false
        @Volatile private var statePendingRestoreServer: String? = null
        @Volatile private var statePendingRestoreCode: String? = null
        @Volatile private var statePendingRestoreLabel: String? = null
        @Volatile private var statePendingCreate = false
        @Volatile private var stateNotificationPermissionAsked = false
        @Volatile private var stateSpeakerOn = true
        @Volatile private var statePendingBluetoothRoute = false
        @Volatile private var stateScoWasConnected = false
        @Volatile private var stateCachedHasBluetooth = false
        @Volatile private var stateCachedHasWired = false
        @Volatile private var stateShareConsentPending = false
        @Volatile private var stateShareStopPending = false
        @Volatile private var stateShareStartDeadlineMs = 0L
        /** ローカル案内の実体（カテゴリ・文面・設定リンク有無）。 */
        @Volatile private var stateLocalMessageCategory = ""
        @Volatile private var stateLocalMessageText = ""
        @Volatile private var stateLocalMessageOpensSettings = false
        /** 入退室通知の直近1件。 */
        @Volatile private var stateNoticeText = ""

        // ローカル案内のカテゴリ（復旧したものだけ消すための識別子）。
        private const val MSG_FOREGROUND = "foreground"
        private const val MSG_SHARE = "share"
        private const val MSG_BLUETOOTH = "bluetooth"
        private const val MSG_AUDIO_ROUTE = "audio-route"
        private const val MSG_MIC = "mic"
        private const val MSG_NOTIFY = "notify"
        private const val MSG_PLAYBACK = "playback"
        private const val MSG_JOIN = "join"
        private const val MSG_NAME = "name"
        private const val MSG_GENERIC = "generic"

        // 再生成時にフレームワークが入力状態を復元するための固定ID。
        // 生成のたびに変わる ID では状態が一致せず復元されない。
        private const val ID_SERVER_INPUT = 1001
        private const val ID_ROOM_INPUT = 1002
        private const val ID_NAME_INPUT = 1003
        private const val ID_CHAT_INPUT = 1004
        private const val ID_VOLUME_SEEK_BAR = 1005

        /** ログイン不要モードの公開ブローカー（kotori-protocol と同じ値）。 */
        const val PUBLIC_SIGNALING_URL = "mqtts://broker.emqx.io:8084/mqtt"

        /** 100.64.0.0/10（Tailscaleのアドレス範囲）かどうか。 */
        fun isTailscaleIp(bytes: ByteArray): Boolean {
            if (bytes.size != 4) return false
            val first = bytes[0].toInt() and 0xFF
            val second = bytes[1].toInt() and 0xFF
            return first == 100 && second in 64..127
        }

        private const val REQ_CALL_PERMISSIONS = 1
        private const val REQ_CAPTURE = 2
        private const val REQ_BLUETOOTH_PERMISSION = 3
        private const val SHARE_START_TIMEOUT_MS = 10_000L
        private const val SAMPLE_RATE = 48_000
        private const val FRAME_SAMPLES = 960 // 20ms
        private const val UI_TICK_MS = 50L
        private const val REMOTE_MIN_SCALE = 1f
        private const val REMOTE_MAX_SCALE = 5f
        private const val PREFS_NAME = "kotori-call"
        private const val PREF_VOLUME = "playbackVolume"
    }
}
