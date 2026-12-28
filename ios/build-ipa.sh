#!/usr/bin/env bash
# Kotori Call iOS/iPadOS 未署名IPAビルド（macOS 専用）。
#
#   1. Rust コア（crates/kotori-ios）を aarch64-apple-ios 向け staticlib 化
#   2. xcodebuild archive（署名なし）
#   3. Payload/KotoriCall.app を zip して .ipa 化
#
# ⚠️ 未署名IPAは通常のiPad/iPhoneにはそのまま入りません。
#    AltStore / SideStore での再署名か、Apple Developer の開発者署名が
#    別途必要です（ios/README.md 参照）。
set -euo pipefail

if [ "$(uname -s)" != "Darwin" ]; then
  echo "error: このスクリプトは macOS（Xcode 必須）で実行してください" >&2
  exit 1
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
cd "$REPO_ROOT"

TARGET="aarch64-apple-ios"
BUILD_DIR="$SCRIPT_DIR/build"
ARCHIVE_PATH="$BUILD_DIR/KotoriCall.xcarchive"
# 配布ファイル名にバージョンを入れる（例: kotori-call-v1.0.0-beta.10-ios.ipa）。
# バージョンは Cargo.toml の workspace version が正。
KOTORI_VERSION="$(sed -n 's/^version = "\([^"]*\)"/\1/p' "$REPO_ROOT/Cargo.toml" | head -n 1)"
if [ -z "$KOTORI_VERSION" ]; then
  echo "error: Cargo.toml からバージョンを読めませんでした" >&2
  exit 1
fi
IPA_PATH="$BUILD_DIR/kotori-call-v${KOTORI_VERSION}-ios.ipa"
# Apple の CFBundleShortVersionString（MARKETING_VERSION）は
# 「数字とピリオドだけ・3つの整数」が必須で、-beta.10 のような
# プレリリース表記は入れられない。そこで表示バージョンは数値部
# （1.0.0）だけにし、beta の番号はビルド番号
# （CURRENT_PROJECT_VERSION）へ入れる。設定アプリでは
# 「1.0.0 (10)」＝ v1.0.0-beta.10 と読める。正式版は同じ
# MARKETING_VERSION の beta より大きくなるよう 10000 にする。
MARKETING_VERSION="${KOTORI_VERSION%%-*}"
if ! [[ "$MARKETING_VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "error: バージョンの数値部が x.y.z 形式ではありません: $KOTORI_VERSION" >&2
  exit 1
fi
if [[ "$KOTORI_VERSION" == *-* ]]; then
  if [[ "$KOTORI_VERSION" =~ \.([0-9]+)$ ]]; then
    BUILD_NUMBER="${BASH_REMATCH[1]}"
  else
    BUILD_NUMBER="1"
  fi
else
  BUILD_NUMBER="10000"
fi
echo "iOS version: MARKETING_VERSION=$MARKETING_VERSION CURRENT_PROJECT_VERSION=$BUILD_NUMBER (v$KOTORI_VERSION)"
# 旧ワークフローが KotoriCall-unsigned.ipa を拾う間はそちらも残す（中身は同一）。
LEGACY_IPA_PATH="$BUILD_DIR/KotoriCall-unsigned.ipa"

# 1. Rust staticlib（libkotori_ios.a）
if command -v rustup >/dev/null 2>&1; then
  rustup target add "$TARGET"
fi
# C依存（opus / openh264）の cc ビルドに最低OSを伝える。
export IPHONEOS_DEPLOYMENT_TARGET="16.0"
CARGO_TARGET_DIR="$REPO_ROOT/target" cargo build --release --manifest-path crates/kotori-ios/Cargo.toml --target "$TARGET"
test -f "target/$TARGET/release/libkotori_ios.a"

# アイコンPNGはリポジトリに置かないのでビルド時に生成
ICON="$SCRIPT_DIR/KotoriCall/Assets.xcassets/AppIcon.appiconset/AppIcon-1024.png"
if [ ! -f "$ICON" ]; then swift "$SCRIPT_DIR/make-icon.swift" "$ICON"; fi

# 2. Xcode archive（署名なし）
rm -rf "$ARCHIVE_PATH"
# 失敗時にエラー行だけを ::error:: で出し直す（Actions の
# annotation で原因が読めるように。ログ全文は通常出力に残る）。
XCODEBUILD_LOG="$BUILD_DIR/xcodebuild.log"
mkdir -p "$BUILD_DIR"
if ! xcodebuild archive \
  -project "$SCRIPT_DIR/KotoriCall.xcodeproj" \
  -scheme KotoriCall \
  -configuration Release \
  -destination "generic/platform=iOS" \
  -archivePath "$ARCHIVE_PATH" \
  CODE_SIGNING_ALLOWED=NO \
  CODE_SIGNING_REQUIRED=NO \
  CODE_SIGN_IDENTITY="" \
  MARKETING_VERSION="$MARKETING_VERSION" \
  CURRENT_PROJECT_VERSION="$BUILD_NUMBER" 2>&1 | tee "$XCODEBUILD_LOG"; then
  grep -E "error:|Undefined symbols|ld: " "$XCODEBUILD_LOG" | head -20 |
    while IFS= read -r line; do echo "::error::$line"; done
  echo "error: xcodebuild archive が失敗しました（上記 error 行参照）" >&2
  exit 65
fi

APP_PATH="$ARCHIVE_PATH/Products/Applications/KotoriCall.app"
test -d "$APP_PATH"

# 3. 未署名IPA化（Payload/ に .app を入れて zip）
rm -rf "$BUILD_DIR/Payload" "$IPA_PATH" "$LEGACY_IPA_PATH"
mkdir -p "$BUILD_DIR/Payload"
cp -R "$APP_PATH" "$BUILD_DIR/Payload/"
ditto -c -k --sequesterRsrc --keepParent "$BUILD_DIR/Payload" "$IPA_PATH"
rm -rf "$BUILD_DIR/Payload"

# 4. IPA の中身を検証（Info.plist / アイコンが欠けた壊れたIPAを
#    成功として出さない）。アイコンは通常 Assets.car に入り、
#    場合により AppIcon*.png も同梱される。
verify_ipa() {
  local listing
  if [ ! -s "$IPA_PATH" ]; then
    echo "error: IPA が空です: $IPA_PATH" >&2
    return 1
  fi
  listing="$(unzip -l "$IPA_PATH")"
  if ! grep -q "Payload/KotoriCall\.app/Info\.plist" <<<"$listing"; then
    echo "error: IPA 内に Payload/KotoriCall.app/Info.plist がありません" >&2
    return 1
  fi
  if ! grep -Eq "Payload/KotoriCall\.app/(Assets\.car|AppIcon[^/]*\.png)" <<<"$listing"; then
    echo "error: IPA 内にアプリアイコン（Assets.car / AppIcon*.png）がありません" >&2
    return 1
  fi
  # バージョンが意図どおり入っているか（beta 番号がビルド番号に
  # 入っていない古い IPA を成功として出さない）。
  local plist_dir plist short_version bundle_version
  plist_dir="$(mktemp -d)"
  plist="$plist_dir/Info.plist"
  if ! unzip -p "$IPA_PATH" "Payload/KotoriCall.app/Info.plist" >"$plist"; then
    echo "error: IPA 内の Info.plist を取り出せませんでした" >&2
    rm -rf "$plist_dir"
    return 1
  fi
  short_version="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "$plist" 2>/dev/null || true)"
  bundle_version="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleVersion' "$plist" 2>/dev/null || true)"
  rm -rf "$plist_dir"
  if [ "$short_version" != "$MARKETING_VERSION" ] ||
     [ "$bundle_version" != "$BUILD_NUMBER" ]; then
    echo "error: IPA のバージョンが想定と違います: $short_version ($bundle_version) != $MARKETING_VERSION ($BUILD_NUMBER)" >&2
    return 1
  fi
}
if ! verify_ipa; then
  rm -f "$IPA_PATH"
  exit 1
fi
echo "verified: IPA 内に Info.plist とアイコンを確認"
cp "$IPA_PATH" "$LEGACY_IPA_PATH"

echo "built: $IPA_PATH"
echo "⚠️ 未署名IPAです。通常のiPadにはそのまま入りません（AltStore等での再署名が必要）。"
