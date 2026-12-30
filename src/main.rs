#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod adapter;
mod gui;
mod mcp;

use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::borrow::Cow;
use std::error::Error;
use std::io::Write;

use crate::adapter::{建立適配器, 後端適配器, 工具策略};

// 定義專用的 Result 型別，以兼容 tokio 的非同步錯誤
pub(crate) type 結局<T> = Result<T, Box<dyn Error + Send + Sync>>;

// ================= 結構體定義（全面支援零拷貝借用） =================

#[derive(Serialize, Debug)]
pub(crate) struct 對話請求<'q> {
    model: Cow<'q, str>,
    messages: &'q [Message<'q>],
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<&'q [Value]>,
}

#[derive(Deserialize, Clone, Debug)]
struct Message<'q> {
    #[serde(borrow)]
    role: Cow<'q, str>,
    #[serde(borrow, default, skip_serializing_if = "Option::is_none")]
    content: Option<Cow<'q, str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tool_calls: Option<Vec<ToolCall>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
    /// 圖片附件，每個元素是 `data:image/png;base64,...`。
    /// 空的時候 content 仍序列化成純字串，文字訊息維持零拷貝；
    /// 有圖時才改寫成 OpenAI 的多模態陣列。
    #[serde(skip)]
    圖片: Vec<String>,
    /// 思考模式的思維鏈（`reasoning_content`）。
    /// 要回傳給 API：DeepSeek 在帶 tools 時要求歷史輪的 reasoning_content 完整回傳，否則 400。
    #[serde(rename = "reasoning_content", default, skip_serializing_if = "Option::is_none")]
    pub(crate) 推理: Option<Cow<'q, str>>,
}

/// 手寫 Serialize：只有「帶圖片」的訊息才需要陣列形式，
/// 其餘路徑與原本的 derive 完全相同，不會拖慢或複製文字。
impl serde::Serialize for Message<'_> {
    fn serialize<S: serde::Serializer>(&self, 序列化器: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut 物件 = 序列化器.serialize_map(None)?;
        物件.serialize_entry("role", &self.role)?;
        if self.圖片.is_empty() {
            if let Some(內容) = &self.content {
                物件.serialize_entry("content", 內容)?;
            }
        } else {
            let mut 片段: Vec<Value> = Vec::with_capacity(self.圖片.len() + 1);
            if let Some(內容) = &self.content
                && !內容.trim().is_empty() {
                    片段.push(serde_json::json!({ "type": "text", "text": 內容 }));
                }
            for 網址 in &self.圖片 {
                片段.push(serde_json::json!({
                    "type": "image_url",
                    "image_url": { "url": 網址 }
                }));
            }
            物件.serialize_entry("content", &片段)?;
        }
        if let Some(呼叫) = &self.tool_calls {
            物件.serialize_entry("tool_calls", 呼叫)?;
        }
        if let Some(編號) = &self.tool_call_id {
            物件.serialize_entry("tool_call_id", 編號)?;
        }
        if let Some(推理) = &self.推理 {
            物件.serialize_entry("reasoning_content", 推理)?;
        }
        物件.end()
    }
}

impl<'q> Message<'q> {
    fn 起會(角色: impl Into<Cow<'q, str>>, 內容: impl Into<Cow<'q, str>>) -> Self {
        Self {
            role: 角色.into(),
            content: Some(內容.into()),
            tool_calls: None,
            tool_call_id: None,
            圖片: Vec::new(),
            推理: None,
        }
    }

    /// 附圖的訊息：文字可為空，只要有圖就成立
    fn 帶圖(角色: impl Into<Cow<'q, str>>, 內容: impl Into<Cow<'q, str>>, 圖片: Vec<String>) -> Self {
        Self {
            role: 角色.into(),
            content: Some(內容.into()),
            tool_calls: None,
            tool_call_id: None,
            圖片,
            推理: None,
        }
    }

    /// 拆成可存檔的純量欄位（供 sessions.json 持久化用）。
    /// 圖片刻意不存：一張截圖的 base64 就上 MB，存進去會讓 sessions.json 迅速爆掉；
    /// 重新載入後圖片消失，但文字內容與對話脈絡都還在。
    pub(crate) fn 拆存檔(&self) -> (String, Option<String>, Option<serde_json::Value>, Option<String>) {
        (
            self.role.to_string(),
            self.content.as_ref().map(|c| c.to_string()),
            self.tool_calls
                .as_ref()
                .and_then(|t| serde_json::to_value(t).ok()),
            self.tool_call_id.clone(),
        )
    }

    /// 由存檔欄位重建（全為 Owned，故為 'static）
    pub(crate) fn 由存檔(
        role: String,
        content: Option<String>,
        tool_calls: Option<serde_json::Value>,
        tool_call_id: Option<String>,
        推理: Option<String>,
    ) -> Message<'static> {
        Message {
            role: Cow::Owned(role),
            content: content.map(Cow::Owned),
            tool_calls: tool_calls.and_then(|v| serde_json::from_value(v).ok()),
            tool_call_id,
            圖片: Vec::new(),
            推理: 推理.map(Cow::Owned),
        }
    }

    /// 關鍵轉換方法：當這輪對話結束，需要把借用自網路緩衝區的臨時訊息，
    /// 轉化為擁有獨立所有權的 'static 訊息，才能安全存入永久的 `上下文` Vec 中
    fn 轉為永久所有權(self) -> Message<'static> {
        Message {
            role: Cow::Owned(self.role.into_owned()),
            content: self.content.map(|c| Cow::Owned(c.into_owned())),
            tool_calls: self.tool_calls,
            tool_call_id: self.tool_call_id,
            圖片: self.圖片,
            推理: self.推理.map(|r| Cow::Owned(r.into_owned())),
        }
    }
}

#[derive(Deserialize, Debug)]
struct 對話響應<'q> {
    #[serde(borrow)]
    choices: Vec<Choice<'q>>,
}

#[derive(Deserialize, Debug)]
struct Choice<'q> {
    #[serde(borrow, rename = "message")]
    訊息: Message<'q>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct ToolCall {
    id: String,
    #[serde(rename = "type")]
    call_type: String,
    function: FunctionCall,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct FunctionCall {
    name: String,
    arguments: String,
}

impl ToolCall {
    /// 建立一個工具呼叫（給從文字裡解析出的工具呼叫用）
    pub(crate) fn 新建(序: usize, 名稱: &str, 參數: &str) -> Self {
        Self {
            id: format!("call_embedded_{}", 序),
            call_type: "function".to_string(),
            function: FunctionCall {
                name: 名稱.to_string(),
                arguments: 參數.to_string(),
            },
        }
    }
}

/// 工具沒執行完就被中斷時，替剩下的 tool_calls 補上回覆，維持配對完整
fn 補齊工具回覆(上下文: &mut Vec<Message<'static>>, 工具集: &[ToolCall], 說明: &str) {
    for 工具 in 工具集 {
        上下文.push(Message {
            role: Cow::Borrowed("tool"),
            content: Some(Cow::Owned(說明.to_string())),
            tool_calls: None,
            tool_call_id: Some(工具.id.clone()),
            圖片: Vec::new(),
            推理: None,
        });
    }
}

// ================= 後端選擇 =================

/// Podman 沙箱掛載來源（容器內的 /app）；可用 config.json 的 evidence_path 或 AI_EVIDENCE_PATH 覆寫。
/// GUI 切換磁碟／目錄後由 adapter 的覆寫值優先，故委派給 `證據路徑現值()`。
pub(crate) fn 證據路徑() -> String {
    adapter::證據路徑現值()
}

/// 回傳目前選用的供應商鍵（providers 的 key）。
///
/// 優先順序：命令列第一個位置參數 > AI_BACKEND > config.json 的 backend > 預設 generic。
/// `backend` 格式是 `generic:<供應商>`；舊的 `deepseek`、`ollama` 等只是別名，解析時自動對應。
pub(crate) fn 讀取後端選擇() -> String {
    // 只取「非旗標」的第一個位置參數；--cli、--help 這類開頭 -- 的一律略過，
    // 否則 GUI 模式或帶旗標啟動時會把旗標誤認成後端名稱。
    let 指定 = std::env::args()
        .skip(1)
        .find(|a| !a.starts_with("--"))
        .unwrap_or_else(|| adapter::設定值("", "backend", "AI_BACKEND", "generic"));

    match adapter::解析後端設定(&指定) {
        Some(供應商) => {
            if 供應商.is_empty() {
                // 只寫了 generic：沿用 config 裡上次選的供應商
                let 上次 = adapter::設定值("", "backend", "AI_BACKEND", "");
                adapter::解析後端設定(&上次).unwrap_or_default()
            } else {
                供應商
            }
        }
        None => {
            eprintln!("未知後端 '{}'，可用：{}；已改用 generic", 指定, adapter::後端選單());
            String::new()
        }
    }
}

fn 印出後端資訊(適配器: &dyn 後端適配器) {
    println!("[系統] 後端: {} | 格式: {}", 適配器.名稱(), 適配器.格式());
    println!("[系統] 端點: {}", 適配器.端點());
    println!("[系統] 模型: {}", 適配器.模型());
    println!("[系統] 工具請求: {}", 適配器.工具設定().狀態());
}

/// 統計上下文中殘留的工具訊息，切換為純文字模式時用來提醒
fn 工具痕跡數(上下文: &[Message<'static>]) -> usize {
    上下文
        .iter()
        .filter(|m| {
            m.role == "tool" || m.tool_call_id.is_some() || m.tool_calls.is_some()
        })
        .count()
}

// ================= 上下文裁剪 =================

/// 估算一則訊息大約佔多少「字元」。
///
/// 為什麼用字元數而不是精確 tokenizer：
///   * 客戶端不該綁定某個模型的 tokenizer（換後端就失效）
///   * 中文字元 ≈ 1 token、英文字元 ≈ 0.25 token，用「字元數」當上界最保守
///   * 我們只需要「不要超太多」，不需要精確到個位數
fn 訊息字元數(m: &Message<'_>) -> usize {
    let mut 總量 = m.content.as_deref().map(|c| c.chars().count()).unwrap_or(0);
    if let Some(工具集) = &m.tool_calls {
        for t in 工具集 {
            總量 += t.function.name.chars().count() + t.function.arguments.chars().count() + 20;
        }
    }
    總量 + 16 // role、tool_call_id 等固定開銷
}

/// 上下文裁剪：超過預算就從最舊的「整輪對話」開始丟。
///
/// ## 為什麼丟整輪，而不是單則訊息
/// `assistant` 的 `tool_calls` 和它對應的 `tool` 回覆**必須成對出現**，
/// 拆散會讓後端直接回 400。以「user 訊息」為邊界丟整輪最安全。
///
/// ## 保留規則
///   * 第 0 則若是 system，永遠保留
///   * 最後一輪（最新的 user 及其後續）永遠保留 —— 那是使用者當下問的問題
///   * 其餘從最舊的輪次開始丟，直到總量進入預算
///
/// 回傳實際丟掉的輪數（0 代表沒有裁剪）。
pub(crate) fn 裁剪訊息(訊息: &mut Vec<Message<'_>>, 預算字元: usize) -> usize {
    // 先算每則字元數與前綴和（O(n)），再單趟決定要丟到哪一輪（舊版每丟一輪就重算全量，O(n²)）
    let mut 前綴量 = Vec::with_capacity(訊息.len() + 1);
    前綴量.push(0usize);
    for m in 訊息.iter() {
        前綴量.push(前綴量.last().copied().unwrap_or(0) + 訊息字元數(m));
    }
    let 總量 = 前綴量.last().copied().unwrap_or(0);
    if 總量 <= 預算字元 {
        return 0;
    }

    // 第 0 則若是 system，從第 1 則開始找 user
    let 起點 = usize::from(訊息.first().map(|m| m.role.as_ref() == "system").unwrap_or(false));
    let 用戶位置: Vec<usize> = (起點..訊息.len())
        .filter(|&i| 訊息[i].role == "user")
        .collect();
    // 至少要兩輪 user 才能丟一輪、保一輪（最後一輪永不丟）
    if 用戶位置.len() < 2 {
        return 0;
    }

    let 首 = 用戶位置[0];
    let mut 剩餘量 = 總量;
    let mut 切到 = 首;
    let mut 丟棄輪數 = 0;
    for 輪 in 0..用戶位置.len() - 1 {
        if 剩餘量 <= 預算字元 {
            break;
        }
        let a = 用戶位置[輪];
        let b = 用戶位置[輪 + 1];
        剩餘量 = 剩餘量.saturating_sub(前綴量[b] - 前綴量[a]);
        切到 = b;
        丟棄輪數 += 1;
    }

    if 丟棄輪數 > 0 {
        訊息.drain(首..切到);
    }
    丟棄輪數
}

// ================= 進入點 =================

/// 發行版是 windows 子系統（雙擊不會跳黑窗），從終端機加 --cli 啟動時
/// 要接回父主控台，否則 println! 的輸出無處可去。
#[cfg(all(windows, not(debug_assertions)))]
fn 附加主控台() {
    use std::ffi::c_void;
    const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;
    const STD_OUTPUT_HANDLE: u32 = 0xFFFF_FFF5;
    const STD_ERROR_HANDLE: u32 = 0xFFFF_FFF4;
    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const FILE_SHARE_READ: u32 = 0x1;
    const FILE_SHARE_WRITE: u32 = 0x2;
    const OPEN_EXISTING: u32 = 3;
    unsafe {
        unsafe extern "system" {
            fn AttachConsole(dwProcessId: u32) -> i32;
            fn SetStdHandle(nStdHandle: u32, hHandle: *mut c_void) -> i32;
            fn CreateFileW(
                lpFileName: *const u16,
                dwDesiredAccess: u32,
                dwShareMode: u32,
                lpSecurityAttributes: *mut c_void,
                dwCreationDisposition: u32,
                dwFlagsAndAttributes: u32,
                hTemplateFile: *mut c_void,
            ) -> *mut c_void;
        }
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            return;
        }
        let 名: Vec<u16> = "CONOUT$\0".encode_utf16().collect();
        let h = CreateFileW(
            名.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null_mut(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        );
        if !h.is_null() && h != (-1isize) as *mut c_void {
            SetStdHandle(STD_OUTPUT_HANDLE, h);
            SetStdHandle(STD_ERROR_HANDLE, h);
        }
    }
}

#[cfg(not(all(windows, not(debug_assertions))))]
fn 附加主控台() {}

fn main() -> 結局<()> {
    if std::env::args().any(|a| a == "--cli") {
        附加主控台();
    }
    // 舊版的 openrouter／ollama／lmstudio 設定要先搬進 providers，否則升級後第一次啟動會找不到後端。
    adapter::遷移舊後端();
    let 環境降級提示 = adapter::自動探測並降級環境();
    if let Some(ref 提示) = 環境降級提示 {
        // CLI 模式或終端機啟動時直接印出提示
        eprintln!("{}", 提示);
    }

    // 預設啟動圖形介面；加 --cli 回到原本的命令列模式。
    // eframe::run_native 會接管主執行緒，所以 main 必須是同步函式，
    // async 的運行時交給 GUI 的背景工作執行緒（見 gui.rs）或 CLI 自建。
    let 結果 = if !std::env::args().any(|a| a == "--cli") {
        gui::啟動()
    } else {
        let 執行器 = tokio::runtime::Runtime::new()?;
        執行器.block_on(命令列模式())
    };

    // 無論是關閉 GUI 視窗還是 CLI 輸入「跑路」，結束前一律自動關閉本機引擎並釋放顯存
    adapter::關閉本機引擎();
    結果
}

/// 命令列對話迴圈
async fn 命令列模式() -> 結局<()> {
    let 用戶 = Client::new();
    let 證據路徑 = 證據路徑();
    let mut 上下文: Vec<Message<'static>> = vec![Message::起會("system", adapter::自我驗證提示)];
    // 「圖 <路徑>」先存起來，下一則訊息一起送出
    let mut 待送圖片: Vec<String> = Vec::new();
    let 初始供應商 = 讀取後端選擇();
    let mut 目前供應商 = 初始供應商.clone();
    let mut 適配器 = 建立適配器(&初始供應商)?;
    // 不在啟動時喚醒本機引擎：等使用者用「供應商 <名稱>」/「後端 <名稱>」切換，
    // 或第一次送出訊息時（見 adapter::寄柬）才啟動。
    // auto 模式會向後端查一次模型能力（Ollama 用 /api/show）
    adapter::預備工具能力(&用戶, &mut *適配器).await;

    // 啟動 MCP 伺服器（config.json 的 mcp_servers）
    let mcp設定 = adapter::mcp設定();
    if mcp設定.is_object() {
        let 數量 = crate::mcp::啟動全部(&mcp設定).await;
        println!(
            "[MCP] 已啟動 {} 個伺服器，提供 {} 個工具",
            數量,
            crate::mcp::工具清單().len()
        );
    } else {
        crate::mcp::啟動全部(&serde_json::Value::Null).await;
    }

    println!("=== 馭笈 · 多後端統一適配器 · 零拷貝沙箱代理 ===");
    印出後端資訊(&*適配器);
    println!("(輸入 '跑路' 或 '滾木' 離開程式)");
    println!("指令: '後端 <{}>' · '供應商 <名稱>'（切換通用供應商）· '模型 <名稱>' · '工具 on|off|auto|重探' · '搜索 <關鍵字>' · '診斷' · '清空' · '後端' 查看現況", adapter::後端選單());

    loop {

        print!("\n尔言:\n");
        std::io::stdout().flush()?;
        let mut 輸入 = String::new();
        std::io::stdin().read_line(&mut 輸入)?;
        let 提示詞 = 輸入.trim();

        if 提示詞.is_empty() || 提示詞 == "跑路" || 提示詞 == "滾木" {
            break;
        }
        // ---- REPL 控制指令 ----
        if 提示詞 == "後端" || 提示詞 == "工具" {
            印出後端資訊(&*適配器);
            continue;
        }
        if 提示詞 == "供應商" {
            let 清單 = adapter::通用供應商清單();
            println!("可用供應商：{}", if 清單.is_empty() { "（config.json 尚無 providers）".to_string() } else { 清單.join(" | ") });
            continue;
        }
        if 提示詞 == "思考" {
            let 現值 = adapter::思考模式現值();
            println!("思考模式：{}（可用：{}）", 現值.名稱(), adapter::思考模式::選單());
            continue;
        }
        if let Some(名) = 提示詞.strip_prefix("思考 ") {
            match adapter::思考模式::解析(名) {
                Some(模式) => {
                    adapter::設值("", "thinking", 模式.鍵());
                    println!("思考模式已切換為：{}", 模式.名稱());
                }
                None => eprintln!("未知思考模式 '{}'；可用：{}", 名.trim(), adapter::思考模式::選單()),
            }
            continue;
        }
        if 提示詞 == "教學" {
            let 現值 = adapter::教學模式現值();
            println!("教學模式：{}（可用：{}）", 現值.名稱(), adapter::教學模式::選單());
            continue;
        }
        if let Some(名) = 提示詞.strip_prefix("教學 ") {
            match adapter::教學模式::解析(名) {
                Some(模式) => {
                    adapter::設值("", "teaching_mode", 模式.鍵());
                    println!("教學模式已切換為：{}", 模式.名稱());
                    if !模式.提示詞().is_empty() {
                        println!("（模型會以引導方式回應，不直接給程式碼）");
                    }
                }
                None => eprintln!("未知教學模式 '{}'；可用：{}", 名.trim(), adapter::教學模式::選單()),
            }
            continue;
        }
        if let Some(名) = 提示詞.strip_prefix("供應商 ") {
            let 名 = 名.trim();
            let 清單 = adapter::通用供應商清單();
            if 名.is_empty() {
                println!("可用供應商：{}", if 清單.is_empty() { "（config.json 尚無 providers）".to_string() } else { 清單.join(" | ") });
            } else if !清單.iter().any(|s| s == 名) {
                eprintln!("找不到供應商 '{}'；可用：{}", 名, 清單.join(" | "));
            } else {
                match adapter::建立適配器(名) {
                    Ok(新) => {
                        目前供應商 = 名.to_string();
                        adapter::設值("", "backend", &adapter::後端設定值(名));
                        適配器 = 新;
                        // 選到本機引擎（ling3.0-tiny）時才在背景喚醒它
                        if let Err(e) = adapter::確保本機引擎執行中(&*適配器).await {
                            eprintln!("[警告] {}", e);
                        }
                        adapter::預備工具能力(&用戶, &mut *適配器).await;
                        印出後端資訊(&*適配器);
                    }
                    Err(e) => eprintln!("[錯誤] {}", e),
                }
            }
            continue;
        }
        if let Some(名) = 提示詞.strip_prefix("後端 ") {
            match adapter::解析後端設定(名) {
                Some(供應商) => {
                    let 用供應商 = if 供應商.is_empty() {
                        目前供應商.clone()
                    } else {
                        目前供應商 = 供應商.clone();
                        供應商
                    };
                    match 建立適配器(&用供應商) {
                        Ok(新適配器) => {
                            adapter::設值("", "backend", &adapter::後端設定值(&用供應商));
                            適配器 = 新適配器;
                            // 選到本機引擎（ling3.0-tiny）時才在背景喚醒它
                            if let Err(e) = adapter::確保本機引擎執行中(&*適配器).await {
                                eprintln!("[警告] {}", e);
                            }
                            adapter::預備工具能力(&用戶, &mut *適配器).await;
                            印出後端資訊(&*適配器);
                        }
                        Err(e) => eprintln!("[錯誤] {}", e),
                    }
                }
                None => eprintln!("可用後端：{}", adapter::後端選單()),
            }
            continue;
        }
        if let Some(名) = 提示詞.strip_prefix("模型 ") {
            if 名.trim().is_empty() {
                eprintln!("根本就沒有這樣的模型名稱，但名稱格式有:qwen2.5vl:7b");
            } else {
                適配器.改模型(名.trim().to_string());
                adapter::重探工具能力(&用戶, &mut *適配器).await;
                println!("[系統] 模型已設為 {} | 工具請求: {}", 適配器.模型(), 適配器.工具設定().狀態());
            }
            continue;
        }
        if 提示詞 == "清空" {
            let 筆數 = 上下文.len().saturating_sub(1);
            上下文.clear();
            上下文.push(Message::起會("system", adapter::自我驗證提示));
            println!("[系統] 已清空 {} 則對話紀錄", 筆數);
            continue;
        }
        if let Some(內容) = 提示詞.strip_prefix("測工具 ") {
            if let Some((名, 參)) = 內容.split_once(' ') {
                let 結果 = adapter::執行工具(&用戶, 名, 參, &證據路徑).await;
                println!("[工具直測 {}] {}", 名, 結果.trim());
            } else {
                eprintln!("用法：測工具 <名稱> <JSON參數>");
            }
            continue;
        }

        if 提示詞.trim() == "診斷" {
            println!("{}", adapter::診斷報告().await);
            continue;
        }
        // 附圖：圖 <路徑>，下一次送出時一併帶上（GUI 用 Ctrl+V／拖放，這裡給命令列用）
        if let Some(路徑) = 提示詞.strip_prefix("圖 ") {
            let 路徑 = 路徑.trim();
            match std::fs::read(路徑) {
                Ok(位元) => match adapter::圖片資料網址(&位元) {
                    Some(網址) => {
                        待送圖片.push(網址);
                        println!(
                            "[系統] 已附加圖片 {}（待送 {} 張）",
                            路徑,
                            待送圖片.len()
                        );
                    }
                    None => eprintln!("[錯誤] {} 不是支援的圖片格式（PNG／JPEG／GIF／WebP）", 路徑),
                },
                Err(e) => eprintln!("[錯誤] 讀取 {} 失敗：{}", 路徑, e),
            }
            continue;
        }
        if 提示詞 == "清除圖片" {
            let 張數 = 待送圖片.len();
            待送圖片.clear();
            println!("[系統] 已清除 {} 張待送圖片", 張數);
            continue;
        }
        if let Some(查詢) = 提示詞.strip_prefix("搜索 ").or_else(|| 提示詞.strip_prefix("搜尋 ")) {
            if 查詢.trim().is_empty() {
                eprintln!("用法：搜索 <關鍵字>");
            } else {
                match adapter::執行網頁搜索(&用戶, 查詢.trim(), 5).await {
                    Ok(文) => println!("搜索結果：\n{}", 文),
                    Err(e) => eprintln!("[搜索失敗] {}", e),
                }
            }
            continue;
        }
        // ── MCP 除錯指令 ────────────────────────────────────────────
        // `mcp`                    列出目前可用的 MCP 工具
        // `mcp 呼叫 <名稱> <json>`  直接呼叫某個 MCP 工具（不經過模型）
        if 提示詞 == "mcp" {
            let 清單 = crate::mcp::工具清單();
            println!("[MCP] 目前可用 {} 個工具", 清單.len());
            for 工具 in &清單 {
                if let Some(名) = 工具.get("function").and_then(|f| f.get("name")).and_then(|n| n.as_str()) {
                    println!("  {}", 名);
                }
            }
            continue;
        }
        if let Some(剩餘) = 提示詞.strip_prefix("mcp 呼叫 ") {
            let (名, 參數字串) = 剩餘.split_once(' ').unwrap_or((剩餘, "{}"));
            let 參數 = serde_json::from_str(參數字串).unwrap_or(serde_json::json!({}));
            match crate::mcp::執行(名, 參數).await {
                Ok(輸出) => println!("[MCP 回傳]\n{}", 輸出.trim()),
                Err(e) => println!("[MCP 錯誤] {}", e),
            }
            continue;
        }

        if 提示詞 == "工具 重探" {
            adapter::重探工具能力(&用戶, &mut *適配器).await;
            println!("[系統] 工具請求: {}", 適配器.工具設定().狀態());
            continue;
        }
        if let Some(值) = 提示詞.strip_prefix("工具 ") {
            match 工具策略::解析(值) {
                Some(策略) => {
                    適配器.設工具策略(策略);
                    adapter::預備工具能力(&用戶, &mut *適配器).await;
                    println!("[系統] 工具請求: {}", 適配器.工具設定().狀態());
                    if !適配器.送出工具() && 工具痕跡數(&上下文) > 0 {
                        println!(
                            "[提示] 上下文仍有 {} 則工具訊息（送出前會自動過濾）；建議輸入「清空」重開對話",
                            工具痕跡數(&上下文)
                        );
                    }
                }
                None => eprintln!("用法：工具 on | off | auto | 重探"),
            }
            continue;
        }

        if 待送圖片.is_empty() {
            上下文.push(Message::起會("user", 提示詞.to_string()));
        } else {
            let 圖片 = std::mem::take(&mut 待送圖片);
            println!("[系統] 隨訊息送出 {} 張圖片", 圖片.len());
            上下文.push(Message::帶圖("user", 提示詞.to_string(), 圖片));
        }

        // Agent 內部迴圈

            let mut 利器 = adapter::建立工具清單();
            利器.extend(適配器.服務端工具());
            // 模型識別字由適配器決定；tools 一律先給，是否真的送出由傳輸層依工具策略把關
            const 最大工具步數: usize = 13;
            let mut 狀態追蹤 = adapter::狀態追蹤::default();
            for 第幾步 in 0..=最大工具步數 {
                // 送出前先裁剪：在副本上裁，這樣超窗降預算重試時不用動原始上下文
                let 基礎預算: usize =
                    adapter::設定值("", "context_budget_chars", "CONTEXT_BUDGET_CHARS", "24000")
                        .parse()
                        .unwrap_or(24_000);
                let mut 預算 = 基礎預算;
                let mut 重試次數 = 0;
                let mut 限流重試次數 = 0;
                let (結果, 串流狀態) = loop {
                    let mut 請求訊息 = 上下文.clone();
                    let 丟棄 = 裁剪訊息(&mut 請求訊息, 預算);
                    if 丟棄 > 0 {
                        println!("[上下文] 已丟棄最舊的 {} 輪對話（超出預算 {} 字元）", 丟棄, 預算);
                    }
                    let 請求資訊 = 對話請求 {
                        model: Cow::Borrowed(適配器.模型()),
                        messages: &請求訊息,
                        tools: Some(&利器),
                    };
                    // 串流：增量邊到邊印（0=還沒印、1=正在印思考、2=正在印回答）
                    let mut 狀態: u8 = 0;
                    let 這次 = {
                        let mut 回呼 = |片段: adapter::串流事件| match 片段 {
                            adapter::串流事件::推理(文) => {
                                if !文.is_empty() && adapter::顯示思考() {
                                    if 狀態 != 1 {
                                        if 狀態 != 0 {
                                            println!();
                                        }
                                        println!("[思考]");
                                        狀態 = 1;
                                    }
                                    print!("{}", 文);
                                    let _ = std::io::stdout().flush();
                                }
                            }
                            adapter::串流事件::內容(文) => {
                                if !文.is_empty() {
                                    if 狀態 != 2 {
                                        if 狀態 != 0 {
                                            println!();
                                        }
                                        println!("模型:");
                                        狀態 = 2;
                                    }
                                    print!("{}", 文);
                                    let _ = std::io::stdout().flush();
                                }
                            }
                        };
                        adapter::寄柬串流(&用戶, &*適配器, &請求資訊, &mut 回呼).await
                    };
                    match 這次 {
                        Ok(b) => break (Ok(b), 狀態),
                        Err(e) if adapter::是上下文過長(&e.to_string()) && 預算 > 400 && 重試次數 < 4 => {
                            重試次數 += 1;
                            預算 = (預算 / 2).max(400);
                            println!("[上下文] 超過模型窗口，自動降預算重試（新預算 {} 字元）", 預算);
                        }
                        // 429 限流：照 Retry-After 等一下再試（最多 2 次）
                        Err(e) if adapter::是限流(&e.to_string()) && 限流重試次數 < 2 => {
                            限流重試次數 += 1;
                            let 全文 = e.to_string();
                            let 等 = adapter::限流等待秒數(&全文)
                                .unwrap_or(if 限流重試次數 == 1 { 2 } else { 5 })
                                .clamp(1, 60);
                            println!(
                                "[系統] 後端限流（HTTP 429），{} 秒後自動重試（第 {}/2 次）",
                                等, 限流重試次數
                            );
                            tokio::time::sleep(std::time::Duration::from_secs(等)).await;
                        }
                        Err(e) => break (Err(e), 狀態),
                    }
                };
                if 串流狀態 != 0 {
                    println!();
                }

                match 結果 {
                    Ok(正規化緩衝區) => {
                        let 響應: 對話響應 = match serde_json::from_slice(&正規化緩衝區) {
                            Ok(r) => r,
                            Err(e) => {
                                eprintln!(
                                    "[解析錯誤] JSON 反序列化失敗: {}\n原始回傳: {}",
                                    e,
                                    String::from_utf8_lossy(&正規化緩衝區)
                                );
                                        break;
                            }
                        };

                        let Some(首選) = 響應.choices.into_iter().next() else {
                            println!("[警告] {} 未回傳任何有效選項", 適配器.名稱());
                            break;
                        };
                        let mut 模型訊息 = 首選.訊息;
                        let 允許工具 = 適配器.送出工具();
                        if 允許工具
                            && 模型訊息.tool_calls.as_ref().map(|g| g.is_empty()).unwrap_or(true)
                            && let Some(內文) = 模型訊息.content.as_deref().map(str::to_string)
                            && 內文.contains("<tool_call>")
                        {
                            let 對 = adapter::解析內嵌工具呼叫(&內文);
                            if !對.is_empty() {
                                let 乾淨 = adapter::去除工具呼叫區塊(&內文);
                                println!("[工具] 從文字裡解析出 {} 個工具呼叫（補救格式）", 對.len());
                                模型訊息.content = if 乾淨.is_empty() { None } else { Some(Cow::Owned(乾淨)) };
                                模型訊息.tool_calls = Some(
                                    對.iter().enumerate().map(|(i, (n, a))| ToolCall::新建(i, n, a)).collect(),
                                );
                            }
                        }

                        if let Some(工具集) = 模型訊息.tool_calls.as_ref().filter(|組| 允許工具 && !組.is_empty()) {
                            上下文.push(模型訊息.clone().轉為永久所有權());

                            let mut 中止對話 = false;
                            for (工具序, 工具) in 工具集.iter().enumerate() {
                                if 狀態追蹤.記錄呼叫(&工具.function.name, &工具.function.arguments) == adapter::重複判斷::重複動作 {
                                    println!("[狀態] 偵測到重複的動作（同一工具與參數出現兩次），已中斷並切換為提示模式");
                                    adapter::設值("", "teaching_mode", "hint");
                                    補齊工具回覆(&mut 上下文, &工具集[工具序..], "[系統] 因重複動作中斷，此工具未執行");
                                    中止對話 = true;
                                    break;
                                }
                                println!("[系統] {} 請求執行工具: {}", 適配器.名稱(), 工具.function.name);
                                // 高風險操作：CLI 用終端機問，必須本人輸入 y 才放行
                                let 放行 = match adapter::高風險原因(
                                    &工具.function.name,
                                    &工具.function.arguments,
                                    &證據路徑,
                                ) {
                                    Some(原因) => {
                                        println!("[確認] 高風險操作：{}", 原因);
                                        println!("       {} {}", 工具.function.name, 工具.function.arguments);
                                        print!("       允許執行嗎？(y/N) ");
                                        use std::io::Write;
                                        let _ = std::io::stdout().flush();
                                        let mut 答 = String::new();
                                        let _ = std::io::stdin().read_line(&mut 答);
                                        matches!(答.trim().to_ascii_lowercase().as_str(), "y" | "yes" | "是")
                                    }
                                    None => true,
                                };
                                let 執行結果 = if 放行 {
                                    adapter::執行工具(
                                        &用戶,
                                        &工具.function.name,
                                        &工具.function.arguments,
                                        &證據路徑,
                                    ).await
                                } else {
                                    "[已取消] 使用者沒有確認這項高風險操作，未執行".to_string()
                                };
                                println!("[工具回報] {}", 執行結果.trim());
                                let 工具回覆 = Message {
                                    role: Cow::Borrowed("tool"),
                                    content: Some(Cow::Owned(執行結果.clone())),
                                    tool_calls: None,
                                    tool_call_id: Some(工具.id.clone()),
                                    圖片: Vec::new(),
                                    推理: None,
                                };
                                上下文.push(工具回覆);
                                if 狀態追蹤.記錄結果(&執行結果) == adapter::重複判斷::重複錯誤 {
                                    println!("[狀態] 同樣的錯誤出現兩次，已中斷並切換為提示模式");
                                    adapter::設值("", "teaching_mode", "hint");
                                    補齊工具回覆(&mut 上下文, &工具集[工具序 + 1..], "[系統] 因重複錯誤中斷，此工具未執行");
                                    中止對話 = true;
                                    break;
                                }
                            }
                            if 中止對話 {
                                break;
                            }

                            // 4. 在執行完工具準備進入下一輪前，檢查是否已達最大步數上限
                            if 第幾步 == 最大工具步數 {
                                println!("[系統熔斷] 模型連續呼叫工具超過 {} 次，已強制中斷迴圈。", 最大工具步數);
                                break;
                            }
                            continue;
                        }

                        // 思考模式的思維鏈：先印思考，再印正式回答（可用「顯示思考」開關關掉）
                        // 串流時已經即時印過，不再重複
                        let 有內容 = 模型訊息.content.as_deref().map(|c| !c.is_empty()).unwrap_or(false);
                        let 有推理 = 模型訊息
                            .推理
                            .as_deref()
                            .map(|t| !t.trim().is_empty())
                            .unwrap_or(false);
                        let 有工具呼叫 = 模型訊息
                            .tool_calls
                            .as_ref()
                            .map(|g| !g.is_empty())
                            .unwrap_or(false);
                        if 串流狀態 == 0 {
                            if adapter::顯示思考() && 有推理 {
                                println!("[思考]\n{}", 模型訊息.推理.as_deref().unwrap_or("").trim());
                            }
                            if 有內容 {
                                println!("模型:\n{}", 模型訊息.content.as_deref().unwrap_or(""));
                            } else {
                                let 說明 = if 有推理 && !adapter::顯示思考() {
                                    "[模型未回傳文字] 模型只輸出了思考內容（顯示思考目前關閉）"
                                } else if 有推理 {
                                    "[模型未回傳文字] 模型只輸出了思考內容、沒有正式回答"
                                } else if 有工具呼叫 {
                                    "[模型未回傳文字] 模型只回傳了工具呼叫，但工具未啟用"
                                } else {
                                    "[模型未回傳文字] 後端回傳了空內容（免費模型供應商暫時失敗或被限流很常見，可重試或換模型）"
                                };
                                println!("{}", 說明);
                            }
                        }
                        if 模型訊息.tool_calls.is_some() && !允許工具 {
                            println!("[提示] 工具呼叫已停用，忽略模型回傳的 tool_calls（純文字模式）");
                        }

                        if 有內容 || 有推理 || 有工具呼叫 {
                            上下文.push(模型訊息.轉為永久所有權());
                        }
                        break;
                    }
                    Err(e) => {
                        println!("[錯誤] 請求失敗: {}", e);
                        break;
                    }
                }
            }
    }
    Ok(())
}



#[cfg(test)]
mod 測試 {
    use super::*;

    fn 簡單訊息(角色: &str, 內文: &str) -> Message<'static> {
        Message::由存檔(角色.to_string(), Some(內文.to_string()), None, None, None)
    }

    #[test]
    fn 裁剪預算內不動() {
        let mut 訊息 = vec![簡單訊息("system", "系統"), 簡單訊息("user", "你好"), 簡單訊息("assistant", "嗨")];
        assert_eq!(裁剪訊息(&mut 訊息, 10_000), 0);
        assert_eq!(訊息.len(), 3);
    }

    #[test]
    fn 超預算丟最舊整輪保留系統與最後一輪() {
        let 長文 = "字".repeat(400);
        let mut 訊息 = vec![簡單訊息("system", "系統提示")];
        for i in 0..5 {
            訊息.push(簡單訊息("user", &format!("第{}題{}", i, 長文)));
            訊息.push(簡單訊息("assistant", "回答"));
        }
        let 丟 = 裁剪訊息(&mut 訊息, 1_000);
        assert!(丟 > 0);
        assert_eq!(訊息.first().unwrap().role, "system");
        assert_eq!(訊息.len() >= 2, true);
        // 最後一輪 user 一定要留著
        let 最後user = 訊息.iter().rev().find(|m| m.role == "user").unwrap();
        assert!(最後user.content.as_deref().unwrap_or("").starts_with("第4題"));
    }

    #[test]
    fn 只剩最後一輪不再裁() {
        let 長文 = "字".repeat(3_000);
        let mut 訊息 = vec![簡單訊息("user", &長文)];
        assert_eq!(裁剪訊息(&mut 訊息, 100), 0);
        assert_eq!(訊息.len(), 1);
    }

    #[test]
    fn 工具回合整輪一起丟不拆配對() {
        let mut 訊息 = vec![
            簡單訊息("user", "舊問題"),
            Message::由存檔(
                "assistant".into(),
                None,
                Some(serde_json::json!([{"id":"c1","type":"function","function":{"name":"bash","arguments":"ls"}}])),
                None,
                None,
            ),
            Message::由存檔("tool".into(), Some("很長的工具輸出".repeat(200)), None, Some("c1".into()), None),
            簡單訊息("user", "新問題"),
        ];
        let 丟 = 裁剪訊息(&mut 訊息, 500);
        assert_eq!(丟, 1);
        assert_eq!(訊息.len(), 1);
        assert_eq!(訊息[0].role, "user");
        assert_eq!(訊息[0].content.as_deref(), Some("新問題"));
    }
}
