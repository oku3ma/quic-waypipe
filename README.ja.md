# quic-waypipe

[English version (README.md)](README.md)

[`waypipe`](https://gitlab.freedesktop.org/mstoeckl/waypipe) をバックエンドの Wayland プロトコルエンジンとして利用し、リモートの Wayland / XWayland アプリケーションを **QUIC（UDP + 相互 TLS）** 経由で転送・実行するためのツール群です。

## 概要

`quic-waypipe` は、`waypipe` の通信経路を SSH TCP トンネリングから低遅延・マルチストリーム対応の QUIC トランスポートへ置き換えるとともに、音声転送および Pure Rust (Iced) 製の管理 GUI を統合しています。

### 主な特徴

- **QUIC トランスポート & 相互 TLS (mTLS)**: `quinn` + `rustls`（`aws-lc-rs`）を採用し、BBR / CUBIC 輻輳制御とデバイスごとのピン留め証明書による相互認証を行います。
- **マルチストリーム優先度スケジューリング（Phase 2 ブリッジ）**: `waypipe` のワイヤプロトコルを解析し、順序保証が必要な制御・入力メッセージ（Ordered Core）と大容量の非同期パイプ転送（`Lane 2 Bulk`）を別ストリームへ分離して Head-of-Line Blocking を緩和します（`--single-stream` による単一ストリーム透過モードも選択可能）。
- **ネットワークプロファイル**: `lan` / `wan` / `slow` プリセットを搭載し、QUIC ウィンドウ・ACK 頻度・`waypipe` 圧縮/映像・Opus 音声の既定値を回線環境に合わせて選択できます。
- **音声転送（2 方式）**:
  - `pulse`: PulseAudio / PipeWire の Unix ドメインソケット（UDS）を転送するプロキシ方式。
  - `opus`: QUIC ストリーム / Datagram 上で 48 kHz ステレオの低遅延 Opus 音声を転送する方式。マイク入力転送（`--audio-mic`）、FEC、DTX、適応ジッタバッファに対応しています。
- **GPU / 映像エンコード & XWayland 対応**: `/dev/dri/renderD*` と Vulkan による DMABUF 自動検出、`waypipe --video` の映像圧縮、`waypipe --xwls`（`xwayland-satellite`）経由の X11 アプリ転送に対応しています。
- **Iced (Rust) 管理 GUI (`quic-waypipe-gui`)**: SSH 経由でのリモートホスト登録・mTLS 証明書の自動生成/配布/再発行・サーバー起動、リモート側 `.desktop` アプリ一覧の取得、ローカルへの `.desktop` ランチャー登録を GUI で行えます（日本語 / 英語 UI、ライト / ダーク / システムテーマ対応）。

### 構成図

```mermaid
flowchart LR
    subgraph Local["ローカルクライアント (Wayland)"]
        GUI["quic-waypipe-gui (Iced)"]
        Client["quic-waypipe-client"]
        WaypipeC["waypipe client"]
        AudioC["PulseAudio / PipeWire"]
        GUI -->|".desktop / テスト起動"| Client
        Client <-->|UDS| WaypipeC
        Client <-->|"Pulse / Opus"| AudioC
    end

    Client <-->|"QUIC UDP :4433 (mTLS)"| Server

    subgraph Remote["リモートサーバー (Linux)"]
        Server["quic-waypipe-server"]
        WaypipeS["waypipe server"]
        App["リモート Wayland / X11 アプリ"]
        AudioS["PulseAudio / PipeWire"]
        Server <-->|UDS| WaypipeS
        WaypipeS <-->|Wayland / XWayland| App
        Server <-->|"Pulse / Opus"| AudioS
    end
```

### クレート構成

| クレート | 種別 | 役割 |
| --- | --- | --- |
| `quic-waypipe-server` | バイナリ | QUIC リレーサーバー。mTLS 接続受付、帯域プローブ、セッションごとの `waypipe server` 起動、リモート `.desktop` スキャンを担当 |
| `quic-waypipe-client` | バイナリ | QUIC リレークライアント。サーバーへ接続し、ローカル `waypipe client` とリモートアプリを起動 |
| `quic-waypipe-gui` | バイナリ | デバイス登録、SSH 経由の mTLS 証明書配布/再発行、サーバー起動、ローカル `.desktop` 管理を行う Iced (Rust) GUI |
| `quic-waypipe-bench` | バイナリ | DMABUF（`XR24`/`AR24`）と `wl_shm` の切替、圧縮・転送キュー限界の切り分け、入力遅延可視化を行うネイティブ Wayland ベンチマーク GUI |
| `quic-waypipe-core` | ライブラリ | 設定ファイル、ネットワークプロファイル、QUIC / mTLS トランスポート構築、制御プロトコル、RPC ヘルパー |
| `quic-waypipe-relay` | ライブラリ | Phase 1/2 ブリッジ、`waypipe` ワイヤパーサー、テレメトリサンプラー、stderr 映像エラー監視、Pulse/Opus 音声パイプライン、GPU/Vulkan 検出 |

---

## 要件（必要な環境・ライブラリ等）

### 対応 OS

- **Linux**（ローカルクライアント側は Wayland コンポジタ環境）

### ビルド時の要件

- **Rust ツールチェーン**（Edition 2021、`cargo`）
- **ビルドツール**: C コンパイラ（`gcc` または `clang`）、`cmake`、`pkg-config`（`aws-lc-sys` / `audiopus_sys` のビルドに必要）
- **ネイティブ開発ライブラリ**（`quic-waypipe-server` / `quic-waypipe-client` 用）:
  - PulseAudio 開発ライブラリ（`libpulse`）
  - Opus 開発ライブラリ（`libopus`）

> [!NOTE]
> `quic-waypipe-gui` は Pure Rust の Iced（`wgpu` ＋ `tiny-skia` ソフトウェア描画フォールバック）で構築されており、GTK 4 など外部 GUI ツールキットの開発パッケージは不要です。

<details>
<summary>ディストリビューション別のパッケージ導入例</summary>

- **Debian / Ubuntu**:
  ```sh
  sudo apt install build-essential cmake pkg-config libpulse-dev libopus-dev
  ```
- **Fedora**:
  ```sh
  sudo dnf install gcc cmake pkgconf-pkg-config pulseaudio-libs-devel opus-devel
  ```
- **Arch Linux**:
  ```sh
  sudo pacman -S base-devel cmake pkgconf libpulse opus
  ```

</details>

### 実行時の要件

- **リモートサーバー側**:
  - `waypipe`（`0.11.x` 系推奨、`lz4` / `zstd` / `dmabuf` / `video` 対応）
  - QUIC 用 UDP ポートの開放（既定: `4433/udp`）
  - OpenSSH サーバー（`quic-waypipe-gui` からの初期証明書配布やサーバー起動を使う場合）
  - PulseAudio または PipeWire（`pipewire-pulse`）＋ `pactl`（音声転送を使う場合）
  - `xwayland-satellite`（XWayland / X11 アプリ転送を使う場合）
  - `/dev/dri/renderD*` へのアクセス権と Vulkan ドライバ（GPU / DMABUF 転送を使う場合）
- **ローカルクライアント側**:
  - Wayland コンポジタセッション
  - `waypipe`（サーバー側と互換性のあるバージョン）
  - OpenSSH クライアント（`ssh`、`quic-waypipe-gui` でのデバイス設定時）
  - PulseAudio または PipeWire（`pipewire-pulse`）（音声転送を使う場合）
  - Wayland / X11 ディスプレイセッション（`quic-waypipe-gui` 実行時。Vulkan / OpenGL または自動の `tiny-skia` ソフトウェア描画を使用）

---

## コンパイル方法

リポジトリを取得し、`cargo` でビルドします。

```sh
git clone <REPOSITORY_URL>
cd ag-quic-waypipe
```

### ワークスペース全体を一括ビルド

```sh
cargo build --release
```

### バイナリごとの個別ビルド

```sh
# リモートサーバー用
cargo build --release -p quic-waypipe-server

# ローカルクライアント用
cargo build --release -p quic-waypipe-client

# 管理 GUI 用
cargo build --release -p quic-waypipe-gui

# ベンチマーク兼診断 GUI 用
cargo build --release -p quic-waypipe-bench
```

ビルド成果物は `target/release/` に出力されます。

- `target/release/quic-waypipe-server`
- `target/release/quic-waypipe-client`
- `target/release/quic-waypipe-gui`
- `target/release/quic-waypipe-bench`

例として `~/.local/bin/` へ配置する場合（同梱の systemd ユニットの既定パスと一致します）：

```sh
mkdir -p ~/.local/bin
install -m 755 target/release/quic-waypipe-server ~/.local/bin/   # リモートサーバー側
install -m 755 target/release/quic-waypipe-client ~/.local/bin/   # ローカルクライアント側
install -m 755 target/release/quic-waypipe-gui ~/.local/bin/      # ローカルクライアント側
```

> [!TIP]
> シンボル付きの性能プロファイリング用ビルドを行う場合は `--profile profiling` を指定し、[contrib/profiling.md](contrib/profiling.md) の手順を参照してください。
> ```sh
> cargo build --profile profiling -p quic-waypipe-server
> ```

---

## コマンドの使い方

### クイックスタート（初期セットアップ）

`quic-waypipe-server` は起動時に mTLS 証明書一式（`server-cert.pem`, `server-key.pem`, `client-cert.pem`）を必要とします。初回は `quic-waypipe-gui` を使って自動生成・配布するのが最も簡単です。

1. リモートサーバー・ローカルクライアント双方に `waypipe` とビルドしたバイナリを配置し、サーバー側の UDP ポート（既定 `4433`）を開放します。
2. ローカルで `quic-waypipe-gui` を起動し、左ペインの **＋**（「リモートデバイスを追加」）からサーバーのホスト名・SSH 認証情報・QUIC ポート・リモート側バイナリパスを登録します。
   - クライアント側で mTLS 鍵ペアと証明書が生成され、SSH 経由でリモート側の `~/.config/quic-waypipe/server/` に自動配置されます。
3. GUI の「サーバー起動 (SSH)」を押すか、リモート側で `quic-waypipe-server` を起動します。
4. GUI でリモートアプリ一覧を取得してローカルに `.desktop` ランチャーをインストールするか、ターミナルから `quic-waypipe-client` で直接起動します。

---

### `quic-waypipe-server`

リモートホスト側で起動します：

```sh
quic-waypipe-server --listen 0.0.0.0:4433
```

#### サーバーオプション

| オプション | 既定値 | 説明 |
| --- | --- | --- |
| `--listen <LISTEN>` | `0.0.0.0:4433` | 待受する UDP ソケットアドレス |
| `--config-dir <CONFIG_DIR>` | `$QWP_REMOTE_CONFIG_DIR` または `~/.config/quic-waypipe` | 設定・サーバー証明書ディレクトリ（`<dir>/server/` を参照） |
| `--waypipe-bin <WAYPIPE_BIN>` | `waypipe` | `waypipe` バイナリのパス |
| `--socket-dir <SOCKET_DIR>` | `/tmp` | 一時サーバー Unix ドメインソケットの配置先 |
| `--worker-threads <WORKER_THREADS>` | `2` | Tokio 非同期ワーカースレッド数（`1`〜`16`） |
| `--log-level <LOG_LEVEL>` | `info` | ログ出力レベル（`error`, `warn`, `info`, `debug`, `trace`） |
| `-h`, `--help` | — | ヘルプ表示 |
| `-V`, `--version` | — | バージョン表示 |

環境変数:

- `QWP_REMOTE_CONFIG_DIR`: `--config-dir` 未指定時のサーバー設定ディレクトリ（既定: `~/.config/quic-waypipe`）を上書きします。
- `RUST_LOG`: 詳細なログフィルタを指定できます（例: `RUST_LOG=info,quic_waypipe_relay::bridge_v2=debug`）。

#### systemd ユーザーサービスでの常駐

[contrib/systemd/quic-waypipe-server.service](contrib/systemd/quic-waypipe-server.service) を利用してユーザー単位で自動起動できます：

```sh
mkdir -p ~/.config/systemd/user
cp contrib/systemd/quic-waypipe-server.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now quic-waypipe-server.service

# 任意: ログイン前でもブート時に自動起動させる場合
loginctl enable-linger "$USER"
```

---

### `quic-waypipe-client`

ローカルの Wayland 環境で、`config.json` に登録済みのデバイス ID（または表示名）と `--` 以降のリモートコマンドを指定して実行します：

```sh
# WAN 向け推奨: wan プロファイル + Opus 音声
quic-waypipe-client --device myserver --profile wan --audio opus -- firefox

# マイク入力も転送し、Opus 目標ビットレートを 64 kbps に設定
quic-waypipe-client --device myserver --profile wan --audio opus --audio-mic --audio-bitrate-kbps 64 -- firefox

# LAN / VM 環境向け無圧縮モード
quic-waypipe-client --device myserver --profile lan -- foot

# 映像エンコード指定（XR24/XRGB8888 等の不透明バッファ出力アプリ向け）
quic-waypipe-client --device myserver --profile wan --video h264,hwenc,swdec,bpf=350000 -- mpv --vo=gpu video.mp4
```

#### ネットワークプロファイル比較

| プリセット | 輻輳制御 | 既定 `waypipe` 圧縮 | 既定 `--video` | バルク閾値 | `--audio opus` 時の音声既定値 |
| --- | --- | --- | --- | --- | --- |
| `lan` | `bbr` | `lz4` | `h264,hw,bpf=400000` | `512` KiB | `128` kbps, FEC `0%`, DTX 無効 |
| `wan` | `bbr` | `lz4` | `h264,hw,bpf=250000` | `256` KiB | `96` kbps, FEC `2%`, DTX 無効 |
| `slow` | `bbr` | `zstd=3` | `h264,sw,bpf=100000` | `48` KiB | `36` kbps, FEC `15%`, DTX 有効 |

> [!NOTE]
> CLI とデバイス設定の双方で `--profile` を省略した場合は、`wan` 相当のレガシー既定値（`--video` 無効）で起動します。

#### クライアントオプション

| オプション | 既定値 | 説明 |
| --- | --- | --- |
| `--device <DEVICE>` | *（必須）* | `config.json` に登録済みのデバイス ID または表示名 |
| `--connect <CONNECT>` | デバイス設定値 | 接続先 `quic-waypipe-server` の UDP アドレスを上書き |
| `--config-dir <CONFIG_DIR>` | `~/.config/quic-waypipe` | ローカル設定・証明書ディレクトリの変更 |
| `--waypipe-bin <WAYPIPE_BIN>` | `waypipe` | ローカル側 `waypipe` バイナリのパス |
| `--socket-dir <SOCKET_DIR>` | `/tmp` | 一時クライアント Unix ドメインソケットの配置先 |
| `--profile <PROFILE>` | デバイス設定値 | ネットワークプロファイル（`lan`, `wan`, `slow`） |
| `--compress <COMPRESS>` | プロファイル既定値 | `waypipe` の圧縮方式を上書き（例: `none`, `zstd=1`, `lz4`, `zstd=5`） |
| `--video <VIDEO>` | プロファイル既定値 | `waypipe --video` オプションを上書き（例: `none`, `h264,hw,bpf=250000`） |
| `--gpu` / `--no-gpu` | デバイス設定値 | GPU 自動検出を強制有効、または `waypipe --no-gpu` を強制 |
| `--threads <THREADS>` | プロファイル既定値 | `waypipe --threads` のワーカースレッド数を上書き |
| `--display <DISPLAY>` | 自動 | リモートサーバー上に作成する Wayland ディスプレイ名を指定 |
| `--single-stream` / `--multi-stream` | デバイス設定値 | Phase 1 単一ストリーム透過モード / Phase 2 マルチストリームモードを切替 |
| `--bulk-threshold-kb <KB>` | プロファイル既定値 | `BufferFill`/`BufferDiff` を Lane 2 へ分離する閾値 (KiB) |
| `--audio <AUDIO>` | `none` | 音声転送方式: `none`, `pulse`, `opus` |
| `--audio-mic` | `false` | `--audio opus` 利用時にマイク入力転送（Client → Server）を有効化 |
| `--audio-bitrate-kbps <KBPS>` | プロファイル既定値 | `--audio opus` 利用時の目標ビットレート (kbps) |
| `--xwayland` / `--no-xwayland` | デバイス設定値（有効） | `waypipe --xwls` による X11 アプリ転送の有効 / 無効化 |
| `--congestion <CONGESTION>` | プロファイル既定値 | QUIC 輻輳制御アルゴリズム（`bbr` または `cubic`）を上書き |
| `--waypipe-debug` | `false` | ローカル・リモート双方の `waypipe` へ `-d`（デバッグログ）を付与 |
| `--log-level <LOG_LEVEL>` | `info` | ログ出力レベル（`error`, `warn`, `info`, `debug`, `trace`） |
| `-h`, `--help` | — | ヘルプ表示 |
| `-V`, `--version` | — | バージョン表示 |

---

### `quic-waypipe-gui`

Iced 管理 GUI を起動します：

```sh
quic-waypipe-gui
```

#### GUI オプション

| オプション | 既定値 | 説明 |
| --- | --- | --- |
| `--config-dir <CONFIG_DIR>` | `~/.config/quic-waypipe` | ローカル設定・証明書ディレクトリの変更 |
| `--applications-dir <APPLICATIONS_DIR>` | `~/.local/share/applications` | ローカル `.desktop` インストール先の変更 |
| `--client-bin <CLIENT_BIN>` | 自動検出 | `.desktop` ランチャーやテスト起動で使う `quic-waypipe-client` パスの上書き |
| `--log-level <LOG_LEVEL>` | `info` | ログ出力レベル（`error`, `warn`, `info`, `debug`, `trace`） |
| `-h`, `--help` | — | ヘルプ表示 |
| `-V`, `--version` | — | バージョン表示 |

#### GUI で行える主な操作

- **デバイス管理**: SSH（鍵認証 / `ssh-agent` または `SSH_ASKPASS` によるパスワード入力）でのデバイス追加・削除、サーバー起動、mTLS 証明書再発行、デバイスごとの QUIC オプション（プロファイル、`--bulk-threshold-kb`、シングル/マルチストリーム）およびアプリ既定値（圧縮、映像、GPU、スレッド数、XWayland、音声）の編集。
- **リモートアプリ一覧**: リモートホスト上の `.desktop` アプリケーション（アイコン含む）を取得し、検索・インストール済みフィルタ・テスト起動を実行。
- **デスクトップ統合**: アプリごとに `waypipe` / 音声の個別上書きオプション（`--compress`, `--video`, `--gpu`/`--no-gpu`, `--threads`, `--xwayland`/`--no-xwayland`, `--audio`, `--audio-mic`/`--no-audio-mic`, `--audio-bitrate-kbps`）を指定してローカルのアプリケーションメニューへ登録 / 削除。

---

### `quic-waypipe-bench`

`quic-waypipe` のパイプライン性能と DMABUF 挙動を切り分ける専用のネイティブ Wayland ベンチマーク兼診断 GUI です（`--mode dmabuf-xr24 | dmabuf-ar24 | shm`、`--pattern plasma | entropy | partial`、`800x600` / `1280x720` / `1920x1080` プリセット、60 分割スイープバー、アプリ側処理時間 HUD、入力エコーテスト、回帰テスト用 `--duration` / `--json-stats` に対応）。

```sh
quic-waypipe-client --device <device> -- quic-waypipe-bench --mode dmabuf-xr24 --pattern plasma
```

詳細な切り分け手順やショートカットキーは [contrib/profiling.md](contrib/profiling.md) を参照してください。

---

### 設定・証明書の保存先

- **ローカルクライアント側**:
  - デバイス・アプリ設定: `~/.config/quic-waypipe/config.json`（`XDG_CONFIG_HOME` に対応）
  - デバイス別 mTLS 証明書: `~/.config/quic-waypipe/devices/<device-id>/{client-cert.pem,client-key.pem,server-cert.pem}`
  - インストール済み `.desktop` ファイル: `~/.local/share/applications/quic-waypipe-*.desktop`（`XDG_DATA_HOME` に対応）
- **リモートサーバー側**:
  - サーバー mTLS 証明書: `~/.config/quic-waypipe/server/{server-cert.pem,server-key.pem,client-cert.pem}`（`QWP_REMOTE_CONFIG_DIR` または `XDG_CONFIG_HOME` に対応）

---

## ライセンス

このプロジェクトは [MIT License](LICENSE) の下で公開されています。
