# <img src="web/logo-emblem.png" alt="cracamole logo" width="44" height="44" align="top"> cracamole

> **無 Java、單一執行檔的瀏覽器遠端連線工作台（SSH / Telnet / RDP / VNC）**

`cracamole`（**Crab** 🦀 + **Guacamole** 🥑）是以純 Rust 重新實作的無客戶端遠端存取系統，致敬 **[Apache Guacamole™](https://guacamole.apache.org/)**。目前聚焦**單一管理員**的日常運維：登入驗證、連線設定本機保存（新增／編輯／刪除），並直接在瀏覽器操作 SSH、Telnet、RDP 與 VNC（含 macOS 螢幕共享）。

沿用 Guacamole 串流指令協定與前端畫布渲染，但**移除 Java、Tomcat、外部資料庫與前端打包工具鏈**：前端靜態資產（HTML / CSS / 原生 ES Modules）編譯期內嵌進 `cracamole-web`，同行程內啟動僅綁定 `127.0.0.1:0` 的私有 guacd；對外只開一個 HTTP / WebSocket 埠。

## 架構

```mermaid
flowchart LR
  Browser["瀏覽器<br>(原生 ES Modules)"] <-- "HTTP / WebSocket :8080" --> RP["HTTPS Reverse Proxy<br>(選配)"]
  RP --> Axum
  subgraph Process["cracamole-web 單一行程"]
    Axum["Axum：Session / CSRF / 限流 / 靜態資產"] --> Store["連線庫 connections.json"]
    Axum -- "loopback" --> Daemon["內嵌 guacd"]
    Daemon --> SSH["proto-ssh"]
    Daemon --> Telnet["proto-telnet"]
    Daemon --> RDP["proto-rdp"]
    Daemon --> VNC["proto-vnc"]
  end
  SSH --> T1["SSH :22"]
  Telnet --> T2["Telnet :23"]
  RDP --> T3["RDP :3389"]
  VNC --> T4["VNC :5900"]
```

- **零外部協定埠暴露**：WebSocket tunnel 必須先通過 Cookie Session 與同源檢查，機密參數由伺服器端注入，瀏覽器拿不到密碼或私鑰。
- **零執行期外部依賴**：靜態資產以 `include_bytes!` 編入，使用內容雜湊版本路徑與長期快取；Node.js 僅用於開發期 E2E 測試。

### Crates

| Crate | 職責 |
|---|---|
| `cracamole-web` | 正式部署入口：Axum 服務、Argon2id 驗證、連線 CRUD、主機身分探測、內嵌資產、私有 guacd 生命週期 |
| `cracamole-store` | 管理員驗證、連線設定驗證與保存（Web 與桌面版共用） |
| `cracamole-desktop` | Windows 原生版（Win32 備援）與 GPUI 啟動器 |
| `guacd` | 線路協定路由與外掛註冊表 |
| `proto-ssh` | SSH（`russh`）：密碼／私鑰、嚴格 `known_hosts`、PTY 縮放、剪貼簿 |
| `proto-telnet` | Telnet 狀態機與自動登入 |
| `proto-rdp` | RDP（`IronRDP`）：NLA/TLS、憑證指紋釘選、動態縮放、文字剪貼簿 |
| `proto-vnc` | VNC（RFB 3.3/3.7/3.8），優先支援 macOS ARD 驗證 |
| `guac-terminal` / `guac-display` / `guac-session` / `guac-protocol` | 終端機模擬、顯示圖層、工作階段迴圈、協定編解碼 |
| `guac-testkit` | 測試輔助（僅 dev-dependency） |

## 快速開始

### Docker Compose

以下以 Ubuntu 24.04 為例，所有指令都在目標主機的終端機依序執行（非 root 帳號請保留 `sudo`）。

**1. 安裝前置套件**（已安裝可略過）

```sh
sudo apt-get update
sudo apt-get install -y git docker.io docker-compose-v2 openssl
```

**2. 取得專案**

主機目錄統一放在 `/opt/cracamole/`，備份只需 `data/` 與 `.env`：

```
/opt/cracamole/
├── app/    原始碼（含 docker/compose.yml）
├── data/   連線庫 connections.json（容器內 /data，需屬於 UID 1000、權限 0700）
└── .env    部署設定（權限 0600）
```

```sh
sudo mkdir -p /opt/cracamole
sudo git clone https://github.com/meteorssky/cracamole.git /opt/cracamole/app
```

**3. 建立資料目錄與設定檔**

```sh
cd /opt/cracamole
sudo install -d -m 0700 -o 1000 -g 1000 data
sudo install -m 0600 app/.env.example .env
# 產生隨機管理員密碼（可改用自己的，至少 12 字元）
sudo sed -i "s|^CRACAMOLE_ADMIN_PASSWORD=.*|CRACAMOLE_ADMIN_PASSWORD=$(openssl rand -base64 24 | tr -d '/+=')|" .env
```

`.env` 內容說明（可用 `sudo nano .env` 修改，查看密碼：`sudo cat .env`）：

```dotenv
CRACAMOLE_ADMIN_USERNAME=admin
CRACAMOLE_ADMIN_PASSWORD=<上一步產生的密碼>
CRACAMOLE_HOST_DATA_DIR=/opt/cracamole/data
# 發布位址：預設 127.0.0.1（僅本機）；區網直連請改為本機 IP（明文 HTTP，僅限可信內網）
CRACAMOLE_PUBLISH_ADDR=127.0.0.1
```

**4. 建置並啟動**（必須在 `/opt/cracamole` 執行，也就是 `app/` 的上一層）

```sh
cd /opt/cracamole
sudo docker compose -p cracamole --env-file .env -f app/docker/compose.yml up -d --build --wait
```

首次建置需下載依賴並編譯，約需數分鐘。完成後 `sudo docker compose -p cracamole --env-file .env -f app/docker/compose.yml ps` 應顯示 `healthy`。Compose 預設從 compose 檔所在目錄讀 `.env`，因此必須明確加上 `--env-file .env`。

**5. 登入**

開啟 <http://localhost:8080/>（區網則為 `http://<CRACAMOLE_PUBLISH_ADDR>:8080/`），以 `.env` 的帳號與密碼登入。

**更新版本**

```sh
cd /opt/cracamole/app && sudo git pull
cd /opt/cracamole
sudo docker compose -p cracamole --env-file .env -f app/docker/compose.yml up -d --build --wait
```

容器以非特權使用者、唯讀根檔案系統、`cap_drop: [ALL]` 執行；連線設定以 bind mount 存於 `CRACAMOLE_HOST_DATA_DIR`。目標主機名稱由容器內解析，`localhost` 指容器本身。

### 以預編譯檔部署

推送 `v*` 標籤後，[`release.yml`](.github/workflows/release.yml) 會編譯 x86_64 Linux 執行檔並發布到 GitHub Releases。部署主機只下載、核對 SHA-256、打包成映像並重啟，不需編譯：

```sh
# 開發機
git tag v0.1.1 && git push origin v0.1.1
# 部署主機：在含 .env 的部署目錄執行（上述 app/ 結構），等 release 流程完成後執行
cd /opt/cracamole
sudo sh app/scripts/deploy.sh v0.1.1
```

腳本也支援原始碼直接放在部署目錄的結構（`docker/compose.yml`，專案名 `docker`）。compose 檔旁若有 `compose.lan.yml` 會一併套用。新版未通過健康檢查時自動回退到部署前的映像；要主動回退，指定舊版本標籤再執行一次。主機需有 `curl`。

### 本機執行

```powershell
$env:CRACAMOLE_ADMIN_PASSWORD = 'replace-with-your-own-long-password'
cargo run --locked -p cracamole-web
```

預設監聽 <http://127.0.0.1:8080/>，資料存於 `./data/connections.json`。Windows 若遇增量連結錯誤，先設 `$env:CARGO_INCREMENTAL='0'`。

### 對外部署（HTTPS 反向代理）

`cracamole-web` 不終止 TLS。請維持綁定 `127.0.0.1:8080`，前方放支援 WebSocket 的 Nginx／Caddy，並在 `.env` 加入：

```dotenv
CRACAMOLE_SECURE_COOKIE=true
# cracamole-web 實際看到的代理 peer IP（宿主機 Nginx → 容器時通常是 Docker bridge gateway，如 172.18.0.1）
CRACAMOLE_TRUSTED_PROXIES=127.0.0.1,::1
```

代理須：保留 `Host` 與 `Origin`、支援 WebSocket 升級、將 `X-Real-IP` 覆寫為直連客戶端 IP。未設定 `CRACAMOLE_TRUSTED_PROXIES` 時，所有使用者會共用同一個登入限流額度。

```nginx
location / {
    proxy_pass http://127.0.0.1:8080;
    proxy_http_version 1.1;
    proxy_set_header Host $host;
    proxy_set_header Origin $http_origin;
    proxy_set_header X-Real-IP $remote_addr;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection "upgrade";
    proxy_buffering off;
    proxy_read_timeout 3600s;
    proxy_send_timeout 3600s;
}
```

### 環境變數

| 變數 | 必填 | 預設 | 說明 |
|---|---|---|---|
| `CRACAMOLE_ADMIN_PASSWORD` | **是** | — | 管理員密碼，12–256 bytes |
| `CRACAMOLE_ADMIN_USERNAME` | 否 | `admin` | 管理員帳號（1–128 bytes） |
| `CRACAMOLE_HTTP_BIND` | 否 | `127.0.0.1:8080`（容器內 `0.0.0.0:8080`） | 綁定位址 |
| `CRACAMOLE_DATA_DIR` | 否 | `data`（容器內 `/data`） | 資料目錄（自動設為 `0700`） |
| `CRACAMOLE_SECURE_COOKIE` | 否 | `false` | Cookie 加 `Secure`（HTTPS 時啟用） |
| `CRACAMOLE_TRUSTED_PROXIES` | 否 | 空 | 受信任代理 IP（逗號分隔） |
| `CRACAMOLE_FONT_DIRS` | 否 | 系統字型路徑 | 額外 CJK 後備字型目錄 |
| `CRACAMOLE_WEBRTC` | 否 | `1`（啟用） | WebRTC 媒體路徑開關；`0` 停用：瀏覽器不自動嘗試 H.264，直接走古典 JPEG/PNG 顯示路徑（server 端同時忽略 `?webrtc=1`，舊客戶端不會黑屏） |
| `CRACAMOLE_TURN_URL` | 否 | 空 | TURN 中繼 URL，逗號分隔多個（例如 `turn:turn.example.com:3478?transport=udp`、`turns:turn.example.com:5349`）；每項必須以 `turn:`／`turns:` 開頭。設定後須一併提供帳號與密碼，否則啟動失敗 |
| `CRACAMOLE_TURN_USER` | 否 | 空 | TURN 帳號（設定 `CRACAMOLE_TURN_URL` 時必填） |
| `CRACAMOLE_TURN_CRED` | 否 | 空 | TURN 密碼（設定 `CRACAMOLE_TURN_URL` 時必填；只進 webrtc-rs ICE 設定，不寫入日誌、URL 或 Git） |
| `CRACAMOLE_FORCE_SOFTWARE_VIDEO` | 否 | 未設（自動） | 設為 `1`／`true`／`yes`／`on` 強制內建軟體 H.264 編碼器（openh264）；未設時 RDP／VNC 媒體路徑執行期自動嘗試 VA-API 硬體編碼器，不可用時有界回退軟體（見「硬體編碼」） |
| `LOG_LEVEL` | 否 | `info` | `error`／`warn`／`info`／`debug`／`trace` |

WebRTC 媒體路徑（RDP 的 H.264）預設啟用，但 ICE host candidate 是伺服器位址；經只轉送 TCP/HTTPS 的 reverse proxy（NPM）從網際網路連線時，瀏覽器到不了該 candidate，需要 `CRACAMOLE_TURN_*` 設定的 TURN 中繼才能穿透。TURN 帳密有值而 URL 為空時只會記警告（TURN 停用）；URL 有值而帳密不全、或 URL 缺少 `turn:`／`turns:` scheme 時啟動失敗並指出變數名稱。Web VNC 工作階段直接走傳統 WebSocket：瀏覽器不送 `?webrtc=1`、不建立 VNC 媒體或 signaling，也不因 ICE 回退重握 RFB；伺服端並對已存或舊客戶端帶 `webrtc=1` 的 VNC upgrade 做協定級 gate（忽略該參數、signaling 拒絕），既有 traditional-first-frame 取消機制保留給 RDP。底層 VNC／H.264 實驗支援（proto-vnc 媒體通道、MaxFS 釘選決定）保留，不改全站 WebRTC 開關，也不影響 RDP WebRTC 或 SSH／Telnet。

TURN relay 預設不啟動。若要使用內附的 coturn 服務，請以 `docker/turnserver.conf` 為範本建立自己的設定，先更換範例帳密，再將設定放在主機 `/etc/cracamole/turnserver.conf`（或用 `CRACAMOLE_TURN_CONFIG` 指定其他路徑），啟動 Compose 時加上 `--profile turn`。

### 硬體編碼（VA-API，僅 Linux）

RDP／VNC 的 H.264 媒體路徑（WebRTC）在執行期自動選擇編碼器。工廠是延遲且非阻塞的：只檢查幾何閘門、查詢每程序探測快取、配置一個隔離 worker thread 並回傳 proxy；驅動交握、編碼器建構、每一次 FFI 編碼與拆解（Drop）全部在該 worker 上執行，驅動狀態（fd、display、context、surfaces）從頭到尾不離開 worker，session task 永不同步等待驅動，且 RDP 媒體等待可被 session 取消中斷（不會硬等編碼預算結束）。探測在首幀觸發，**逐一驗證每個候選 DRM 節點的完整編碼能力**：分別實際載入 libva 核心（`libva.so.2`）與 DRM 後端（`libva-drm.so.2`）、開啟節點、初始化驅動、查詢能力（緩衝區大小由標準 `vaMaxNumProfiles`／`vaMaxNumEntrypoints` 配置契約決定）、建構編碼器、試編一幀，並以軟體解碼驗證（Annex-B 結構、SPS 接收端封包、尺寸、亮度極性）；第一個全數通過的節點連同其開啟模式（read-write／read-only）綁定進快取，之後的連線只重開該節點、不再列舉——「初始化成功但不能編碼」的節點（如 decode-only 裝置）會被跳過，不會掩蓋後方可編碼的節點，也不會把失敗快取成永久軟體。任何一步失敗（未安裝 libva、無 GPU、權限不足、不支援的尺寸、初始化或編碼失敗、驅動掛住）都在有界預算內回退內建 OpenH264 軟體編碼器：首幀單一啟動預算 3 秒（涵蓋探測＋建構＋首幀），後續幀每幀 2 秒；逾時或錯誤時，同一幀以軟體 IDR 重試交付，且該連線終身軟體。探測結果每程序快取一次（失敗也快取，之後的連線直接軟體、不再 spawn worker）。

- **零新增強制依賴**：單一執行檔軟體預設部署不變——libva 以執行期 `dlopen` 載入，binary 不連結它；沒有 libva 的主機直接軟體編碼，行為與先前版本相同。
- **啟用硬體編碼（選配）**：主機需 `libva.so.2`（如 `libva2`）與 `libva-drm.so.2`（如 `libva-drm2`；標準 Linux 上 `vaGetDisplayDRM` 位於後者，兩者分別載入並各自持有 handle）＋支援 H.264 slice-level 編碼的驅動（Intel：`intel-media-va-driver` 或 `i965-va-driver`；AMD：amdgpu VA-API）＋程序可開啟 `/dev/dri/renderD*`（一般需加入 `render` 群組）。Profile 僅接受 constrained-baseline／baseline（與 WebRTC 協商的 `42e01f` 一致）；只提供 Main/High 的驅動會拒絕並回退軟體，不會輸出無法協商的串流。首幀實際輸出的 SPS 亦經接收端封包驗證（profile_idc=66、level_idc≤31、constraint flags 落在 Baseline 家族內）才交付。
- **幾何與幀率閘門**：硬體路徑上限為 H.264 level 3.1 的 MaxFS（3600 macroblocks）：≤720p（1280×720＝3600，恰好邊界）允許；1080p（8160）及以上在 spawn worker 前即拒絕、直接軟體編碼。幀率由既有 ~29.4 fps pacing（`VIDEO_INTERVAL` 34 ms）控制，3600×30＝108000 不超過 MaxMBPS。
- **輸入表面 fourcc**：編碼器輸入表面依 `vaDeriveImage` 回報的 fourcc 驗證後才寫入：I420（三平面 Y/U/V）或 NV12（兩平面 Y＋交錯 UV，U 在前；Intel／AMD 常見內部佈局）皆正確支援；NV21（V 在前交錯）與任何不明 fourcc 一律拒絕並回退軟體，絕不誤寫成 I420 或 NV12。查詢緩衝區大小由標準 `vaMaxNumProfiles`／`vaMaxNumEntrypoints` 配置契約決定（查詢前配置，非寫入後才檢查數量）。
- **Worker 隔離與上限**：每程序最多 4 個硬體編碼 worker thread；掛住的 worker 永久佔用其 slot，額滿時新連線立即軟體編碼——掛住的驅動既不會阻塞任何連線，也不會每 session／resize 無限開執行緒。
- **Docker**：官方 compose 預設不映射 GPU 裝置（軟體編碼）。要啟用需：`--device /dev/dri`（或對應 render node）、映像內安裝 libva 與驅動、容器內非特權使用者具 render 裝置權限。本專案不自動變更部署入口；這屬於部署端決策。
- **授權與安全**：cracamole binary 不連結 libva（執行期 dlopen，無連結層授權問題）；libva（MIT/X11）與各家驅動（Intel／MIT、AMD 等）為主機端元件，其授權與更新由主機管理員負責。dlopen 遵循標準動態載入器語義；GPU 裝置僅用於 H.264 編碼，無其他裝置存取。
- **強制軟體**：`CRACAMOLE_FORCE_SOFTWARE_VIDEO=1`（或 `true`／`yes`／`on`）跳過探測直接用軟體編碼器。
- **不宣稱**：僅 Linux VA-API；NVENC、macOS VideoToolbox、Windows 不支援（非 Linux 平台恆為軟體編碼）。Mock 驅動測試（雙 SO 符號歸屬、初始化／編碼／清理三種掛住注入的有界回退、worker 上限額滿、首幀 SPS 驗證）已於本機全數通過；無 GPU 的環境無法完成真實串流驗收，驗收指令見派工回報與本機 `docs/HW-ENCODE-DESIGN.md`。

## Windows 桌面版

`desktop-gpui/` 是以 GPUI 實作的 Windows 原生介面（預設），含群組、搜尋與快速連線、匯入／匯出、SSH／RDP 信任管理與四協定工作階段。它是獨立的 Cargo workspace，重用 `cracamole-store` 與 `cracamole-desktop` 的連線庫與驅動。Win32 版（`cracamole-desktop-win32`）保留為備援。

```powershell
.\scripts\run_desktop.ps1            # 預設 GPUI 版（隱藏輸入密碼）
.\scripts\run_desktop.ps1 -Release
.\scripts\run_desktop.ps1 -Legacy    # Win32 備援版
```

- 環境變數：`CRACAMOLE_ADMIN_USERNAME`／`CRACAMOLE_ADMIN_PASSWORD`（≥12 字元）、`CRACAMOLE_DESKTOP_DATA_DIR`、`CRACAMOLE_DESKTOP_SESSION_MAX_SECS`（1–28800，預設 8 小時，無效值會報錯退出）。
- 桌面資料存於 `%LOCALAPPDATA%\cracamole-desktop`，**不可與 Web 的 `CRACAMOLE_DATA_DIR` 設為同一目錄**，也不會自動遷移 Web 連線。
- 測試：`cd desktop-gpui; cargo test`（設 `RUST_MIN_STACK=536870912`）。
- **遠端輸入**：支援按鍵按住／放開、Shift／Ctrl／Alt 組合、F1–F12、Insert、滾輪、Ctrl+Alt+Del 按鈕與輸入法組字文字。Win 鍵不轉送，Alt+F4 保留給本機視窗。
- **相較 Win32 版仍缺**：「上一個連線／最近連線」快速切換；左右修飾鍵不區分。
- **驗收狀態**：自動化測試涵蓋本機 Telnet／SSH／RDP fixture 與最小 RFB 伺服器；實機可見畫面、實體輸入、輸入法、高 DPI 與真實 Windows／xrdp 服務**尚待驗收**。
- 設計準則詳見 [`web/GUIDELINES.md`](web/GUIDELINES.md) §5.1、§11、§12。

## 安全邊界

1. **驗證與 Session**：密碼由環境變數提供、無預設值、至少 12 字元；Argon2id 雜湊（併發受限）；登入依 IP 限流（60 秒 10 次，超限 `429`）；Cookie 為 `HttpOnly; SameSite=Strict`、8 小時、存於記憶體；狀態變更 API 與 WebSocket 升級強制同源檢查；登出、到期或收到 `SIGTERM`／`SIGINT` 時立即中止該 Session 的所有 tunnel 與探測。
2. **主機身分**：SSH 嚴格比對 `known_hosts`（含 `@revoked`），首次連線先阻擋並顯示 SHA-256 指紋供核對，**絕不靜默降級為不驗證**；RDP 預設驗證憑證鏈，自簽憑證可核對後釘選指紋。探測全系統最多 4 併發、10 秒逾時，且不傳送登入帳密。
3. **資源預算**：RDP 桌面單邊上限 4096px；VNC 單邊上限 5120px 且總像素上限 2^24（原生 5K 5120×2880 含旋轉；5120×4792 這類非標準超長桌面仍明確拒絕），全程序圖形記憶體分別為 512 MiB／256 MiB（5K 工作階段每席 112.5 MiB，預算內最多兩席並行）；VNC 有解壓縮上限，且設了帳密卻只提供「無驗證」時拒絕連線。剪貼簿每連線最多 4 條串流、256 KiB；SSH／Telnet 貼上會過濾 `ESC` 與危險控制字元。
4. **機密保存（重要）**：連線設定以原子替換寫入 `/data/connections.json`（目錄 `0700`、檔案 `0600`）。**密碼、私鑰、密語目前以明文保存，尚未實作靜態加密**，請保護 Docker volume、備份與 `.env`。HTTP API 只回傳 `configured_secrets` 清單，不回傳機密原文。
5. **VNC／ARD 只加密登入憑證，畫面與輸入不加密**，請在受信任網路、VPN 或 SSH 通道內使用。

## 測試與驗證

```sh
# Rust
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked

# 前端（對比度、語法、斷線原因分類，無須 Docker）
node --test tests/e2e/contrast.test.js tests/e2e/syntax.test.js tests/e2e/reasons.test.js

# 完整瀏覽器 E2E（SSH / Telnet / RDP 測試容器 + Playwright）
docker compose -p cracamole-e2e -f docker/compose.e2e.yml up -d --build --wait
cd tests/e2e && npm ci && npx playwright install chromium && npm test
docker compose -p cracamole-e2e -f docker/compose.e2e.yml down -v
```

- 使用遠端 Docker 主機：`scripts/e2e_remote.sh user@docker-host`；RDP 快速迴圈 `scripts/rdp_dev.sh`；VNC 互通 `scripts/vnc_dev.sh`；文字編碼 `scripts/text_dev.sh`。
- 部分整合測試需要 `ssh-keygen`、`sh` 或 CJK 字型，缺少時會自動跳過；檢視結果請區分「通過」與「略過」。
- 相容性：`web/vendor/` 為唯讀的上游 `guacamole-common-js`（`python scripts/vendor_guacamole.py` 重建）；C 版 guacd 參數差分測試見 `tests/oracle/`；模糊測試見 [`fuzz/`](fuzz/README.md)。
- **VNC**：ARD 驗證以獨立實作向量與模擬伺服器交叉核對，**尚未在真實 macOS 驗證**；VNC 密碼、ZRLE 與縮放已對真實 TigerVNC 驗證；Tight 編碼（Fill／Basic（含 Palette／Gradient 過濾器）／JPEG）依 Tight 規格 §1.7.6.7 實作並經 mock 伺服器完整管線單元測試，**實機互通尚未驗證**。連 Mac 需開啟「系統設定 > 一般 > 共享 > 螢幕共享」，中文剪貼簿請將「剪貼簿文字編碼」設為 UTF-8。
- **文字編碼**：SSH／Telnet 預設 UTF-8，舊系統可手動選 Big5、GBK、Shift_JIS 等，不自動猜測；RDP 使用 Unicode，不受此設定影響。複雜文字塑形、雙向文字與實機 IME 尚未完整驗收。

## 範圍與路線

| 類別 | 已實作 | 尚未納入 |
|---|---|---|
| 協定 | SSH、Telnet、RDP（NLA/TLS、動態縮放）、VNC（ARD、Tight/ZRLE/Hextile/CopyRect/Raw、客戶端縮放：適合視窗／原始大小） | VNC 遠端游標、Kubernetes、Serial、SFTP、RDP 音訊／磁碟機／RemoteApp |
| 管理 | 單一管理員、限流、同源檢查、受信任代理 | 多使用者、RBAC、OIDC／LDAP、靜態加密 |
| 介面 | 亮暗主題、最大化畫面、桌面適合視窗／原始大小切換、覆蓋式連線庫、群組與常駐狀態、行動端輔助鍵 | 多分頁工作階段、錄影回放、共享連線 |

## 致敬與授權

`cracamole` 深受 **Apache Guacamole™** 啟發，並於 `web/vendor/` 沿用其 `guacamole-common-js`（Apache-2.0，保留 [`LICENSE`](web/vendor/LICENSE) 與 [`NOTICE`](web/vendor/NOTICE)）。本專案並非要取代大型多租戶部署，而是提供零 Java、零外部資料庫的輕量單一執行檔方案。

- 本專案程式碼採用 [Apache License 2.0](LICENSE)；第三方組件（`guacamole-common-js`、`crates/guac-terminal/assets/fonts/` 的 DejaVu 字型）依其原授權保留。
- Apache Guacamole 與 Apache 標誌為 Apache Software Foundation 的商標，本專案與其無隸屬或官方背書關係。
- 如發現版權或授權疑慮，請透過 GitHub Issues 聯繫，將盡快核實處理。
