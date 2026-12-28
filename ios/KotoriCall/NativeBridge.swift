import Foundation

/// Rust コア（crates/kotori-ios、libkotori_ios.a）への Swift ラッパー。
/// 通話ロジックは Rust 側（kotori-client）に置き、Swift は
/// 権限・マイク/スピーカー・画面表示など Apple 固有処理だけを担当する。
enum NativeBridge {
    /// 疎通確認用。例: "kotori-core 1.0.0-beta.16"
    static var version: String {
        takeString(kotori_version())
    }

    /// 「部屋を作る」用の秘密ルームコード（20文字）。
    static func generateRoomCode() -> String {
        takeString(kotori_generate_room_code())
    }

    /// 部屋へ入る。接続完了までブロックする（最大20秒超）ので、
    /// 必ずバックグラウンドキューから呼ぶこと。
    /// serverURL は "mqtts://…"（既定）や "ws://host:8080/ws" 形式。
    static func joinRoom(serverURL: String, roomCode: String, displayName: String) -> Bool {
        serverURL.withCString { server in
            roomCode.withCString { room in
                displayName.withCString { name in
                    kotori_join_room(server, room, name)
                }
            }
        }
    }

    /// 部屋から出る。少しブロックするのでバックグラウンド推奨。
    static func leaveRoom() {
        kotori_leave_room()
    }

    static func setMuted(_ muted: Bool) {
        kotori_set_muted(muted)
    }

    /// チャット（リアクション絵文字含む）を送る。送れたら true。
    /// 自分の文も pollChatMessage で返ってくるので、表示はそちらに任せる。
    static func sendChat(_ text: String) -> Bool {
        text.withCString { kotori_send_chat($0) }
    }

    /// 未表示のチャットを1件取り出す。無ければ nil。
    static func pollChatMessage() -> (name: String, text: String, own: Bool)? {
        guard let pointer = kotori_poll_chat_message() else { return nil }
        let json = takeString(pointer)
        guard let data = json.data(using: .utf8),
            let object = try? JSONSerialization.jsonObject(with: data),
            let dict = object as? [String: Any],
            let name = dict["name"] as? String,
            let text = dict["text"] as? String
        else { return nil }
        return (name, text, dict["own"] as? Bool ?? false)
    }

    /// 画面共有の開始/停止を Rust 側へ伝える（フレーム送信とは別）。
    /// 実際に画面を送るには ReplayKit Broadcast Upload Extension が
    /// 別途必要で、現状は未配線（ios/README.md 参照）。
    static func setSharing(_ sharing: Bool) {
        kotori_set_sharing(sharing)
    }

    /// マイクPCM（48kHz モノラル PCM16）を送る。
    static func sendAudioPCM(_ pcm: [Int16]) {
        pcm.withUnsafeBufferPointer { buffer in
            kotori_send_audio_pcm(buffer.baseAddress, buffer.count)
        }
    }

    /// 再生用PCM（48kHz モノラル）を取り出す。無ければ空配列。
    static func pollAudioPCM(maxSamples: Int = 4_800) -> [Int16] {
        var buffer = [Int16](repeating: 0, count: maxSamples)
        let count = buffer.withUnsafeMutableBufferPointer { pointer in
            kotori_poll_audio_pcm(pointer.baseAddress, pointer.count)
        }
        return Array(buffer.prefix(count))
    }

    /// 参加者・発話・接続状態の表示用文字列。
    static var statusText: String {
        takeString(kotori_status_text())
    }

    /// NO INPUT SIGNAL を出すべきか（判定は Rust 側。静止画面では false）。
    static var noInputSignal: Bool {
        kotori_no_input_signal()
    }

    /// 画面スロット持ち主の世代。変わったら古い画面（残像）を消す。
    static var videoEpoch: UInt64 {
        kotori_video_epoch()
    }

    /// Rust側で入室中か。サーバー切断時にUIを未接続へ戻す同期用。
    static var isJoined: Bool {
        kotori_is_joined()
    }

    /// 最新の相手画面RGBA。新しいフレームが無ければ nil。
    static func pollVideoFrame() -> (width: Int, height: Int, rgba: [UInt8])? {
        var width: UInt32 = 0
        var height: UInt32 = 0
        var length = 0
        guard let pointer = kotori_poll_video_frame(&width, &height, &length) else {
            return nil
        }
        defer { kotori_free_buffer(pointer, length) }
        // 寸法と長さが食い違うフレームは捨てる（古い画面を残さない）。
        // length==0 でも defer で解放する。
        guard width > 0, height > 0,
              length == Int(width) * Int(height) * 4 else {
            return nil
        }
        let rgba = Array(UnsafeBufferPointer(start: pointer, count: length))
        return (Int(width), Int(height), rgba)
    }

    /// Rust が返した C 文字列を Swift String へ移して解放する。
    private static func takeString(_ pointer: UnsafeMutablePointer<CChar>?) -> String {
        guard let pointer else { return "" }
        defer { kotori_free_string(pointer) }
        return String(cString: pointer)
    }
}
