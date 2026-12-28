//! Kotori Call クライアント共通層（Windows / Android 共通）。
//!
//! - シグナリングサーバーへ WebSocket 接続し、部屋へ入る
//! - 参加者全員と WebRTC P2P mesh でつながる（後から入った側が offer）
//! - 音声は Opus 48kHz モノラル 32kbps、画面は H.264 最大60fps
//!
//! UI 側は [`CallHandle`] へ PCM / BGRA フレームを渡し、
//! [`CallEvent`] で相手の音声・画面・参加者変化を受け取るだけ。

pub mod ice;
pub mod media;
pub mod mqtt_signaling;

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kotori_core::session::{CallSession, OfferRule, SessionAction};
use kotori_core::{DeviceTier, ScreenShareProfile, SpeakingDetector};
use kotori_protocol::{
    validate_chat_text, ClientMessage, PeerId, PeerInfo, ServerMessage, SignalPayload,
    MAX_PEERS_PER_ROOM,
};
use media::{FramePacer, H264Depacketizer, H264Encoder, OpusDecoder, OpusEncoder};
use tokio::sync::{mpsc, oneshot};
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::{MediaEngine, MIME_TYPE_H264, MIME_TYPE_OPUS};
use webrtc::api::APIBuilder;
use webrtc::ice_transport::ice_candidate::RTCIceCandidateInit;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::interceptor::registry::Registry;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::rtp_transceiver::rtp_codec::{
    RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType,
};
use webrtc::rtp_transceiver::RTCPFeedback;
use webrtc::track::track_local::track_local_static_sample::TrackLocalStaticSample;
use webrtc::track::track_local::TrackLocal;

pub use kotori_core::ScreenShareProfile as ShareProfile;

/// 接続設定。ICE サーバー既定は STUN + TURN 中継（直接つながらない
/// NAT 同士でも通話できるよう、TURN を最後の手段として含める）。
#[derive(Debug, Clone)]
pub struct CallConfig {
    pub ice_servers: Vec<ice::IceServer>,
    pub tier: DeviceTier,
}

impl Default for CallConfig {
    fn default() -> Self {
        Self {
            ice_servers: ice::default_ice_servers(),
            tier: DeviceTier::Modest,
        }
    }
}

/// UI へ通知する出来事。
#[derive(Debug)]
pub enum CallEvent {
    Joined {
        peer_id: PeerId,
        peers: Vec<PeerInfo>,
    },
    PeerJoined(PeerInfo),
    PeerLeft(PeerId),
    PeerState(PeerInfo),
    /// 相手の音声（48kHz モノラル PCM、20ms分）。
    RemoteAudio {
        from: PeerId,
        pcm: Vec<i16>,
    },
    /// 相手の画面（H.264 Annex B、1フレーム分）。
    RemoteVideo {
        from: PeerId,
        annexb: Vec<u8>,
    },
    PeerConnected(PeerId),
    /// 自分のマイク入力から判定した発話状態（ミュート中は常に false）。
    SelfSpeaking(bool),
    /// 自分のマイク音量 0.0〜1.0（音量メーター用、約10回/秒、ミュート中は0）。
    SelfLevel(f32),
    /// 相手から届いた音声から判定した発話状態。
    PeerSpeaking {
        peer_id: PeerId,
        speaking: bool,
    },
    /// 相手からのチャット（リアクション絵文字もこれで届く）。
    Chat {
        peer_id: PeerId,
        display_name: String,
        text: String,
    },
    /// 自分のチャットを輸送キューへ渡せた（自分のログ表示はここで）。
    /// `send_chat` の true はコマンドキュー投入時点なので、再接続中や
    /// 輸送キュー満杯の間はまだ届いていない。ここが来る前に退出・
    /// 切断したら、そのチャットは送られていない。
    ChatSent(String),
    Error(String),
    /// シグナリングが切れた。自動で再接続を試みる（attempt回目、delay秒後）。
    Reconnecting {
        attempt: u32,
        delay_secs: u64,
    },
    /// 終了理由（満員で追い出された等）。意図的な退出・通常切断は None。
    Disconnected(Option<String>),
}

/// コマンドキューの上限。音声20msフレーム換算で約1秒分。
/// 溢れたメディアは古い滞留を送るより落とす方が通話として正しい。
const COMMAND_CAPACITY: usize = 64;
/// イベントキューの上限（UI が詰まってもメモリを食い潰さない）。
const EVENT_CAPACITY: usize = 256;
/// 1回に受け付ける PCM の上限（48kHz で0.5秒分。超えたら新しい方を残す）。
const MAX_PCM_SAMPLES: usize = 48_000 / 2;
/// PCM バッファの上限（20ms×10フレーム＝200ms。超えたら古い方を捨てる）。
const MAX_PCM_BUFFER_SAMPLES: usize = media::OPUS_FRAME_SAMPLES * 10;
/// 画面フレームの寸法上限（8K）。
const MAX_SCREEN_PIXELS: u64 = 7680 * 4320;
/// 共有中に新しいフレームが来ない（静止画面）とき、保持フレームを
/// 再送する間隔。受信側が「映像が止まった」と誤判定しないためと、
/// 後から入った相手へキーフレームを届けるため（1〜2秒間隔）。
const SCREEN_KEEPALIVE_INTERVAL: Duration = Duration::from_millis(1_200);

enum Command {
    SetMuted(bool),
    SetSharing(bool, ScreenShareProfile),
    /// 世代を進めずにキーフレーム再送を要求する（後入り者・fps変更用）。
    /// 保持フレームを無効化しないので静止画面でも届く。
    RequestKeyframe(ScreenShareProfile),
    AudioPcm {
        pcm: Vec<i16>,
        generation: u64,
    },
    ScreenBgra {
        // 保持フレーム再送用に参照共有する（毎フレームのコピーを避ける）。
        data: Arc<Vec<u8>>,
        width: u32,
        height: u32,
        generation: u64,
    },
    /// 検証済みチャット本文。
    Chat(String),
    Leave,
}

/// ミュート／共有停止をキュー越しでも即効かせるための共有ゲート。
///
/// コマンドキューに音声が滞留していても、`set_muted` はまずここを
/// 更新して世代を進める。滞留中の旧世代の音声は、処理時点で
/// 世代不一致として捨てられるので、ミュート後に古い音声が送られない。
/// 制御コマンド自体がキュー溢れで落ちても、actor がこの状態へ同期する。
struct MediaGate {
    muted: AtomicBool,
    sharing: AtomicBool,
    leave: AtomicBool,
    audio_generation: AtomicU64,
    screen_generation: AtomicU64,
    sharing_profile: Mutex<ScreenShareProfile>,
}

impl MediaGate {
    /// この世代の画面フレームをまだ送ってよいか。共有停止→即再開では
    /// 世代が進むので、停止前の保持フレーム・滞留フレームはここで落ちる。
    fn screen_frame_current(&self, generation: u64) -> bool {
        self.sharing.load(Ordering::SeqCst)
            && self.screen_generation.load(Ordering::SeqCst) == generation
    }

    fn new(profile: ScreenShareProfile) -> Self {
        Self {
            muted: AtomicBool::new(false),
            sharing: AtomicBool::new(false),
            leave: AtomicBool::new(false),
            audio_generation: AtomicU64::new(0),
            screen_generation: AtomicU64::new(0),
            sharing_profile: Mutex::new(profile),
        }
    }
}

/// 通話中の操作ハンドル。イベントは `events` から受け取る。
pub struct CallHandle {
    cmd: mpsc::Sender<Command>,
    gate: Arc<MediaGate>,
    pub events: mpsc::Receiver<CallEvent>,
    pub peer_id: PeerId,
    pub peers: Vec<PeerInfo>,
}

impl CallHandle {
    pub fn set_muted(&self, muted: bool) {
        // 先にゲートを閉じて世代を進める（滞留音声を無効化）。
        self.gate.muted.store(muted, Ordering::SeqCst);
        self.gate.audio_generation.fetch_add(1, Ordering::SeqCst);
        let _ = self.cmd.try_send(Command::SetMuted(muted));
    }

    pub fn set_sharing(&self, sharing: bool, profile: ScreenShareProfile) {
        self.gate.sharing.store(sharing, Ordering::SeqCst);
        self.gate.screen_generation.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut slot) = self.gate.sharing_profile.lock() {
            *slot = profile;
        }
        let _ = self.cmd.try_send(Command::SetSharing(sharing, profile));
    }

    /// 共有世代を進めずに、保持フレームのキーフレーム再送を要求する。
    /// 後入り者への送り直し・fps/プロファイル変更用。`set_sharing(true)` は
    /// 開始・モニタ切替（保持フレーム破棄）専用。
    pub fn request_keyframe(&self, profile: ScreenShareProfile) {
        if let Ok(mut slot) = self.gate.sharing_profile.lock() {
            *slot = profile;
        }
        let _ = self.cmd.try_send(Command::RequestKeyframe(profile));
    }

    /// マイク PCM（48kHz モノラル）を渡す。20ms 単位に切って送る。
    /// ミュート中・キュー満杯のときは送らずに落とす。
    pub fn send_audio_pcm(&self, mut pcm: Vec<i16>) {
        if self.gate.muted.load(Ordering::SeqCst) {
            return;
        }
        if pcm.len() > MAX_PCM_SAMPLES {
            pcm.drain(..pcm.len() - MAX_PCM_SAMPLES);
        }
        let generation = self.gate.audio_generation.load(Ordering::SeqCst);
        let _ = self.cmd.try_send(Command::AudioPcm { pcm, generation });
    }

    /// 画面フレーム（BGRA）を渡す。60fps 上限で間引かれる。
    /// 共有停止中・寸法不正・キュー満杯のときは落とす。
    pub fn send_screen_bgra(&self, data: Vec<u8>, width: u32, height: u32) {
        if !self.gate.sharing.load(Ordering::SeqCst) {
            return;
        }
        let pixels = width as u64 * height as u64;
        if pixels == 0
            || pixels > MAX_SCREEN_PIXELS
            || (data.len() as u64) < pixels * 4
            || data.len() as u64 > MAX_SCREEN_PIXELS * 4
        {
            return;
        }
        let generation = self.gate.screen_generation.load(Ordering::SeqCst);
        let _ = self.cmd.try_send(Command::ScreenBgra {
            data: Arc::new(data),
            width,
            height,
            generation,
        });
    }

    /// チャット（リアクション絵文字含む）を同じ部屋の全員へ送る。
    /// 本文を検証し、コマンドキューへ積めたら true。空・200文字超え・
    /// キュー満杯は false（UI は false の時、入力を残すこと）。
    /// 自分のログ表示は [`CallEvent::ChatSent`]（輸送キューへ渡せた時）
    /// に回すこと。再接続中・入室確定前に送った分は actor が保持し、
    /// 入室後に送る。
    pub fn send_chat(&self, text: &str) -> bool {
        let Some(text) = validate_chat_text(text) else {
            return false;
        };
        self.cmd.try_send(Command::Chat(text)).is_ok()
    }

    pub fn leave(&self) {
        self.gate.leave.store(true, Ordering::SeqCst);
        let _ = self.cmd.try_send(Command::Leave);
    }
}

/// 部屋に入る。`server_url` は次のどちらか:
/// - `mqtts://broker.emqx.io:8084/mqtt` … ログイン不要モード（公開ブローカー）
/// - `ws://host:8080/ws` … 自前/LAN/Tailscale のシグナリングサーバー
pub async fn join_room(
    server_url: &str,
    room_code: &str,
    display_name: &str,
    config: CallConfig,
) -> Result<CallHandle, String> {
    let join_msg = CallSession::join_message(room_code, display_name).map_err(|e| e.to_string())?;
    let (cmd_tx, cmd_rx) = mpsc::channel(COMMAND_CAPACITY);
    let (event_tx, event_rx) = mpsc::channel(EVENT_CAPACITY);
    let gate = Arc::new(MediaGate::new(config.tier.initial_profile()));
    let (joined_tx, joined_rx) = oneshot::channel();
    tokio::spawn(run_actor(
        server_url.to_string(),
        join_msg,
        config,
        cmd_rx,
        event_tx,
        joined_tx,
        gate.clone(),
    ));
    let joined = tokio::time::timeout(Duration::from_secs(20), joined_rx).await;
    if joined.is_err() {
        // タイムアウト後に接続が成立して一瞬入室する幽霊を防ぐ。
        gate.leave.store(true, Ordering::SeqCst);
    }
    let (peer_id, peers) = joined
        .map_err(|_| "入室がタイムアウトしました".to_string())?
        .map_err(|_| "接続が切れました".to_string())??;
    Ok(CallHandle {
        cmd: cmd_tx,
        gate,
        events: event_rx,
        peer_id,
        peers,
    })
}

struct PeerConn {
    pc: Arc<RTCPeerConnection>,
    audio_track: Arc<TrackLocalStaticSample>,
    video_track: Arc<TrackLocalStaticSample>,
    remote_set: bool,
    pending_ice: Vec<RTCIceCandidateInit>,
    write_error_reported: bool,
    /// こちらが offer 側か（ICE restart は offer 側だけが行う）。
    is_offerer: bool,
    restart_attempts: u32,
    last_restart_at: Option<Instant>,
    /// ICE/PC が Disconnected になった時刻（半開き検出用）。
    disconnected_since: Option<Instant>,
    /// ICE restart が必要（Failed 通知済み）。
    restart_due: bool,
}

/// PeerConnection のコールバックからメインループへの通知口。
#[derive(Clone)]
struct PeerNotify {
    ice_failed: mpsc::Sender<PeerId>,
    connected: mpsc::Sender<PeerId>,
    disconnected: mpsc::Sender<PeerId>,
    /// 相手から PLI/FIR（キーフレーム要求）を受けた通知。
    keyframe_requested: mpsc::Sender<PeerId>,
}

/// PCM バッファへ上限付きで積む。超えたら古いサンプルを捨てる
/// （滞留した古い音声を後から送らない）。
fn push_pcm_capped(buffer: &mut Vec<i16>, pcm: &[i16]) {
    buffer.extend_from_slice(pcm);
    if buffer.len() > MAX_PCM_BUFFER_SAMPLES {
        let excess = buffer.len() - MAX_PCM_BUFFER_SAMPLES;
        buffer.drain(..excess);
    }
}

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// 入室済み後の room_full を再試行する上限。満員部屋で瞬断すると
/// 自分の残像 presence（will 未発火・retained ts 90秒以内）が他人として
/// 数えられ満員判定になるため、残像が消えるまで待って入り直す。
const ROOM_FULL_RETRY_WINDOW: Duration = Duration::from_secs(150);

fn room_full_should_retry(ever_joined: bool, since_first: Option<Duration>) -> bool {
    ever_joined
        && since_first
            .map(|d| d < ROOM_FULL_RETRY_WINDOW)
            .unwrap_or(true)
}

/// サーバー／輸送からの Error の扱い。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ErrorDisposition {
    /// 入室済み後の満員判定。自分の残像 presence が原因のことがあるので、
    /// 残像が消えるまで再接続で待つ（エラー表示は Reconnecting に任せる）。
    RetryRoomFull,
    /// 入室前（join_room 待ち）のエラー。入室失敗として理由を返す。
    RejectJoin,
    /// 入室済み後の満員確定。理由を Disconnected に載せて終了する
    /// （「切断しました」で上書きされないようにするため）。
    Terminal,
    /// その他の入室後エラー。表示だけして、輸送の切断→再接続に任せる。
    ShowOnly,
}

fn error_disposition(
    code: &str,
    join_pending: bool,
    ever_joined: bool,
    room_full_elapsed: Option<Duration>,
) -> ErrorDisposition {
    if code == "room_full"
        && !join_pending
        && room_full_should_retry(ever_joined, room_full_elapsed)
    {
        ErrorDisposition::RetryRoomFull
    } else if join_pending {
        ErrorDisposition::RejectJoin
    } else if code == "room_full" {
        ErrorDisposition::Terminal
    } else {
        ErrorDisposition::ShowOnly
    }
}

/// 再接続中・入室確定前に送られたチャットの保持上限。
/// 超えたら古い方を捨てる（最新の発言・リアクションを優先）。
const MAX_PENDING_CHATS: usize = 32;

/// 保持上限を超えたら古い方を捨てる。捨てたら true
/// （呼び側が「送れなかった」と知らせるため）。
fn push_pending_chat(pending: &mut VecDeque<String>, text: String) -> bool {
    let dropped_oldest = pending.len() >= MAX_PENDING_CHATS;
    if dropped_oldest {
        pending.pop_front();
    }
    pending.push_back(text);
    dropped_oldest
}

/// チャット送信のバースト上限（通）。受信側（kotori-core の
/// チャット受信レート制限）と同じ値に揃える。
const CHAT_SEND_BURST: u64 = 8;
/// チャット送信トークン1通分の回復時間。受信側と同じ400ms。
const CHAT_SEND_REFILL: Duration = Duration::from_millis(400);

/// チャット送信ペーシング用のトークンバケット。容量
/// [`CHAT_SEND_BURST`] 通、[`CHAT_SEND_REFILL`] で1通分回復する。
/// 再接続中の保留分やリアクション連打を一斉に流すと、受信側の
/// レート制限（同じバースト8通＋400ms回復）で9通目以降が表示されず
/// 消えてしまうため、送信側でも同じペースに均す。残量は受信側と
/// 同じく「マイクロ秒換算の残り時間」として整数で持つ
/// （1通 = 400_000、満タン = 3_200_000）。
#[derive(Debug)]
struct ChatSendPacer {
    /// 残りトークン量（マイクロ秒換算）。
    credit_us: u64,
    updated_at: Instant,
}

impl ChatSendPacer {
    fn new(now: Instant) -> Self {
        Self {
            credit_us: CHAT_SEND_BURST * CHAT_SEND_REFILL.as_micros() as u64,
            updated_at: now,
        }
    }

    /// 経過時間分を回復させ、1通分以上の残量があるか返す（消費はしない）。
    /// 輸送キュー満杯で送れなかった時にトークンだけ減らさないため、
    /// 消費は実際に送れた後の [`ChatSendPacer::consume`] で行う。
    fn has_token(&mut self, now: Instant) -> bool {
        let cost = CHAT_SEND_REFILL.as_micros() as u64;
        let capacity = CHAT_SEND_BURST * cost;
        // 時計が巻き戻ることはないが、duration_since の panic を避ける。
        let elapsed_us = now
            .checked_duration_since(self.updated_at)
            .map(|d| d.as_micros().min(u64::MAX as u128) as u64)
            .unwrap_or(0);
        self.credit_us = self.credit_us.saturating_add(elapsed_us).min(capacity);
        self.updated_at = now;
        self.credit_us >= cost
    }

    /// 1通分を消費する。[`ChatSendPacer::has_token`] が true の後に呼ぶこと。
    fn consume(&mut self) {
        self.credit_us = self
            .credit_us
            .saturating_sub(CHAT_SEND_REFILL.as_micros() as u64);
    }
}

/// 保留チャットを送信ペーシング（バースト8通＋400msで1通回復）の
/// 範囲で輸送キューへ渡す。渡せた分だけ [`CallEvent::ChatSent`] を
/// 出す。ペーシング待ち・輸送キュー満杯・切断中は残りを保持し、
/// tick／再入室時に送り直す（黙って落とさない）。
fn flush_pending_chats(
    pending: &mut VecDeque<String>,
    pacer: &mut ChatSendPacer,
    out_tx: &mpsc::Sender<ClientMessage>,
    events: &mpsc::Sender<CallEvent>,
    now: Instant,
) {
    while let Some(text) = pending.front() {
        if !pacer.has_token(now) {
            break;
        }
        match out_tx.try_send(ClientMessage::Chat { text: text.clone() }) {
            Ok(()) => {
                pacer.consume();
                let text = pending.pop_front().unwrap();
                let _ = events.try_send(CallEvent::ChatSent(text));
            }
            Err(_) => break,
        }
    }
}

/// 保留上限で古いチャットを捨てたことを UI へ知らせる。
fn report_dropped_pending_chat(events: &mpsc::Sender<CallEvent>, dropped: bool) {
    if dropped {
        let _ = events.try_send(CallEvent::Error(
            "チャットが詰まって、古い分は送れなかったよ".into(),
        ));
    }
}

/// 再接続の待ち時間（秒）。1→2→4→8→15で頭打ち。
fn reconnect_delay_secs(attempt: u32) -> u64 {
    (1u64 << attempt.saturating_sub(1).min(4)).min(15)
}

/// PCM の音量 0.0〜1.0（RMS、会話で見やすいよう平方根カーブ）。
fn pcm_level(pcm: &[i16]) -> f32 {
    if pcm.is_empty() {
        return 0.0;
    }
    let mean_sq = pcm
        .iter()
        .map(|&s| {
            let v = s as f32 / i16::MAX as f32;
            v * v
        })
        .sum::<f32>()
        / pcm.len() as f32;
    mean_sq.sqrt().sqrt().clamp(0.0, 1.0)
}

async fn run_actor(
    server_url: String,
    join_msg: ClientMessage,
    config: CallConfig,
    mut cmd_rx: mpsc::Receiver<Command>,
    events: mpsc::Sender<CallEvent>,
    joined_tx: oneshot::Sender<Result<(PeerId, Vec<PeerInfo>), String>>,
    gate: Arc<MediaGate>,
) {
    let api = match build_api() {
        Ok(api) => Arc::new(api),
        Err(e) => {
            let _ = joined_tx.send(Err(e));
            return;
        }
    };

    let mut joined_tx = Some(joined_tx);
    let mut muted = false;
    let mut sharing = false;
    let mut pacer = FramePacer::new(config.tier.initial_profile());
    let mut opus_enc = OpusEncoder::new().ok();
    let mut self_speaking = SpeakingDetector::new();
    let mut pcm_buffer: Vec<i16> = Vec::new();
    let mut h264_enc: Option<H264Encoder> = None;
    // 静止画面対策: 最後に受け取った画面フレームを保持し、共有中は
    // 定期的に再送する（Android の MediaProjection や Windows の
    // キャプチャは画面が変わらないとフレームを出さないため、そのままだと
    // 受信側が数秒で NO INPUT SIGNAL にしてしまう）。
    // 世代付き: 停止→即再開／モニタ切替で旧画面を送り直さないため、
    // 現在の共有世代と一致する保持フレームだけ再送する。
    let mut retained_screen: Option<(u64, Arc<Vec<u8>>, u32, u32)> = None;
    let mut last_screen_sent_at: Option<Instant> = None;
    // 後入り・再接続した相手向けに次フレームをキーフレームにする。
    let mut screen_keyframe_needed = false;
    let mut last_level_at = Instant::now() - Duration::from_secs(1);
    let mut attempt: u32 = 0;
    let mut ever_joined = false;
    let mut room_full_since: Option<Instant> = None;
    let mut last_joined_at: Option<Instant> = None;
    let mut terminal_reason: Option<String> = None;
    // 再接続中・入室確定前に送られたチャット（入室後にまとめて送る）。
    let mut pending_chats: VecDeque<String> = VecDeque::new();
    // チャット送信ペーシング。再接続をまたいで保持し、保留分の一斉
    // 投入で受信側レート制限に落とされないようにする。
    let mut chat_pacer = ChatSendPacer::new(Instant::now());

    // 切断したら同じ部屋へ自動で再入室する（Wi-Fi の瞬断対策）。
    'reconnect: loop {
        let transport = match mqtt_signaling::connect(&server_url, &join_msg).await {
            Ok(transport) => transport,
            Err(e) => {
                if let Some(tx) = joined_tx.take() {
                    let _ = tx.send(Err(e));
                    return;
                }
                attempt += 1;
                let delay = reconnect_delay_secs(attempt);
                let _ = events.try_send(CallEvent::Reconnecting {
                    attempt,
                    delay_secs: delay,
                });
                if wait_or_leave(
                    &mut cmd_rx,
                    &mut muted,
                    &mut sharing,
                    &mut pacer,
                    delay,
                    &gate,
                    &mut pending_chats,
                    &events,
                )
                .await
                {
                    break 'reconnect;
                }
                continue 'reconnect;
            }
        };
        let mqtt_signaling::Transport {
            incoming: mut in_rx,
            outgoing: out_tx,
        } = transport;

        let mut session = CallSession::new();
        if mqtt_signaling::is_public_url(&server_url) {
            // 公開ブローカーは入室順が保証されないので ID 順で offer を決める。
            session.set_offer_rule(OfferRule::SmallerPeerId);
        }
        let mut peers: HashMap<PeerId, PeerConn> = HashMap::new();
        let (ice_tx, mut ice_rx) = mpsc::channel::<(PeerId, SignalPayload)>(256);
        let (failed_tx, mut failed_rx) = mpsc::channel::<PeerId>(64);
        let (connected_tx, mut connected_rx) = mpsc::channel::<PeerId>(64);
        let (disconnected_tx, mut disconnected_rx) = mpsc::channel::<PeerId>(64);
        let (keyframe_tx, mut keyframe_rx) = mpsc::channel::<PeerId>(64);
        let notify = PeerNotify {
            ice_failed: failed_tx,
            connected: connected_tx,
            disconnected: disconnected_tx,
            keyframe_requested: keyframe_tx,
        };
        // 半開き検出・ゲート同期用の定期 tick。
        let mut tick = tokio::time::interval(Duration::from_millis(500));
        tick.tick().await;
        let mut join_rejected = false;
        let mut leave_requested = false;

        loop {
            // 制御コマンドがキュー溢れで落ちても、ゲート状態へ同期する。
            // （ミュート自体は世代ゲートで即効いている）
            let gate_muted = gate.muted.load(Ordering::SeqCst);
            if gate_muted != muted {
                muted = gate_muted;
                if muted {
                    pcm_buffer.clear();
                }
                if let Some(msg) = session.set_muted(muted) {
                    let _ = out_tx.try_send(msg);
                }
            }
            let gate_sharing = gate.sharing.load(Ordering::SeqCst);
            if gate_sharing != sharing {
                sharing = gate_sharing;
                if sharing {
                    screen_keyframe_needed = true;
                } else {
                    retained_screen = None;
                    last_screen_sent_at = None;
                    screen_keyframe_needed = false;
                }
                if let Ok(profile) = gate.sharing_profile.lock() {
                    pacer.set_profile(*profile);
                }
                if let Some(msg) = session.set_sharing(sharing) {
                    let _ = out_tx.try_send(msg);
                }
            }
            // 再接続待ちの間に共有が止められた場合も保持フレームを残さない
            // （再開時に古い画面を送り直さないため）。停止→即再開で
            // actor が停止状態を見ないまま再開状態に戻った場合も、
            // 世代が合わない保持フレームはここで捨てる。
            if retained_screen
                .as_ref()
                .is_some_and(|(gen, ..)| !sharing || !gate.screen_frame_current(*gen))
            {
                retained_screen = None;
                last_screen_sent_at = None;
                if !sharing {
                    screen_keyframe_needed = false;
                }
            }
            if gate.leave.load(Ordering::SeqCst) {
                leave_requested = true;
                let msg = session.leave();
                let _ = out_tx.try_send(msg);
                break;
            }
            tokio::select! {
                incoming = in_rx.recv() => {
                    let Some(msg) = incoming else { break };
                    if let ServerMessage::Joined { peer_id, peers: existing, .. } = &msg {
                        attempt = 0;
                        ever_joined = true;
                        // 入室直後に満員で追い出される繰り返しでは
                        // room_full タイマーを消さない（無限入退室防止）。
                        // 前回入室から安定して150秒以上経っていたら消す。
                        if last_joined_at
                            .map(|t| t.elapsed() >= Duration::from_secs(150))
                            .unwrap_or(true)
                        {
                            room_full_since = None;
                        }
                        last_joined_at = Some(Instant::now());
                        // UIへは着席分（claim順の先頭7人）だけ渡す。
                        // 溢れ分は session の pending に入り、昇格時に
                        // PeerJoined として通知される。
                        let seated: Vec<PeerInfo> = existing
                            .iter()
                            .take(MAX_PEERS_PER_ROOM - 1)
                            .cloned()
                            .collect();
                        if let Some(tx) = joined_tx.take() {
                            let _ = tx.send(Ok((peer_id.clone(), seated.clone())));
                        }
                        let _ = events.try_send(CallEvent::Joined {
                            peer_id: peer_id.clone(),
                            peers: seated,
                        });
                        // 再入室時はミュート/共有状態を相手へ伝え直す。
                        if muted {
                            if let Some(m) = session.set_muted(true) {
                                let _ = out_tx.try_send(m);
                            }
                        }
                        if sharing {
                            if let Some(m) = session.set_sharing(true) {
                                let _ = out_tx.try_send(m);
                            }
                        }
                        // 再接続中・入室確定前に送られたチャットを届ける。
                        // 輸送キューが満杯なら残りは tick で送り直す。
                        flush_pending_chats(&mut pending_chats, &mut chat_pacer, &out_tx, &events, Instant::now());
                    }
                    let mut suppress_error_action = false;
                    if let ServerMessage::Error { code, message } = &msg {
                        // 前回エピソードの room_full タイマーが、安定入室
                        // （150秒以上）を挟んで残っていたら新規エピソード
                        // として張り直す（古いタイマーで即 Terminal に
                        // して再試行なし切断にしない）。
                        if code == "room_full" {
                            if let (Some(since), Some(joined_at)) =
                                (room_full_since, last_joined_at)
                            {
                                if since < joined_at
                                    && joined_at.elapsed() >= ROOM_FULL_RETRY_WINDOW
                                {
                                    room_full_since = None;
                                }
                            }
                        }
                        match error_disposition(
                            code,
                            joined_tx.is_some(),
                            ever_joined,
                            room_full_since.map(|t| t.elapsed()),
                        ) {
                            ErrorDisposition::RetryRoomFull => {
                                // 入室済み後の満員判定は、自分の残像 presence が
                                // 原因のことがある。残像が消えるまで再接続で
                                // 待つ（上限超過で下の終了経路へ）。エラー表示は
                                // Reconnecting 表示に任せて毎回出さない。
                                if room_full_since.is_none() {
                                    room_full_since = Some(Instant::now());
                                }
                                suppress_error_action = true;
                            }
                            ErrorDisposition::RejectJoin => {
                                if let Some(tx) = joined_tx.take() {
                                    let _ = tx.send(Err(message.clone()));
                                }
                                join_rejected = true;
                            }
                            ErrorDisposition::Terminal => {
                                // 理由を Disconnected に載せて「切断しました」で
                                // 上書きされないようにする。
                                terminal_reason = Some(message.clone());
                                join_rejected = true;
                            }
                            ErrorDisposition::ShowOnly => {}
                        }
                    }
                    if suppress_error_action {
                        break;
                    }
                    if std::env::var("KOTORI_DEBUG").is_ok() {
                        eprintln!("[client] server msg: {msg:?}");
                    }
                    for action in session.handle(msg) {
                        // 共有中に相手が増えたら、保持フレームを
                        // キーフレームで送り直して静止画面でも見えるようにする。
                        if sharing
                            && matches!(
                                action,
                                SessionAction::PeerJoined { .. }
                                    | SessionAction::CreateOffer { .. }
                            )
                        {
                            screen_keyframe_needed = true;
                        }
                        handle_action(
                            action, &api, &config, &mut peers, &ice_tx, &notify, &events, &out_tx,
                        ).await;
                    }
                    if join_rejected { break; }
                }
                Some((to, payload)) = ice_rx.recv() => {
                    let msg = ClientMessage::Signal { to, payload };
                    let _ = out_tx.try_send(msg);
                }
                Some(peer_id) = connected_rx.recv() => {
                    if sharing {
                        // 接続が張れた相手（後入り・再接続）へ
                        // キーフレームを届け直す。
                        screen_keyframe_needed = true;
                    }
                    if let Some(peer) = peers.get_mut(&peer_id) {
                        peer.restart_attempts = 0;
                        peer.write_error_reported = false;
                        peer.disconnected_since = None;
                        peer.restart_due = false;
                    }
                }
                Some(_peer_id) = keyframe_rx.recv() => {
                    // PLI/FIR: 共有中なら保持フレームを IDR で送り直す
                    // （tick の keepalive が間隔を待たずに送る）。
                    if sharing {
                        screen_keyframe_needed = true;
                    }
                }
                Some(peer_id) = disconnected_rx.recv() => {
                    // Disconnected は一時的なことがあるので即 restart せず、
                    // tick 側で一定時間続いたら半開きとして張り直す。
                    if let Some(peer) = peers.get_mut(&peer_id) {
                        if peer.disconnected_since.is_none() {
                            peer.disconnected_since = Some(Instant::now());
                        }
                    }
                }
                Some(peer_id) = failed_rx.recv() => {
                    if let Some(peer) = peers.get_mut(&peer_id) {
                        peer.restart_due = true;
                        if peer.disconnected_since.is_none() {
                            peer.disconnected_since = Some(Instant::now());
                        }
                    }
                }
                _ = tick.tick() => {
                    // 輸送キュー満杯・ペーシング待ちで残っていたチャットの送り直し。
                    if session.is_joined() {
                        flush_pending_chats(&mut pending_chats, &mut chat_pacer, &out_tx, &events, Instant::now());
                    }
                    // ICE restart が必要なピアを処理する:
                    // - Failed 通知済み
                    // - Disconnected が10秒以上続く（半開き）
                    // - 3回失敗後30秒経過（回線復旧時の再試行）
                    let targets: Vec<PeerId> = peers.iter()
                        .filter(|(_, peer)| {
                            peer.restart_due
                                || peer.disconnected_since
                                    .is_some_and(|at| at.elapsed() >= Duration::from_secs(10))
                        })
                        .map(|(id, _)| id.clone())
                        .collect();
                    for peer_id in targets {
                        maybe_restart(&peer_id, &mut peers, &events, &out_tx).await;
                    }
                    // 静止画面の保持フレーム再送（1〜2秒間隔）。
                    // 後入り者向けキーフレームが必要な時は間隔を待たない。
                    if sharing && gate.sharing.load(Ordering::SeqCst) && !peers.is_empty() {
                        let due = screen_keyframe_needed
                            || last_screen_sent_at
                                .map_or(true, |at| at.elapsed() >= SCREEN_KEEPALIVE_INTERVAL);
                        if due {
                            if let Some((gen, data, width, height)) = retained_screen.clone()
                                .filter(|(gen, ..)| gate.screen_frame_current(*gen))
                            {
                                // エンコード・送信待ちの間に停止→再開されたら
                                // 旧保持フレームを送り始めないよう、送信直前にも
                                // 世代を確認する。
                                let gate = gate.clone();
                                let still_valid = move || gate.screen_frame_current(gen);
                                if send_screen_frame(
                                    &mut peers,
                                    &mut h264_enc,
                                    pacer.profile(),
                                    &data,
                                    width,
                                    height,
                                    screen_keyframe_needed,
                                    &events,
                                    &still_valid,
                                )
                                .await
                                {
                                    last_screen_sent_at = Some(Instant::now());
                                    screen_keyframe_needed = false;
                                }
                            }
                        }
                    }
                }
                cmd = cmd_rx.recv() => {
                    match cmd {
                        Some(Command::SetMuted(m)) => {
                            muted = m;
                            if m {
                                pcm_buffer.clear();
                                if let Some(speaking) = self_speaking.reset() {
                                    let _ = events.try_send(CallEvent::SelfSpeaking(speaking));
                                }
                                let _ = events.try_send(CallEvent::SelfLevel(0.0));
                            }
                            if let Some(msg) = session.set_muted(m) {
                                let _ = out_tx.try_send(msg);
                            }
                        }
                        Some(Command::SetSharing(s, profile)) => {
                            sharing = s;
                            if s {
                                // 開始・モニタ切替: 旧画面の保持フレームは破棄
                                // （新モニタの初フレームが来るまで送らない）。
                                retained_screen = None;
                                last_screen_sent_at = None;
                                screen_keyframe_needed = true;
                            } else {
                                retained_screen = None;
                                last_screen_sent_at = None;
                                screen_keyframe_needed = false;
                            }
                            pacer.set_profile(profile);
                            if s && h264_enc.as_ref().map(|e| e.profile()) != Some(pacer.profile()) {
                                h264_enc = H264Encoder::new(pacer.profile()).ok();
                            }
                            if let Some(msg) = session.set_sharing(s) {
                                let _ = out_tx.try_send(msg);
                            }
                        }
                        Some(Command::RequestKeyframe(profile)) => {
                            if sharing {
                                screen_keyframe_needed = true;
                                pacer.set_profile(profile);
                                if h264_enc.as_ref().map(|e| e.profile()) != Some(pacer.profile()) {
                                    h264_enc = H264Encoder::new(pacer.profile()).ok();
                                }
                            }
                        }
                        Some(Command::AudioPcm { pcm, generation }) => {
                            // ミュート前にキューへ滞留していた音声は世代不一致で捨てる。
                            if muted
                                || gate.muted.load(Ordering::SeqCst)
                                || generation != gate.audio_generation.load(Ordering::SeqCst)
                            {
                                if let Some(speaking) = self_speaking.reset() {
                                    let _ = events.try_send(CallEvent::SelfSpeaking(speaking));
                                }
                                continue;
                            }
                            if last_level_at.elapsed() >= Duration::from_millis(100) {
                                last_level_at = Instant::now();
                                let _ = events.try_send(CallEvent::SelfLevel(pcm_level(&pcm)));
                            }
                            if let Some(speaking) = self_speaking.observe(&pcm) {
                                let _ = events.try_send(CallEvent::SelfSpeaking(speaking));
                            }
                            if peers.is_empty() { continue; }
                            push_pcm_capped(&mut pcm_buffer, &pcm);
                            while pcm_buffer.len() >= media::OPUS_FRAME_SAMPLES {
                                // 送信待ちの間にミュートされたら残りを捨てる。
                                if gate.muted.load(Ordering::SeqCst)
                                    || generation != gate.audio_generation.load(Ordering::SeqCst)
                                {
                                    pcm_buffer.clear();
                                    break;
                                }
                                let frame: Vec<i16> = pcm_buffer.drain(..media::OPUS_FRAME_SAMPLES).collect();
                                let Some(enc) = opus_enc.as_mut() else { pcm_buffer.clear(); break };
                                let Ok(packet) = enc.encode(&frame) else { continue };
                                let sample = webrtc::media::Sample {
                                    data: bytes::Bytes::from(packet),
                                    duration: Duration::from_millis(20),
                                    ..Default::default()
                                };
                                for peer in peers.values_mut() {
                                    match peer.audio_track.write_sample(&sample).await {
                                        Ok(()) => peer.write_error_reported = false,
                                        Err(e) => {
                                        if !peer.write_error_reported {
                                            peer.write_error_reported = true;
                                            let _ = events.try_send(CallEvent::Error(format!(
                                                "音声送信エラー: {e}"
                                            )));
                                        }
                                        }
                                    }
                                }
                            }
                        }
                        Some(Command::ScreenBgra { data, width, height, generation }) => {
                            // 共有停止前に滞留していたフレームは捨てる。
                            if !sharing || !gate.screen_frame_current(generation) {
                                continue;
                            }
                            // 相手がいない間も保持しておく（後入り者へ
                            // キーフレームで送り直すため）。参照共有なので
                            // 毎フレームのコピーは起きない。
                            retained_screen = Some((generation, data.clone(), width, height));
                            if peers.is_empty() { continue; }
                            if !pacer.should_send(Instant::now()) { continue; }
                            let gate_check = gate.clone();
                            let still_valid =
                                move || gate_check.screen_frame_current(generation);
                            if send_screen_frame(
                                &mut peers,
                                &mut h264_enc,
                                pacer.profile(),
                                &data,
                                width,
                                height,
                                screen_keyframe_needed,
                                &events,
                                &still_valid,
                            )
                            .await
                                && gate.screen_frame_current(generation)
                            {
                                last_screen_sent_at = Some(Instant::now());
                                screen_keyframe_needed = false;
                            }
                        }
                        Some(Command::Chat(text)) => {
                            // 入室済みでも輸送キュー満杯なら保持して
                            // tick で送り直す。入室確定前（再接続の claim 中
                            // など）は Joined 後に送る（黙って落とさない）。
                            let dropped = push_pending_chat(&mut pending_chats, text);
                            report_dropped_pending_chat(&events, dropped);
                            if session.is_joined() {
                                flush_pending_chats(&mut pending_chats, &mut chat_pacer, &out_tx, &events, Instant::now());
                            }
                        }
                        Some(Command::Leave) | None => {
                            leave_requested = true;
                            let msg = session.leave();
                            let _ = out_tx.try_send(msg);
                            break;
                        }
                    }
                }
            }
        }

        for (_, peer) in peers.drain() {
            let _ = peer.pc.close().await;
        }
        drop(out_tx);
        drop(in_rx);

        if leave_requested || join_rejected {
            break 'reconnect;
        }
        if joined_tx.is_some() {
            // 一度も入室できていない切断は、入室失敗として返す。
            if let Some(tx) = joined_tx.take() {
                let _ = tx.send(Err("接続が切れました".into()));
            }
            return;
        }
        // 入室後の切断: 自動再接続へ。
        pcm_buffer.clear();
        if let Some(speaking) = self_speaking.reset() {
            let _ = events.try_send(CallEvent::SelfSpeaking(speaking));
        }
        let _ = events.try_send(CallEvent::SelfLevel(0.0));
        attempt += 1;
        let delay = reconnect_delay_secs(attempt);
        let _ = events.try_send(CallEvent::Reconnecting {
            attempt,
            delay_secs: delay,
        });
        if wait_or_leave(
            &mut cmd_rx,
            &mut muted,
            &mut sharing,
            &mut pacer,
            delay,
            &gate,
            &mut pending_chats,
            &events,
        )
        .await
        {
            break 'reconnect;
        }
    }

    // 終了理由（満員など）はイベントキュー満杯で落とさない。落とすと
    // UI 側がチャネル終了を「理由なし切断」と解釈し「切断しました」で
    // 理由を上書きしてしまう。UI が止まっている場合に備え上限付きで待つ。
    let _ = tokio::time::timeout(
        Duration::from_secs(5),
        events.send(CallEvent::Disconnected(terminal_reason)),
    )
    .await;
}

/// 画面フレームをエンコードして全ピアへ送る。送れたら true。
/// `force_keyframe` の時はキーフレーム（SPS/PPS+IDR）にする
/// （後入り・再接続した相手が静止画面でも復号できるように）。
#[allow(clippy::too_many_arguments)]
async fn send_screen_frame(
    peers: &mut HashMap<PeerId, PeerConn>,
    h264_enc: &mut Option<H264Encoder>,
    profile: ScreenShareProfile,
    data: &[u8],
    width: u32,
    height: u32,
    force_keyframe: bool,
    events: &mpsc::Sender<CallEvent>,
    still_valid: &(dyn Fn() -> bool + Send + Sync),
) -> bool {
    if h264_enc.as_ref().map(|e| e.profile()) != Some(profile) {
        *h264_enc = H264Encoder::new(profile).ok();
    }
    let Some(enc) = h264_enc.as_mut() else {
        return false;
    };
    if force_keyframe {
        enc.request_keyframe();
    }
    match enc.encode_bgra(data, width, height) {
        Ok(annexb) if !annexb.is_empty() => {
            // エンコード中に共有停止→再開されていたら、旧画面を
            // 送り始めない（再開直後に一瞬旧画面が映るのを防ぐ）。
            if !still_valid() {
                return false;
            }
            let sample = webrtc::media::Sample {
                data: bytes::Bytes::from(annexb),
                duration: Duration::from_secs_f64(1.0 / profile.max_fps as f64),
                ..Default::default()
            };
            for peer in peers.values_mut() {
                // 送信待ちの間に停止→再開されたら残りの相手へは送らない。
                if !still_valid() {
                    return false;
                }
                match peer.video_track.write_sample(&sample).await {
                    Ok(()) => peer.write_error_reported = false,
                    Err(e) => {
                        if !peer.write_error_reported {
                            peer.write_error_reported = true;
                            let _ =
                                events.try_send(CallEvent::Error(format!("画面送信エラー: {e}")));
                        }
                    }
                }
            }
            true
        }
        Ok(_) => false,
        Err(e) => {
            let _ = events.try_send(CallEvent::Error(e));
            false
        }
    }
}

/// ICE が失敗／長時間 Disconnected のピアを張り直す。
/// offer 側だけが ICE restart し、最大3回・5秒間隔。
/// 3回失敗しても30秒後に再試行する（回線が戻れば復旧できるように）。
/// answer 側は相手の再 offer を待つ。
async fn maybe_restart(
    peer_id: &PeerId,
    peers: &mut HashMap<PeerId, PeerConn>,
    events: &mpsc::Sender<CallEvent>,
    out_tx: &mpsc::Sender<ClientMessage>,
) {
    let Some(peer) = peers.get_mut(peer_id) else {
        return;
    };
    if !peer.is_offerer {
        return;
    }
    if peer.restart_attempts >= 3 {
        match peer.last_restart_at {
            Some(at) if at.elapsed() >= Duration::from_secs(30) => {
                peer.restart_attempts = 0;
            }
            _ => {
                if peer.restart_due {
                    peer.restart_due = false;
                    let _ = events.try_send(CallEvent::Error(
                        "相手と接続できませんでした。回線を変えるか、入り直してみてね".to_string(),
                    ));
                }
                return;
            }
        }
    }
    if peer
        .last_restart_at
        .is_some_and(|at| at.elapsed() < Duration::from_secs(5))
    {
        return; // 間隔を空ける。tick が再度呼ぶ。
    }
    peer.restart_attempts += 1;
    peer.last_restart_at = Some(Instant::now());
    peer.restart_due = false;
    peer.disconnected_since = None;
    let attempt = peer.restart_attempts;
    let _ = events.try_send(CallEvent::Error(format!(
        "接続を張り直しています…（{attempt}/3）"
    )));
    let options = webrtc::peer_connection::offer_answer_options::RTCOfferOptions {
        ice_restart: true,
        ..Default::default()
    };
    match peer.pc.create_offer(Some(options)).await {
        Ok(offer) => {
            let sdp = offer.sdp.clone();
            if peer.pc.set_local_description(offer).await.is_ok() {
                send_signal(out_tx, peer_id, SignalPayload::Offer { sdp }).await;
            }
        }
        Err(e) => {
            let _ = events.try_send(CallEvent::Error(format!("再接続に失敗しました: {e}")));
        }
    }
}

/// 再接続の待ち時間。Leave が来たら true。ミュート/共有の変更は覚えておく。
#[allow(clippy::too_many_arguments)]
async fn wait_or_leave(
    cmd_rx: &mut mpsc::Receiver<Command>,
    muted: &mut bool,
    sharing: &mut bool,
    pacer: &mut FramePacer,
    delay_secs: u64,
    gate: &MediaGate,
    pending_chats: &mut VecDeque<String>,
    events: &mpsc::Sender<CallEvent>,
) -> bool {
    let deadline = tokio::time::sleep(Duration::from_secs(delay_secs));
    tokio::pin!(deadline);
    loop {
        // メディアは捨て、制御状態はゲートから同期する。
        *muted = gate.muted.load(Ordering::SeqCst);
        *sharing = gate.sharing.load(Ordering::SeqCst);
        if gate.leave.load(Ordering::SeqCst) {
            return true;
        }
        tokio::select! {
            _ = &mut deadline => return gate.leave.load(Ordering::SeqCst),
            cmd = cmd_rx.recv() => match cmd {
                Some(Command::Leave) | None => return true,
                Some(Command::SetSharing(_, profile)) => {
                    pacer.set_profile(profile);
                }
                // 再接続待ちのチャットは捨てず、再入室後に送る。
                Some(Command::Chat(text)) => {
                    let dropped = push_pending_chat(pending_chats, text);
                    report_dropped_pending_chat(events, dropped);
                }
                _ => {}
            }
        }
    }
}

/// 使うコーデックだけを登録する（音声Opus / 画面H.264）。
///
/// `register_default_codecs` は VP8/VP9/AV1/H265 も登録し、offer では
/// VP8 が先頭に来る。ブラウザ側が setCodecPreferences で H.264 に
/// 絞れていない場合（未対応ブラウザ等）、VP8 で交渉が成立してしまい、
/// H.264 しか送れない・復号できないネイティブ側と映像が通らなくなる。
/// 登録自体を絞れば、どの相手でも Opus/H.264 でしか交渉しない。
/// ペイロードタイプと H.264 の fmtp 変種は既定登録と同じ値を保つ。
fn register_kotori_codecs(media_engine: &mut MediaEngine) -> Result<(), String> {
    media_engine
        .register_codec(
            RTCRtpCodecParameters {
                capability: RTCRtpCodecCapability {
                    mime_type: MIME_TYPE_OPUS.to_owned(),
                    clock_rate: 48_000,
                    channels: 2,
                    sdp_fmtp_line: "minptime=10;useinbandfec=1".to_owned(),
                    ..Default::default()
                },
                payload_type: 111,
                ..Default::default()
            },
            RTPCodecType::Audio,
        )
        .map_err(|e| e.to_string())?;

    let video_rtcp_feedback = vec![
        RTCPFeedback {
            typ: "goog-remb".to_owned(),
            parameter: String::new(),
        },
        RTCPFeedback {
            typ: "ccm".to_owned(),
            parameter: "fir".to_owned(),
        },
        RTCPFeedback {
            typ: "nack".to_owned(),
            parameter: String::new(),
        },
        RTCPFeedback {
            typ: "nack".to_owned(),
            parameter: "pli".to_owned(),
        },
    ];
    // 先頭が最優先: OpenH264 が送受できる Constrained Baseline
    // (42001f) + packetization-mode=1。残りは相手がそれしか
    // 出せない場合の受け皿（42e01f / mode=0 / High profile）。
    for (payload_type, fmtp) in [
        (
            102,
            "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f",
        ),
        (
            125,
            "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f",
        ),
        (
            127,
            "level-asymmetry-allowed=1;packetization-mode=0;profile-level-id=42001f",
        ),
        (
            108,
            "level-asymmetry-allowed=1;packetization-mode=0;profile-level-id=42e01f",
        ),
        (
            123,
            "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640032",
        ),
        (
            118,
            "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640028",
        ),
        (
            119,
            "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640029",
        ),
        (
            120,
            "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=64002a",
        ),
        (
            121,
            "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640033",
        ),
    ] {
        media_engine
            .register_codec(
                RTCRtpCodecParameters {
                    capability: RTCRtpCodecCapability {
                        mime_type: MIME_TYPE_H264.to_owned(),
                        clock_rate: 90_000,
                        sdp_fmtp_line: fmtp.to_owned(),
                        rtcp_feedback: video_rtcp_feedback.clone(),
                        ..Default::default()
                    },
                    payload_type,
                    ..Default::default()
                },
                RTPCodecType::Video,
            )
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn build_api() -> Result<webrtc::api::API, String> {
    let mut media_engine = MediaEngine::default();
    register_kotori_codecs(&mut media_engine)?;
    let registry = register_default_interceptors(Registry::new(), &mut media_engine)
        .map_err(|e| e.to_string())?;
    // mDNS 候補は名前解決できない環境で接続を遅らせるため無効化し、
    // 実IPの host / srflx 候補でつなぐ（軽さ・確実さ優先）。
    let mut setting_engine = webrtc::api::setting_engine::SettingEngine::default();
    setting_engine.set_ice_multicast_dns_mode(webrtc::ice::mdns::MulticastDnsMode::Disabled);
    // 同じPC同士（2窓テスト等）でもつながるよう loopback 候補も含める。
    setting_engine.set_include_loopback_candidate(true);
    // 半開き検出: 無通信5秒で Disconnected、さらに15秒で Failed。
    // keepalive は2秒間隔（メディアが流れていれば送らない）。
    setting_engine.set_ice_timeouts(
        Some(Duration::from_secs(5)),
        Some(Duration::from_secs(15)),
        Some(Duration::from_secs(2)),
    );
    Ok(APIBuilder::new()
        .with_media_engine(media_engine)
        .with_interceptor_registry(registry)
        .with_setting_engine(setting_engine)
        .build())
}

#[allow(clippy::too_many_arguments)]
async fn handle_action(
    action: SessionAction,
    api: &Arc<webrtc::api::API>,
    config: &CallConfig,
    peers: &mut HashMap<PeerId, PeerConn>,
    ice_tx: &mpsc::Sender<(PeerId, SignalPayload)>,
    notify: &PeerNotify,
    events: &mpsc::Sender<CallEvent>,
    out_tx: &mpsc::Sender<ClientMessage>,
) {
    match action {
        SessionAction::CreateOffer { to } => {
            if let Err(e) =
                start_offer(api, config, peers, ice_tx, notify, events, out_tx, &to).await
            {
                let _ = events.try_send(CallEvent::Error(e));
            }
        }
        SessionAction::DeliverSignal { from, payload } => {
            if let Err(e) = deliver_signal(
                api, config, peers, ice_tx, notify, events, out_tx, &from, payload,
            )
            .await
            {
                let _ = events.try_send(CallEvent::Error(e));
            }
        }
        SessionAction::PeerJoined { peer } => {
            let _ = events.try_send(CallEvent::PeerJoined(peer));
        }
        SessionAction::ClosePeer { peer_id } => {
            if let Some(peer) = peers.remove(&peer_id) {
                let _ = peer.pc.close().await;
            }
            let _ = events.try_send(CallEvent::PeerLeft(peer_id));
        }
        SessionAction::PeerStateChanged { peer } => {
            let _ = events.try_send(CallEvent::PeerState(peer));
        }
        SessionAction::ShowError { message } => {
            let _ = events.try_send(CallEvent::Error(message));
        }
        SessionAction::ChatReceived {
            peer_id,
            display_name,
            text,
        } => {
            let _ = events.try_send(CallEvent::Chat {
                peer_id,
                display_name,
                text,
            });
        }
    }
}

async fn create_peer(
    api: &Arc<webrtc::api::API>,
    config: &CallConfig,
    peer_id: &PeerId,
    ice_tx: &mpsc::Sender<(PeerId, SignalPayload)>,
    notify: &PeerNotify,
    events: &mpsc::Sender<CallEvent>,
) -> Result<PeerConn, String> {
    let pc = Arc::new(
        api.new_peer_connection(RTCConfiguration {
            ice_servers: config
                .ice_servers
                .iter()
                .map(|server| RTCIceServer {
                    urls: server.urls.clone(),
                    username: server.username.clone(),
                    credential: server.credential.clone(),
                })
                .collect(),
            ..Default::default()
        })
        .await
        .map_err(|e| e.to_string())?,
    );

    // 音声・画面トラックは最初から両方付ける（共有開始時の再交渉を避ける）。
    let audio_track = Arc::new(TrackLocalStaticSample::new(
        RTCRtpCodecCapability {
            mime_type: MIME_TYPE_OPUS.to_owned(),
            clock_rate: 48_000,
            channels: 2,
            sdp_fmtp_line: "minptime=10;useinbandfec=1".to_owned(),
            ..Default::default()
        },
        "audio".to_owned(),
        "kotori-call".to_owned(),
    ));
    let video_track = Arc::new(TrackLocalStaticSample::new(
        RTCRtpCodecCapability {
            mime_type: MIME_TYPE_H264.to_owned(),
            clock_rate: 90_000,
            sdp_fmtp_line: "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f"
                .to_owned(),
            ..Default::default()
        },
        "video".to_owned(),
        "kotori-call".to_owned(),
    ));
    pc.add_track(audio_track.clone() as Arc<dyn TrackLocal + Send + Sync>)
        .await
        .map_err(|e| e.to_string())?;
    let video_sender = pc
        .add_track(video_track.clone() as Arc<dyn TrackLocal + Send + Sync>)
        .await
        .map_err(|e| e.to_string())?;
    // 相手の PLI/FIR（映像が壊れた時のキーフレーム要求）を受けたら
    // メインループへ通知し、保持フレームを IDR で送り直させる。
    // 受けないと定期 IDR（約2秒）まで相手の画面が復旧しない。
    {
        let keyframe_requested = notify.keyframe_requested.clone();
        let id = peer_id.clone();
        tokio::spawn(async move {
            loop {
                let Ok((packets, _)) = video_sender.read_rtcp().await else {
                    break;
                };
                let wanted = packets.iter().any(|packet| {
                    packet
                        .as_any()
                        .downcast_ref::<
                            rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication,
                        >()
                        .is_some()
                        || packet
                            .as_any()
                            .downcast_ref::<
                                rtcp::payload_feedbacks::full_intra_request::FullIntraRequest,
                            >()
                            .is_some()
                });
                if wanted {
                    let _ = keyframe_requested.try_send(id.clone());
                }
            }
        });
    }

    let ice_tx = ice_tx.clone();
    let to = peer_id.clone();
    pc.on_ice_candidate(Box::new(move |candidate| {
        let ice_tx = ice_tx.clone();
        let to = to.clone();
        Box::pin(async move {
            if let Some(candidate) = candidate {
                if let Ok(init) = candidate.to_json() {
                    if std::env::var("KOTORI_DEBUG").is_ok() {
                        eprintln!("[client] ice candidate: {}", init.candidate);
                    }
                    let _ = ice_tx.try_send((
                        to,
                        SignalPayload::IceCandidate {
                            candidate: init.candidate,
                            sdp_mid: init.sdp_mid,
                            sdp_mline_index: init.sdp_mline_index,
                        },
                    ));
                }
            }
        })
    }));

    let events_state = events.clone();
    let connected = notify.connected.clone();
    let disconnected_pc = notify.disconnected.clone();
    let failed_pc = notify.ice_failed.clone();
    let id_state = peer_id.clone();
    pc.on_peer_connection_state_change(Box::new(move |state| {
        let events = events_state.clone();
        let connected = connected.clone();
        let disconnected = disconnected_pc.clone();
        let failed = failed_pc.clone();
        let id = id_state.clone();
        Box::pin(async move {
            if std::env::var("KOTORI_DEBUG").is_ok() {
                eprintln!("[client] pc state {id}: {state:?}");
            }
            match state {
                RTCPeerConnectionState::Connected => {
                    let _ = connected.try_send(id.clone());
                    let _ = events.try_send(CallEvent::PeerConnected(id));
                }
                // 半開き候補: メインループが継続時間を測って張り直す。
                RTCPeerConnectionState::Disconnected => {
                    let _ = disconnected.try_send(id);
                }
                RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed => {
                    let _ = failed.try_send(id);
                }
                _ => {}
            }
        })
    }));

    let ice_failed = notify.ice_failed.clone();
    let ice_disconnected = notify.disconnected.clone();
    let id_ice = peer_id.clone();
    pc.on_ice_connection_state_change(Box::new(move |state| {
        let ice_failed = ice_failed.clone();
        let ice_disconnected = ice_disconnected.clone();
        let id = id_ice.clone();
        Box::pin(async move {
            use webrtc::ice_transport::ice_connection_state::RTCIceConnectionState;
            match state {
                // Disconnected は一時的なことがあるので、メインループで
                // 10秒続いたら半開きとして ICE restart する。
                RTCIceConnectionState::Disconnected => {
                    let _ = ice_disconnected.try_send(id.clone());
                }
                RTCIceConnectionState::Failed | RTCIceConnectionState::Closed => {
                    let _ = ice_failed.try_send(id.clone());
                }
                _ => {}
            }
        })
    }));

    let events_track = events.clone();
    let from = peer_id.clone();
    let pc_pli = pc.clone();
    pc.on_track(Box::new(move |track, _, _| {
        let events = events_track.clone();
        let from = from.clone();
        let pc_pli = pc_pli.clone();
        Box::pin(async move {
            tokio::spawn(async move {
                let mut opus_dec = OpusDecoder::new().ok();
                let mut depacketizer = H264Depacketizer::new();
                let mut speaking = SpeakingDetector::new();
                // ブラウザの画面共有はキーフレーム間隔が長く、参加直後や
                // IDR喪失時にいつまでも復号できないことがある。IDRを
                // 見るまでは PLI でキーフレームを要求する（2秒間隔）。
                let mut last_idr_at: Option<Instant> = None;
                let mut last_pli_at: Option<Instant> = None;
                while let Ok((packet, _)) = track.read_rtp().await {
                    match track.kind() {
                        RTPCodecType::Audio => {
                            if let Some(dec) = opus_dec.as_mut() {
                                if let Ok(pcm) = dec.decode(&packet.payload) {
                                    if let Some(is_speaking) = speaking.observe(&pcm) {
                                        let _ = events.try_send(CallEvent::PeerSpeaking {
                                            peer_id: from.clone(),
                                            speaking: is_speaking,
                                        });
                                    }
                                    // 制御イベント用に余白を残し、詰まったら落とす。
                                    if events.capacity() > 32 {
                                        let _ = events.try_send(CallEvent::RemoteAudio {
                                            from: from.clone(),
                                            pcm,
                                        });
                                    }
                                }
                            }
                        }
                        RTPCodecType::Video => {
                            if let Some(annexb) = depacketizer.push(
                                &packet.payload,
                                packet.header.timestamp,
                                packet.header.marker,
                            ) {
                                if media::annexb_has_idr(&annexb) {
                                    last_idr_at = Some(Instant::now());
                                }
                                if events.capacity() > 32 {
                                    let _ = events.try_send(CallEvent::RemoteVideo {
                                        from: from.clone(),
                                        annexb,
                                    });
                                }
                            }
                            // IDR喪失で参照が壊れても復旧できるよう、
                            // 6秒IDRが無ければPLIを再送する。
                            if last_idr_at
                                .map_or(true, |at| at.elapsed() >= Duration::from_secs(6))
                                && last_pli_at
                                    .map_or(true, |at| at.elapsed() >= Duration::from_secs(2))
                            {
                                last_pli_at = Some(Instant::now());
                                let pli = rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication {
                                    sender_ssrc: 0,
                                    media_ssrc: track.ssrc(),
                                };
                                let pc_pli = pc_pli.clone();
                                tokio::spawn(async move {
                                    let _ = pc_pli
                                        .write_rtcp(&[Box::new(pli)
                                            as Box<
                                                dyn rtcp::packet::Packet + Send + Sync,
                                            >])
                                        .await;
                                });
                            }
                        }
                        _ => {}
                    }
                }
                if speaking.reset().is_some() {
                    let _ = events.try_send(CallEvent::PeerSpeaking {
                        peer_id: from,
                        speaking: false,
                    });
                }
            });
        })
    }));

    Ok(PeerConn {
        pc,
        audio_track,
        video_track,
        remote_set: false,
        pending_ice: Vec::new(),
        write_error_reported: false,
        is_offerer: false,
        restart_attempts: 0,
        last_restart_at: None,
        disconnected_since: None,
        restart_due: false,
    })
}

#[allow(clippy::too_many_arguments)]
async fn start_offer(
    api: &Arc<webrtc::api::API>,
    config: &CallConfig,
    peers: &mut HashMap<PeerId, PeerConn>,
    ice_tx: &mpsc::Sender<(PeerId, SignalPayload)>,
    notify: &PeerNotify,
    events: &mpsc::Sender<CallEvent>,
    out_tx: &mpsc::Sender<ClientMessage>,
    to: &PeerId,
) -> Result<(), String> {
    if !peers.contains_key(to) {
        let peer = create_peer(api, config, to, ice_tx, notify, events).await?;
        peers.insert(to.clone(), peer);
    }
    peers.get_mut(to).unwrap().is_offerer = true;
    let peer = &peers[to];
    let offer = peer
        .pc
        .create_offer(None)
        .await
        .map_err(|e| e.to_string())?;
    let sdp = offer.sdp.clone();
    peer.pc
        .set_local_description(offer)
        .await
        .map_err(|e| e.to_string())?;
    send_signal(out_tx, to, SignalPayload::Offer { sdp }).await;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn deliver_signal(
    api: &Arc<webrtc::api::API>,
    config: &CallConfig,
    peers: &mut HashMap<PeerId, PeerConn>,
    ice_tx: &mpsc::Sender<(PeerId, SignalPayload)>,
    notify: &PeerNotify,
    events: &mpsc::Sender<CallEvent>,
    out_tx: &mpsc::Sender<ClientMessage>,
    from: &PeerId,
    payload: SignalPayload,
) -> Result<(), String> {
    match payload {
        SignalPayload::Offer { sdp } => {
            if !peers.contains_key(from) {
                let peer = create_peer(api, config, from, ice_tx, notify, events).await?;
                peers.insert(from.clone(), peer);
            }
            let peer = peers.get_mut(from).unwrap();
            peer.pc
                .set_remote_description(
                    RTCSessionDescription::offer(sdp).map_err(|e| e.to_string())?,
                )
                .await
                .map_err(|e| e.to_string())?;
            peer.remote_set = true;
            flush_ice(peer).await;
            let answer = peer
                .pc
                .create_answer(None)
                .await
                .map_err(|e| e.to_string())?;
            let sdp = answer.sdp.clone();
            peer.pc
                .set_local_description(answer)
                .await
                .map_err(|e| e.to_string())?;
            send_signal(out_tx, from, SignalPayload::Answer { sdp }).await;
        }
        SignalPayload::Answer { sdp } => {
            if let Some(peer) = peers.get_mut(from) {
                peer.pc
                    .set_remote_description(
                        RTCSessionDescription::answer(sdp).map_err(|e| e.to_string())?,
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                peer.remote_set = true;
                flush_ice(peer).await;
            }
        }
        SignalPayload::IceCandidate {
            candidate,
            sdp_mid,
            sdp_mline_index,
        } => {
            if let Some(peer) = peers.get_mut(from) {
                let init = RTCIceCandidateInit {
                    candidate,
                    sdp_mid,
                    sdp_mline_index,
                    username_fragment: None,
                };
                if peer.remote_set {
                    if let Err(e) = peer.pc.add_ice_candidate(init).await {
                        let _ = events.try_send(CallEvent::Error(format!("ICE候補エラー: {e}")));
                    }
                } else if peer.pending_ice.len() < 100 {
                    // remote description 前の ICE 候補も上限付きで保留する。
                    peer.pending_ice.push(init);
                }
            }
        }
    }
    Ok(())
}

async fn flush_ice(peer: &mut PeerConn) {
    for init in peer.pending_ice.drain(..) {
        let _ = peer.pc.add_ice_candidate(init).await;
    }
}

async fn send_signal(out_tx: &mpsc::Sender<ClientMessage>, to: &PeerId, payload: SignalPayload) {
    let _ = out_tx.try_send(ClientMessage::Signal {
        to: to.clone(),
        payload,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Chrome ブラウザ版の offer 形式（音声はマイク宣言済み、映像は
    /// H.264 のみ）。`declare_video_ssrc` が false の形は、トラック無しで
    /// 交渉した旧ブラウザ版の SDP で、映像の msid/ssrc が無い。
    fn chrome_like_offer(declare_video_ssrc: bool) -> String {
        let video_msid = if declare_video_ssrc {
            "a=msid:dummystream dummytrack\r\n"
        } else {
            ""
        };
        let video_ssrc = if declare_video_ssrc {
            "a=ssrc:2222222222 cname:chromecname\r\n\
             a=ssrc:2222222222 msid:dummystream dummytrack\r\n"
        } else {
            ""
        };
        format!(
            "v=0\r\n\
             o=- 4611731400430051336 2 IN IP4 127.0.0.1\r\n\
             s=-\r\n\
             t=0 0\r\n\
             a=group:BUNDLE 0 1\r\n\
             a=extmap-allow-mixed\r\n\
             a=msid-semantic: WMS micstream\r\n\
             m=audio 9 UDP/TLS/RTP/SAVPF 111 63 9 0 8 126\r\n\
             c=IN IP4 0.0.0.0\r\n\
             a=rtcp:9 IN IP4 0.0.0.0\r\n\
             a=ice-ufrag:abcd\r\n\
             a=ice-pwd:abcdefghijklmnopqrstuv\r\n\
             a=ice-options:trickle\r\n\
             a=fingerprint:sha-256 00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF\r\n\
             a=setup:actpass\r\n\
             a=mid:0\r\n\
             a=extmap:4 urn:ietf:params:rtp-hdrext:sdes:mid\r\n\
             a=sendrecv\r\n\
             a=msid:micstream mictrack\r\n\
             a=rtcp-mux\r\n\
             a=rtcp-rsize\r\n\
             a=rtpmap:111 opus/48000/2\r\n\
             a=fmtp:111 minptime=10;useinbandfec=1\r\n\
             a=rtpmap:63 red/48000/2\r\n\
             a=fmtp:63 111/111\r\n\
             a=rtpmap:9 G722/8000\r\n\
             a=rtpmap:0 PCMU/8000\r\n\
             a=rtpmap:8 PCMA/8000\r\n\
             a=rtpmap:126 telephone-event/48000\r\n\
             a=ssrc:1111111111 cname:chromecname\r\n\
             a=ssrc:1111111111 msid:micstream mictrack\r\n\
             m=video 9 UDP/TLS/RTP/SAVPF 102 104 105 106\r\n\
             c=IN IP4 0.0.0.0\r\n\
             a=rtcp:9 IN IP4 0.0.0.0\r\n\
             a=ice-ufrag:abcd\r\n\
             a=ice-pwd:abcdefghijklmnopqrstuv\r\n\
             a=ice-options:trickle\r\n\
             a=fingerprint:sha-256 00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF\r\n\
             a=setup:actpass\r\n\
             a=mid:1\r\n\
             a=extmap:4 urn:ietf:params:rtp-hdrext:sdes:mid\r\n\
             a=sendrecv\r\n\
             {video_msid}\
             a=rtcp-mux\r\n\
             a=rtcp-rsize\r\n\
             a=rtpmap:102 H264/90000\r\n\
             a=rtcp-fb:102 nack pli\r\n\
             a=fmtp:102 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f\r\n\
             a=rtpmap:104 H264/90000\r\n\
             a=fmtp:104 level-asymmetry-allowed=1;packetization-mode=0;profile-level-id=42001f\r\n\
             a=rtpmap:105 H264/90000\r\n\
             a=fmtp:105 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n\
             a=rtpmap:106 H264/90000\r\n\
             a=fmtp:106 level-asymmetry-allowed=1;packetization-mode=0;profile-level-id=42e01f\r\n\
             {video_ssrc}"
        )
    }

    async fn make_test_peer() -> PeerConn {
        let api = Arc::new(build_api().unwrap());
        let config = CallConfig {
            ice_servers: vec![],
            ..Default::default()
        };
        let (ice_tx, _ice_rx) = mpsc::channel(16);
        let (failed_tx, _failed_rx) = mpsc::channel(16);
        let (connected_tx, _connected_rx) = mpsc::channel(16);
        let (disconnected_tx, _disconnected_rx) = mpsc::channel(16);
        let (keyframe_tx, _keyframe_rx) = mpsc::channel::<PeerId>(16);
        let notify = PeerNotify {
            ice_failed: failed_tx,
            connected: connected_tx,
            disconnected: disconnected_tx,
            keyframe_requested: keyframe_tx,
        };
        let (event_tx, _event_rx) = mpsc::channel(16);
        create_peer(
            &api,
            &config,
            &"p-browser".to_string(),
            &ice_tx,
            &notify,
            &event_tx,
        )
        .await
        .unwrap()
    }

    fn video_section(sdp: &str) -> &str {
        sdp.split("m=video").nth(1).expect("video m-line")
    }

    /// ネイティブ→ブラウザ方向: offer は Opus/H.264 だけで、
    /// VP8 等が先に来てブラウザに選ばれることがない。
    #[tokio::test(flavor = "current_thread")]
    async fn native_offer_is_opus_and_h264_only() {
        let peer = make_test_peer().await;
        let offer = peer.pc.create_offer(None).await.unwrap();
        let video = video_section(&offer.sdp);
        assert!(video.contains("H264/90000"), "{video}");
        for codec in ["VP8", "VP9", "AV1", "H265", "ulpfec"] {
            assert!(!video.contains(codec), "{codec} が offer にある: {video}");
        }
        // 最初の映像コーデックは Constrained Baseline + mode=1
        let first_rtpmap = video
            .lines()
            .find(|l| l.starts_with("a=rtpmap:"))
            .expect("rtpmap");
        assert_eq!(first_rtpmap, "a=rtpmap:102 H264/90000");
        assert!(video.contains("packetization-mode=1;profile-level-id=42001f"));
        assert!(video.contains("a=sendrecv"));
        assert!(video.contains("a=ssrc:"), "映像SSRCが宣言されていない");
        let audio = offer.sdp.split("m=video").next().unwrap();
        assert!(audio.contains("opus/48000/2"));
        for codec in ["G722", "PCMU", "PCMA"] {
            assert!(!audio.contains(codec), "{codec} が offer にある");
        }
        let _ = peer.pc.close().await;
    }

    /// ブラウザ→ネイティブ方向: Chrome形式の offer（映像は H.264 のみ、
    /// ダミートラックでSSRC宣言済み）への answer は、映像 m-line が
    /// H.264 (pt102, Baseline, mode=1) 先頭・sendrecv・mid:1 になる。
    /// 受信トラックの登録自体は DTLS 接続後に行われるため、ここでは
    /// SDP 交渉の成立までを検証する（メディア実証は tests/call.rs）。
    #[tokio::test(flavor = "current_thread")]
    async fn browser_offer_answers_h264_sendrecv() {
        let peer = make_test_peer().await;
        peer.pc
            .set_remote_description(RTCSessionDescription::offer(chrome_like_offer(true)).unwrap())
            .await
            .unwrap();
        let answer = peer.pc.create_answer(None).await.unwrap();
        peer.pc.set_local_description(answer.clone()).await.unwrap();
        let video = video_section(&answer.sdp);
        assert!(video.starts_with(" 9 UDP/TLS/RTP/SAVPF 102"), "{video}");
        assert!(video.contains("a=sendrecv"), "{video}");
        assert!(video.contains("a=mid:1"), "{video}");
        assert!(video.contains("a=ssrc:"), "映像SSRCが宣言されていない");
        // transceiver の対応付け: mid 0=audio / 1=video、どちらも sendrecv
        let transceivers = peer.pc.get_transceivers().await;
        assert_eq!(transceivers.len(), 2);
        for t in &transceivers {
            assert_eq!(
                t.current_direction(),
                webrtc::rtp_transceiver::rtp_transceiver_direction::RTCRtpTransceiverDirection::Sendrecv
            );
        }
        let _ = peer.pc.close().await;
    }

    /// 画面共有不通の回帰ガード: ブラウザ版は交渉時点で実トラックが
    /// 無い枠にダミートラックを付けて SSRC を宣言しなければならず
    /// （未宣言SSRCのRTPは webrtc-rs が捨てる）、共有成功時に
    /// エラー表示を消し、キャンセルは穏やかに伝えなければならない。
    #[test]
    fn web_client_declares_ssrc_and_clears_share_error() {
        let html = include_str!("../../../web/index.html");
        assert!(html.contains("dummyVideoTrack"), "映像ダミートラックが無い");
        assert!(html.contains("dummyAudioTrack"), "音声ダミートラックが無い");
        assert!(html.contains("captureStream(0)"));
        assert!(
            html.contains("addTransceiver(videoTrack||\"video\""),
            "映像枠にトラックを付けず交渉している"
        );
        assert!(
            html.contains("addTransceiver(audioTrack||\"audio\""),
            "音声枠にトラックを付けず交渉している"
        );
        assert!(html.contains("notice(\"\"); // 成功したらエラー表示は消す"));
        assert!(html.contains("画面共有はキャンセルしたよ"));
        // シグナル競合対策: 相手ごとの直列化と ICE 候補の保留。
        assert!(html.contains("signalChains"), "シグナル直列化が無い");
        assert!(html.contains("pendingIce"), "ICE候補の保留が無い");
        assert!(html.contains("flushPendingIce"));
        // 静止画面で NO INPUT SIGNAL にしない・presence stale は15秒。
        assert!(!html.contains("45000"), "presence stale が45秒のまま");
        assert!(html.contains("const live=p.info.sharing&&hasFrame;"));
    }

    #[test]
    fn room_full_retry_only_after_join_within_window() {
        assert!(!room_full_should_retry(false, None));
        assert!(room_full_should_retry(true, None));
        assert!(room_full_should_retry(true, Some(Duration::from_secs(90))));
        assert!(!room_full_should_retry(
            true,
            Some(Duration::from_secs(151))
        ));
    }

    #[test]
    fn error_disposition_preserves_room_full_reason() {
        use ErrorDisposition::*;
        // 入室前の満員は入室失敗として理由を返す（RejectJoin）。
        assert_eq!(
            error_disposition("room_full", true, false, None),
            RejectJoin
        );
        // 入室済み後の満員は残像対策で再試行し、窓を過ぎたら理由付き終了。
        assert_eq!(
            error_disposition("room_full", false, true, None),
            RetryRoomFull
        );
        assert_eq!(
            error_disposition("room_full", false, true, Some(Duration::from_secs(90))),
            RetryRoomFull
        );
        assert_eq!(
            error_disposition("room_full", false, true, Some(Duration::from_secs(151))),
            Terminal
        );
        // その他のエラー: 入室前は入室失敗、入室後は表示のみ。
        assert_eq!(
            error_disposition("broker_refused", true, false, None),
            RejectJoin
        );
        assert_eq!(
            error_disposition("broker_refused", false, true, None),
            ShowOnly
        );
    }

    #[test]
    fn pending_chats_are_capped_dropping_oldest() {
        let mut pending = VecDeque::new();
        for i in 0..MAX_PENDING_CHATS + 5 {
            let dropped = push_pending_chat(&mut pending, format!("m{i}"));
            assert_eq!(dropped, i >= MAX_PENDING_CHATS);
        }
        assert_eq!(pending.len(), MAX_PENDING_CHATS);
        assert_eq!(pending.front().map(String::as_str), Some("m5"));
    }

    #[test]
    fn flush_pending_chats_keeps_unsent_until_transport_accepts() {
        // 輸送キュー満杯の間は ChatSent を出さず保持し、空いたら
        // 順番どおり渡して初めて ChatSent を出す。
        let (out_tx, mut out_rx) = mpsc::channel::<ClientMessage>(1);
        let (event_tx, mut event_rx) = mpsc::channel::<CallEvent>(4);
        out_tx.try_send(ClientMessage::Ping).unwrap();
        let mut pending = VecDeque::from(["1".to_string(), "2".to_string()]);
        let start = Instant::now();
        let mut pacer = ChatSendPacer::new(start);
        flush_pending_chats(&mut pending, &mut pacer, &out_tx, &event_tx, start);
        assert_eq!(pending.len(), 2);
        assert!(event_rx.try_recv().is_err());
        assert!(matches!(out_rx.try_recv(), Ok(ClientMessage::Ping)));
        flush_pending_chats(&mut pending, &mut pacer, &out_tx, &event_tx, start);
        assert_eq!(pending.len(), 1);
        assert!(matches!(
            out_rx.try_recv(),
            Ok(ClientMessage::Chat { text }) if text == "1"
        ));
        assert!(matches!(
            event_rx.try_recv(),
            Ok(CallEvent::ChatSent(text)) if text == "1"
        ));
        flush_pending_chats(&mut pending, &mut pacer, &out_tx, &event_tx, start);
        assert!(pending.is_empty());
        assert!(matches!(
            event_rx.try_recv(),
            Ok(CallEvent::ChatSent(text)) if text == "2"
        ));
    }

    #[test]
    fn flush_pending_chats_paces_burst_of_eight_then_one_per_400ms() {
        // 保留分・リアクション連打の一斉投入でも、受信側レート制限と
        // 同じバースト8通までしか即時送らず、以降は400msで1通ずつ送る。
        let (out_tx, mut out_rx) = mpsc::channel::<ClientMessage>(64);
        let (event_tx, mut event_rx) = mpsc::channel::<CallEvent>(64);
        let mut pending: VecDeque<String> = (0..12).map(|i| format!("m{i}")).collect();
        let start = Instant::now();
        let mut pacer = ChatSendPacer::new(start);
        flush_pending_chats(&mut pending, &mut pacer, &out_tx, &event_tx, start);
        assert_eq!(pending.len(), 4);
        assert_eq!(pending.front().map(String::as_str), Some("m8"));
        // 400ms未満ではまだ回復しない（tick の送り直しでも送れない）。
        flush_pending_chats(
            &mut pending,
            &mut pacer,
            &out_tx,
            &event_tx,
            start + Duration::from_millis(399),
        );
        assert_eq!(pending.len(), 4);
        // ちょうど400msで1通分だけ回復する。
        flush_pending_chats(
            &mut pending,
            &mut pacer,
            &out_tx,
            &event_tx,
            start + Duration::from_millis(400),
        );
        assert_eq!(pending.len(), 3);
        assert_eq!(pending.front().map(String::as_str), Some("m9"));
        // 長く待てばバースト分まで回復するが、それ以上は溜まらない。
        flush_pending_chats(
            &mut pending,
            &mut pacer,
            &out_tx,
            &event_tx,
            start + Duration::from_secs(60),
        );
        assert!(pending.is_empty());
        // 送れた分だけ ChatSent が順番どおり出る。
        let mut sent = Vec::new();
        while let Ok(msg) = out_rx.try_recv() {
            if let ClientMessage::Chat { text } = msg {
                sent.push(text);
            }
        }
        assert_eq!(sent.len(), 12);
        assert_eq!(sent.first().map(String::as_str), Some("m0"));
        assert_eq!(sent.last().map(String::as_str), Some("m11"));
        let mut reported = 0;
        while let Ok(event) = event_rx.try_recv() {
            assert!(matches!(event, CallEvent::ChatSent(_)));
            reported += 1;
        }
        assert_eq!(reported, 12);
    }

    #[test]
    fn flush_pending_chats_does_not_consume_token_when_transport_full() {
        // 輸送キュー満杯で送れなかった分はトークンを消費しない
        // （空いた直後にバースト分をそのまま送れる）。
        let (out_tx, mut out_rx) = mpsc::channel::<ClientMessage>(1);
        let (event_tx, _event_rx) = mpsc::channel::<CallEvent>(64);
        out_tx.try_send(ClientMessage::Ping).unwrap();
        let mut pending: VecDeque<String> = (0..10).map(|i| format!("m{i}")).collect();
        let start = Instant::now();
        let mut pacer = ChatSendPacer::new(start);
        flush_pending_chats(&mut pending, &mut pacer, &out_tx, &event_tx, start);
        assert_eq!(pending.len(), 10);
        assert!(matches!(out_rx.try_recv(), Ok(ClientMessage::Ping)));
        // キュー容量1なので1通ずつしか渡せないが、ペーシングでは
        // 8通目まで止まらない（満杯時の試行でトークンを失っていない）。
        for expected_remaining in (2..10).rev() {
            flush_pending_chats(&mut pending, &mut pacer, &out_tx, &event_tx, start);
            assert_eq!(pending.len(), expected_remaining);
            assert!(matches!(out_rx.try_recv(), Ok(ClientMessage::Chat { .. })));
        }
        // 9通目はペーシング待ちになる。
        flush_pending_chats(&mut pending, &mut pacer, &out_tx, &event_tx, start);
        assert_eq!(pending.len(), 2);
    }

    #[test]
    fn send_chat_validates_and_reports_queue_full() {
        let (cmd_tx, mut cmd_rx) = mpsc::channel(1);
        let (_event_tx, event_rx) = mpsc::channel(1);
        let handle = CallHandle {
            cmd: cmd_tx,
            gate: Arc::new(MediaGate::new(ScreenShareProfile::HD_60)),
            events: event_rx,
            peer_id: "peer-1".into(),
            peers: Vec::new(),
        };
        assert!(!handle.send_chat("   "));
        assert!(!handle.send_chat(&"あ".repeat(201)));
        assert!(handle.send_chat("  👍 "));
        match cmd_rx.try_recv() {
            Ok(Command::Chat(text)) => assert_eq!(text, "👍"),
            _ => panic!("chat command not queued"),
        }
        // キュー満杯なら false（UI は自分のログにも出さない）。
        assert!(handle.send_chat("1"));
        assert!(!handle.send_chat("2"));
    }

    #[test]
    fn screen_frame_generation_invalidated_by_stop_and_restart() {
        // 停止→即再開では世代が進み、停止前の保持フレームは送れない。
        let gate = MediaGate::new(ScreenShareProfile::HD_60);
        gate.sharing.store(true, Ordering::SeqCst);
        let retained_generation = gate.screen_generation.load(Ordering::SeqCst);
        assert!(gate.screen_frame_current(retained_generation));
        // 停止
        gate.sharing.store(false, Ordering::SeqCst);
        gate.screen_generation.fetch_add(1, Ordering::SeqCst);
        assert!(!gate.screen_frame_current(retained_generation));
        // 即再開しても旧世代は戻らない
        gate.sharing.store(true, Ordering::SeqCst);
        gate.screen_generation.fetch_add(1, Ordering::SeqCst);
        assert!(!gate.screen_frame_current(retained_generation));
        let fresh = gate.screen_generation.load(Ordering::SeqCst);
        assert!(gate.screen_frame_current(fresh));
    }

    #[test]
    fn reconnect_delay_backs_off_and_caps() {
        assert_eq!(reconnect_delay_secs(1), 1);
        assert_eq!(reconnect_delay_secs(2), 2);
        assert_eq!(reconnect_delay_secs(3), 4);
        assert_eq!(reconnect_delay_secs(4), 8);
        assert_eq!(reconnect_delay_secs(5), 15);
        assert_eq!(reconnect_delay_secs(100), 15);
    }

    #[test]
    fn pcm_buffer_is_capped_and_drops_oldest() {
        let mut buffer = Vec::new();
        // 1秒分を一気に積んでも上限（200ms）までしか残らない。
        push_pcm_capped(&mut buffer, &vec![1i16; 48_000]);
        assert_eq!(buffer.len(), MAX_PCM_BUFFER_SAMPLES);
        // 新しい音声が優先され、古い方は捨てられる。
        push_pcm_capped(&mut buffer, &vec![2i16; MAX_PCM_BUFFER_SAMPLES]);
        assert!(buffer.iter().all(|&s| s == 2));
    }

    #[test]
    fn mute_gate_invalidates_queued_audio() {
        // キューに滞留した音声の世代は、ミュートで無効になる。
        let gate = MediaGate::new(ScreenShareProfile::HD_60);
        let queued_generation = gate.audio_generation.load(Ordering::SeqCst);
        assert!(!gate.muted.load(Ordering::SeqCst));
        gate.muted.store(true, Ordering::SeqCst);
        gate.audio_generation.fetch_add(1, Ordering::SeqCst);
        assert_ne!(
            queued_generation,
            gate.audio_generation.load(Ordering::SeqCst)
        );
        // ミュート解除後の新しい音声は新世代で通る。
        gate.muted.store(false, Ordering::SeqCst);
        gate.audio_generation.fetch_add(1, Ordering::SeqCst);
        let fresh_generation = gate.audio_generation.load(Ordering::SeqCst);
        assert_ne!(queued_generation, fresh_generation);
    }

    #[test]
    fn pcm_level_range() {
        assert_eq!(pcm_level(&[]), 0.0);
        assert_eq!(pcm_level(&[0; 960]), 0.0);
        let loud = pcm_level(&[i16::MAX; 960]);
        assert!(loud > 0.99);
        let quiet = pcm_level(&[100; 960]);
        assert!(quiet > 0.0 && quiet < loud);
    }
}
