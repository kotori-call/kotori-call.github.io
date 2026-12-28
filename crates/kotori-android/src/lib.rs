//! Kotori Call Android ネイティブコア。
//!
//! Kotlin シェル（android/）は権限・MediaProjection・前面サービス・
//! マイク/スピーカー/画面フレーム取得など Android 固有の最小限だけを担当し、
//! 通話ロジックは共通クライアント（kotori-client）に置く。
//! ここはその JNI ブリッジ: NativeBridge.kt の各 external fun に対応する。
//!
//! スレッド方針:
//! - joinRoom は接続完了までブロックする（最大15秒）。Kotlin 側は
//!   バックグラウンドスレッドから呼ぶこと。
//! - 受信イベントは tokio タスクで受け、共有状態（ステータス文字列の元、
//!   再生用PCMバッファ、最新RGBAフレーム）に溜める。
//! - Kotlin 側は pollAudioPcm / pollVideoFrame / statusText / chatLog で取り出す。

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use jni::objects::{JByteArray, JObject, JShortArray, JString};
use jni::sys::{jboolean, jbyteArray, jint, jlong, jshortArray, jstring};
use jni::JNIEnv;
use kotori_client::media::H264Decoder;
use kotori_client::{join_room, CallConfig, CallEvent, CallHandle, ShareProfile};
use kotori_core::{AdaptiveController, DeviceTier};
use kotori_protocol::{validate_display_name, PeerId, PeerInfo, RoomCode};
use tokio::runtime::Runtime;

/// MediaPad M5 (Kirin 960) は Modest 扱い: 720p/60fps から開始し、苦しければ落とす。
pub fn default_controller() -> AdaptiveController {
    AdaptiveController::new(DeviceTier::Modest)
}

/// 再生バッファの上限（48kHz で1秒分）。溜まりすぎたら古い方を捨てる。
const MAX_PLAYBACK_SAMPLES: usize = 48_000;
/// pollAudioPcm 1回で渡す最大サンプル数（100ms分）。
const MAX_POLL_SAMPLES: usize = 4_800;
/// 画面フレームをクライアントへ渡す最小間隔（60fps上限。キュー肥大防止）。
const MIN_SCREEN_INTERVAL: Duration = Duration::from_millis(16);
/// 共有中でもこの時間フレームが来なければ NO INPUT SIGNAL とする。
/// 送信側 keepalive（約1.2秒間隔）で静止画面でもフレームは届く前提。
const NO_INPUT_FRAME_TIMEOUT: Duration = Duration::from_secs(4);
/// チャットログの保持件数（最新50件）。Activity再生成でもRust側から復元できる。
const MAX_CHAT_LINES: usize = 50;
/// 1件のチャット本文の上限（文字数）。共通側（200文字）と揃える。
const MAX_CHAT_CHARS: usize = 200;
/// エラー表示（note）を残す時間。過ぎたら古いエラーとして消す
/// （再接続中などの状態表示は消さない。iOS版と揃える）。
const ERROR_NOTE_TTL: Duration = Duration::from_secs(15);

/// イベント受信タスクと JNI 関数で共有する状態。
struct Shared {
    /// 通話の世代番号。join / leave のたびに進む。古い世代の
    /// event_loop が遅れて届いたイベント（特に Disconnected）で
    /// 再入室後の状態を上書きしないための照合用。reset では戻さない。
    generation: u64,
    /// 接続中・接続失敗・切断などの一言。入室中は空かエラー文。
    note: String,
    /// note を設定した時刻（エラー表示の期限切れ判定用）。
    note_since: Option<Instant>,
    joined: bool,
    self_id: String,
    /// 入室時に確定した自分の表示名（「テスト（自分）」表示用）。
    self_name: String,
    peers: Vec<PeerInfo>,
    connected: Vec<PeerId>,
    self_speaking: bool,
    self_level: f32,
    speaking: Vec<PeerId>,
    muted: bool,
    sharing: bool,
    /// 再生待ちPCM（48kHzモノラル、ミックス済み）。
    audio: VecDeque<i16>,
    /// 送信者ごとの音声末尾位置（バッファ先頭基準）。同じ人の
    /// 連続フレームを重ねず、別人の同時刻分だけミックスするため。
    audio_sender_ends: Vec<(String, usize)>,
    /// 最新の相手画面（RGBA）。pollVideoFrame で取り出したら消える。
    video: Option<(u32, u32, Vec<u8>)>,
    /// 最新フレームの寸法（video の中身と対で保持する）。
    video_dims: (u32, u32),
    /// チャットログ（最新50件、「名前: 本文」形式で整形済み）。
    /// Kotlin側インスタンスではなくここに置くことで、Activity再生成後も
    /// そのまま復元できる。自分が送った分もここへ入れる。
    chat_log: VecDeque<String>,
    /// チャットログの世代。変化したときだけ Kotlin が chatLog を読み直す。
    /// reset でも進める（退出・切断で表示を消すため）。戻さない。
    chat_revision: u64,
    /// 相手画面スロットの持ち主。同時に複数人が共有しても表示は
    /// 最初に共有した相手に固定し、混線させない（止めたら次の人へ）。
    screen_owner: Option<PeerId>,
    /// スロット持ち主が変わるたびに進む。UI側は変化で古い画面を消す。
    video_epoch: u64,
    /// 現在の持ち主のフレームを一度でも表示したか。
    video_shown: bool,
    /// 現在の持ち主の最終フレーム受信時刻（フレーム途絶の判定用）。
    last_video_frame_at: Option<Instant>,
    /// この入室で誰かが共有したことがあるか（NO INPUT SIGNAL 判定用）。
    ever_shared: bool,
    last_screen_sent: Option<Instant>,
}

/// チャット表示用の現在時刻（JST、HH:MM）。ブラウザ版と揃える。
fn chat_time_hhmm() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let jst = (secs + 9 * 3600) % 86400;
    format!("{:02}:{:02}", jst / 3600, (jst % 3600) / 60)
}

/// 表示名の中の状態マーカー文字列にゼロ幅スペースを挟み、Kotlin/Swift 側の
/// statusText 文字列解析（入退室差分）と衝突させない。見た目は変わらない。
/// 例: 名前「🟢 あ・🎙話してます」が発話トグルで別名に化けて
/// 入室＋退出通知が誤発火するのを防ぐ。
fn escape_status_markers(name: &str) -> String {
    let mut s = name.to_string();
    for marker in [
        "・🎙話してます",
        "・接続済",
        "・接続中…",
        "・ミュート中",
        "・画面共有中",
    ] {
        s = s.replace(marker, &marker.replacen('・', "・\u{200b}", 1));
    }
    if let Some(rest) = s.strip_prefix("🟢 ") {
        s = format!("🟢\u{200b} {rest}");
    }
    s
}

impl Shared {
    const fn new() -> Self {
        Self {
            generation: 0,
            note: String::new(),
            note_since: None,
            joined: false,
            self_id: String::new(),
            self_name: String::new(),
            peers: Vec::new(),
            connected: Vec::new(),
            self_speaking: false,
            self_level: 0.0,
            speaking: Vec::new(),
            muted: false,
            sharing: false,
            audio: VecDeque::new(),
            audio_sender_ends: Vec::new(),
            video: None,
            video_dims: (0, 0),
            chat_log: VecDeque::new(),
            chat_revision: 0,
            screen_owner: None,
            video_epoch: 0,
            video_shown: false,
            last_video_frame_at: None,
            ever_shared: false,
            last_screen_sent: None,
        }
    }

    /// 表示・接続状態を初期化する。世代番号は照合用なので保持する。
    /// NO INPUT SIGNAL の状態もここで必ずリセットする（入退室時）。
    fn set_note(&mut self, note: String) {
        self.note_since = if note.is_empty() {
            None
        } else {
            Some(Instant::now())
        };
        self.note = note;
    }

    /// 表示すべき note。エラー表示は一定時間で古いものとして消す。
    fn visible_note(&self) -> &str {
        if self.note.starts_with("エラー") {
            if let Some(since) = self.note_since {
                if since.elapsed() >= ERROR_NOTE_TTL {
                    return "";
                }
            }
        }
        &self.note
    }

    fn reset(&mut self, note: &str) {
        self.set_note(note.to_string());
        self.joined = false;
        self.self_id.clear();
        self.self_name.clear();
        self.peers.clear();
        self.connected.clear();
        self.self_speaking = false;
        self.self_level = 0.0;
        self.speaking.clear();
        self.muted = false;
        self.sharing = false;
        self.audio.clear();
        self.audio_sender_ends.clear();
        self.video = None;
        self.video_dims = (0, 0);
        self.chat_log.clear();
        self.chat_revision += 1;
        self.screen_owner = None;
        self.video_epoch += 1;
        self.video_shown = false;
        self.last_video_frame_at = None;
        self.ever_shared = false;
        self.last_screen_sent = None;
    }

    /// 共有中の相手から画面スロットの持ち主を決め直す。
    /// 持ち主が共有を止めた／退出したら次の共有者へ移し、
    /// 古いフレームは捨てる（混線・残像防止）。
    fn refresh_screen_owner(&mut self) {
        if self.peers.iter().any(|p| p.sharing) {
            self.ever_shared = true;
        }
        let owner_valid = self
            .screen_owner
            .as_ref()
            .is_some_and(|owner| self.peers.iter().any(|p| &p.peer_id == owner && p.sharing));
        if !owner_valid {
            let next = self
                .peers
                .iter()
                .find(|p| p.sharing)
                .map(|p| p.peer_id.clone());
            if next != self.screen_owner {
                self.screen_owner = next;
                self.video = None;
                self.video_dims = (0, 0);
                self.video_shown = false;
                self.last_video_frame_at = None;
                self.video_epoch += 1;
            }
        }
    }

    /// NO INPUT SIGNAL を出すべきか。
    /// - 共有中だがまだ1フレームも来ていない: 出す
    /// - 共有中でフレームが届いている（静止画面の keepalive 含む）: 出さない
    /// - 共有中でも一定時間フレームが途絶えた: 出す
    /// - 共有が止まった後（この入室で共有があった）: 出す
    /// - 誰も共有していない: 出さない
    fn no_input_signal(&self) -> bool {
        self.no_input_signal_at(Instant::now())
    }

    fn no_input_signal_at(&self, now: Instant) -> bool {
        if !self.joined {
            return false;
        }
        if self.screen_owner.is_some() {
            return !self.video_shown
                || match self.last_video_frame_at {
                    Some(at) => now.duration_since(at) >= NO_INPUT_FRAME_TIMEOUT,
                    None => true,
                };
        }
        self.ever_shared
    }

    /// デコード済みフレームを表示スロットへ入れる。入れたら true。
    /// 共有停止後に遅れて届いたフレームで持ち主を復活させたり
    /// NO INPUT SIGNAL を消したりしないよう、送信者が共有中の
    /// 場合だけ受け入れる。
    fn accept_remote_frame(
        &mut self,
        from: &PeerId,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
        now: Instant,
    ) -> bool {
        let sender_sharing = self.peers.iter().any(|p| &p.peer_id == from && p.sharing);
        if !sender_sharing {
            if self.screen_owner.as_deref() == Some(from.as_str()) {
                self.refresh_screen_owner();
            }
            return false;
        }
        if self.screen_owner.is_none() {
            // 共有状態の通知よりフレームが先に来た場合の受け皿。
            // ただし上の確認どおり、相手が共有中の時だけ採用する。
            self.screen_owner = Some(from.clone());
            self.ever_shared = true;
        }
        if self.screen_owner.as_deref() != Some(from.as_str()) {
            // 同時共有の混線防止。デコード自体は全員分続けるので、
            // 持ち主が交代しても次のフレームからすぐ表示できる。
            return false;
        }
        self.video_dims = (width, height);
        self.video = Some((width, height, rgba));
        self.video_shown = true;
        self.last_video_frame_at = Some(now);
        true
    }

    /// チャット1件をログへ足す。空・空白だけは捨て、長すぎる本文は切る。
    /// 改行は1件が複数行に見えて紛らわしいので空白へ寄せる。
    fn push_chat(&mut self, display_name: &str, text: &str) {
        // 制御文字（改行含む）を除去して相手側表示と揃える。
        let text: String = text
            .chars()
            .filter(|c| !c.is_control() && !matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
            .collect::<String>()
            .trim()
            .chars()
            .take(MAX_CHAT_CHARS)
            .collect();
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        let cleaned: String = display_name
            .chars()
            .filter(|c| !c.is_control() && !matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
            .collect::<String>()
            .trim()
            .to_string();
        // 自分の表示は「名前（自分）」。32文字切りで接尾辞が消えないよう、
        // 接尾辞の分だけ名前側を短く切る。
        const SELF_SUFFIX: &str = "（自分）";
        let name: String = if let Some(base) = cleaned.strip_suffix(SELF_SUFFIX) {
            let base = base.trim_end();
            let base = if base.is_empty() { "テスト" } else { base };
            let base: String = base
                .chars()
                .take(32 - SELF_SUFFIX.chars().count())
                .collect();
            format!("{base}{SELF_SUFFIX}")
        } else {
            cleaned.chars().take(32).collect()
        };
        let name = if name.is_empty() { "テスト" } else { &name };
        self.chat_log
            .push_back(format!("[{}] {name}: {text}", chat_time_hhmm()));
        while self.chat_log.len() > MAX_CHAT_LINES {
            self.chat_log.pop_front();
        }
        self.chat_revision += 1;
    }

    /// 相手と接続が張れたら、古いエラー・再接続中の表示は役目終了。
    /// 再接続後に「自動で再接続します…」が残り続けないようにする。
    fn clear_note_on_connected(&mut self) {
        if self.note.starts_with("エラー")
            || self.note.contains("張り直し")
            || self.note.contains("接続できません")
            || self.note.contains("再接続")
            || self.note.contains("切断されました")
        {
            self.note.clear();
            self.note_since = None;
        }
    }

    fn status_text(&self) -> String {
        if !self.joined {
            return if self.visible_note().is_empty() {
                "未接続".to_string()
            } else {
                self.visible_note().to_string()
            };
        }
        let mut text = format!("入室中（参加者{}人）", self.peers.len() + 1);
        let self_label = if self.self_name.is_empty() {
            "テスト（自分）".to_string()
        } else {
            format!("{}（自分）", escape_status_markers(&self.self_name))
        };
        let mut me = if self.self_speaking && !self.muted {
            format!("🟢 {self_label}・🎙話してます")
        } else {
            self_label
        };
        if self.muted {
            me.push_str("・ミュート中");
        } else {
            // 音量メーター（マイクが届いているか目で分かる）
            let bars = (self.self_level * 8.0).round() as usize;
            me.push_str(&format!(" 🎙{}", "▮".repeat(bars.min(8))));
        }
        if self.sharing {
            me.push_str("・画面共有中");
        }
        text.push_str(&format!("\n{me}"));
        for peer in &self.peers {
            let speaking = self.speaking.contains(&peer.peer_id) && !peer.muted;
            let mut line = if speaking {
                format!(
                    "\n🟢 {}・🎙話してます",
                    escape_status_markers(&peer.display_name)
                )
            } else {
                format!("\n{}", escape_status_markers(&peer.display_name))
            };
            line.push_str(if self.connected.contains(&peer.peer_id) {
                "・接続済"
            } else {
                "・接続中…"
            });
            if peer.muted {
                line.push_str("・ミュート中");
            }
            if peer.sharing {
                if self.screen_owner.as_deref() == Some(peer.peer_id.as_str()) {
                    line.push_str("・画面共有中（表示中）");
                } else {
                    line.push_str("・画面共有中（表示待ち）");
                }
            }
            text.push_str(&line);
        }
        if self.peers.is_empty() {
            text.push_str("\n相手の入室待ち");
        }
        if !self.visible_note().is_empty() {
            text.push_str(&format!("\n{}", self.visible_note()));
        }
        text
    }

    /// 受信PCMを再生バッファへ入れる。複数人の声は重ねてミックスする。
    fn push_audio(&mut self, from: &str, pcm: &[i16]) {
        // 送信者ごとに末尾位置を持ち、同じ人の連続フレームは連結、
        // 別人の同時刻分だけ重ねる（自分の声同士の二重再生防止）。
        if self.audio.len() > MAX_PLAYBACK_SAMPLES {
            let excess = self.audio.len() - MAX_PLAYBACK_SAMPLES;
            self.consume_audio(excess);
        }
        let start = self
            .audio_sender_ends
            .iter()
            .find(|(id, _)| id == from)
            .map(|(_, end)| *end)
            .unwrap_or(0)
            .min(self.audio.len());
        let needed = start + pcm.len();
        if needed > self.audio.len() {
            self.audio.resize(needed, 0);
        }
        for (i, &sample) in pcm.iter().enumerate() {
            let mixed = self.audio[start + i] as i32 + sample as i32;
            self.audio[start + i] = mixed.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        }
        if let Some(entry) = self.audio_sender_ends.iter_mut().find(|(id, _)| id == from) {
            entry.1 = needed;
        } else {
            if self.audio_sender_ends.len() >= 32 {
                let half = self.audio.len() / 2;
                self.audio_sender_ends.retain(|(_, end)| *end > half);
            }
            self.audio_sender_ends.push((from.to_string(), needed));
        }
        if self.audio.len() > MAX_PLAYBACK_SAMPLES {
            let excess = self.audio.len() - MAX_PLAYBACK_SAMPLES;
            self.consume_audio(excess);
        }
    }

    /// 先頭から `count` サンプル消費済みにする（送信者位置もずらす）。
    fn consume_audio(&mut self, count: usize) {
        let count = count.min(self.audio.len());
        self.audio.drain(..count);
        for (_, end) in &mut self.audio_sender_ends {
            *end = end.saturating_sub(count);
        }
        self.audio_sender_ends.retain(|(_, end)| *end > 0);
    }
}

static SHARED: Mutex<Shared> = Mutex::new(Shared::new());

struct CallState {
    runtime: Runtime,
    handle: CallHandle,
}

static CALL: Mutex<Option<CallState>> = Mutex::new(None);
static JOINING: AtomicBool = AtomicBool::new(false);
/// join / leave 全体を直列化するロック。退出完了前に再入室すると
/// 古い leave の teardown が新しい通話を殺すため、片方が終わるまで
/// もう片方は待つ（Kotlin 側でも退出中は入室ボタンを止める）。
/// iOS 版（crates/kotori-ios）と同じ仕組み。
static LIFECYCLE: Mutex<()> = Mutex::new(());

fn lock_shared() -> MutexGuard<'static, Shared> {
    SHARED.lock().unwrap_or_else(|e| e.into_inner())
}

fn lock_call() -> MutexGuard<'static, Option<CallState>> {
    CALL.lock().unwrap_or_else(|e| e.into_inner())
}

fn lock_lifecycle() -> MutexGuard<'static, ()> {
    LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner())
}

/// 世代が現行と一致するときだけ共有状態を返す。照合と反映を同じ
/// ロック区間で行うことで、確認後に再入室が割り込む隙をなくす。
/// 古い世代なら None（呼び出し側はイベントループを終了する）。
fn lock_shared_current(generation: u64) -> Option<MutexGuard<'static, Shared>> {
    let shared = lock_shared();
    (shared.generation == generation).then_some(shared)
}

/// 既存の通話があれば退出してランタイムを止める（最大300ms待つ）。
fn teardown_call() {
    let state = lock_call().take();
    if let Some(state) = state {
        state.handle.leave();
        state.runtime.shutdown_timeout(Duration::from_millis(300));
    }
}

/// 受信イベントを共有状態へ反映するタスク。
/// 世代が古くなったら（退出・再入室済み）即終了し、遅れて届いた
/// Disconnected 等で新しい通話の状態を reset しない。
async fn event_loop(mut events: tokio::sync::mpsc::Receiver<CallEvent>, generation: u64) {
    // 共有者が複数いてもデコードが混ざらないようピアごとに持つ。
    // 表示は最新フレーム1枚だけ（最後に届いた相手の画面）。
    let mut decoders: HashMap<PeerId, H264Decoder> = HashMap::new();
    while let Some(event) = events.recv().await {
        match event {
            CallEvent::Joined { peer_id, peers } => {
                let Some(mut shared) = lock_shared_current(generation) else {
                    break;
                };
                shared.joined = true;
                shared.self_id = peer_id;
                shared.peers = peers;
                shared.self_speaking = false;
                shared.self_level = 0.0;
                shared.speaking.clear();
                shared.connected.clear();
                shared.set_note(String::new());
                shared.refresh_screen_owner();
            }
            CallEvent::PeerJoined(peer) => {
                let Some(mut shared) = lock_shared_current(generation) else {
                    break;
                };
                if !shared.peers.iter().any(|p| p.peer_id == peer.peer_id) {
                    shared.peers.push(peer);
                }
                shared.refresh_screen_owner();
            }
            CallEvent::PeerLeft(peer_id) => {
                decoders.remove(&peer_id);
                let Some(mut shared) = lock_shared_current(generation) else {
                    break;
                };
                shared.peers.retain(|p| p.peer_id != peer_id);
                shared.connected.retain(|id| id != &peer_id);
                shared.speaking.retain(|id| id != &peer_id);
                shared.refresh_screen_owner();
            }
            CallEvent::PeerState(peer) => {
                let Some(mut shared) = lock_shared_current(generation) else {
                    break;
                };
                if peer.muted {
                    shared.speaking.retain(|id| id != &peer.peer_id);
                }
                if let Some(existing) = shared.peers.iter_mut().find(|p| p.peer_id == peer.peer_id)
                {
                    *existing = peer;
                } else {
                    shared.peers.push(peer);
                }
                shared.refresh_screen_owner();
            }
            CallEvent::SelfSpeaking(speaking) => {
                let Some(mut shared) = lock_shared_current(generation) else {
                    break;
                };
                shared.self_speaking = speaking && !shared.muted;
            }
            CallEvent::PeerSpeaking { peer_id, speaking } => {
                let Some(mut shared) = lock_shared_current(generation) else {
                    break;
                };
                if speaking {
                    if !shared.speaking.contains(&peer_id) {
                        shared.speaking.push(peer_id);
                    }
                } else {
                    shared.speaking.retain(|id| id != &peer_id);
                }
            }
            CallEvent::RemoteAudio { from, pcm } => {
                let Some(mut shared) = lock_shared_current(generation) else {
                    break;
                };
                shared.push_audio(&from, &pcm);
            }
            CallEvent::RemoteVideo { from, annexb } => {
                let decoder = match decoders.entry(from.clone()) {
                    std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                    std::collections::hash_map::Entry::Vacant(e) => match H264Decoder::new() {
                        Ok(decoder) => e.insert(decoder),
                        Err(_) => continue,
                    },
                };
                if let Some((width, height, rgba)) = decoder.decode_rgba(&annexb) {
                    let Some(mut shared) = lock_shared_current(generation) else {
                        break;
                    };
                    shared.accept_remote_frame(&from, width, height, rgba, Instant::now());
                }
            }
            CallEvent::PeerConnected(peer_id) => {
                let Some(mut shared) = lock_shared_current(generation) else {
                    break;
                };
                if !shared.connected.contains(&peer_id) {
                    shared.connected.push(peer_id);
                }
                shared.clear_note_on_connected();
            }
            CallEvent::Chat {
                display_name, text, ..
            } => {
                let Some(mut shared) = lock_shared_current(generation) else {
                    break;
                };
                shared.push_chat(&display_name, &text);
            }
            CallEvent::ChatSent(text) => {
                let Some(mut shared) = lock_shared_current(generation) else {
                    break;
                };
                let name = if shared.self_name.is_empty() {
                    "テスト".to_string()
                } else {
                    shared.self_name.clone()
                };
                shared.push_chat(&format!("{name}（自分）"), &text);
            }
            CallEvent::Error(message) => {
                let Some(mut shared) = lock_shared_current(generation) else {
                    break;
                };
                shared.set_note(format!("エラー: {message}"));
            }
            CallEvent::SelfLevel(level) => {
                let Some(mut shared) = lock_shared_current(generation) else {
                    break;
                };
                shared.self_level = level;
            }
            CallEvent::Reconnecting {
                attempt,
                delay_secs,
            } => {
                let Some(mut shared) = lock_shared_current(generation) else {
                    break;
                };
                shared.self_speaking = false;
                shared.self_level = 0.0;
                shared.connected.clear();
                shared.set_note(format!(
                    "切断されました。自動で再接続します…（{attempt}回目、{delay_secs}秒後）"
                ));
            }
            CallEvent::Disconnected(reason) => {
                let Some(mut shared) = lock_shared_current(generation) else {
                    break;
                };
                shared.reset(reason.as_deref().unwrap_or("切断されました"));
            }
        }
    }
}

fn java_string(env: &JNIEnv, text: &str) -> jstring {
    match env.new_string(text) {
        Ok(s) => s.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

fn read_string(env: &mut JNIEnv, value: &JString) -> Option<String> {
    env.get_string(value).ok().map(Into::into)
}

/// NativeBridge.version() に対応。JNI疎通確認用。
#[no_mangle]
pub extern "system" fn Java_app_kotoricall_NativeBridge_version(
    env: JNIEnv,
    _this: JObject,
) -> jstring {
    java_string(&env, concat!("kotori-core ", env!("CARGO_PKG_VERSION")))
}

/// NativeBridge.generateRoomCode() に対応。「部屋を作る」用の秘密コード（20文字、ログイン不要モード用）。
#[no_mangle]
pub extern "system" fn Java_app_kotoricall_NativeBridge_generateRoomCode(
    env: JNIEnv,
    _this: JObject,
) -> jstring {
    java_string(&env, RoomCode::generate_secret().as_str())
}

/// NativeBridge.joinRoom(serverUrl, roomCode, displayName) に対応。
/// 接続完了（または失敗）までブロックするので、Kotlin 側は別スレッドで呼ぶこと。
#[no_mangle]
pub extern "system" fn Java_app_kotoricall_NativeBridge_joinRoom(
    mut env: JNIEnv,
    _this: JObject,
    server_url: JString,
    room_code: JString,
    display_name: JString,
) -> jboolean {
    let (Some(server_url), Some(room_code), Some(display_name)) = (
        read_string(&mut env, &server_url),
        read_string(&mut env, &room_code),
        read_string(&mut env, &display_name),
    ) else {
        return 0;
    };
    if JOINING.swap(true, Ordering::SeqCst) {
        return 0; // 接続処理中
    }
    // 退出処理中なら完了まで待ってから入る（古い退出に殺されない）。
    let _lifecycle = lock_lifecycle();
    let ok = join_room_blocking(&server_url, &room_code, &display_name);
    JOINING.store(false, Ordering::SeqCst);
    ok as jboolean
}

/// 入室前に表示名を相手に見える形へ正規化する。ゼロ幅・書式文字
/// （Cf系）だけの名前は除去後に空になるので、空欄と同じ「テスト」で
/// 入る（見えない名前のまま入室が失敗したり、自分の画面だけ
/// ゼロ幅文字が残ったりしないように、入室前にここで揃える）。
fn normalize_display_name(raw: &str) -> String {
    validate_display_name(raw).unwrap_or_else(|_| "テスト".to_string())
}

/// LIFECYCLE ロック保持中に呼ぶこと（join / leave の直列化）。
fn join_room_blocking(server_url: &str, room_code: &str, display_name: &str) -> bool {
    let display_name = normalize_display_name(display_name);
    teardown_call();
    // 世代を進めて旧 event_loop を無効化してから状態を初期化する。
    let generation = {
        let mut shared = lock_shared();
        shared.generation += 1;
        shared.reset("接続中…");
        shared.generation
    };

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            lock_shared().reset(&format!("接続失敗: {e}"));
            return false;
        }
    };

    let mut handle = match runtime.block_on(join_room(
        server_url,
        room_code,
        &display_name,
        CallConfig::default(),
    )) {
        Ok(handle) => handle,
        Err(e) => {
            lock_shared().reset(&format!("接続失敗: {e}"));
            runtime.shutdown_background();
            return false;
        }
    };

    {
        let mut shared = lock_shared();
        shared.joined = true;
        shared.self_id = handle.peer_id.clone();
        // 自分の表示名も入室時に正規化した形（相手に見える形）で持つ。
        shared.self_name = display_name;
        shared.peers = handle.peers.clone();
        shared.set_note(String::new());
        shared.refresh_screen_owner();
    }
    // CallHandle のコマンド用ハンドルは保持したまま、イベント受信だけ取り出す。
    let (_dummy_tx, dummy_rx) = tokio::sync::mpsc::channel::<CallEvent>(1);
    let events = std::mem::replace(&mut handle.events, dummy_rx);
    runtime.spawn(event_loop(events, generation));

    *lock_call() = Some(CallState { runtime, handle });
    true
}

/// NativeBridge.leaveRoom() に対応。ランタイム終了を少し待つので別スレッド推奨。
#[no_mangle]
pub extern "system" fn Java_app_kotoricall_NativeBridge_leaveRoom(_env: JNIEnv, _this: JObject) {
    // 入室処理中なら完了まで待ってから出る。再入室側もこのロックで待つ。
    // 接続中のキャンセルもこの経路（join 完了後に即 teardown される）。
    let _lifecycle = lock_lifecycle();
    // 先に世代を進め、退出に伴う Disconnected 等の遅延イベントを無効化する。
    lock_shared().generation += 1;
    teardown_call();
    lock_shared().reset("退出しました");
}

/// NativeBridge.setMuted(muted) に対応。
#[no_mangle]
pub extern "system" fn Java_app_kotoricall_NativeBridge_setMuted(
    _env: JNIEnv,
    _this: JObject,
    muted: jboolean,
) {
    let muted = muted != 0;
    {
        let mut shared = lock_shared();
        shared.muted = muted;
        if muted {
            shared.self_speaking = false;
        }
    }
    if let Some(state) = lock_call().as_ref() {
        state.handle.set_muted(muted);
    }
}

/// NativeBridge.setSharing(sharing) に対応。プロファイルは MediaPad M5 向け 720p/60fps。
#[no_mangle]
pub extern "system" fn Java_app_kotoricall_NativeBridge_setSharing(
    _env: JNIEnv,
    _this: JObject,
    sharing: jboolean,
) {
    let sharing = sharing != 0;
    {
        let mut shared = lock_shared();
        shared.sharing = sharing;
        if !sharing {
            shared.last_screen_sent = None;
        }
    }
    if let Some(state) = lock_call().as_ref() {
        state.handle.set_sharing(sharing, ShareProfile::HD_60);
    }
}

/// NativeBridge.sendAudioPcm(pcm) に対応。48kHz モノラル PCM16。
#[no_mangle]
pub extern "system" fn Java_app_kotoricall_NativeBridge_sendAudioPcm(
    env: JNIEnv,
    _this: JObject,
    pcm: JShortArray,
) {
    let Ok(len) = env.get_array_length(&pcm) else {
        return;
    };
    if len <= 0 {
        return;
    }
    let mut buf = vec![0i16; len as usize];
    if env.get_short_array_region(&pcm, 0, &mut buf).is_err() {
        return;
    }
    if let Some(state) = lock_call().as_ref() {
        state.handle.send_audio_pcm(buf);
    }
}

/// NativeBridge.sendScreenFrame(rgba, width, height) に対応。
/// Android の RGBA_8888 を BGRA へ変換してクライアントへ渡す。
#[no_mangle]
pub extern "system" fn Java_app_kotoricall_NativeBridge_sendScreenFrame(
    env: JNIEnv,
    _this: JObject,
    rgba: JByteArray,
    width: jint,
    height: jint,
) {
    if width <= 0 || height <= 0 {
        return;
    }
    // 60fps上限で間引く（クライアント側のペーサより手前でキュー肥大を防ぐ）。
    {
        let mut shared = lock_shared();
        if !shared.sharing {
            return;
        }
        let now = Instant::now();
        if let Some(last) = shared.last_screen_sent {
            if now.duration_since(last) < MIN_SCREEN_INTERVAL {
                return;
            }
        }
        shared.last_screen_sent = Some(now);
    }
    let Ok(mut data) = env.convert_byte_array(&rgba) else {
        return;
    };
    let expected = width as usize * height as usize * 4;
    if data.len() < expected {
        return;
    }
    data.truncate(expected);
    for pixel in data.chunks_exact_mut(4) {
        pixel.swap(0, 2); // R <-> B
    }
    if let Some(state) = lock_call().as_ref() {
        state
            .handle
            .send_screen_bgra(data, width as u32, height as u32);
    }
}

/// NativeBridge.sendChat(text) に対応。チャット（リアクション絵文字含む）を送る。
/// 送れたら自分の分もチャットログへ入れて true。未入室・空文・送信失敗は false。
#[no_mangle]
pub extern "system" fn Java_app_kotoricall_NativeBridge_sendChat(
    mut env: JNIEnv,
    _this: JObject,
    text: JString,
) -> jboolean {
    let Some(text) = read_string(&mut env, &text) else {
        return 0;
    };
    let text = text.trim().to_string();
    if text.is_empty() {
        return 0;
    }
    // 自分の分の表示は ChatSent イベント側で行う（世代チェック付き）。
    // ここでは未入室チェックと送信結果だけを見る。
    if !lock_shared().joined {
        return 0;
    }
    let sent = match lock_call().as_ref() {
        Some(state) => state.handle.send_chat(&text),
        None => false,
    };
    if sent {
        1
    } else {
        0
    }
}

/// NativeBridge.chatLog() に対応。チャットログ（最新50件、改行区切り）。
#[no_mangle]
pub extern "system" fn Java_app_kotoricall_NativeBridge_chatLog(
    env: JNIEnv,
    _this: JObject,
) -> jstring {
    let text = {
        let shared = lock_shared();
        shared
            .chat_log
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    };
    java_string(&env, &text)
}

/// NativeBridge.chatRevision() に対応。チャットログの世代。
/// Kotlin側は変化したときだけ chatLog() を読み直す。
#[no_mangle]
pub extern "system" fn Java_app_kotoricall_NativeBridge_chatRevision(
    _env: JNIEnv,
    _this: JObject,
) -> jlong {
    lock_shared().chat_revision as jlong
}

/// NativeBridge.pollAudioPcm() に対応。再生用PCMを取り出す（無ければ空配列）。
#[no_mangle]
pub extern "system" fn Java_app_kotoricall_NativeBridge_pollAudioPcm(
    env: JNIEnv,
    _this: JObject,
) -> jshortArray {
    let pcm: Vec<i16> = {
        let mut shared = lock_shared();
        let take = shared.audio.len().min(MAX_POLL_SAMPLES);
        let pcm: Vec<i16> = shared.audio.iter().take(take).copied().collect();
        shared.consume_audio(take);
        pcm
    };
    let Ok(array) = env.new_short_array(pcm.len() as jint) else {
        return std::ptr::null_mut();
    };
    if !pcm.is_empty() && env.set_short_array_region(&array, 0, &pcm).is_err() {
        return std::ptr::null_mut();
    }
    array.into_raw()
}

/// NativeBridge.isJoined() に対応。サーバー側で切断された場合に
/// Kotlin 側の入室中表示・ボタンを戻すための同期用。
#[no_mangle]
pub extern "system" fn Java_app_kotoricall_NativeBridge_isJoined(
    _env: JNIEnv,
    _this: JObject,
) -> jboolean {
    lock_shared().joined as jboolean
}

/// NativeBridge.statusText() に対応。参加者・接続状態の表示用文字列。
#[no_mangle]
pub extern "system" fn Java_app_kotoricall_NativeBridge_statusText(
    env: JNIEnv,
    _this: JObject,
) -> jstring {
    let text = lock_shared().status_text();
    java_string(&env, &text)
}

/// NativeBridge.pollVideoFrame() に対応。最新の相手画面（無ければ null）。
/// 先頭8バイトに幅・高さ（各4バイト、ビッグエンディアン）を付け、
/// 続けて RGBA 本体を返す。寸法を別呼び出しで読むと、フレーム取得と
/// 寸法取得の間に共有停止・持ち主交代が割り込んで寸法だけ 0 や別寸法に
/// なる（取得済みフレームを捨てる）ため、1回の呼び出しで原子的に渡す。
#[no_mangle]
pub extern "system" fn Java_app_kotoricall_NativeBridge_pollVideoFrame(
    env: JNIEnv,
    _this: JObject,
) -> jbyteArray {
    let frame = lock_shared().video.take();
    let Some((width, height, rgba)) = frame else {
        return std::ptr::null_mut();
    };
    let packed = pack_video_frame(width, height, &rgba);
    match env.byte_array_from_slice(&packed) {
        Ok(array) => array.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

/// フレームへ寸法ヘッダ（幅・高さ各4バイトBE）を付ける。
fn pack_video_frame(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    let mut packed = Vec::with_capacity(8 + rgba.len());
    packed.extend_from_slice(&width.to_be_bytes());
    packed.extend_from_slice(&height.to_be_bytes());
    packed.extend_from_slice(rgba);
    packed
}

/// NativeBridge.noInputSignal() に対応。NO INPUT SIGNAL 表示の要否。
/// 判定は Rust 側（共有状態とフレーム有無）で完結させる。
#[no_mangle]
pub extern "system" fn Java_app_kotoricall_NativeBridge_noInputSignal(
    _env: JNIEnv,
    _this: JObject,
) -> jboolean {
    lock_shared().no_input_signal() as jboolean
}

/// NativeBridge.videoEpoch() に対応。画面スロット持ち主の世代。
/// 変化したら Kotlin 側は古い画面（残像）を消す。
#[no_mangle]
pub extern "system" fn Java_app_kotoricall_NativeBridge_videoEpoch(
    _env: JNIEnv,
    _this: JObject,
) -> jlong {
    lock_shared().video_epoch as jlong
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_display_name_defaults_zero_width_only_to_test() {
        // ゼロ幅・書式文字だけ／空欄は「テスト」、混入分は除去して残す。
        for invisible in [
            "\u{200b}",
            "\u{200c}\u{200d}",
            "\u{2060}",
            "\u{feff}",
            "",
            "   ",
        ] {
            assert_eq!(normalize_display_name(invisible), "テスト", "{invisible:?}");
        }
        assert_eq!(normalize_display_name(" あ\u{200b}お\u{feff} "), "あお");
    }

    #[test]
    fn audio_mixes_overlapping_frames_and_caps_buffer() {
        let mut shared = Shared::new();
        shared.push_audio("a", &[1000; 960]);
        shared.push_audio("b", &[2000; 960]); // 別送信者は同じ位置に重なる
        assert_eq!(shared.audio.len(), 960);
        assert_eq!(shared.audio[0], 3000);
        shared.push_audio("a", &[500; 960]); // 同じ送信者は末尾へ連結
        assert_eq!(shared.audio.len(), 1920);
        assert_eq!(shared.audio[960], 500);

        // 溜まりすぎたら上限で頭打ちになる
        for _ in 0..100 {
            shared.push_audio("a", &[0; 960]);
            // 再生が追いつかない状況を模すため手動で少しだけ排出
            shared.consume_audio(480);
        }
        assert!(shared.audio.len() <= MAX_PLAYBACK_SAMPLES);
    }

    #[test]
    fn reset_clears_joined_state_so_user_can_rejoin() {
        // 切断・退出後は入室中フラグや参加者が残らず、再入室できる状態に戻ること
        let mut shared = Shared::new();
        shared.joined = true;
        shared.muted = true;
        shared.sharing = true;
        shared.peers.push(PeerInfo {
            peer_id: "p1".into(),
            display_name: "あお".into(),
            muted: false,
            sharing: true,
        });
        shared.video = Some((2, 2, vec![0; 16]));
        shared.video_dims = (2, 2);

        shared.reset("切断されました");

        assert!(!shared.joined);
        assert!(!shared.muted);
        assert!(!shared.sharing);
        assert!(shared.peers.is_empty());
        assert!(shared.video.is_none());
        assert_eq!(shared.status_text(), "切断されました");
    }

    #[test]
    fn status_text_reflects_peers() {
        let mut shared = Shared::new();
        assert_eq!(shared.status_text(), "未接続");
        shared.joined = true;
        shared.peers.push(PeerInfo {
            peer_id: "p1".into(),
            display_name: "あお".into(),
            muted: true,
            sharing: false,
        });
        let text = shared.status_text();
        assert!(text.contains("参加者2人"));
        assert!(text.contains("あお・接続中…・ミュート中"));

        shared.self_speaking = true;
        shared.peers[0].muted = false;
        shared.speaking.push("p1".into());
        let text = shared.status_text();
        assert!(text.contains("🟢 テスト（自分）・🎙話してます"));
        assert!(text.contains("🟢 あお・🎙話してます・接続中…"));
    }

    #[test]
    fn status_markers_in_display_name_are_escaped() {
        // 細工した表示名が発話マーカーと衝突しない（ゼロ幅スペース入り）。
        let escaped = escape_status_markers("🟢 あ・🎙話してます・接続済");
        assert!(!escaped.starts_with("🟢 "));
        assert!(!escaped.contains("・🎙話してます"));
        assert!(!escaped.contains("・接続済"));
        assert_eq!(escape_status_markers("あお"), "あお");
    }

    #[test]
    fn screen_slot_is_fixed_and_no_input_rules() {
        let mut shared = Shared::new();
        shared.joined = true;
        let peer = |id: &str, sharing: bool| PeerInfo {
            peer_id: id.into(),
            display_name: id.into(),
            muted: false,
            sharing,
        };
        // 誰も共有していない間は NO INPUT SIGNAL を出さない。
        shared.peers = vec![peer("p1", false), peer("p2", false)];
        shared.refresh_screen_owner();
        assert!(!shared.no_input_signal());
        // p1 が共有開始: フレームが来るまでは出す、来たら静止でも出さない。
        shared.peers[0].sharing = true;
        shared.refresh_screen_owner();
        assert_eq!(shared.screen_owner.as_deref(), Some("p1"));
        assert!(shared.no_input_signal());
        shared.video_shown = true;
        shared.last_video_frame_at = Some(Instant::now());
        assert!(!shared.no_input_signal());
        // p2 も共有を始めても持ち主は p1 のまま（混線しない）。
        shared.peers[1].sharing = true;
        shared.refresh_screen_owner();
        assert_eq!(shared.screen_owner.as_deref(), Some("p1"));
        // p1 が止めたら p2 へ移り、フレーム待ちに戻る。
        shared.peers[0].sharing = false;
        shared.refresh_screen_owner();
        assert_eq!(shared.screen_owner.as_deref(), Some("p2"));
        assert!(shared.no_input_signal());
        // 全員止めたら NO INPUT SIGNAL。退出リセットで消える。
        shared.peers[1].sharing = false;
        shared.refresh_screen_owner();
        assert!(shared.no_input_signal());
        shared.reset("退出しました");
        assert!(!shared.no_input_signal());
        assert!(shared.screen_owner.is_none());
    }

    #[test]
    fn late_frame_after_share_stop_does_not_clear_no_input() {
        let mut shared = Shared::new();
        shared.joined = true;
        let peer = |id: &str, sharing: bool| PeerInfo {
            peer_id: id.into(),
            display_name: id.into(),
            muted: false,
            sharing,
        };
        let now = Instant::now();
        let frame = || vec![0u8; 16];

        // p1 が共有開始し、フレームが届けば NO INPUT SIGNAL は消える。
        shared.peers = vec![peer("p1", true), peer("p2", true)];
        shared.refresh_screen_owner();
        assert_eq!(shared.screen_owner.as_deref(), Some("p1"));
        assert!(shared.no_input_signal_at(now));
        assert!(shared.accept_remote_frame(&"p1".to_string(), 2, 2, frame(), now));
        assert!(!shared.no_input_signal_at(now));
        // keepalive 間隔（約1.2秒）では静止画面でも出ないが、
        // フレームが途絶えれば共有中でも出す。
        assert!(!shared.no_input_signal_at(now + Duration::from_millis(1_200)));
        assert!(shared.no_input_signal_at(now + NO_INPUT_FRAME_TIMEOUT));
        // 持ち主でない p2 のフレームは表示スロットに入らない。
        assert!(!shared.accept_remote_frame(&"p2".to_string(), 2, 2, frame(), now));

        // p1 が共有停止。遅れて届いたフレームで持ち主が復活したり
        // NO INPUT SIGNAL が消えたりしない。
        shared.peers[0].sharing = false;
        shared.peers[1].sharing = false;
        shared.refresh_screen_owner();
        assert!(shared.screen_owner.is_none());
        assert!(shared.no_input_signal_at(now));
        assert!(!shared.accept_remote_frame(&"p1".to_string(), 2, 2, frame(), now));
        assert!(shared.screen_owner.is_none());
        assert!(shared.no_input_signal_at(now));
        // 知らない相手のフレームも採用しない。
        assert!(!shared.accept_remote_frame(&"p9".to_string(), 2, 2, frame(), now));
        assert!(shared.screen_owner.is_none());

        // 再共有したら、フレームが来るまでは NO INPUT SIGNAL。
        shared.peers[0].sharing = true;
        shared.refresh_screen_owner();
        assert_eq!(shared.screen_owner.as_deref(), Some("p1"));
        assert!(shared.no_input_signal_at(now));
        assert!(shared.accept_remote_frame(&"p1".to_string(), 2, 2, frame(), now));
        assert!(!shared.no_input_signal_at(now));
    }

    #[test]
    fn chat_log_keeps_latest_50_and_reset_clears() {
        let mut shared = Shared::new();
        for i in 0..60 {
            shared.push_chat("あお", &format!("メッセージ{i}"));
        }
        assert_eq!(shared.chat_log.len(), MAX_CHAT_LINES);
        assert!(shared
            .chat_log
            .front()
            .unwrap()
            .ends_with("あお: メッセージ10"));
        assert!(shared
            .chat_log
            .back()
            .unwrap()
            .ends_with("あお: メッセージ59"));
        // 空文は入らず、改行は制御文字として除去される（他プラットフォームと統一）。
        let revision = shared.chat_revision;
        shared.push_chat("あお", "   ");
        assert_eq!(shared.chat_revision, revision);
        shared.push_chat("テスト（自分）", "やっほー\n🐦");
        assert!(shared
            .chat_log
            .back()
            .unwrap()
            .ends_with("テスト（自分）: やっほー🐦"));
        // 長い名前でも32文字切りで「（自分）」が消えない。
        shared.push_chat(&format!("{}（自分）", "あ".repeat(40)), "ながい");
        assert!(shared
            .chat_log
            .back()
            .unwrap()
            .ends_with(&format!("{}（自分）: ながい", "あ".repeat(28))));
        // 退出・切断の reset でログは消え、世代は進む（UIが消去に追従できる）。
        let revision = shared.chat_revision;
        shared.reset("退出しました");
        assert!(shared.chat_log.is_empty());
        assert!(shared.chat_revision > revision);
    }

    #[test]
    fn connected_clears_stale_error_and_reconnecting_note() {
        let mut shared = Shared::new();
        for stale in [
            "エラー: 何か",
            "切断されました。自動で再接続します…（1回目、2秒後）",
            "接続できませんでした",
        ] {
            shared.note = stale.to_string();
            shared.clear_note_on_connected();
            assert!(shared.note.is_empty(), "古い表示が残った: {stale}");
        }
        // 関係ない案内は消さない。
        shared.note = "接続中…".to_string();
        shared.clear_note_on_connected();
        assert_eq!(shared.note, "接続中…");
    }

    #[test]
    fn error_note_expires_and_chat_control_chars_removed() {
        let mut shared = Shared::new();
        shared.set_note("エラー: 何か".to_string());
        shared.note_since = Some(Instant::now() - ERROR_NOTE_TTL - Duration::from_secs(1));
        assert_eq!(shared.visible_note(), "");
        // 状態表示は期限切れにしない
        shared.set_note("切断されました".to_string());
        shared.note_since = Some(Instant::now() - ERROR_NOTE_TTL - Duration::from_secs(1));
        assert_eq!(shared.visible_note(), "切断されました");
        shared.push_chat("あ\u{1b}お", "や\u{7}あ\n🐦");
        assert!(shared.chat_log.back().unwrap().ends_with("あお: やあ🐦"));
    }

    #[test]
    fn packed_video_frame_carries_dimensions_atomically() {
        let packed = pack_video_frame(2, 1, &[10, 20, 30, 40, 50, 60, 70, 80]);
        assert_eq!(&packed[0..4], &2u32.to_be_bytes());
        assert_eq!(&packed[4..8], &1u32.to_be_bytes());
        assert_eq!(&packed[8..], &[10, 20, 30, 40, 50, 60, 70, 80]);
    }

    #[test]
    fn stale_generation_disconnected_does_not_reset_rejoined_state() {
        // 再入室後（世代42・入室中）に旧世代の Disconnected が遅れて
        // 届いても状態を reset しない。現行世代の切断は従来どおり効く。
        {
            let mut shared = lock_shared();
            shared.generation = 42;
            shared.joined = true;
            shared.set_note(String::new());
        }
        let runtime = Runtime::new().unwrap();
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        tx.try_send(CallEvent::Disconnected(None)).unwrap();
        drop(tx);
        runtime.block_on(event_loop(rx, 41));
        assert!(lock_shared().joined, "旧世代の切断で再入室後の状態が消えた");

        let (tx, rx) = tokio::sync::mpsc::channel(4);
        tx.try_send(CallEvent::Disconnected(None)).unwrap();
        drop(tx);
        runtime.block_on(event_loop(rx, 42));
        let mut shared = lock_shared();
        assert!(!shared.joined);
        assert_eq!(shared.generation, 42, "reset で世代が戻ってはいけない");
        shared.reset("未接続");
    }
}
