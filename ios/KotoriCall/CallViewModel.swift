import AVFoundation
import Foundation
import UIKit

/// チャット1件（最新50件まで表示）。
struct ChatMessage: Identifiable {
    let id = UUID()
    let name: String
    let text: String
    let own: Bool
    let time = Date()
    var timeText: String {
        let f = DateFormatter()
        f.dateFormat = "HH:mm"
        // 他プラットフォーム（JST固定）と揃える
        f.timeZone = TimeZone(identifier: "Asia/Tokyo")
        return f.string(from: time)
    }
}

/// 通話画面の状態。Rust コア（NativeBridge）との橋渡しをする。
@MainActor
final class CallViewModel: ObservableObject {
    /// 表示名は保存・復元しない（毎回空欄から。空欄なら「テスト」）。
    @Published var displayName = ""
    @Published var serverURL: String {
        didSet { UserDefaults.standard.set(serverURL, forKey: "serverURL") }
    }
    @Published var roomCode = ""
    @Published private(set) var statusText = "未接続"
    @Published private(set) var isInRoom = false
    @Published private(set) var isConnecting = false
    /// 退出処理中。完了前に再入室すると古い退出が新しい通話を
    /// 殺し得るので、終わるまで入室操作を受け付けない。
    @Published private(set) var isLeaving = false
    @Published private(set) var isMuted = false
    @Published private(set) var remoteImage: UIImage?
    /// NO INPUT SIGNAL 表示の要否（Rust 側判定。未共有時は false）。
    @Published private(set) var showNoInput = false
    /// 画面スロットの持ち主が変わるたびに増える（ズームリセット用）。
    @Published private(set) var videoEpoch: UInt64 = 0
    /// お知らせ・エラー表示。古い文が残らないよう自動で消える
    /// （成功系は4秒、その他は10秒。マイク拒否の案内ボタンは別管理）。
    @Published var message: String? {
        didSet { scheduleMessageClear() }
    }
    /// 入室・退出の通知（直近1件）。無ければ nil。6秒で自動で消える。
    @Published private(set) var notice: String? {
        didSet { scheduleNoticeClear() }
    }
    /// チャットログ（最新50件）。
    @Published private(set) var chatMessages: [ChatMessage] = []
    /// チャット入力欄。
    @Published var chatDraft = ""
    /// 接続状態の要約（接続済／接続中の人数。遅延計測は無いので出さない）。
    @Published private(set) var connectionSummary = ""
    /// 全体音量 0.0〜1.0。変更で即 AudioEngine へ反映し、次回起動でも保持。
    @Published var volume: Double = 1.0 {
        didSet {
            audio.setVolume(Float(volume))
            UserDefaults.standard.set(volume, forKey: "playbackVolume")
        }
    }
    /// マイク許可が拒否されている（設定アプリへの案内ボタンを出す）。
    @Published private(set) var micPermissionDenied = false

    let coreVersion = NativeBridge.version

    private let audio = AudioEngine()
    private var statusTimer: Timer?
    private var videoTimer: Timer?
    /// 画面スロット世代の前回値。変わったら古い相手画面を消す。
    private var lastVideoEpoch: UInt64?
    /// 接続中のキャンセル要求。入室完了時に退出へ回す。
    private var joinCancelRequested = false
    /// 部屋作成失敗時に戻す前の招待情報（失敗で前の招待を消さない）。
    private var pendingRestoreServer: String?
    private var pendingRestoreCode: String?
    /// 前回確認した相手の表示名一覧。nil は基準未取得
    /// （入室直後の既存参加者を入室通知にしない）。
    private var knownPeers: [String]?
    /// message / notice の自動消去タスク（新しい表示で差し替える）。
    private var messageClearTask: Task<Void, Never>?
    private var noticeClearTask: Task<Void, Never>?

    /// message が古くならないよう期限で消す。同じ文の再表示でも
    /// didSet でタスクを作り直すので、前の期限で消えることはない。
    private func scheduleMessageClear() {
        messageClearTask?.cancel()
        guard let current = message else { return }
        // 音声失敗は無音のまま気づけないので自動で消さない
        if current.contains("音声を") { return }
        let gentle = current.contains("コピーしました")
            || current.contains("読み取りました")
            || current.contains("キャンセルしました")
        let seconds: UInt64 = gentle ? 4 : 10
        messageClearTask = Task { [weak self] in
            try? await Task.sleep(nanoseconds: seconds * 1_000_000_000)
            guard !Task.isCancelled, let self, self.message == current else { return }
            self.message = nil
        }
    }

    private func scheduleNoticeClear() {
        noticeClearTask?.cancel()
        guard let current = notice else { return }
        noticeClearTask = Task { [weak self] in
            try? await Task.sleep(nanoseconds: 6_000_000_000)
            guard !Task.isCancelled, let self, self.notice == current else { return }
            self.notice = nil
        }
    }

    /// チャット送信（入力欄）。送れたら入力欄を空にする。
    func sendChat() {
        if sendChatText(chatDraft) {
            chatDraft = ""
        }
    }

    /// リアクション送信（入力欄の文は消さない）。
    func sendReaction(_ emoji: String) {
        _ = sendChatText(emoji)
    }

    private func sendChatText(_ raw: String) -> Bool {
        // 制御文字除去。200文字超は無言で切り捨てず、理由を出して入力を残す。
        let cleaned = raw.components(separatedBy: .controlCharacters).joined()
            .trimmingCharacters(in: .whitespacesAndNewlines)
        guard !cleaned.isEmpty else { return false }
        guard cleaned.count <= 200 else {
            message = "チャットは200文字までだよ。短くして送ってね"
            return false
        }
        guard isInRoom else {
            message = "チャットを送れなかったよ。接続を確認してもう一度試してね"
            return false
        }
        // 相手がまだいない間のチャット／リアクションは後入り者にも
        // 届かないので、送らずに入力を残して知らせる。再接続中は
        // 参加者一覧が保持され、保留分が再入室後に届くので塞がない。
        let currentStatus = NativeBridge.statusText
        if parsePeers(currentStatus).isEmpty && !currentStatus.contains("再接続") {
            message = "相手がまだいないので届かないよ"
            return false
        }
        guard NativeBridge.sendChat(cleaned) else {
            message = "チャットを送れなかったよ。接続を確認してもう一度試してね"
            return false
        }
        // 自分の文の表示は Rust ログ経由（poll）で届く。
        drainChatMessages()
        return true
    }

    /// Rust 側に溜まったチャットを取り出してログへ足す（最新50件）。
    private func drainChatMessages() {
        while let received = NativeBridge.pollChatMessage() {
            chatMessages.append(
                ChatMessage(name: received.name, text: received.text, own: received.own))
            if chatMessages.count > 50 {
                chatMessages.removeFirst(chatMessages.count - 50)
            }
        }
    }

    init() {
        // 過去に保存された表示名が残っていても初期表示されないよう消す。
        UserDefaults.standard.removeObject(forKey: "displayName")
        // 既定はログイン不要モード（公開ブローカー）。保存済みが ws:// の
        // 旧設定でも、部屋を作る時は公開ブローカーへ切り替える。
        serverURL = UserDefaults.standard.string(forKey: "serverURL")
            ?? Self.publicSignalingURL
        // 全体音量を復元する（init 中は didSet が呼ばれないので明示反映）。
        if let saved = UserDefaults.standard.object(forKey: "playbackVolume") as? Double {
            volume = min(max(saved, 0), 1)
        }
        audio.setVolume(Float(volume))
    }

    /// ログイン不要モードの公開ブローカー（kotori-protocol と同じ値）。
    static let publicSignalingURL = "mqtts://broker.emqx.io:8084/mqtt"

    /// 部屋を作る: 秘密コードを生成し、ログイン不要モードでそのまま入る。
    /// 友達は招待文を貼るだけ（アカウントもポート開放も不要）。
    func createRoom() {
        guard !isInRoom, !isConnecting, !isLeaving else { return }
        // 失敗したら前の招待情報へ戻せるよう控えておく。
        pendingRestoreServer = serverURL
        pendingRestoreCode = roomCode
        serverURL = Self.publicSignalingURL
        roomCode = NativeBridge.generateRoomCode()
        join(createdRoom: true)
    }

    /// 部屋作成に失敗した時、前の招待情報へ戻す。
    private func restorePendingInvite() {
        if let pendingRestoreServer { serverURL = pendingRestoreServer }
        if let pendingRestoreCode { roomCode = pendingRestoreCode }
        pendingRestoreServer = nil
        pendingRestoreCode = nil
    }

    /// 接続中のキャンセル。入室処理の完了時に退出へ回す。
    func cancelConnecting() {
        guard isConnecting, !joinCancelRequested else { return }
        joinCancelRequested = true
        message = "接続をキャンセルしています…"
    }

    /// 全角ASCII（英数字と ：／．等の記号）と全角スペースを半角へ寄せる。
    /// 招待文が全角で書かれているとサーバーURL（mqtts：／／…）を
    /// 読み取れず、コードだけ拾って既定サーバーの別部屋に入ってしまう。
    /// applyingTransform(.fullwidthToHalfwidth) は「ルームコード」の
    /// かなまで半角化してラベル照合を壊すので、ASCII 範囲だけ変換する。
    static func halfWidthASCII(_ raw: String) -> String {
        var result = ""
        result.reserveCapacity(raw.count)
        for scalar in raw.unicodeScalars {
            if scalar.value >= 0xFF01 && scalar.value <= 0xFF5E,
                let half = Unicode.Scalar(scalar.value - 0xFEE0)
            {
                result.unicodeScalars.append(half)
            } else if scalar.value == 0x3000 {
                result.append(" ")
            } else {
                result.unicodeScalars.append(scalar)
            }
        }
        return result
    }

    /// 表示名から制御文字・ゼロ幅／書式文字（Cf系）を除く（Rust 側
    /// validate_display_name と同じ除去範囲。自分の画面の参加者表示は
    /// 入力そのまま出るため、ここでも除去して揃える。ゼロ幅文字だけの
    /// 名前は除去後に空になり「テスト」になる）。
    static func cleanedDisplayName(_ raw: String) -> String {
        let cleaned = raw.unicodeScalars.filter { scalar in
            switch scalar.value {
            case 0x00AD, 0x0600...0x0605, 0x061C, 0x06DD, 0x070F,
                0x0890...0x0891, 0x08E2, 0x180E,
                0x200B...0x200F, 0x202A...0x202E,
                0x2060...0x2064, 0x2066...0x206F,
                0xFEFF, 0xFFF9...0xFFFB,
                0x110BD, 0x110CD, 0x13430...0x1343F,
                0x1BCA0...0x1BCA3, 0x1D173...0x1D17A,
                0xE0001, 0xE0020...0xE007F:
                return false
            default:
                return !(scalar.value < 0x20
                    || (scalar.value >= 0x7F && scalar.value <= 0x9F))
            }
        }
        return String(String.UnicodeScalarView(cleaned))
            .trimmingCharacters(in: .whitespacesAndNewlines)
    }

    /// 接続先が LAN / Tailscale 等のローカル宛てか。
    /// 以前は "10." 等の部分一致で判定していたため、公開サーバーの
    /// ホスト名やポートにその文字列が含まれるだけでローカル
    /// ネットワーク権限の案内を誤って出していた。ホストを取り出して
    /// プライベートIP範囲で判定する。
    static func isLocalServerURL(_ server: String) -> Bool {
        guard let host = URLComponents(string: server)?.host?.lowercased(),
            !host.isEmpty
        else { return false }
        if host == "localhost" || host.hasSuffix(".local") {
            return true
        }
        // IPv6（URLComponents の host は角括弧なし）
        if host.contains(":") {
            return host == "::1" || host.hasPrefix("fe80:")
                || host.hasPrefix("fc") || host.hasPrefix("fd")
        }
        let parts = host.split(separator: ".")
        guard parts.count == 4,
            let a = Int(String(parts[0])), let b = Int(String(parts[1])),
            Int(String(parts[2])) != nil, Int(String(parts[3])) != nil
        else { return false }
        return a == 10 || a == 127
            || (a == 172 && b >= 16 && b <= 31)
            || (a == 192 && b == 168)
            || (a == 100 && b >= 64 && b <= 127)  // Tailscale 100.64.0.0/10
            || (a == 169 && b == 254)
    }

    /// ルームコードを Rust側 RoomCode::parse と同じ形へ正規化する。
    static func normalizeRoomCode(_ raw: String) -> String {
        let halfWidth = raw.applyingTransform(.fullwidthToHalfwidth, reverse: false) ?? raw
        return halfWidth
            .filter { !$0.isWhitespace && $0 != "-" }
            .uppercased()
    }

    func join(createdRoom: Bool = false) {
        // 接続中・退出中・入室中の二重入室を止める（join/leave 直列化）。
        guard !isInRoom, !isConnecting, !isLeaving else { return }
        // ゼロ幅文字だけの名前は除去後に空となり「テスト」になる
        // （入室が無言で失敗するのを防ぐ）。
        let trimmedName = Self.cleanedDisplayName(displayName)
        let name = trimmedName.isEmpty ? "テスト" : trimmedName
        guard name.unicodeScalars.count <= 32 else {
            message = "⚠ 表示名は1〜32文字で入れてね（空欄なら「テスト」になるよ）"
            if createdRoom { restorePendingInvite() }
            return
        }
        // 全角で入力されたURL（ｍｑｔｔｓ：／／…）も受け付ける。
        let server = Self.halfWidthASCII(
            serverURL.trimmingCharacters(in: .whitespacesAndNewlines))
        // Rust側 RoomCode::parse と同じ正規化（全角→半角、空白・
        // ハイフン除去、大文字化）。手入力の空白区切りコードのまま
        // 招待をコピーすると、友達が別部屋に入ってしまうため。
        let code = Self.normalizeRoomCode(roomCode)
        guard server.hasPrefix("ws://") || server.hasPrefix("wss://")
            || server.hasPrefix("mqtt://") || server.hasPrefix("mqtts://")
        else {
            message = "サーバーURLは招待文にある接続先をそのまま入れてね"
            if createdRoom { restorePendingInvite() }
            return
        }
        guard !code.isEmpty else {
            message = "ルームコードを入れるか、「部屋を作る」を押してね"
            if createdRoom { restorePendingInvite() }
            return
        }
        guard (4...32).contains(code.count),
              code.allSatisfy({ $0.isASCII && ($0.isLetter || $0.isNumber) })
        else {
            message = "⚠ ルームコードは4〜32文字の英数字で入れてね"
            if createdRoom { restorePendingInvite() }
            return
        }
        roomCode = code
        // 正規化した接続先を入力欄へも戻す（前後空白や全角URLのまま
        // 招待をコピーすると友達側で読み取れないため）。
        serverURL = server
        message = nil
        joinCancelRequested = false
        isConnecting = true
        statusText = "接続中…"

        AudioEngine.requestMicrophonePermission { [weak self] granted in
            guard let self else { return }
            self.micPermissionDenied = !granted
            if self.joinCancelRequested {
                self.joinCancelRequested = false
                self.isConnecting = false
                self.statusText = "未接続"
                self.message = "接続をキャンセルしました"
                if createdRoom { self.restorePendingInvite() }
                return
            }
            guard granted else {
                // マイク拒否時は入室しない（声が届かないまま入っても
                // 気づけないため）。設定アプリへの案内を出す。
                self.isConnecting = false
                self.statusText = "未接続"
                self.message =
                    "⚠ マイクの許可がないので入室しませんでした。下のボタンから設定を開いて許可してね"
                if createdRoom { self.restorePendingInvite() }
                return
            }
            Task {
                // join は最大20秒超ブロックするのでバックグラウンドで呼ぶ。
                let ok = await Task.detached(priority: .userInitiated) {
                    NativeBridge.joinRoom(serverURL: server, roomCode: code, displayName: name)
                }.value
                self.isConnecting = false
                if self.joinCancelRequested {
                    // 接続中のキャンセル: 入室できていても即退出する。
                    self.joinCancelRequested = false
                    self.isInRoom = false
                    self.statusText = "未接続"
                    self.message = "接続をキャンセルしました"
                    if createdRoom { self.restorePendingInvite() }
                    if ok {
                        await Task.detached(priority: .userInitiated) {
                            NativeBridge.leaveRoom()
                        }.value
                    }
                    return
                }
                if ok {
                    self.isInRoom = true
                    self.message = nil
                    if createdRoom {
                        // Android版と同じく、作成成功で招待を自動コピーする。
                        self.copyInvite()
                    }
                    self.pendingRestoreServer = nil
                    self.pendingRestoreCode = nil
                    // ミュート状態は再入室でも保持する。
                    NativeBridge.setMuted(self.isMuted)
                    self.statusText = NativeBridge.statusText
                    // 入室時点の参加者を基準にし、以降の増減だけ通知する。
                    self.knownPeers = nil
                    self.notice = nil
                    self.chatMessages = []
                    self.chatDraft = ""
                    self.connectionSummary = self.summarizeConnection(
                        self.parsePeers(self.statusText))
                    self.startAudioAndTimers()
                } else {
                    self.statusText = NativeBridge.statusText
                    // 入力ミスか回線か分かるよう具体的に案内する。
                    // LAN/Tailscale 接続先ならローカルネットワーク権限も疑う。
                    if Self.isLocalServerURL(server) {
                        self.message =
                            "⚠ 接続できませんでした。招待文と回線を確認してね。iPhone/iPadの設定 > Kotori Call > ローカルネットワークが許可されているかも見てね"
                    } else {
                        self.message = "⚠ 接続できませんでした。招待文と回線を確認してね"
                    }
                    if createdRoom { self.restorePendingInvite() }
                }
            }
        }
    }

    /// 設定アプリから戻ったとき用。許可されていたら案内を消す。
    func refreshMicPermission() {
        let denied = AVAudioSession.sharedInstance().recordPermission == .denied
        if micPermissionDenied && !denied {
            // 許可が戻ったらエラー表示は消す。
            message = nil
        }
        micPermissionDenied = denied
    }

    func leave() {
        guard isInRoom, !isLeaving else { return }
        stopAudioAndTimers()
        isInRoom = false
        // ミュート状態は次回入室でも保持する。
        remoteImage = nil
        showNoInput = false
        lastVideoEpoch = nil
        knownPeers = nil
        notice = nil
        message = nil
        chatMessages = []
        chatDraft = ""
        connectionSummary = ""
        // 退出完了までは「退出中…」を表示し、入室ボタンを止める。
        // 先に再入室できると、遅れて終わる退出処理（Rust 側の
        // teardown）が新しい通話を切ってしまうため。
        isLeaving = true
        statusText = "退出中…"
        Task {
            await Task.detached(priority: .userInitiated) {
                NativeBridge.leaveRoom()
            }.value
            isLeaving = false
            statusText = "退出しました"
        }
    }

    func toggleMute() {
        isMuted.toggle()
        NativeBridge.setMuted(isMuted)
        statusText = NativeBridge.statusText
    }

    /// クリップボードの招待文からサーバーURLとルームコードを読み取る。
    func pasteInvite() {
        let rawText = UIPasteboard.general.string ?? ""
        if rawText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            // iOS の「貼り付けを許可」ダイアログで拒否した場合も空になる。
            message =
                "招待文を読み取れませんでした。招待文をコピーして、貼り付けの確認が出たら「許可」してもう一度押してね"
            return
        }
        // 全角で書かれた招待文でもサーバーURLとコードを読めるよう
        // 先に半角化する（かなのラベルはそのまま残る）。
        let text = Self.halfWidthASCII(rawText)
        // サーバーURLは任意。コードだけの貼り付けは現在の接続先
        // （既定は公開ブローカー）で補完する。
        let serverRange = text.range(
            of: "(?:wss?|mqtts?)://[^\\s、。]+", options: .regularExpression)
        let server = serverRange.map {
            String(text[$0]).trimmingCharacters(
                in: CharacterSet(charactersIn: "。、,.）)】」\"'" ))
        }
        let rest = server.map { text.replacingOccurrences(of: $0, with: " ") } ?? text
        let words = rest.components(separatedBy: CharacterSet.alphanumerics.inverted)
        // コードの探し方（優先順）:
        // 1. 「ルームコード: XXXX」のラベル付き（招待文の正式形式。
        //    数字なしコードでも確実に読める）
        // 2. 20文字の英数字トークン（ログイン不要モードのコード。
        //    数字を含まない場合があるので数字必須にしない。小文字も可）
        // 3. 旧形式: 数字＋英字を含む4〜32文字（最長を採用。小文字も可で、
        //    大文字化は後段の uppercased() に任せる）
        var code: String?
        if let regex = try? NSRegularExpression(
            pattern: "ルームコード\\s*[:：]?\\s*([A-Za-z0-9]+(?:-[A-Za-z0-9]+)*)"),
            let match = regex.firstMatch(
                in: rest, range: NSRange(rest.startIndex..., in: rest)),
            let codeRange = Range(match.range(at: 1), in: rest)
        {
            // ハイフン区切りコードは先頭断片だけ拾わず全体を採用する。
            let cleaned = String(rest[codeRange]).replacingOccurrences(of: "-", with: "")
            if (4...32).contains(cleaned.count) { code = cleaned }
        }
        if code == nil,
            let regex = try? NSRegularExpression(
                pattern: "\\b([A-Za-z0-9]{4}(?:-[A-Za-z0-9]{4})+)\\b"),
            let match = regex.firstMatch(
                in: rest, range: NSRange(rest.startIndex..., in: rest)),
            let codeRange = Range(match.range(at: 1), in: rest)
        {
            let cleaned = String(rest[codeRange]).replacingOccurrences(of: "-", with: "")
            if (4...32).contains(cleaned.count) { code = cleaned }
        }
        if code == nil {
            code = words.first(where: { word in
                word.count == 20
                    && word.allSatisfy({ $0.isASCII && ($0.isLetter || $0.isNumber) })
            })
        }
        if code == nil {
            code = words.filter({ word in
                (4...32).contains(word.count)
                    && word.contains(where: { $0.isASCII && $0.isNumber })
                    && word.contains(where: { $0.isASCII && $0.isLetter })
            }).max(by: { $0.count < $1.count })
        }
        guard let code else {
            message = "招待文からサーバーとコードを読み取れませんでした"
            return
        }
        if let server { serverURL = server }
        roomCode = code.uppercased()
        message = "招待を読み取りました。「部屋に入る」を押してね"
    }

    /// 招待文（サーバーURL＋コード）をコピーする。

    func copyInvite() {
        UIPasteboard.general.string = """
            Kotori Call 招待
            サーバー: \(serverURL)
            ルームコード: \(roomCode)
            """
        message = "招待をコピーしました。友達に送ってね"
    }

    // MARK: - 音声と定期更新

    private func startAudioAndTimers() {
        audio.onMicrophonePCM = { pcm in
            NativeBridge.sendAudioPCM(pcm)
        }
        audio.onRecoveryFailed = { [weak self] error in
            Task { @MainActor in
                self?.message =
                    "音声を再開できませんでした: \(error.localizedDescription)。一度退出して入り直してね"
            }
        }
        remoteImage = nil
        showNoInput = false
        lastVideoEpoch = NativeBridge.videoEpoch
        do {
            try audio.start()
            // 音声が始まったら前回の音声エラー表示は消す。
            if message?.contains("音声") == true {
                message = nil
            }
        } catch {
            message = "音声を開始できませんでした: \(error.localizedDescription)。一度退出して入り直してね"
        }
        // 参加者・発話表示と切断検知（0.5秒間隔）。
        // スクロール中も止まらないよう .common モードで登録する。
        let status = Timer(timeInterval: 0.5, repeats: true) { [weak self] _ in
            Task { @MainActor in self?.refreshStatus() }
        }
        RunLoop.main.add(status, forMode: .common)
        statusTimer = status
        // 相手の画面（共有されていれば）を取り出す（約30fps）。
        let video = Timer(timeInterval: 1.0 / 30.0, repeats: true) { [weak self] _ in
            Task { @MainActor in self?.refreshVideo() }
        }
        RunLoop.main.add(video, forMode: .common)
        videoTimer = video
    }

    private func stopAudioAndTimers() {
        statusTimer?.invalidate()
        statusTimer = nil
        videoTimer?.invalidate()
        videoTimer = nil
        audio.stop()
    }

    /// 入室・退出の通知を閉じる。
    func dismissNotice() {
        notice = nil
    }

    /// Rust の statusText から相手一覧を取り出す。
    /// 相手の行は必ず「名前・接続済」か「名前・接続中…」を含む
    /// （発話中は先頭に 🟢 と名前の後に ・🎙話してます が付く）。
    /// 自分の行・入室待ち・エラー行には付かないので、それで見分ける。
    private func parsePeers(_ text: String) -> [(name: String, connected: Bool)] {
        var peers: [(name: String, connected: Bool)] = []
        for line in text.split(separator: "\n") {
            let connectedRange = line.range(of: "・接続済", options: .backwards)
            let connectingRange = line.range(of: "・接続中…", options: .backwards)
            // 名前自体に「・接続済」が入っても消えないよう最後の出現を使う
            let range: Range<String.Index>?
            if let c = connectedRange, let g = connectingRange {
                range = c.lowerBound > g.lowerBound ? c : g
            } else { range = connectedRange ?? connectingRange }
            guard let range else { continue }
            var name = String(line[..<range.lowerBound])
            // 発話マーカーは接頭辞と接尾辞の両方がある時だけ剥がす
            // （「🟢 」で始まる表示名を非発話時に削らないため）
            if name.hasPrefix("🟢 ") && name.hasSuffix("・🎙話してます") {
                name = String(name.dropFirst(2).dropLast("・🎙話してます".count))
            }
            if !name.isEmpty {
                peers.append((name: name, connected: connectedRange != nil && (connectingRange == nil || connectedRange!.lowerBound > connectingRange!.lowerBound)))
            }
        }
        return peers
    }

    /// 前回との参加者の差分を入室・退出として通知する。
    /// 同名の人が複数いても人数の増減で判定できるよう多重集合で比べる。
    private func checkPeerChanges(_ peers: [(name: String, connected: Bool)]) {
        let names = peers.map { $0.name }
        let known = knownPeers
        knownPeers = names
        guard let known else { return }  // 初回は基準取得だけ
        var remaining = known
        var joinedNames: [String] = []
        for name in names {
            if let index = remaining.firstIndex(of: name) {
                remaining.remove(at: index)
            } else {
                joinedNames.append(name)
            }
        }
        let leftNames = remaining
        guard !joinedNames.isEmpty || !leftNames.isEmpty else { return }
        var messages: [String] = []
        messages += joinedNames.map { "\($0)さんが入室しました" }
        messages += leftNames.map { "\($0)さんが退出しました" }
        notice = "🔔 " + messages.joined(separator: "、")
    }

    /// 接続状態の要約。Rust 側に遅延（RTT）等の計測値は無いので、
    /// 既存の「接続済／接続中…」から出せる範囲だけを正直に出す。
    private func summarizeConnection(_ peers: [(name: String, connected: Bool)]) -> String {
        if peers.isEmpty { return "接続: 相手の入室待ち" }
        let connected = peers.filter { $0.connected }.count
        if connected == peers.count {
            return "接続: 🟢 全員接続済（\(peers.count)人）"
        }
        return "接続: 🟡 接続中…（\(connected)/\(peers.count)人が接続済）"
    }

    private func refreshStatus() {
        statusText = NativeBridge.statusText
        if isInRoom {
            let peers = parsePeers(statusText)
            checkPeerChanges(peers)
            connectionSummary = summarizeConnection(peers)
        }
        // サーバー側で切断されていたら未接続表示へ戻す。
        if isInRoom && !NativeBridge.isJoined {
            stopAudioAndTimers()
            isInRoom = false
            // ミュート状態は再入室でも保持する。
            remoteImage = nil
            showNoInput = false
            lastVideoEpoch = nil
            knownPeers = nil
            notice = nil
            // 無言でロビーへ戻さない（Android版の「切断されました」
            // トーストに相当）。理由の詳細は statusText 側にも残る。
            message = "⚠ 切断されました。回線を確認してもう一度入室してね"
            chatMessages = []
            chatDraft = ""
            connectionSummary = ""
        }
    }

    private func refreshVideo() {
        // チャットは映像タイマー（約30fps）で拾って表示遅延を小さくする。
        drainChatMessages()
        // 画面スロットの持ち主が変わったら古い画面（残像）を消す。
        let epoch = NativeBridge.videoEpoch
        if epoch != lastVideoEpoch {
            lastVideoEpoch = epoch
            videoEpoch = epoch
            remoteImage = nil
        }
        // NO INPUT SIGNAL の要否は Rust 側判定（共有中・静止画面では
        // 出さず、未共有時も出さない。共有停止後だけ出す）。
        showNoInput = NativeBridge.noInputSignal
        if showNoInput {
            remoteImage = nil
        }
        guard let frame = NativeBridge.pollVideoFrame() else {
            return
        }
        let data = Data(frame.rgba)
        guard let provider = CGDataProvider(data: data as CFData),
            let image = CGImage(
                width: frame.width,
                height: frame.height,
                bitsPerComponent: 8,
                bitsPerPixel: 32,
                bytesPerRow: frame.width * 4,
                space: CGColorSpaceCreateDeviceRGB(),
                bitmapInfo: CGBitmapInfo(
                    rawValue: CGImageAlphaInfo.premultipliedLast.rawValue),
                provider: provider,
                decode: nil,
                shouldInterpolate: true,
                intent: .defaultIntent)
        else { return }
        remoteImage = UIImage(cgImage: image)
    }
}
