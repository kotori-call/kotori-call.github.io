//! Kotori Call iOS / iPadOS ネイティブコア。
//!
//! SwiftUI シェル（ios/）は権限・AVAudioEngine（マイク/スピーカー）・
//! ReplayKit 画面取得など Apple 固有の最小限だけを担当し、
//! 通話ロジックは共通クライアント（kotori-client）に置く。
//! ここはその C ABI ブリッジで、ios/KotoriCall/kotori_ios.h と対応する
//! （Android 版 crates/kotori-android の JNI 実装と対になる構成）。
//!
//! スレッド方針:
//! - kotori_join_room は接続完了までブロックする（最大15秒）。
//!   Swift 側はバックグラウンドキューから呼ぶこと。
//! - 受信イベントは tokio タスクで受け、共有状態（ステータス文字列の元、
//!   再生用PCMバッファ、最新RGBAフレーム）に溜める。
//! - Swift 側は kotori_poll_audio_pcm / kotori_poll_video_frame /
//!   kotori_status_text で取り出す。
//!
//! 所有権:
//! - kotori_version / kotori_generate_room_code / kotori_status_text が返す
//!   文字列は kotori_free_string で解放すること。
//! - kotori_poll_video_frame が返すバッファは kotori_free_buffer で解放すること。

use std::collections::{HashMap, VecDeque};
use std::ffi::{c_char, CStr, CString};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use kotori_client::media::H264Decoder;
use kotori_client::{join_room, CallConfig, CallEvent, CallHandle, ShareProfile};
use kotori_protocol::{validate_display_name, PeerId, PeerInfo, RoomCode};
use tokio::runtime::Runtime;

/// 再生バッファの上限（48kHz で1秒分）。溜まりすぎたら古い方を捨てる。
const MAX_PLAYBACK_SAMPLES: usize = 48_000;
/// 画面フレームをクライアントへ渡す最小間隔（60fps上限。キュー肥大防止）。
const MIN_SCREEN_INTERVAL: Duration = Duration::from_millis(16);
/// 共有中でもこの時間フレームが来なければ NO INPUT SIGNAL とする。
/// 送信側 keepalive（約1.2秒間隔）で静止画面でもフレームは届く前提。
const NO_INPUT_FRAME_TIMEOUT: Duration = Duration::from_secs(4);
/// チャットログの保持件数（最新50件。Swift 側でも同じ上限で表示）。
const MAX_CHAT_MESSAGES: usize = 50;
/// チャット本文の上限（文字数）。送信・受信ともここで切る。
const MAX_CHAT_CHARS: usize = 200;
/// エラー表示（note）を残す時間。過ぎたら古いエラーとして消す
/// （再接続中などの状態表示は消さない）。
const ERROR_NOTE_TTL: Duration = Duration::from_secs(15);

/// チャット1件。Swift へは JSON で渡す。
#[derive(Clone)]
struct ChatMessage {
    display_name: String,
    text: String,
    own: bool,
}

/// チャット本文の整形: 制御文字を除去し、前後空白を落として200文字まで。
fn sanitize_chat_text(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() && !matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        .collect::<String>()
        .trim()
        .chars()
        .take(MAX_CHAT_CHARS)
        .collect()
}

/// イベント受信タスクと C ABI 関数で共有する状態。
struct Shared {
    /// 通話の世代番号。join / leave のたびに進む。古い世代の
    /// event_loop が遅れて届いたイベント（特に Disconnected）で
    /// 再入室後の状態を上書きしないための照合用。reset では戻さない。
    generation: u64,
    /// 接続中・接続失敗・切断などの一言。入室中は空かエラー文。
    note: String,
    /// note を設定した時刻（エラー表示の期限切れ判定用）。
    note_since: Option<Instant>,
    /// 受信・自分のチャット（Swift が poll で取り出す。最新50件）。
    chat_log: VecDeque<ChatMessage>,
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
    /// 最新の相手画面（RGBA）。poll で取り出したら消える。
    video: Option<(u32, u32, Vec<u8>)>,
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

/// 表示名の中の状態マーカー文字列にゼロ幅スペースを挟み、Kotlin/Swift 側の
/// statusText 文字列解析（入退室差分）と衝突させない。見た目は変わらない。
/// 例: 名前「🟢 あ・🎙話してます」が発話トグルで別名に化けて
/// 入室＋退出通知が誤発火するのを防ぐ。
fn escape_status_markers(name: &str) -> String {
    let mut s = name.to_string();
    for marker in ["・🎙話してます", "・接続済", "・接続中…", "・ミュート中", "・画面共有中"] {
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
            chat_log: VecDeque::new(),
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
    /// note を設定し、期限判定用の時刻も更新する。
    fn set_note(&mut self, note: String) {
        self.note_since = if note.is_empty() {
            None
        } else {
            Some(Instant::now())
        };
        self.note = note;
    }

    /// 表示すべき note。エラー表示は一定時間で古いものとして消す
    /// （接続中・再接続中・切断理由などの状態表示は残す）。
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

    /// チャットをログへ積む（整形済み本文のみ。空なら積まない）。
    fn push_chat(&mut self, display_name: &str, text: &str, own: bool) {
        let text = sanitize_chat_text(text);
        if text.is_empty() {
            return;
        }
        let name: String = display_name
            .chars()
            .filter(|c| !c.is_control() && !matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
            .collect::<String>()
            .trim()
            .chars()
            .take(32)
            .collect();
        self.chat_log.push_back(ChatMessage {
            display_name: if name.is_empty() {
                "テスト".to_string()
            } else {
                name
            },
            text,
            own,
        });
        while self.chat_log.len() > MAX_CHAT_MESSAGES {
            self.chat_log.pop_front();
        }
    }

    fn reset(&mut self, note: &str) {
        self.set_note(note.to_string());
        self.chat_log.clear();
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
        self.video = Some((width, height, rgba));
        self.video_shown = true;
        self.last_video_frame_at = Some(now);
        true
    }



    fn status_text(&self) -> String {
        if !self.joined {
            let note = self.visible_note();
            return if note.is_empty() {
                "未接続".to_string()
            } else {
                note.to_string()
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
                format!("\n🟢 {}・🎙話してます", escape_status_markers(&peer.display_name))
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
        let note = self.visible_note();
        if !note.is_empty() {
            text.push_str(&format!("\n{note}"));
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
/// もう片方は待つ（Swift 側でも退出中は入室ボタンを止める）。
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
            CallEvent::Chat {
                peer_id: _,
                display_name,
                text,
            } => {
                let Some(mut shared) = lock_shared_current(generation) else {
                    break;
                };
                shared.push_chat(&display_name, &text, false);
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
                shared.push_chat(&name, &text, true);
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
                // 接続が張れたら古いエラー表示は消す。
                if shared.note.starts_with("エラー")
                    || shared.note.contains("張り直し")
                    || shared.note.contains("接続できません")
                {
                    shared.set_note(String::new());
                }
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

// ---- C ABI（ios/KotoriCall/kotori_ios.h と対応） ----

fn into_c_string(text: &str) -> *mut c_char {
    match CString::new(text) {
        Ok(s) => s.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

/// # Safety
/// `ptr` は NUL 終端の有効な UTF-8 文字列か NULL であること。
unsafe fn read_c_string(ptr: *const c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .ok()
        .map(str::to_owned)
}

/// 疎通確認用バージョン文字列。kotori_free_string で解放すること。
#[no_mangle]
pub extern "C" fn kotori_version() -> *mut c_char {
    into_c_string(concat!("kotori-core ", env!("CARGO_PKG_VERSION")))
}

/// 「部屋を作る」用の秘密ルームコード（20文字、ログイン不要モード用）。
/// kotori_free_string で解放すること。
#[no_mangle]
pub extern "C" fn kotori_generate_room_code() -> *mut c_char {
    into_c_string(RoomCode::generate_secret().as_str())
}

/// 部屋へ入る。接続完了（または失敗）までブロックする（最大20秒超）ので、
/// Swift 側はバックグラウンドキューから呼ぶこと。
/// server_url は "mqtts://…"（既定）や "ws://host:8080/ws" 形式。成功したら true。
///
/// # Safety
/// 各ポインタは NUL 終端の有効な UTF-8 文字列か NULL であること。
#[no_mangle]
pub unsafe extern "C" fn kotori_join_room(
    server_url: *const c_char,
    room_code: *const c_char,
    display_name: *const c_char,
) -> bool {
    let (Some(server_url), Some(room_code), Some(display_name)) = (
        unsafe { read_c_string(server_url) },
        unsafe { read_c_string(room_code) },
        unsafe { read_c_string(display_name) },
    ) else {
        lock_shared().set_note("接続失敗: 入力が読み取れませんでした".into());
        return false;
    };
    if JOINING.swap(true, Ordering::SeqCst) {
        lock_shared().set_note("接続処理中です。少し待ってね".into());
        return false; // 接続処理中
    }
    // 退出処理中なら完了まで待ってから入る（古い退出に殺されない）。
    let _lifecycle = lock_lifecycle();
    let ok = join_room_blocking(&server_url, &room_code, &display_name);
    JOINING.store(false, Ordering::SeqCst);
    ok
}

/// 部屋から出る。ランタイム終了を少し待つのでバックグラウンド推奨。
#[no_mangle]
pub extern "C" fn kotori_leave_room() {
    // 入室処理中なら完了まで待ってから出る。再入室側もこのロックで待つ。
    let _lifecycle = lock_lifecycle();
    // 先に世代を進め、退出に伴う Disconnected 等の遅延イベントを無効化する。
    lock_shared().generation += 1;
    teardown_call();
    lock_shared().reset("退出しました");
}

#[no_mangle]
pub extern "C" fn kotori_set_muted(muted: bool) {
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

/// 画面共有の開始/停止を伝える（フレーム送信とは別）。
/// プロファイルは iPad 向け 720p/60fps。
/// なお iOS で実際に画面フレームを取るには ReplayKit の
/// Broadcast Upload Extension が別途必要（ios/README.md 参照）。
#[no_mangle]
pub extern "C" fn kotori_set_sharing(sharing: bool) {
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

/// チャット（リアクション絵文字含む）を送る。制御文字除去・200文字
/// までの整形はここでも行う。送れたら true（自分の文もログへ積むので
/// Swift 側は poll で受け取って表示するだけでよい）。
///
/// # Safety
/// `text` は NUL 終端の有効な UTF-8 文字列か NULL であること。
#[no_mangle]
pub unsafe extern "C" fn kotori_send_chat(text: *const c_char) -> bool {
    let Some(text) = (unsafe { read_c_string(text) }) else {
        return false;
    };
    let text = sanitize_chat_text(&text);
    if text.is_empty() {
        return false;
    }
    // 自分の分の表示は ChatSent イベント側で行う（世代チェック付き）。
    // ここでは未入室チェックと送信結果だけを見る。
    if !lock_shared().joined {
        return false;
    }
    match lock_call().as_ref() {
        Some(state) => state.handle.send_chat(&text),
        None => false,
    }
}

/// 未表示のチャットを1件取り出す。JSON 文字列
/// `{"name":"表示名","text":"本文","own":false}` を返し、無ければ NULL。
/// 返った文字列は kotori_free_string で解放すること。
#[no_mangle]
pub extern "C" fn kotori_poll_chat_message() -> *mut c_char {
    let Some(message) = lock_shared().chat_log.pop_front() else {
        return std::ptr::null_mut();
    };
    // 依存を増やさず手書きで JSON 化する（" と \ と制御文字だけ逃がす。
    // 名前・本文とも整形済みで制御文字は入っていない）。
    fn escape(text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        for c in text.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
                c => out.push(c),
            }
        }
        out
    }
    let json = format!(
        "{{\"name\":\"{}\",\"text\":\"{}\",\"own\":{}}}",
        escape(&message.display_name),
        escape(&message.text),
        message.own
    );
    into_c_string(&json)
}

/// マイクPCM（48kHz モノラル PCM16）を送る。
///
/// # Safety
/// `pcm` は `len` 個の i16 を指す有効なポインタか NULL であること。
#[no_mangle]
pub unsafe extern "C" fn kotori_send_audio_pcm(pcm: *const i16, len: usize) {
    if pcm.is_null() || len == 0 {
        return;
    }
    let buf = unsafe { std::slice::from_raw_parts(pcm, len) }.to_vec();
    if let Some(state) = lock_call().as_ref() {
        state.handle.send_audio_pcm(buf);
    }
}

/// 画面フレーム（BGRA、width*height*4 バイト）を送る。60fps上限で間引かれる。
/// iOS の CVPixelBuffer（kCVPixelFormatType_32BGRA）からそのまま渡せる想定。
///
/// # Safety
/// `bgra` は `len` バイトを指す有効なポインタか NULL であること。
#[no_mangle]
pub unsafe extern "C" fn kotori_send_screen_bgra(
    bgra: *const u8,
    len: usize,
    width: u32,
    height: u32,
) {
    if bgra.is_null() || width == 0 || height == 0 {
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
    let expected = width as usize * height as usize * 4;
    if len < expected {
        return;
    }
    let data = unsafe { std::slice::from_raw_parts(bgra, expected) }.to_vec();
    if let Some(state) = lock_call().as_ref() {
        state.handle.send_screen_bgra(data, width, height);
    }
}

/// 再生用PCM（48kHz モノラル）を `out` へ最大 `capacity` サンプル書き、
/// 書いたサンプル数を返す。無ければ 0。
///
/// # Safety
/// `out` は `capacity` 個の i16 を書ける有効なポインタか NULL であること。
#[no_mangle]
pub unsafe extern "C" fn kotori_poll_audio_pcm(out: *mut i16, capacity: usize) -> usize {
    if out.is_null() || capacity == 0 {
        return 0;
    }
    let pcm: Vec<i16> = {
        let mut shared = lock_shared();
        let take = shared.audio.len().min(capacity);
        let pcm: Vec<i16> = shared.audio.iter().take(take).copied().collect();
        shared.consume_audio(take);
        pcm
    };
    if !pcm.is_empty() {
        unsafe {
            std::ptr::copy_nonoverlapping(pcm.as_ptr(), out, pcm.len());
        }
    }
    pcm.len()
}

/// Rust側で入室中か。サーバー切断時にUIを未接続へ戻す同期用。
#[no_mangle]
pub extern "C" fn kotori_is_joined() -> bool {
    lock_shared().joined
}

/// NO INPUT SIGNAL 表示の要否。判定は Rust 側（共有状態と
/// フレーム有無）で完結させる。静止画面では false のまま。
#[no_mangle]
pub extern "C" fn kotori_no_input_signal() -> bool {
    lock_shared().no_input_signal()
}

/// 画面スロット持ち主の世代。変化したら Swift 側は古い画面を消す。
#[no_mangle]
pub extern "C" fn kotori_video_epoch() -> u64 {
    lock_shared().video_epoch
}

/// 参加者・発話・接続状態の表示用文字列。kotori_free_string で解放すること。
#[no_mangle]
pub extern "C" fn kotori_status_text() -> *mut c_char {
    let text = lock_shared().status_text();
    into_c_string(&text)
}

/// 最新の相手画面RGBAを取り出す。新しいフレームが無ければ NULL を返し、
/// out_width / out_height / out_len には 0 を書く（NULL ポインタ可）。
/// 返ったバッファは kotori_free_buffer(ptr, len) で解放すること。
///
/// # Safety
/// out_* は書き込み可能な有効なポインタか NULL であること。
#[no_mangle]
pub unsafe extern "C" fn kotori_poll_video_frame(
    out_width: *mut u32,
    out_height: *mut u32,
    out_len: *mut usize,
) -> *mut u8 {
    let frame = lock_shared().video.take();
    let Some((width, height, rgba)) = frame else {
        unsafe {
            if !out_width.is_null() {
                *out_width = 0;
            }
            if !out_height.is_null() {
                *out_height = 0;
            }
            if !out_len.is_null() {
                *out_len = 0;
            }
        }
        return std::ptr::null_mut();
    };
    unsafe {
        if !out_width.is_null() {
            *out_width = width;
        }
        if !out_height.is_null() {
            *out_height = height;
        }
        if !out_len.is_null() {
            *out_len = rgba.len();
        }
    }
    // 容量=len を仮定しないよう boxed slice で渡す（free 側と対）。
    let mut boxed = rgba.into_boxed_slice();
    let ptr = boxed.as_mut_ptr();
    std::mem::forget(boxed);
    ptr
}

/// kotori_poll_video_frame のバッファを解放する。
///
/// # Safety
/// `ptr` / `len` は kotori_poll_video_frame が返した組み合わせであること。
#[no_mangle]
pub unsafe extern "C" fn kotori_free_buffer(ptr: *mut u8, len: usize) {
    if ptr.is_null() {
        return;
    }
    // len==0 でも Box<[u8]> として解放する（空フレームのリーク防止）。
    // poll 側は Box<[u8]> を forget している。
    drop(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(ptr, len)) });
}

/// このクレートが返した文字列を解放する。NULL 可。
///
/// # Safety
/// `ptr` は kotori_version / kotori_generate_room_code / kotori_status_text
/// のいずれかが返したポインタか NULL であること。
#[no_mangle]
pub unsafe extern "C" fn kotori_free_string(ptr: *mut c_char) {
    if ptr.is_null() {
        return;
    }
    drop(unsafe { CString::from_raw(ptr) });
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

        for _ in 0..100 {
            shared.push_audio("a", &[0; 960]);
            shared.consume_audio(480);
        }
        assert!(shared.audio.len() <= MAX_PLAYBACK_SAMPLES);
    }

    #[test]
    fn reset_clears_joined_state_so_user_can_rejoin() {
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

        shared.reset("切断されました");

        assert!(!shared.joined);
        assert!(!shared.muted);
        assert!(!shared.sharing);
        assert!(shared.peers.is_empty());
        assert!(shared.video.is_none());
        assert_eq!(shared.status_text(), "切断されました");
    }

    #[test]
    fn status_text_reflects_peers_and_speaking() {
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

    #[test]
    fn c_abi_strings_roundtrip_and_free() {
        unsafe {
            let version = kotori_version();
            assert!(!version.is_null());
            let text = CStr::from_ptr(version).to_str().unwrap().to_owned();
            assert!(text.starts_with("kotori-core "));
            kotori_free_string(version);

            let code = kotori_generate_room_code();
            assert!(!code.is_null());
            let code_text = CStr::from_ptr(code).to_str().unwrap().to_owned();
            assert_eq!(code_text.len(), 20);
            assert!(RoomCode::parse(&code_text).is_ok());
            kotori_free_string(code);

            let status = kotori_status_text();
            assert!(!status.is_null());
            kotori_free_string(status);
            kotori_free_string(std::ptr::null_mut()); // NULL は無害
        }
    }

    #[test]
    fn c_abi_null_inputs_are_rejected() {
        unsafe {
            assert!(!kotori_join_room(
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null()
            ));
            kotori_send_audio_pcm(std::ptr::null(), 0);
            kotori_send_screen_bgra(std::ptr::null(), 0, 0, 0);
            assert_eq!(kotori_poll_audio_pcm(std::ptr::null_mut(), 0), 0);
            let mut w = 9u32;
            let mut h = 9u32;
            let mut len = 9usize;
            // フレームが無ければ NULL + 寸法0（他テストと並行でも video は空のはず）
            let ptr = kotori_poll_video_frame(&mut w, &mut h, &mut len);
            if ptr.is_null() {
                assert_eq!((w, h, len), (0, 0, 0));
            } else {
                kotori_free_buffer(ptr, len);
            }
        }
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
    fn chat_is_sanitized_capped_and_cleared_on_reset() {
        assert_eq!(sanitize_chat_text(" a\u{0}b\u{1f}c\u{7f} "), "abc");
        assert_eq!(sanitize_chat_text(&"あ".repeat(250)).chars().count(), 200);
        assert_eq!(sanitize_chat_text("👍"), "👍");

        let mut shared = Shared::new();
        shared.push_chat("あお", "  こんにちは  ", false);
        shared.push_chat("", "   ", false); // 空本文は積まない
        for i in 0..60 {
            shared.push_chat("相手", &format!("m{i}"), false);
        }
        assert_eq!(shared.chat_log.len(), MAX_CHAT_MESSAGES);
        // 最新50件だけ残る（こんにちは＋m0..m8 は落ちる）
        assert_eq!(shared.chat_log.front().unwrap().text, "m10");
        assert_eq!(shared.chat_log.back().unwrap().text, "m59");

        shared.reset("退出しました");
        assert!(shared.chat_log.is_empty());
    }

    #[test]
    fn stale_error_note_expires_but_state_note_stays() {
        let mut shared = Shared::new();
        shared.joined = true;
        shared.set_note("エラー: 画面送信エラー".into());
        assert!(shared.status_text().contains("エラー"));
        // 期限を過ぎたエラーは古い表示として消える。
        shared.note_since = Some(Instant::now() - ERROR_NOTE_TTL);
        assert!(!shared.status_text().contains("エラー"));
        // 再接続中などの状態表示は期限で消さない。
        shared.set_note("切断されました。自動で再接続します…".into());
        shared.note_since = Some(Instant::now() - ERROR_NOTE_TTL);
        assert!(shared.status_text().contains("再接続"));
    }

    #[test]
    fn chat_poll_json_and_send_rejects_empty() {
        // 通話が無い状態では送信できない（空・NULL も同様）。
        unsafe {
            assert!(!kotori_send_chat(std::ptr::null()));
            let empty = CString::new("   ").unwrap();
            assert!(!kotori_send_chat(empty.as_ptr()));
        }
        {
            let mut shared = lock_shared();
            shared.chat_log.clear();
            shared.push_chat("あ\"お", "や\\っほー🐦", true);
        }
        let ptr = kotori_poll_chat_message();
        assert!(!ptr.is_null());
        let json = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_owned();
        unsafe { kotori_free_string(ptr) };
        assert_eq!(
            json,
            "{\"name\":\"あ\\\"お\",\"text\":\"や\\\\っほー🐦\",\"own\":true}"
        );
        // 取り出したら消える
        assert!(kotori_poll_chat_message().is_null());
    }
}
