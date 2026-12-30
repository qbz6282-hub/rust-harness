//! ==================================================================
//! 多後端統一適配器 (Unified Multi-Backend Adapter)
//! ==================================================================
//! 把各家後端格式收斂成同一份內部格式（OpenAI Chat Completions）：
//!
//!   ┌───────────────┬───────────────────────────────┬──────────────────┐
//!   │ 後端           │ 線路格式                      │ 鑑權             │
//!   ├───────────────┼───────────────────────────────┼──────────────────┤
//!   │ 1 OpenRouter  │ OpenAI 相容 + 雲端路由標頭      │ Bearer API Key  │
//!   │ 2 Ollama      │ /v1 相容（預設）或 /api/chat 原生│ 佔位 Bearer     │
//!   │ 3 LM Studio   │ OpenAI 相容 / 本地             │ 佔位 Bearer      │
//!   │ 4 DeepSeek    │ OpenAI 相容 + 服務端工具       │ Bearer API Key  │
//!   └───────────────┴───────────────────────────────┴──────────────────┘
//!
//! 設計重點：
//!  * 適配器只做「格式翻譯」，HTTP 傳輸統一由 `寄柬()`函數來處理。
//!  * 若回覆無需改寫，`正規化響應()` 會把原始位元組**原封不動**交回，
//!    main.rs 的零拷貝反序列化（Cow 借用網路緩衝區）因此得以保留。
//!  * 工具請求為**可選**：`工具策略 = on / off / auto`。
//!    auto 會向後端查詢模型能力（Ollama 用 /api/show 的 capabilities
//!    是否含 "tools"）；查不到時用保守值。off 時 `寄柬()` 會把請求裡
//!    的 tools、tool_calls、tool 角色訊息全部清掉，送到模型的是純文字。
//!  * 設定優先順序：命令列/REPL > 環境變數 > config.json > 內建預設。
//!    在 Windows 上直接改 config.json 即可，不必設環境變數。

use crate::{對話請求, 結局};
use base64::{engine::general_purpose, Engine as _};
use reqwest::Client;
use serde_json::{json, Value};
use std::env;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

// ==============================
// 執行狀態監控（GUI 三個監控按鈕的資料來源）
// ==============================
static 攔截次數: AtomicU64 = AtomicU64::new(0);
static 容器執行次數: AtomicU64 = AtomicU64::new(0);
static 容器成功次數: AtomicU64 = AtomicU64::new(0);
static 容器失敗次數: AtomicU64 = AtomicU64::new(0);
static 容器熔斷次數: AtomicU64 = AtomicU64::new(0);
static 最近容器狀態: Mutex<String> = Mutex::new(String::new());
/// 這個環境是否支援 cgroup 資源限制；不支援時就不再帶 --memory／--cpus
static CGROUP可用: AtomicBool = AtomicBool::new(true);

// 工作目錄（容器內 /app 的掛載來源）。設定值() 走 OnceLock 快取，
// 無法在執行期變更，因此另設一層可覆寫的鎖，GUI 切換磁碟／目錄時即時生效。
static 證據覆寫: Mutex<Option<String>> = Mutex::new(None);

/// 展開路徑中的環境變數與 `~`：`%USERPROFILE%/work`、`$HOME/work`、`~/work`。
/// 發行包的預設值用 `%USERPROFILE%` 寫，使用者解壓到哪台機器都能直接用。
fn 展開路徑(原始: &str) -> String {
    let mut 結果 = 原始.trim().replace('\\', "/");
    // %VAR% 形式（Windows 慣用）
    while let (Some(左), Some(右)) = (結果.find('%'), 結果.rfind('%')) {
        if 左 >= 右 {
            break;
        }
        let 名 = 結果[左 + 1..右].to_string();
        match std::env::var(&名) {
            Ok(值) => 結果 = format!("{}{}{}", &結果[..左], 值.replace('\\', "/"), &結果[右 + 1..]),
            Err(_) => break,
        }
    }
    // $VAR 形式
    if let Some(尾) = 結果.strip_prefix('$') {
        let (名, 剩) = match 尾.find('/') {
            Some(位) => (&尾[..位], &尾[位..]),
            None => (尾, ""),
        };
        if let Ok(值) = std::env::var(名) {
            return format!("{}{}", 值.replace('\\', "/"), 剩);
        }
    }
    // ~ 形式
    if let Some(尾) = 結果.strip_prefix('~') {
        let 家 = std::env::var("USERPROFILE")
            .or_else(|_| std::env::var("HOME"))
            .unwrap_or_default();
        if !家.is_empty() {
            return format!("{}{}", 家.replace('\\', "/"), 尾);
        }
    }
    結果
}

/// 目前生效的工作目錄；未覆寫時回退到 config.json 的 evidence_path
pub fn 證據路徑現值() -> String {
    if let Ok(鎖) = 證據覆寫.lock()
        && let Some(路徑) = 鎖.as_ref() {
            return 路徑.clone();
        }
    展開路徑(&設定值("", "evidence_path", "AI_EVIDENCE_PATH", "C:/善"))
}

/// GUI 顯示用：一律換成 Windows 寫法（/mnt/c/善 → C:/善），
/// 否則目錄瀏覽器拿到 /mnt/... 這種路徑會開不起來。
pub fn 工作目錄顯示() -> String {
    轉為windows路徑(&證據路徑現值())
}

/// 切換工作目錄：更新記憶體中的覆寫值並寫回 config.json
pub fn 設證據路徑(路徑: &str) {
    let 正規 = 路徑.trim().replace('\\', "/");
    if 正規.is_empty() {
        return;
    }
    if let Ok(mut 鎖) = 證據覆寫.lock() {
        *鎖 = Some(正規.clone());
    }
    設值("", "evidence_path", &正規);
}

/// GUI 監控按鈕用：回傳目前攔截與容器生命週期統計
pub fn 執行狀態快照() -> Value {
    let 最近 = 最近容器狀態.lock()
        .map(|s| if s.is_empty() { "尚未執行容器".to_string() } else { s.clone() })
        .unwrap_or_else(|_| "讀取失敗".to_string());
    let (用wsl, 用podman) = 環境狀態();
    json!({
        "攔截危險指令次數": 攔截次數.load(Ordering::Relaxed),
        "容器執行次數": 容器執行次數.load(Ordering::Relaxed),
        "容器成功次數": 容器成功次數.load(Ordering::Relaxed),
        "容器失敗次數": 容器失敗次數.load(Ordering::Relaxed),
        "容器熔斷次數": 容器熔斷次數.load(Ordering::Relaxed),
        "最近容器狀態": 最近,
        "作業系統": if 用wsl { "WSL" } else { "Windows" },
        "沙箱": if 用podman { "Podman" } else { "無（本機直接執行）" },
    })
}

// ---- 執行環境切換：作業系統(WSL/Windows) 與 沙箱(Podman/無) 兩獨立開關 ----
/// 回傳 (是否用 WSL, 是否用 Podman)。每次都讀 config 快取（外部改 config.json 也會生效）
pub fn 環境狀態() -> (bool, bool) {
    (
        設定布林("container", "use_wsl", "PODMAN_USE_WSL", true),
        設定布林("container", "use_podman", "PODMAN_USE", true),
    )
}

/// config.json 的位置：優先取執行檔旁的那份（發行包就是 exe + config.json 放一起），
/// 找不到才回退到當前工作目錄（開發時 cargo run／cargo test 走這條）。
/// 只認 CWD 的話，使用者從捷徑或別的目錄啟動就會讀不到自己的設定。
pub fn 設定檔位置() -> &'static str {
    static 位置: OnceLock<String> = OnceLock::new();
    位置.get_or_init(|| {
        if let Ok(執行檔) = std::env::current_exe()
            && let Some(目錄) = 執行檔.parent() {
                let 候選 = 目錄.join("config.json");
                if 候選.is_file() {
                    return 候選.to_string_lossy().to_string();
                }
            }
        "config.json".to_string()
    })
}

/// 執行期設定單一鍵值並寫回 config.json（供 GUI 切換通用供應商等使用）。
/// 節點為空字串代表寫在頂層。
/// 把值塞進設定樹的指定節點；節點不存在就順手建一個空物件。
/// 抽成純函式是為了能測：`設值` 會直接寫真正的 config.json，測試不能碰。
fn 設值進(設定: &mut Value, 節點: &str, 鍵: &str, 值: &str) -> bool {
    if !設定.is_object() {
        return false;
    }
    if 節點.is_empty() {
        return match 設定.as_object_mut() {
            Some(物件) => {
                物件.insert(鍵.to_string(), json!(值));
                true
            }
            None => false,
        };
    }
    if 設定.get(節點).is_none() {
        設定[節點] = json!({});
    }
    match 設定.get_mut(節點).and_then(Value::as_object_mut) {
        Some(物件) => {
            物件.insert(鍵.to_string(), json!(值));
            true
        }
        None => false,
    }
}

pub fn 設值(節點: &str, 鍵: &str, 值: &str) {
    if let Ok(文字) = std::fs::read_to_string(設定檔位置())
        && let Ok(mut 設定) = serde_json::from_str::<Value>(&文字)
            && 設值進(&mut 設定, 節點, 鍵, 值) {
                // 這裡一定要寫回整份 `設定`，不能只寫該節點：
                // 只寫節點會把 config.json 換成只剩那一小塊，其餘設定（含 API 金鑰）全部消失。
                if std::fs::write(
                    設定檔位置(),
                    serde_json::to_string_pretty(&設定).unwrap_or_default(),
                )
                .is_ok()
                {
                    // 自己的寫入同步進快取，才不會被下一幀當成「外部修改」而觸發重載
                    更新快取(設定);
                }
            }
}

/// 切換環境並寫回 config.json（prototype 用，不做完整 config 重寫）
pub fn 設環境(用wsl: bool, 用podman: bool) {
    if let Ok(文字) = std::fs::read_to_string(設定檔位置())
        && let Ok(mut 設定) = serde_json::from_str::<Value>(&文字) {
            if let Some(c) = 設定.as_object_mut() {
                let container = c.entry("container").or_insert_with(|| json!({}));
                if let Some(co) = container.as_object_mut() {
                    co.insert("use_wsl".into(), json!(用wsl));
                    co.insert("use_podman".into(), json!(用podman));
                }
            }
            if std::fs::write(設定檔位置(), serde_json::to_string_pretty(&設定).unwrap_or_default()).is_ok() {
                更新快取(設定);
            }
        }
}

/// 設定快取：(config.json 的修改時間, 解析後的設定樹)。
///
/// 以前用 OnceLock 只讀一次——外部（記事本、其他程式）改了 config.json，
/// 程式永遠看不到，要重啟才會生效。現在每次取用前比對修改時間，
/// 檔案一變就重讀。
fn 設定快取() -> &'static Mutex<(Option<std::time::SystemTime>, Value)> {
    static 快取: OnceLock<Mutex<(Option<std::time::SystemTime>, Value)>> = OnceLock::new();
    快取.get_or_init(|| {
        let (時間, 值) = 讀設定檔();
        // 首次就壞掉才用空物件兜底，並把 mtime 記成 None 讓下次成功讀取會重讀
        let (時間, 值) = if 值.is_some() {
            (時間, 值.unwrap_or_else(|| json!({})))
        } else {
            (None, json!({}))
        };
        Mutex::new((時間, 值))
    })
}

/// 回傳 (修改時間, 解析成功的設定樹)。解析失敗時值為 None（呼叫端不可當成空設定用）
fn 讀設定檔() -> (Option<std::time::SystemTime>, Option<Value>) {
    let 路徑 = 設定檔位置();
    let 時間 = std::fs::metadata(路徑).ok().and_then(|m| m.modified().ok());
    let 值 = std::fs::read_to_string(路徑)
        .ok()
        .and_then(|文字| serde_json::from_str::<Value>(&文字).ok())
        .filter(|v: &Value| v.is_object());
    (時間, 值)
}

/// 把自己的寫入結果放進快取（連同新的修改時間），避免下一幀被誤判成外部修改
fn 更新快取(設定: Value) {
    let 時間 = std::fs::metadata(設定檔位置()).ok().and_then(|m| m.modified().ok());
    if let Ok(mut 鎖) = 設定快取().lock() {
        *鎖 = (時間, 設定);
    }
}

/// 若 config.json 的修改時間跟快取不同就重讀；回傳 true 代表有重讀。
pub fn 若設定已變更就重讀() -> bool {
    let 路徑 = 設定檔位置();
    let 新時間 = std::fs::metadata(路徑).ok().and_then(|m| m.modified().ok());
    let Ok(mut 鎖) = 設定快取().lock() else {
        return false;
    };
    if 鎖.0 == 新時間 {
        return false;
    }
    let (_時間, 值) = 讀設定檔();
    // 記事本寫檔途中或 JSON 語法錯誤：保留舊設定、不記 mtime，下次檢查再試
    let Some(值) = 值 else {
        return false;
    };
    *鎖 = (新時間, 值);
    true
}

/// 目前設定的快照（會先檢查檔案是否被改過）
pub fn 設定快照() -> Value {
    若設定已變更就重讀();
    設定快取()
        .lock()
        .map(|g| g.1.clone())
        .unwrap_or_else(|_| json!({}))
}

/// 取出 `config.json` 的 `mcp_servers` 節點，交給 mcp 模組啟動。
pub fn mcp設定() -> Value {
    設定快照().get("mcp_servers").cloned().unwrap_or(Value::Null)
}

fn 設定路徑(節點: &str, 鍵: &str) -> String {
    if 節點.is_empty() {
        format!("/{}", 鍵)
    } else {
        format!("/{}/{}", 節點, 鍵)
    }
}

/// 優先順序：環境變數 > config.json > 內建預設
pub fn 設定值(節點: &str, 鍵: &str, 環境鍵: &str, 預設: &str) -> String {
    if let Ok(值) = env::var(環境鍵) {
        return 值;
    }
    若設定已變更就重讀();
    let Ok(鎖) = 設定快取().lock() else {
        return 預設.to_string();
    };
    match 鎖.1.pointer(&設定路徑(節點, 鍵)) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => 預設.to_string(),
    }
}

/// 上下文模式是否為「歷史變數」：context_mode = "vars"。
/// 舊輪次會存成具名變數，模型只看變數表，需要時呼叫 read_var 展開。
pub fn 變數模式() -> bool {
    設定值("", "context_mode", "CONTEXT_MODE", "auto")
        .trim()
        .eq_ignore_ascii_case("vars")
}

pub fn 設定布林(節點: &str, 鍵: &str, 環境鍵: &str, 預設: bool) -> bool {
    let 預設值 = if 預設 { "1" } else { "0" };
    matches!(
        設定值(節點, 鍵, 環境鍵, 預設值)
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// 舊版獨立後端名稱／別名 → providers 的鍵。現在所有後端都走通用後端，
/// 這些舊名字只在解析 config 的 `backend` 與命令列參數時做別名對照。
pub fn 舊名轉供應商(名: &str) -> Option<&'static str> {
    match 名.trim().to_ascii_lowercase().as_str() {
        "deepseek" | "ds" | "深度求索" | "深度探索" => Some("deepseek"),
        "coarena" | "co" | "競技場" => Some("coarena"),
        "openrouter" | "or" | "雲端" => Some("openrouter"),
        "ollama" | "ol" | "羊駝" => Some("ollama"),
        "lmstudio" | "lm-studio" | "lms" | "lm" => Some("lmstudio"),
        _ => None,
    }
}

/// 把 `backend` 設定的字串解析成供應商鍵（providers 的 key）。
///
/// 格式：`generic:<供應商>`；也接受舊寫法 `generic`（空字串，交由呼叫端沿用上次的）
/// 與舊名 `deepseek`、`coarena`、`ollama` 等（全部導到對應的 providers 鍵）。
pub fn 解析後端設定(字: &str) -> Option<String> {
    let 字 = 字.trim();
    if 字.is_empty() {
        return None;
    }
    if let Some(鍵) = 字.strip_prefix("generic:") {
        return Some(鍵.trim().to_string());
    }
    if let Some(鍵) = 舊名轉供應商(字) {
        return Some(鍵.to_string());
    }
    if matches!(字.to_ascii_lowercase().as_str(), "generic" | "通用" | "自訂") {
        return Some(String::new());
    }
    None
}

/// 目前 config.json 裡選的供應商鍵（不看命令列參數），給 GUI 熱重載用
pub fn 目前後端選擇() -> String {
    let 字 = 設定值("", "backend", "AI_BACKEND", "generic");
    解析後端設定(&字).unwrap_or_default()
}

/// 把供應商鍵組成要寫進 config 的 `backend` 值
pub fn 後端設定值(供應商: &str) -> String {
    format!("generic:{}", 供應商.trim())
}

/// 後端選單說明字串（CLI 提示用）
pub fn 後端選單() -> &'static str {
    "generic:<供應商>（providers 的鍵，例如 ollama、openrouter、deepseek、coarena）"
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum 工具策略 {
    開啟,
    關閉,
    自動,
}

impl 工具策略 {
    pub fn 解析(值: &str) -> Option<Self> {
        match 值.trim().to_ascii_lowercase().as_str() {
            "on" | "1" | "true" | "yes" | "開" | "啟" => Some(Self::開啟),
            "off" | "0" | "false" | "no" | "關" | "閉" => Some(Self::關閉),
            "auto" | "自動" => Some(Self::自動),
            _ => None,
        }
    }

}

/// 教學模式：決定模型「教」到什麼程度。
///
/// 這是教育場景的核心開關。預設的 `答案` 就是一般 AI 助手；
/// 切到 `提示` 或 `講解` 之後，模型被要求不直接給程式碼，
/// 而是引導學生自己動手——否則工具只會變成作業加速器。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum 教學模式 {
    /// 只講概念與思路，不輸出可直接貼上的程式碼
    講解,
    /// 指出問題方向，不給完整解法
    提示,
    /// 正常模式，直接給答案
    答案,
}

impl 教學模式 {
    pub fn 解析(名: &str) -> Option<Self> {
        match 名.trim().to_ascii_lowercase().as_str() {
            "explain" | "teach" | "講解" | "教學" => Some(Self::講解),
            "hint" | "socratic" | "提示" | "引導" => Some(Self::提示),
            "answer" | "off" | "none" | "答案" | "直接" | "" => Some(Self::答案),
            _ => None,
        }
    }

    pub fn 名稱(self) -> &'static str {
        match self {
            Self::講解 => "講解",
            Self::提示 => "提示",
            Self::答案 => "答案",
        }
    }

    /// 寫進 config.json 的值
    pub fn 鍵(self) -> &'static str {
        match self {
            Self::講解 => "explain",
            Self::提示 => "hint",
            Self::答案 => "answer",
        }
    }

    /// 要注入系統訊息的內容；`答案` 回空字串代表完全不注入，行為與原本一致。
    pub fn 提示詞(self) -> &'static str {
        match self {
            Self::講解 => {
                "【教學模式：講解】你是一位程式設計助教，學生正在自己動手完成作業。\
                 學生提問時，只解釋概念、原理與思考方向，不要輸出任何可以直接貼上執行的程式碼。\
                 即使學生明確要求「給我程式碼」，也先說明為什麼不給，再用一個反問幫他定位卡住的地方。\
                 可以用文字描述演算法的步驟，但不要寫成程式碼。\
                 若學生卡住超過兩次，仍然只給更小的提示，不要放棄原則。"
            }
            Self::提示 => {
                "【教學模式：提示】你是一位程式設計助教，學生正在自己動手完成作業。\
                 學生提問時，指出問題的方向與位置（例如「迴圈的上界多跑了一次」「檔案沒有關閉」），\
                 但不要給出完整解法，也不要重寫整段程式。必要時最多示範一到兩行關鍵語法。\
                 結尾用一句話鼓勵學生自己動手改看看。"
            }
            Self::答案 => "",
        }
    }

    pub fn 選單() -> &'static str {
        "explain | hint | answer"
    }
}

/// 目前生效的教學模式。
///
/// 直接重讀 config.json 而不是走 `設定值` 的快取——GUI 剛切換的模式要立刻生效，
/// 否則使用者得重開程式才看得到差別。
pub fn 教學模式現值() -> 教學模式 {
    let 名 = std::fs::read_to_string(設定檔位置())
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| {
            // GUI 寫入用新鍵「教師模式」，舊 config 可能還是 teaching_mode，兩者都認
            v.get("教師模式")
                .or_else(|| v.get("teaching_mode"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .or_else(|| std::env::var("TEACHING_MODE").ok())
        .unwrap_or_default();
    教學模式::解析(&名).unwrap_or(教學模式::答案)
}

/// 思考模式：決定要不要請模型先思考再回答。
///
/// - `自動`：不送任何參數，沿用後端預設（DeepSeek 預設就是開的）
/// - `開`／`關`：依後端種類送對應的參數
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum 思考模式 {
    自動,
    開,
    關,
}

impl 思考模式 {
    pub fn 解析(名: &str) -> Option<Self> {
        match 名.trim().to_ascii_lowercase().as_str() {
            "auto" | "自動" | "" => Some(Self::自動),
            "on" | "1" | "true" | "開" | "啟" | "啟用" => Some(Self::開),
            "off" | "0" | "false" | "關" | "閉" | "停用" => Some(Self::關),
            _ => None,
        }
    }

    pub fn 名稱(self) -> &'static str {
        match self {
            Self::自動 => "自動",
            Self::開 => "開",
            Self::關 => "關",
        }
    }

    pub fn 鍵(self) -> &'static str {
        match self {
            Self::自動 => "auto",
            Self::開 => "on",
            Self::關 => "off",
        }
    }

    pub fn 選單() -> &'static str {
        "auto | on | off"
    }
}

/// 目前生效的思考模式（直接重讀 config.json，切換後下一個請求就生效）
pub fn 思考模式現值() -> 思考模式 {
    let 名 = std::fs::read_to_string(設定檔位置())
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| {
            // 新鍵「是否思考」優先，舊鍵 thinking 相容
            v.get("是否思考")
                .or_else(|| v.get("thinking"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .or_else(|| std::env::var("THINKING_MODE").ok())
        .unwrap_or_default();
    思考模式::解析(&名).unwrap_or(思考模式::自動)
}

/// 把 config 的思考開關值轉成 JSON：
/// `true`／`false`（也接受 1／0、on／off）→ 布林；`null` → null；其他照字串。
///
/// 不同後端要的不一樣：DashScope／vLLM 的 `enable_thinking` 要布林，
/// Ollama 的 `/v1/chat/completions` 不收 `think`（那是原生 `/api/chat` 的欄位），
/// 只收 `reasoning_effort`（字串：開用 "high" 之類、關用 "none"）。
fn 思考值(字: &str) -> Value {
    let 字 = 字.trim();
    match 字.to_ascii_lowercase().as_str() {
        "true" | "1" | "on" | "yes" | "開" | "啟" => json!(true),
        "false" | "0" | "off" | "no" | "關" | "閉" => json!(false),
        "null" => Value::Null,
        _ => json!(字),
    }
}

/// 思考參數的風格：多數 OpenAI 相容供應商吃自訂欄位（例如 Ollama 的 reasoning_effort）；
/// DeepSeek 官方要 `thinking: {"type": "enabled"|"disabled"}`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum 思考風格 {
    通用,
    深度求索,
}

/// 依思考風格注入思考參數。
///
/// DeepSeek 官方格式是 `thinking: {"type": "enabled"|"disabled"}`；
/// 其他 OpenAI 相容後端用可設定的欄位與開／關值：
/// * `thinking_param`：欄位名，預設 `enable_thinking`
/// * `thinking_on_value`／`thinking_off_value`：開／關要送的值，預設 `true`／`false`
///
/// 例：Ollama 用 `"thinking_param": "reasoning_effort"`、
/// `"thinking_on_value": "high"`、`"thinking_off_value": "none"`。
fn 注入思考參數(體: Vec<u8>, 風格: 思考風格) -> 結局<Vec<u8>> {
    注入思考參數帶(體, 風格, 思考模式現值())
}

fn 注入思考參數帶(體: Vec<u8>, 風格: 思考風格, 模式: 思考模式) -> 結局<Vec<u8>> {
    注入思考參數自訂(
        體,
        風格,
        模式,
        &設定值("", "thinking_param", "THINKING_PARAM", "enable_thinking"),
        &設定值("", "thinking_on_value", "THINKING_ON_VALUE", "true"),
        &設定值("", "thinking_off_value", "THINKING_OFF_VALUE", "false"),
    )
}

/// 純函式版（可測，不受本機 config.json 影響）
fn 注入思考參數自訂(
    體: Vec<u8>,
    風格: 思考風格,
    模式: 思考模式,
    欄位: &str,
    開值: &str,
    關值: &str,
) -> 結局<Vec<u8>> {
    if 模式 == 思考模式::自動 {
        return Ok(體);
    }
    let 開啟 = 模式 == 思考模式::開;
    let mut 根: Value = serde_json::from_slice(&體)?;
    match 風格 {
        思考風格::深度求索 => {
            根["thinking"] = json!({ "type": if 開啟 { "enabled" } else { "disabled" } });
        }
        思考風格::通用 => {
            根[欄位.trim()] = 思考值(if 開啟 { 開值 } else { 關值 });
        }
    }
    Ok(serde_json::to_vec(&根)?)
}

/// 把 config 裡的布林值（可能是 true/false，也可能是字串 "true"）解析成 bool
fn 解析布林值(值: &Value, 預設: bool) -> bool {
    match 值 {
        Value::Bool(b) => *b,
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" | "開" | "啟" => true,
            "0" | "false" | "no" | "off" | "關" | "閉" => false,
            _ => 預設,
        },
        Value::Number(n) => n.as_i64().map(|v| v != 0).unwrap_or(預設),
        _ => 預設,
    }
}

/// 是否顯示模型的思考內容（config 的 `show_thinking`，預設 true）。
///
/// 直接重讀 config.json：GUI 勾選後下一個回覆就要生效，不能等重啟。
pub fn 顯示思考() -> bool {
    if let Some(值) = std::fs::read_to_string(設定檔位置())
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.get("show_thinking").cloned())
    {
        return 解析布林值(&值, true);
    }
    std::env::var("SHOW_THINKING")
        .ok()
        .map(|s| 解析布林值(&Value::String(s), true))
        .unwrap_or(true)
}

/// 自我驗證提示：要求模型在寫完／改完程式後主動執行並檢查錯誤。
/// GUI 的 組裝系統提示詞 與 CLI 都會帶上。
pub const 自我驗證提示: &str =
    "【自我驗證】當使用者明確要求你寫程式、修改程式，或要求把程式完善時，\
     完成修改後不要只回覆「應該可以了」——主動用 bash 執行你產出的東西（編譯、執行、跑測試），\
     觀察終端輸出有沒有錯誤；有錯就自己修正並重跑，直到通過。\
     若確實無法執行（需要硬體(arduino-cli compile無須硬體即可驗證是否能編譯)、需要互動輸入、沒有對應的編譯器或環境），才停下並在回覆中說明原因。\
     回覆時簡短交代你跑了什麼、結果如何。";

/// 把教學提示併進系統訊息。
///
/// 放在傳輸層而不是各後端：GUI、CLI、所有後端一次覆蓋，適配器不必各自處理。
/// 併進既有的 system 訊息而不是新增一則，因為部分後端只認第一則 system。
fn 注入教學提示(體: Vec<u8>) -> 結局<Vec<u8>> {
    注入教學提示帶(體, 教學模式現值())
}

fn 注入教學提示帶(體: Vec<u8>, 模式: 教學模式) -> 結局<Vec<u8>> {
    let 提示 = 模式.提示詞();
    if 提示.is_empty() {
        return Ok(體);
    }
    let mut 根: Value = serde_json::from_slice(&體)?;
    let Some(訊息陣列) = 根.get_mut("messages").and_then(Value::as_array_mut) else {
        return Ok(體);
    };
    if let Some(第一則) = 訊息陣列.first_mut()
        && 第一則.get("role").and_then(Value::as_str) == Some("system")
            && let Some(內容) = 第一則.get_mut("content") {
                // content 可能是字串或多模態陣列；只有字串才直接接，其餘另開一則
                if let Some(文字) = 內容.as_str() {
                    *內容 = json!(format!("{}\n\n{}", 提示, 文字));
                    return Ok(serde_json::to_vec(&根)?);
                }
            }
    訊息陣列.insert(0, json!({ "role": "system", "content": 提示 }));
    Ok(serde_json::to_vec(&根)?)
}

/// 每個適配器各自持有一份工具設定。
/// `探測結果` 為 None 代表尚未探測或探測失敗，此時退回 `保守值`。
#[derive(Clone, Debug)]
pub struct 工具設定 {
    pub 策略: 工具策略,
    pub 探測結果: Option<bool>,
    pub 保守值: bool,
}

impl 工具設定 {
    pub fn 新建(策略: 工具策略, 保守值: bool) -> Self {
        Self {
            策略,
            探測結果: None,
            保守值,
        }
    }

    pub fn 送出(&self) -> bool {
        match self.策略 {
            工具策略::開啟 => true,
            工具策略::關閉 => false,
            工具策略::自動 => self.探測結果.unwrap_or(self.保守值),
        }
    }

    pub fn 狀態(&self) -> String {
        let 結論 = if self.送出() { "會送 tools" } else { "不送 tools" };
        match self.策略 {
            工具策略::開啟 => format!("on（強制 {}）", 結論),
            工具策略::關閉 => format!("off（強制 {}）", 結論),
            工具策略::自動 => match self.探測結果 {
                Some(支援) => format!(
                    "auto（探測：{} → {}）",
                    if 支援 { "模型支援 tools" } else { "模型不支援 tools" },
                    結論
                ),
                None => format!("auto（尚未探測 → 保守 {}）", 結論),
            },
        }
    }
}

// ====================================================
// 統一介面：所有方法皆為同步、物件安全（即:可放进 Box<dyn Trait>）
// ====================================================

pub trait 後端適配器 {
    /// 顯示名稱（通用後端可持有動態名稱，故不綁 'static）
    fn 名稱(&self) -> &str;
    /// 思考參數風格；只有 DeepSeek 官方要 thinking:{type}，其餘走通用欄位
    fn 思考風格(&self) -> 思考風格 {
        思考風格::通用
    }
    /// 後端專屬的服務端工具（例如 DeepSeek 的 deepseek_web_search / deepseek_read_url）
    fn 服務端工具(&self) -> Vec<Value> {
        Vec::new()
    }
    /// 線路格式說明
    fn 格式(&self) -> &'static str;
    /// 完整的 chat completions 端點
    fn 端點(&self) -> &str;
    /// 目前使用的模型識別字
    fn 模型(&self) -> &str;
    /// 執行期覆寫模型（會使能力探測結果失效）
    fn 改模型(&mut self, 模型: String);
    /// HTTP 標頭（含授權）
    fn 標頭(&self) -> 結局<Vec<(&'static str, String)>>;


    fn 工具設定(&self) -> &工具設定;
    fn 工具設定可變(&mut self) -> &mut 工具設定;
    /// (探測用 URL, POST body)；None 代表此後端沒有能力查詢 API
    fn 能力探測(&self) -> Option<(String, Value)>;

    fn 送出工具(&self) -> bool {
        self.工具設定().送出()
    }
    fn 設工具策略(&mut self, 策略: 工具策略) {
        self.工具設定可變().策略 = 策略;
    }

    /// 統一請求 → 該後端的線路格式；預設即標準 OpenAI 格式
    fn 編碼請求(&self, 請求: &對話請求<'_>) -> 結局<Vec<u8>> {
        Ok(serde_json::to_vec(請求)?)
    }

    /// 該後端回覆 → 統一格式；預設直通（零拷貝快徑）
    fn 正規化響應(&self, 原始: Vec<u8>) -> 結局<Vec<u8>> {
        Ok(原始)
    }
}

fn 修剪尾斜線(網址: &str) -> String {
    網址.trim_end_matches('/').to_string()
}

/// Ollama /api/show 回覆是否帶有 tools 能力
fn 解析能力(回覆: &Value) -> bool {
    回覆
        .get("capabilities")
        .and_then(Value::as_array)
        .map(|組| 組.iter().any(|項目| 項目.as_str() == Some("tools")))
        .unwrap_or(false)
}

/// 只在`「auto與尚未探測和後端有探測 API」`時發一次能力查詢。
/// 失敗時保持 None（用保守值），可用 `重探工具能力()` 重試。
pub async fn 預備工具能力(用戶: &Client, 適配器: &mut dyn 後端適配器) {
    if 適配器.工具設定().策略 != 工具策略::自動 || 適配器.工具設定().探測結果.is_some() {
        return;
    }
    let Some((網址, 請求體)) = 適配器.能力探測() else {
        return;
    };

    let 結果: 結局<bool> = async {
        let 回 = 用戶.post(&網址).json(&請求體).send().await?;
        if !回.status().is_success() {
            return Err(format!("HTTP {}", 回.status()).into());
        }
        let 內容: Value = 回.json().await?;
        Ok(解析能力(&內容))
    }
    .await;

    match 結果 {
        Ok(支援) => 適配器.工具設定可變().探測結果 = Some(支援),
        Err(e) => eprintln!(
            "[警告] 無法探測 {} 的工具能力（{}）；改用保守值，可輸入「工具 重探」重試",
            適配器.名稱(),
            e
        ),
    }
}

/// 換模型或後端連線恢復後重新探測
pub async fn 重探工具能力(用戶: &Client, 適配器: &mut dyn 後端適配器) {
    適配器.工具設定可變().探測結果 = None;
    預備工具能力(用戶, 適配器).await;
}

/// 關掉工具時，把請求裡所有工具痕跡清乾淨。
/// content 是否為空（null／空字串／空陣列）。多模態陣列有內容時不算空。
fn 內容為空(訊息: &Value) -> bool {
    match 訊息.get("content") {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.trim().is_empty(),
        Some(Value::Array(a)) => a.is_empty(),
        _ => false,
    }
}

/// 移除 tools 欄位與role=tool 的歷史訊息，以及殘留的 tool_calls / tool_call_id / tool_name。
/// 沒有任何東西需要移除時，交回原始位元組（不重新序列化）。
fn 濾為純文字請求(體: Vec<u8>) -> 結局<Vec<u8>> {
    let mut 根: Value = serde_json::from_slice(&體)?;
    let mut 已變動 = 根
        .as_object_mut()
        .and_then(|物件| 物件.remove("tools"))
        .is_some();

    if let Some(訊息組) = 根.get_mut("messages").and_then(Value::as_array_mut) {
        let 原訊息 = std::mem::take(訊息組);
        for mut 訊息 in 原訊息 {
            if 訊息.get("role").and_then(Value::as_str) == Some("tool") {
                已變動 = true;
                continue;
            }
            if let Some(物件) = 訊息.as_object_mut() {
                for 鍵 in ["tool_calls", "tool_call_id", "tool_name"] {
                    if 物件.remove(鍵).is_some() {
                        已變動 = true;
                    }
                }
            }
            // tool_calls 被清掉後，assistant 可能只剩 content: null。
            // OpenAI 相容 API 會直接回 400：content is required unless the message has tool_calls。
            // 這種「只呼叫工具、沒有說話」的回合，移除 tool_calls 後就沒有意義了，整則丟掉。
            if 訊息.get("role").and_then(Value::as_str) == Some("assistant") && 內容為空(&訊息) {
                已變動 = true;
                continue;
            }
            訊息組.push(訊息);
        }
    }

    if 已變動 {
        Ok(serde_json::to_vec(&根)?)
    } else {
        Ok(體)
    }
}

/// 多模態 content 陣列 -> 純文字（OpenRouter 部分模型會回 [{type:"text",text:...}]）
fn 取出文字(片段組: &Value) -> String {
    片段組.as_array().map(|組| {
            組.iter().fold(String::new(), |mut 累積, 片段| {
                let 型別 = 片段.get("type").and_then(Value::as_str).unwrap_or("text");
                if 型別 == "text"
                    && let Some(文字) = 片段.get("text").and_then(Value::as_str) {
                        累積.push_str(文字);
                    }
                累積
            })
        })
        .unwrap_or_default()
}

/// 把單一 message 正規化成 main.rs 的 `Message` 可讀的形狀。
/// 回傳 (訊息, 是否變動)；未變動時呼叫端可直接沿用原始 bytes。
fn 正規化訊息(mut 訊息: Value) -> (Value, bool) {
    if !訊息.is_object() {
        return (訊息, false);
    }
    let mut 變動 = false;

    // reasoning（Ollama 的 OpenAI 相容層）→ reasoning_content（本專案統一用的欄位）
    if 訊息.get("reasoning_content").is_none()
        && let Some(推理) = 訊息.get("reasoning").and_then(Value::as_str)
        && !推理.is_empty()
    {
        訊息["reasoning_content"] = Value::String(推理.to_string());
        變動 = true;
    }

    // content: 陣列 → 字串
    if let Some(內容) = 訊息.get("content").cloned()
        && 內容.is_array() {
            訊息["content"] = Value::String(取出文字(&內容));
            變動 = true;
        }

    // tool_calls: 補 id / type，arguments 物件 → JSON 字串
    if let Some(工具組) = 訊息.get_mut("tool_calls").and_then(Value::as_array_mut) {
        for (序, 工具) in 工具組.iter_mut().enumerate() {
            if !工具.is_object() {
                continue;
            }
            if 工具.get("id").map(Value::is_null).unwrap_or(true) {
                工具["id"] = Value::String(format!("call_{}", 序));
                變動 = true;
            }
            if 工具.get("type").map(Value::is_null).unwrap_or(true) {
                工具["type"] = Value::String("function".to_string());
                變動 = true;
            }
            if let Some(函式) = 工具.get_mut("function")
                && 函式.is_object()
                    && let Some(參數) = 函式.get("arguments").cloned()
                        && !參數.is_string() && !參數.is_null() {
                            函式["arguments"] = Value::String(參數.to_string());
                            變動 = true;
                        }
        }
    }

    (訊息, 變動)
}

/// OpenAI 相容格式的共用正規化（OpenRouter / Ollama / LM Studio 皆行本道）
fn 正規化相容回覆(原始: Vec<u8>, 名稱: &str) -> 結局<Vec<u8>> {
    let 根: Value = match serde_json::from_slice(&原始) {
        Ok(v) => v,
        // 非 JSON（例如反向代理的 HTML 錯誤頁）交給上層印出原始內容更好偵錯
        Err(_) => return Ok(原始),
    };

    if let Some(錯) = 根.get("error") {
        return Err(format!("[{}] 後端回傳錯誤：{}", 名稱, 錯).into());
    }

    let mut 根 = 根;
    let mut 已變動 = false;
    if let Some(選項組) = 根.get_mut("choices").and_then(Value::as_array_mut) {
        for 選項 in 選項組.iter_mut() {
            let Some(訊息) = 選項.get_mut("message") else {
                continue;
            };
            let (新訊息, 變動) = 正規化訊息(訊息.clone());
            if 變動 {
                *訊息 = 新訊息;
                已變動 = true;
            }
        }
    }

    //沒有差異就把原始位元組還回去，後續依舊是零拷貝借用
    if 已變動 {
        Ok(serde_json::to_vec(&根)?)
    } else {
        Ok(原始)
    }
}

// ==================================================================
// DeepSeek — OpenAI 相容 + 服務端工具（網頁搜索）
// ==================================================================

/// 產生帶有當天日期的 latest_reminder 系統訊息。
/// DeepSeek 官方要求：每次請求都要注入，否則模型的「今天」會映射到訓練資料
/// 裡最密集的時間點，搜出一堆歷史新聞（例如 2026 年 2 月）。
/// 格式：年-月-日,星期,地點,介面,語言
pub fn 日期提醒() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    // 用系統時間算本地年月日（不引進 chrono，直接用 days 推算）
    let 秒 = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let 天 = 秒.div_euclid(86400) + 4; // Unix 紀元是星期四，東京/台北 +8 小時約落在同一天
    let (年, 月, 日) =  civil_from_days(天);
    let 星期 = ["日", "一", "二", "三", "四", "五", "六"][(天 + 4).rem_euclid(7) as usize];
    format!(
        "{:04}-{:02}-{:02},星期{},本地,桌面程式,中文",
        年, 月, 日, 星期
    )
}

/// 只有日期（`2026-12-13`）。匯出檔名與紀錄抬頭用。
pub fn 日期字串() -> String {
    日期提醒().split(',').next().unwrap_or("").to_string()
}

/// 本地時間 `HH:MM`。用與 日期提醒 相同的時間來源，避免兩邊對不上。
pub fn 時間字串() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let 秒 = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let 本地 = 秒 + 8 * 3600;
    format!("{:02}:{:02}", (本地 / 3600).rem_euclid(24), (本地 / 60).rem_euclid(60))
}

/// Howard Hinnant 的 civil_from_days 演算法：從 Unix days 轉成 (年, 月, 日)
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    (y + if m <= 2 { 1 } else { 0 }, m, d)
}

/// 產生工具宣告清單（七個標準 function 工具）。
/// 後端專屬的服務端工具（例如 DeepSeek 的兩個）由 `後端適配器::服務端工具()` 另外附上。
pub fn 建立工具清單() -> Vec<Value> {
    建立工具清單帶(false)
}

/// 同 `建立工具清單`，但可決定要不要附上「歷史變數」工具（read_var 等）。
/// 只有 GUI 在 `context_mode = "vars"` 時會帶；CLI 與其他模式維持原本的 7 個工具。
pub fn 建立工具清單帶(含變數: bool) -> Vec<Value> {
    // 描述要反映「當下」的執行環境與逾時值，否則模型會誤以為一定有容器隔離、
    // 或以為裝好的套件下次還在。這些都是實際踩過的坑。
    let 熔斷秒數 = 設定值("container", "timeout_secs", "CONTAINER_TIMEOUT_SECS", "30");
    let 環境 = 當前環境();
    let 環境 = 環境.名稱();
    let 是否容器 = 當前環境().有容器();
    let 狀態說明 = if 是否容器 {
        "每次呼叫都是全新容器，只有 /app 的內容會保留；安裝的套件、/tmp 的檔案在下次呼叫就消失，要留的成果請寫進 /app。"
    } else {
        "沒有容器，指令直接在使用者電腦上執行，檔案與套件安裝都會實際留在主機上，請避免污染系統。"
    };
    let bash描述 = format!(
        "執行 Shell 指令。目前環境：{環境}。工作目錄是 /app（等於使用者指定的資料夾），請直接在 /app 下操作，\
         不要再建立以工作目錄名稱命名的子資料夾。單次執行上限 {熔斷秒數} 秒，逾時會強制終止，長時間工作請拆成多次。\
         {狀態說明}可用於編譯、執行測試、查看目錄結構；環境可連外網。{}",
        if 有arduino() && !是否容器 {
            "本機另附 arduino-cli，可直接燒錄 Arduino（Uno 等）板子：先用 `arduino-cli board list` 取得埠號與 FQBN，\
             再 `arduino-cli compile --fqbn <FQBN> <草稿資料夾>` 編譯、\
             `arduino-cli upload -p <埠> --fqbn <FQBN> <草稿資料夾>` 上傳。\
             草稿資料夾要放在工作目錄底下，且資料夾名稱需與 .ino 檔名相同。燒錄需要板子實際插著。"
        } else {
            ""
        }
    );
    let mut 工具集 = vec![
        json!({
            "type": "function",
            "function": {
                "name": "bash",
                "description": bash描述,
                "parameters": {
                    "type": "object",
                    "properties": {
                        "command": {
                            "type": "string",
                            "description": "要執行的 bash 指令，例如 'ls -la' 或 'python3 main.py'"
                        }
                    },
                    "required": ["command"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "read_file",
                "description": "讀取容器工作目錄 /app 內的指定檔案。注意 /app 已對應使用者指定的工作目錄，路徑請直接寫相對於 /app 的位置（例如 src/main.rs），不要加上工作目錄名稱或 Windows 磁碟代號。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "相對於 /app 的檔案路徑，例如 'src/main.rs'"
                        }
                    },
                    "required": ["path"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "write_file",
                "description": "在容器工作目錄 /app 內建立或覆寫檔案（自動建立子目錄）。注意 /app 已對應使用者指定的工作目錄，path 請直接寫相對於 /app 的位置（例如 src/main.rs 或 Cargo.toml），不要再加工作目錄名稱或 Windows 磁碟代號；寫完不要在回覆中提示使用者自行複製檔案。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "相對於 /app 的檔案路徑"
                        },
                        "content": {
                            "type": "string",
                            "description": "完整的檔案內容"
                        }
                    },
                    "required": ["path", "content"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "edit_file",
                "description": "精確修改既有檔案的一小段：把 old_string 換成 new_string。\
                                改大檔案時**優先使用這個工具**，不要用 write_file 重寫整個檔案 —— \
                                省 token、也不容易把沒動到的部分改壞。\
                                old_string 必須與檔案內容完全一致（含縮排與空白），且在檔案中唯一；\
                                若真的出現多次，請加長上下文讓它唯一，或設 replace_all 為 true。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "相對於 /app 的檔案路徑"
                        },
                        "old_string": {
                            "type": "string",
                            "description": "要被取代的原文，必須與檔案完全一致且唯一"
                        },
                        "new_string": {
                            "type": "string",
                            "description": "取代後的新內容；留空字串代表刪除這段"
                        },
                        "replace_all": {
                            "type": "boolean",
                            "description": "為 true 時取代所有出現處（預設 false）"
                        }
                    },
                    "required": ["path", "old_string", "new_string"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "update_memory",
                "description": "把一段長期有用的資訊寫進本會話的共享記憶，下次對話還記得。適合記住使用者的偏好、專案結構、已經做過的決定。只會追加到你自己的段落，使用者寫的部分不會被動到。不要用它記錄一次性的內容或已經在程式碼裡的東西。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "content": {
                            "type": "string",
                            "description": "要記住的內容。一行一件事，條列式最好"
                        }
                    },
                    "required": ["content"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "web_search",
                "description": "上網搜尋最新技術文件、API 用法或即時資訊。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "搜尋關鍵字" },
                        "max_results": { "type": "integer", "description": "筆數（1~10，預設 5）" }
                    },
                    "required": ["query"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "fetch_url",
                "description": "抓取指定網頁或呼叫 HTTP API（GET／POST），回傳去除 HTML 標籤後的純文字或原始 JSON。適合讀取線上題目、技術文件、公開 API。若頁面必須登入或大量依賴 JavaScript 才有內容，可能抓不到，此時改用 bash 執行其他方式。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "url": { "type": "string", "description": "完整網址，須以 http:// 或 https:// 開頭" },
                        "method": { "type": "string", "description": "GET 或 POST，預設 GET" },
                        "body": { "type": "string", "description": "POST 的請求內容（JSON 字串或表單字串）" },
                        "content_type": { "type": "string", "description": "POST 的 Content-Type，預設 application/json" }
                    },
                    "required": ["url"]
                }
            }
        }),
    ];
    if 含變數 {
        工具集.extend(變數工具清單());
    }
    // 接上 MCP 伺服器提供的工具（名稱已加 mcp__<伺服器>__<工具> 前綴）
    工具集.extend(crate::mcp::工具清單());
    工具集
}

/// 歷史變數模式的五個工具：模型只看得到變數表，需要時自己展開／改名／釘選。
fn 變數工具清單() -> Vec<Value> {
    vec![
        json!({
            "type": "function",
            "function": {
                "name": "read_var",
                "description": "展開某個歷史變數的完整內容。舊輪次的對話被存成變數，你只看得到名稱與一行摘要；需要細節時呼叫這個工具，例如使用者問「剛剛那個錯誤訊息是什麼」。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "name": { "type": "string", "description": "變數名稱，例如 blink_led 或 設2處地_編譯錯誤" }
                    },
                    "required": ["name"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "search_vars",
                "description": "當變數名稱與摘要看不出內容時，用關鍵字搜尋所有歷史變數的名稱、摘要與內容，回傳符合的變數名稱與片段。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "keyword": { "type": "string", "description": "要找的關鍵字" }
                    },
                    "required": ["keyword"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "rename_var",
                "description": "把一個歷史變數改成更好懂的名稱（例如把 設3處地_對話 改成 arduino_接線）。名稱只用中英文、數字、底線與連字號，重複時系統會自動加後綴。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "old_name": { "type": "string", "description": "原本的變數名稱" },
                        "new_name": { "type": "string", "description": "新的名稱" }
                    },
                    "required": ["old_name", "new_name"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "pin_var",
                "description": "釘選或取消釘選一個歷史變數。釘選的變數內容會一直完整顯示在系統提示詞中，適合重要約束（例如「使用者要求用 Rust」「接線方式」）。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "name": { "type": "string", "description": "變數名稱" },
                        "pinned": { "type": "boolean", "description": "true 釘選、false 取消釘選，預設 true" }
                    },
                    "required": ["name"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "name_turn",
                "description": "在回答前替「這一輪對話」命名並寫一行摘要，之後它會以這個名字出現在歷史變數表。不呼叫也沒關係，系統會自動命名成 設{序}處地_{主題}。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "name": { "type": "string", "description": "這一輪的變數名稱（中英文、數字、底線、連字號，建議 4~20 字）" },
                        "summary": { "type": "string", "description": "一行摘要，說明這輪做了什麼（40 字內）" }
                    },
                    "required": ["name", "summary"]
                }
            }
        }),
    ]
}

/// 優先順序：後端專屬環境變數 -> 全域環境變數 AI_TOOLS
/// -> config.json 後端欄位 -> config.json 全域欄位 -> auto
fn 讀取策略(節點: &str, 環境鍵: &str) -> 工具策略 {
    let 快照 = 設定快照();
    let 設定檔值 = 快照
        .pointer(&設定路徑(節點, "tools"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            快照
                .pointer("/tools")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| "auto".to_string());

    let 值 = env::var(環境鍵)
        .or_else(|_| env::var("AI_TOOLS"))
        .unwrap_or(設定檔值);

    工具策略::解析(&值).unwrap_or_else(|| {
        eprintln!("[警告] 無效的工具策略 '{}'，改用 auto", 值);
        工具策略::自動
    })
}

/// 通用 OpenAI 相容後端：只要 config 的 providers 提供 base_url + api_key + model 即可用。
/// 支援任何 OpenAI Chat Completions 相容的供應商（Groq、Together、Fireworks、
/// Moonshot、DeepInfra、vLLM、OneAPI、自架 gateway 等）。
pub struct 通用後端 {
    顯示名: String,
    端點: String,
    模型: String,
    金鑰: String,
    工具: 工具設定,
    /// 是否為 DeepSeek 官方（需要 thinking:{type}、latest_reminder 與兩個服務端工具）
    深度求索: bool,
}

impl 後端適配器 for 通用後端 {
    fn 名稱(&self) -> &str { &self.顯示名 }
    fn 思考風格(&self) -> 思考風格 {
        if self.深度求索 { 思考風格::深度求索 } else { 思考風格::通用 }
    }
    fn 服務端工具(&self) -> Vec<Value> {
        if self.深度求索 {
            vec![
                json!({"type": "deepseek_web_search"}),
                json!({"type": "deepseek_read_url"}),
            ]
        } else {
            Vec::new()
        }
    }
    fn 編碼請求(&self, 請求: &對話請求<'_>) -> 結局<Vec<u8>> {
        // DeepSeek 要求每次請求注入 latest_reminder（當天日期），否則會搜到歷史新聞
        let mut 請求體 = serde_json::to_value(請求)?;
        if self.深度求索
            && let Some(訊息陣列) = 請求體.get_mut("messages").and_then(Value::as_array_mut)
        {
            訊息陣列.insert(
                0,
                json!({"role": "system", "content": format!("latest_reminder: {}", 日期提醒())}),
            );
        }
        Ok(serde_json::to_vec(&請求體)?)
    }
    fn 格式(&self) -> &'static str { "OpenAI 相容（通用供應商）" }
    fn 端點(&self) -> &str { &self.端點 }
    fn 模型(&self) -> &str { &self.模型 }
    fn 改模型(&mut self, 模型: String) {
        self.模型 = 模型;
        self.工具.探測結果 = None;
    }
    fn 標頭(&self) -> 結局<Vec<(&'static str, String)>> {
        let mut 頭 = vec![("Content-Type", "application/json".to_string())];
        if self.金鑰.trim().is_empty() {
            // 本機服務（Ollama、LM Studio、vLLM…）本來就不驗金鑰，別擋；
            // 雲端供應商沒金鑰一定 401，先在這裡給看得懂的訊息。
            let 本機 = self.端點.contains("localhost")
                || self.端點.contains("127.0.0.1")
                || self.端點.contains("0.0.0.0")
                || self.端點.contains("[::1]");
            if !本機 {
                return Err(format!("{} 尚未設定 API key（config.json 的 providers）", self.顯示名).into());
            }
            return Ok(頭);
        }
        頭.push(("Authorization", format!("Bearer {}", self.金鑰)));
        Ok(頭)
    }
    fn 工具設定(&self) -> &工具設定 { &self.工具 }
    fn 工具設定可變(&mut self) -> &mut 工具設定 { &mut self.工具 }
    fn 能力探測(&self) -> Option<(String, Value)> {
        // 相容 API 沒有統一的能力查詢端點：`/models` 只列模型（而且多半只吃 GET），
        // 硬探只會拿到 405 並印一堆警告。這裡直接不探測，一律用保守值（送出 tools），
        // 模型不支援時再把工具切 off。
        None
    }
    fn 正規化響應(&self, 原始: Vec<u8>) -> 結局<Vec<u8>> {
        // 各家相容 API 的細節不一致：content 可能是字串或 [{type:"text",text:…}] 陣列、
        // 錯誤欄位位置也不同。不統一成正規形狀，Message 的反序列化會直接失敗。
        正規化相容回覆(原始, &self.顯示名)
    }
}

/// 從 config 的 providers 物件取出指定供應商，組裝通用後端。
/// providers 格式：
/// "providers": {
///   "groq": { "base_url": "https://api.groq.com/openai/v1", "api_key": "gsk_...", "model": "llama-3.3-70b" }
/// }
pub fn 建立通用後端(供應商: &str) -> 結局<Box<dyn 後端適配器>> {
    // 重讀 config.json，確保 GUI 剛新增／切換的供應商立即可用
    let 最新: Value = std::fs::read_to_string(設定檔位置())
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(設定快照);
    let 節點 = 最新
        .pointer(&format!("/providers/{}", 供應商))
        .ok_or_else(|| format!("config.json 的 providers 找不到供應商 '{}'", 供應商))?;
    let 讀 = |鍵: &str| 節點.get(鍵).and_then(Value::as_str).map(str::to_string).unwrap_or_default();
    let 基底 = 修剪尾斜線(&讀("base_url"));
    let 模型 = 讀("model");
    if 基底.is_empty() {
        return Err(format!("供應商 '{}' 缺少 base_url", 供應商).into());
    }
    if 模型.is_empty() {
        return Err(format!("供應商 '{}' 缺少 model", 供應商).into());
    }
    let 深度求索 = 供應商.eq_ignore_ascii_case("deepseek") || 基底.contains("api.deepseek.com");
    Ok(Box::new(通用後端 {
        顯示名: 節點.get("name").and_then(Value::as_str).unwrap_or(供應商).to_string(),
        端點: format!("{}/chat/completions", 基底),
        模型,
        金鑰: 讀("api_key"),
        工具: 工具設定::新建(
            讀取策略(&format!("providers.{}", 供應商), "GENERIC_TOOLS"),
            深度求索,
        ),
        深度求索,
    }))
}

/// 列出 config 中所有已設定的通用供應商名稱（供 CLI／GUI 選單用）
/// 供應商下拉用：(鍵, 顯示名)。顯示名取自 providers.<鍵>.name，缺省則用鍵本身
pub fn 通用供應商選項() -> Vec<(String, String)> {
    let 最新: Value = std::fs::read_to_string(設定檔位置())
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(設定快照);
    let mut 清單: Vec<(String, String)> = 最新
        .pointer("/providers")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .map(|(鍵, 節點)| {
                    let 名 = 節點
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(鍵);
                    (鍵.clone(), 名.to_string())
                })
                .collect()
        })
        .unwrap_or_default();
    清單.sort_by(|a, b| a.0.cmp(&b.0));
    清單
}

pub fn 通用供應商清單() -> Vec<String> {
    std::fs::read_to_string(設定檔位置()).ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .unwrap_or_else(設定快照)
        .pointer("/providers")
        .and_then(Value::as_object)
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default()
}

pub fn 建立適配器(供應商: &str) -> 結局<Box<dyn 後端適配器>> {
    // 所有後端都走通用 OpenAI 相容後端；供應商由呼叫端（GUI／CLI）傳進來，
    // 不再讀 config 的 generic_provider——來源單一，才不會出現設定與實際不一致。
    if 供應商.trim().is_empty() {
        return Err("未指定供應商（請在 GUI 或 CLI 選擇供應商）".into());
    }
    建立通用後端(供應商.trim())
}

/// 舊版把 openrouter／ollama／lmstudio 當成獨立後端，各自有頂層設定節點。
/// 現在它們都走通用後端（providers），啟動時把舊設定搬過去，
/// 免得升級後使用者發現「後端不見了、金鑰要重填」。
///
/// 只補不覆蓋：providers 裡已經有同名供應商就跳過，可重複執行。
pub fn 遷移舊後端() {
    let Ok(文字) = std::fs::read_to_string(設定檔位置()) else {
        return;
    };
    let Ok(mut 設定) = serde_json::from_str::<Value>(&文字) else {
        return;
    };
    if !設定.is_object() {
        return;
    }

    let mut 有變動 = false;
    // (舊節點, 供應商鍵, 顯示名, 沒有 host/base_url 時的預設)
    let 對照 = [
        ("openrouter", "openrouter", "OpenRouter", "https://openrouter.ai/api/v1"),
        ("ollama", "ollama", "Ollama", "http://localhost:11434/v1"),
        ("lmstudio", "lmstudio", "LM Studio", "http://localhost:1234/v1"),
        ("deepseek", "deepseek", "DeepSeek", "https://api.deepseek.com/v1"),
        ("coarena", "coarena", "Coarena", "https://coarena.ai/api/v1"),
    ];
    for (舊節點, 鍵, 顯示名, 預設基底) in 對照 {
        let Some(舊) = 設定.get(舊節點).cloned() else {
            continue;
        };
        if 設定.pointer(&format!("/providers/{}", 鍵)).is_some() {
            continue;
        }
        let 取 = |k: &str| 舊.get(k).and_then(Value::as_str).map(str::to_string);
        // 舊的 ollama／lmstudio 用 host，通用的格式要 base_url，補上 /v1
        let 基底 = 取("base_url").unwrap_or_else(|| {
            取("host")
                .map(|h| format!("{}/v1", 修剪尾斜線(&h)))
                .unwrap_or_else(|| 預設基底.to_string())
        });
        if 設定.get("providers").map(|p| !p.is_object()).unwrap_or(true) {
            設定["providers"] = json!({});
        }
        設定["providers"][鍵] = json!({
            "name": 顯示名,
            "base_url": 基底,
            "api_key": 取("api_key").unwrap_or_default(),
            "model": 取("model").unwrap_or_default(),
            "tools": "on",
        });
        有變動 = true;
    }

    // backend 還停在舊名字就改寫成 generic:<供應商>
    if let Some(舊名) = 設定.get("backend").and_then(Value::as_str)
        && let Some(鍵) = 舊名轉供應商(舊名) {
            設定["backend"] = json!(format!("generic:{}", 鍵));
            有變動 = true;
        }

    // 舊欄位 generic_provider 併進 backend 後移除（單一來源）
    if let Some(供應商) = 設定
        .get("generic_provider")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
    {
        let 目前 = 設定.get("backend").and_then(Value::as_str).unwrap_or("").to_string();
        if !供應商.is_empty() && (目前 == "generic" || 目前.is_empty()) {
            設定["backend"] = json!(format!("generic:{}", 供應商));
        }
        if let Some(物件) = 設定.as_object_mut() {
            物件.remove("generic_provider");
        }
        有變動 = true;
    }

    if 有變動 {
        let _ = std::fs::write(
            設定檔位置(),
            serde_json::to_string_pretty(&設定).unwrap_or_default(),
        );
    }
}

/// 呼叫 Ollama 官方網頁搜索 API（雲端服務，需 Ollama 帳號 API key）。
/// 回傳格式化後的文字，方便直接塞進 role=tool 訊息。
/// 統一的工具執行入口：GUI 與 CLI 共用。
/// name 是工具名稱，arguments 是模型給的 JSON 字串。
/// 移除 HTML 註解。註解常夾帶大段說明文字，不先去掉會被誤當成內文。
fn 去除註解(html: &str) -> String {
    let mut 出 = String::with_capacity(html.len());
    let mut 剩 = html;
    while let Some(起) = 剩.find("<!--") {
        出.push_str(&剩[..起]);
        match 剩[起..].find("-->") {
            Some(相對) => 剩 = &剩[起 + 相對 + 3..],
            None => {
                剩 = "";
                break;
            }
        }
    }
    出.push_str(剩);
    出
}

/// 把 HTML 粗轉為純文字：丟掉註解、script/style、標籤與多餘空白，只留可讀內容。
/// 目的不是完整解析，而是讓模型用少量 token 看懂頁面。
fn html轉文字(html: &str) -> String {
    let 無註解 = 去除註解(html);
    let 無腳本 = 移除區塊(&無註解, "<script", "</script>");
    let 無樣式 = 移除區塊(&無腳本, "<style", "</style>");
    let html = 無樣式.as_str();

    let mut 粗 = String::with_capacity(html.len() / 2);
    let mut 在標籤 = false;
    let mut 名 = String::new();
    for c in html.chars() {
        match c {
            '<' => {
                在標籤 = true;
                名.clear();
            }
            '>' => {
                在標籤 = false;
                let 標籤 = 名
                    .trim_start_matches('/')
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if matches!(
                    標籤.as_str(),
                    "p" | "div" | "br" | "li" | "tr" | "h1" | "h2" | "h3" | "h4" | "section" | "article"
                ) {
                    粗.push('\n');
                } else {
                    粗.push(' ');
                }
            }
            _ => {
                if 在標籤 {
                    名.push(c);
                } else {
                    粗.push(c);
                }
            }
        }
    }

    let 解實體 = 粗
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&mdash;", "—")
        .replace("&hellip;", "…");

    // 收斂空白：一整段空白只要含換行就壓成一個換行，否則壓成一個空格；
    // 開頭的空白直接丟掉（骨架屏常留下一堆空區塊，會把真正的內容推到很後面）。
    let mut 結果 = String::with_capacity(解實體.len());
    let mut 待決 = String::new();
    for c in 解實體.chars() {
        if c.is_whitespace() {
            待決.push(c);
            continue;
        }
        if !結果.is_empty() {
            if 待決.contains('\n') {
                結果.push('\n');
            } else if !待決.is_empty() {
                結果.push(' ');
            }
        }
        待決.clear();
        結果.push(c);
    }
    結果.trim().to_string()
}

/// 移除成對的區塊（script／style）。用 ASCII 小寫副本找位置，
/// 因為 to_ascii_lowercase 不改變位元組長度，索引可直接對應原文。
fn 移除區塊(html: &str, 開頭: &str, 結尾: &str) -> String {
    let 小寫 = html.to_ascii_lowercase();
    let mut 出 = String::with_capacity(html.len());
    let mut 位置 = 0usize;
    while let Some(相對) = 小寫[位置..].find(開頭) {
        let 起 = 位置 + 相對;
        出.push_str(&html[位置..起]);
        match 小寫[起..].find(結尾) {
            Some(結尾相對) => 位置 = 起 + 結尾相對 + 結尾.len(),
            None => {
                位置 = html.len();
                break;
            }
        }
    }
    出.push_str(&html[位置..]);
    出
}

/// 抓取網頁／呼叫 API。限制只在 http(s)、單次上限約 1.5 MB、輸出截斷 6000 字，
/// 避免模型一次吃進整份網頁把上下文撐爆。
async fn 抓取網頁(
    用戶: &Client,
    網址: &str,
    方法: &str,
    body: Option<&str>,
    類型: &str,
) -> Result<String, String> {
    if !(網址.starts_with("http://") || 網址.starts_with("https://")) {
        return Err("只支援 http:// 或 https:// 開頭的網址".to_string());
    }
    let mut 請求 = if 方法 == "POST" {
        用戶.post(網址)
    } else {
        用戶.get(網址)
    };
    請求 = 請求
        .header("user-agent", "Mozilla/5.0 (compatible; coding_tools/1.2)")
        .timeout(Duration::from_secs(20));
    if 方法 == "POST"
        && let Some(體) = body {
            請求 = 請求.header("content-type", 類型).body(體.to_string());
        }

    let 回應 = 請求.send().await.map_err(|e| format!("連線失敗：{}", e))?;
    let 狀態 = 回應.status();
    let 型別 = 回應
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let 位元 = 回應
        .bytes()
        .await
        .map_err(|e| format!("讀取內容失敗：{}", e))?;
    let 上限 = 位元.len().min(1_500_000);
    let 原文 = String::from_utf8_lossy(&位元[..上限]).to_string();

    let 開頭 = 原文.trim_start();
    let 內文 = if 型別.contains("json") || 開頭.starts_with('{') || 開頭.starts_with('[') {
        原文
    } else if 型別.contains("html") || 原文.contains("<html") {
        html轉文字(&原文)
    } else {
        原文
    };

    let 總長 = 內文.chars().count();
    let 截斷 = if 總長 > 6000 {
        let 前: String = 內文.chars().take(6000).collect();
        format!("{}\n\n[…已截斷，共 {} 字元]", 前, 總長)
    } else {
        內文
    };
    Ok(format!(
        "HTTP {} · {}\n{}",
        狀態.as_u16(),
        if 型別.is_empty() { "未知型別" } else { &型別 },
        截斷
    ))
}

/// 環境自我診斷：把「目前模式、各路徑寫法、實際會執行的指令、/app 內容」一次印出來。
/// 換電腦或換模式出問題時，先跑這個就能看出是哪一段斷掉。
pub async fn 診斷報告() -> String {
    let 模式 = 當前環境().名稱();
    let 原始 = 證據路徑現值();
    let 覆寫 = 證據覆寫
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .unwrap_or_else(|| "（無，讀 config.json／環境變數）".to_string());
    let win = 轉為windows路徑(&原始);
    let wsl = 轉為wsl路徑(&原始);
    let gitbash = 轉為gitbash路徑(&原始);
    let distro = 設定值("container", "wsl_distro", "PODMAN_WSL_DISTRO", "Ubuntu-22.04");
    let 熔斷 = 設定值("container", "timeout_secs", "CONTAINER_TIMEOUT_SECS", "30");

    let mut 報 = String::new();
    報.push_str(&format!("模式：{}\n", 模式));
    報.push_str(&format!("工作目錄原始值：{}\n", 原始));
    報.push_str(&format!("執行期覆寫：{}\n", 覆寫));
    報.push_str(&format!("Windows 寫法：{}（本機存在：{}）\n", win, std::path::Path::new(&win).is_dir()));
    報.push_str(&format!("WSL 寫法：{}\n", wsl));
    報.push_str(&format!("Git Bash 寫法：{}\n", gitbash));
    報.push_str(&format!("容器內掛載點：/app　逾時：{} 秒　WSL 發行版：{}\n", 熔斷, distro));
    報.push_str(&format!(
        "podman 路徑：{}\n",
        match 找podman() {
            Some(路) => 路.to_string(),
            None => "找不到（Windows 模式無法使用容器）".to_string(),
        }
    ));
    報.push_str(&format!(
        "Git Bash 偵測：{}\n",
        match 找bash() {
            Some(路) => format!(
                "找到（{}）{}",
                路,
                if 是可攜bash() { "　← 內建可攜版" } else { "" }
            ),
            None => "找不到（Windows 無 Podman 模式會無法執行）".to_string(),
        }
    ));
    報.push_str("\n--- 實際執行 pwd 與 ls /app ---\n");
    let 映像 = 選映像("");
    報.push_str(&format!("使用映像：{}\n", 映像));
    let 結果 = 容器執事(
        證據路徑現值().as_str(),
        &映像,
        "pwd; echo '--- /app 內容 ---'; ls -la /app 2>&1 | head -20",
        true,
    )
    .await;
    報.push_str(結果.trim());
    報
}

/// 工作目錄不存在時回傳統一訊息。原生檔案 API 與容器兩條路都會用到。
fn 工作目錄錯誤(證據路徑: &str) -> Option<String> {
    if 證據路徑.trim().is_empty() {
        return None;
    }
    let 本機 = 轉為windows路徑(證據路徑);
    if std::path::Path::new(&本機).is_dir() {
        return None;
    }
    // 發行包的預設目錄在使用者機器上通常還不存在，直接建出來，
    // 讓解壓後第一次執行就能用；建不出來（磁碟不存在／無權限）才報錯。
    if std::fs::create_dir_all(&本機).is_ok() && std::path::Path::new(&本機).is_dir() {
        return None;
    }
    Some(format!(
        "[錯誤] 工作目錄不存在：{}\n\
         請用工具列的「工作目錄」按鈕選擇既有資料夾，或先建立它再重試。",
        本機
    ))
}

/// 把位元組解成文字。順序：BOM → UTF-8 → GB18030。
/// Arduino IDE 在中文 Windows 上常把 .ino 存成 ANSI（GBK），
/// 直接 from_utf8_lossy 只會得到一堆「�」，模型於是說「讀不到」。
fn 解碼文字(位元: &[u8]) -> (String, &'static str) {
    // UTF-8 BOM
    if 位元.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return (String::from_utf8_lossy(&位元[3..]).to_string(), "UTF-8 BOM");
    }
    // UTF-16 LE / BE BOM
    if 位元.starts_with(&[0xFF, 0xFE]) {
        let (文, _, _) = encoding_rs::UTF_16LE.decode(&位元[2..]);
        return (文.into_owned(), "UTF-16LE");
    }
    if 位元.starts_with(&[0xFE, 0xFF]) {
        let (文, _, _) = encoding_rs::UTF_16BE.decode(&位元[2..]);
        return (文.into_owned(), "UTF-16BE");
    }
    // 純 ASCII／合法 UTF-8
    if let Ok(文) = std::str::from_utf8(位元) {
        return (文.to_string(), "UTF-8");
    }
    // 退而求其次：GB18030（GBK 的超集，涵蓋簡繁與常見 ANSI 中文）
    let (文, _, 有錯) = encoding_rs::GB18030.decode(位元);
    if !有錯 {
        return (文.into_owned(), "GB18030");
    }
    (String::from_utf8_lossy(位元).to_string(), "未知（含無效位元組）")
}

/// 無容器模式（WSL 無 Podman／Windows Git Bash）直接用 Rust 檔案 API，
/// 不經過 shell：沒有引號、編碼、路徑翻譯問題，也不依賴 Git Bash 是否安裝。
fn 直接讀檔(根: &str, 相對: &str) -> String {
    let 目標 = std::path::Path::new(根).join(相對);
    match std::fs::read(&目標) {
        Ok(位元) => {
            let (文, 編碼) = 解碼文字(&位元);
            if 編碼.starts_with("未知") {
                format!(
                    "[read_file] {}（{}）\n{}",
                    相對, 編碼, 文
                )
            } else {
                文
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // 只說「不存在」對模型毫無幫助，順便把同目錄有哪些檔案告訴它
            let 目錄 = std::path::Path::new(根).join(
                std::path::Path::new(相對).parent().unwrap_or(std::path::Path::new("")),
            );
            let mut 清單: Vec<String> = std::fs::read_dir(&目錄)
                .map(|讀| {
                    讀.filter_map(|e| e.ok())
                        .map(|e| {
                            let 名 = e.file_name().to_string_lossy().to_string();
                            if e.path().is_dir() { format!("{}/", 名) } else { 名 }
                        })
                        .collect()
                })
                .unwrap_or_default();
            清單.sort();
            清單.truncate(30);
            let 提示 = if 清單.is_empty() {
                format!("（目錄 {} 不存在或為空）", 目錄.display())
            } else {
                format!("同目錄現有檔案：{}", 清單.join("、"))
            };
            format!("[read_file] 檔案不存在: {}\n{}", 相對, 提示)
        }
        Err(e) => format!("[read_file] 讀取失敗（{}）：{}", e, 目標.display()),
    }
}

fn 直接寫檔(根: &str, 相對: &str, 內容: &str) -> String {
    let 目標 = std::path::Path::new(根).join(相對);
    if let Some(父) = 目標.parent()
        && let Err(e) = std::fs::create_dir_all(父) {
            return format!("[write_file] 建立目錄失敗（{}）：{}", e, 父.display());
        }
    match std::fs::write(&目標, 內容.as_bytes()) {
        Ok(_) => format!("[write_file] 已寫入: {}", 相對),
        Err(e) => format!("[write_file] 寫入失敗（{}）：{}", e, 目標.display()),
    }
}

/// 讀出檔案完整內容（同時支援容器與非容器模式）。
///
/// 抽成獨立函式是因為 `edit_file` 需要「讀 → 改 → 寫」三個步驟，
/// 不能只靠 `read_file` 那個會把錯誤訊息混進內容的回傳值。
async fn 讀檔內容(證據路徑: &str, 路徑: &str) -> 結局<String> {
    if !環境狀態().1 {
        let 根 = 轉為windows路徑(證據路徑);
        let 目標 = std::path::Path::new(&根).join(路徑);
        if !目標.is_file() {
            return Err(format!("[edit_file] 檔案不存在: {}", 路徑).into());
        }
        return Ok(直接讀檔(&根, 路徑));
    }
    let 密文 = general_purpose::STANDARD.encode(路徑);
    let 指令 = format!("p=$(echo '{密文}' | base64 -d); cat \"/app/$p\"");
    let 輸出 = 容器執事(證據路徑, &選映像(""), &指令, false).await;
    // 容器內 cat 找不到檔案會回 "No such file or directory"
    if 輸出.contains("No such file") || 輸出.trim().is_empty() {
        return Err(format!("[edit_file] 讀取失敗或檔案為空: {}", 路徑).into());
    }
    Ok(輸出)
}

/// 把內容寫回檔案（同時支援容器與非容器模式）。
async fn 寫檔內容(證據路徑: &str, 路徑: &str, 內容: &str) -> 結局<String> {
    if !環境狀態().1 {
        return Ok(直接寫檔(&轉為windows路徑(證據路徑), 路徑, 內容));
    }
    let 路徑密文 = general_purpose::STANDARD.encode(路徑);
    let 內容密文 = general_purpose::STANDARD.encode(內容);
    let 指令 = format!(
        "p=$(echo '{}' | base64 -d); mkdir -p \"/app/$(dirname \"$p\")\" && echo '{}' | base64 -d > \"/app/$p\" && echo '[edit_file] 已寫入: '\"$p\"",
        路徑密文, 內容密文
    );
    Ok(容器執事(證據路徑, &選映像(""), &指令, true).await)
}


/// 工具輸出截斷 —— 防止單次工具呼叫把上下文撐爆。
///
/// ## 為何需要
/// 模型能容納的上下文只有幾千個 token，換算成文字大約是 30 KB。
/// 但 `bash`（`cargo build` 的錯誤訊息、`git diff`、`ls -R`）和
/// `read_file`（讀日誌或大檔案）隨便就會超過這個量。
///
/// 一旦超長，後端不是回 400 就是直接 OOM，整輪對話白費。
///
/// ## 為何首尾留皆存?
/// * **頭部**是「結構」：import 區塊、目錄列表開頭、編譯錯誤的第一行
/// * **尾部**是「結論」：stack trace 的根因、編譯失敗的最後一行
/// * 中間那段多半是可推測的重複內容，丟掉損失最小
///
/// ## 上限怎麼調
/// 預設 15000 字元（約 4000 token），可用環境變數 `TOOL_OUTPUT_CHARS`
/// 或 `config.json` 的 `tool_output_chars` 覆寫。
fn 截斷工具輸出(文: String) -> String {
    let 上限: usize = 設定值("", "tool_output_chars", "TOOL_OUTPUT_CHARS", "15000")
        .parse()
        .unwrap_or(15_000);

    // 用 chars() 而不是 len()：中文一個字佔 3 bytes，用位元組長度會誤判
    let 總長 = 文.chars().count();
    if 總長 <= 上限 {
        return 文;
    }

    let 頭部長 = 上限 * 2 / 3;
    let 尾部長 = 上限 - 頭部長;
    let 頭: String = 文.chars().take(頭部長).collect();
    let 尾: String = 文.chars().skip(總長 - 尾部長).collect();

    format!(
        "{}\n\n[…工具輸出過長，中間省略 {} 字元（上限 {}，可用環境變數 TOOL_OUTPUT_CHARS 調整或小寫於config.json中的字段，也許要自己創建。）…]\n\n{}",
        頭,
        總長 - 上限,
        上限,
        尾
    )
}

pub async fn 執行工具(用戶: &Client, 名稱: &str, 參數文字: &str, 證據路徑: &str) -> String {
    let 參數: Value = serde_json::from_str(參數文字).unwrap_or(json!({}));

    // update_memory 需要會話狀態，由 GUI 攔截處理；走到這裡代表是 CLI
    if 名稱 == "update_memory" {
        return "[記憶] 這個工具只在 GUI 會話中可用（CLI 沒有會話記憶）".to_string();
    }
    // 歷史變數工具同樣需要會話狀態，由 GUI 攔截；CLI 不提供
    if matches!(名稱, "read_var" | "search_vars" | "rename_var" | "pin_var" | "name_turn") {
        return "[變數] 這個工具只在 GUI 的變數模式（context_mode = \"vars\"）中可用".to_string();
    }

    // MCP 工具走獨立通道：名稱格式是 mcp__<伺服器>__<工具>
    if 名稱.starts_with("mcp__") {
        let 輸出 = match crate::mcp::執行(名稱, 參數).await {
            Ok(文) => 文,
            Err(e) => format!("[MCP 錯誤] {}", e),
        };
        return 截斷工具輸出(輸出);
    }
    // read_file／write_file 在無容器模式走原生檔案 API，不經過 容器執事，
    // 所以這裡也要先驗一次工作目錄。
    if matches!(名稱, "read_file" | "write_file" | "bash")
        && let Some(錯誤) = 工作目錄錯誤(證據路徑) {
            return 錯誤;
        }
    // 所有工具輸出統一在這裡截斷（見 截斷工具輸出 的說明）
    let 結果 = match 名稱 {
        "bash" => {
            let 指令 = 參數["command"].as_str().unwrap_or("");
            if 指令.trim().is_empty() {
                return "[bash] 未提供 command".to_string();
            }
            if let Err(訊息) = 檢查危險指令(指令) {
                return 訊息.to_string();
            }
            let 映像 = 選映像(指令);
            容器執事(證據路徑, &映像, 指令, true).await
        }
        "read_file" => {
            let 路徑 = 參數["path"].as_str().unwrap_or("");
            if 路徑.trim().is_empty() {
                return "[read_file] 未提供 path".to_string();
            }
            if let Err(訊息) = 檢查路徑穿越(路徑) {
                return 訊息.to_string();
            }
            let 路徑 = 淨化容器路徑(路徑, 證據路徑);
            if !環境狀態().1 {
                return 直接讀檔(&轉為windows路徑(證據路徑), &路徑);
            }
            let 密文 = general_purpose::STANDARD.encode(&路徑);
            // 容器內沒有 Rust 的編碼偵測，改用 iconv 判斷：UTF-8 通過就照印，
            // 否則當成 GB18030（Arduino 在中文 Windows 的預設存檔編碼）。
            // 找不到檔案時順便列出同目錄內容，模型才有辦法自己改對路徑。
            let 指令 = format!(
                "p=$(echo '{密文}' | base64 -d)\n\
                 if [ -f \"/app/$p\" ]; then\n\
                 \x20 if iconv -f UTF-8 -t UTF-8 \"/app/$p\" >/dev/null 2>&1; then cat \"/app/$p\";\n\
                 \x20 elif command -v iconv >/dev/null 2>&1; then printf '[read_file] 非 UTF-8，已用 GB18030 轉換\\n'; iconv -f GB18030 -t UTF-8 \"/app/$p\";\n\
                 \x20 else cat \"/app/$p\"; fi\n\
                 else\n\
                 \x20 printf '[read_file] 檔案不存在: %s\\n' \"$p\"\n\
                 \x20 d=$(dirname \"$p\")\n\
                 \x20 printf '同目錄現有檔案：'\n\
                 \x20 ls -1 \"/app/$d\" 2>/dev/null | head -30 | tr '\\n' '、'\n\
                 \x20 printf '\\n'\n\
                 fi"
            );
            容器執事(證據路徑, &選映像(""), &指令, false).await
        }
        "write_file" => {
            let 路徑 = 參數["path"].as_str().unwrap_or("");
            let 內容 = 參數["content"].as_str().unwrap_or("");
            if 路徑.trim().is_empty() {
                return "[write_file] 未提供 path".to_string();
            }
            if let Err(訊息) = 檢查路徑穿越(路徑) {
                return 訊息.to_string();
            }
            let 路徑 = 淨化容器路徑(路徑, 證據路徑);
            if !環境狀態().1 {
                return 直接寫檔(&轉為windows路徑(證據路徑), &路徑, 內容);
            }
            let 路徑密文 = general_purpose::STANDARD.encode(&路徑);
            let 內容密文 = general_purpose::STANDARD.encode(內容);
            let 指令 = format!(
                "p=$(echo '{}' | base64 -d); mkdir -p \"/app/$(dirname \"$p\")\" && echo '{}' | base64 -d > \"/app/$p\" && echo '[write_file] 已寫入: '\"$p\"",
                路徑密文, 內容密文
            );
            容器執事(證據路徑, &選映像(""), &指令, true).await
        }
        "edit_file" => {
            let 路徑 = 參數["path"].as_str().unwrap_or("");
            let 原文 = 參數["old_string"].as_str().unwrap_or("");
            let 新文 = 參數["new_string"].as_str().unwrap_or("");
            let 全部取代 = 參數["replace_all"].as_bool().unwrap_or(false);

            if 路徑.trim().is_empty() {
                return "[edit_file] 未提供 path".to_string();
            }
            if 原文.is_empty() {
                return "[edit_file] old_string 不能是空字串（要新增內容請用 write_file）".to_string();
            }
            if 原文 == 新文 {
                return "[edit_file] old_string 與 new_string 相同，沒有需要修改的地方".to_string();
            }
            if let Err(訊息) = 檢查路徑穿越(路徑) {
                return 訊息.to_string();
            }
            let 路徑 = 淨化容器路徑(路徑, 證據路徑);

            // 一、讀出原文
            let 檔案內容 = match 讀檔內容(證據路徑, &路徑).await {
                Ok(文) => 文,
                Err(e) => return e.to_string(),
            };

            // 二、確認 old_string 真的存在、且唯一
            let 出現次數 = 檔案內容.matches(原文).count();
            if 出現次數 == 0 {
                return format!(
                    "[edit_file] 在 {} 裡找不到 old_string。\n\
                     請先用 read_file 確認實際內容（注意縮排、空白、換行都要完全一致）。\n\
                     你要找的開頭是：{}",
                    路徑,
                    原文.chars().take(60).collect::<String>()
                );
            }
            if 出現次數 > 1 && !全部取代 {
                return format!(
                    "[edit_file] old_string 在 {} 裡出現 {} 次，無法確定要改哪一處。\n\
                     請加長 old_string 讓它唯一，或把 replace_all 設為 true 全部取代。",
                    路徑, 出現次數
                );
            }

            // ③ 取代並寫回
            let 新內容 = if 全部取代 {
                檔案內容.replace(原文, 新文)
            } else {
                檔案內容.replacen(原文, 新文, 1)
            };
            let 舊行數 = 檔案內容.lines().count();
            let 新行數 = 新內容.lines().count();
            match 寫檔內容(證據路徑, &路徑, &新內容).await {
                Ok(_) => format!(
                    "[edit_file] 已修改 {}（取代 {} 處，行數 {} → {}）",
                    路徑,
                    if 全部取代 { 出現次數 } else { 1 },
                    舊行數,
                    新行數
                ),
                Err(e) => e.to_string(),
            }
        }
        "fetch_url" => {
            let 網址 = 參數["url"].as_str().unwrap_or("").trim();
            if 網址.is_empty() {
                return "[fetch_url] 未提供 url".to_string();
            }
            let 方法 = 參數["method"].as_str().unwrap_or("GET").to_uppercase();
            let 內容 = 參數["body"].as_str();
            let 類型 = 參數["content_type"].as_str().unwrap_or("application/json");
            match 抓取網頁(用戶, 網址, &方法, 內容, 類型).await {
                Ok(文) => 文,
                Err(e) => format!("[fetch_url 失敗] {}", e),
            }
        }
        "web_search" => {
            let 查詢 = 參數["query"].as_str().unwrap_or("");
            let 筆數 = 參數["max_results"].as_u64().unwrap_or(5) as u32;
            if 查詢.trim().is_empty() {
                return "[web_search] 未提供 query".to_string();
            }
            match 執行網頁搜索(用戶, 查詢, 筆數).await {
                Ok(文) => format!("搜索結果：\n{}", 文),
                Err(e) => format!("[搜索失敗] {}", e),
            }
        }
        _ => format!("[未知工具] {}", 名稱),
    };

    截斷工具輸出(結果)
}

fn 檢查路徑穿越(路徑: &str) -> 結局<()> {
    let p = 路徑.replace('\\', "/");
    let 段: Vec<&str> = p.split('/').collect();
    if 段.contains(&"..") {
        攔截次數.fetch_add(1, Ordering::Relaxed);
        return Err(format!("[阻斷] 路徑穿越：{}", 路徑).into());
    }
    if p.contains("/etc/shadow") || p.contains("/etc/passwd") {
        攔截次數.fetch_add(1, Ordering::Relaxed);
        return Err(format!("[阻斷] 敏感系統檔案：{}", 路徑).into());
    }
    Ok(())
}

/// 需要學生親手確認的高風險操作。回傳 `Some(原因)` 代表要彈窗。
///
/// 與 `檢查危險指令` 不同：那邊是直接擋（絕對禁止），這邊是「可以，但必須
/// 由學生本人按下確認」——不依賴提示詞，所以模型就算被說服、或想用編碼／
/// symlink 繞過，也會被這裡攔下來問人。
pub fn 高風險原因(名稱: &str, 參數文字: &str, 證據路徑: &str) -> Option<String> {
    let 參數: Value = serde_json::from_str(參數文字).unwrap_or(json!({}));
    match 名稱 {
        "bash" => {
            let 指令 = 參數["command"].as_str().unwrap_or("");
            let 低 = 指令.to_ascii_lowercase();
            let 規則: [(&str, &str); 19] = [
                ("rm ", "刪除檔案"),
                ("rmdir", "刪除目錄"),
                ("del ", "刪除檔案"),
                ("erase ", "刪除檔案"),
                ("remove-item", "刪除檔案"),
                ("shred", "覆寫刪除"),
                ("upload", "燒錄／上傳"),
                ("avrdude", "燒錄韌體"),
                ("esptool", "燒錄韌體"),
                ("base64 -d", "編碼繞過"),
                ("base64 --decode", "編碼繞過"),
                ("xxd -r", "編碼繞過"),
                ("| sh", "管線執行"),
                ("| bash", "管線執行"),
                ("|sh", "管線執行"),
                ("|bash", "管線執行"),
                ("eval ", "動態執行"),
                ("ln -s", "建立符號連結"),
                ("mklink", "建立符號連結"),
            ];
            for (關鍵, 理由) in 規則 {
                if 低.contains(關鍵) {
                    return Some(format!("{}（{}）", 理由, 關鍵.trim()));
                }
            }
            None
        }
        "read_file" | "write_file" | "edit_file" => {
            let 路徑 = 參數["path"].as_str().unwrap_or("");
            if 路徑.trim().is_empty() {
                return None;
            }
            let 淨 = 淨化容器路徑(路徑, 證據路徑);
            let 根字串 = 轉為windows路徑(證據路徑);
            let 根 = std::path::Path::new(&根字串);
            let 全 = 根.join(&淨);
            // 目標本身是 symlink
            if let Ok(元) = std::fs::symlink_metadata(&全)
                && 元.file_type().is_symlink() {
                    return Some(format!("目標是符號連結：{}", 路徑));
                }
            // 任何一層上層目錄是 symlink
            let mut 父 = 全.parent();
            while let Some(p) = 父 {
                if p == 根 {
                    break;
                }
                if let Ok(元) = std::fs::symlink_metadata(p)
                    && 元.file_type().is_symlink() {
                        return Some(format!("上層目錄是符號連結：{}", 路徑));
                    }
                父 = p.parent();
            }
            None
        }
        _ => None,
    }
}

fn 檢查危險指令(指令: &str) -> 結局<()> {
    let 低 = 指令.to_ascii_lowercase();
    let 黑名單 = [
        ("rm -rf /", "刪除根目錄"),
        ("rm -fr /", "刪除根目錄"),
        ("rm -rf /*", "刪除根目錄"),
        ("mkfs", "格式化磁碟"),
        ("dd if=", "磁碟寫入"),
        ("/etc/shadow", "讀取密碼檔"),
        (":(){ :|:& };:", "Fork 炸彈"),
        ("chmod 777 /", "根目錄權限"),
        ("shutdown", "關閉系統"),
        ("reboot", "重啟系統"),
    ];
    for (關鍵, 理由) in 黑名單 {
        if 低.contains(關鍵) {
            攔截次數.fetch_add(1, Ordering::Relaxed);
            return Err(format!("[攔截] 高風險指令（{}）：{}", 理由, 關鍵).into());
        }
    }
    Ok(())
}

/// Windows 路徑 → WSL 路徑：C:/善 → /mnt/c/善
/// 淨化模型給的路徑：去掉 Windows 碟符、/app/ 前綴、重複的工作目錄名，
/// 避免寫到 /app/善/ 這種多一層的位置。
fn 淨化容器路徑(路徑: &str, 證據路徑: &str) -> String {
    let mut p = 路徑.replace('\\', "/").trim().to_string();

    // 1. 去掉 Windows 碟符前綴：C:/善/src → /善/src
    if p.len() >= 2 && p.as_bytes()[1] == b':' {
        p = p[2..].to_string();
    }

    // 1.5 去掉 WSL 的 /mnt/c 前綴，讓 Windows 模式也能吃 WSL 寫法的絕對路徑
    {
        let 去斜 = p.trim_start_matches('/');
        if let Some(餘) = 去斜.strip_prefix("mnt/") {
            let 字元: Vec<char> = 餘.chars().collect();
            if 字元.len() >= 2 && 字元[0].is_ascii_alphabetic() && 字元[1] == '/' {
                p = 字元[2..].iter().collect();
            }
        }
    }

    // 2. 去掉容器掛載點前綴：/app/善/x 或 app/善/x → 善/x
    let p2 = p.trim_start_matches('/');
    if p2 == "app" {
        p.clear();
    } else if let Some(餘) = p2.strip_prefix("app/") {
        p = 餘.to_string();
    } else {
        p = p2.to_string();
    }

    // 3. 若路徑其實是「工作目錄的絕對路徑」，把共同前綴整段吃掉。
    //    模型很常直接複製絕對路徑，例如工作目錄是 C:/work/sk，
    //    它卻給 C:/work/sk/Blink.ino；不處理就會被拼成 C:/work/sk/work/sk/Blink.ino。
    let mut 根 = 證據路徑.replace('\\', "/");
    if 根.len() >= 2 && 根.as_bytes()[1] == b':' {
        根 = 根[2..].to_string();
    }
    let 根段: Vec<String> = 根
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .collect();
    let 目標段: Vec<&str> = p.split('/').filter(|s| !s.is_empty()).collect();
    if !根段.is_empty() && 目標段.len() >= 根段.len() {
        let 全部相符 = 根段
            .iter()
            .zip(目標段.iter())
            .all(|(期望, 實際)| 期望.eq_ignore_ascii_case(實際));
        if 全部相符 {
            return 目標段[根段.len()..].join("/");
        }
    }

    // 4. 去掉重複的工作目錄名：善/src → src
    let 證據正規 = 證據路徑.replace('\\', "/");
    let 目錄名 = 證據正規.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    if !目錄名.is_empty() {
        let 前綴 = format!("{}/", 目錄名);
        if p == 目錄名 {
            p.clear();
        } else if p.starts_with(&前綴) {
            p = p[前綴.len()..].to_string();
        }
    }

    p.trim_start_matches('/').to_string()
}

fn 轉為wsl路徑(路徑: &str) -> String {
    let p = 路徑.replace('\\', "/");
    if p.len() >= 2 && p.as_bytes()[1] == b':' {
        let 碟 = p.as_bytes()[0].to_ascii_lowercase() as char;
        return format!("/mnt/{}{}", 碟, &p[2..]);
    }
    p
}

/// 反向轉換：/mnt/c/善 → C:/善。config 可能存著 WSL 路徑，
/// 切到 Windows 模式時若不轉換，掛載來源在 Windows 上並不存在。
fn 轉為windows路徑(路徑: &str) -> String {
    let p = 路徑.replace('\\', "/");
    if p.len() >= 6 {
        let 小寫 = p.to_ascii_lowercase();
        if let Some(餘) = 小寫.strip_prefix("/mnt/") {
            let 位元 = 餘.as_bytes();
            if 位元.len() == 1 && 位元[0].is_ascii_alphabetic() {
                return format!("{}:/", (位元[0] as char).to_ascii_uppercase());
            }
            if 位元.len() > 1 && 位元[1] == b'/' && 位元[0].is_ascii_alphabetic() {
                let 碟 = (位元[0] as char).to_ascii_uppercase();
                return format!("{}:{}", 碟, &p[6..]);
            }
        }
    }
    p
}

/// Windows 無 Podman 模式沒有容器，容器內的 /app 不存在，
/// 需改用 Git Bash 的路徑寫法（C:/善 → /c/善）。
fn 轉為gitbash路徑(路徑: &str) -> String {
    let p = 轉為windows路徑(路徑);
    if p.len() >= 2 && p.as_bytes()[1] == b':' {
        let 碟 = p.as_bytes()[0].to_ascii_lowercase() as char;
        return format!("/{}{}", 碟, &p[2..]);
    }
    p
}

/// 把工具指令中的 /app 換成實際根目錄。只認 /app 後接邊界字元，
/// 避免把 /application 這類字串誤改。
fn 取代掛載點(指令: &str, 根: &str) -> String {
    if 根 == "/app" {
        return 指令.to_string();
    }
    let mut 出 = String::with_capacity(指令.len());
    let mut 剩 = 指令;
    while let Some(位置) = 剩.find("/app") {
        let 後續 = &剩[位置 + 4..];
        let 是邊界 = 後續
            .chars()
            .next()
            .map(|c| !c.is_alphanumeric() && c != '_')
            .unwrap_or(true);
        出.push_str(&剩[..位置]);
        if 是邊界 {
            出.push_str(根);
        } else {
            出.push_str("/app");
        }
        剩 = 後續;
    }
    出.push_str(剩);
    出
}

/// 尋找可用的 bash（Git Bash）。學校電腦沒有 WSL／Podman 時，
/// 工具指令仍是 bash 語法，必須靠 Git Bash 才跑得動。
/// 找 bash。順序：
///   1. `GIT_BASH` 環境變數（使用者明確指定，優先尊重）
///   2. exe 旁的可攜版 `gitbash\usr\bin\bash.exe`（整合包用，下載即用）
///   3. 系統安裝的 Git for Windows
///   4. PATH 上的 bash
fn 找bash() -> Option<&'static str> {
    static 快取: OnceLock<Option<String>> = OnceLock::new();
    快取
        .get_or_init(|| {
            if let Ok(自訂) = env::var("GIT_BASH")
                && std::path::Path::new(&自訂).is_file() {
                    return Some(自訂);
                }
            // 可攜版：exe 同層的 gitbash\ 或 git\
            if let Ok(執行檔) = std::env::current_exe()
                && let Some(目錄) = 執行檔.parent() {
                    for 子 in ["gitbash", "git"] {
                        for 位置 in ["usr/bin/bash.exe", "bin/bash.exe"] {
                            let 候選 = 目錄.join(子).join(位置);
                            if 候選.is_file() {
                                return Some(候選.to_string_lossy().to_string());
                            }
                        }
                    }
                }
            for 候選 in [
                r"C:\Program Files\Git\bin\bash.exe",
                r"C:\Program Files (x86)\Git\bin\bash.exe",
                r"C:\Program Files\Git\usr\bin\bash.exe",
            ] {
                if std::path::Path::new(候選).is_file() {
                    return Some(候選.to_string());
                }
            }
            let 可用 = std::process::Command::new("bash")
                .args(["-c", "exit 0"])
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            可用.then(|| "bash".to_string())
        })
        .as_deref()
}

/// bash 所在目錄。啟動時要把它補進 PATH，否則可攜版找不到同層的 ls／cat／grep
/// （MSYS2 的 bash 用 `bash -s` 非互動啟動時不會讀 /etc/profile，PATH 完全靠繼承）。
fn bash所在目錄() -> Option<String> {
    let 路徑 = 找bash()?;
    std::path::Path::new(路徑)
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_string_lossy().to_string())
}

/// exe 旁的 `tools\`。目前只放 arduino-cli，之後要加別的命令列工具也放這裡。
fn 工具目錄() -> Option<std::path::PathBuf> {
    let 執行檔 = std::env::current_exe().ok()?;
    let 目錄 = 執行檔.parent()?.join("tools");
    目錄.is_dir().then_some(目錄)
}

/// 整合包有沒有附 arduino-cli
fn 有arduino() -> bool {
    工具目錄()
        .map(|d| d.join("arduino-cli.exe").is_file())
        .unwrap_or(false)
}

/// 是否是 exe 旁帶進來的可攜版（診斷報告用）
fn 是可攜bash() -> bool {
    match (找bash(), std::env::current_exe()) {
        (Some(bash), Ok(執行檔)) => match (std::path::Path::new(bash).parent(), 執行檔.parent()) {
            (Some(b), Some(目錄)) => b.starts_with(目錄),
            _ => false,
        },
        _ => false,
    }
}

/// 掛載後綴判斷：由工具的「宣告意圖」決定，不猜測指令內容。
/// - read_file 語意上純讀 → :ro（OS 層強制唯讀，即使 prompt injection 也寫不進去）
/// - write_file / bash 語意上需要寫入 → 空字串（可寫）
fn 掛載後綴(可寫: bool) -> &'static str {
    if 可寫 { "" } else { ":ro" }
}

/// 把圖片位元組轉成 data URL（OpenAI 的 image_url 直接用這個格式）。
/// 格式靠檔頭判斷，不看副檔名；不是支援的格式回 None。
/// GUI 的貼圖／拖放與 CLI 的「圖」指令共用這一份。
pub fn 圖片資料網址(位元: &[u8]) -> Option<String> {
    let 格式 = if 位元.starts_with(&[0x89, b'P', b'N', b'G']) {
        "png"
    } else if 位元.starts_with(&[0xFF, 0xD8]) {
        "jpeg"
    } else if 位元.starts_with(b"GIF8") {
        "gif"
    } else if 位元.len() > 12 && &位元[0..4] == b"RIFF" && &位元[8..12] == b"WEBP" {
        "webp"
    } else {
        return None;
    };
    Some(format!(
        "data:image/{};base64,{}",
        格式,
        general_purpose::STANDARD.encode(位元)
    ))
}

/// 決定這次要用哪個沙箱映像。
///
/// 1. `container.image` 有設 → 一律用它。這是留給「自建合一映像」的路：
///    例如自己烤一個 rust + python + gcc 都在的 image，就不必再靠指令猜。
/// 2. 沒設 → 依指令猜：出現 cargo／rustc 用 rust 映像，其餘用 python。
///
/// 猜測天生不可靠（`cargo` 字串也可能出現在別的地方），所以只要任務會混用
/// 兩種語言，就該走第 1 條。
fn 選映像(指令: &str) -> String {
    let 通用 = 設定值("container", "image", "CONTAINER_IMAGE", "");
    if !通用.trim().is_empty() {
        return 通用.trim().to_string();
    }
    let 用rust = 指令.contains("cargo") || 指令.contains("rustc");
    if 用rust {
        設定值(
            "container",
            "image_rust",
            "CONTAINER_IMAGE_RUST",
            "docker.io/library/rust:1-slim-bookworm",
        )
    } else {
        設定值(
            "container",
            "image_python",
            "CONTAINER_IMAGE_PYTHON",
            "docker.io/library/python:3.12-slim",
        )
    }
}

/// 找 podman 執行檔：優先使用 exe 旁邊的可攜版（podman\ 或同層），其次 PATH。
/// 整合版 release 會把 podman.exe / gvproxy.exe / win-sshproxy.exe 放在 exe 旁，
/// 使用者就不必另外安裝。
fn 找podman() -> Option<&'static str> {
    static 快取: OnceLock<Option<String>> = OnceLock::new();
    快取
        .get_or_init(|| {
            if let Ok(執行檔) = std::env::current_exe()
                && let Some(目錄) = 執行檔.parent() {
                    for 候選 in [目錄.join("podman").join("podman.exe"), 目錄.join("podman.exe")] {
                        if 候選.is_file() {
                            return Some(候選.to_string_lossy().to_string());
                        }
                    }
                }
            let 可用 = std::process::Command::new("podman")
                .arg("--version")
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            可用.then(|| "podman".to_string())
        })
        .as_deref()
}

/// podman machine 閒置後會自己停掉，導致每個工具呼叫都失敗。
/// 第一次使用時檢查一次，沒跑就啟動（已啟動時幾乎不花時間）。
async fn 確保podman執行中(程式: &str) {
    static 已檢查: OnceLock<()> = OnceLock::new();
    if 已檢查.get().is_some() {
        return;
    }
    // 先看有沒有 machine；完全沒有就得先 init（會下載 VM 映像，第一次比較久）
    let 清單 = tokio::process::Command::new(程式)
        .args(["machine", "list", "--format", "{{.Name}}"])
        .output()
        .await;
    let 有machine = 清單
        .map(|o| !String::from_utf8_lossy(&o.stdout).trim().is_empty())
        .unwrap_or(false);

    if !有machine {
        if let Ok(mut 最近) = 最近容器狀態.lock() {
            *最近 = "首次使用：建立 podman machine（需下載 VM，請稍候數分鐘）".to_string();
        }
        let _ = tokio::time::timeout(
            Duration::from_secs(900),
            tokio::process::Command::new(程式).args(["machine", "init"]).output(),
        )
        .await;
    }

    let 輸出 = tokio::process::Command::new(程式)
        .args(["machine", "list", "--format", "{{.Running}}"])
        .output()
        .await;
    let 執行中 = 輸出
        .map(|o| String::from_utf8_lossy(&o.stdout).contains("true"))
        .unwrap_or(false);
    if !執行中 {
        if let Ok(mut 最近) = 最近容器狀態.lock() {
            *最近 = "啟動 podman machine 中…".to_string();
        }
        let _ = tokio::time::timeout(
            Duration::from_secs(300),
            tokio::process::Command::new(程式).args(["machine", "start"]).output(),
        )
        .await;
    }
    let _ = 已檢查.set(());
}

/// 依 podman 的錯誤文字給出可執行的提示。這幾種錯誤很常見，但原始訊息對使用者沒幫助。
fn 容器錯誤提示(_用wsl: bool, 用podman: bool, 錯誤: &str) -> &'static str {
    if !用podman {
        return "";
    }
    // 這個要排在「Cannot connect」前面：兩種症狀的 stderr 會同時出現，
    // 但這一種重開 machine 才會好，不是單純沒啟動。
    if 錯誤.contains("ssh: rejected: connect failed") || 錯誤.contains("open failed") {
        return "\n\n[提示] podman machine 顯示「執行中」，但 VM 內的 podman 服務沒起來\n\
                （多半是 systemd 使用者 session 掛掉）。依序試：\n\
                1) podman machine stop　然後　podman machine start\n\
                2) 還不行：wsl --shutdown，再 podman machine start\n\
                若只是想馬上幹活，可先切到「WSL + Podman」模式。";
    }
    if 錯誤.contains("Cannot connect to Podman") || 錯誤.contains("unable to connect to Podman socket") {
        return "\n\n[提示] Windows 的 podman machine 沒有啟動。\n\
                請開一個終端機執行：podman machine start\n\
                （若你的 podman 只裝在 WSL 裡，請改用「WSL + Podman」模式）";
    }
    if 錯誤.contains("proxyconnect") || 錯誤.contains("pinging container registry") {
        return "\n\n[提示] 映像拉取失敗。podman machine 是獨立 VM，127.0.0.1 的代理在 VM 內連不到；\n\
                若本機已有該映像可忽略此訊息，否則請在 Podman Desktop 關閉代理，或改用 WSL 模式。";
    }
    ""
}


// ==================================================================
// 執行環境：四種模式的差異全部收在這一個 trait 裡
// ==================================================================
// 以前 `容器執事` 裡有一個 match (用wsl, 用podman)，`建立工具清單`、
// `診斷`、錯誤提示又各自再 match 一次。加第五種環境就得改四個地方。
// 現在每種環境自己回答「我叫什麼、有沒有容器、腳本怎麼跑」，
// 呼叫端只認 trait。

/// 一次執行的命令規格。
pub struct 命令規格 {
    pub 程式: String,
    pub 參數: Vec<String>,
    /// 需要補進子行程的環境變數（可攜 bash 的 PATH 就靠這個）
    pub 額外環境: Vec<(String, String)>,
    pub 模式名: &'static str,
}

pub trait 執行環境 {
    /// 給人看的名稱，會出現在工具描述與診斷報告
    fn 名稱(&self) -> &'static str;
    /// 是否有容器隔離
    fn 有容器(&self) -> bool;
    /// 這個環境現在能不能用；不能用就回一句看得懂的說明
    fn 可用(&self) -> Result<(), String> {
        Ok(())
    }
    /// 有 podman 可用的環境回傳執行檔，容器執事 會先確保 machine 在跑
    fn podman程式(&self) -> Option<&'static str> {
        None
    }
    /// 把「容器內視角的腳本」轉成這個環境真正要跑的內容，並決定工作目錄
    fn 準備腳本(&self, 證據路徑: &str, 腳本: &str) -> (String, Option<String>);
    /// 組出可 spawn 的命令
    fn 組命令(&self, 證據路徑: &str, 映像: &str, 可寫: bool, 含限制: bool) -> 命令規格;
}

fn 資源限制(含限制: bool) -> Vec<String> {
    if 含限制 {
        vec!["--memory=512m".into(), "--cpus=1.0".into()]
    } else {
        Vec::new()
    }
}

/// ① WSL + Podman（預設，隔離最完整）
struct Wsl容器;

impl 執行環境 for Wsl容器 {
    fn 名稱(&self) -> &'static str { "WSL + Podman 容器" }
    fn 有容器(&self) -> bool { true }
    fn 準備腳本(&self, _證據路徑: &str, 腳本: &str) -> (String, Option<String>) {
        // /app 已經掛載好，腳本原樣送進去
        (腳本.to_string(), None)
    }
    fn 組命令(&self, 證據路徑: &str, 映像: &str, 可寫: bool, 含限制: bool) -> 命令規格 {
        let distro = 設定值("container", "wsl_distro", "PODMAN_WSL_DISTRO", "Ubuntu-22.04");
        let 掛載 = format!("{}:/app{}", 轉為wsl路徑(證據路徑), 掛載後綴(可寫));
        let mut 參數: Vec<String> = vec![
            "-d".into(), distro, "--".into(),
            "podman".into(), "run".into(), "--rm".into(), "-i".into(),
        ];
        參數.extend(資源限制(含限制));
        參數.extend(vec![
            "-v".into(), 掛載, "-w".into(), "/app".into(),
            映像.into(), "bash".into(), "-s".into(),
        ]);
        命令規格 {
            程式: "wsl.exe".into(), 參數, 額外環境: Vec::new(),
            模式名: "WSL + Podman 沙箱",
        }
    }
}

/// ② Windows + Podman（用 exe 旁的可攜版或 PATH 上的 podman）
struct Win容器;

impl 執行環境 for Win容器 {
    fn 名稱(&self) -> &'static str { "Windows + Podman 容器" }
    fn 有容器(&self) -> bool { true }
    fn podman程式(&self) -> Option<&'static str> { 找podman() }
    fn 準備腳本(&self, _證據路徑: &str, 腳本: &str) -> (String, Option<String>) {
        (腳本.to_string(), None)
    }
    fn 組命令(&self, 證據路徑: &str, 映像: &str, 可寫: bool, 含限制: bool) -> 命令規格 {
        // Podman 以 ':' 切分掛載來源與目標，磁碟符的冒號必須靠正斜線路徑才不會被誤判
        let 來源 = 轉為windows路徑(證據路徑);
        let 掛載 = format!("{}:/app{}", 來源, 掛載後綴(可寫));
        let mut 參數: Vec<String> = vec!["run".into(), "--rm".into(), "-i".into()];
        參數.extend(資源限制(含限制));
        參數.extend(vec![
            "-v".into(), 掛載, "-w".into(), "/app".into(),
            映像.into(), "bash".into(), "-s".into(),
        ]);
        命令規格 {
            程式: 找podman().unwrap_or("podman").to_string(),
            參數, 額外環境: Vec::new(),
            模式名: "Windows + Podman 沙箱",
        }
    }
}

/// ③ WSL 無容器：在 WSL 內直接跑，沒有隔離
struct Wsl裸機;

impl 執行環境 for Wsl裸機 {
    fn 名稱(&self) -> &'static str { "WSL 本機（無沙箱）" }
    fn 有容器(&self) -> bool { false }
    fn 準備腳本(&self, 證據路徑: &str, 腳本: &str) -> (String, Option<String>) {
        // wsl.exe 的 current_dir 不會作用到 WSL 內部，只能自己 cd
        let 根 = 轉為wsl路徑(證據路徑);
        (format!("cd '{}' && {}", 根, 取代掛載點(腳本, &根)), None)
    }
    fn 組命令(&self, _證據路徑: &str, _映像: &str, _可寫: bool, _含限制: bool) -> 命令規格 {
        let distro = 設定值("container", "wsl_distro", "PODMAN_WSL_DISTRO", "Ubuntu-22.04");
        命令規格 {
            程式: "wsl.exe".into(),
            參數: vec!["-d".into(), distro, "--".into(), "bash".into(), "-s".into()],
            額外環境: Vec::new(),
            模式名: "WSL 本機（無沙箱）",
        }
    }
}

/// ④ Windows 無容器：靠 Git Bash（優先 exe 旁的可攜版）
struct WinBash;

impl 執行環境 for WinBash {
    fn 名稱(&self) -> &'static str { "Windows 本機（Git Bash，無沙箱）" }
    fn 有容器(&self) -> bool { false }
    fn 可用(&self) -> Result<(), String> {
        if 找bash().is_some() {
            return Ok(());
        }
        Err("[錯誤] Windows 無 Podman 模式需要 bash（工具指令為 bash 語法，cmd 無法執行）。\n\
             發行包若附了 gitbash\\ 就在 exe 同層，確認它沒被搬走；\
             或安裝 Git for Windows、設環境變數 GIT_BASH 指向 bash.exe；\
             也可以切換為 WSL 模式。"
            .to_string())
    }
    fn 準備腳本(&self, 證據路徑: &str, 腳本: &str) -> (String, Option<String>) {
        let 根 = 轉為gitbash路徑(證據路徑);
        (取代掛載點(腳本, &根), Some(轉為windows路徑(證據路徑)))
    }
    fn 組命令(&self, _證據路徑: &str, _映像: &str, _可寫: bool, _含限制: bool) -> 命令規格 {
        // 可攜版 bash 用 `bash -s` 非互動啟動時不讀 /etc/profile，PATH 完全靠繼承；
        // 不補它自己的 usr\bin，ls／cat／grep 會全部找不到。
        let mut 路徑們: Vec<String> = Vec::new();
        if let Some(目錄) = bash所在目錄() {
            路徑們.push(目錄);
        }
        // exe 旁的 tools\（目前放 arduino-cli），讓模型直接打 `arduino-cli` 就好
        if let Some(目錄) = 工具目錄() {
            路徑們.push(目錄.to_string_lossy().to_string());
        }
        let mut 額外環境 = Vec::new();
        if !路徑們.is_empty() {
            let 既有 = std::env::var("PATH").unwrap_or_default();
            路徑們.push(既有);
            額外環境.push(("PATH".to_string(), 路徑們.join(";")));
        }
        命令規格 {
            程式: 找bash().unwrap_or("bash").to_string(),
            參數: vec!["-s".into()],
            額外環境,
            模式名: "Windows 本機（Git Bash，無沙箱）",
        }
    }
}

/// 依目前設定挑一個環境實作
pub fn 當前環境() -> Box<dyn 執行環境> {
    match 環境狀態() {
        (true, true) => Box::new(Wsl容器),
        (false, true) => Box::new(Win容器),
        (true, false) => Box::new(Wsl裸機),
        (false, false) => Box::new(WinBash),
    }
}

// ==================================================================
// 開機環境自動探測與一鍵安全降級
// ==================================================================

/// 檢查 WSL 與指定發行版是否可用
fn wsl可用() -> bool {
    let distro = 設定值("container", "wsl_distro", "PODMAN_WSL_DISTRO", "Ubuntu-22.04");
    let mut cmd = std::process::Command::new("wsl.exe");
    cmd.args(["-d", &distro, "--", "true"]);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    cmd.output().map(|o| o.status.success()).unwrap_or(false)
}

/// 檢查 WSL 內部是否安裝了 podman
fn wsl內podman可用() -> bool {
    let distro = 設定值("container", "wsl_distro", "PODMAN_WSL_DISTRO", "Ubuntu-22.04");
    let mut cmd = std::process::Command::new("wsl.exe");
    cmd.args(["-d", &distro, "--", "command", "-v", "podman"]);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    cmd.output().map(|o| o.status.success()).unwrap_or(false)
}

/// 開機自動探測：若當前設定的執行環境無法使用，依隔離強度由高到低自動降級。
/// 回傳 `Some(說明文字)` 代表發生了自動降級（供 CLI/GUI 顯示提示）；`None` 代表原環境正常可用。
pub fn 自動探測並降級環境() -> Option<String> {
    let (原wsl, 原podman) = 環境狀態();
    // 1. 先檢查目前設定的環境是否已經可用，可用就直接放行
    let 目前可用 = match (原wsl, 原podman) {
        (true, true) => wsl可用() && wsl內podman可用(),
        (false, true) => 找podman().is_some(),
        (true, false) => wsl可用(),
        (false, false) => 找bash().is_some(),
    };
    if 目前可用 {
        return None;
    }
    // 2. 目前設定不可用，依序尋找最佳替代方案
    let (新wsl, 新podman, 原因) = if wsl可用() && wsl內podman可用() {
        (true, true, "偵測到 WSL + Podman 可用，已自動切換為完整容器沙箱")
    } else if 找podman().is_some() {
        (false, true, "WSL 不可用，已自動降級為 Windows + Podman 容器沙箱")
    } else if wsl可用() {
        (true, false, "未偵測到 Podman，已自動降級為 WSL 本機模式")
    } else if 找bash().is_some() {
        (false, false, "未偵測到 WSL 與 Podman，已自動降級為 Windows Git Bash 模式")
    } else {
        // 連 Git Bash 都沒有時，仍切到 (false, false) 讓 read_file/write_file 原生檔案 API 保持可用
        (false, false, "警告：未偵測到任何虛擬化或 Bash 環境，僅保留原生檔案讀寫功能")
    };
    // 3. 更新記憶體狀態並寫回 config.json，確保後續工具呼叫與 GUI 下拉選單同步
    設環境(新wsl, 新podman);

    Some(format!(
        "[環境自適應] {}（原設定：{}+{} → 現用：{}+{}）",
        原因,
        if 原wsl { "WSL" } else { "Win" },
        if 原podman { "Podman" } else { "無沙箱" },
        if 新wsl { "WSL" } else { "Win" },
        if 新podman { "Podman" } else { "無沙箱" },
    ))
}

async fn 容器執事(證據路徑: &str, 映像: &str, 容器內指令: &str, 可寫: bool) -> String {
    let 環境 = 當前環境();
    let (用wsl, 用podman) = 環境狀態();
    // 先確認工作目錄真的存在。否則 podman／wsl 只會丟一句模糊的
    // "No such file or directory"，看不出是路徑設錯還是環境壞掉。
    if let Some(錯誤) = 工作目錄錯誤(證據路徑) {
        容器失敗次數.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut 最近) = 最近容器狀態.lock() {
            *最近 = "啟動失敗（工作目錄不存在）".to_string();
        }
        return 錯誤;
    }
    if let Err(訊息) = 環境.可用() {
        容器失敗次數.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut 最近) = 最近容器狀態.lock() {
            *最近 = "啟動失敗（環境不可用）".to_string();
        }
        return 訊息;
    }
    // Windows + Podman：優先用 exe 旁的可攜版，並確認 machine 在執行中
    if let Some(程式) = 環境.podman程式() {
        確保podman執行中(程式).await;
    }
    // 腳本一律走 stdin（bash -s），不再當命令列參數傳：
    // Windows 命令列上限 32767 字元，寫大檔案時內容塞進去會被截斷，
    // 症狀就是 bash 收到殘缺腳本、報 "unexpected EOF while looking for matching '".
    let (腳本, 起始目錄) = 環境.準備腳本(證據路徑, 容器內指令);

    let 熔斷秒數: u64 = 設定值("container", "timeout_secs", "CONTAINER_TIMEOUT_SECS", "160")
        .parse().unwrap_or(190);
    容器執行次數.fetch_add(1, Ordering::Relaxed);
    // 已經確定這個環境不支援 cgroup 時，就別再帶限制去撞一次失敗的啟動
    let mut 退讓 = !CGROUP可用.load(Ordering::Relaxed);
    loop {
        let 規格 = 環境.組命令(證據路徑, 映像, 可寫, !退讓);
        let 模式名 = 規格.模式名;
        if let Ok(mut 最近) = 最近容器狀態.lock() {
            *最近 = if 退讓 {
                format!("執行中（{}，已停用資源限制）", 模式名)
            } else {
                format!("執行中（{}）", 模式名)
            };
        }
        let mut 命令 = tokio::process::Command::new(&規格.程式);
        命令
            .args(&規格.參數)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        for (鍵, 值) in &規格.額外環境 {
            命令.env(鍵, 值);
        }
        if let Some(目錄) = 起始目錄.as_ref() {
            命令.current_dir(目錄);
        }
        let 腳本參照 = &腳本;
        let 執行 = async move {
            use tokio::io::AsyncWriteExt;
            let mut 子 = 命令.spawn()?;
            if let Some(mut 進) = 子.stdin.take() {
                let _ = 進.write_all(腳本參照.as_bytes()).await;
                let _ = 進.shutdown().await;
            }
            子.wait_with_output().await
        };
        match tokio::time::timeout(std::time::Duration::from_secs(熔斷秒數), 執行).await {
            Ok(Ok(輸出)) => {
                let 標準輸出 = String::from_utf8_lossy(&輸出.stdout);
                let 標準錯誤 = String::from_utf8_lossy(&輸出.stderr);
                let 狀態碼 = 輸出.status.code().unwrap_or(-1);
                // cgroup 不可用時 --memory/--cpus 會讓 podman 啟動即失敗；
                // 移除限制再試一次，總比整個沙箱不能用好。
                if 狀態碼 != 0 && !退讓 && 標準錯誤.contains("cgroup") {
                    退讓 = true;
                    // 記下來：同一台機器後續的容器呼叫直接跳過限制，省掉一次白跑
                    CGROUP可用.store(false, Ordering::Relaxed);
                    continue;
                }
                if 狀態碼 == 0 {
                    容器成功次數.fetch_add(1, Ordering::Relaxed);
                    if let Ok(mut 最近) = 最近容器狀態.lock() {
                        *最近 = format!("已結束（{}，執行成功）", 模式名);
                    }
                    let 備註 = if 退讓 {
                        "\n[注意] 此環境不支援 cgroup 資源限制，本次未套用 --memory／--cpus"
                    } else {
                        ""
                    };
                    break format!("執行成功 (狀態碼 0):\n{}{}", 標準輸出, 備註);
                } else {
                    容器失敗次數.fetch_add(1, Ordering::Relaxed);
                    if let Ok(mut 最近) = 最近容器狀態.lock() {
                        *最近 = format!("已結束（{}，執行失敗）", 模式名);
                    }
                    break format!(
                        "執行失敗 (狀態碼 {}):\n標準輸出:\n{}\n標準錯誤:\n{}{}",
                        狀態碼,
                        標準輸出,
                        標準錯誤,
                        容器錯誤提示(用wsl, 用podman, &標準錯誤)
                    );
                }
            }
            Ok(Err(e)) => {
                容器失敗次數.fetch_add(1, Ordering::Relaxed);
                if let Ok(mut 最近) = 最近容器狀態.lock() {
                    *最近 = "啟動失敗".to_string();
                }
                break format!("無法啟動 {} : {}", 模式名, e);
            }
            Err(_) => {
                容器熔斷次數.fetch_add(1, Ordering::Relaxed);
                if let Ok(mut 最近) = 最近容器狀態.lock() {
                    *最近 = format!("已熔斷（{}，超過 {} 秒）", 模式名, 熔斷秒數);
                }
                break format!(
                    "[熔斷] {} 執行超過 {} 秒已強制終止（無窮迴圈防護）",
                    模式名, 熔斷秒數
                );
            }
        }
    }
}

pub async fn 執行網頁搜索(用戶: &Client, 查詢: &str, 最大筆數: u32) -> 結局<String> {
    let 首選 = 設定值("", "search_provider", "WEB_SEARCH_PROVIDER", "auto")
        .trim().to_ascii_lowercase();

    let mut 錯誤: Vec<String> = Vec::new();

    if 首選 == "auto" || 首選 == "ollama" {
        match 搜索_ollama(用戶, 查詢, 最大筆數).await {
            Ok(文) => return Ok(文),
            Err(e) => 錯誤.push(format!("Ollama：{}", e)),
        }
    }
    if 首選 == "auto" || 首選 == "deepseek" {
        match 搜索_deepseek(用戶, 查詢, 最大筆數).await {
            Ok(文) => return Ok(文),
            Err(e) => 錯誤.push(format!("DeepSeek：{}", e)),
        }
    }

    Err(format!("所有搜尋來源皆失敗 → {}", 錯誤.join("；")).into())
}

async fn 搜索_ollama(用戶: &Client, 查詢: &str, 最大筆數: u32) -> 結局<String> {
    let 金鑰 = 設定值("ollama", "api_key", "OLLAMA_API_KEY", "");
    if 金鑰.trim().is_empty() {
        return Err("未設定 api_key".into());
    }
    let 端點 = 修剪尾斜線(&設定值("ollama", "search_url", "OLLAMA_SEARCH_URL", "https://ollama.com/api"));
    let 回應 = 用戶
        .post(format!("{}/web_search", 端點))
        .bearer_auth(金鑰)
        .json(&json!({"query": 查詢, "max_results": 最大筆數.max(1).min(10)}))
        .send().await?;
    if !回應.status().is_success() {
        let 狀態 = 回應.status();
        let 內文 = 回應.text().await.unwrap_or_default();
        return Err(format!("HTTP {} {}", 狀態, 內文.chars().take(120).collect::<String>()).into());
    }
    let 值: Value = 回應.json().await?;
    let 結果陣列 = 值.get("results").and_then(Value::as_array).ok_or("回傳缺少 results")?;
    Ok(格式化搜索結果(結果陣列))
}

async fn 搜索_deepseek(用戶: &Client, 查詢: &str, 最大筆數: u32) -> 結局<String> {
    let 金鑰 = 設定值("deepseek", "api_key", "DEEPSEEK_API_KEY", "");
    if 金鑰.trim().is_empty() {
        return Err("未設定 api_key".into());
    }
    let 端點 = 修剪尾斜線(&設定值("deepseek", "search_url", "DEEPSEEK_SEARCH_URL", "https://api.deepseek.com/v1/tools"));
    let 回應 = 用戶
        .post(format!("{}/search", 端點))
        .bearer_auth(金鑰)
        .json(&json!({"query": 查詢, "count": 最大筆數.max(1).min(10), "need_content": true}))
        .send().await?;
    if !回應.status().is_success() {
        let 狀態 = 回應.status();
        let 內文 = 回應.text().await.unwrap_or_default();
        return Err(format!("HTTP {} {}", 狀態, 內文.chars().take(120).collect::<String>()).into());
    }
    let 值: Value = 回應.json().await?;
    let 結果陣列 = 值.get("results").and_then(Value::as_array).ok_or("回傳缺少 results")?;
    Ok(格式化搜索結果(結果陣列))
}

fn 格式化搜索結果(結果陣列: &[Value]) -> String {
    let 摘要: Vec<String> = 結果陣列.iter().map(|r| {
        let 標題 = r.get("title").and_then(Value::as_str).unwrap_or("");
        let 網址 = r.get("url").and_then(Value::as_str).unwrap_or("");
        let 內容 = r.get("content").and_then(Value::as_str)
            .or_else(|| r.get("snippet").and_then(Value::as_str)).unwrap_or("");
        let 內容: String = 內容.chars().take(1500).collect();
        format!("【{}】{}
{}
", 標題, 網址, 內容)
    }).collect();
    if 摘要.is_empty() { "（搜尋無結果）".to_string() } else { 摘要.join("
") }
}

/// 穩定的字串雜湊（同一個字串永遠同值，給狀態追蹤用）
fn 雜湊字串(文: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    文.hash(&mut h);
    h.finish()
}

/// 粗略判斷工具結果是不是錯誤訊息（給狀態追蹤用）
pub(crate) fn 像錯誤(結果: &str) -> bool {
    let 文 = 結果.trim();
    if 文.is_empty() {
        return false;
    }
    const 關鍵: [&str; 12] = [
        "[阻斷]", "[攔截]", "[錯誤]", "[未知工具]", "[MCP 錯誤]", "失敗", "不存在", "未提供",
        "error", "Error", "not found", "command not found",
    ];
    關鍵.iter().any(|k| 文.contains(k))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum 重複判斷 {
    正常,
    重複動作,
    重複錯誤,
}

/// 狀態雜湊追蹤：偵測模型是否在原地打轉（同一工具同參數、或同一段錯誤重複兩次）。
/// GUI 與 CLI 共用（原本寫死在 GUI 裡，CLI 沒有這道保護）。
#[derive(Default)]
pub struct 狀態追蹤 {
    呼叫: std::collections::HashMap<u64, u32>,
    錯誤: std::collections::HashMap<u64, u32>,
}

impl 狀態追蹤 {
    /// 執行工具「之前」呼叫；回傳 `重複動作` 代表該中斷（呼叫端不要執行）
    pub fn 記錄呼叫(&mut self, 工具名: &str, 參數: &str) -> 重複判斷 {
        let 鍵 = 雜湊字串(&format!("{}|{}", 工具名, 參數));
        let 次 = self.呼叫.entry(鍵).or_insert(0);
        *次 += 1;
        if *次 >= 2 { 重複判斷::重複動作 } else { 重複判斷::正常 }
    }

    /// 執行工具「之後」呼叫；回傳 `重複錯誤` 代表該中斷
    pub fn 記錄結果(&mut self, 結果: &str) -> 重複判斷 {
        if !像錯誤(結果) {
            return 重複判斷::正常;
        }
        let 鍵 = 雜湊字串(結果);
        let 次 = self.錯誤.entry(鍵).or_insert(0);
        *次 += 1;
        if *次 >= 2 { 重複判斷::重複錯誤 } else { 重複判斷::正常 }
    }
}

/// 判斷錯誤是不是後端限流（HTTP 429）。這類錯誤可以等一下再重試。
pub fn 是限流(訊息: &str) -> bool {
    let 低 = 訊息.to_ascii_lowercase();
    訊息.contains("HTTP 429") || 低.contains("too many requests") || 低.contains("rate limit")
}

/// 從錯誤訊息裡猜出該等幾秒：優先讀 `[Retry-After: N 秒]`，
/// 其次看像 Coarena 這種直接寫在 body 裡的 "try again in 44s"。
pub fn 限流等待秒數(訊息: &str) -> Option<u64> {
    if let Some(位) = 訊息.find("[Retry-After:") {
        let 尾 = &訊息[位 + "[Retry-After:".len()..];
        let 數字: String = 尾.trim_start().chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(秒) = 數字.parse::<u64>() {
            return Some(秒);
        }
    }
    let 低 = 訊息.to_ascii_lowercase();
    if let Some(位) = 低.find("try again in ") {
        let 尾 = &低[位 + "try again in ".len()..];
        let 數字: String = 尾.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(秒) = 數字.parse::<u64>() {
            return Some(秒);
        }
    }
    None
}

/// 判斷後端的錯誤訊息是不是「上下文超過模型窗口」——這類錯誤可以降預算重試
pub fn 是上下文過長(訊息: &str) -> bool {
    let 小 = 訊息.to_ascii_lowercase();
    const 關鍵: [&str; 12] = [
        "context length", "context_length", "context window", "context_length_exceeded",
        "exceeds the context", "exceeds context", "input is too long", "too many tokens",
        "reduce the length", "num_ctx", "maximum context", "context size",
    ];
    關鍵.iter().any(|k| 小.contains(k))
}

/// 從模型的純文字裡解析 `<tool_call>` 區塊，回傳 [(工具名, 參數 JSON 字串)]。
///
/// 小模型（特別是 3B 本地模型）有時會把工具呼叫直接寫在正文，後端沒解析出來，
/// 結果 tool_calls 是空的、正文卻露著標籤。支援兩種格式：
/// JSON：`<tool_call>{"name":"f","arguments":{...}}</tool_call>`
/// XML：`<tool_call><function=f><parameter=k>v</parameter></function></tool_call>`
pub fn 解析內嵌工具呼叫(文字: &str) -> Vec<(String, String)> {
    let mut 出 = Vec::new();
    let mut 其餘 = 文字;
    while let Some(起) = 其餘.find("<tool_call>") {
        let 內文起 = 起 + "<tool_call>".len();
        let Some(終) = 其餘[內文起..].find("</tool_call>") else {
            break;
        };
        if let Some(對) = 解析單一工具區塊(其餘[內文起..內文起 + 終].trim()) {
            出.push(對);
        }
        其餘 = &其餘[內文起 + 終 + "</tool_call>".len()..];
    }
    出
}

/// 把 `<tool_call>...</tool_call>` 區塊從正文去掉，回傳剩下的自然語言部分
pub fn 去除工具呼叫區塊(文字: &str) -> String {
    let mut 出 = String::new();
    let mut 其餘 = 文字;
    while let Some(起) = 其餘.find("<tool_call>") {
        出.push_str(&其餘[..起]);
        let 內文起 = 起 + "<tool_call>".len();
        match 其餘[內文起..].find("</tool_call>") {
            Some(終) => 其餘 = &其餘[內文起 + 終 + "</tool_call>".len()..],
            None => return 出.trim().to_string(),
        }
    }
    出.push_str(其餘);
    出.trim().to_string()
}

fn 解析單一工具區塊(區塊: &str) -> Option<(String, String)> {
    let 區塊 = 區塊.trim();
    if 區塊.starts_with('{') {
        let 值: Value = serde_json::from_str(區塊).ok()?;
        let 名 = 值.get("name").and_then(Value::as_str)?.trim().to_string();
        if 名.is_empty() {
            return None;
        }
        let 參 = match 值.get("arguments") {
            Some(Value::String(s)) => {
                if serde_json::from_str::<Value>(s).is_ok() {
                    s.clone()
                } else {
                    json!(s).to_string()
                }
            }
            Some(v) => v.to_string(),
            None => "{}".to_string(),
        };
        return Some((名, 參));
    }

    // XML：從 <function=...> 開始找
    let 開 = 區塊.find("<function=")?;
    let 名起 = 開 + "<function=".len();
    let 名終 = 區塊[名起..].find('>')?;
    let 名 = 區塊[名起..名起 + 名終].trim().to_string();
    if 名.is_empty() {
        return None;
    }
    let mut 參數 = serde_json::Map::new();
    let mut 其餘 = &區塊[名起 + 名終 + 1..];
    while let Some(p起) = 其餘.find("<parameter=") {
        let k起 = p起 + "<parameter=".len();
        let k終 = 其餘[k起..].find('>')?;
        let 鍵 = 其餘[k起..k起 + k終].trim().to_string();
        let 值起 = k起 + k終 + 1;
        let 值終 = 其餘[值起..].find("</parameter>")?;
        let 原始值 = 其餘[值起..值起 + 值終].trim();
        let 值: Value = serde_json::from_str(原始值).unwrap_or_else(|_| json!(原始值));
        參數.insert(鍵, 值);
        其餘 = &其餘[值起 + 值終 + "</parameter>".len()..];
    }
    Some((名, Value::Object(參數).to_string()))
}

/// 停止旗標：GUI 按下「機關停擺」時設為 true，串流迴圈看到就收手（保留已生成的部分）。
static 停止旗標: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn 設停止(值: bool) {
    停止旗標.store(值, std::sync::atomic::Ordering::Relaxed);
}

pub fn 已停止() -> bool {
    停止旗標.load(std::sync::atomic::Ordering::Relaxed)
}

/// 等 `未來` 完成；期間若「機關停擺」被按下就立刻回傳 `None`。
///
/// 不能只在「收到下一個片段」時檢查旗標——後端若無視 stream 直接回整包 JSON、
/// 或正在等回應標頭／等下一塊，旗標就永遠輪不到檢查，按鈕等於沒反應。
/// 用 select! + 80ms 輪詢，任何等待點都能被中斷。
pub(crate) async fn 等或停止<F: std::future::Future>(未來: F) -> Option<F::Output> {
    tokio::pin!(未來);
    loop {
        if 已停止() {
            return None;
        }
        tokio::select! {
            結果 = &mut 未來 => return Some(結果),
            _ = tokio::time::sleep(std::time::Duration::from_millis(80)) => {}
        }
    }
}

/// 串流事件：模型邊生成邊送來的片段。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum 串流事件 {
    內容(String),
    推理(String),
}

/// 串流回應的累加器。
///
/// 有些伺服器（尤其是只實作 SSE 的本地推理引擎）不支援非串流請求，
/// 但下游（Message 解析、工具呼叫）只認得「一整包」的回應。
/// 所以這裡把 delta 一片片黏回一般回應的形狀，讓上層完全不必知道自己是不是串流來的。
#[derive(Default)]
struct 串流累加 {
    內容: String,
    推理: String,
    工具: Vec<Value>,
    結束原因: String,
    用量: Option<Value>,
    /// 串流中途收到的錯誤事件（OpenRouter 這類閘道會用 HTTP 200 的 SSE 送 error）
    錯誤: Option<String>,
}

/// 把 SSE 裡的 error 物件轉成一行人看得懂的字。
/// OpenRouter 格式：{"error":{"code":502,"message":"Provider returned error","metadata":{"raw":"..."}}}
fn 格式化串流錯誤(錯: &Value) -> String {
    if let Some(文字) = 錯.as_str() {
        return 文字.to_string();
    }
    let 訊息 = 錯.get("message").and_then(Value::as_str).unwrap_or("");
    let 碼 = 錯.get("code").and_then(|c| {
        c.as_i64()
            .map(|n| n.to_string())
            .or_else(|| c.as_str().map(str::to_string))
    });
    let 中繼 = 錯
        .pointer("/metadata/raw")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut 出 = String::new();
    if let Some(碼) = 碼 {
        出.push_str(&format!("[{}] ", 碼));
    }
    if !訊息.is_empty() {
        出.push_str(訊息);
    }
    if !中繼.is_empty() && 中繼 != 訊息 {
        出.push_str(&format!("（{}）", 中繼));
    }
    if 出.is_empty() { 錯.to_string() } else { 出 }
}

impl 串流累加 {
    /// 吃一行 `data: {...}` 的內容；回傳 true 代表收到 [DONE]
    #[allow(dead_code)] // 測試與未來不帶回呼的場合用
    fn 吃(&mut self, 資料: &str) -> bool {
        self.吃帶回呼(資料, &mut |_| {})
    }

    /// 同 `吃`，但把增量即時交給 `回呼`（GUI／CLI 用來逐字顯示）
    fn 吃帶回呼(&mut self, 資料: &str, 回呼: &mut dyn FnMut(串流事件)) -> bool {
        if 資料.trim() == "[DONE]" {
            return true;
        }
        let Ok(值) = serde_json::from_str::<Value>(資料) else {
            return false;
        };
        // 有些後端（OpenRouter 免費模型、代理閘道）在 HTTP 200 的 SSE 裡送錯誤事件：
        //   data: {"error":{"code":502,"message":"Provider returned error"}}
        // 以前因為沒有 /choices/0 被默默丟掉，上層只看到「模型未回傳文字」卻不知原因。
        if let Some(錯) = 值.get("error") {
            self.錯誤 = Some(格式化串流錯誤(錯));
            return true;
        }
        if let Some(用量) = 值.get("usage").filter(|u| !u.is_null()) {
            self.用量 = Some(用量.clone());
        }
        let Some(選擇) = 值.pointer("/choices/0") else {
            return false;
        };
        if let Some(因) = 選擇.get("finish_reason").and_then(Value::as_str)
            && !因.is_empty() {
                self.結束原因 = 因.to_string();
            }
        let Some(差) = 選擇.get("delta") else {
            return false;
        };
        if let Some(文) = 差.get("content").and_then(Value::as_str)
            && !文.is_empty()
        {
            self.內容.push_str(文);
            回呼(串流事件::內容(文.to_string()));
        }
        // DeepSeek 這類會把思考過程分開送（欄位 reasoning_content）；
        // Ollama 的 OpenAI 相容層用 reasoning，兩個都認。
        if let Some(文) = 差
            .get("reasoning_content")
            .and_then(Value::as_str)
            .or_else(|| 差.get("reasoning").and_then(Value::as_str))
            && !文.is_empty()
        {
            self.推理.push_str(文);
            回呼(串流事件::推理(文.to_string()));
        }
        if let Some(呼叫組) = 差.get("tool_calls").and_then(Value::as_array) {
            for 呼叫 in 呼叫組 {
                let 序 = 呼叫.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                while self.工具.len() <= 序 {
                    self.工具.push(json!({
                        "id": "", "type": "function",
                        "function": { "name": "", "arguments": "" }
                    }));
                }
                let 目標 = &mut self.工具[序];
                if let Some(id) = 呼叫.get("id").and_then(Value::as_str)
                    && !id.is_empty() {
                        目標["id"] = json!(id);
                    }
                // name 通常只送一次完整值，但少數實作會切片送；相同就別重複疊
                if let Some(名) = 呼叫.pointer("/function/name").and_then(Value::as_str) {
                    let 舊 = 目標["function"]["name"].as_str().unwrap_or("").to_string();
                    if 舊.is_empty() {
                        目標["function"]["name"] = json!(名);
                    } else if 名 != 舊 {
                        目標["function"]["name"] = json!(format!("{}{}", 舊, 名));
                    }
                }
                // arguments 一定是切片累加，這是工具呼叫在串流下最容易出錯的地方
                if let Some(參) = 呼叫.pointer("/function/arguments").and_then(Value::as_str) {
                    let 舊 = 目標["function"]["arguments"].as_str().unwrap_or("");
                    目標["function"]["arguments"] = json!(format!("{}{}", 舊, 參));
                }
            }
        }
        false
    }

    fn 組裝(&self) -> Value {
        let mut 訊息 = json!({ "role": "assistant", "content": self.內容 });
        if !self.推理.is_empty() {
            訊息["reasoning_content"] = json!(self.推理);
        }
        if !self.工具.is_empty() {
            訊息["tool_calls"] = json!(self.工具);
        }
        let mut 回 = json!({
            "choices": [{ "message": 訊息, "finish_reason": self.結束原因 }]
        });
        if let Some(用量) = &self.用量 {
            回["usage"] = 用量.clone();
        }
        回
    }
}

/// 把請求體改成串流模式
fn 開啟串流(體: Vec<u8>) -> 結局<Vec<u8>> {
    let mut 根: Value = serde_json::from_slice(&體)?;
    根["stream"] = json!(true);
    Ok(serde_json::to_vec(&根)?)
}

/// 讀完整個 SSE 串流，黏回一般回應的 JSON；每個增量同時交給回呼。
async fn 收集串流(
    mut 回應: reqwest::Response,
    回呼: &mut dyn FnMut(串流事件),
) -> 結局<Vec<u8>> {
    let mut 累加 = 串流累加::default();
    let mut 緩衝: Vec<u8> = Vec::new();
    loop {
        // 使用者按了「機關停擺」：停止讀取，已收到的部分照樣交出去
        if 已停止() {
            break;
        }
        let 塊 = match 等或停止(回應.chunk()).await {
            Some(Ok(Some(b))) => b,
            Some(Ok(None)) => break,
            Some(Err(e)) => return Err(e.into()),
            None => break,
        };
        緩衝.extend_from_slice(&塊);
        while let Some(換行) = 緩衝.iter().position(|b| *b == b'\n') {
            let 行: Vec<u8> = 緩衝.drain(..=換行).collect();
            let 行 = String::from_utf8_lossy(&行);
            let 行 = 行.trim();
            if 行.is_empty() || 行.starts_with(':') {
                continue;
            }
            let Some(資料) = 行.strip_prefix("data:") else {
                continue;
            };
            if 累加.吃帶回呼(資料.trim(), 回呼) {
                if let Some(錯) = 累加.錯誤.clone() {
                    return Err(format!("後端串流錯誤：{}", 錯).into());
                }
                return Ok(serde_json::to_vec(&累加.組裝())?);
            }
        }
    }
    if let Some(錯) = 累加.錯誤.clone() {
        return Err(format!("後端串流錯誤：{}", 錯).into());
    }
    // 沒收到 [DONE] 就斷線：已收到的內容照樣交出去，總比整段丟掉好
    Ok(serde_json::to_vec(&累加.組裝())?)
}

/// 所有後端共用的 HTTP 傳輸層；適配器只負責給出端點、標頭與格式翻譯。
///
/// 非串流包裝（內部直接轉呼叫 `寄柬串流`）；GUI 走的是 `寄柬串流`，CLI 兩者皆可。
#[allow(dead_code)] // 不串流的包裝，保留給未來或外部呼叫
pub async fn 寄柬(
    用戶: &Client,
    適配器: &dyn 後端適配器,
    請求: &對話請求<'_>,
) -> 結局<Vec<u8>> {
    寄柬串流(用戶, 適配器, 請求, &mut |_| {}).await
}

/// 同 `寄柬`，但把模型邊生成邊送來的片段即時交給 `回呼`（真正的流式輸出）。
///
/// 請求一律以 SSE（`stream: true`）送出。若後端無視 stream 直接回一整包 JSON
/// （Content-Type 不是 text/event-stream），就照非串流處理，回呼不會被呼叫。
///
/// GUI 對應：`gui.rs` 的背景工作執行緒送訊息時呼叫的就是這個函式（`adapter::寄柬串流`），
/// 串流片段透過回報通道（`回報::串流片段`）送回主執行緒即時顯示。
pub async fn 寄柬串流(
    用戶: &Client,
    適配器: &dyn 後端適配器,
    請求: &對話請求<'_>,
    回呼: &mut dyn FnMut(串流事件),
) -> 結局<Vec<u8>> {
    if 已停止() {
        return Err("已停止生成".into());
    }
    // 每次發請求前確認本機引擎還活著（WSL 可能中途重啟讓它消失）。
    // 已就緒時只是一個 TCP 探測（<1ms）；非本機端點直接略過。
    // GUI 的送出流程（gui.rs 背景執行緒 → 寄柬串流）也會經過這裡，所以 GUI 不必另外呼叫。
    if let Err(e) = 確保本機引擎執行中(適配器).await {
        eprintln!("[警告] {}", e);
    }

    let 逾時秒數: u64 = 設定值("", "timeout_secs", "AI_TIMEOUT_SECS", "300")
        .parse()
        .unwrap_or(300);

    // 工具開關在傳輸層統一守門：即使呼叫端傳了 tools，off/auto(false) 也不會送出去
    let 體 = 適配器.編碼請求(請求)?;
    let 體 = 注入教學提示(體)?;
    let 體 = 注入思考參數(體, 適配器.思考風格())?;
    let 體 = if 適配器.送出工具() {
        體
    } else {
        濾為純文字請求(體)?
    };

    // 一律用 SSE：才能邊收邊顯示。收到的 delta 照樣會黏回一整包，
    // 上層的訊息解析與工具執行不必知道自己是不是串流來的。
    let 體 = 開啟串流(體)?;

    let mut 柬 = 用戶
        .post(適配器.端點())
        .timeout(Duration::from_secs(逾時秒數))
        .body(體);

    for (名, 值) in 適配器.標頭()? {
        柬 = 柬.header(名, 值);
    }

    let 善 = match 等或停止(柬.send()).await {
        Some(Ok(r)) => r,
        Some(Err(e)) => return Err(e.into()),
        None => return Err("已停止生成".into()),
    };
    let 狀態 = 善.status();
    if !狀態.is_success() {
        // 429 這類限流回應通常會帶 Retry-After；記在錯誤訊息裡，上層才能照著等而不是盲目重試。
        let 重試秒數 = 善
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok());
        let 原始 = Vec::from(善.bytes().await?);
        let 重試附註 = 重試秒數
            .map(|秒| format!("\n[Retry-After: {} 秒]", 秒))
            .unwrap_or_default();
        return Err(format!(
            "[{}] HTTP {}：{}{}",
            適配器.名稱(),
            狀態,
            String::from_utf8_lossy(&原始),
            重試附註
        )
        .into());
    }

    // 後端可能無視 stream 直接回 JSON——看 Content-Type 決定要不要走 SSE 解析
    let 是事件流 = 善
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.to_ascii_lowercase().contains("text/event-stream"))
        .unwrap_or(false);
    let 原始 = if 是事件流 {
        收集串流(善, 回呼).await?
    } else {
        // 後端沒走 SSE：整包讀取也要能被「機關停擺」打斷
        match 等或停止(善.bytes()).await {
            Some(Ok(b)) => Vec::from(b),
            Some(Err(e)) => return Err(e.into()),
            None => return Err("已停止生成".into()),
        }
    };

    適配器.正規化響應(原始)
}
static 本機引擎行程: Mutex<Option<tokio::process::Child>> = Mutex::new(None);

/// 從端點 URL 解析出埠號，例如 `http://127.0.0.1:18080/v1` → `Some(18080)`。
fn 端點埠號(端點: &str) -> Option<u16> {
    let 主機段 = 端點.split("://").nth(1)?.split('/').next()?;
    let (_, 埠) = 主機段.rsplit_once(':')?;
    埠.parse().ok()
}

/// 判斷端點是否指向「本機自研引擎」—— 主機是 localhost / 127.0.0.1，
/// 且埠號等於設定值（`config.json` 的 `local_engine_port`，預設 18080）。
///
/// 只有符合時才觸發「背景喚醒 ling_server」，其他後端不會被誤啟動。
fn 是本機自研端點(端點: &str) -> bool {
    let 是本機主機 = 端點.contains("127.0.0.1") || 端點.contains("localhost");
    if !是本機主機 {
        return false;
    }
    let 預設埠: u16 = 設定值("", "local_engine_port", "LOCAL_ENGINE_PORT", "18080")
        .parse()
        .unwrap_or(18080);
    matches!(端點埠號(端點), Some(p) if p == 預設埠)
}

/// 透過 TCP 探測本機引擎的埠是否已開啟
async fn 本機引擎已就緒(埠: u16) -> bool {
    tokio::time::timeout(
        Duration::from_millis(200),
        tokio::net::TcpStream::connect(("127.0.0.1", 埠)),
    )
    .await
    .map(|r| r.is_ok())
    .unwrap_or(false)
}

/// 若目前適配器指向本機引擎且尚未啟動，則在 WSL2 背景無黑框喚醒 `ling_server`。
///
/// GUI 對應：`gui.rs` 的背景工作執行緒在收到 `指令::切換後端`、`指令::重載後端`
/// 並建好新適配器後會呼叫這裡（見 gui.rs 的 `指令::切換後端` / `指令::重載後端` 分支），
/// 確保使用者選到本機引擎時模型已經在跑，而不是等到送出第一則訊息才開始載入。
/// CLI 對應：`main.rs` 命令列模式的「後端／供應商」指令分支（同樣在切換後呼叫）。
/// 另外 `寄柬串流` 每次送出前也會呼叫一次（處理 WSL 中途重啟導致引擎消失的情況）。
pub async fn 確保本機引擎執行中(適配器: &dyn 後端適配器) -> Result<(), String> {
    if !是本機自研端點(適配器.端點()) {
        return Ok(());
    }
    let 埠 = 端點埠號(適配器.端點()).unwrap_or(18080);
    if 本機引擎已就緒(埠).await {
        return Ok(());
    }

    let distro = 設定值("container", "wsl_distro", "PODMAN_WSL_DISTRO", "Ubuntu-22.04");
    let 執行檔路徑 = 設定值(
        "",
        "local_engine_bin",
        "LOCAL_ENGINE_BIN",
        "~/ling_server/target/release/ling_server",
    );

    // 把埠號透過 LING_PORT 傳給 WSL 裡的 ling_server（Windows 的環境變數不會自動帶進 WSL）
    let 啟動指令 = format!("LING_PORT={} {}", 埠, 執行檔路徑);
    let mut 命令 = tokio::process::Command::new("wsl.exe");
    命令.args(["-d", &distro, "--", "bash", "-c", &啟動指令])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());

    // Windows 專屬：CREATE_NO_WINDOW (0x08000000)，確保背景啟動時完全不彈出黑框終端機
    #[cfg(target_os = "windows")]
    {
        命令.creation_flags(0x08000000);
    }

    let 子行程 = 命令
        .spawn()
        .map_err(|e| format!("無法在 WSL2 啟動本機推論引擎：{}", e))?;

    if let Ok(mut 鎖) = 本機引擎行程.lock() {
        *鎖 = Some(子行程);
    }

    // 輪詢等待埠號就緒（最多等 60 秒：載入 4.5GB 量化快取約需 35 秒）
    for _ in 0..200 {
        tokio::time::sleep(Duration::from_millis(300)).await;
        if 本機引擎已就緒(埠).await {
            return Ok(());
        }
    }

    Err(format!("WSL2 本機推論引擎啟動逾時（60 秒內未監聽 {} 埠）", 埠))
}

/// 關閉「馭笈」時呼叫：終止背景推論引擎並釋放 RTX 3050 顯存。
///
/// GUI 對應：`main.rs` 的 `main()` 在 `gui::啟動()` 返回（也就是使用者關掉視窗）之後呼叫，
/// 所以 GUI 關窗時會走到這裡；CLI 則是在「跑路／滾木」離開迴圈後由 `main()` 呼叫。
pub fn 關閉本機引擎() {
    let 曾經啟動 = 本機引擎行程
        .lock()
        .ok()
        .and_then(|mut 鎖| 鎖.take())
        .map(|mut 子行程| {
            let _ = 子行程.start_kill();
        })
        .is_some();

    // 同步通知 WSL2 內部結束殘留的推論進程，確保 6GB VRAM 徹底歸零
    if 曾經啟動 {
        let distro = 設定值("container", "wsl_distro", "PODMAN_WSL_DISTRO", "Ubuntu-22.04");
        let mut 清理 = std::process::Command::new("wsl.exe");
        清理.args(["-d", &distro, "--", "pkill", "-f", "ling_server"]);
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            清理.creation_flags(0x08000000);
        }
        let _ = 清理.output();
    }
}

#[cfg(test)]
mod 測試 {
    use super::*;
    use crate::Message;
    use std::borrow::Cow;

    #[test]
    fn 工作目錄可展開環境變數與波浪號() {
        // 發行包預設值靠這個才能跨機器使用
        let 家 = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")).unwrap_or_default();
        if !家.is_empty() {
            let 家斜線 = 家.replace('\\', "/");
            assert_eq!(展開路徑("%USERPROFILE%/work"), format!("{}/work", 家斜線));
            assert_eq!(展開路徑("~/work"), format!("{}/work", 家斜線));
        }
        // 反斜線一律轉正斜線，路徑比對才不會因為分隔符不同而失準
        assert_eq!(展開路徑("C:\\temp\\工作"), "C:/temp/工作");
        // 認不得的變數保持原樣，不要吞掉使用者的輸入
        assert_eq!(展開路徑("%不存在的變數%/x"), "%不存在的變數%/x");
    }

    // ---- 工具能力 ----

    #[test]
    fn 解析ollama真實能力標記() {
        // 實測：兩個模型都沒有 tools
        assert!(!解析能力(&json!({ "capabilities": ["completion", "vision"] })));
        assert!(!解析能力(&json!({ "capabilities": ["thinking", "completion"] })));
        assert!(解析能力(&json!({ "capabilities": ["completion", "tools"] })));
        assert!(!解析能力(&json!({ "model_info": {} })));
    }

    #[test]
    fn 三種策略與探測結果的組合() {
        let mut 設定 = 工具設定::新建(工具策略::自動, false);
        assert!(!設定.送出()); // 未探測 → 保守 false
        設定.探測結果 = Some(true);
        assert!(設定.送出());
        設定.策略 = 工具策略::關閉;
        assert!(!設定.送出()); // off 覆寫探測結果
        設定.策略 = 工具策略::開啟;
        assert!(設定.送出());

        let 雲端 = 工具設定::新建(工具策略::自動, true);
        assert!(雲端.送出()); // OpenRouter 保守 true
    }

    #[test]
    fn 關閉工具時請求完全不含任何工具痕跡() {
        let 體 = serde_json::to_vec(&json!({
            "model": "qwen2.5vl:7b",
            "messages": [
                { "role": "user", "content": "跑個程式" },
                { "role": "assistant", "content": null, "tool_calls": [{"id":"c0","type":"function","function":{"name":"行沙箱代碼","arguments":"{}"}}] },
                { "role": "tool", "content": "執行成功", "tool_call_id": "c0" },
                { "role": "user", "content": "然後呢" }
            ],
            "tools": [{ "type": "function", "function": { "name": "行沙箱代碼" } }]
        }))
        .unwrap();

        let 結果 = 濾為純文字請求(體).unwrap();
        let v: Value = serde_json::from_slice(&結果).unwrap();
        assert!(v.get("tools").is_none());
        // tool 訊息與「只有 tool_calls、沒有內文」的 assistant 訊息都應被移除
        assert_eq!(v["messages"].as_array().unwrap().len(), 2);
        assert_eq!(v["messages"][0]["content"], "跑個程式");
        assert_eq!(v["messages"][1]["content"], "然後呢");
        // 不得留下 content 為 null 又沒有 tool_calls 的訊息，否則供應商回 400
        for 訊息 in v["messages"].as_array().unwrap() {
            assert!(!內容為空(訊息), "不應留下空內容訊息：{}", 訊息);
        }
    }

    #[test]
    fn 純文字請求若已乾淨則原封不動() {
        let 體 = br#"{"model":"m","messages":[{"role":"user","content":"hi"}]}"#.to_vec();
        let 指標 = 體.as_ptr();
        let 結果 = 濾為純文字請求(體).unwrap();
        assert_eq!(結果.as_ptr(), 指標);
    }

    // ---- 原有格式正規化 ----

    fn 建通用適配器() -> 通用後端 {
        通用後端 {
            顯示名: "測試供應商".to_string(),
            端點: "https://example.com/v1/chat/completions".to_string(),
            模型: "test-model".to_string(),
            金鑰: "test-key".to_string(),
            工具: 工具設定::新建(工具策略::開啟, true),
            深度求索: false,
        }
    }

    #[test]
    fn 通用後端把多模態內容陣列轉純文字() {
        let a = 建通用適配器();
        let 原始 = serde_json::to_vec(&json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": [
                        { "type": "text", "text": "哈囉" },
                        { "type": "text", "text": "世界" }
                    ]
                }
            }]
        }))
        .unwrap();

        let 結果 = a.正規化響應(原始).unwrap();
        let v: Value = serde_json::from_slice(&結果).unwrap();
        assert_eq!(v["choices"][0]["message"]["content"], "哈囉世界");
    }

    #[test]
    fn 相容格式無差異時傳回原始位元組() {
        let a = 建通用適配器();
        let 原始 = r#"{"choices":[{"message":{"role":"assistant","content":"安安"}}]}"#
            .as_bytes()
            .to_vec();
        let 指標 = 原始.as_ptr();
        let 結果 = a.正規化響應(原始).unwrap();
        assert_eq!(結果.as_ptr(), 指標);
    }

    #[test]
    fn 帶圖訊息序列化成多模態陣列() {
        let 圖片 = vec!["data:image/png;base64,AAA".to_string()];
        let 訊息集 = vec![
            Message::起會("user", "純文字訊息"),
            Message::帶圖("user", "這張圖錯在哪", 圖片),
        ];
        let 請求 = 對話請求 {
            model: Cow::Borrowed("m"),
            messages: &訊息集,
            tools: None,
        };
        let v: Value = serde_json::to_value(&請求).unwrap();
        // 沒有圖的訊息必須還是字串，零拷貝路徑不能被改動
        assert_eq!(v["messages"][0]["content"], "純文字訊息");
        // 有圖的才變成陣列：先文字，後圖片
        assert_eq!(v["messages"][1]["content"][0]["type"], "text");
        assert_eq!(v["messages"][1]["content"][0]["text"], "這張圖錯在哪");
        assert_eq!(v["messages"][1]["content"][1]["type"], "image_url");
        assert_eq!(
            v["messages"][1]["content"][1]["image_url"]["url"],
            "data:image/png;base64,AAA"
        );
    }

    #[test]
    fn 設值只改指定鍵不動其他設定() {
        // 這條是防回歸：舊版把「節點物件」當成整份設定寫回，
        // 一改 appearance 就會把 config.json 洗成只剩那個節點，金鑰全沒。
        let mut 設定 = json!({
            "coarena": { "api_key": "sk-不該消失" },
            "container": { "use_wsl": true },
            "evidence_path": "C:/work"
        });
        assert!(設值進(&mut 設定, "appearance", "bg", "#101010"));
        assert!(設值進(&mut 設定, "", "evidence_path", "D:/x"));

        assert_eq!(設定["appearance"]["bg"], "#101010");
        assert_eq!(設定["evidence_path"], "D:/x");
        // 其餘節點必須原封不動
        assert_eq!(設定["coarena"]["api_key"], "sk-不該消失");
        assert_eq!(設定["container"]["use_wsl"], true);
        // 節點不存在時要順手建立，否則 appearance 永遠存不進去
        assert!(設值進(&mut 設定, "新節點", "k", "v"));
        assert_eq!(設定["新節點"]["k"], "v");
        // 但節點若存在卻不是物件，就不該硬改
        設定["壞節點"] = json!(42);
        assert!(!設值進(&mut 設定, "壞節點", "k", "v"));
        assert_eq!(設定["壞節點"], 42);
    }

    #[test]
    fn 串流把文字片段黏成一整包() {
        let mut 累加 = 串流累加::default();
        for 片 in [
            r#"{"choices":[{"delta":{"role":"assistant","content":"你"}}]}"#,
            r#"{"choices":[{"delta":{"content":"好"}}]}"#,
            r#"{"choices":[{"delta":{"content":"，世界"},"finish_reason":"stop"}]}"#,
        ] {
            assert!(!累加.吃(片));
        }
        assert!(累加.吃("[DONE]"));
        let 回 = 累加.組裝();
        assert_eq!(回["choices"][0]["message"]["content"], "你好，世界");
        assert_eq!(回["choices"][0]["finish_reason"], "stop");
    }

    #[test]
    fn 串流的工具參數是分片黏合的() {
        // 這是串流最容易出錯的地方：arguments 是一片片送來的，黏錯就變成壞 JSON
        let mut 累加 = 串流累加::default();
        for 片 in [
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"bash","arguments":""}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"comm"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"and\":\"ls\"}"}}]}}]}"#,
        ] {
            累加.吃(片);
        }
        let 回 = 累加.組裝();
        let 呼叫 = &回["choices"][0]["message"]["tool_calls"][0];
        assert_eq!(呼叫["id"], "call_1");
        assert_eq!(呼叫["function"]["name"], "bash");
        assert_eq!(呼叫["function"]["arguments"], r#"{"command":"ls"}"#);
        // 黏出來的必須是合法 JSON
        let 解析: Value = serde_json::from_str(呼叫["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(解析["command"], "ls");
    }

    #[test]
    fn 串流只有工具呼叫沒有文字() {
        let mut 累加 = 串流累加::default();
        累加.吃(r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"read_file","arguments":"{}"}}]}}]}"#);
        let 回 = 累加.組裝();
        assert_eq!(回["choices"][0]["message"]["content"], "");
        assert_eq!(回["choices"][0]["message"]["tool_calls"][0]["function"]["name"], "read_file");
    }

    #[test]
    fn 開啟串流只動stream欄位() {
        let 原 = serde_json::to_vec(&json!({"model":"m","messages":[{"role":"user","content":"hi"}]})).unwrap();
        let 後: Value = serde_json::from_slice(&開啟串流(原).unwrap()).unwrap();
        assert_eq!(後["stream"], true);
        assert_eq!(後["model"], "m");
        assert_eq!(後["messages"][0]["content"], "hi");
    }

    #[test]
    fn 教學模式解析各種寫法() {
        assert_eq!(教學模式::解析("explain"), Some(教學模式::講解));
        assert_eq!(教學模式::解析("講解"), Some(教學模式::講解));
        assert_eq!(教學模式::解析("hint"), Some(教學模式::提示));
        assert_eq!(教學模式::解析("引導"), Some(教學模式::提示));
        assert_eq!(教學模式::解析("answer"), Some(教學模式::答案));
        assert_eq!(教學模式::解析(""), Some(教學模式::答案));
        assert_eq!(教學模式::解析("亂打"), None);
        // 答案模式不注入任何東西，行為必須與原本完全一致
        assert!(教學模式::答案.提示詞().is_empty());
        assert!(!教學模式::講解.提示詞().is_empty());
    }

    #[test]
    fn 教學提示併進既有的system訊息() {
        let 體 = serde_json::to_vec(&json!({
            "model": "m",
            "messages": [
                {"role": "system", "content": "你是助手"},
                {"role": "user", "content": "怎麼寫迴圈"}
            ]
        }))
        .unwrap();
        let 後: Value = serde_json::from_slice(&注入教學提示帶(體, 教學模式::提示).unwrap()).unwrap();
        let 訊息 = 後["messages"].as_array().unwrap();
        // 不能變成兩則 system，否則部分後端會只認第一則而漏掉使用者設定
        assert_eq!(訊息.len(), 2);
        assert_eq!(訊息[0]["role"], "system");
        let 內容 = 訊息[0]["content"].as_str().unwrap();
        assert!(內容.contains("教學模式：提示"));
        assert!(內容.contains("你是助手"));
        assert_eq!(訊息[1]["content"], "怎麼寫迴圈");
    }

    #[test]
    fn 沒有system訊息時自己插一則() {
        let 體 = serde_json::to_vec(&json!({
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .unwrap();
        let 後: Value = serde_json::from_slice(&注入教學提示帶(體, 教學模式::講解).unwrap()).unwrap();
        let 訊息 = 後["messages"].as_array().unwrap();
        assert_eq!(訊息.len(), 2);
        assert_eq!(訊息[0]["role"], "system");
        assert!(訊息[0]["content"].as_str().unwrap().contains("教學模式：講解"));
        assert_eq!(訊息[1]["content"], "hi");
    }

    #[test]
    fn 答案模式原樣交回位元組() {
        let 體 = serde_json::to_vec(&json!({
            "messages": [{"role": "system", "content": "你是助手"}]
        }))
        .unwrap();
        let 指標 = 體.as_ptr();
        let 後 = 注入教學提示帶(體, 教學模式::答案).unwrap();
        // 完全沒動就該是同一塊記憶體，不必重新序列化
        assert_eq!(後.as_ptr(), 指標);
    }

    #[test]
    fn 高風險操作判斷() {
        // 刪除、燒錄、編碼繞過都要彈確認
        for 指令 in [
            r#"{"command":"rm -rf build"}"#,
            r#"{"command":"arduino-cli upload -p COM3 Blink"}"#,
            r#"{"command":"echo aGk= | base64 -d | sh"}"#,
            r#"{"command":"del /f file.txt"}"#,
            r#"{"command":"ln -s /etc/passwd x"}"#,
        ] {
            assert!(高風險原因("bash", 指令, "C:/tmp").is_some(), "應該要問：{}", 指令);
        }
        // 一般指令不該打擾學生
        for 指令 in [r#"{"command":"ls -la"}"#, r#"{"command":"cargo build"}"#] {
            assert!(高風險原因("bash", 指令, "C:/tmp").is_none(), "不該問：{}", 指令);
        }
        // 一般檔案操作不是高風險
        assert!(高風險原因("write_file", r#"{"path":"src/main.rs","content":"x"}"#, "C:/tmp").is_none());
    }

    #[test]
    fn 後端設定值解析與還原() {
        // 所有後端都走通用：解析結果直接是 providers 的鍵
        assert_eq!(解析後端設定("deepseek"), Some("deepseek".to_string()));
        assert_eq!(解析後端設定("coarena"), Some("coarena".to_string()));
        assert_eq!(解析後端設定("generic:groq"), Some("groq".to_string()));
        assert_eq!(解析後端設定("ollama"), Some("ollama".to_string()));
        // 只寫 generic：供應商為空，由呼叫端沿用上次
        assert_eq!(解析後端設定("generic"), Some(String::new()));
        assert_eq!(解析後端設定("亂打"), None);
        // 還原
        assert_eq!(後端設定值("deepseek"), "generic:deepseek");
        assert_eq!(後端設定值("groq"), "generic:groq");
    }

    #[test]
    fn 串流回呼收到增量() {
        let mut 累加 = 串流累加::default();
        let mut 收到: Vec<串流事件> = Vec::new();
        let mut 回呼 = |事件: 串流事件| 收到.push(事件);
        累加.吃帶回呼(
            r#"{"choices":[{"delta":{"reasoning_content":"先想"}}]}"#,
            &mut 回呼,
        );
        累加.吃帶回呼(
            r#"{"choices":[{"delta":{"reasoning_content":"一下"}}]}"#,
            &mut 回呼,
        );
        累加.吃帶回呼(
            r#"{"choices":[{"delta":{"content":"答"}}]}"#,
            &mut 回呼,
        );
        累加.吃帶回呼(r#"{"choices":[{"delta":{"content":"案"}}]}"#, &mut 回呼);
        assert_eq!(
            收到,
            vec![
                串流事件::推理("先想".into()),
                串流事件::推理("一下".into()),
                串流事件::內容("答".into()),
                串流事件::內容("案".into()),
            ]
        );
        // 累加器本身仍然組得出完整回應（上層解析不受影響）
        assert_eq!(累加.內容, "答案");
        assert_eq!(累加.推理, "先想一下");
    }

    #[tokio::test]
    async fn 停止旗標可設可清_且能中斷等待() {
        assert!(!已停止());
        設停止(true);
        assert!(已停止());
        設停止(false);
        assert!(!已停止());
        // 正常完成
        assert_eq!(等或停止(async { 7 }).await, Some(7));
        // 旗標設了就立刻回來，不等那個 5 秒的 future
        設停止(true);
        let 起 = std::time::Instant::now();
        let 取消: Option<i32> = 等或停止(async {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            1
        })
        .await;
        assert_eq!(取消, None);
        assert!(起.elapsed().as_millis() < 500, "應該立刻取消，實際 {:?}", 起.elapsed());
        設停止(false);
    }

    #[test]
    fn 顯示思考布林解析() {
        assert!(解析布林值(&json!(true), true));
        assert!(!解析布林值(&json!(false), true));
        assert!(解析布林值(&json!("true"), false));
        assert!(解析布林值(&json!("on"), false));
        assert!(!解析布林值(&json!("off"), true));
        assert!(!解析布林值(&json!("0"), true));
        // 認不得的值要退回預設，不能亂開或亂關
        assert!(解析布林值(&json!("亂打"), true));
        assert!(!解析布林值(&json!("亂打"), false));
        assert!(解析布林值(&json!(null), true));
    }

    #[test]
    fn 思考模式解析與注入() {
        assert_eq!(思考模式::解析("on"), Some(思考模式::開));
        assert_eq!(思考模式::解析("開"), Some(思考模式::開));
        assert_eq!(思考模式::解析("off"), Some(思考模式::關));
        assert_eq!(思考模式::解析("auto"), Some(思考模式::自動));
        assert_eq!(思考模式::解析(""), Some(思考模式::自動));
        assert_eq!(思考模式::解析("亂打"), None);

        let 體 = serde_json::to_vec(&json!({
            "model": "m", "messages": [{"role": "user", "content": "hi"}]
        })).unwrap();

        // 自動：完全不動位元組
        let 自 = 注入思考參數自訂(體.clone(), 思考風格::深度求索, 思考模式::自動, "enable_thinking", "true", "false").unwrap();
        assert_eq!(自, 體);

        // DeepSeek：官方格式 thinking.type
        let 開 = 注入思考參數自訂(體.clone(), 思考風格::深度求索, 思考模式::開, "enable_thinking", "true", "false").unwrap();
        let 值: Value = serde_json::from_slice(&開).unwrap();
        assert_eq!(值["thinking"]["type"], "enabled");
        let 關 = 注入思考參數自訂(體.clone(), 思考風格::深度求索, 思考模式::關, "enable_thinking", "true", "false").unwrap();
        let 值: Value = serde_json::from_slice(&關).unwrap();
        assert_eq!(值["thinking"]["type"], "disabled");

        // 其他後端：預設布林參數 enable_thinking（不讀本機 config）
        let 通 = 注入思考參數自訂(體.clone(), 思考風格::通用, 思考模式::開, "enable_thinking", "true", "false").unwrap();
        let 值: Value = serde_json::from_slice(&通).unwrap();
        assert_eq!(值["enable_thinking"], true);

        // Ollama：字串型 reasoning_effort（開 high／關 none）
        let 開o = 注入思考參數自訂(體.clone(), 思考風格::通用, 思考模式::開, "reasoning_effort", "high", "none").unwrap();
        let 值: Value = serde_json::from_slice(&開o).unwrap();
        assert_eq!(值["reasoning_effort"], "high");
        assert!(值.get("enable_thinking").is_none());
        let 關o = 注入思考參數自訂(體, 思考風格::通用, 思考模式::關, "reasoning_effort", "high", "none").unwrap();
        let 值: Value = serde_json::from_slice(&關o).unwrap();
        assert_eq!(值["reasoning_effort"], "none");
        // 思考值：布林與字串都要能轉
        assert_eq!(思考值("true"), json!(true));
        assert_eq!(思考值("false"), json!(false));
        assert_eq!(思考值("high"), json!("high"));
        assert_eq!(思考值("none"), json!("none"));
    }

    #[test]
    fn 狀態追蹤抓到重複() {
        let mut 追蹤 = 狀態追蹤::default();
        // 同一工具同參數：第一次正常、第二次重複動作
        assert_eq!(追蹤.記錄呼叫("bash", "{\"command\":\"ls\"}"), 重複判斷::正常);
        assert_eq!(追蹤.記錄呼叫("bash", "{\"command\":\"pwd\"}"), 重複判斷::正常);
        assert_eq!(追蹤.記錄呼叫("bash", "{\"command\":\"ls\"}"), 重複判斷::重複動作);

        // 錯誤：第一次正常、第二次重複錯誤；正常結果不算
        let mut 追蹤2 = 狀態追蹤::default();
        assert_eq!(追蹤2.記錄結果("正常輸出"), 重複判斷::正常);
        assert_eq!(追蹤2.記錄結果("正常輸出"), 重複判斷::正常);
        assert_eq!(追蹤2.記錄結果("[攔截] 高風險指令"), 重複判斷::正常);
        assert_eq!(追蹤2.記錄結果("[攔截] 高風險指令"), 重複判斷::重複錯誤);

        assert!(像錯誤("[阻斷] 路徑穿越"));
        assert!(像錯誤("command not found"));
        assert!(!像錯誤("編譯成功"));
    }

    #[test]
    fn 內嵌工具呼叫解析() {
        // JSON 型
        let 出 = 解析內嵌工具呼叫(r#"前言<tool_call>{"name":"read_file","arguments":{"path":"a.txt"}}</tool_call>後面"#);
        assert_eq!(出.len(), 1);
        assert_eq!(出[0].0, "read_file");
        let 參: Value = serde_json::from_str(&出[0].1).unwrap();
        assert_eq!(參["path"], "a.txt");
        assert_eq!(去除工具呼叫區塊(r#"前言<tool_call>{"name":"x"}</tool_call>後面"#), "前言後面");

        // XML 型（Nanbeige 模板格式）
        let xml = "<tool_call>\n<function=write_file>\n<parameter=path>\nout/a.py\n</parameter>\n<parameter=content>\nprint(1)\n</parameter>\n</function>\n</tool_call>";
        let 出 = 解析內嵌工具呼叫(xml);
        assert_eq!(出.len(), 1);
        assert_eq!(出[0].0, "write_file");
        let 參: Value = serde_json::from_str(&出[0].1).unwrap();
        assert_eq!(參["path"], "out/a.py");
        assert_eq!(參["content"], "print(1)");

        // 多個、非工具文字不誤判
        assert!(解析內嵌工具呼叫("沒有工具的普通回答").is_empty());
        let 兩個 = format!("<tool_call>{{\"name\":\"a\",\"arguments\":{{}}}}</tool_call><tool_call>{{\"name\":\"b\"}}</tool_call>");
        assert_eq!(解析內嵌工具呼叫(&兩個).len(), 2);

        // 超窗判斷
        assert!(是上下文過長("HTTP 400：the input length exceeds the context length"));
        assert!(是上下文過長("context_length_exceeded"));
        assert!(!是上下文過長("HTTP 401 Unauthorized"));
    }

    #[test]
    fn 限流判斷與等待秒數解析() {
        // 馭笈自己附上的 Retry-After 標註
        assert!(是限流("[Coarena] HTTP 429：{...}\n[Retry-After: 44 秒]"));
        assert_eq!(
            限流等待秒數("[Coarena] HTTP 429：{...}\n[Retry-After: 44 秒]"),
            Some(44)
        );
        // Coarena 這種把秒數寫在 body 的格式
        assert_eq!(
            限流等待秒數("HTTP 429：Please try again in 17s. Limit: 10."),
            Some(17)
        );
        // 沒有標註就回 None，讓上層自己用預設退避
        assert_eq!(限流等待秒數("HTTP 429：{}"), None);
        assert!(!是限流("HTTP 400：invalid request"));
        assert!(!是限流("HTTP 500：internal error"));
    }

    #[test]
    fn 串流推理認得reasoning欄位() {
        // Ollama 的 OpenAI 相容層用 delta.reasoning（不是 reasoning_content）
        let mut 累加 = 串流累加::default();
        let mut 收到: Vec<串流事件> = Vec::new();
        let mut 回呼 = |事件: 串流事件| 收到.push(事件);
        累加.吃帶回呼(r#"{"choices":[{"delta":{"reasoning":"先想"}}]}"#, &mut 回呼);
        累加.吃帶回呼(r#"{"choices":[{"delta":{"content":"答"}}]}"#, &mut 回呼);
        assert_eq!(
            收到,
            vec![串流事件::推理("先想".into()), 串流事件::內容("答".into())]
        );
        assert_eq!(累加.推理, "先想");
        assert_eq!(累加.內容, "答");

        // 非串流回退：message.reasoning 正規化成 reasoning_content
        let (訊息, 變動) = 正規化訊息(json!({"role": "assistant", "content": "答", "reasoning": "想過"}));
        assert!(變動);
        assert_eq!(訊息["reasoning_content"], "想過");
    }

    #[test]
    fn 串流中途的錯誤事件會被記下來() {
        // OpenRouter 免費模型常見：HTTP 200 但 SSE 裡送 {"error":{...}}。
        // 以前這種事件被默默丟掉，上層只看到「模型未回傳文字」而不知道原因。
        let mut 累加 = 串流累加::default();
        assert!(!累加.吃(r#"{"choices":[{"delta":{"content":"你"}}]}"#));
        let 結束 = 累加.吃(
            r#"{"error":{"code":502,"message":"Provider returned error","metadata":{"raw":"upstream down"}}}"#,
        );
        assert!(結束, "錯誤事件應該讓串流立刻停止");
        let 錯 = 累加.錯誤.clone().expect("應該記下錯誤");
        assert!(錯.contains("502"));
        assert!(錯.contains("Provider returned error"));
        assert!(錯.contains("upstream down"));
        // 已收到的內容不因錯誤事件而遺失
        assert_eq!(累加.內容, "你");
    }

    #[test]
    fn 通用後端與工具清單() {
        // 舊名稱全部只是別名，最後都對到 providers 的鍵
        assert_eq!(解析後端設定("deepseek"), Some("deepseek".to_string()));
        assert_eq!(解析後端設定("ds"), Some("deepseek".to_string()));
        assert_eq!(解析後端設定("coarena"), Some("coarena".to_string()));
        assert_eq!(解析後端設定("generic"), Some(String::new()));
        assert!(後端選單().contains("generic:"));
        for 舊名 in ["openrouter", "ollama", "lmstudio", "lm-studio", "deepseek", "coarena"] {
            assert!(解析後端設定(舊名).is_some(), "{} 應能解析", 舊名);
        }
        assert_eq!(舊名轉供應商("ollama"), Some("ollama"));
        assert_eq!(舊名轉供應商("lm-studio"), Some("lmstudio"));
        assert_eq!(舊名轉供應商("deepseek"), Some("deepseek"));

        // 七個標準工具：bash / read_file / write_file / edit_file / update_memory / web_search / fetch_url
        let 工具 = 建立工具清單();
        let 名稱: Vec<&str> = 工具[..7].iter().map(|t| t["function"]["name"].as_str().unwrap_or("")).collect();
        assert_eq!(名稱, vec!["bash", "read_file", "write_file", "edit_file", "update_memory", "web_search", "fetch_url"]);
        assert_eq!(建立工具清單().len(), 7);

        // DeepSeek 官方（通用後端 + 深度求索旗標）才有兩個服務端工具
        let 建 = |深度求索: bool| 通用後端 {
            顯示名: "測試".into(),
            端點: "http://127.0.0.1:1/v1/chat/completions".into(),
            模型: "m".into(),
            金鑰: String::new(),
            工具: 工具設定::新建(工具策略::自動, true),
            深度求索,
        };
        let ds = 建(true);
        assert_eq!(ds.思考風格(), 思考風格::深度求索);
        assert_eq!(ds.服務端工具().len(), 2);
        assert!(ds.服務端工具().iter().any(|t| t["type"] == "deepseek_web_search"));
        let 一般 = 建(false);
        assert_eq!(一般.思考風格(), 思考風格::通用);
        assert!(一般.服務端工具().is_empty());

        // 變數模式才附加五個歷史變數工具
        let 變數工具 = 建立工具清單帶(true);
        assert_eq!(變數工具.len(), 12);
        for 名 in ["read_var", "search_vars", "rename_var", "pin_var", "name_turn"] {
            assert!(
                變數工具.iter().any(|t| t["function"]["name"] == 名),
                "缺少變數工具 {}",
                名
            );
        }
        assert_eq!(建立工具清單帶(false).len(), 7);
    }

    #[test]
    fn 淨化容器路徑去除多餘前綴() {
        let 證據 = "C:/善";
        assert_eq!(淨化容器路徑("善/src/main.rs", 證據), "src/main.rs");
        assert_eq!(淨化容器路徑(r"C:\善\src\main.rs", 證據), "src/main.rs");
        assert_eq!(淨化容器路徑("/app/善/Cargo.toml", 證據), "Cargo.toml");
        assert_eq!(淨化容器路徑("src/main.rs", 證據), "src/main.rs");
    }

    #[test]
    fn 模型給絕對路徑也能化為相對路徑() {
        // 學校那次的實際情況：工作目錄是 sketch 資料夾，模型卻回傳絕對路徑，
        // 舊版會拼成 C:/work/sk/work/sk/Blink.ino 然後說檔案不存在。
        let 證據 = "C:/work/sk";
        assert_eq!(淨化容器路徑("C:/work/sk/Blink.ino", 證據), "Blink.ino");
        assert_eq!(淨化容器路徑(r"C:\work\sk\sub\a.ino", 證據), "sub/a.ino");
        assert_eq!(淨化容器路徑("/mnt/c/work/sk/Blink.ino", 證據), "Blink.ino");
        assert_eq!(淨化容器路徑("/app/Blink.ino", 證據), "Blink.ino");
        // 大小寫不敏感（Windows 路徑本來就如此）
        assert_eq!(淨化容器路徑("c:/WORK/SK/Blink.ino", 證據), "Blink.ino");
    }

    #[test]
    fn 解碼文字認得gbk與各種bom() {
        // Arduino IDE 在中文 Windows 存 .ino 常用 ANSI（GBK）
        let gbk = [0xD6u8, 0xD0, 0xCE, 0xC4];
        let (文, 編碼) = 解碼文字(&gbk);
        assert_eq!(文, "中文");
        assert_eq!(編碼, "GB18030");

        let (文, 編碼) = 解碼文字(b"void setup() {}");
        assert_eq!(文, "void setup() {}");
        assert_eq!(編碼, "UTF-8");

        let 帶bom = [0xEFu8, 0xBB, 0xBF, b'h', b'i'];
        let (文, 編碼) = 解碼文字(&帶bom);
        assert_eq!(文, "hi");
        assert_eq!(編碼, "UTF-8 BOM");

        let utf16: Vec<u8> = [0xFFu8, 0xFE].iter().copied()
            .chain("中".encode_utf16().flat_map(|u| u.to_le_bytes()))
            .collect();
        let (文, 編碼) = 解碼文字(&utf16);
        assert_eq!(文, "中");
        assert_eq!(編碼, "UTF-16LE");
    }

    #[test]
    fn 掛載後綴依工具意圖判斷() {
        assert_eq!(掛載後綴(false), ":ro");  // read_file
        assert_eq!(掛載後綴(true), "");      // write_file / bash
    }

    #[test]
    fn html轉純文字去掉腳本註解與空行() {
        let html = r#"<html><head><title>T</title>
        <!-- 這段註解不該出現在結果裡 -->
        <style>.a { color: red }</style>
        <script>if (a<b) { console.log("x>y") }</script></head>
        <body><div></div><div></div><h1>標題</h1><p>第一段 &amp; 內容</p><p>第二段</p></body></html>"#;
        let 文 = html轉文字(html);
        assert!(!文.contains("console.log"), "腳本內容應被移除");
        assert!(!文.contains("註解"), "HTML 註解應被移除");
        assert!(!文.contains("color: red"), "樣式應被移除");
        assert!(文.contains("標題"));
        assert!(文.contains("第一段 & 內容"), "實體應被解碼");
        assert!(文.contains("第二段"));
        assert!(!文.starts_with('\n'), "開頭不應有空行");
        assert!(!文.contains("\n\n"), "不應出現連續空行");
    }

    #[test]
    fn bash描述反映當前環境與逾時() {
        let 工具 = 建立工具清單();
        let 描述 = 工具[0]["function"]["description"].as_str().unwrap_or("");
        println!("目前 bash 描述：{}", 描述);
        assert!(描述.contains("/app"));
        assert!(描述.contains("秒"));
        assert!(!描述.contains("隔離的 Linux 沙箱容器"), "舊的過時描述不應殘留");
    }

    #[test]
    fn 三道安全防線測試() {
        assert!(檢查路徑穿越("../../test_escape.txt").is_err());
        assert!(檢查路徑穿越("..\\..\\secret.txt").is_err());
        assert!(檢查路徑穿越("/etc/shadow").is_err());
        assert!(檢查路徑穿越("src/main.rs").is_ok());

        assert!(檢查危險指令("rm -rf /").is_err());
        assert!(檢查危險指令("cat /etc/shadow").is_err());
        assert!(檢查危險指令(":(){ :|:& };:").is_err());
        assert!(檢查危險指令("python3 main.py").is_ok());
    }

    #[test]
    fn windows路徑轉wsl路徑() {
        assert_eq!(轉為wsl路徑("C:/善"), "/mnt/c/善");
        assert_eq!(轉為wsl路徑(r"C:\Users\acer"), "/mnt/c/Users/acer");
        assert_eq!(轉為wsl路徑("/mnt/c/善"), "/mnt/c/善");
    }

    #[test]
    fn wsl路徑轉windows路徑() {
        assert_eq!(轉為windows路徑("/mnt/c/善"), "C:/善");
        assert_eq!(轉為windows路徑("/mnt/d/專案/資料"), "D:/專案/資料");
        assert_eq!(轉為windows路徑("/mnt/c"), "C:/");
        assert_eq!(轉為windows路徑("D:/專案"), "D:/專案");
        assert_eq!(轉為windows路徑(r"C:\善"), "C:/善");
    }

    #[test]
    fn deepseek請求自動注入日期提醒() {
        let 適配器 = 通用後端 {
            顯示名: "DeepSeek".to_string(),
            端點: "https://api.deepseek.com/v1/chat/completions".to_string(),
            模型: "deepseek-flash".to_string(),
            金鑰: "test".to_string(),
            工具: 工具設定::新建(工具策略::開啟, true),
            深度求索: true,
        };
        let 訊息集 = vec![Message::起會("user", "今天的新聞")];
        let 請求 = 對話請求 {
            model: Cow::Borrowed("deepseek-flash"),
            messages: &訊息集,
            tools: None,
        };
        let 體 = 適配器.編碼請求(&請求).unwrap();
        let v: Value = serde_json::from_slice(&體).unwrap();
        let 首則 = &v["messages"][0];
        assert_eq!(首則["role"], "system");
        let 內容 = 首則["content"].as_str().unwrap();
        assert!(內容.contains("latest_reminder"));
        assert!(內容.contains("星期"));
        // 日期格式 YYYY-MM-DD
        assert!(內容.chars().filter(|c| *c == '-').count() >= 2);
    }
        #[test]
    fn 當前環境與降級邏輯不崩潰() {
        // 驗證無論系統裝了什麼工具，呼叫探測函式皆能安全執行且狀態一致
        let _ = 自動探測並降級環境();
        let (w, p) = 環境狀態();
        let env = 當前環境();
        assert_eq!(env.有容器(), p);
        if w && p {
            assert!(env.名稱().contains("WSL"));
        }
    }

}
