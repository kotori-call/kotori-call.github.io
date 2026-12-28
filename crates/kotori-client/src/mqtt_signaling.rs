//! ログイン不要モードのシグナリング輸送。
//!
//! 公開 MQTT ブローカー（既定は EMQX の `broker.emqx.io`）を
//! WebSocket (WSS) 越しに使い、接続情報（SDP / ICE）だけを中継する。
//! アカウント登録もポート開放も要らない。音声・画面は WebRTC で直接届く。
//!
//! 部屋は秘密コード（20文字）を含むトピックで表す:
//! - `kotori-call/v1/<部屋コード>/presence/<peer_id>` … 在室情報（retained）
//! - `kotori-call/v1/<部屋コード>/signal/<宛先peer_id>/<送信者peer_id>` … SDP / ICE
//!
//! 送信者IDはトピック側を正とし、ペイロード内のIDと一致しないものは捨てる
//! （他人のIDを名乗る presence / signal を弾くため）。ただし公開ブローカー
//! には認証がなく、部屋コードを知る人は他人のトピック自体へも publish
//! できる。完全ななりすまし防止には署名が要るが、招待文を知らない人は
//! 部屋を見つけられない前提で、ここでは「IDの付け替え」を防ぐところまで。
//!
//! 人数上限（8人）は分散合意ができないため、次の実用対策で守る:
//! 入室時に presence を「claim」として出し、再確認期間を置いてから
//! Joined を確定する。再確認時点で上限を超えていれば、claim 時刻
//! （同着は peer_id）の遅い後着が自ら退出する。入室後に遅れて届いた
//! presence で上限超えが判明した場合も、一定時間続いたら後着が退出する。
//! 全員が同じ claim 情報で同じ順位を計算するので、退出するのは後着だけ。
//!
//! 公開ブローカーは学習・テスト用で稼働保証がなく、トピック名を知る人は
//! 中継内容（表示名・SDP内のIP等）を見られる。部屋コードが鍵なので
//! 招待文は友達以外に渡さないこと。切断時は MQTT の Will で
//! presence を消し、相手に退出として伝わる。

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt, StreamExt};
use kotori_protocol::{
    is_public_signaling_url, validate_chat_text, validate_display_name, ClientMessage, PeerId,
    PeerInfo, ServerMessage, SignalPayload, MAX_PEERS_PER_ROOM,
};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

use crate::WsStream;

/// 輸送チャネルの上限。詰まったら古い滞留を溜めずに落とす（メモリ保護）。
const TRANSPORT_CAPACITY: usize = 512;
/// presence で追跡するピア数の上限（正規は最大7人＋競合分）。
const MAX_TRACKED_PEERS: usize = 32;
/// presence より先に届いた signal の保留上限。
const MAX_PENDING_SIGNALS: usize = 64;
/// 入室確定（claim 再確認）前に届いたチャットの保留上限。
const MAX_PENDING_CHATS: usize = 32;
const MAX_PENDING_PER_SENDER: usize = 16;
/// MQTT 受信バッファ／1メッセージの上限（SDP は数十KB程度）。
const MAX_MQTT_BUFFER: usize = 1024 * 1024;
const MAX_SIGNAL_PAYLOAD: usize = 256 * 1024;
/// MQTT PINGREQ / WS Ping の間隔と、無受信で半開きとみなす時間。
/// PINGRESP（または presence 等の何か）が返らなければ切断して再接続へ。
const PING_INTERVAL: Duration = Duration::from_secs(15);
const RX_TIMEOUT: Duration = Duration::from_secs(30);
const CONNACK_TIMEOUT: Duration = Duration::from_secs(15);
/// presence heartbeat（3秒）が途絶えた相手を退出とみなすまで。
/// 45秒だと退出した相手が長く残って見えるため、heartbeat 5回分の15秒。
const PRESENCE_STALE: Duration = Duration::from_secs(15);
/// 人数判定で「在室」と数える freshness（heartbeat 3秒の5回分）。
const CAPACITY_FRESH: Duration = Duration::from_secs(15);
/// 入室 claim 後に他人の claim が届くのを待つ再確認期間。
const CLAIM_RECHECK: Duration = Duration::from_millis(1500);
/// retained presence を集める猶予（購読後）。
const COLLECT_PRESENCE: Duration = Duration::from_millis(1200);
/// 入室後の上限超えがこの時間続いたら後着が退出する（一時的な残像対策）。
const OVER_CAPACITY_GRACE: Duration = Duration::from_secs(3);

/// シグナリング輸送（自前サーバー WS / 公開 MQTT 共通の見た目）。
pub struct Transport {
    pub incoming: mpsc::Receiver<ServerMessage>,
    pub outgoing: mpsc::Sender<ClientMessage>,
}

pub fn is_public_url(server_url: &str) -> bool {
    is_public_signaling_url(server_url)
}

/// 接続して Join まで済ませる。入室結果は incoming の Joined / Error で届く。
pub async fn connect(server_url: &str, join_msg: &ClientMessage) -> Result<Transport, String> {
    if is_public_url(server_url) {
        connect_mqtt(server_url, join_msg).await
    } else {
        connect_direct(server_url, join_msg).await
    }
}

/// 通常メッセージ用: 上限に達していたら落とす（滞留させない）。
/// 戻り値 false は受け手が閉じたときだけ。
fn emit(tx: &mpsc::Sender<ServerMessage>, msg: ServerMessage) -> bool {
    match tx.try_send(msg) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Full(_)) => true,
        Err(mpsc::error::TrySendError::Closed(_)) => false,
    }
}

/// Joined / Error 用: 落とすと入室が宙に浮くので、短時間だけ待って送る。
async fn emit_critical(tx: &mpsc::Sender<ServerMessage>, msg: ServerMessage) -> bool {
    matches!(
        tokio::time::timeout(Duration::from_secs(5), tx.send(msg)).await,
        Ok(Ok(()))
    )
}

/// 半開き接続の検出: 何か受信するたびに触り、無受信が続けば期限切れ。
#[derive(Debug)]
struct Liveness {
    last_rx: Instant,
}

impl Liveness {
    fn new(now: Instant) -> Self {
        Self { last_rx: now }
    }
    fn touch(&mut self, now: Instant) {
        self.last_rx = now;
    }
    fn expired(&self, now: Instant) -> bool {
        now.duration_since(self.last_rx) > RX_TIMEOUT
    }
}

/// 従来方式: kotori-signaling サーバーへ WebSocket 直結（LAN / Tailscale）。
async fn connect_direct(server_url: &str, join_msg: &ClientMessage) -> Result<Transport, String> {
    // 無応答サーバーで接続待ちが無期限にならないよう MQTT 側と同じ上限。
    let (ws, _) = tokio::time::timeout(
        Duration::from_secs(15),
        tokio_tungstenite::connect_async(server_url),
    )
    .await
    .map_err(|_| "シグナリングサーバーから応答がありません".to_string())?
    .map_err(|e| format!("シグナリングサーバーへ接続できません: {e}"))?;
    let (in_tx, in_rx) = mpsc::channel(TRANSPORT_CAPACITY);
    let (out_tx, mut out_rx) = mpsc::channel::<ClientMessage>(TRANSPORT_CAPACITY);
    let join_msg = join_msg.clone();
    tokio::spawn(async move {
        let (mut ws_tx, mut ws_rx) = ws.split();
        if let Ok(text) = serde_json::to_string(&join_msg) {
            if ws_tx.send(Message::Text(text.into())).await.is_err() {
                return;
            }
        }
        let mut liveness = Liveness::new(Instant::now());
        let mut ping = tokio::time::interval(PING_INTERVAL);
        ping.tick().await;
        loop {
            tokio::select! {
                incoming = ws_rx.next() => {
                    let Some(Ok(message)) = incoming else { break };
                    liveness.touch(Instant::now());
                    match message {
                        Message::Text(text) => {
                            if text.len() > MAX_SIGNAL_PAYLOAD { continue; }
                            if let Ok(msg) = serde_json::from_str::<ServerMessage>(&text) {
                                if !emit(&in_tx, msg) { break; }
                            }
                        }
                        Message::Ping(data) => {
                            if ws_tx.send(Message::Pong(data)).await.is_err() { break; }
                        }
                        Message::Close(_) => break,
                        _ => {}
                    }
                }
                outgoing = out_rx.recv() => {
                    let Some(msg) = outgoing else { break };
                    if let Ok(text) = serde_json::to_string(&msg) {
                        if ws_tx.send(Message::Text(text.into())).await.is_err() { break; }
                    }
                }
                _ = ping.tick() => {
                    // Pong も通常メッセージも来ない半開き接続は切って再接続へ。
                    if liveness.expired(Instant::now()) { break; }
                    if ws_tx.send(Message::Ping(Vec::new().into())).await.is_err() { break; }
                    // WS層の Pong を返さない実装でも検出できるよう、
                    // アプリ層の Ping（サーバーが Pong を返す）も併用する。
                    if let Ok(text) = serde_json::to_string(&ClientMessage::Ping) {
                        if ws_tx.send(Message::Text(text.into())).await.is_err() { break; }
                    }
                }
            }
        }
        let _ = ws_tx.close().await;
    });
    Ok(Transport {
        incoming: in_rx,
        outgoing: out_tx,
    })
}

// ---- MQTT over WebSocket（最小実装: CONNECT/SUBSCRIBE/PUBLISH QoS1/PING） ----

#[derive(Serialize, Deserialize)]
struct PresencePayload {
    peer: PeerInfo,
    ts: u64,
    /// 入室 claim 時刻（epoch ms）。人数上限の後着判定に使う。
    /// 旧クライアントの presence には無いので 0（＝先行者扱い）になる。
    #[serde(default)]
    joined_at_ms: u64,
    /// 最後に送ったチャット（リアクション含む）。presence の retained /
    /// heartbeat に載せて届けるので、専用トピックは要らない。
    /// 旧クライアントは未知フィールドとして無視し、旧クライアントの
    /// presence には無いので None になる（互換維持）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    chat: Option<ChatPayload>,
    /// 直近のチャット履歴（最大5件、古い順）。受信側が切断中に
    /// 複数送られても、再接続時にまとめて復元できるようにする。
    /// `chat` は旧クライアント用に最新1件を残す。旧クライアントは
    /// 未知フィールドとして無視する。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    chats: Vec<ChatPayload>,
}

/// presence に載せるチャット履歴の上限。受信側のバースト上限8通を
/// 超えない範囲で、切断中の数通を復元できる件数にする。
const MAX_CHAT_HISTORY: usize = 5;

/// presence に載せるチャット1件分。`seq` は送信者ごとに単調増加し、
/// 受信側は heartbeat / retained の繰り返しを seq で重複排除する。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ChatPayload {
    seq: u64,
    text: String,
}

/// presence のチャットをどう扱うか決める。
/// 戻り値は（記録すべき seq, 表示すべき検証済み本文）。
///
/// - 初回 presence の chat は入室前からの残り（retained）なので
///   基準 seq として記録するだけで表示しない。
/// - seq が増えた時だけ新しい発言として表示する（heartbeat の
///   繰り返し・QoS1 再送・seq の巻き戻りは表示しない）。
/// - 本文が不正でも seq は進める（同じ不正メッセージを繰り返し
///   処理しないため）。
fn chat_emission(
    first_presence: bool,
    last_seq: u64,
    chat: Option<&ChatPayload>,
) -> (u64, Option<String>) {
    let Some(chat) = chat else {
        return (last_seq, None);
    };
    if first_presence {
        return (chat.seq, None);
    }
    if chat.seq <= last_seq {
        return (last_seq, None);
    }
    (chat.seq, validate_chat_text(&chat.text))
}

/// 履歴付き presence のチャットをまとめて扱う。戻り値は
/// （記録すべき seq, 表示すべき検証済み本文の列）。
/// 履歴が無い旧クライアント分は `chat` 1件に落とす。履歴は
/// seq 順に並べ替え、重複・巻き戻り・上限超過分は捨てる。
fn chat_emissions(
    first_presence: bool,
    last_seq: u64,
    chat: Option<&ChatPayload>,
    chats: &[ChatPayload],
) -> (u64, Vec<String>) {
    if chats.is_empty() {
        let (seq, text) = chat_emission(first_presence, last_seq, chat);
        return (seq, text.into_iter().collect());
    }
    let mut sorted: Vec<&ChatPayload> = chats.iter().collect();
    sorted.sort_by_key(|c| c.seq);
    let mut seq = last_seq;
    let mut texts = Vec::new();
    for entry in sorted {
        if entry.seq <= seq {
            continue;
        }
        // 本文が不正でも seq は進める（再処理しない）。
        seq = entry.seq;
        if !first_presence && texts.len() < MAX_CHAT_HISTORY {
            if let Some(text) = validate_chat_text(&entry.text) {
                texts.push(text);
            }
        }
    }
    (seq, texts)
}

#[derive(Serialize, Deserialize)]
struct SignalEnvelope {
    from: PeerId,
    payload: SignalPayload,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn random_peer_id() -> PeerId {
    let mut bytes = [0u8; 8];
    let _ = getrandom::fill(&mut bytes);
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("p-{hex}")
}

/// トピックの1階層として安全な peer_id か（ワイルドカード・区切り混入防止）。
fn is_valid_peer_id(id: &str) -> bool {
    (3..=64).contains(&id.len())
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// presence を検証する。トピックの peer_id とペイロードの peer_id が
/// 一致しないもの（他人のIDの付け替え）は捨てる。
/// 戻り値は (検証済み PeerInfo, claim 時刻)。
fn validate_presence(
    topic_peer_id: &str,
    payload: &PresencePayload,
    retain: bool,
    now: u64,
    now_ms: u64,
) -> Option<(PeerInfo, u64)> {
    if !is_valid_peer_id(topic_peer_id) || payload.peer.peer_id != topic_peer_id {
        return None;
    }
    // 古い retained（異常終了の残り）は無視する。未来 ts の retained も
    // 捨てる: 時計が進んだ端末の異常終了の残りが幽霊として席を塞ぐため。
    // 実在者なら非 retained heartbeat が数秒で届いて拾える。
    if retain && (now.saturating_sub(payload.ts) > 90 || payload.ts > now.saturating_add(10)) {
        return None;
    }
    let display_name = validate_display_name(&payload.peer.display_name).ok()?;
    let mut peer = payload.peer.clone();
    peer.display_name = display_name;
    // 時計ずれの補正: heartbeat の ts と受信時刻の差が10秒を超えたら
    // 送信者の時計がずれているとみなし、claim 時刻も同じだけ寄せる。
    // 寄せないと、時計が遅れた9人目が先着扱いで正規参加者を
    // 追い出したり、進んだ端末が常に後着扱いになったりする。
    // 補正量に上限は付けない（時計が何時間ずれていても写せる）。
    // ただし補正後の claim は未来に置かない（「今」扱い＝後着側で安全。
    // joined_at_ms を細工して先着を取る手口は従来から可能で悪化しない）。
    // 10秒以下は heartbeat の間隔・遅延の範囲なので触らない
    // （長く在室している人の claim 時刻をずらさないため）。
    let joined_at_ms = if payload.joined_at_ms == 0 {
        // 0・未設定は最古（先着）扱いにせず「今」扱いにする
        // （細工presenceで先着を奪わせない。旧クライアントも後着側）。
        now_ms
    } else {
        let skew_ms = now_ms as i128 - i128::from(payload.ts) * 1000;
        if skew_ms.abs() > 10_000 {
            let corrected = i128::from(payload.joined_at_ms) + skew_ms;
            corrected.clamp(0, i128::from(now_ms)) as u64
        } else if payload.joined_at_ms > now_ms.saturating_add(300_000) {
            now_ms
        } else {
            payload.joined_at_ms
        }
    };
    Some((peer, joined_at_ms))
}

/// signal トピック `…/signal/<宛先>/<送信者>` から (宛先, 送信者) を取り出す。
fn parse_signal_topic(base: &str, topic: &str) -> Option<(PeerId, PeerId)> {
    let rest = topic.strip_prefix(base)?.strip_prefix("/signal/")?;
    let (to, from) = rest.split_once('/')?;
    if from.contains('/') || !is_valid_peer_id(to) || !is_valid_peer_id(from) {
        return None;
    }
    Some((to.to_string(), from.to_string()))
}

/// signal の送信者検証: トピックの送信者と封筒の from が一致し、
/// 自分宛てで、自分自身からのものではないこと。
fn validate_signal(
    base: &str,
    topic: &str,
    my_id: &str,
    envelope: &SignalEnvelope,
) -> Option<PeerId> {
    let (to, from) = parse_signal_topic(base, topic)?;
    if to != my_id || from == my_id || envelope.from != from {
        return None;
    }
    Some(from)
}

/// 人数上限の後着判定。全員が同じ claim 一覧から同じ順位を計算するので、
/// 上限を超えた分だけ、claim の遅い側（同着は peer_id の大きい側）が
/// 自分を退出対象と判定する。`others` は自分以外の在室者。
fn should_self_evict(my_id: &str, my_joined_at_ms: u64, others: &[(PeerId, u64)]) -> bool {
    if others.len() < MAX_PEERS_PER_ROOM {
        return false;
    }
    // 時計ずれ補正は秒精度の ts と受信遅延の分だけ相手の claim を
    // 後ろへ寄せるため、同時 claim の双方が「相手が後着」と判定して
    // 9人残ることがある。claim を3秒バケットに丸め、同バケット内は
    // peer_id で順位を決める。「3秒以内は同着」という窓方式は推移的で
    // なく（t / t+2.5秒 / t+5秒 の3人で循環し全員残る／全員出る）、
    // バケット＋peer_id の辞書式順序なら全員が同じ全順序になる。
    // ブラウザ版と同じ定義。旧クライアントの 0 は最古バケット。
    let my_key = (my_joined_at_ms / 3000, my_id);
    let rank = others
        .iter()
        .filter(|(id, joined)| (*joined / 3000, id.as_str()) < my_key)
        .count();
    rank >= MAX_PEERS_PER_ROOM
}

/// 保留 signal を上限付きで積む。溢れたら新しい方を落とす
/// （先に届いた offer の方が重要）。
fn push_pending(
    pending: &mut Vec<(PeerId, SignalPayload, Instant)>,
    from: PeerId,
    payload: SignalPayload,
    now: Instant,
) {
    if pending.len() >= MAX_PENDING_SIGNALS
        || pending.iter().filter(|(f, _, _)| *f == from).count() >= MAX_PENDING_PER_SENDER
    {
        return;
    }
    pending.push((from, payload, now));
}

/// QoS1 再送の重複判定（上限付き FIFO。clear すると再送を通すため）。
#[derive(Default)]
struct SeenPackets {
    set: HashSet<(u16, String)>,
    order: VecDeque<(u16, String)>,
}

impl SeenPackets {
    /// 初めて見たら true、重複なら false。
    fn insert(&mut self, key: (u16, String)) -> bool {
        if !self.set.insert(key.clone()) {
            return false;
        }
        self.order.push_back(key);
        while self.order.len() > 1024 {
            if let Some(old) = self.order.pop_front() {
                self.set.remove(&old);
            }
        }
        true
    }
}

fn encode_remaining_length(mut len: usize, out: &mut Vec<u8>) {
    loop {
        let mut byte = (len % 128) as u8;
        len /= 128;
        if len > 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if len == 0 {
            break;
        }
    }
}

fn encode_packet(header: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![header];
    encode_remaining_length(body.len(), &mut out);
    out.extend_from_slice(body);
    out
}

fn encode_string(s: &str, out: &mut Vec<u8>) {
    out.extend_from_slice(&(s.len() as u16).to_be_bytes());
    out.extend_from_slice(s.as_bytes());
}

fn mqtt_connect_packet(client_id: &str, will_topic: &str) -> Vec<u8> {
    let mut body = Vec::new();
    encode_string("MQTT", &mut body);
    body.push(4); // MQTT 3.1.1
                  // clean session + will(flag/QoS1/retain)
    body.push(0x02 | 0x04 | 0x08 | 0x20);
    body.extend_from_slice(&45u16.to_be_bytes()); // keepalive 秒
    encode_string(client_id, &mut body);
    encode_string(will_topic, &mut body);
    encode_string("", &mut body); // will payload = 空（presence 削除）
    encode_packet(0x10, &body)
}

fn mqtt_subscribe_packet(packet_id: u16, topics: &[&str]) -> Vec<u8> {
    let mut body = packet_id.to_be_bytes().to_vec();
    for topic in topics {
        encode_string(topic, &mut body);
        body.push(1); // QoS1
    }
    encode_packet(0x82, &body)
}

fn mqtt_publish_packet(packet_id: u16, topic: &str, payload: &[u8], retain: bool) -> Vec<u8> {
    let mut body = Vec::new();
    encode_string(topic, &mut body);
    body.extend_from_slice(&packet_id.to_be_bytes());
    body.extend_from_slice(payload);
    // PUBLISH QoS1
    encode_packet(0x32 | if retain { 0x01 } else { 0 }, &body)
}

#[derive(Debug, PartialEq)]
enum MqttPacket {
    ConnAck(u8),
    Publish {
        topic: String,
        payload: Vec<u8>,
        packet_id: Option<u16>,
        retain: bool,
    },
    Other,
}

/// バッファ先頭から1パケット取り出す。足りなければ None（続きを待つ）。
fn parse_packet(buf: &mut Vec<u8>) -> Option<MqttPacket> {
    if buf.len() < 2 {
        return None;
    }
    let mut remaining: usize = 0;
    let mut multiplier = 1usize;
    let mut idx = 1;
    loop {
        if idx >= buf.len() || idx > 4 {
            return None;
        }
        let byte = buf[idx];
        remaining += (byte & 0x7f) as usize * multiplier;
        multiplier *= 128;
        idx += 1;
        if byte & 0x80 == 0 {
            break;
        }
    }
    if buf.len() < idx + remaining {
        return None;
    }
    let header = buf[0];
    let body: Vec<u8> = buf.drain(..idx + remaining).skip(idx).collect();
    match header >> 4 {
        2 => Some(MqttPacket::ConnAck(body.get(1).copied().unwrap_or(0xff))),
        3 => {
            if body.len() < 2 {
                return Some(MqttPacket::Other);
            }
            let topic_len = u16::from_be_bytes([body[0], body[1]]) as usize;
            if body.len() < 2 + topic_len {
                return Some(MqttPacket::Other);
            }
            let topic = String::from_utf8_lossy(&body[2..2 + topic_len]).into_owned();
            let qos = (header >> 1) & 0x03;
            let mut offset = 2 + topic_len;
            let packet_id = if qos > 0 {
                if body.len() < offset + 2 {
                    return Some(MqttPacket::Other);
                }
                let id = u16::from_be_bytes([body[offset], body[offset + 1]]);
                offset += 2;
                Some(id)
            } else {
                None
            };
            Some(MqttPacket::Publish {
                topic,
                payload: body[offset..].to_vec(),
                packet_id,
                retain: header & 0x01 != 0,
            })
        }
        _ => Some(MqttPacket::Other),
    }
}

async fn connect_mqtt(server_url: &str, join_msg: &ClientMessage) -> Result<Transport, String> {
    let (room, display_name) = match join_msg {
        ClientMessage::Join { room, display_name } => (room.clone(), display_name.clone()),
        _ => return Err("入室メッセージが不正です".into()),
    };
    let ws_url = server_url
        .replacen("mqtts://", "wss://", 1)
        .replacen("mqtt://", "ws://", 1);
    let mut request = ws_url
        .into_client_request()
        .map_err(|e| format!("接続先URLが不正です: {e}"))?;
    request.headers_mut().insert(
        "sec-websocket-protocol",
        "mqtt".parse().expect("static header"),
    );
    let (ws, _) = tokio::time::timeout(
        Duration::from_secs(15),
        tokio_tungstenite::connect_async(request),
    )
    .await
    .map_err(|_| "公開ブローカーへ接続がタイムアウトしました".to_string())?
    .map_err(|e| format!("公開ブローカーへ接続できません: {e}"))?;

    let (in_tx, in_rx) = mpsc::channel(TRANSPORT_CAPACITY);
    let (out_tx, out_rx) = mpsc::channel::<ClientMessage>(TRANSPORT_CAPACITY);
    tokio::spawn(run_mqtt(
        ws,
        room.as_str().to_string(),
        display_name,
        in_tx,
        out_rx,
    ));
    Ok(Transport {
        incoming: in_rx,
        outgoing: out_tx,
    })
}

struct PeerEntry {
    info: PeerInfo,
    last_seen: Instant,
    joined_at_ms: u64,
    /// そのピアのチャットで最後に見た seq（重複排除の基準）。
    last_chat_seq: u64,
}

async fn run_mqtt(
    ws: WsStream,
    room_code: String,
    display_name: String,
    in_tx: mpsc::Sender<ServerMessage>,
    mut out_rx: mpsc::Receiver<ClientMessage>,
) {
    let my_id = random_peer_id();
    let base = format!("kotori-call/v1/{room_code}");
    let presence_topic = format!("{base}/presence/{my_id}");
    let presence_wildcard = format!("{base}/presence/+");
    let signal_wildcard = format!("{base}/signal/{my_id}/+");
    let (mut ws_tx, mut ws_rx) = ws.split();
    let mut packet_id: u16 = 1;
    let mut next_id = move || {
        packet_id = packet_id.wrapping_add(1).max(1);
        packet_id
    };

    let connect = mqtt_connect_packet(&format!("kotori-{my_id}"), &presence_topic);
    if ws_tx.send(Message::Binary(connect.into())).await.is_err() {
        return;
    }
    // SUBSCRIBE は CONNACK 受信後に送る（認証完了前のパイプライン送信を
    // ブローカーが捨てる場合があるため）。

    let mut me = PeerInfo {
        peer_id: my_id.clone(),
        display_name,
        muted: false,
        sharing: false,
    };
    let mut my_joined_at_ms: u64 = 0;
    // 自分の最後のチャット。presence のたびに載せ直す（retained でも
    // 後入り者は基準 seq として記録するだけなので再表示されない）。
    let mut my_chat: Option<ChatPayload> = None;
    let mut my_chats: Vec<ChatPayload> = Vec::new();
    let mut peers: HashMap<PeerId, PeerEntry> = HashMap::new();
    let mut pending_signals: Vec<(PeerId, SignalPayload, Instant)> = Vec::new();
    // claim 後・入室確定前に届いたチャット。確定直後に順番どおり発行する。
    // （相手が自分の claim を見てすぐ送った挨拶が消えないように。
    // claim 前の分は入室前の会話として従来どおり基準記録のみ。）
    let mut pending_chats: Vec<(PeerId, String, String)> = Vec::new();
    let mut seen_packets = SeenPackets::default();
    let mut buf: Vec<u8> = Vec::new();
    let mut connacked = false;
    let mut claimed = false;
    let mut joined = false;
    let start = Instant::now();
    let connack_deadline = start + CONNACK_TIMEOUT;
    let mut collect_deadline = start + CONNACK_TIMEOUT;
    let mut claim_deadline = start + CONNACK_TIMEOUT;
    let mut over_capacity_since: Option<Instant> = None;
    let mut liveness = Liveness::new(start);
    let mut heartbeat = tokio::time::interval(Duration::from_secs(3));
    heartbeat.tick().await;
    let mut ping = tokio::time::interval(PING_INTERVAL);
    ping.tick().await;

    macro_rules! publish {
        ($topic:expr, $payload:expr, $retain:expr) => {{
            let packet = mqtt_publish_packet(next_id(), $topic, $payload, $retain);
            ws_tx.send(Message::Binary(packet.into())).await.is_ok()
        }};
    }
    macro_rules! publish_presence {
        () => {{
            let payload = serde_json::to_vec(&PresencePayload {
                peer: me.clone(),
                ts: now_secs(),
                joined_at_ms: my_joined_at_ms,
                chat: my_chat.clone(),
                chats: my_chats.clone(),
            })
            .unwrap_or_default();
            publish!(&presence_topic, &payload, true)
        }};
    }
    // 人数判定用の在室者一覧（fresh なものだけ、claim 順）。
    macro_rules! fresh_others {
        () => {{
            let mut others: Vec<(PeerId, u64)> = peers
                .values()
                .filter(|e| e.last_seen.elapsed() <= CAPACITY_FRESH)
                .map(|e| (e.info.peer_id.clone(), e.joined_at_ms))
                .collect();
            // 順位は should_self_evict と同じ3秒バケット＋peer_id順。
            others.sort_by(|a, b| (a.1 / 3000, &a.0).cmp(&(b.1 / 3000, &b.0)));
            others
        }};
    }

    'run: loop {
        let now = Instant::now();
        if !connacked && now >= connack_deadline {
            let _ = emit_critical(
                &in_tx,
                ServerMessage::Error {
                    code: "broker_timeout".into(),
                    message: "公開ブローカーから応答がありません".into(),
                },
            )
            .await;
            break;
        }
        // PINGRESP も presence も来ない半開き接続は切って再接続へ回す。
        if connacked && liveness.expired(now) {
            break;
        }
        // 入室 claim: retained presence を集めたら自分の presence を出す。
        if connacked && !claimed && now >= collect_deadline {
            let fresh_count = fresh_others!().len();
            if fresh_count >= MAX_PEERS_PER_ROOM {
                // 待機順位も伝える（何番目に待っているか分かるように）
                let waiting = fresh_count - MAX_PEERS_PER_ROOM + 1;
                let _ = emit_critical(
                    &in_tx,
                    ServerMessage::Error {
                        code: "room_full".into(),
                        message: format!("部屋が満員です（最大8人）。待機順は{waiting}番目だよ"),
                    },
                )
                .await;
                break;
            }
            my_joined_at_ms = now_ms();
            if !publish_presence!() {
                break;
            }
            claimed = true;
            claim_deadline = Instant::now() + CLAIM_RECHECK;
        }
        // claim 再確認: 同時入室で上限を超えたら後着（自分）が退出する。
        if claimed && !joined && now >= claim_deadline {
            let others = fresh_others!();
            if should_self_evict(&my_id, my_joined_at_ms, &others) {
                let _ = publish!(&presence_topic, &[], true);
                let _ = emit_critical(
                    &in_tx,
                    ServerMessage::Error {
                        code: "room_full".into(),
                        message: "部屋が満員です（最大8人）".into(),
                    },
                )
                .await;
                break;
            }
            joined = true;
            let mut existing: Vec<PeerInfo> = others
                .iter()
                .filter_map(|(id, _)| peers.get(id).map(|e| e.info.clone()))
                .collect();
            // core の着席7人＋pending25人まで渡す。途中で切ると
            // 切り捨てた相手は known 扱いのまま二度と PeerJoined が
            // 出ず、席が空いても昇格できない（追跡上限32人以内）。
            existing.truncate(MAX_PEERS_PER_ROOM - 1 + 25);
            if !emit_critical(
                &in_tx,
                ServerMessage::Joined {
                    peer_id: my_id.clone(),
                    room: kotori_protocol::RoomCode::parse(&room_code)
                        .expect("validated room code"),
                    peers: existing,
                },
            )
            .await
            {
                break;
            }
            // presence より先に届いていた signal のうち、既知の相手分を流す。
            let mut rest = Vec::new();
            for (from, payload, at) in pending_signals.drain(..) {
                if peers.contains_key(&from) {
                    if !emit(&in_tx, ServerMessage::Signal { from, payload }) {
                        break 'run;
                    }
                } else {
                    rest.push((from, payload, at));
                }
            }
            pending_signals = rest;
            // 入室確定前に届いていたチャットを、既知の相手分だけ流す。
            for (peer_id, display_name, text) in pending_chats.drain(..) {
                if peers.contains_key(&peer_id)
                    && !emit(
                        &in_tx,
                        ServerMessage::Chat {
                            peer_id,
                            display_name,
                            text,
                        },
                    )
                {
                    break 'run;
                }
            }
        }
        // 入室後に遅れて上限超えが判明した場合も、続いたら後着が退出する。
        if joined {
            let others = fresh_others!();
            if should_self_evict(&my_id, my_joined_at_ms, &others) {
                match over_capacity_since {
                    None => over_capacity_since = Some(now),
                    Some(since) if since.elapsed() >= OVER_CAPACITY_GRACE => {
                        let _ = publish!(&presence_topic, &[], true);
                        let _ = emit_critical(
                            &in_tx,
                            ServerMessage::Error {
                                code: "room_full".into(),
                                message: "部屋が満員のため退出しました（最大8人）".into(),
                            },
                        )
                        .await;
                        break;
                    }
                    _ => {}
                }
            } else {
                over_capacity_since = None;
            }
        }

        let wait = if !connacked {
            connack_deadline.saturating_duration_since(now)
        } else if !claimed {
            collect_deadline.saturating_duration_since(now)
        } else if !joined {
            claim_deadline.saturating_duration_since(now)
        } else if over_capacity_since.is_some() {
            Duration::from_millis(500)
        } else {
            Duration::from_secs(5)
        }
        .max(Duration::from_millis(10));
        tokio::select! {
            incoming = tokio::time::timeout(wait, ws_rx.next()) => {
                let message = match incoming {
                    Err(_) => continue,
                    Ok(Some(Ok(message))) => message,
                    _ => break,
                };
                liveness.touch(Instant::now());
                let data = match message {
                    Message::Binary(data) => data,
                    Message::Ping(data) => {
                        if ws_tx.send(Message::Pong(data)).await.is_err() { break; }
                        continue;
                    }
                    Message::Close(_) => break,
                    _ => continue,
                };
                if data.len() > MAX_MQTT_BUFFER { break; }
                buf.extend_from_slice(&data);
                if buf.len() > MAX_MQTT_BUFFER { break; }
                while let Some(packet) = parse_packet(&mut buf) {
                    match packet {
                        MqttPacket::ConnAck(code) => {
                            if code != 0 {
                                let _ = emit_critical(&in_tx, ServerMessage::Error {
                                    code: "broker_refused".into(),
                                    message: format!(
                                        "公開ブローカーに接続を拒否されました (code {code})"
                                    ),
                                }).await;
                                break 'run;
                            }
                            if !connacked {
                                connacked = true;
                                let subscribe = mqtt_subscribe_packet(
                                    next_id(),
                                    &[presence_wildcard.as_str(), signal_wildcard.as_str()],
                                );
                                if ws_tx
                                    .send(Message::Binary(subscribe.into()))
                                    .await
                                    .is_err()
                                {
                                    break 'run;
                                }
                                // retained presence を集める猶予は購読後から数える。
                                collect_deadline = Instant::now() + COLLECT_PRESENCE;
                            }
                        }
                        MqttPacket::Other => {}
                        MqttPacket::Publish { topic, payload, packet_id, retain } => {
                            if let Some(id) = packet_id {
                                let ack = encode_packet(0x40, &id.to_be_bytes());
                                let _ = ws_tx.send(Message::Binary(ack.into())).await;
                                if !seen_packets.insert((id, topic.clone())) {
                                    continue; // QoS1 再送の重複
                                }
                            }
                            if payload.len() > MAX_SIGNAL_PAYLOAD {
                                continue;
                            }
                            if let Some(peer_id) = topic
                                .strip_prefix(&format!("{base}/presence/"))
                                .map(str::to_string)
                            {
                                if peer_id == my_id || !is_valid_peer_id(&peer_id) {
                                    continue;
                                }
                                if payload.is_empty() {
                                    if peers.remove(&peer_id).is_some()
                                        && joined
                                        && !emit(&in_tx, ServerMessage::PeerLeft { peer_id: peer_id.clone() })
                                    {
                                        break 'run;
                                    }
                                    pending_signals.retain(|(from, _, _)| from != &peer_id);
                                    continue;
                                }
                                let Ok(presence) =
                                    serde_json::from_slice::<PresencePayload>(&payload)
                                else { continue };
                                let Some((peer, claimed_at)) = validate_presence(
                                    &peer_id,
                                    &presence,
                                    retain,
                                    now_secs(),
                                    now_ms(),
                                ) else { continue };
                                if !peers.contains_key(&peer_id)
                                    && peers.len() >= MAX_TRACKED_PEERS
                                {
                                    continue;
                                }
                                // claim 時刻は初回を固定する（後から早めて
                                // 他人を後着扱いにできないように）。
                                let known = peers.get(&peer_id).map(|e| {
                                    (
                                        e.info.clone(),
                                        e.joined_at_ms,
                                        e.last_chat_seq,
                                        e.last_seen.elapsed() > PRESENCE_STALE,
                                        e.last_seen,
                                    )
                                });
                                // stale 除外中に戻ってきた既知ピアは、
                                // Joined 一覧に入っていない可能性があるため
                                // 新規として PeerJoined を出し直す（session
                                // 側で既知なら重複は吸収される）。
                                let is_new_peer = known
                                    .as_ref()
                                    .map(|(_, _, _, stale, _)| *stale)
                                    .unwrap_or(true);
                                let joined_at_ms =
                                    known.as_ref().map(|(_, j, _, _, _)| *j).unwrap_or(claimed_at);
                                // チャットは seq の増加時だけ発行する。初回
                                // presence の古い chat は基準記録のみ。
                                // 入室確定前（claim 再確認中）に増えた分は
                                // seq だけ進めて表示しない（入室失敗時に
                                // ログだけ残らないように）。
                                let (last_chat_seq, chat_texts) = chat_emissions(
                                    known.is_none(),
                                    known.as_ref().map(|(_, _, seq, _, _)| *seq).unwrap_or(0),
                                    presence.chat.as_ref(),
                                    &presence.chats,
                                );
                                // retained は ts の古さ分だけ last_seen を
                                // 過去へ寄せる。受信時刻基準だと異常終了の
                                // 残り（最大90秒前）が15秒間 fresh 扱いで
                                // 席を塞ぐ。実在者は heartbeat で即 fresh 化。
                                let mut last_seen = if retain {
                                    let age = now_secs().saturating_sub(presence.ts);
                                    Instant::now()
                                        .checked_sub(Duration::from_secs(age))
                                        .unwrap_or_else(Instant::now)
                                } else {
                                    Instant::now()
                                };
                                // 後着した古い retained で既知相手の
                                // last_seen を後退させない（降格防止）。
                                if let Some((_, _, _, _, old_seen)) = &known {
                                    if *old_seen > last_seen {
                                        last_seen = *old_seen;
                                    }
                                }
                                peers.insert(peer_id.clone(), PeerEntry {
                                    info: peer.clone(),
                                    last_seen,
                                    joined_at_ms,
                                    last_chat_seq,
                                });
                                if joined {
                                    match known {
                                        _ if is_new_peer => {
                                            if !emit(&in_tx, ServerMessage::PeerJoined { peer: peer.clone() }) {
                                                break 'run;
                                            }
                                            // stale復帰の既知ピアは session 側で
                                            // PeerJoined が重複排除されるため、
                                            // 状態差分は PeerState でも送る
                                            // （共有・ミュート表示が古いままに
                                            // ならないように）。
                                            if let Some((old, _, _, _, _)) = &known {
                                                if (old.muted != peer.muted
                                                    || old.sharing != peer.sharing)
                                                    && !emit(&in_tx, ServerMessage::PeerState {
                                                        peer_id: peer.peer_id.clone(),
                                                        muted: peer.muted,
                                                        sharing: peer.sharing,
                                                    })
                                                {
                                                    break 'run;
                                                }
                                            }
                                            let mut rest = Vec::new();
                                            for (from, payload, at) in pending_signals.drain(..) {
                                                if from == peer.peer_id {
                                                    if !emit(&in_tx, ServerMessage::Signal { from, payload }) {
                                                        break 'run;
                                                    }
                                                } else {
                                                    rest.push((from, payload, at));
                                                }
                                            }
                                            pending_signals = rest;
                                        }
                                        Some((old, _, _, _, _))
                                            if (old.muted != peer.muted
                                                || old.sharing != peer.sharing)
                                                && !emit(&in_tx, ServerMessage::PeerState {
                                                    peer_id: peer.peer_id.clone(),
                                                    muted: peer.muted,
                                                    sharing: peer.sharing,
                                                }) =>
                                        {
                                            break 'run;
                                        }
                                        _ => {}
                                    }
                                }
                                // チャットは PeerJoined の後・入室確定後にだけ
                                // 発行する（session 側の既知ピア判定を通すため）。
                                // claim 後・確定前の分は捨てずに保留し、確定
                                // 直後に発行する（claim 前の分は基準記録のみ）。
                                for text in chat_texts {
                                    if joined {
                                        if !emit(&in_tx, ServerMessage::Chat {
                                            peer_id: peer.peer_id.clone(),
                                            display_name: peer.display_name.clone(),
                                            text,
                                        }) {
                                            break 'run;
                                        }
                                    } else if claimed && pending_chats.len() < MAX_PENDING_CHATS {
                                        pending_chats.push((
                                            peer.peer_id.clone(),
                                            peer.display_name.clone(),
                                            text,
                                        ));
                                    }
                                }
                            } else if parse_signal_topic(&base, &topic).is_some() {
                                let Ok(envelope) =
                                    serde_json::from_slice::<SignalEnvelope>(&payload)
                                else { continue };
                                let Some(from) =
                                    validate_signal(&base, &topic, &my_id, &envelope)
                                else { continue };
                                if joined && peers.contains_key(&from) {
                                    if !emit(&in_tx, ServerMessage::Signal {
                                        from,
                                        payload: envelope.payload,
                                    }) {
                                        break 'run;
                                    }
                                } else {
                                    push_pending(
                                        &mut pending_signals,
                                        from,
                                        envelope.payload,
                                        Instant::now(),
                                    );
                                }
                            }
                        }
                    }
                }
            }
            outgoing = out_rx.recv() => {
                let Some(msg) = outgoing else { break };
                match msg {
                    ClientMessage::Signal { to, payload } => {
                        // 宛先IDでトピックを細工できないよう検証する。
                        if !is_valid_peer_id(&to) || to == my_id {
                            continue;
                        }
                        let topic = format!("{base}/signal/{to}/{my_id}");
                        let body = serde_json::to_vec(&SignalEnvelope {
                            from: my_id.clone(),
                            payload,
                        }).unwrap_or_default();
                        if !publish!(&topic, &body, false) { break; }
                    }
                    ClientMessage::SetMute { muted } => {
                        me.muted = muted;
                        if claimed && !publish_presence!() { break; }
                    }
                    ClientMessage::SetSharing { sharing } => {
                        me.sharing = sharing;
                        if claimed && !publish_presence!() { break; }
                    }
                    ClientMessage::Chat { text } => {
                        // 検証して seq を進め、presence を即 publish する。
                        // claim 前（再接続の入室途中）なら publish せず、
                        // claim 時の presence に載せて届ける。
                        if let Some(text) = validate_chat_text(&text) {
                            let seq = my_chat
                                .as_ref()
                                .map(|chat| chat.seq.wrapping_add(1))
                                .unwrap_or(1);
                            let entry = ChatPayload { seq, text };
                            my_chat = Some(entry.clone());
                            my_chats.push(entry);
                            if my_chats.len() > MAX_CHAT_HISTORY {
                                my_chats.remove(0);
                            }
                            if claimed && !publish_presence!() { break; }
                        }
                    }
                    ClientMessage::Leave => {
                        // retained presence を消して退出を伝える。
                        if claimed {
                            let _ = publish!(&presence_topic, &[], true);
                        }
                        let _ = ws_tx.send(Message::Binary(encode_packet(0xE0, &[]).into())).await;
                        break;
                    }
                    ClientMessage::Join { .. } | ClientMessage::Ping => {}
                }
            }
            _ = heartbeat.tick(), if claimed => {
                if !publish_presence!() { break; }
                // heartbeat が途絶えた相手は退出扱い（異常終了対策）。
                let stale: Vec<PeerId> = peers.iter()
                    .filter(|(_, e)| e.last_seen.elapsed() > PRESENCE_STALE)
                    .map(|(id, _)| id.clone())
                    .collect();
                for peer_id in stale {
                    peers.remove(&peer_id);
                    pending_signals.retain(|(from, _, _)| from != &peer_id);
                    if joined && !emit(&in_tx, ServerMessage::PeerLeft { peer_id }) {
                        break;
                    }
                }
                pending_signals.retain(|(_, _, at)| at.elapsed() < Duration::from_secs(10));
            }
            _ = ping.tick(), if connacked => {
                if liveness.expired(Instant::now()) { break; }
                if ws_tx.send(Message::Binary(encode_packet(0xC0, &[]).into())).await.is_err() {
                    break;
                }
            }
        }
    }
    let _ = ws_tx.close().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn presence(peer_id: &str, name: &str) -> PresencePayload {
        PresencePayload {
            peer: PeerInfo {
                peer_id: peer_id.into(),
                display_name: name.into(),
                muted: false,
                sharing: false,
            },
            ts: 1_000,
            joined_at_ms: 1_000_000,
            chat: None,
            chats: Vec::new(),
        }
    }

    #[test]
    fn mqtt_publish_roundtrip() {
        let packet = mqtt_publish_packet(7, "kotori-call/v1/ABC/presence/p-1", b"hello", true);
        let mut buf = packet.clone();
        assert_eq!(
            parse_packet(&mut buf),
            Some(MqttPacket::Publish {
                topic: "kotori-call/v1/ABC/presence/p-1".into(),
                payload: b"hello".to_vec(),
                packet_id: Some(7),
                retain: true,
            })
        );
        assert!(buf.is_empty());
    }

    #[test]
    fn mqtt_large_payload_and_partial_parse() {
        // SDP 相当の大きなペイロード（remaining length 2バイト以上）
        let payload = vec![b'x'; 5000];
        let packet = mqtt_publish_packet(9, "t/signal/p-2", &payload, false);
        let mut buf = packet[..100].to_vec();
        assert_eq!(parse_packet(&mut buf), None); // 途中では取り出さない
        buf.extend_from_slice(&packet[100..]);
        match parse_packet(&mut buf) {
            Some(MqttPacket::Publish { payload: got, .. }) => assert_eq!(got.len(), 5000),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn mqtt_connect_has_will() {
        let packet = mqtt_connect_packet("kotori-p-1", "kotori-call/v1/ABC/presence/p-1");
        assert_eq!(packet[0], 0x10);
        let text = String::from_utf8_lossy(&packet);
        assert!(text.contains("MQTT"));
        assert!(text.contains("kotori-call/v1/ABC/presence/p-1"));
    }

    #[test]
    fn presence_sender_id_must_match_topic() {
        // 自分のトピックに他人のIDを入れた presence は弾く。
        let spoof = presence("p-victim", "なりすまし");
        assert!(validate_presence("p-attacker", &spoof, false, 1_000, 1_000_000).is_none());
        // 一致すれば通る。
        let ok = presence("p-attacker", "あお");
        let (peer, joined) = validate_presence("p-attacker", &ok, false, 1_000, 1_000_000).unwrap();
        assert_eq!(peer.peer_id, "p-attacker");
        assert_eq!(joined, 1_000_000);
        // トピック細工（区切り・ワイルドカード）は弾く。
        assert!(!is_valid_peer_id("p-a/b"));
        assert!(!is_valid_peer_id("p-#"));
        assert!(!is_valid_peer_id("p-+"));
        // 古い retained は弾く。
        let old = presence("p-1", "あお");
        assert!(validate_presence("p-1", &old, true, 1_000 + 91, 1_000_000).is_none());
        // 未来 ts の retained（時計が進んだ端末の異常終了の残り）は
        // 幽霊として席を塞ぐので弾く。live heartbeat は通す。
        let mut ghost = presence("p-1", "あお");
        ghost.ts = 1_000 + 3_600;
        assert!(validate_presence("p-1", &ghost, true, 1_000, 1_000_000).is_none());
        assert!(validate_presence("p-1", &ghost, false, 1_000, 1_000_000).is_some());
        // 時計が1時間進んだ端末（ts/joined とも +3600秒）も捨てず、
        // claim は自分の時計の枠（入室5秒前）へ写る。
        let mut fast = presence("p-1", "あお");
        fast.ts = 1_000 + 3_600;
        fast.joined_at_ms = (1_000 + 3_600) * 1_000 - 5_000;
        let (_, joined) = validate_presence("p-1", &fast, false, 1_000, 1_000_000).unwrap();
        assert_eq!(joined, 995_000);
        // 時計が1時間遅れた端末も同様に写る（live heartbeat 前提）。
        let mut slow = presence("p-1", "あお");
        slow.ts = 4_600; // 受信側 now=8_200 に対して1時間遅れ
        slow.joined_at_ms = 4_600_000 - 5_000;
        let (_, joined) = validate_presence("p-1", &slow, false, 8_200, 8_200_000).unwrap();
        assert_eq!(joined, 8_195_000);
        // 表示名が不正なら弾く。
        let bad_name = presence("p-1", "   ");
        assert!(validate_presence("p-1", &bad_name, false, 1_000, 1_000_000).is_none());
    }

    #[test]
    fn presence_chat_is_backward_compatible() {
        // 旧クライアントの presence（chat 無し）が読める。
        let old = br#"{"peer":{"peer_id":"p-1","display_name":"ao","muted":false,"sharing":false},"ts":1000,"joined_at_ms":1000000}"#;
        let parsed: PresencePayload = serde_json::from_slice(old).unwrap();
        assert_eq!(parsed.chat, None);
        // chat が無い時は JSON にも出ない（旧クライアントへ余計な物を送らない）。
        let json = serde_json::to_string(&presence("p-1", "あお")).unwrap();
        assert!(!json.contains("chat"), "{json}");
        // chat 付き presence は往復でき、chat を知らない旧形式の
        // 構造体でも未知フィールドとして無視して読める。
        let mut with_chat = presence("p-1", "あお");
        with_chat.chat = Some(ChatPayload {
            seq: 3,
            text: "👍".into(),
        });
        let json = serde_json::to_string(&with_chat).unwrap();
        assert!(json.contains(r#""chat":{"seq":3,"text":"👍"}"#), "{json}");
        let parsed: PresencePayload = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.chat, with_chat.chat);
        #[derive(Deserialize)]
        struct OldPresence {
            peer: PeerInfo,
            ts: u64,
            #[serde(default)]
            joined_at_ms: u64,
        }
        let old_view: OldPresence = serde_json::from_str(&json).unwrap();
        assert_eq!(old_view.peer.peer_id, "p-1");
        assert_eq!(old_view.ts, 1_000);
        assert_eq!(old_view.joined_at_ms, 1_000_000);
    }

    #[test]
    fn chat_emission_dedups_by_seq() {
        let chat = |seq: u64, text: &str| ChatPayload {
            seq,
            text: text.into(),
        };
        // 初回 presence の古い chat は基準記録のみで表示しない。
        assert_eq!(chat_emission(true, 0, Some(&chat(5, "古い"))), (5, None));
        // 初回に chat が無ければ基準は 0。最初の発言 seq=1 は表示する。
        assert_eq!(chat_emission(true, 0, None), (0, None));
        assert_eq!(
            chat_emission(false, 0, Some(&chat(1, "やあ"))),
            (1, Some("やあ".to_string()))
        );
        // heartbeat の繰り返し・巻き戻りは表示しない。
        assert_eq!(chat_emission(false, 5, Some(&chat(5, "古い"))), (5, None));
        assert_eq!(
            chat_emission(false, 5, Some(&chat(3, "巻き戻り"))),
            (5, None)
        );
        // seq が増えたら表示し、本文は検証される。
        assert_eq!(
            chat_emission(false, 5, Some(&chat(6, "  🐦 "))),
            (6, Some("🐦".to_string()))
        );
        // 不正な本文は表示しないが seq は進む（再処理しない）。
        assert_eq!(chat_emission(false, 6, Some(&chat(7, "   "))), (7, None));
        assert_eq!(
            chat_emission(false, 7, Some(&chat(8, &"あ".repeat(201)))),
            (8, None)
        );
        // chat が無い presence では基準は変わらない。
        assert_eq!(chat_emission(false, 8, None), (8, None));
    }

    #[test]
    fn chat_emissions_restore_history_in_order() {
        let chat = |seq: u64, text: &str| ChatPayload {
            seq,
            text: text.into(),
        };
        // 切断中に送られた複数件が seq 順に復元される（並びが乱れていても）。
        let history = vec![chat(7, "3"), chat(5, "1"), chat(6, "2")];
        assert_eq!(
            chat_emissions(false, 4, Some(&chat(7, "3")), &history),
            (7, vec!["1".to_string(), "2".to_string(), "3".to_string()])
        );
        // 既に見た分・重複は出さない。
        let history = vec![chat(5, "1"), chat(5, "1"), chat(6, "2")];
        assert_eq!(
            chat_emissions(false, 5, None, &history),
            (6, vec!["2".to_string()])
        );
        // 初回 presence は基準記録のみ（入室前の会話を再表示しない）。
        assert_eq!(
            chat_emissions(true, 0, None, &history),
            (6, Vec::<String>::new())
        );
        // 履歴が無い旧クライアント分は chat 1件に落とす。
        assert_eq!(
            chat_emissions(false, 0, Some(&chat(1, "やあ")), &[]),
            (1, vec!["やあ".to_string()])
        );
    }

    #[test]
    fn presence_clock_skew_correction() {
        // 時計が4分遅れた端末: ts も claim 時刻も4分前。
        // 補正後は受信側の時刻系に寄り、先着扱いにならない。
        let mut slow = presence("p-1", "あお");
        slow.ts = 1_000 - 240;
        slow.joined_at_ms = 1_000_000 - 240_000;
        let (_, joined) = validate_presence("p-1", &slow, false, 1_000, 1_000_000).unwrap();
        assert_eq!(joined, 1_000_000);
        // 時計が4分進んだ端末も同様に寄る。
        let mut fast = presence("p-1", "あお");
        fast.ts = 1_000 + 240;
        fast.joined_at_ms = 1_000_000 + 240_000;
        let (_, joined) = validate_presence("p-1", &fast, false, 1_000, 1_000_000).unwrap();
        assert_eq!(joined, 1_000_000);
        // 長く在室している人（claim が10分前、ts は現在）は触らない。
        let mut old = presence("p-1", "あお");
        old.joined_at_ms = 1_000_000 - 600_000;
        let (_, joined) = validate_presence("p-1", &old, false, 1_000, 1_000_000).unwrap();
        assert_eq!(joined, 400_000);
    }

    #[test]
    fn signal_sender_id_must_match_topic() {
        let base = "kotori-call/v1/ROOM";
        let envelope = SignalEnvelope {
            from: "p-victim".into(),
            payload: SignalPayload::Offer { sdp: "v=0".into() },
        };
        // 送信者階層が攻撃者なのに封筒が被害者ID → 弾く。
        assert!(validate_signal(
            base,
            &format!("{base}/signal/p-me/p-attacker"),
            "p-me",
            &envelope
        )
        .is_none());
        // 一致すれば通る。
        let ok = SignalEnvelope {
            from: "p-friend".into(),
            payload: SignalPayload::Offer { sdp: "v=0".into() },
        };
        assert_eq!(
            validate_signal(base, &format!("{base}/signal/p-me/p-friend"), "p-me", &ok),
            Some("p-friend".to_string())
        );
        // 自分宛てでない・自分から・旧形式（送信者階層なし）は弾く。
        assert!(validate_signal(
            base,
            &format!("{base}/signal/p-other/p-friend"),
            "p-me",
            &ok
        )
        .is_none());
        assert!(validate_signal(base, &format!("{base}/signal/p-me/p-me"), "p-me", &ok).is_none());
        assert!(validate_signal(base, &format!("{base}/signal/p-me"), "p-me", &ok).is_none());
    }

    #[test]
    fn capacity_race_latest_claim_evicts() {
        // 9人が同時 claim したら、最後の1人だけが退出判定になる。
        let claims: Vec<(PeerId, u64)> = (0..9)
            .map(|i| (format!("p-{i}"), 1_000 + i as u64))
            .collect();
        let evicting: Vec<&str> = claims
            .iter()
            .filter(|(id, joined)| {
                let others: Vec<(PeerId, u64)> =
                    claims.iter().filter(|(o, _)| o != id).cloned().collect();
                should_self_evict(id, *joined, &others)
            })
            .map(|(id, _)| id.as_str())
            .collect();
        assert_eq!(evicting, vec!["p-8"]);
        // 8人ちょうどなら誰も退出しない。
        let eight = &claims[..8];
        for (id, joined) in eight {
            let others: Vec<(PeerId, u64)> =
                eight.iter().filter(|(o, _)| o != id).cloned().collect();
            assert!(!should_self_evict(id, *joined, &others));
        }
        // 同着 claim は peer_id の大きい側が後着。
        let tied: Vec<(PeerId, u64)> = (0..9).map(|i| (format!("p-{i}"), 1_000)).collect();
        let others: Vec<(PeerId, u64)> = tied[..8].to_vec();
        assert!(should_self_evict("p-8", 1_000, &others));
        let others: Vec<(PeerId, u64)> = tied[1..].to_vec();
        assert!(!should_self_evict("p-0", 1_000, &others));
        // 時計ずれ補正の偏りで互いの claim が相手側で約1秒後ろに見えても（同着窓3秒）、
        // 同着扱い（peer_id順）で退出するのは1人だけ。
        let mut seated: Vec<(PeerId, u64)> = (0..7)
            .map(|i| (format!("p-{i}"), 1_000 + i as u64 * 4_000))
            .collect();
        seated.push(("p-b".into(), 100_900));
        assert!(!should_self_evict("p-a", 100_000, &seated));
        seated[7] = ("p-a".into(), 100_900);
        assert!(should_self_evict("p-b", 100_000, &seated));
        // 旧クライアント（joined_at_ms=0）は先行者扱いで追い出されない。
        let mut others: Vec<(PeerId, u64)> = (0..7)
            .map(|i| (format!("p-{i}"), 100_000 + i as u64 * 4_000))
            .collect();
        others.push(("p-new".into(), 200_000));
        assert!(!should_self_evict("p-old", 0, &others));
        // 循環ケース: claim が t / t+2.5秒 / t+5秒 で peer_id が逆順でも
        // 退出するのはちょうど後着の分だけ（窓方式では全員残った）。
        let mut crowd: Vec<(PeerId, u64)> = (0..6)
            .map(|i| (format!("p-{i}"), 10_000 + i as u64 * 10_000))
            .collect();
        crowd.push(("p-c".into(), 100_000));
        crowd.push(("p-b".into(), 102_500));
        crowd.push(("p-a".into(), 105_000));
        let evicting: Vec<&str> = crowd
            .iter()
            .filter(|(id, joined)| {
                let others: Vec<(PeerId, u64)> =
                    crowd.iter().filter(|(o, _)| o != id).cloned().collect();
                should_self_evict(id, *joined, &others)
            })
            .map(|(id, _)| id.as_str())
            .collect();
        assert_eq!(evicting, vec!["p-a"]);
        assert!(should_self_evict(
            "p-new",
            200_000,
            &others[..7]
                .iter()
                .cloned()
                .chain([("p-old".into(), 0)])
                .collect::<Vec<_>>()
        ));
    }

    #[test]
    fn liveness_expires_without_rx() {
        let start = Instant::now();
        let mut liveness = Liveness::new(start);
        assert!(!liveness.expired(start + RX_TIMEOUT - Duration::from_secs(1)));
        assert!(liveness.expired(start + RX_TIMEOUT + Duration::from_secs(1)));
        // 受信で延びる（PINGRESP や presence が来ている間は切らない）。
        liveness.touch(start + Duration::from_secs(20));
        assert!(!liveness
            .expired(start + Duration::from_secs(20) + RX_TIMEOUT - Duration::from_secs(1)));
    }

    #[test]
    fn pending_signals_are_bounded() {
        let mut pending = Vec::new();
        let now = Instant::now();
        for _ in 0..100 {
            push_pending(
                &mut pending,
                "p-flood".into(),
                SignalPayload::Offer { sdp: "v=0".into() },
                now,
            );
        }
        assert_eq!(pending.len(), MAX_PENDING_PER_SENDER);
        for i in 0..100 {
            push_pending(
                &mut pending,
                format!("p-{i}"),
                SignalPayload::Offer { sdp: "v=0".into() },
                now,
            );
        }
        assert!(pending.len() <= MAX_PENDING_SIGNALS);
    }

    #[test]
    fn seen_packets_bounded_fifo() {
        let mut seen = SeenPackets::default();
        assert!(seen.insert((1, "t".into())));
        assert!(!seen.insert((1, "t".into()))); // 重複
        for i in 0..2000u16 {
            seen.insert((i, "x".into()));
        }
        assert!(seen.set.len() <= 1024);
        // 最近のものは重複判定が効く。
        assert!(!seen.insert((1999, "x".into())));
    }
}
