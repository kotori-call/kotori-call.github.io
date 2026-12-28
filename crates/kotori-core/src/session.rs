//! クライアント側の通話セッション状態機械。
//!
//! WebSocket や WebRTC そのものには触れず、シグナリングサーバーから来た
//! [`ServerMessage`] を「次に何をすべきか」([`SessionAction`]) に変換する。
//! こうしておくと Windows / Android どちらの UI からも同じロジックを使え、
//! ネットワークなしで単体テストできる。
//!
//! 接続の約束事: **後から入った側が、先にいた全員へ offer を出す。**
//! 先にいた側は offer を待つだけなので、両側から同時に offer が飛ぶ
//! (glare) ことがない。

use std::collections::BTreeMap;

use kotori_protocol::{
    validate_chat_text, validate_display_name, ClientMessage, PeerId, PeerInfo, ProtocolError,
    RoomCode, ServerMessage, SignalPayload, MAX_PEERS_PER_ROOM,
};

/// セッションが呼び出し側（UI / WebRTC 層）にやってほしいこと。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionAction {
    /// このピアへ WebRTC の offer を作って送る。
    CreateOffer { to: PeerId },
    /// 受信した SDP / ICE を、そのピアの WebRTC 接続へ渡す。
    DeliverSignal {
        from: PeerId,
        payload: SignalPayload,
    },
    /// 新しいピアが入ってきた（相手から offer が来るのを待つ）。
    PeerJoined { peer: PeerInfo },
    /// ピアが抜けたので、その WebRTC 接続を閉じる。
    ClosePeer { peer_id: PeerId },
    /// ピアのミュート／画面共有状態が変わった（UI 更新用）。
    PeerStateChanged { peer: PeerInfo },
    /// サーバーからエラーが返った（UI にそのまま出せる文面）。
    ShowError { message: String },
    /// チャットが届いた（UI のチャットログへ出す）。
    ChatReceived {
        peer_id: PeerId,
        display_name: String,
        text: String,
    },
}

/// offer を出す側の決め方。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OfferRule {
    /// 後から入った側が offer（シグナリングサーバーが入室順を保証する方式）。
    #[default]
    LaterJoiner,
    /// ピアIDの小さい側が offer（公開ブローカー方式。入室順が保証されず
    /// 同時入室があり得るため、ID順で決定的に片側だけが offer する）。
    SmallerPeerId,
}

/// 1つの部屋に対するクライアント側の状態。
#[derive(Debug, Default)]
pub struct CallSession {
    self_id: Option<PeerId>,
    room: Option<RoomCode>,
    peers: BTreeMap<PeerId, PeerInfo>,
    /// 満員で受け付けられなかった相手（席が空いたら昇格させる）。
    /// 同時入室競合で後着が退出した後、先着を永久に無視しないため。
    /// bool は「後から入った自分が offer する相手か」（Joined 溢れ分）。
    /// 挿入順（Joined 溢れ分は claim 順、PeerJoined 溢れ分は到着順）を
    /// 保ち、昇格は先頭から。BTreeMap だと peer_id 順に昇格してしまい、
    /// claim 最古の待機者より後着が先に席に着く。
    pending_peers: Vec<(PeerId, PeerInfo, bool)>,
    /// pending 中に届いた signal（昇格時に流す。上限付き）。
    pending_signals: Vec<(PeerId, SignalPayload)>,
    /// pending 中に届いたチャット（昇格時に流す。1人5件・全体32件）。
    /// 輸送側は seq を進めて発行済み扱いにするため、ここで捨てると
    /// 待機者が席に着く前に送った文が復元不能に消える。
    pending_chats: Vec<(PeerId, String, String)>,
    muted: bool,
    sharing: bool,
    offer_rule: OfferRule,
    /// チャット受信レート制限（相手ごとのトークンバケット）。
    /// 細工した参加者の連投で UI が埋まらないようにする。
    chat_buckets: BTreeMap<PeerId, ChatBucket>,
}

/// チャット受信のバースト上限（通）。短い連投（リアクション連打等）は
/// そのまま表示し、それ以上は回復待ちにする。
/// 満員待機（pending）の上限。輸送側が渡す着席7人＋待機24人まで。
const MAX_PENDING_PEERS: usize = 24;
const CHAT_BURST: u64 = 8;
/// トークン1通分の回復時間。
const CHAT_REFILL: std::time::Duration = std::time::Duration::from_millis(400);

/// 相手1人分のチャット受信トークンバケット。
/// 容量 [`CHAT_BURST`] 通、[`CHAT_REFILL`] で1通分回復する。
/// 残量は「マイクロ秒換算の残り時間」として整数で持つ
/// （1通 = 400_000、満タン = 3_200_000）。浮動小数点の丸めで
/// ちょうど400ms経過時に回復し損ねることがない。
#[derive(Debug)]
struct ChatBucket {
    /// 残りトークン量（マイクロ秒換算）。
    credit_us: u64,
    updated_at: std::time::Instant,
}

impl ChatBucket {
    fn new(now: std::time::Instant) -> Self {
        Self {
            credit_us: CHAT_BURST * CHAT_REFILL.as_micros() as u64,
            updated_at: now,
        }
    }

    /// 経過時間分を回復させてから、1通分あれば消費して true。
    fn try_take(&mut self, now: std::time::Instant) -> bool {
        let cost = CHAT_REFILL.as_micros() as u64;
        let capacity = CHAT_BURST * cost;
        // 時計が巻き戻ることはないが、duration_since の panic を避ける。
        let elapsed_us = now
            .checked_duration_since(self.updated_at)
            .map(|d| d.as_micros().min(u64::MAX as u128) as u64)
            .unwrap_or(0);
        self.credit_us = self.credit_us.saturating_add(elapsed_us).min(capacity);
        self.updated_at = now;
        if self.credit_us < cost {
            return false;
        }
        self.credit_us -= cost;
        true
    }
}

impl CallSession {
    pub fn new() -> Self {
        Self::default()
    }

    /// 入室リクエストを作る。表示名とルームコードはここで検証する。
    pub fn join_message(
        room_code: &str,
        display_name: &str,
    ) -> Result<ClientMessage, ProtocolError> {
        Ok(ClientMessage::Join {
            room: RoomCode::parse(room_code)?,
            display_name: validate_display_name(display_name)?,
        })
    }

    pub fn set_offer_rule(&mut self, rule: OfferRule) {
        self.offer_rule = rule;
    }

    fn should_offer_to(&self, peer_id: &str) -> bool {
        match self.offer_rule {
            OfferRule::LaterJoiner => true,
            OfferRule::SmallerPeerId => self
                .self_id
                .as_deref()
                .map(|me| me < peer_id)
                .unwrap_or(false),
        }
    }

    pub fn is_joined(&self) -> bool {
        self.self_id.is_some()
    }

    pub fn self_id(&self) -> Option<&PeerId> {
        self.self_id.as_ref()
    }

    pub fn room(&self) -> Option<&RoomCode> {
        self.room.as_ref()
    }

    /// 自分以外の参加者（PeerId 順で安定しているので UI 表示がぶれない）。
    pub fn peers(&self) -> impl Iterator<Item = &PeerInfo> {
        self.peers.values()
    }

    pub fn peer_count(&self) -> usize {
        self.peers.len()
    }

    pub fn is_muted(&self) -> bool {
        self.muted
    }

    pub fn is_sharing(&self) -> bool {
        self.sharing
    }

    /// ミュート切り替え。状態が変わったときだけサーバーへ送る文を返す。
    pub fn set_muted(&mut self, muted: bool) -> Option<ClientMessage> {
        if self.muted == muted {
            return None;
        }
        self.muted = muted;
        Some(ClientMessage::SetMute { muted })
    }

    /// 画面共有の開始／停止。状態が変わったときだけ送る文を返す。
    pub fn set_sharing(&mut self, sharing: bool) -> Option<ClientMessage> {
        if self.sharing == sharing {
            return None;
        }
        self.sharing = sharing;
        Some(ClientMessage::SetSharing { sharing })
    }

    /// 退出する。ローカル状態を空に戻し、サーバーへ送る文を返す。
    pub fn leave(&mut self) -> ClientMessage {
        self.self_id = None;
        self.room = None;
        self.peers.clear();
        self.pending_peers.clear();
        self.pending_signals.clear();
        self.pending_chats.clear();
        self.chat_buckets.clear();
        self.muted = false;
        self.sharing = false;
        ClientMessage::Leave
    }

    fn pending_contains(&self, peer_id: &PeerId) -> bool {
        self.pending_peers.iter().any(|(id, _, _)| id == peer_id)
    }

    fn pending_remove(&mut self, peer_id: &PeerId) {
        self.pending_peers.retain(|(id, _, _)| id != peer_id);
    }

    /// チャット本文・名前を検証し、レート制限を通ったら表示アクションを返す。
    fn accept_chat(
        &mut self,
        peer_id: PeerId,
        display_name: String,
        text: String,
    ) -> Option<SessionAction> {
        // 検証を通った分だけトークンバケットで制限する
        // （不正な本文・名前で正規の発言枠を消費させない）。
        match (
            validate_display_name(&display_name),
            validate_chat_text(&text),
        ) {
            (Ok(display_name), Some(text)) => {
                let now = std::time::Instant::now();
                let bucket = self
                    .chat_buckets
                    .entry(peer_id.clone())
                    .or_insert_with(|| ChatBucket::new(now));
                if !bucket.try_take(now) {
                    return None;
                }
                Some(SessionAction::ChatReceived {
                    peer_id,
                    display_name,
                    text,
                })
            }
            _ => None,
        }
    }

    /// サーバーからのメッセージを処理し、次にやることを返す。
    pub fn handle(&mut self, message: ServerMessage) -> Vec<SessionAction> {
        match message {
            ServerMessage::Joined {
                peer_id,
                room,
                peers,
            } => {
                self.self_id = Some(peer_id);
                self.room = Some(room);
                self.peers.clear();
                self.pending_peers.clear();
                self.pending_signals.clear();
                self.pending_chats.clear();
                self.chat_buckets.clear();
                // 既定は後から入った自分が先行ピア全員へ offer。
                // SmallerPeerId では ID の小さい側だけが offer する。
                let mut actions = Vec::new();
                for peer in peers {
                    // 人数上限の防御層: 輸送側（MQTT の同時入室競合等）で
                    // 上限を超えて届いても、mesh は最大人数までに抑える。
                    // 自分を含めて MAX_PEERS_PER_ROOM 人まで。
                    if Some(&peer.peer_id) == self.self_id.as_ref()
                        || self.peers.contains_key(&peer.peer_id)
                        || self.pending_contains(&peer.peer_id)
                    {
                        continue;
                    }
                    if self.peers.len() >= MAX_PEERS_PER_ROOM.saturating_sub(1) {
                        // 溢れ分は捨てず pending へ（席が空いたら昇格）。
                        if self.pending_peers.len() < MAX_PENDING_PEERS {
                            self.pending_peers.push((peer.peer_id.clone(), peer, true));
                        }
                        continue;
                    }
                    let to = peer.peer_id.clone();
                    let offer = self.should_offer_to(&to);
                    self.peers.insert(peer.peer_id.clone(), peer);
                    if offer {
                        actions.push(SessionAction::CreateOffer { to });
                    }
                }
                actions
            }
            ServerMessage::PeerJoined { peer } => {
                if Some(&peer.peer_id) == self.self_id.as_ref()
                    || self.peers.contains_key(&peer.peer_id)
                {
                    return Vec::new();
                }
                if self.peers.len() >= MAX_PEERS_PER_ROOM.saturating_sub(1) {
                    // 満員でも捨てない。同時入室競合で後着が退出すれば
                    // 席が空くので、その時に昇格させる（上限は守る）。
                    if !self.pending_contains(&peer.peer_id)
                        && self.pending_peers.len() < MAX_PENDING_PEERS
                    {
                        self.pending_peers.push((peer.peer_id.clone(), peer, false));
                    }
                    return Vec::new();
                }
                self.pending_remove(&peer.peer_id);
                self.peers.insert(peer.peer_id.clone(), peer.clone());
                // 既定は offer が相手（後から入った側）から来るので待つ。
                // SmallerPeerId では自分の ID が小さい時だけ自分が offer する。
                if self.offer_rule == OfferRule::SmallerPeerId
                    && self.should_offer_to(&peer.peer_id)
                {
                    vec![
                        SessionAction::PeerJoined { peer: peer.clone() },
                        SessionAction::CreateOffer {
                            to: peer.peer_id.clone(),
                        },
                    ]
                } else {
                    vec![SessionAction::PeerJoined { peer }]
                }
            }
            ServerMessage::PeerLeft { peer_id } => {
                // レート制限の記録も消す（入退室の繰り返しで際限なく
                // 溜まらない。再入室した相手の最初の発言も落とさない）。
                self.chat_buckets.remove(&peer_id);
                self.pending_remove(&peer_id);
                self.pending_signals.retain(|(from, _)| from != &peer_id);
                self.pending_chats.retain(|(from, _, _)| from != &peer_id);
                if self.peers.remove(&peer_id).is_none() {
                    return Vec::new();
                }
                let mut actions = vec![SessionAction::ClosePeer { peer_id }];
                // 席が空いたら pending を昇格させる。
                while self.peers.len() < MAX_PEERS_PER_ROOM.saturating_sub(1) {
                    if self.pending_peers.is_empty() {
                        break;
                    }
                    let (id, peer, offer_as_later_joiner) = self.pending_peers.remove(0);
                    self.peers.insert(id.clone(), peer.clone());
                    actions.push(SessionAction::PeerJoined { peer });
                    let offer = match self.offer_rule {
                        OfferRule::LaterJoiner => offer_as_later_joiner,
                        OfferRule::SmallerPeerId => self.should_offer_to(&id),
                    };
                    if offer {
                        actions.push(SessionAction::CreateOffer { to: id.clone() });
                    }
                    let mut rest = Vec::new();
                    for (from, payload) in self.pending_signals.drain(..) {
                        if from == id {
                            actions.push(SessionAction::DeliverSignal { from, payload });
                        } else {
                            rest.push((from, payload));
                        }
                    }
                    self.pending_signals = rest;
                    // 待機中に届いたチャットも昇格時に流す（検証・
                    // レート制限は受信時と同じ経路を通す）。
                    let mut rest_chats = Vec::new();
                    for (from, display_name, text) in std::mem::take(&mut self.pending_chats) {
                        if from == id {
                            if let Some(action) = self.accept_chat(from, display_name, text) {
                                actions.push(action);
                            }
                        } else {
                            rest_chats.push((from, display_name, text));
                        }
                    }
                    self.pending_chats = rest_chats;
                }
                actions
            }
            ServerMessage::Signal { from, payload } => {
                if self.peers.contains_key(&from) {
                    vec![SessionAction::DeliverSignal { from, payload }]
                } else if self.pending_contains(&from)
                    && self.pending_signals.len() < 64
                    && self
                        .pending_signals
                        .iter()
                        .filter(|(f, _)| f == &from)
                        .count()
                        < 16
                {
                    // 満員で保留中の相手の offer/ICE は昇格時まで保持する。
                    self.pending_signals.push((from, payload));
                    Vec::new()
                } else {
                    // 知らないピアからのシグナルは捨てる（退出済み等）。
                    Vec::new()
                }
            }
            ServerMessage::PeerState {
                peer_id,
                muted,
                sharing,
            } => match self.peers.get_mut(&peer_id) {
                Some(peer) => {
                    peer.muted = muted;
                    peer.sharing = sharing;
                    vec![SessionAction::PeerStateChanged { peer: peer.clone() }]
                }
                None => {
                    if let Some((_, peer, _)) = self
                        .pending_peers
                        .iter_mut()
                        .find(|(id, _, _)| id == &peer_id)
                    {
                        peer.muted = muted;
                        peer.sharing = sharing;
                    }
                    Vec::new()
                }
            },
            ServerMessage::Chat {
                peer_id,
                display_name,
                text,
            } => {
                // 輸送側でも検証済みのはずだが、本文・名前はここでも
                // 検証してから UI へ渡す（制御文字でのログ行偽装防止）。
                // 自分宛てのエコーは出さない（自分の送信は UI が表示する）。
                // 入室確定前・参加者一覧にいない相手（満員で弾かれた側や
                // 部屋コードを知る第三者）のチャットも出さない。
                if Some(&peer_id) == self.self_id.as_ref() || !self.is_joined() {
                    return Vec::new();
                }
                if self.peers.contains_key(&peer_id) {
                    return self
                        .accept_chat(peer_id, display_name, text)
                        .into_iter()
                        .collect();
                }
                // 満員待機中の相手の文は捨てず保留し、昇格時に流す
                // （1人5件・全体32件。検証は保留前にも通す）。
                if self.pending_contains(&peer_id)
                    && self.pending_chats.len() < 32
                    && self
                        .pending_chats
                        .iter()
                        .filter(|(from, _, _)| from == &peer_id)
                        .count()
                        < 5
                    && validate_display_name(&display_name).is_ok()
                    && validate_chat_text(&text).is_some()
                {
                    self.pending_chats.push((peer_id, display_name, text));
                }
                Vec::new()
            }
            ServerMessage::Error { message, .. } => {
                vec![SessionAction::ShowError { message }]
            }
            ServerMessage::Pong => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(id: &str, name: &str) -> PeerInfo {
        PeerInfo {
            peer_id: id.to_string(),
            display_name: name.to_string(),
            muted: false,
            sharing: false,
        }
    }

    fn joined_session() -> CallSession {
        let mut session = CallSession::new();
        let actions = session.handle(ServerMessage::Joined {
            peer_id: "peer-2".to_string(),
            room: RoomCode::parse("KOTORI").unwrap(),
            peers: vec![peer("peer-1", "あお")],
        });
        assert_eq!(
            actions,
            vec![SessionAction::CreateOffer {
                to: "peer-1".to_string()
            }]
        );
        session
    }

    #[test]
    fn join_message_validates_input() {
        assert!(CallSession::join_message("kotori", " あお ").is_ok());
        assert!(CallSession::join_message("ab", "あお").is_err());
        assert!(CallSession::join_message("KOTORI", "  ").is_err());
    }

    #[test]
    fn later_joiner_offers_to_everyone_already_there() {
        let mut session = CallSession::new();
        let actions = session.handle(ServerMessage::Joined {
            peer_id: "peer-3".to_string(),
            room: RoomCode::parse("KOTORI").unwrap(),
            peers: vec![peer("peer-1", "あお"), peer("peer-2", "友達")],
        });
        assert_eq!(actions.len(), 2);
        assert!(session.is_joined());
        assert_eq!(session.peer_count(), 2);
    }

    #[test]
    fn existing_peer_waits_for_offer_from_newcomer() {
        let mut session = joined_session();
        let actions = session.handle(ServerMessage::PeerJoined {
            peer: peer("peer-3", "友達2"),
        });
        // 自分からは offer を出さない（相手が出す）
        assert!(matches!(
            actions.as_slice(),
            [SessionAction::PeerJoined { .. }]
        ));
        assert_eq!(session.peer_count(), 2);
        // 重複通知は無視
        assert!(session
            .handle(ServerMessage::PeerJoined {
                peer: peer("peer-3", "友達2"),
            })
            .is_empty());
    }

    #[test]
    fn signal_only_delivered_from_known_peer() {
        let mut session = joined_session();
        let offer = SignalPayload::Offer {
            sdp: "v=0".to_string(),
        };
        let actions = session.handle(ServerMessage::Signal {
            from: "peer-1".to_string(),
            payload: offer.clone(),
        });
        assert_eq!(
            actions,
            vec![SessionAction::DeliverSignal {
                from: "peer-1".to_string(),
                payload: offer.clone(),
            }]
        );
        assert!(session
            .handle(ServerMessage::Signal {
                from: "peer-99".to_string(),
                payload: offer,
            })
            .is_empty());
    }

    #[test]
    fn peer_left_closes_connection_once() {
        let mut session = joined_session();
        assert_eq!(
            session.handle(ServerMessage::PeerLeft {
                peer_id: "peer-1".to_string(),
            }),
            vec![SessionAction::ClosePeer {
                peer_id: "peer-1".to_string(),
            }]
        );
        assert!(session
            .handle(ServerMessage::PeerLeft {
                peer_id: "peer-1".to_string(),
            })
            .is_empty());
        assert_eq!(session.peer_count(), 0);
    }

    #[test]
    fn peer_state_and_local_toggles() {
        let mut session = joined_session();
        let actions = session.handle(ServerMessage::PeerState {
            peer_id: "peer-1".to_string(),
            muted: true,
            sharing: true,
        });
        match &actions[..] {
            [SessionAction::PeerStateChanged { peer }] => {
                assert!(peer.muted && peer.sharing);
            }
            other => panic!("unexpected: {other:?}"),
        }
        // 同じ状態への切り替えでは何も送らない
        assert_eq!(session.set_muted(false), None);
        assert_eq!(
            session.set_muted(true),
            Some(ClientMessage::SetMute { muted: true })
        );
        assert_eq!(
            session.set_sharing(true),
            Some(ClientMessage::SetSharing { sharing: true })
        );
    }

    #[test]
    fn smaller_peer_id_rule_offers_exactly_once() {
        // 同時入室: 両者が相手を PeerJoined で見ても offer は片側だけ。
        let mut a = CallSession::new();
        a.set_offer_rule(OfferRule::SmallerPeerId);
        a.handle(ServerMessage::Joined {
            peer_id: "peer-a".into(),
            room: RoomCode::parse("KOTORI").unwrap(),
            peers: vec![],
        });
        let actions = a.handle(ServerMessage::PeerJoined {
            peer: peer("peer-b", "友達"),
        });
        assert!(actions
            .iter()
            .any(|x| matches!(x, SessionAction::CreateOffer { .. })));

        let mut b = CallSession::new();
        b.set_offer_rule(OfferRule::SmallerPeerId);
        // b が先行ピア a を見て入室しても offer しない（a が出す）。
        let actions = b.handle(ServerMessage::Joined {
            peer_id: "peer-b".into(),
            room: RoomCode::parse("KOTORI").unwrap(),
            peers: vec![peer("peer-a", "あお")],
        });
        assert!(actions.is_empty());
        assert_eq!(b.peer_count(), 1);
    }

    #[test]
    fn room_capacity_is_enforced_in_session() {
        // 同時入室の競合で上限超えの PeerJoined が届いても mesh は増えない。
        let mut session = CallSession::new();
        session.handle(ServerMessage::Joined {
            peer_id: "me".into(),
            room: RoomCode::parse("KOTORI").unwrap(),
            peers: vec![],
        });
        for i in 0..(MAX_PEERS_PER_ROOM + 3) {
            session.handle(ServerMessage::PeerJoined {
                peer: peer(&format!("peer-{i}"), "友達"),
            });
        }
        assert_eq!(session.peer_count(), MAX_PEERS_PER_ROOM - 1);

        // Joined の既存ピア一覧が上限超えでも切り捨てる。
        let mut session = CallSession::new();
        let many: Vec<PeerInfo> = (0..MAX_PEERS_PER_ROOM + 2)
            .map(|i| peer(&format!("peer-{i}"), "友達"))
            .collect();
        session.handle(ServerMessage::Joined {
            peer_id: "me".into(),
            room: RoomCode::parse("KOTORI").unwrap(),
            peers: many,
        });
        assert_eq!(session.peer_count(), MAX_PEERS_PER_ROOM - 1);
    }

    #[test]
    fn pending_peer_promoted_when_seat_frees() {
        // 満員で保留した相手は、席が空いたら保留 signal ごと昇格する。
        let mut session = CallSession::new();
        session.set_offer_rule(OfferRule::SmallerPeerId);
        let existing: Vec<PeerInfo> = (0..MAX_PEERS_PER_ROOM - 1)
            .map(|i| peer(&format!("peer-{i}"), "友達"))
            .collect();
        session.handle(ServerMessage::Joined {
            peer_id: "me".into(),
            room: RoomCode::parse("KOTORI").unwrap(),
            peers: existing,
        });
        assert!(session
            .handle(ServerMessage::PeerJoined {
                peer: peer("zz-waiting", "待機中"),
            })
            .is_empty());
        let offer = SignalPayload::Offer { sdp: "v=0".into() };
        assert!(session
            .handle(ServerMessage::Signal {
                from: "zz-waiting".into(),
                payload: offer.clone(),
            })
            .is_empty());
        // 保留中に退出した相手は昇格しない（別ケースで確認済み経路）。
        let actions = session.handle(ServerMessage::PeerLeft {
            peer_id: "peer-0".into(),
        });
        assert_eq!(session.peer_count(), MAX_PEERS_PER_ROOM - 1);
        assert!(actions.iter().any(|a| matches!(
            a,
            SessionAction::PeerJoined { peer } if peer.peer_id == "zz-waiting"
        )));
        assert!(actions.contains(&SessionAction::DeliverSignal {
            from: "zz-waiting".into(),
            payload: offer,
        }));
    }

    #[test]
    fn chat_is_validated_and_self_echo_dropped() {
        let mut session = joined_session(); // 自分は peer-2
        let actions = session.handle(ServerMessage::Chat {
            peer_id: "peer-1".into(),
            display_name: "あお".into(),
            text: "  こんにちは🐦  ".into(),
        });
        assert_eq!(
            actions,
            vec![SessionAction::ChatReceived {
                peer_id: "peer-1".into(),
                display_name: "あお".into(),
                text: "こんにちは🐦".into(),
            }]
        );
        // 自分のエコーは出さない（UI が送信時に表示する）
        assert!(session
            .handle(ServerMessage::Chat {
                peer_id: "peer-2".into(),
                display_name: "自分".into(),
                text: "やあ".into(),
            })
            .is_empty());
        // 参加者一覧にいない相手のチャットは出さない
        assert!(session
            .handle(ServerMessage::Chat {
                peer_id: "stranger".into(),
                display_name: "第三者".into(),
                text: "やあ".into(),
            })
            .is_empty());
        // 空・長すぎる本文、不正な名前は捨てる
        for (name, text) in [
            ("あお", "   "),
            ("あお", &"あ".repeat(201)),
            ("   ", "やあ"),
        ] {
            assert!(session
                .handle(ServerMessage::Chat {
                    peer_id: "peer-1".into(),
                    display_name: name.into(),
                    text: text.into(),
                })
                .is_empty());
        }
    }

    #[test]
    fn chat_burst_of_eight_is_shown_then_rate_limited() {
        let mut session = joined_session();
        let chat = |session: &mut CallSession| {
            session.handle(ServerMessage::Chat {
                peer_id: "peer-1".into(),
                display_name: "あお".into(),
                text: "やあ".into(),
            })
        };
        // バースト8通までは連投でも即時表示する
        for i in 0..8 {
            assert_eq!(chat(&mut session).len(), 1, "{i}通目");
        }
        // 9通目以降は回復（400msで1通分）まで落とす
        assert!(chat(&mut session).is_empty());
        assert!(chat(&mut session).is_empty());
    }

    #[test]
    fn chat_bucket_refills_one_token_per_400ms() {
        let start = std::time::Instant::now();
        let mut bucket = ChatBucket::new(start);
        for _ in 0..8 {
            assert!(bucket.try_take(start));
        }
        assert!(!bucket.try_take(start));
        // 400ms未満ではまだ回復しない
        assert!(!bucket.try_take(start + std::time::Duration::from_millis(399)));
        // ちょうど400msで1通分だけ回復する
        assert!(bucket.try_take(start + std::time::Duration::from_millis(400)));
        assert!(!bucket.try_take(start + std::time::Duration::from_millis(400)));
        // 長く空けても容量8通を超えては溜まらない
        let later = start + std::time::Duration::from_secs(60);
        for _ in 0..8 {
            assert!(bucket.try_take(later));
        }
        assert!(!bucket.try_take(later));
    }

    #[test]
    fn chat_rate_limit_resets_when_peer_rejoins() {
        let mut session = joined_session();
        let chat = |session: &mut CallSession| {
            session.handle(ServerMessage::Chat {
                peer_id: "peer-1".into(),
                display_name: "あお".into(),
                text: "やあ".into(),
            })
        };
        // バケットを使い切って制限にかかる状態にする
        for _ in 0..8 {
            assert_eq!(chat(&mut session).len(), 1);
        }
        assert!(chat(&mut session).is_empty());
        // 退出→再入室した相手の最初の発言は落とさない
        session.handle(ServerMessage::PeerLeft {
            peer_id: "peer-1".into(),
        });
        session.handle(ServerMessage::PeerJoined {
            peer: peer("peer-1", "あお"),
        });
        assert_eq!(chat(&mut session).len(), 1);
    }

    #[test]
    fn leave_resets_session() {
        let mut session = joined_session();
        session.set_muted(true);
        assert_eq!(session.leave(), ClientMessage::Leave);
        assert!(!session.is_joined());
        assert_eq!(session.peer_count(), 0);
        assert!(!session.is_muted());
    }

    #[test]
    fn pending_promotion_follows_claim_order_not_peer_id() {
        // 着席7人＋待機2人（claim順は peer-z が先、peer-a が後）。
        // 席が1つ空いたら peer_id の小さい peer-a でなく peer-z が昇格する。
        let mut session = CallSession::new();
        let mut peers: Vec<PeerInfo> = (1..=7)
            .map(|i| peer(&format!("peer-{i}"), "友達"))
            .collect();
        peers.push(peer("peer-z", "待機1"));
        peers.push(peer("peer-a", "待機2"));
        session.handle(ServerMessage::Joined {
            peer_id: "peer-self".to_string(),
            room: RoomCode::parse("KOTORI").unwrap(),
            peers,
        });
        assert_eq!(session.peer_count(), 7);
        let actions = session.handle(ServerMessage::PeerLeft {
            peer_id: "peer-1".to_string(),
        });
        assert!(actions.iter().any(|a| matches!(
            a,
            SessionAction::PeerJoined { peer } if peer.peer_id == "peer-z"
        )));
        assert!(!actions.iter().any(|a| matches!(
            a,
            SessionAction::PeerJoined { peer } if peer.peer_id == "peer-a"
        )));
    }

    #[test]
    fn pending_peer_chat_is_delivered_on_promotion() {
        let mut session = CallSession::new();
        let mut peers: Vec<PeerInfo> = (1..=7)
            .map(|i| peer(&format!("peer-{i}"), "友達"))
            .collect();
        peers.push(peer("peer-wait", "待機"));
        session.handle(ServerMessage::Joined {
            peer_id: "peer-self".to_string(),
            room: RoomCode::parse("KOTORI").unwrap(),
            peers,
        });
        // 待機中の文はその場では出さず、昇格時に出る。
        assert!(session
            .handle(ServerMessage::Chat {
                peer_id: "peer-wait".to_string(),
                display_name: "待機".to_string(),
                text: "こんにちは".to_string(),
            })
            .is_empty());
        let actions = session.handle(ServerMessage::PeerLeft {
            peer_id: "peer-1".to_string(),
        });
        assert!(actions.iter().any(|a| matches!(
            a,
            SessionAction::ChatReceived { text, .. } if text == "こんにちは"
        )));
    }
}
