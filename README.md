# 馭笈 · yu4ji

**一個給「裝不了開發環境的電腦」用的 AI 編程助手。單一 exe（約 7 MB），免安裝、免 Node、免 Python、免 Docker。**

[English](README.en.md) · 繁體中文

下載 zip → 解壓 → 雙擊 exe → 填入 API Key → 開始用。

![示範](docs/demo.gif)

## 直接說明

**你跟它說想做什麼，它會自己讀寫檔案、執行命令、看錯誤訊息、再修正——不是只會聊天的 AI，是真的會動手做事的助教。**

「馭」是駕馭，「笈」是書箱——把模型與工具收進一只可攜的箱子裡，讓它聽話地幹活。

## 30 秒看懂

> **你**：幫我寫一個 Arduino 程式，讓 LED 每秒閃一次
>
> **馭笈**：
> 1. `[工具] write_file` → 建立 `Blink.ino`
> 2. `[工具] bash` → `arduino-cli compile` → 錯誤：少了一個分號
> 3. `[工具] edit_file` → 補上分號
> 4. `[工具] bash` → 編譯成功
> 5. **模型**：完成了，並說明程式怎麼運作

畫面就是一個視窗：中間是對話，可以看到它每一步用了哪個工具、結果如何。畫面下方是輸入框，上方是後端、教學模式、思考等開關。

## 它解決什麼問題？

| 一般電腦上的狀況 | 馭笈的做法 |
|---|---|
| 某些學校機房或許不能裝 VS Code、Python、Docker | **一個 exe 解壓就能跑**，不用安裝 |
| 沒有管理員權限 | 不需要 |
| AI 只能聊天，不能改你的檔案 | 它**直接讀寫你的工作資料夾**、執行命令、自己修錯 |
| 怕 AI 亂刪東西 | 高風險操作（刪除、燒錄、symlink…）要**你親手按確認**才會執行 |
| 老師怕學生用 AI 抄作業 | **教學模式**（講解／提示／答案）＋提示次數統計＋匯出報告 |

## 給誰用

- **學生**：在學校電腦上寫程式、做 Arduino／ESP32 專題——用中文說需求，它動手做，出錯自己修。
- **老師**：切到「提示」或「講解」模式，AI 就不直接給程式碼而是引導學生；匯出報告能看到學生用了幾次提示、清空過幾次。
- **任何在受控電腦上想用 AI 的人**：不用裝環境，解壓即用。

**不適合**：已經裝好 VS Code 的開發者——直接用 Cline 更強。

## 和類似工具比較

|         | 馭笈              | Cline          | OpenHands | Aider        |
| ------- | --------------- | -------------- | --------- | ------------ |
| 安裝方式    | **解壓即用**        | VS Code + Node | Docker    | Python + pip |
| 需要管理員權限 | ❌ 不需要           | 要裝 VS Code     | 要裝 Docker | 要裝 Python    |
| 執行檔大小   | **7 MB**        | ~200 MB        | ~2 GB 映像  | 視依賴          |
| 多後端切換   | ✅ 改一行 config    | 限支援的           | 限支援的      | 限支援的         |
| 沙箱隔離    | ✅ Podman / 本機可切 | ❌              | ✅         | ❌            |
| MCP 支援  | ✅               | ✅              | ✅         | 部分           |

## 快速開始（3 步）

1. 到 [Releases](https://github.com/qbz6282-hub/rust-harness/releases) 下載：
   - `coding_tools-vX.Y.Z-windows-x64.zip`（**一般版**，3 MB）
   - `coding_tools-vX.Y.Z-windows-x64-full.zip`（**完整版**，66 MB，含可攜 Git Bash 與 arduino-cli）
2. 解壓到任意資料夾
3. 打開 `config.json` 填入 `api_key`（或把 `backend` 設成 `generic:ollama` 用本機 Ollama），雙擊 `coding_tools.exe`

> 完整版解壓後自帶可攜 Git Bash 與 arduino-cli，連 Git 都不用另外裝。

## 核心特性

- **所有後端都是通用後端**：只要在 `config.json` 的 `providers` 填 `base_url` + `api_key` + `model`，OpenRouter、Ollama、LM Studio、Groq、Together、DeepSeek、Coarena… 全部走同一條 OpenAI 相容路徑（DeepSeek 官方會自動多帶兩個服務端工具與日期提醒）
- **多模態**：Ctrl+V 直接貼上截圖、拖放圖片、系統原生選檔，圖片以 OpenAI 多模態格式送出
- **七大原子工具**：`bash`、`read_file`、`write_file`、`edit_file`、`update_memory`、`web_search`、`fetch_url`，模型可自主呼叫並依錯誤回饋進行多輪自我修正（上限 6 步）
- **流式輸出**：模型邊生成邊顯示；運行中可隨時按「機關停擺」停止並保留已生成的部分
- **思考模式**：`auto`／`on`／`off` 三態，可顯示或隱藏模型的思維鏈（`show_thinking`）
- **教學防護**：狀態雜湊偵測（重複動作／錯誤兩次即中斷並切換提示模式）、高風險操作人工確認（刪除、燒錄、編碼繞過、symlink）
- **自我驗證**：系統提示詞要求模型在寫完／改完程式後主動執行並觀察終端錯誤，有錯自己修（GUI 與 CLI 都帶）
- **匯出報告**：含本輪提示次數、累計提示次數、重置紀錄（清空對話不歸零）
- **超窗自動降預算重試**：後端回「超過上下文窗口」類錯誤時，自動把 `context_budget_chars` 砍半重送（最多 4 次、下限 400 字元）
- **429 限流自動退避重試**：遇到 HTTP 429 會照回應的 `Retry-After`（或 body 裡的秒數）等一下再重送，最多 2 次，GUI／CLI 都有；等待期間按「機關停擺」可立即取消
- **右側錯誤面板**：系統／請求錯誤不再塞進聊天記錄，改收進右上角「⚠ N」小圖標；點開右側面板可看時間、摘要與後端原始錯誤內容，支援複製與清空
- **內嵌工具呼叫補解析**：模型把 `<tool_call>` 寫成正文但後端沒解析出來（常見於 3B 本地模型）時，馭笈會自己解析（支援 JSON 與 XML 格式）並執行
- **CLI 也有狀態雜湊偵測**：同一工具同參數或同一段錯誤重複兩次就中斷並切提示模式（GUI／CLI 共用 `adapter::狀態追蹤`）
- **MCP 客戶端**：讀 `config.json` 的 `mcp_servers` 啟動任意 MCP 伺服器（stdio 傳輸），工具自動以 `mcp__<伺服器>__<工具>` 併入清單；自製約 350 行、不依賴官方 SDK，二進位幾乎不增體積
- **精確編輯**：`edit_file` 用 `old_string` / `new_string` 取代片段，改大檔案不必重寫整份，省 token 且不易改壞未動到的部分
- **上下文裁剪**：送出前估算字元量，超出 `context_budget_chars` 就從最舊的「整輪對話」開始丟，避免長對話爆窗（不會拆散 `tool_calls` 與其 `tool` 回覆）
- **歷史變數模式**（`context_mode = "vars"`）：舊輪次打包成具名變數，模型只看名稱＋摘要，需要時用 `read_var`／`search_vars` 展開，可用 `rename_var`／`pin_var`／`name_turn` 管理；GUI「變數」視窗可改名與釘選
- **工具輸出截斷**：單次工具結果超過 `tool_output_chars` 就保留頭 2/3、尾 1/3，防止 `cargo build` 之類的長輸出撐爆上下文
- **MCP 熱載入**：改 `config.json` 的 `mcp_servers` 後，GUI 會關掉舊伺服器、依新設定重啟並更新工具清單，不用重開程式
- **四種執行環境**：WSL+Podman、Windows+Podman、WSL 無容器、Windows 無容器（Git Bash），可在介面一鍵切換，工具描述會同步反映當前環境；四種差異收斂在 `執行環境` trait，加第五種不用改動執行流程
- **三層縱深防禦**：路徑穿越阻斷、高風險指令黑名單、Podman 容器隔離（含 30 秒超時熔斷）
- **依工具意圖動態掛載**：`read_file` 強制唯讀（`:ro`），寫入類工具才開放寫入
- **任意磁碟與目錄**：內建目錄瀏覽器，可切換 C:/D: 等任意磁碟及其子目錄，執行期即時生效
- **腳本走 stdin**：避開 Windows 命令列 32767 字元上限，寫入大檔案不再被截斷
- **跨輪次談資**：以 `<shared_memory>` 標籤注入系統提示詞，支援追加與重寫兩種模式
- **多會話管理**：各自獨立的上下文與談資，可選持久化至 `sessions.json`
- **零拷貝解析**：API 回應以 `Cow<'a, str>` 借用網路緩衝區，無差異時原樣回傳
- **圖形介面**：egui 立即模式 GUI，Tokio 執行時完全封裝於背景執行緒，介面不凍結

## 架構

```
┌──────────────────────────────────────────────┐
│ 第一層  gui.rs   前景 GUI 執行緒（egui）      │
│         ↕ mpsc 雙向通道                       │
│         背景 Tokio 工作執行緒（ai-worker）    │
├──────────────────────────────────────────────┤
│ 第二層  adapter.rs  多後端統一協議適配層      │
│         後端適配器 Trait + 各供應商實作       │
├──────────────────────────────────────────────┤
│ 第三層  main.rs + adapter.rs                 │
│         原子工具 → 容器執事 → 執行環境 trait  │
└──────────────────────────────────────────────┘
```

## 專案結構

```
.
├── src/
│   ├── main.rs       程式入口、資料結構定義、CLI 模式
│   ├── adapter.rs    多後端適配、工具執行、容器執事、安全防線
│   └── gui.rs        egui 圖形介面、背景工作執行緒、會話管理
├── docs/             開發文件（原始說明、分支說明、開發紀錄）
├── archive/          製作歷程存檔（v1~v3 各階段草稿與模型產物，供追溯演進）
├── config.example.json   設定範本（不含金鑰）
├── Cargo.toml
└── README.md
```

> `archive/` 保留各階段草稿（v1 初稿 → v2 沙箱 → v3 適配/介面），僅供了解開發演進，非可執行版本。

## 建置與執行

> 已經下載發行包、沒有要自己編譯的人，直接跳到 [整合版：解壓後怎麼用](#整合版解壓後怎麼用)。

從原始碼建置：

```bash
cargo build --release
cp config.example.json config.json   # 填入 API 金鑰
./target/release/coding_tools              # 圖形介面（Windows 為 coding_tools.exe）
./target/release/coding_tools --cli coarena   # 命令列模式
```

`config.json` 的尋找順序是「執行檔旁 → 當前工作目錄」，所以把 exe 和設定檔放一起就能從任何地方啟動。

### 環境需求

- Rust 1.85+（edition 2024）
- 沙箱（可選）：Podman，或 WSL2 + Podman
- 無沙箱時可切換為本機直接執行（安全性較低，僅建議於受控環境使用）

### 四種執行環境

`config.json` 的 `container` 節點決定環境，介面上亦可直接切換：

| `use_wsl` | `use_podman` | 環境               | 說明                                         |
| --------- | ------------ | ---------------- | ------------------------------------------ |
| `true`    | `true`       | WSL + Podman     | 需先安裝 WSL2 發行版與 podman                      |
| `false`   | `true`       | Windows + Podman | 使用 Windows 版 podman，會自動啟動 `podman machine` |
| `true`    | `false`      | WSL 無容器          | 直接在 WSL 內執行，路徑自動轉為 `/mnt/c/...`            |
| `false`   | `false`      | Windows 無容器      | 需要 bash：內建 `gitbash\` 或系統的 Git for Windows |

工作目錄 `evidence_path` 支援 `C:/xxx`（Windows 寫法）與 `/mnt/c/xxx`（WSL 寫法），程式會依當前環境自動換算，容器內統一是 `/app`。也支援 `%USERPROFILE%`、`$HOME`、`~` 展開，例如預設值 `%USERPROFILE%/coding_tools_workspace`；目錄不存在時會自動建立。

### 發行包差異

| 檔案                                           | 內容                                                              | 解壓後    | 適合誰                        |
| -------------------------------------------- | ----------------------------------------------------------------- | ------ | -------------------------- |
| `coding_tools-vX.Y.Z-windows-x64.zip`（一般版）  | exe + `config.json`                                               | 3.6 MB | 已經有 WSL／Podman／Git Bash 的人 |
| `coding_tools-vX.Y.Z-windows-x64-full.zip`   | 同上 + `podman\` + `gitbash\` + `tools\arduino-cli.exe`            | 66.0 MB | **什麼都不想裝，解壓就能跑**           |

`gitbash\` 是從 Git for Windows 抽出來的最小執行環境（bash + coreutils + msys2 執行庫），已經去掉 git 本體與 ssh，所以只有 32 MB。

### 內建 Git Bash

整合版會**優先**使用 exe 旁的 `gitbash\usr\bin\bash.exe`，不需要安裝 Git for Windows，也不用改任何環境變數——程式啟動 bash 時會自動把它自己的 `usr\bin` 補進 `PATH`（`bash -s` 是非互動模式，不會讀 `/etc/profile`，不補 PATH 的話 `ls`、`cat`、`grep` 全部找不到）。

優先順序：

1. 環境變數 `GIT_BASH`（想用自己裝的 Git 就設這個）
2. exe 旁的 `gitbash\` 或 `git\`
3. 系統的 `C:\Program Files\Git\...`
4. `PATH` 上的 `bash`

> **只有「Windows 無容器」模式會用到它。** 用 Windows + Podman 時，指令是在容器的 Linux 裡執行，跟 `gitbash\` 完全無關。它存在的意義是：當學校電腦沒開虛擬化、`podman machine` 起不來時，還有一個能用的備援模式。

`gitbash\` 內的 bash 與 coreutils 來自 Git for Windows，授權為 GPLv2／GPLv3，原始碼在 <https://github.com/git-for-windows/git>，`gitbash\LICENSE.txt` 保留了授權全文。

### 整合版：解壓後怎麼用

以下命令都在解壓出來的資料夾裡執行（`podman\` 必須跟 `coding_tools.exe` 同層，搬動時要整個資料夾一起搬）。

**1. 填金鑰**：用記事本打開 `config.json`，至少填一個後端的 `api_key`：

```bat
notepad config.json
```

**2. 建立並啟動 podman machine**（只需做一次，會下載 VM 映像，依網速數分鐘）：

```bat
podman\podman.exe machine init
podman\podman.exe machine start
```

> 跳過這步也可以——第一次用到 `bash` 工具時程式會自動做，只是看不到進度，會覺得卡住。  
> 如果 machine 已經存在，`init` 會回 `machine already exists`，直接忽略、接著跑 `start` 就好。

**3. 先拉好沙箱映像**（可選，但強烈建議，不然第一次執行工具會卡在拉取）：

```bat
podman\podman.exe pull docker.io/library/python:3.12-slim
podman\podman.exe pull docker.io/library/rust:1-slim-bookworm
```

**4. 環境自檢**（確認路徑換算、podman 位置、容器能不能跑）：

```bat
coding_tools.exe --cli
```

進入後輸入 `診斷`，看完輸入 `跑路` 離開。正常的話會看到 `模式：Windows + Podman 容器`、`podman 路徑：...\podman\podman.exe`，以及一段 `執行成功 (狀態碼 0)`。

**5. 啟動圖形介面**：直接雙擊 `coding_tools.exe`，或

```bat
coding_tools.exe
```

#### 日常操作

`podman machine` 閒置一段時間會自己停掉，程式下次用到時會自動喚醒（約 10 秒）。想手動控制：

```bat
podman\podman.exe machine list
podman\podman.exe machine start
podman\podman.exe machine stop
```

> 注意：請一律用 `podman\podman.exe` 這種相對路徑。直接打 `podman` 會用到系統 PATH 裡的版本，兩邊的 machine 設定可能不同，症狀會很怪。

VM 映像與 machine 資料放在 `%USERPROFILE%\.local\share\containers\podman\`，佔幾百 MB 到數 GB。要徹底清掉：

```bat
podman\podman.exe machine rm -f podman-machine-default
```

#### 常見錯誤對照

| 訊息                                              | 意思                                 | 怎麼處理                                                                       |
| ----------------------------------------------- | ---------------------------------- | -------------------------------------------------------------------------- |
| `Cannot connect to Podman`                      | machine 沒啟動                        | `podman\podman.exe machine start`                                          |
| `ssh: rejected: connect failed ("open failed")` | machine 顯示執行中，但 VM 內的服務沒起來         | `machine stop` → `machine start`；再不行 `wsl --shutdown`，然後重新 `machine start` |
| `proxyconnect ... connection refused`           | machine 是獨立 VM，連不到 `127.0.0.1` 的代理 | 關掉系統代理，或改用「WSL + Podman」模式                                                 |
| `工作目錄不存在`                                       | `evidence_path` 指向不存在的資料夾          | 介面上方「工作目錄」按鈕重新選，或直接輸入 `C:\`                                                |

想改用自己系統已裝的 Podman，把 `podman\` 資料夾整個刪掉即可——程式找不到可攜版就會退回 PATH 上的 `podman`。

## 設定

複製 `config.example.json` 為 `config.json` 後填入金鑰。`config.json` 已被 `.gitignore` 排除，不會進版控。

### 後端：全部走通用後端

現在沒有專屬後端了：**`providers` 裡的每一個供應商都是同一種通用後端**，只要 `base_url` + `model`（本機服務可不填 `api_key`）。OpenRouter、Ollama、LM Studio、Groq、Together、DeepSeek、Coarena 全部一樣；GUI 的下拉選單就是 `providers` 清單。

DeepSeek 官方（供應商鍵 `deepseek` 或端點含 `api.deepseek.com`）會自動套用專屬行為：`thinking: {type}` 思考參數、每次請求注入當天日期 `latest_reminder`、以及 `deepseek_web_search`／`deepseek_read_url` 兩個服務端工具。

供應商範例：

```json
"providers": {
  "groq": {
    "name": "Groq",
    "base_url": "https://api.groq.com/openai/v1",
    "api_key": "gsk_...",
    "model": "llama-3.3-70b-versatile"
  },
  "ollama": {
    "name": "Ollama",
    "base_url": "http://127.0.0.1:11434/v1",
    "api_key": "",
    "model": "qwen2.5vl:7b"
  }
}
```

用哪一個由 `backend` 決定（`generic:<供應商>`）：

```json
"backend": "generic:ollama"
```

> 舊版的 `"backend": "generic"` + `"generic_provider": "ollama"` 在啟動時會自動合併成  
> `"backend": "generic:ollama"` 並移除 `generic_provider`。GUI 或 CLI 切換後端時也會直接  
> 寫入這個欄位，下次啟動沿用。

> **從舊版升級**：早期 `openrouter`／`ollama`／`lmstudio`／`deepseek`／`coarena` 是獨立後端，各自有頂層設定節點。現在啟動時會自動把它們搬進 `providers`（`host` 會補上 `/v1` 變成 `base_url`），並把 `backend` 改成 `generic:<供應商>`，金鑰與模型都保留。指令 `後端 ollama`、`後端 deepseek`、`後端 coarena` 也還能用，會自動指定供應商。
>
> 代價：Ollama 的原生 `/api/chat` 不再使用（含 `images` 欄位與 `tool_name` 回覆格式），一律走 `/v1` 相容介面。多模態仍可用，只是改用標準的 `image_url`。

## 串流

請求一律以 SSE（`stream: true`）送出，模型的回答會**邊生成邊顯示**：

- GUI：`[思考]` 與 `模型：` 逐字浮現（`show_thinking` 可關掉思考部分）
- CLI：終端機即時印出
- 收到的 `data:` 片段照樣會黏回一整包回應（含工具呼叫的 `arguments` 分片累加），  
  上層的訊息解析與工具執行不必知道自己是不是串流來的
- 後端若無視 `stream` 直接回一整包 JSON（Content-Type 不是 `text/event-stream`），  
  會自動走非串流路徑，不影響相容性

舊的 `stream` 設定已不需要（永遠開啟）。

## 多模態

三種把圖片交給模型的方式，都在圖形介面裡：

| 方式 | 操作                              |
| -- | ------------------------------- |
| 貼上 | 截圖後在輸入框按 `Ctrl+V`（剪貼簿有圖就自動變成附件） |
| 選檔 | 點輸入列右側「圖片」，開系統原生選檔視窗（可多選）       |
| 拖放 | 把圖片檔直接拖進視窗；拖資料夾則是切換工作目錄         |

圖片會以 `data:image/png;base64,...` 內嵌，請求時組成 OpenAI 多模態陣列：

```json
{"role":"user","content":[
  {"type":"text","text":"這張電路圖哪裡接錯？"},
  {"type":"image_url","image_url":{"url":"data:image/png;base64,iVBOR..."}}
]}
```

Ollama 原生 `/api/chat` 不吃這種格式，會自動拆成 `content`（字串）+ `images`（純 base64 陣列）。

幾點限制：

- 單張上限 4 MB，超過會擋下來（多半是整頁截圖，base64 之後會把上下文撐爆）
- 支援 PNG／JPEG／GIF／WebP，靠檔頭判斷而不是副檔名
- 圖片不會寫進 `sessions.json`：一張截圖的 base64 就上 MB，存下去會讓存檔爆掉；重開後圖片消失，但文字脈絡仍在
- 模型本身要看得懂圖（例如 `qwen2.5vl`、`llava`、`gpt-4o` 這類），純文字模型收到圖只會忽略或報錯


## 沙箱映像

`bash` 工具預設依指令猜映像（出現 `cargo`／`rustc` 用 Rust，其餘用 Python）：

```json
"container": {
  "image": "",
  "image_python": "docker.io/library/python:3.12-slim",
  "image_rust": "docker.io/library/rust:1-slim-bookworm"
}
```

猜測天生不可靠——`cargo` 這個字也可能出現在別的地方，而且 Rust 映像沒有 Python、Python 映像沒有 gcc。**同一次任務要混用多種語言時，自己烤一個合一映像**，填進 `image` 就一律用它：

```dockerfile
FROM docker.io/library/rust:1-slim-bookworm
RUN apt-get update && \
    apt-get install -y --no-install-recommends python3 python3-pip python3-pytest && \
    rm -rf /var/lib/apt/lists/*
WORKDIR /app
```

```bash
podman build -t quanji-sandbox:latest -f sandbox.Dockerfile .
```

```json
"container": { "image": "localhost/quanji-sandbox:latest" }
```

代價是映像大不少（Rust 基底約 700 MB，再加 Python 約 150 MB），第一次拉取會久一點；好處是工具鏈齊全，不會再因為「這條指令剛好需要另一個語言」而失敗。

## 桌面整合與 SmartScreen

發行版的 exe 是 **Windows 子系統（GUI）**，雙擊不會跳黑色主控台；圖示與版本資訊嵌在 exe 裡。

- 從終端機加 `--cli` 啟動時會自動接回父主控台，`println!` 照常輸出
- 視窗圖示來自 `assets/icon.png`；檔案圖示來自 `assets/icon.ico`（由 `app.rc` 經 `embed-resource` 嵌入）
- 換圖示：替換 `assets/icon.ico` 與 `assets/icon.png` 後重編

### 為什麼會跳「未知應用，請謹慎使用」

SmartScreen 要**同時**滿足兩個條件才跳：

1. 檔案帶有「來自網路」標記（Mark-of-the-Web）——從瀏覽器下載的 zip 解壓出來的 exe 都有
2. 沒有可信任的簽章，或簽章／檔案沒有累積足夠的下載信譽

自己在本機 `cargo build` 出來的 exe 沒有 MOTW，所以不會跳。

### 解決方式

| 方式 | 成本 | 效果 |
|---|---|---|
| 右鍵 zip → 內容 → 解除封鎖，再解壓 | 免費 | 解出來的檔案不帶 MOTW，不再跳 |
| 使用者點「更多資訊 → 仍要執行」 | 免費 | 每次下載都要點一次 |
| 累積下載量 | 免費 | 信譽慢慢建立 |
| **Azure Trusted Signing（現名 Artifact Signing）** | 約 US$9.99/月 | 微軟 CA 簽章，Windows 認得發行者 |
| OV 程式碼簽章憑證 | 約 US$200–400/年 | 有發行者名稱，信譽需累積 |
| EV 憑證 | 約 US$300–500/年（硬體 token） | SmartScreen 立即信任 |
| 上架 Microsoft Store（MSIX） | 開發者帳號 | 商店簽章，不跳警告 |

**自簽憑證沒用**——SmartScreen 只認受信任根 CA 簽出的憑證。

## 思考模式

讓模型先思考再回答。設定在 `config.json` 頂層，或 GUI 設定列的「思考」下拉、CLI 的 `思考` 指令：

```json
"thinking": "auto"
```

| 值 | 行為 |
|---|---|
| `auto`（預設） | 不送任何參數，沿用後端預設 |
| `on` | 要求模型思考 |
| `off` | 要求模型不要思考 |

各後端的參數不同：

| 後端 | 送的參數 |
|---|---|
| DeepSeek | `thinking: {"type": "enabled"｜"disabled"}`（官方格式） |
| 其他 OpenAI 相容 | 預設 `enable_thinking: true｜false`；欄位名與開關值可用 `thinking_param`、`thinking_on_value`、`thinking_off_value` 覆寫 |

Ollama 的 `/v1/chat/completions` **不收 `think`**（`think` 是原生 `/api/chat` 與 `/v1/responses` 的欄位），只收字串型的 `reasoning_effort`（關＝`"none"`，開＝`"high"` 之類）。Ollama 設定範例：

```json
"thinking_param": "reasoning_effort",
"thinking_on_value": "high",
"thinking_off_value": "none"
```

Ollama 回傳的思考欄位是 `reasoning`（不是 `reasoning_content`），馭笈兩種都認。

思維鏈會以 `[思考]` 顯示在回答之前。不想看的話，GUI 設定列「思考」下拉旁的「顯示」勾選框可以關掉（寫入 `show_thinking`，下一個回覆生效，不影響送給模型的內容）。

> **注意**：DeepSeek 在請求帶 `tools` 時要求歷史輪的 `reasoning_content` 完整回傳，否則回 400。餛笈會把推理存在訊息與 `sessions.json` 裡，下一輪原樣送回；不帶 tools 時後端會忽略它。

## 教學模式

教育場景的開關。預設的 `答案` 就是一般 AI 助手；切到 `提示` 或 `講解` 之後，模型被要求**不直接給程式碼**，而是引導學生自己動手——否則工具只會變成作業加速器。

| 模式 | 行為 | 適合 |
|---|---|---|
| `答案` | 正常回應，直接給解法（預設） | 自己開發、查資料 |
| `提示` | 指出問題方向，不給完整解法 | 學生卡住時用 |
| `講解` | 只講概念與思路，不輸出可貼上的程式碼 | 新概念教學 |

設定方式（三種都可以）：

```json
"teaching_mode": "hint"
```

```bash
# CLI
教學 提示
教學            # 查目前模式
```

GUI 的設定列有「教學」下拉，切換後**下一個請求就生效**（直接重讀 config.json，不等重啟）。

實作在 `寄柬` 的傳輸層：教學提示會併進既有的 system 訊息，GUI／CLI／所有後端一次覆蓋。`答案` 模式完全不注入，行為與原本一致。

### 上下文交給模型管

預設是框架管：超過 `context_budget_chars`（預設 24,000 字元）就丟掉最舊的整輪對話。

改成模型管：

```json
"context_mode": "model"
```

行為差異：

| | `auto`（預設） | `model` |
|---|---|---|
| 裁剪者 | 框架按字元預算丟舊輪次 | **模型自己決定** |
| 對話落地 | 只寫 `sessions.json` | 另外寫 `<工作目錄>/對話/<會話名>.json` |
| 預算 | 24,000 字元 | 放寬四倍（96,000），僅作最後防線 |
| 系統提示 | — | 告知檔案路徑，允許模型改寫 |

模型改寫那個 JSON（保留 `role` / `content` 結構）之後，**下一輪會自動採用**，並在聊天記錄顯示「已採用模型改寫的紀錄（12 → 5 則）」。

**解析失敗一律當作沒改過。** 模型把 JSON 改壞不會讓整場對話消失，只是那次的修改被忽略。

> 圖片不會寫進檔案（一張截圖的 base64 就上 MB），跟 `sessions.json` 的處理一致——重新載入後圖片消失，文字脈絡還在。

### 歷史變數模式（`context_mode = "vars"`）

不想把整份歷史每輪重送時，可以改成「歷史變數」模式：

```json
"context_mode": "vars",
"vars_keep_turns": 2
```

- 每一輪對話（使用者＋助手＋工具呼叫與結果）結束後，會被打包成一個**具名變數**（名稱、一行摘要、字數）
- 送給模型時只保留最近 `vars_keep_turns`（預設 2）輪完整訊息，舊輪次只以「名稱＋摘要＋字數」出現在系統提示詞的【歷史變數】表
- 模型需要細節時自己呼叫工具展開，不必一次塞滿上下文

| 工具 | 作用 |
|---|---|
| `read_var(name)` | 展開某個變數的完整內容（上限 12,000 字） |
| `search_vars(keyword)` | 名稱看不出內容時，用關鍵字搜尋名稱／摘要／內容，回傳前 5 筆與片段 |
| `rename_var(old_name, new_name)` | 改名（中英文、數字、底線、連字號；撞名自動加 `_2`、`_3`） |
| `pin_var(name, pinned)` | 釘選／取消釘選；釘選的變數內容會一直附在系統提示詞（上限約 6,000 字） |
| `name_turn(name, summary)` | 模型在回答前替「本輪」命名與寫摘要；不呼叫就自動命名成 `設{序}處地_{主題}` |

- 使用者可在 GUI 工具列的「**變數**」視窗查看清單、改名、勾選釘選
- 清空對話、切換後端時會一併清空變數；變數會存進 `sessions.json`（`persist_sessions = true` 時）
- 需要「模型自己改整份對話檔」的舊行為時，把 `context_mode` 改回 `"model"`

### 談資落地成檔案

談資除了注入系統提示詞，也會同步寫成檔案，模型可以直接讀：

```
<工作目錄>/談資/<會話名>.md
```

- 每個會話一份，切換會話互不干擾
- **使用者沒命名就自動用天干**：甲、乙、丙…超過十個接 甲2、乙2
|  |  |
| --- | --- |
- 檔名會濾掉 `\ / : * ? " < > |` 等 Windows 不接受的字元，並限長 40 字
- 空談資不建檔；清空後舊檔會自動刪除
- 刪除會話時一併刪掉對應的談資檔

檔案開頭有一段說明，告訴模型這是唯讀的背景脈絡、以 `<shared_memory>` 注入——避免它把這份檔案當成要修改的目標。

#### 兩段式：使用者寫的，模型改不到

檔案分成兩段，各自負責：

```markdown
## 使用者
（使用者透過「談資」彈窗維護，模型不可修改）

## 模型
- 專案用 Rust
- 偏好繁體中文
（模型透過 update_memory 追加）
```

注入系統提示詞時兩段都帶上，但**順序固定：使用者在前、模型在後**——避免模型把自己的話誤當成使用者指令。

模型要記東西時呼叫 `update_memory`：

```json
{"content": "專案用 Rust\n偏好繁體中文"}
```

- 只會追加到「模型」段落，碰不到使用者那段
- 一行一件事，自動加 `- ` 條列
- 上限 4,000 字元，超過從最舊的行開始丟
- `content` 空白會被拒絕，不會寫進空行

這個工具在 CLI 沒有作用（CLI 沒有會話記憶），會回一句明確說明而不是報「未知工具」。

### 狀態雜湊偵測（防原地打轉）

對話中同一個「工具＋參數」出現**第二次**，或同一段**錯誤訊息**出現**第二次**，就判定模型在打轉：

```
[狀態] 偵測到重複的動作（同一工具與參數出現兩次），已中斷重試並強制切換為提示模式
```

- 中斷重試，不再繼續這個工具迴圈
- 強制把教學模式切成「提示」（寫入 config，GUI 下拉同步）
- 門檻是「兩次」——第一次可能是合理重試，第二次就是卡住了

### 匯出報告的累計欄位

「清空對話」只把本輪提示數歸零，**累計與重置紀錄永久保留**，並寫進匯出報告檔頭：

```markdown
- 提示使用次數（本輪）：1
- 累計提示次數：5
- 重置紀錄（共 2 次）：2026-12-17 21:00、2026-12-17 21:30
- 訊息則數：8
```

### 高風險操作人工確認

刪除、燒錄、編碼繞過、symlink 這些操作**不依賴提示詞**——由程式判斷，必須學生親手按下「確認執行」才會執行：

| 類別 | 觸發 |
|---|---|
| 刪除 | `rm`、`rmdir`、`del`、`Remove-Item`、`shred` |
| 燒錄 | `upload`、`avrdude`、`esptool` |
| 編碼繞過 | `base64 -d`、`xxd -r`、`| sh`、`| bash`、`eval` |
| 符號連結 | `ln -s`、`mklink`，或 `write_file`/`edit_file` 的目標（含上層目錄）是 symlink |

- GUI：置中彈窗顯示原因與內容，按「確認執行」或「取消」
- CLI：終端機問 `(y/N)`
- **逾時 120 秒視為拒絕**——寧可擋錯，不可放錯
- 學生取消時工具回傳「[已取消] 學生沒有確認這項高風險操作，未執行」

### 提示計數

引導模式下，輸入列左側會出現「給我提示」按鈕。每按一次計數 +1，並寫進系統提示詞：

| 次數 | 模型被要求 |
|---|---|
| 1–2 次 | 仍以引導為主，不給完整解法 |
| **3 次以上** | 可以給完整解法，但**必須在結尾標註「【已提供完整解法】」** |

那個標記是重點——**不是禁止學生看答案，是讓答案變得有成本**。老師事後掃一眼就知道哪幾題是 AI 解的。

清空會話時計數一併歸零。

### 匯出紀錄

輸入列的「匯出紀錄」按鈕會把整場對話導成 Markdown，存到工作目錄的 `紀錄\` 資料夾：

```markdown
# 會話紀錄：預設會話

- 匯出日期：2026-12-13
- 匯出時間：22:10
- 提示使用次數：2
- 訊息則數：8

## 1. 使用者
怎麼寫迴圈

## 2. 助手
先想想邊界條件…
```

老師要看的不是「答案對不對」，是「過程長什麼樣」——問了幾次、用了幾次提示、有沒有一次貼上整份程式碼。

## Arduino

完整版（`-full.zip`）的 `tools\` 底下附了 `arduino-cli.exe`，模型可以直接編譯與燒錄 Arduino。

```bash
arduino-cli board list                                  # 找埠號與 FQBN
arduino-cli compile --fqbn arduino:avr:uno Blink        # 編譯
arduino-cli upload -p COM3 --fqbn arduino:avr:uno Blink # 燒錄
```

`tools\` 會被自動加進 `PATH`，模型不必寫完整路徑。

### 核心不用另外裝

`arduino-cli` 預設讀 `%LOCALAPPDATA%\Arduino15`，跟 Arduino IDE 是同一個位置。所以只要電腦裝過 Arduino IDE（2.x），AVR 核心就已經在了：

```bash
arduino-cli core list
# ID          Installed Latest Name
# arduino:avr 1.8.8     1.8.8  Arduino AVR Boards
```

沒裝過 IDE 的機器才需要 `arduino-cli core install arduino:avr`（約 245 MB）。

> **燒錄只能用「Windows 無容器」模式。** `upload` 要透過 COM 埠跟板子講話，容器裡得靠 usbipd-win 做 USB 直通，拔插一次就要重綁，不實用。編譯可以在任何模式，燒錄請切到 Git Bash 模式。
>
> ESP32 這類非 AVR 的板子要先 `arduino-cli core install esp32:esp32`，那包約 2.5 GB，沒有預裝。

## 外觀

工具列的「外觀」可調背景、面板、文字、強調色與陰影，內建深夜／終端／紙張／藍灰四套預設，設定會寫回 `config.json` 的 `appearance` 節點。

**背景進階**：

- **漸層背景**：勾選後由背景色漸變到「漸層終點」色（`appearance.gradient`、`appearance.gradient_to`）
- **背景圖片**：按「選擇背景圖片…」挑一張圖（PNG／JPG／BMP／WebP），自動裁切填滿視窗並加半透明遮罩保持文字可讀（`appearance.bg_image`）；按「移除背景圖片」還原

有漸層或背景圖時面板會自動透明，底下的背景層才看得到。

## 命令列指令

| 指令 | 說明 |
|---|---|
| `後端 <名稱>` | 切換供應商（`generic:<供應商>`；`deepseek`、`coarena`、`ollama`、`openrouter`、`lmstudio` 等舊名會自動對應到 `providers` 的鍵） |
| `供應商 <名稱>` | 切換通用供應商 |
| `模型 <名稱>` | 覆寫模型 |
| `工具 on\|off\|auto` | 工具策略 |
| `清空` | 清空當前會話 |
| `診斷` | 印出環境自檢報告（路徑換算、podman／Git Bash 偵測、實跑 `pwd`） |

## 授權

本專案為教學與競賽用途。
