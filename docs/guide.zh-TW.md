# Insights Bot 設定與使用指南

[專案首頁](../README.zh-TW.md) · [English](guide.md) · [環境變數範例](../.env.example)

## 在群組中開始使用

1. 讓機器人能讀取群組的一般訊息，並將它設為管理員，才能調整回顧設定。若要自動釘選回顧，請一併授予釘選訊息的權限。
2. 在群組輸入 `/configure_recap`。管理員可啟用或停用回顧並設定群組語言，只有群主能選擇回顧傳送到哪裡、每天產生幾次，以及是否釘選。請告知成員機器人會儲存哪些資料，以及哪些模型服務商可能收到訊息內容。
3. 輸入 `/recap`，選擇最近 1、2、4、6、12 或 24 小時。所選時段內至少要有 6 則訊息符合收錄條件。回顧分為摘要、詳細內容和模型資訊，各區均可展開或收合。

| 用途 | 指令 |
| --- | --- |
| 啟動機器人或顯示說明 | `/start` 或 `/help` |
| 變更群組語言 | `/configure_recap` |
| 以私訊接收自動回顧 | 先私訊機器人並輸入 `/start`，再到群組輸入 `/subscribe_recap`。若要退訂，請在群組輸入 `/unsubscribe_recap`。 |
| 整理轉傳訊息 | 在私訊中輸入 `/recap_forwarded_start`，轉傳訊息後輸入 `/recap_forwarded`。回顧會採用你的語言，與原訊息作者的語言無關。 |
| 放棄這批轉傳訊息 | `/cancel` |

### 自動回顧

公開模式會將回顧傳到群組，並私訊符合條件的訂閱者。若選擇只傳給訂閱者，群組就不會收到回顧。每次傳送私訊前，機器人會確認收件人仍在群組內。若無法確認，就會略過該則私訊。若無法更新訂閱者名單，私訊可能不會送出。在公開模式下，機器人仍可在有權發文的群組張貼回顧。

| 每日次數 | 傳送時間 | 每次回顧的時段 |
| --- | --- | --- |
| 2 次 | 08:00、20:00 | 最近 12 小時 |
| 3 次 | 00:00、08:00、16:00 | 最近 8 小時 |
| 4 次（預設） | 02:00、08:00、14:00、20:00 | 最近 6 小時 |

`TIMEZONE_SHIFT_SECONDS` 是相對於 UTC 的固定時差，單位為秒，預設為 `0`。臺灣請設為 `28800`。提示詞中的年份也採用這個時差。自動回顧會整理整個時段的訊息，至少需要 6 則符合條件的訊息，每秒最多傳送 5 次。

在群組中公開產生手動回顧時，間隔取群組設定與 `HARD_LIMIT_MANUAL_RECAP_RATE_PER_SECONDS` 兩者中較長的時間。後者以秒為單位，預設為零，負數或無效值也視為零。

### 沿用回顧與切換語言

手動回顧可以沿用先前同一群組、相同語言且時段重疊的回顧，包含自動回顧。機器人會先整理尚未涵蓋的訊息，再請模型整合結果。即使先前的回顧已涵蓋整個時段，仍會呼叫模型。若整合失敗，機器人會用同一批已核對的訊息重新產生回顧。模型資訊區會顯示沿用的份數與涵蓋範圍。資料量大時，請留意查詢所需的時間。

按下公開回顧的語言按鈕，即可依序檢視可用的英文、正體中文和簡體中文版本。只有按下按鈕的人會看到譯文，群組中的原文保持不變。每次切換只會讀取該則訊息已儲存的譯文，不會再呼叫模型。私訊和轉傳回顧保留原來的語言。

設定 `CHECK_MODEL` 後才會啟用翻譯。機器人會同時產生另外兩種語言的譯文，並逐一校對草稿。未通過校對的譯文不會顯示。為了讓各段譯文與原文對齊，機器人可能會縮短過長的譯文。若無法對齊或儲存譯文，就只傳送原文，不顯示語言按鈕。含格式訊息會在 30,000 個 UTF-8 位元組處分段，純文字每則上限為 4,096 個 UTF-16 編碼單元。

## 設定服務

[設定範例](../.env.example)中的各項設定都已註解。請透過部署環境提供機密資料。既有的環境變數優先於設定檔。執行檔也會在上層目錄以及執行檔所在目錄尋找 `.env`。測試時請與正式設定分開。

### 必要設定與資料儲存

| 設定 | 填寫方式 |
| --- | --- |
| `TELEGRAM_BOT_TOKEN` | 填入這個機器人的權杖。同一組權杖只讓一個執行個體接收更新。 |
| `OPENAI_API_SECRET` | 模型服務的 API 金鑰。只有在未設定 `OPENAI_API_SECRET` 時，才會讀取 `OPENAI_API_KEY`。若前者已設定卻留白，服務會啟動失敗。 |
| `DATABASE_URL` 或 `DB_CONNECTION_STR` | 填入以 `postgres://` 或 `postgresql://` 開頭的連線網址，並指定已存在的 PostgreSQL 資料庫。若 `DATABASE_URL` 非空白，機器人會優先採用該值。請核對部署平台自動提供的設定。 |
| `REDIS_HOST`、`REDIS_PORT` | 主機名稱預設為 `localhost`。連接埠必填，範圍為 1 至 65535。使用容器時請明確設定兩者。 |

若要在空白 PostgreSQL 資料庫中建立資料表，請在首次啟動時設定 `IB_ALLOW_EMPTY_DATABASE=1`，建表後移除此設定。機器人會在寫入前檢查資料表結構。聊天記錄的識別碼必須是 UUID，必要的資料表也必須位於同一個 schema。`search_path` 最多只能指定一次，且不得留白。若連線網址含有不支援的參數，例如 `connect_timeout`，服務會啟動失敗。

本機測試可用 `SQLITE_PATH` 指定檔案，前提是兩個 PostgreSQL 設定都未指定。SQLite 沒有預設檔案，PostgreSQL 連線失敗時也不會自動改用 SQLite。

Redis 儲存排程、按鈕操作資料、轉傳批次、使用頻率限制與存取權限狀態。`REDIS_DB` 預設為 `0`。可視需要設定 `REDIS_USERNAME` 與 `REDIS_PASSWORD`。`REDIS_TLS_ENABLED` 預設關閉。程式接受 `REDIS_CLIENT_CACHE_ENABLED` 這項設定，但不會啟用用戶端快取。

### Telegram 與健康檢查

- `TELEGRAM_BOT_API_ENDPOINT` 預設為 `https://api.telegram.org`，也用於下載檔案。網址可含路徑字首，請省略查詢字串和片段。端點須能直接接受請求，不可要求重新導向。
- 若要使用長輪詢，請勿設定 `TELEGRAM_BOT_WEBHOOK_URL`。若要使用 webhook，請填入公開的 HTTPS 基底網址，不含權杖、查詢字串或片段。機器人會先在本機監聽，再自行附加權杖並註冊。反向代理須轉送完整路徑和 `X-Telegram-Bot-Api-Secret-Token` 標頭。**請勿讓代理伺服器記錄這兩項資料。**
- `TELEGRAM_BOT_WEBHOOK_PORT` 預設為 `7071`，`HEALTH_HTTP_PORT` 預設為 `7069`。請在 1 至 65535 之間選擇不同的連接埠。即使使用輪詢，無效的 webhook 連接埠也會使啟動失敗。
- Telegram 授權、排程輪詢和自動回顧三者都就緒後，`GET /health` 才會回傳 HTTP 200，在此之前會回傳 503。這些狀態只反映啟動情形，請另行確認訊息能否送達及背景工作是否正常。

同一筆 webhook 更新若同時送達多次，會共用同一個處理結果。機器人最多保留 16,384 筆成功處理的更新識別碼，每筆最長保留 24 小時。若回傳 503，Telegram 可以重送。重新啟動會清除這份記錄。關閉服務時請預留時間，讓機器人處理完已接收的更新和背景工作。關閉後仍會保留 webhook 註冊。以輪詢模式啟動時，機器人會移除 webhook，並保留待處理的更新。

### 模型、提示詞與語言

`OPENAI_API_HOST` 預設為 `https://api.openai.com`。使用遠端閘道時請明列 `https://`。若只填主機名稱，機器人會使用 HTTP。程式會保留指定的連接埠，捨棄路徑、查詢字串和片段，並拒絕含有帳密的網址。閘道必須支援 `/v1/chat/completions` 的串流回應。HTTP 用戶端不會自動重新導向或重送請求。應用程式重試或改用備援模型時，可能產生額外費用。

| 用途 | 主要設定 | 預設值 | 備援清單 |
| --- | --- | --- | --- |
| 詳細回顧 | `OPENAI_API_MODEL_NAME` | `gpt-3.5-turbo` | `OPENAI_API_MODEL_NAME_backup` |
| 摘要 | `SARCASTIC_CONDENSED_MODEL_NAME` | 詳細回顧模型 | `SARCASTIC_CONDENSED_MODEL_NAME_backup` |
| 格式檢查與譯文審查 | `CHECK_MODEL` | 關閉 | `CHECK_MODEL_backup` |
| 翻譯 | `RECAP_TRANSLATION_MODEL_NAME` | `gemini-3.5-flash-lite` | `RECAP_TRANSLATION_MODEL_NAME_backup` |
| 媒體 | `MEDIA_UNDERSTANDING_MODEL_NAME` | 詳細回顧模型 | `MEDIA_UNDERSTANDING_MODEL_NAME_backup` |

備援清單預設為空白。請保留變數名稱的小寫字尾 `_backup`，並以逗號分隔模型名稱。程式會依序嘗試，略過重複名稱和主要模型。指定主要檢查模型後，備援檢查模型才會生效。翻譯請求合計每秒最多 4 次。每次嘗試產生譯文的時限為 90 秒，檢查譯文的時限為 10 分鐘。若需多次嘗試，回顧可能會延後送達。

- `OPENAI_API_TOKEN_LIMIT` 預設為 4096。`OPENAI_API_CHAT_HISTORIES_RECAP_TOKEN_LIMIT` 是預留額度，預設為 2000，必須小於總額。
- `SARCASTIC_CONDENSED_SYSTEM_PROMPT` 和 `SARCASTIC_CONDENSED_USER_PROMPT` 可取代內建的摘要提示詞。啟動時會驗證使用者提示詞範本，支援 `{{ .ChatHistory }}`、`{{ .Language }}`、`printf` 和註解。
- 若閘道支援網頁查核，`RECAP_FACT_CHECK_ENABLED` 會讓機器人在提示詞中要求查核事實。`CHAT_HISTORIES_RECAP_REUSE_ENABLED` 控制手動回顧是否沿用先前的結果。兩者預設開啟。若要關閉，請設為 `0` 或 `false`，前後空白和大小寫不影響判斷。若選項預設關閉，只有填入 `1` 或小寫的 `true` 才能啟用。
- `INSIGHTS_LANG` 只設定啟動語系，預設為 `en`，另接受 `zh-TW`、`zh-CN`、`zh-Hant` 和 `zh-Hans`。群組和傳送者的語言設定仍然有效。`LOCALES_DIR` 預設為 `./locales`，容器映像檔內為 `/app/locales`。可用 `en.yaml`、`zh-TW.yaml` 或 `zh-CN.yaml` 逐項覆寫內建文字。覆寫檔格式有誤會使啟動失敗。程式會略過副檔名為 `.yml` 的檔案。

## 隱私與資料保存

### 媒體處理

`MEDIA_UNDERSTANDING_ENABLED` 預設關閉。關閉時，已啟用回顧的群組仍會記錄媒體說明文字，並略過純媒體訊息。啟用後，機器人可下載檔案或縮圖，也會查詢自訂表情符號。媒體模型及其備援模型可能收到圖片、貼圖、表情符號、音訊、影片、GIF、PDF、從文件擷取的文字，以及檔名或表情符號提示。檢查模型也可能收到圖片和描述草稿。產生的描述會存入聊天記錄。

| 限制 | 預設值 | 適用範圍 |
| --- | --- | --- |
| `MEDIA_UNDERSTANDING_MAX_FILE_MB` | 10 MiB | 每次下載，最高 20 MiB |
| `MEDIA_UNDERSTANDING_MAX_VOICE_SECONDS` | 300 | 語音訊息與音訊檔案的秒數 |
| `MEDIA_UNDERSTANDING_MAX_VIDEO_SECONDS` | 180 | 影片、圓形影片訊息與 GIF 的秒數 |

請填入正整數。無效值、零或負數都會套用預設值。`CHAT_HISTORIES_SUMMARIZATION_LANGUAGE` 指定媒體描述與審查的語言，預設為 `Simplified Chinese`，與群組回顧的語言設定分開。

機器人會依 GIF 第一幀的尺寸與畫素，決定傳送原動畫或轉成 PNG 交給模型。畫布上未覆蓋的區域不列入透明度判斷。若 Telegram 傳來的是 MP4，第一次請求會包含完整影片。時間等重要資訊請對照原始內容確認。

Redis 依聊天室分別快取媒體描述。一般描述保留 14 天，貼圖、自訂表情符號與 GIF 保留 180 天。若處理暫時失敗，或改用縮圖產生暫用描述，快取只保留 30 分鐘。引用訊息和私訊轉傳批次可以使用既有快取，不會啟動新的媒體描述工作。

### 編輯與刪除檢查

訊息經過編輯後，機器人會更新原文與回覆中的引文，私訊轉傳批次也會同步更新。若訊息已無可收錄的內容，機器人會清空已儲存的本文。若機器人已開始產生回顧，這次仍可能引用編輯前的文字。日後不會再沿用這份回顧。

選用的 MTProto 檢查需要 `TELEGRAM_API_ID`（1 至 2,147,483,647）、非空白的 `TELEGRAM_API_HASH`、以正整數機器人識別碼和 `:` 開頭的權杖，以及用來儲存工作階段的 Redis。省略任一項應用程式憑證即可停用這條連線。檢查功能可與輪詢或 webhook 同時運作。

只有 Telegram 明確回報為空的訊息，才會從當次回顧排除。無法判定的訊息會保留。若檢查失敗或逾時（手動回顧為 15 秒，自動回顧為 30 秒），機器人會採用檢查前的訊息快照。**刪除檢查不會清除已儲存的聊天記錄。** 群組升級為超級群組後的 30 天內，機器人不會拿升級前的訊息識別碼查詢新群組。

### 備份與診斷

請一併備份 PostgreSQL 和 Redis。PostgreSQL 儲存聊天記錄、訂閱、回顧紀錄、傳送紀錄、用量，以及 `recap_language_variants` 中已排版的譯文。語言按鈕需要這些譯文才能運作。請一併保留 Redis 中的 MTProto 工作階段、頻道存取雜湊值及其版本標記。若標記遺失或帳號不符尚未排除，刪除檢查功能可能會停用。備份也應視為機密資料妥善保護。

`LOG_LEVEL` 預設為 `info`。程式會將執行紀錄寫入標準輸出，也可透過 `LOG_FILE_PATH` 將紀錄附加到指定檔案。處理真實對話時，請勿啟用 `OPENAI_VERBOSE_PAYLOAD_LOGS`。這個選項可能會記錄提示詞、模型回應及未通過檢查的內容。

## 建置與隔離測試

請使用 Rust 1.99.1 和專案隨附的相依版本鎖定檔，在儲存庫根目錄執行下列指令。

```powershell
cargo build --locked
cargo fmt --check
cargo clippy --locked --all-targets --all-features -- -D warnings
```

### 指定範圍的整合測試

請備妥 PowerShell 7、Docker、`postgres:16-alpine` 與 `redis:7` 映像檔。預留本機回送介面的連接埠 55432 和 56379，確認沒有其他測試使用 `ib-port-pg` 或 `ib-port-redis`。腳本會設定測試憑證，要求服務可連線，並在執行 `stop` 時移除測試容器和磁碟區。每組容器同一時間只執行一輪測試。

```powershell
function Invoke-FixtureCheck {
    pwsh -NoProfile -File scripts/parity-test.ps1 @args
    if ($LASTEXITCODE -ne 0) { throw "Fixture check failed ($LASTEXITCODE)" }
}

Invoke-FixtureCheck start
try {
    for ($attempt = 1; $attempt -le 30; $attempt++) {
        pwsh -NoProfile -File scripts/parity-test.ps1 inspect
        if ($LASTEXITCODE -eq 0) { break }
        if ($attempt -eq 30) { throw "Services unavailable" }
        Start-Sleep -Seconds 1
    }
    Invoke-FixtureCheck test -Options '--test config_tests --test command_menu_tests --test telegram_listener_tests --test postgres_startup_tests --test redis_history_edits_tests'
} finally {
    Invoke-FixtureCheck stop
}
```

### 容器檢查

請另在本機備妥 `python:3.13-alpine` 映像檔。腳本會建立不對外開放連接埠的內部網路，使用模擬的 Telegram 和模型 API，以及測試專用的資料庫和 Redis。腳本會檢查 webhook 授權、訊息編輯、手動與自動回顧、語言按鈕及重新啟動後的行為。完成後腳本會移除自行建立的資源。

```powershell
docker build -t ib-port-rust:local .
if ($LASTEXITCODE -ne 0) { throw "Image build failed" }
pwsh -NoProfile -File scripts/parity-container.ps1 -Image ib-port-rust:local
if ($LASTEXITCODE -ne 0) { throw "Container check failed" }
```

實際連線測試請使用專用的測試機器人與虛構訊息。若設定 `AUTO_RECAP_TEST_ENABLED=1` 並指定非零的 `AUTO_RECAP_TEST_CHAT_ID`，啟動時會額外觸發一次自動回顧。測試後請移除這兩項設定。`OPENAI_FORCE_CHECK_MODEL_FAILURE` 和 `OPENAI_FORCE_CONDENSED_PRIMARY_FAILURE_FOR_TEST` 僅供隔離環境模擬失敗情境。
