import AVFoundation
import Foundation
import UIKit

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
    @Published var message: String?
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

    init() {
        // 過去に保存された表示名が残っていても初期表示されないよう消す。
        UserDefaults.standard.removeObject(forKey: "displayName")
        // 既定はログイン不要モード（公開ブローカー）。保存済みが ws:// の
        // 旧設定でも、部屋を作る時は公開ブローカーへ切り替える。
        serverURL = UserDefaults.standard.string(forKey: "serverURL")
            ?? Self.publicSignalingURL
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

    func join(createdRoom: Bool = false) {
        // 接続中・退出中・入室中の二重入室を止める（join/leave 直列化）。
        guard !isInRoom, !isConnecting, !isLeaving else { return }
        let trimmedName = displayName.trimmingCharacters(in: .whitespacesAndNewlines)
        let name = trimmedName.isEmpty ? "テスト" : trimmedName
        guard name.count <= 32 else {
            message = "⚠ 表示名は1〜32文字で入れてね（空欄なら「テスト」になるよ）"
            if createdRoom { restorePendingInvite() }
            return
        }
        let server = serverURL.trimmingCharacters(in: .whitespacesAndNewlines)
        let code = roomCode.trimmingCharacters(in: .whitespacesAndNewlines).uppercased()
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
        roomCode = code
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
                // join は最大15秒ブロックするのでバックグラウンドで呼ぶ。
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
                    self.startAudioAndTimers()
                } else {
                    self.statusText = NativeBridge.statusText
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
        let text = UIPasteboard.general.string ?? ""
        // サーバーURLは任意。コードだけの貼り付けは現在の接続先
        // （既定は公開ブローカー）で補完する。
        let serverRange = text.range(
            of: "(?:wss?|mqtts?)://[^\\s、。]+", options: .regularExpression)
        let server = serverRange.map { String(text[$0]) }
        let rest = server.map { text.replacingOccurrences(of: $0, with: " ") } ?? text
        let words = rest.components(separatedBy: CharacterSet.alphanumerics.inverted)
        // コードの探し方（優先順）:
        // 1. 「ルームコード: XXXX」のラベル付き（招待文の正式形式。
        //    数字なしコードでも確実に読める）
        // 2. 20文字の英数字トークン（ログイン不要モードのコード。
        //    数字を含まない場合があるので数字必須にしない）
        // 3. 旧形式: 数字＋大文字を含む4〜32文字（最長を採用）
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
                    && word.allSatisfy({ $0.isUppercase || $0.isNumber })
            })
        }
        if code == nil {
            code = words.filter({ word in
                (4...32).contains(word.count)
                    && word.contains(where: { $0.isNumber })
                    && word.contains(where: { $0.isUppercase })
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
                    "音声を再開できませんでした: \(error.localizedDescription)"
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
            message = "音声を開始できませんでした: \(error.localizedDescription)"
        }
        // 参加者・発話表示と切断検知（0.5秒間隔）。
        statusTimer = Timer.scheduledTimer(withTimeInterval: 0.5, repeats: true) {
            [weak self] _ in
            Task { @MainActor in self?.refreshStatus() }
        }
        // 相手の画面（共有されていれば）を取り出す（0.1秒間隔）。
        videoTimer = Timer.scheduledTimer(withTimeInterval: 0.1, repeats: true) {
            [weak self] _ in
            Task { @MainActor in self?.refreshVideo() }
        }
    }

    private func stopAudioAndTimers() {
        statusTimer?.invalidate()
        statusTimer = nil
        videoTimer?.invalidate()
        videoTimer = nil
        audio.stop()
    }

    private func refreshStatus() {
        statusText = NativeBridge.statusText
        // サーバー側で切断されていたら未接続表示へ戻す。
        if isInRoom && !NativeBridge.isJoined {
            stopAudioAndTimers()
            isInRoom = false
            // ミュート状態は再入室でも保持する。
            remoteImage = nil
            showNoInput = false
            lastVideoEpoch = nil
        }
    }

    private func refreshVideo() {
        // 画面スロットの持ち主が変わったら古い画面（残像）を消す。
        let epoch = NativeBridge.videoEpoch
        if epoch != lastVideoEpoch {
            lastVideoEpoch = epoch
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
