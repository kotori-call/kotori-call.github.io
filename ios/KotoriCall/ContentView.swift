import SwiftUI
import UIKit

struct ContentView: View {
    @StateObject private var model = CallViewModel()
    /// 相手画面の全画面表示（fullScreenCover）中か。
    @State private var showFullscreen = false
    @State private var chatNearBottom = true
    /// 相手画面のズーム状態。NO INPUT SIGNAL で映像ビューが消えても
    /// 等倍に戻らないよう、ここ（親）で保持して Binding で渡す。
    /// 通常表示と全画面表示でも同じ状態を共有する。
    @State private var zoomScale: CGFloat = 1
    @State private var zoomOffset: CGSize = .zero
    @State private var zoomBaseScale: CGFloat = 1
    @State private var zoomBaseOffset: CGSize = .zero
    /// ズームリセット世代。ジェスチャ中にリセットされても、進行中の
    /// ジェスチャの累積値で拡大が復活しないよう世代で無効化する。
    @State private var zoomResetGeneration = 0
    @Environment(\.openURL) private var openURL
    @Environment(\.scenePhase) private var scenePhase

    var body: some View {
        ZStack {
            KotoriTheme.background.ignoresSafeArea()
            ScrollView {
                VStack(spacing: 16) {
                    header
                    // お知らせはスクロールしなくても見えるよう最上部に出す。
                    if model.message != nil || model.micPermissionDenied {
                        messageBanner
                    }
                    if let notice = model.notice {
                        noticeBanner(notice)
                    }
                    if model.isInRoom {
                        roomCard
                        participantsCard
                        chatCard
                        remoteScreenCard(image: model.remoteImage, showNoInput: model.showNoInput)
                        controlsCard
                        shareCard
                    } else {
                        joinCard
                    }
                    tailscaleCard
                    Text(model.coreVersion)
                        .font(.caption2)
                        .foregroundColor(KotoriTheme.muted)
                }
                .padding(20)
                .frame(maxWidth: 720)
                .frame(maxWidth: .infinity)
            }
        }
        .foregroundColor(KotoriTheme.ink)
        .fullScreenCover(isPresented: $showFullscreen) {
            fullscreenRemote
        }
        .onChange(of: model.isInRoom) { inRoom in
            // 退出したらズームは等倍へ戻す（次の部屋へ持ち越さない）。
            // NO INPUT SIGNAL の出入りでは戻さない。
            if !inRoom {
                zoomScale = 1
                zoomBaseScale = 1
                zoomOffset = .zero
                zoomBaseOffset = .zero
                zoomResetGeneration += 1
            }
        }
        .onChange(of: model.videoEpoch) { _ in
            // 共有者が変わったらズームは等倍へ戻す（次の共有へ持ち越さない）。
            zoomScale = 1
            zoomBaseScale = 1
            zoomOffset = .zero
            zoomBaseOffset = .zero
            zoomResetGeneration += 1
        }
        .onChange(of: scenePhase) { newPhase in
            // 設定アプリでマイクを許可して戻ったら案内を消す。
            if newPhase == .active {
                model.refreshMicPermission()
            }
        }
    }

    // MARK: - 部品

    private var header: some View {
        VStack(spacing: 4) {
            Text("🐦 Kotori Call v1.0.0-beta.21")
                .font(.largeTitle.bold())
            Text("友達と話すための、小さな通話アプリ")
                .font(.subheadline)
                .foregroundColor(KotoriTheme.muted)
        }
        .padding(.top, 12)
    }

    private var messageBanner: some View {
        card {
            VStack(spacing: 10) {
                if let message = model.message {
                    Text(message)
                        .font(.footnote.bold())
                        .foregroundColor(KotoriTheme.nest)
                        .multilineTextAlignment(.center)
                        .frame(maxWidth: .infinity)
                }
                if model.micPermissionDenied {
                    Button {
                        if let url = URL(string: UIApplication.openSettingsURLString) {
                            openURL(url)
                        }
                    } label: {
                        Text("設定アプリを開いてマイクを許可する")
                            .frame(maxWidth: .infinity)
                    }
                    .buttonStyle(KotoriButtonStyle(background: KotoriTheme.nest))
                }
            }
            .frame(maxWidth: .infinity)
        }
    }

    /// 入室・退出の通知。6秒で自動で消え、✕でも閉じられる。
    private func noticeBanner(_ notice: String) -> some View {
        card {
            HStack(spacing: 8) {
                Text(notice)
                    .font(.footnote.bold())
                    .foregroundColor(KotoriTheme.leaf)
                    .frame(maxWidth: .infinity, alignment: .leading)
                Button {
                    model.dismissNotice()
                } label: {
                    Text("✕")
                        .font(.footnote.bold())
                }
                .accessibilityLabel("通知を閉じる")
            }
            .frame(maxWidth: .infinity)
        }
    }

    /// 相手画面の全画面表示。映像はライブ更新され、ズーム
    /// （ピンチ/ドラッグ/ダブルタップ）もそのまま使える。
    /// ズーム状態は通常表示と共有する（親の @State）。
    private var fullscreenRemote: some View {
        ZStack {
            Color.black.ignoresSafeArea()
            if let image = model.remoteImage {
                ZoomableRemoteImage(
                    image: image,
                    scale: $zoomScale, offset: $zoomOffset,
                    baseScale: $zoomBaseScale, baseOffset: $zoomBaseOffset,
                        resetGeneration: $zoomResetGeneration)
                    .padding(.vertical, 8)
            } else {
                Text(model.showNoInput ? "NO INPUT SIGNAL" : "相手の画面はまだ来ていません")
                    .font(.title3.bold())
                    .foregroundColor(Color(red: 0.98, green: 0.96, blue: 0.93))
                    .multilineTextAlignment(.center)
                    .padding()
            }
            VStack {
                HStack {
                    Spacer()
                    Button {
                        showFullscreen = false
                    } label: {
                        Text("✕ 全画面を閉じる")
                            .font(.body.bold())
                            .foregroundColor(.white)
                            .padding(.horizontal, 16)
                            .padding(.vertical, 10)
                            .background(Color.black.opacity(0.65))
                            .cornerRadius(12)
                    }
                }
                Spacer()
            }
            .padding()
            .zIndex(10)
        }
        // 退出・切断したら全画面も閉じる（映す相手がいなくなるため）。
        .onChange(of: model.isInRoom) { inRoom in
            if !inRoom { showFullscreen = false }
        }
    }

    private var joinCard: some View {
        card {
            VStack(alignment: .leading, spacing: 12) {
                fieldLabel("表示名")
                TextField("テスト", text: $model.displayName)
                    .textFieldStyle(KotoriFieldStyle())
                    .disabled(model.isConnecting || model.isLeaving || model.isInRoom)
                Button("招待文を貼り付け（サーバーとコードを自動入力）") {
                    model.pasteInvite()
                }
                .disabled(model.isConnecting || model.isLeaving || model.isInRoom)
                fieldLabel("サーバーURL")
                TextField("mqtts://broker.emqx.io:8084/mqtt", text: $model.serverURL)
                    .textFieldStyle(KotoriFieldStyle())
                    .keyboardType(.URL)
                    .textInputAutocapitalization(.never)
                    .autocorrectionDisabled()
                    .disabled(model.isConnecting || model.isLeaving || model.isInRoom)
                Text("既定はログイン不要モードだよ。友達は招待文を貼って入るだけ（アカウントもポート開放も不要）。")
                    .font(.footnote)
                    .foregroundColor(KotoriTheme.muted)
                fieldLabel("ルームコード")
                TextField("ABC123", text: $model.roomCode)
                    .textFieldStyle(KotoriFieldStyle())
                    .textInputAutocapitalization(.characters)
                    .autocorrectionDisabled()
                    .disabled(model.isConnecting || model.isLeaving || model.isInRoom)

                if model.isConnecting || model.isLeaving {
                    HStack(spacing: 8) {
                        ProgressView()
                        Text(model.statusText)
                    }
                    .frame(maxWidth: .infinity)
                    if model.isConnecting {
                        Button {
                            model.cancelConnecting()
                        } label: {
                            Text("キャンセル")
                                .frame(maxWidth: .infinity)
                        }
                        .buttonStyle(KotoriButtonStyle(background: KotoriTheme.ink))
                    }
                } else {
                    Button {
                        model.createRoom()
                    } label: {
                        Text("🐦 部屋を作る（コード自動生成）")
                            .frame(maxWidth: .infinity)
                    }
                    .buttonStyle(KotoriButtonStyle(background: KotoriTheme.leaf))
                    Button {
                        model.join()
                    } label: {
                        Text("部屋に入る")
                            .frame(maxWidth: .infinity)
                    }
                    .buttonStyle(KotoriButtonStyle(background: KotoriTheme.nest))
                    if model.statusText != "未接続" {
                        Text(model.statusText)
                            .font(.footnote)
                            .foregroundColor(KotoriTheme.muted)
                    }
                }
            }
        }
    }

    private var roomCard: some View {
        card {
            VStack(spacing: 8) {
                Text("ルームコード")
                    .font(.footnote)
                    .foregroundColor(KotoriTheme.muted)
                Text(model.roomCode)
                    .font(.system(size: 40, weight: .bold, design: .monospaced))
                    // 20文字コードが画面幅（Split View 等）から溢れないよう
                    // 1行のまま縮小して収める。
                    .lineLimit(1)
                    .minimumScaleFactor(0.3)
                    .frame(maxWidth: .infinity)
                    .textSelection(.enabled)
                Button {
                    model.copyInvite()
                } label: {
                    Text("招待をコピー（サーバー＋コード）")
                }
                .buttonStyle(KotoriButtonStyle(background: KotoriTheme.leaf))
            }
            .frame(maxWidth: .infinity)
        }
    }

    private var participantsCard: some View {
        card {
            VStack(alignment: .leading, spacing: 6) {
                Text("参加者")
                    .font(.headline)
                // 参加者・発話中（🟢）・ミュート・接続状態は Rust 側の
                // statusText をそのまま表示する。
                ForEach(
                    Array(model.statusText.split(separator: "\n").enumerated()),
                    id: \.offset
                ) { _, line in
                    Text(String(line))
                        .font(.body)
                }
                if !model.connectionSummary.isEmpty {
                    Text(model.connectionSummary)
                        .font(.footnote)
                        .foregroundColor(KotoriTheme.muted)
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    private var chatCard: some View {
        card {
            VStack(alignment: .leading, spacing: 8) {
                Text("チャット")
                    .font(.headline)
                ScrollViewReader { proxy in
                    ScrollView {
                        VStack(alignment: .leading, spacing: 4) {
                            if model.chatMessages.isEmpty {
                                Text("まだメッセージはないよ。リアクションだけでも送れるよ🐦")
                                    .font(.footnote)
                                    .foregroundColor(KotoriTheme.muted)
                            }
                            ForEach(model.chatMessages) { message in
                                HStack(alignment: .top, spacing: 8) {
                                    Text(message.own ? "\(message.name)（自分）" : message.name)
                                        .font(.footnote.bold())
                                        .foregroundColor(
                                            message.own ? KotoriTheme.nest : KotoriTheme.leaf)
                                    Text(message.timeText)
                                        .font(.caption)
                                        .foregroundColor(KotoriTheme.muted)
                                    Text(message.text)
                                        .font(.body)
                                        .frame(maxWidth: .infinity, alignment: .leading)
                                }
                                .id(message.id)
                            }
                            Color.clear.frame(height: 1)
                                .onAppear { chatNearBottom = true }
                                .onDisappear { chatNearBottom = false }
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                    }
                    .frame(maxHeight: 220)
                    .onChange(of: model.chatMessages.last?.id) { _ in
                        // 自分の送信か最下部付近を見ている時だけ追従する
                        if let last = model.chatMessages.last, last.own || chatNearBottom {
                            withAnimation {
                                proxy.scrollTo(last.id, anchor: .bottom)
                            }
                        }
                    }
                }
                HStack(spacing: 8) {
                    ForEach(["👍", "❤️", "😂", "🐦"], id: \.self) { emoji in
                        Button {
                            model.sendReaction(emoji)
                        } label: {
                            Text(emoji)
                                .font(.title3)
                                .frame(maxWidth: .infinity)
                                .padding(.vertical, 6)
                        }
                        .accessibilityLabel("\(emoji)を送る")
                    }
                }
                HStack(spacing: 8) {
                    TextField("メッセージを入力（200文字まで）", text: $model.chatDraft)
                        .textFieldStyle(KotoriFieldStyle())
                        .submitLabel(.send)
                        .onSubmit {
                            model.sendChat()
                        }
                    Button {
                        model.sendChat()
                    } label: {
                        Text("送信")
                            .font(.body.bold())
                    }
                    .buttonStyle(KotoriButtonStyle(background: KotoriTheme.leaf))
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    private func remoteScreenCard(image: UIImage?, showNoInput: Bool) -> some View {
        card {
            VStack(alignment: .leading, spacing: 8) {
                HStack {
                    Text("相手の画面")
                        .font(.headline)
                    Spacer()
                    Button {
                        showFullscreen = true
                    } label: {
                        Text("⛶ 全画面")
                            .font(.footnote.bold())
                    }
                }
                if let image {
                    // ズーム状態は親の @State にあるので、画像が毎フレーム
                    // 差し替わっても、NO INPUT SIGNAL を跨いでも等倍に
                    // 戻らない。
                    ZoomableRemoteImage(
                        image: image,
                        scale: $zoomScale, offset: $zoomOffset,
                        baseScale: $zoomBaseScale, baseOffset: $zoomBaseOffset,
                        resetGeneration: $zoomResetGeneration)
                    Text("ピンチで拡大・ドラッグで移動・ダブルタップでリセット")
                        .font(.caption)
                        .foregroundColor(KotoriTheme.muted)
                } else if showNoInput {
                    // 共有停止後・映像待ちの時だけ表示する（未共有時は出さない）
                    Text("NO INPUT SIGNAL")
                        .font(.title3.bold())
                        .foregroundColor(Color(red: 0.98, green: 0.96, blue: 0.93))
                        .frame(maxWidth: .infinity)
                        .aspectRatio(16 / 9, contentMode: .fit)
                        .background(Color(red: 0.07, green: 0.07, blue: 0.07))
                        .cornerRadius(8)
                } else {
                    Text("相手が画面を共有するとここに出るよ")
                        .font(.footnote)
                        .foregroundColor(KotoriTheme.muted)
                        .frame(maxWidth: .infinity)
                        .aspectRatio(16 / 9, contentMode: .fit)
                }
            }
        }
    }

    private var controlsCard: some View {
        card {
            VStack(spacing: 12) {
            HStack(spacing: 12) {
                Button {
                    model.toggleMute()
                } label: {
                    Text(model.isMuted ? "🔇 ミュート中（解除）" : "🎙 ミュートする")
                        .frame(maxWidth: .infinity)
                }
                .buttonStyle(
                    KotoriButtonStyle(
                        background: model.isMuted ? KotoriTheme.nest : KotoriTheme.leaf))
                Button {
                    model.leave()
                } label: {
                    Text("退出する")
                        .frame(maxWidth: .infinity)
                }
                .buttonStyle(KotoriButtonStyle(background: KotoriTheme.ink))
            }
            // 全体音量（相手の声ぜんぶ）。端末の音量ボタンとは別に効く。
            HStack(spacing: 8) {
                Text("🔊 全体音量")
                    .font(.footnote.bold())
                Slider(value: $model.volume, in: 0...1)
                    .accessibilityLabel("全体音量")
                Text("\(Int(model.volume * 100))%")
                    .font(.footnote)
                    .foregroundColor(KotoriTheme.muted)
                    .frame(width: 44, alignment: .trailing)
            }
            }
        }
    }

    private var shareCard: some View {
        card {
            VStack(alignment: .leading, spacing: 8) {
                Text("画面共有")
                    .font(.headline)
                HStack(spacing: 12) {
                    BroadcastPickerView()
                        .frame(width: 52, height: 52)
                    Text("左のボタンがシステムの共有開始ボタンだよ。")
                        .font(.footnote)
                        .foregroundColor(KotoriTheme.muted)
                }
                // 正直メモ: 拡張が未同梱なので、まだ実際には送れない。
                Text("⚠️ いまのiPad版は画面共有の拡張（ReplayKit Broadcast Upload Extension）が未同梱で、このボタンを押してもKotori Callへ画面は送られません。相手の画面を見る方は使えます。詳しくは ios/README.md を見てね。")
                    .font(.footnote)
                    .foregroundColor(KotoriTheme.nest)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    private var tailscaleCard: some View {
        // 予備方式は普段の導線から外して折りたたむ。既定はログイン不要モード。
        card {
            DisclosureGroup("予備の接続方法（通常は使わない）") {
                VStack(alignment: .leading, spacing: 8) {
                    Text("通常は「部屋を作る」だけでOK（ログイン・メール・ポート開放すべて不要）。Tailscaleは全員がログインして同じtailnetに入る場合だけの予備方式だよ。友達がログインできないなら使わないでね。")
                        .font(.footnote)
                        .foregroundColor(KotoriTheme.muted)
                    Button {
                        if let url = URL(
                            string: "https://apps.apple.com/app/tailscale/id1470499037")
                        {
                            openURL(url)
                        }
                    } label: {
                        Text("Tailscaleを入手（App Store・任意）")
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
            }
            .font(.footnote)
        }
    }

    private func fieldLabel(_ text: String) -> some View {
        Text(text)
            .font(.footnote.bold())
            .foregroundColor(KotoriTheme.muted)
    }

    private func card<Content: View>(@ViewBuilder content: () -> Content) -> some View {
        content()
            .padding(16)
            .background(KotoriTheme.card)
            .cornerRadius(16)
            .overlay(
                RoundedRectangle(cornerRadius: 16)
                    .stroke(KotoriTheme.nest.opacity(0.35), lineWidth: 1))
    }
}

/// 相手画面のピンチズーム表示。
/// 倍率 1〜5、ドラッグ移動（端でクランプ）、ダブルタップでリセット。
/// deployment target は iOS 16.0 なので、MagnificationGesture など
/// iOS 16 以前からある API のみ使う（MagnifyGesture は iOS 17+ で不可）。
private struct ZoomableRemoteImage: View {
    let image: UIImage

    /// 現在の倍率と移動量。親の @State を共有するので、
    /// NO INPUT SIGNAL でこのビューが消えても等倍に戻らない。
    /// 移動量は表示枠サイズに対する割合で持つ（ポイント単位だと
    /// 全画面でパンした後に通常表示へ戻った時、枠外へ消えてしまう。
    /// 割合なら枠が変わっても同じ位置関係のまま収まる）。
    @Binding var scale: CGFloat
    @Binding var offset: CGSize
    /// ジェスチャ開始時点の倍率と移動量（割合）。
    /// MagnificationGesture / DragGesture の値は開始からの累積なので、
    /// これに足し合わせる形で現在の値を出す。
    @Binding var baseScale: CGFloat
    @Binding var baseOffset: CGSize
    /// リセット世代。ジェスチャ開始時の世代と違う間は、その
    /// ジェスチャの累積値を無視する（リセット後に拡大が復活しない）。
    @Binding var resetGeneration: Int
    @State private var magnifyGeneration: Int?
    @State private var dragGeneration: Int?

    private var imageAspectRatio: CGFloat {
        guard image.size.height > 0 else { return 16 / 9 }
        return image.size.width / image.size.height
    }

    var body: some View {
        // 枠の大きさは元の Image(scaledToFit) と同じく画像のアスペクト比で
        // 決め、ズームしてもレイアウトの高さが変わらないようにする。
        Color.clear
            .aspectRatio(imageAspectRatio, contentMode: .fit)
            .overlay(
                GeometryReader { geo in
                    ZStack {
                        Image(uiImage: image)
                            .resizable()
                            .scaledToFit()
                            .frame(width: geo.size.width, height: geo.size.height)
                            .scaleEffect(scale)
                            .offset(
                                x: offset.width * geo.size.width,
                                y: offset.height * geo.size.height)
                    }
                    .frame(width: geo.size.width, height: geo.size.height)
                    // ジェスチャの当たり判定は変形しない枠全体に付ける。
                    // 画像に付けると、パンして空いた部分からドラッグを
                    // 始められなくなる。
                    .contentShape(Rectangle())
                    // 等倍のときはドラッグを無効にして、親の ScrollView の
                    // スクロールを邪魔しない。拡大中だけパンに使う。
                    .gesture(
                        dragGesture(containerSize: geo.size),
                        including: scale > 1 ? .all : .none)
                    .simultaneousGesture(
                        magnificationGesture())
                    .onTapGesture(count: 2) {
                        reset()
                    }
                }
            )
            .clipped()
            .cornerRadius(8)
    }

    private func magnificationGesture() -> some Gesture {
        MagnificationGesture()
            .onChanged { value in
                if magnifyGeneration == nil {
                    magnifyGeneration = resetGeneration
                }
                guard magnifyGeneration == resetGeneration else { return }
                scale = clampedScale(baseScale * value)
                // 縮小した分だけ移動範囲も狭くなるので再クランプする
                // （倍率 1 では移動量が自動的に 0 になる）。
                offset = clampedOffset(offset, scale: scale)
            }
            .onEnded { _ in
                let valid = magnifyGeneration == resetGeneration
                magnifyGeneration = nil
                if valid {
                    baseScale = scale
                    baseOffset = offset
                }
            }
    }

    private func dragGesture(containerSize: CGSize) -> some Gesture {
        // minimumDistance を少し付け、ダブルタップと競合しないようにする。
        DragGesture(minimumDistance: 4)
            .onChanged { value in
                if dragGeneration == nil {
                    dragGeneration = resetGeneration
                }
                guard dragGeneration == resetGeneration else { return }
                // ドラッグ量（ポイント）を枠サイズに対する割合へ直す。
                let dx = containerSize.width > 0
                    ? value.translation.width / containerSize.width : 0
                let dy = containerSize.height > 0
                    ? value.translation.height / containerSize.height : 0
                offset = clampedOffset(
                    CGSize(
                        width: baseOffset.width + dx,
                        height: baseOffset.height + dy),
                    scale: scale)
            }
            .onEnded { _ in
                let valid = dragGeneration == resetGeneration
                dragGeneration = nil
                if valid {
                    baseOffset = offset
                }
            }
    }

    private func reset() {
        resetGeneration += 1
        withAnimation(.easeOut(duration: 0.25)) {
            scale = 1
            baseScale = 1
            offset = .zero
            baseOffset = .zero
        }
    }

    private func clampedScale(_ value: CGFloat) -> CGFloat {
        min(max(value, 1), 5)
    }

    /// 拡大した画像の端が枠の端より内側に入らない範囲に移動量
    /// （枠サイズに対する割合）を収める。
    private func clampedOffset(_ value: CGSize, scale: CGFloat) -> CGSize {
        let limit = max(0, (scale - 1) / 2)
        return CGSize(
            width: min(max(value.width, -limit), limit),
            height: min(max(value.height, -limit), limit))
    }
}

private struct KotoriFieldStyle: TextFieldStyle {
    func _body(configuration: TextField<Self._Label>) -> some View {
        configuration
            .padding(.horizontal, 12)
            .padding(.vertical, 10)
            .background(KotoriTheme.background)
            .cornerRadius(10)
            .overlay(
                RoundedRectangle(cornerRadius: 10)
                    .stroke(KotoriTheme.nest.opacity(0.4), lineWidth: 1))
    }
}

private struct KotoriButtonStyle: ButtonStyle {
    let background: Color

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font(.body.bold())
            .foregroundColor(.white)
            .padding(.horizontal, 16)
            .padding(.vertical, 12)
            .background(background.opacity(configuration.isPressed ? 0.7 : 1))
            .cornerRadius(12)
    }
}
