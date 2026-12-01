# povo-ai (Rust / `povo-core` 統合)

`povo2.0` (`com.kddi.kdla.jp` 1.72.0-JP) に搭載された **Povo AI**（Circles.life `aistore-api.circles.life/v1/povo/aistore`）のクライアント機能を [povo-core](file:///C:/Projects/povo/povo-core) に統合し、単一バイナリの CLI & ローカル OpenAI 互換 / REST API サーバとして提供する Rust クレートです。

---

## アーキテクチャ

- **コア (`povo-core/crates/povo-core/src/ai.rs`)**:
  - `PovoClient` に Povo AI 用メソッド群（`ai_landing_json`, `ai_eligibility_json`, `ai_accept_terms_json`, `ai_active_features_json`, `ai_single_feature_json`, `ai_history_preview_json`, `ai_context_fetch_json`, `ai_chat`, `ai_chat_stream`, `ai_stream_recovery_json`, `ai_rename_conversation_json`, `ai_pin_conversation_json`, `ai_delete_conversation_json`, `ai_tts_json`, `ai_stt_json`, `ai_upload_media_json`, `ai_user_generated_images_json`, `ai_message_feedback_json`, `ai_message_feedback_detail_json`）を統合。
  - `#[uniffi::export]` 経由で Kotlin / Swift バインディングからもそのまま呼び出し可能。
  - `Cookie: x-auth=...; x-app-version=...`、`X-App-Language: jp`、`x-refresh-token` 捕捉と `missing_auth` 自動リトライ、JWT 期限切れ時の `PovoClient::refresh_token()` 連携を実装。
- **CLI / HTTP サーバ (`povo-ai/`)**:
  - `povo-core` のみに依存する純 Rust バイナリ（追加の Web フレームワーク不要、`std::net::TcpListener` ベース）。

---

## ビルドと認証

```powershell
cd C:\Projects\povo\povo-ai
cargo build --release
```

### トークンの設定

```powershell
# 方法 1: 環境変数で直接指定
$env:POVO_AUTH_TOKEN = "<your_povo_jwt>"

# 方法 2: メール OTP ログインまたはトークンを ~/.povo-ai/session.json に保存
.\target\release\povo-ai.exe login --email you@example.com
# または:
.\target\release\povo-ai.exe login --token "<your_povo_jwt>"
```

---

## ローカル API サーバ (`serve`)

```powershell
# デフォルト (auto モード: OpenAI messages プレフィックス一致で context_id 自動継続)
.\target\release\povo-ai.exe serve --host 127.0.0.1 --port 8765

# stateless モード (Povo 側履歴へ残さず、全メッセージを都度ステートレス送信)
.\target\release\povo-ai.exe serve --host 127.0.0.1 --port 8765 --mode stateless
```

- `--mode auto`（環境変数 `POVO_AI_MODE=auto`、既定値）: 一般的な OpenAI harness が送ってくる `messages` 履歴の前方一致を検出し、一致したスレッドの `context_id` を自動再利用して最新発話の差分だけをバックエンドへ送信します。履歴を編集・分岐した別スレッドは新規 `context_id` として分離されます。
- `--mode stateless`（環境変数 `POVO_AI_MODE=stateless`）: `"files": [], "file_name": []` を付与したエフェメラル送信を行い、Povo アプリ側の会話履歴 (`history-preview`) を汚さずに全 `messages` をフラット化して投げます。
- リクエスト JSON 単位でも `"ephemeral": true|false` でモードを上書きできます。また `/v1/chat/completions`（非ストリームおよび `stream_options.include_usage: true` 時の SSE）では、バックエンドの実測に基づく `usage` (`prompt_tokens`, `completion_tokens`, `total_tokens`) を返却します。
- 上流 API ゲートウェイの単発 HTTP ボディ上限は **約 1 MB (`413 request entity too large`)** です。`auto` モードで差分送信する方が長会話で有利になります。
- **セッション自動延命・Cookie 保持**: `login` / 各コマンド / `serve` 実行時に `aistore` が発行する 30 日間有効な `refresh` / `session` / `meta` Cookie を `~/.povo-ai/session.json` へ自動保存し、20 分有効の JWT が切れる前に `serve` 内のバックグラウンドスレッドが自動リフレッシュを実行します（20 分 JWT 切れ後も `ai_refresh_cookie` で継続利用可能）。
- **無通信切断耐性 (`stream-recovery` / SSE keepalive)**: 長時間思考などで上流ストリームが ~60 秒無通信で切断された場合、`povo-core` が自動で `POST /chatbox/stream-recovery` をポーリングして回答を回収します。また `povo-ai serve` の SSE は 15 秒おきに `: keepalive` コメントを送信し、クライアント側の無通信タイムアウトを防止します。

（任意）環境変数 `POVO_AI_API_KEY` を設定すると `Authorization: Bearer <key>` / `X-API-Key` 認証が有効になります。未設定時は `X-Povo-Auth: <jwt>` または `Authorization: Bearer <jwt>` でリクエスト毎にトークン上書き可能です。

### OpenAI 互換 API

```bash
# モデル一覧
curl http://127.0.0.1:8765/v1/models

# チャット補完（非ストリーム）
curl -X POST http://127.0.0.1:8765/v1/chat/completions \
  -H "Content-Type: application/json" \
  -d '{
    "model": "",
    "messages": [{"role": "user", "content": "povo2.0のデータ追加方法を教えて"}],
    "stream": false
  }'

# ストリーミング (SSE)
curl -N -X POST http://127.0.0.1:8765/v1/chat/completions \
  -H "Content-Type: application/json" \
  -d '{
    "messages": [{"role": "user", "content": "こんにちは"}],
    "stream": true
  }'
```

### ネイティブ REST (`/povo-ai/*`)

- `GET /povo-ai/health`
- `GET /povo-ai/landing`（`?refresh_session=true`）
- `POST /povo-ai/eligibility`
- `POST /povo-ai/accept-terms`（`?version=1`）
- `GET /povo-ai/features`
- `GET /povo-ai/history`
- `GET /povo-ai/conversations/{context_id}`
- `POST /povo-ai/conversations/{context_id}/rename`
- `POST /povo-ai/conversations/{context_id}/pin`
- `DELETE /povo-ai/conversations/{context_id}`
- `POST /povo-ai/chat`（`stream: true` で SSE）
- `POST /povo-ai/tts`
- `GET /povo-ai/images`
- `POST /povo-ai/auth/token`

---

## CLI 利用例

```powershell
cargo run --manifest-path C:\Projects\povo\povo-ai\Cargo.toml -- models
cargo run --manifest-path C:\Projects\povo\povo-ai\Cargo.toml -- chat "こんにちは" --stream
# Povo 側の会話履歴へ残さずに単発実行
cargo run --manifest-path C:\Projects\povo\povo-ai\Cargo.toml -- chat "一時的な質問" --ephemeral
cargo run --manifest-path C:\Projects\povo\povo-ai\Cargo.toml -- history
```
