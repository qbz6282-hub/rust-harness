//! # mcp.rs —— 極簡 MCP 客戶端（JSON-RPC over stdio）
//!
//! ## 為什麼自己寫，不用官方 SDK
//! MCP 的 stdio 傳輸本質只有三件事：**啟動子行程、寫一行 JSON、讀一行 JSON**。
//! 這些能力 `tokio` + `serde_json` 已經全部具備（本專案本來就在用），
//! 自己寫約 300 行、二進位只增加 100~200 KB；
//! 用官方 `rmcp` 會帶進 `schemars` 等十幾個依賴，體積膨脹 2~4 MB。
//!
//! ## 協議要點
//! * 訊息是**一行一個 JSON**（newline-delimited JSON），不是 Content-Length 那種。
//! * 握手：`initialize` → 收到回應 → 送 `notifications/initialized` 通知 → 才能 `tools/list`。
//! * 呼叫工具：`tools/call`，參數放在 `arguments`。
//! * 伺服器的日誌會寫到 stderr（我們直接丟棄），stdout 只該有協議訊息；
//!   但保險起見，讀到不是 JSON 的行就跳過。
//!
//! ## 工具命名
//! MCP 工具可能跟內建工具撞名（例如都有 `read_file`），所以統一加前綴：
//! `mcp__<伺服器名>__<工具名>`。OpenAI 的函式名只允許英數與底線，命名時已過濾。

use serde_json::{json, Value};
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::OnceLock;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

/// 單次 JSON-RPC 回應的等待上限。MCP 伺服器通常幾十毫秒就回，
/// 但 `npx` 首次啟動要下載套件，所以握手階段給寬一點。
const 回應逾時秒: u64 = 30;

/// 一個已連線的 MCP 伺服器
struct Mcp伺服器 {
    名稱: String,
    /// 保留 Child 是為了 `kill_on_drop` 生效（程式結束時子行程會被一起收掉）
    _行程: Child,
    寫入: ChildStdin,
    讀取: BufReader<ChildStdout>,
    下一個編號: u64,
}

impl Mcp伺服器 {
    async fn 啟動(名稱: &str, 指令: &str, 參數: &[String], 環境: &HashMap<String, String>) -> Result<Self, String> {
        // Windows 上 npx / uvx 這類是 .cmd 批次檔，不能直接 spawn，要透過 cmd /c
        #[cfg(target_os = "windows")]
        let mut 命令 = {
            let 是原生執行檔 = 指令.to_ascii_lowercase().ends_with(".exe");
            if 是原生執行檔 {
                Command::new(指令)
            } else {
                let mut c = Command::new("cmd");
                c.arg("/c").arg(指令);
                c
            }
        };
        #[cfg(not(target_os = "windows"))]
        let mut 命令 = Command::new(指令);

        命令
            .args(參數)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        for (鍵, 值) in 環境 {
            命令.env(鍵, 值);
        }

        // Windows 專屬：不彈出黑色終端機視窗
        // （tokio::process::Command 自己就有 creation_flags，不需要 CommandExt）
        #[cfg(target_os = "windows")]
        {
            命令.creation_flags(0x0800_0000);
        }

        let mut 行程 = 命令
            .spawn()
            .map_err(|e| format!("啟動失敗（{}）：{}", 指令, e))?;
        let 寫入 = 行程.stdin.take().ok_or("無法取得 stdin")?;
        let 讀取 = BufReader::new(行程.stdout.take().ok_or("無法取得 stdout")?);

        Ok(Self {
            名稱: 名稱.to_string(),
            _行程: 行程,
            寫入,
            讀取,
            下一個編號: 1,
        })
    }

    async fn 送(&mut self, 值: &Value) -> Result<(), String> {
        let mut 行 = serde_json::to_string(值).map_err(|e| e.to_string())?;
        行.push('\n');
        self.寫入
            .write_all(行.as_bytes())
            .await
            .map_err(|e| format!("寫入失敗：{}", e))?;
        self.寫入.flush().await.map_err(|e| e.to_string())
    }

    async fn 收(&mut self) -> Result<Value, String> {
        let mut 行 = String::new();
        loop {
            行.clear();
            let 讀到 = tokio::time::timeout(
                std::time::Duration::from_secs(回應逾時秒),
                self.讀取.read_line(&mut 行),
            )
            .await
            .map_err(|_| format!("等待回應逾時（{} 秒）", 回應逾時秒))?
            .map_err(|e| format!("讀取失敗：{}", e))?;

            if 讀到 == 0 {
                return Err(format!("MCP 伺服器「{}」關閉了連線", self.名稱));
            }
            let 修剪 = 行.trim();
            if 修剪.is_empty() {
                continue;
            }
            // 有些伺服器會把日誌也印到 stdout，非 JSON 就跳過
            if let Ok(值) = serde_json::from_str::<Value>(修剪) {
                return Ok(值);
            }
        }
    }

    async fn 請求(&mut self, 方法: &str, 參數: Value) -> Result<Value, String> {
        let 編號 = self.下一個編號;
        self.下一個編號 += 1;
        self.送(&json!({
            "jsonrpc": "2.0",
            "id": 編號,
            "method": 方法,
            "params": 參數
        }))
        .await?;

        // 回應可能被通知穿插，所以要比對 id
        loop {
            let 回應 = self.收().await?;
            if 回應.get("id").and_then(|v| v.as_u64()) != Some(編號) {
                continue;
            }
            if let Some(錯誤) = 回應.get("error") {
                let 訊息 = 錯誤
                    .get("message")
                    .and_then(|m| m.as_str())
                    .unwrap_or("未知錯誤");
                return Err(format!("{} 錯誤：{}", 方法, 訊息));
            }
            return Ok(回應.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    /// 握手並取得工具清單
    async fn 初始化(&mut self) -> Result<Vec<Value>, String> {
        self.請求(
            "initialize",
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {
                    "name": "yu4ji2",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
        )
        .await?;

        // 通知沒有 id，不需要等回應
        self.送(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await?;

        let 結果 = self.請求("tools/list", json!({})).await?;
        Ok(結果
            .get("tools")
            .and_then(|t| t.as_array())
            .cloned()
            .unwrap_or_default())
    }

    /// 呼叫一個工具，把回傳的 content 陣列攤平成純文字
    async fn 呼叫(&mut self, 工具名: &str, 參數: Value) -> Result<String, String> {
        let 結果 = self
            .請求(
                "tools/call",
                json!({ "name": 工具名, "arguments": 參數 }),
            )
            .await?;

        let mut 輸出 = String::new();
        if let Some(內容) = 結果.get("content").and_then(|c| c.as_array()) {
            for 塊 in 內容 {
                match 塊.get("type").and_then(|t| t.as_str()) {
                    Some("text") => {
                        if let Some(文字) = 塊.get("text").and_then(|t| t.as_str()) {
                            輸出.push_str(文字);
                            輸出.push('\n');
                        }
                    }
                    Some(其他) => {
                        輸出.push_str(&format!("[{} 內容已省略]\n", 其他));
                    }
                    None => {}
                }
            }
        }
        if 輸出.trim().is_empty() {
            // 有些伺服器不回 content，改回 structuredContent 或原始 JSON
            輸出 = 結果.to_string();
        }
        Ok(輸出)
    }
}

/// 全域伺服器表。用 `OnceLock` 是因為它只會被初始化一次。
static 伺服器表: OnceLock<Mutex<Vec<Mcp伺服器>>> = OnceLock::new();
/// 給模型看的工具清單（OpenAI 格式）。用 std::sync::Mutex 包著才能熱重載
/// （GUI 的 工具清單() 是同步函式，不能 await）。
static 工具表: OnceLock<std::sync::Mutex<Vec<Value>>> = OnceLock::new();

fn 工具鎖() -> &'static std::sync::Mutex<Vec<Value>> {
    工具表.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

/// 寫入工具表（熱重載時也用它覆寫）
fn 設工具表(清單: Vec<Value>) {
    match 工具鎖().lock() {
        Ok(mut g) => *g = 清單,
        Err(poison) => *poison.into_inner() = 清單,
    }
}

fn 伺服器鎖() -> &'static Mutex<Vec<Mcp伺服器>> {
    伺服器表.get_or_init(|| Mutex::new(Vec::new()))
}

/// 把任意字串淨化成合法的函式名片段（只留英數與底線）
fn 淨化(名: &str) -> String {
    名.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' })
        .collect()
}

/// 依 `config.json` 的 `mcp_servers` 啟動全部伺服器，並收集工具。
///
/// 回傳成功啟動的伺服器數量。任何一台失敗都只印警告、不影響其他台，
/// 也不影響主程式啟動 —— 使用者可能只是某個 server 沒裝好。
pub async fn 啟動全部(設定: &Value) -> usize {
    let Some(表) = 設定.as_object() else {
        // 沒有設定 → 清空工具表，讓 工具清單() 安全回傳空 vec
        設工具表(Vec::new());
        return 0;
    };

    let mut 已啟動: Vec<Mcp伺服器> = Vec::new();
    let mut 工具: Vec<Value> = Vec::new();

    for (名稱, 規格) in 表 {
        let 指令 = 規格.get("command").and_then(|v| v.as_str()).unwrap_or("");
        if 指令.trim().is_empty() {
            eprintln!("[MCP] {} 缺少 command，略過", 名稱);
            continue;
        }
        let 參數: Vec<String> = 規格
            .get("args")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        let 環境: HashMap<String, String> = 規格
            .get("env")
            .and_then(|v| v.as_object())
            .map(|o| {
                o.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect()
            })
            .unwrap_or_default();

        print!("[MCP] 啟動 {} ... ", 名稱);
        match Mcp伺服器::啟動(名稱, 指令, &參數, &環境).await {
            Ok(mut 伺服器) => match 伺服器.初始化().await {
                Ok(清單) => {
                    println!("{} 個工具", 清單.len());
                    for 原始 in 清單 {
                        let 工具名 = 原始
                            .get("name")
                            .and_then(|n| n.as_str())
                            .unwrap_or("unnamed");
                        let 描述 = 原始
                            .get("description")
                            .and_then(|d| d.as_str())
                            .unwrap_or("");
                        let 參數規格 = 原始
                            .get("inputSchema")
                            .cloned()
                            .unwrap_or_else(|| json!({"type": "object", "properties": {}}));

                        工具.push(json!({
                            "type": "function",
                            "function": {
                                // 加前綴避免與內建工具撞名，也方便執行時路由
                                "name": format!("mcp__{}__{}", 淨化(名稱), 淨化(工具名)),
                                "description": format!("[MCP:{}] {}", 名稱, 描述),
                                "parameters": 參數規格
                            }
                        }));
                    }
                    已啟動.push(伺服器);
                }
                Err(e) => println!("握手失敗：{}", e),
            },
            Err(e) => println!("{}", e),
        }
    }

    let 數量 = 已啟動.len();
    if let Ok(mut 鎖) = 伺服器鎖().try_lock() {
        *鎖 = 已啟動;
    } else {
        // 極端情況：鎖被佔用。用阻塞方式補上，避免工具呼叫找不到伺服器。
        let 表 = 伺服器鎖();
        let mut 鎖 = 表.lock().await;
        *鎖 = 已啟動;
    }
    設工具表(工具);
    數量
}

/// 熱重載：先關掉舊的 MCP 子行程（kill_on_drop），再依最新設定重新啟動。
/// 供 GUI 在偵測到 config.json 的 `mcp_servers` 變更時呼叫。
pub async fn 重載(設定: &Value) -> usize {
    {
        let 表 = 伺服器鎖();
        let mut 鎖 = 表.lock().await;
        鎖.clear();
    }
    啟動全部(設定).await
}

/// 取得 MCP 工具清單（OpenAI function 格式）。沒啟動任何伺服器時回傳空 vec。
pub fn 工具清單() -> Vec<Value> {
    match 工具鎖().lock() {
        Ok(g) => g.clone(),
        Err(poison) => poison.into_inner().clone(),
    }
}

/// 執行一個 MCP 工具。`名稱` 必須是 `mcp__<伺服器>__<工具>` 格式。
pub async fn 執行(名稱: &str, 參數: Value) -> Result<String, String> {
    let 剩餘 = 名稱.strip_prefix("mcp__").ok_or("不是 MCP 工具")?;
    let (伺服器名, 工具名) = 剩餘
        .split_once("__")
        .ok_or("MCP 工具名格式錯誤（應為 mcp__伺服器__工具）")?;

    let 表 = 伺服器鎖();
    let mut 鎖 = 表.lock().await;

    // 伺服器名在註冊時被淨化過，這裡也要比對淨化後的版本
    let 目標 = 鎖
        .iter_mut()
        .find(|s| 淨化(&s.名稱) == 伺服器名)
        .ok_or_else(|| format!("找不到 MCP 伺服器「{}」", 伺服器名))?;

    目標.呼叫(工具名, 參數).await
}

/// 關閉所有 MCP 伺服器（目前靠 `kill_on_drop` 自動處理，這個函式留給未來顯式呼叫）
#[allow(dead_code)]
pub async fn 全部關閉() {
    let 表 = 伺服器鎖();
    let mut 鎖 = 表.lock().await;
    鎖.clear();
}


#[cfg(test)]
mod 測試 {
    use super::*;

    #[tokio::test]
    async fn 熱重載可更新工具清單並關掉舊伺服器() {
        let 程式 = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("debug")
            .join("mock_mcp.exe");
        if !程式.is_file() {
            eprintln!("找不到 mock_mcp.exe，跳過整合測試");
            return;
        }
        let 設定 = serde_json::json!({
            "mock": { "command": 程式.to_string_lossy(), "args": [], "env": {} }
        });
        重載(&serde_json::json!({})).await;
        assert_eq!(工具清單().len(), 0);
        assert_eq!(重載(&設定).await, 1);
        let 清單 = 工具清單();
        assert_eq!(清單.len(), 2, "應該載入 mock 的 echo 與 add 兩個工具");
        let 有名 = 清單.iter().any(|t| t.pointer("/function/name").and_then(|v| v.as_str()) == Some("mcp__mock__add"));
        assert!(有名);
        // 再重載一次不該疊加或留著舊行程
        assert_eq!(重載(&設定).await, 1);
        assert_eq!(工具清單().len(), 2);
        重載(&serde_json::json!({})).await;
        assert_eq!(工具清單().len(), 0);
    }
}
