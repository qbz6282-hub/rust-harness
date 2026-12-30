//! ==================================================================
//! 圖形介面層：同步 `UI` 與非同步後端的橋接
//! ==================================================================
//! egui 是「立即模式」GUI：`update()` 由主執行緒每幀呼叫，本身是同步函式。
//! 若直接在 `update()` 裡 `.await` 或 `block_on()`，等網路時視窗會整個人凍住，
//! 連「載入中」的圓圈都畫不出來。
//!
//! 解法：把「等待」交給另一條執行緒。
//!
//!   [UI 執行緒 - 同步]  --指令(mpsc)-->  [背景工作執行緒 - tokio]
//!   [UI 執行緒 - 同步]  <--回報(mpsc)--  [背景工作執行緒 - tokio]
//!                      <-- request_repaint() --- (有新訊息時叫 UI 醒來)
//!
//! 關鍵設計：適配器、上下文、reqwest庫的Client，皆「在背景執行緒內部」建立，
//! 從來沒有跨執行緒移動，因此：
//!   * `Box<dyn 後端適配器>` 不需要加 `Send` 約束
//!   * `對話請求<'q>` 的借用不必改成 `'static`
//!   * 原本 CLI 的 agent 迴圈幾乎可以原樣重用

use eframe::egui;
use serde_json::Value;
use std::borrow::Cow;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;

// ==============================
// 工作目錄瀏覽（切換磁碟與任意子目錄）
// ==============================

/// 列出可用磁碟代號（C:、D:…）。Windows 走 GetLogicalDrives，
/// 比逐碟探測快且不會因光碟機／網路磁碟而卡住。
fn 可用磁碟() -> Vec<String> {
    #[cfg(target_os = "windows")]
    {
        unsafe extern "system" {
            fn GetLogicalDrives() -> u32;
        }
        let 遮罩 = unsafe { GetLogicalDrives() };
        if 遮罩 != 0 {
            return (0u32..26)
                .filter(|i| 遮罩 & (1 << i) != 0)
                .map(|i| format!("{}:", (b'A' + i as u8) as char))
                .collect();
        }
        vec!["C:".to_string()]
    }
    #[cfg(not(target_os = "windows"))]
    {
        vec!["/".to_string()]
    }
}

/// 列出目錄下的子目錄（已排序）。系統保留目錄與隱藏項不顯示，避免誤入而權限不足。
fn 列出子目錄(路徑: &str) -> Vec<String> {
    let mut 清單: Vec<String> = std::fs::read_dir(路徑)
        .map(|讀| {
            讀.flatten()
                .filter(|項| 項.file_type().map(|t| t.is_dir()).unwrap_or(false))
                .map(|項| 項.file_name().to_string_lossy().to_string())
                .filter(|名| {
                    !名.starts_with('.')
                        && !名.starts_with('$')
                        && 名 != "System Volume Information"
                })
                .collect()
        })
        .unwrap_or_default();
    清單.sort_by_key(|名| 名.to_lowercase());
    清單
}

/// 上一層；碟根（C:/）維持不變
fn 上層目錄(路徑: &str) -> String {
    let 修剪 = 路徑.trim_end_matches('/');
    if 修剪.len() <= 2 {
        return format!("{}/", 修剪);
    }
    match 修剪.rfind('/') {
        Some(2) => 修剪[..3].to_string(),
        Some(位置) => 修剪[..位置].to_string(),
        None => 修剪.to_string(),
    }
}

/// 把使用者輸入的路徑正規化：反斜線轉正斜線、碟符轉大寫、碟根補斜線、去掉尾端多餘斜線
fn 正規目錄(輸入: &str) -> String {
    let p = 輸入.trim().replace('\\', "/");
    if p.is_empty() {
        return p;
    }
    // 碟符統一大寫，避免 c:\ 與 C:/ 顯示不一致
    let p = if p.len() >= 2 && p.as_bytes()[1] == b':' {
        let 大寫 = p.as_bytes()[0].to_ascii_uppercase() as char;
        let mut 字串 = p.clone();
        字串.replace_range(0..1, &大寫.to_string());
        字串
    } else {
        p
    };
    // C: 這種只有碟符的寫法，補成 C:/
    if p.len() == 2 && p.as_bytes()[1] == b':' {
        return format!("{}/", p);
    }
    // 碟根（C:/）保留結尾斜線，否則 read_dir("C:") 會讀成該碟的當前目錄
    if p.len() == 3 && p.as_bytes()[1] == b':' && p.ends_with('/') {
        return p;
    }
    if p.len() > 1 {
        p.trim_end_matches('/').to_string()
    } else {
        p
    }
}

/// 讀取目前行程的常駐記憶體（Working Set, MB）。
///
/// Windows 直接呼叫 `K32GetProcessMemoryInfo`（微秒級）；
/// 之前用 `tasklist` 子行程，這個函式在 UI 每一幀都會被呼叫，
/// 等於每秒啟動 60 次 tasklist，整個介面會卡住——別改回去。
/// Linux 用 /proc/self/status，皆為零外部依賴。
#[allow(non_snake_case)]
fn 目前記憶體MB() -> String {
    #[cfg(target_os = "windows")]
    {
        #[repr(C)]
        struct PROCESS_MEMORY_COUNTERS {
            cb: u32,
            PageFaultCount: u32,
            PeakWorkingSetSize: usize,
            WorkingSetSize: usize,
            QuotaPeakPagedPoolUsage: usize,
            QuotaPagedPoolUsage: usize,
            QuotaPeakNonPagedPoolUsage: usize,
            QuotaNonPagedPoolUsage: usize,
            PagefileUsage: usize,
            PeakPagefileUsage: usize,
        }
        unsafe {
            unsafe extern "system" {
                fn GetCurrentProcess() -> *mut std::ffi::c_void;
                fn K32GetProcessMemoryInfo(
                    hProcess: *mut std::ffi::c_void,
                    ppsmemCounters: *mut PROCESS_MEMORY_COUNTERS,
                    cb: u32,
                ) -> i32;
            }
            let mut 計數: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
            計數.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
            if K32GetProcessMemoryInfo(GetCurrentProcess(), &mut 計數, 計數.cb) != 0 {
                return format!("{:.1} MB", 計數.WorkingSetSize as f64 / 1024.0 / 1024.0);
            }
        }
        "無法讀取".to_string()
    }
    #[cfg(not(target_os = "windows"))]
    {
        if let Ok(狀態) = std::fs::read_to_string("/proc/self/status") {
            for 行 in 狀態.lines() {
                if 行.starts_with("VmRSS:") {
                    if let Some(kb) = 行.split_whitespace().nth(1) {
                        if let Ok(kb) = kb.parse::<f64>() {
                            return format!("{:.1} MB", kb / 1024.0);
                        }
                    }
                }
            }
        }
        "無法讀取".to_string()
    }
}

use crate::adapter::{self, 後端適配器, 工具策略, 思考模式, 教學模式};
use crate::{結局, 對話請求, 對話響應, Message, ToolCall, 讀取後端選擇};

const 最大工具步數: usize = 12;

/// 單張圖片的容量上限。超過多半是整頁截圖，base64 之後會把上下文撐爆，
/// 也容易讓後端回 413。
const 圖片上限位元組: usize = 4 * 1024 * 1024;

// ==============================
// 多模態：待送出的圖片附件
// ==============================

/// 一張待送出的圖片。`資料網址` 直接塞進 OpenAI 的 image_url，
/// 縮圖只存在記憶體裡供介面預覽，不會進請求。
struct 圖片附件 {
    名稱: String,
    資料網址: String,
    縮圖: Option<egui::TextureHandle>,
}

impl 圖片附件 {
    /// 由原始位元組建立；格式靠 magic number 判斷，不看副檔名（改名過的檔案也能用）
    fn 由位元組(名稱: &str, 位元: &[u8], ctx: &egui::Context) -> Result<Self, String> {
        if 位元.is_empty() {
            return Err(format!("{} 是空檔案", 名稱));
        }
        if 位元.len() > 圖片上限位元組 {
            return Err(format!(
                "{} 有 {:.1} MB，超過 4 MB 上限；請先裁切或壓縮",
                名稱,
                位元.len() as f64 / 1048576.0
            ));
        }
        let 資料網址 = adapter::圖片資料網址(位元).ok_or_else(|| {
            format!("{} 不是支援的圖片格式（PNG／JPEG／GIF／WebP）", 名稱)
        })?;
        Ok(Self {
            名稱: 名稱.to_string(),
            資料網址,
            縮圖: Self::建縮圖(位元, ctx),
        })
    }

    /// 從剪貼簿的 RGBA 原始像素編成 PNG（剪貼簿不會給你現成的 PNG）
    fn 由rgba(
        寬: usize,
        高: usize,
        像素: &[u8],
        ctx: &egui::Context,
    ) -> Result<Self, String> {
        use image::ImageEncoder;
        let mut 緩衝 = Vec::new();
        image::codecs::png::PngEncoder::new(&mut 緩衝)
            .write_image(像素, 寬 as u32, 高 as u32, image::ExtendedColorType::Rgba8)
            .map_err(|e| format!("剪貼簿圖片編碼失敗：{}", e))?;
        Self::由位元組("剪貼簿.png", &緩衝, ctx)
    }

    fn 建縮圖(位元: &[u8], ctx: &egui::Context) -> Option<egui::TextureHandle> {
        let 圖 = image::load_from_memory(位元).ok()?;
        let 縮 = 圖.thumbnail(96, 96).to_rgba8();
        let 尺寸 = [縮.width() as usize, 縮.height() as usize];
        let 顏色 = egui::ColorImage::from_rgba_unmultiplied(尺寸, 縮.as_raw());
        Some(ctx.load_texture(
            format!("縮圖-{}", 位元.len()),
            顏色,
            egui::TextureOptions::LINEAR,
        ))
    }
}

/// 讀剪貼簿裡的圖片。沒有圖片就回 None（此時讓 egui 照常貼上文字）。
fn 剪貼簿圖片(ctx: &egui::Context) -> Option<圖片附件> {
    let mut 剪貼 = arboard::Clipboard::new().ok()?;
    let 圖 = 剪貼.get_image().ok()?;
    圖片附件::由rgba(圖.width, 圖.height, &圖.bytes, ctx).ok()
}

// ==============================
// 外觀：全域主題與單則訊息樣式
// ==============================

fn 混色(底: egui::Color32, 上: egui::Color32, 比例: f32) -> egui::Color32 {
    let 比例 = 比例.clamp(0.0, 1.0);
    let 取 = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * 比例) as u8;
    egui::Color32::from_rgb(
        取(底.r(), 上.r()),
        取(底.g(), 上.g()),
        取(底.b(), 上.b()),
    )
}

fn 色轉字(色: egui::Color32) -> String {
    format!("#{:02x}{:02x}{:02x}", 色.r(), 色.g(), 色.b())
}

fn 字轉色(字: &str) -> Option<egui::Color32> {
    let 十六 = 字.trim().trim_start_matches('#');
    if 十六.len() != 6 {
        return None;
    }
    let 值 = u32::from_str_radix(十六, 16).ok()?;
    Some(egui::Color32::from_rgb(
        ((值 >> 16) & 0xff) as u8,
        ((值 >> 8) & 0xff) as u8,
        (值 & 0xff) as u8,
    ))
}

/// 全域配色。原本只有「白底黑字／黑底白字」兩種，這裡讓背景、面板、文字、
/// 強調色與陰影都能調，並且會寫回 config.json。
#[derive(Clone, PartialEq)]
struct 外觀設定 {
    背景: egui::Color32,
    面板: egui::Color32,
    文字: egui::Color32,
    強調: egui::Color32,
    陰影: bool,
    /// 漸層背景：由 背景 漸變到 漸層迄
    漸層: bool,
    漸層迄: egui::Color32,
    /// 背景圖片路徑（None＝不使用）
    背景圖: Option<String>,
}

impl Default for 外觀設定 {
    fn default() -> Self {
        // 預設把純黑換成偏藍的深灰，長時間盯著比較不刺眼
        Self {
            背景: egui::Color32::from_rgb(0x12, 0x14, 0x1a),
            面板: egui::Color32::from_rgb(0x1b, 0x6f, 0x78),
            文字: egui::Color32::from_rgb(0xc6, 0xe8, 0xee),
            強調: egui::Color32::from_rgb(0x4a, 0x9e, 0x69),
            陰影: true,
            漸層: false,
            漸層迄: egui::Color32::from_rgb(0x2a, 0x2f, 0x45),
            背景圖: None,
        }
    }
}

impl 外觀設定 {
    fn 深色系(&self) -> bool {
        (self.背景.r() as u32 + self.背景.g() as u32 + self.背景.b() as u32) < 384
    }

    fn 轉視覺(&self) -> egui::Visuals {
        let 深 = self.深色系();
        let mut v = if 深 {
            egui::Visuals::dark()
        } else {
            egui::Visuals::light()
        };
        // 有漸層或背景圖時，面板要透明才看得到底下的背景層
        let 有背景 = self.漸層 || self.背景圖.is_some();
        v.panel_fill = if 有背景 { egui::Color32::TRANSPARENT } else { self.背景 };
        v.window_fill = self.面板;
        v.extreme_bg_color = self.面板;
        v.faint_bg_color = 混色(self.背景, self.文字, 0.06);
        v.override_text_color = Some(self.文字);
        v.hyperlink_color = self.強調;
        // 選取時的藍底：用強調色壓暗一點，字才看得清楚
        v.selection.bg_fill = 混色(self.背景, self.強調, 0.55);
        v.selection.stroke = egui::Stroke::new(1.0, self.強調);

        v.widgets.noninteractive.bg_fill = self.面板;
        v.widgets.noninteractive.fg_stroke.color = self.文字;
        v.widgets.inactive.weak_bg_fill = 混色(self.背景, self.文字, 0.07);
        v.widgets.inactive.bg_fill = 混色(self.背景, self.文字, 0.12);
        v.widgets.hovered.weak_bg_fill = 混色(self.背景, self.強調, 0.22);
        v.widgets.hovered.bg_fill = 混色(self.背景, self.強調, 0.32);
        v.widgets.active.bg_fill = 混色(self.背景, self.強調, 0.48);
        v.widgets.active.weak_bg_fill = 混色(self.背景, self.強調, 0.40);

        let 影 = if self.陰影 {
            egui::epaint::Shadow {
                offset: [0, 5],
                blur: 20,
                spread: 0,
                color: egui::Color32::from_black_alpha(if 深 { 150 } else { 60 }),
            }
        } else {
            egui::epaint::Shadow::NONE
        };
        v.window_shadow = 影;
        v.popup_shadow = 影;
        v
    }

    /// 讀 config.json 的 appearance 節點；沒存過就用預設
    fn 讀取() -> Self {
        let 預設 = Self::default();
        let 讀 = |鍵: &str, 原: egui::Color32| {
            let 字 = adapter::設定值("appearance", 鍵, "", "");
            字轉色(&字).unwrap_or(原)
        };
        let 圖 = adapter::設定值("appearance", "bg_image", "", "");
        Self {
            背景: 讀("bg", 預設.背景),
            面板: 讀("panel", 預設.面板),
            文字: 讀("text", 預設.文字),
            強調: 讀("accent", 預設.強調),
            陰影: adapter::設定值("appearance", "shadow", "", "1") != "0",
            漸層: adapter::設定值("appearance", "gradient", "", "0") != "0",
            漸層迄: 讀("gradient_to", 預設.漸層迄),
            背景圖: if 圖.trim().is_empty() { None } else { Some(圖) },
        }
    }

    fn 存檔(&self) {
        adapter::設值("appearance", "bg", &色轉字(self.背景));
        adapter::設值("appearance", "panel", &色轉字(self.面板));
        adapter::設值("appearance", "text", &色轉字(self.文字));
        adapter::設值("appearance", "accent", &色轉字(self.強調));
        adapter::設值("appearance", "shadow", if self.陰影 { "1" } else { "0" });
        adapter::設值("appearance", "gradient", if self.漸層 { "1" } else { "0" });
        adapter::設值("appearance", "gradient_to", &色轉字(self.漸層迄));
        adapter::設值(
            "appearance",
            "bg_image",
            self.背景圖.as_deref().unwrap_or(""),
        );
    }
}

/// 讀取背景圖片成 egui 貼圖。太大的圖會縮到寬 1920 以內，省記憶體。
fn 載入背景貼圖(ctx: &egui::Context, 路徑: &str) -> Option<egui::TextureHandle> {
    let 圖 = image::open(路徑).ok()?.into_rgba8();
    let (寬, 高) = 圖.dimensions();
    let 圖 = if 寬 > 1920 {
        let 新寬 = 1920u32;
        let 新高 = ((高 as f32) * (新寬 as f32 / 寬 as f32)).round().max(1.0) as u32;
        image::imageops::resize(&圖, 新寬, 新高, image::imageops::FilterType::Triangle)
    } else {
        圖
    };
    let (寬, 高) = 圖.dimensions();
    let 色彩圖 = egui::ColorImage::from_rgba_unmultiplied([寬 as usize, 高 as usize], 圖.as_raw());
    Some(ctx.load_texture("背景圖", 色彩圖, egui::TextureOptions::LINEAR))
}

enum 指令 {
    /// 文字 + 圖片資料網址（data:image/...;base64,...）
    對話(String, Vec<String>),
    切換後端(String),
    /// config.json 被外部修改：用新設定重建適配器（不清對話）
    重載後端(String),
    /// config.json 的 mcp_servers 變更：關舊啟新、更新 MCP 工具清單
    重載MCP,
    改模型(String),
    設工具(工具策略),
    設系統提示詞(String),
    追加談資(String),
    重寫談資(String),
    切換會話(usize),
    新會話(String),
    刪除會話(usize),
    直接搜索(String, u32),
    清空,
    /// 學生按下「給我提示」：累加次數並回報，實際的提示請求走一般的 對話
    記提示,
    /// 把目前會話匯出成 Markdown，存到工作目錄下的「紀錄」資料夾
    匯出紀錄,
    /// 使用者從「歷史變數」視窗改名（舊名, 新名）
    改變數名(String, String),
    /// 使用者從「歷史變數」視窗設定釘選（名稱, 是否釘選）
    切換變數釘選(String, bool),
}

enum 回報 {
    /// 追加一行到聊天記錄
    一行(String),
    /// 更新上方狀態列
    狀態(String),
    /// 是否正在等待模型（控制輸入框與 spinner）
    勞形(bool),
    /// 同步會話清單與目前索引（名稱, 目前）
    會話清單(Vec<String>, usize),
    /// 目前會話的提示使用次數
    提示次數(usize),
    /// 狀態雜湊偵測觸發，強制切換教學模式（同步 GUI 下拉）
    強制教學模式(教學模式),
    /// 要求學生親手確認高風險操作
    請求確認(String, String, Arc<(std::sync::Mutex<Option<bool>>, std::sync::Condvar)>),
    /// 串流片段：模型邊生成邊送來的增量
    串流片段(adapter::串流事件),
    /// 系統或請求錯誤（摘要, 詳情）：不進聊天記錄，改收進右側錯誤面板
    錯誤(String, String),
    /// 目前會話的歷史變數清單（給「歷史變數」視窗）
    變數清單(Vec<變數摘要>),
}

/// 右側錯誤面板的一筆紀錄。詳情（含後端原始 body）點開才顯示。
#[derive(Clone)]
struct 錯誤項目 {
    時間: String,
    摘要: String,
    詳情: String,
}

/// 一個歷史變數：把一輪對話（使用者＋助手＋工具結果）打包成可命名的片段。
/// 模型只看得到名稱與摘要，需要細節時呼叫 read_var 展開。
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct 歷史變數 {
    名稱: String,
    摘要: String,
    內容: String,
    #[serde(default)]
    釘選: bool,
    /// 第幾輪（從 1 起算），自動命名 設{序}處地_{主題} 用
    #[serde(default)]
    序: usize,
}

/// 傳給 GUI 顯示的變數摘要（不帶整份內容）
#[derive(Clone)]
struct 變數摘要 {
    名稱: String,
    摘要: String,
    釘選: bool,
    字數: usize,
}

/// 串流正在往哪一種行上追加（用來決定要不要另起一行）
#[derive(Clone, Copy, PartialEq, Eq)]
enum 串流種類 {
    內容,
    推理,
}

fn 推送(送: &Sender<回報>, 上下文: &egui::Context, 訊息: 回報) {
    let _ = 送.send(訊息);
    // 背景執行緒不能直接改畫面，只能「請求下一幀重繪」
    上下文.request_repaint();
}

/// 把錯誤送進右側錯誤面板：聊天區只留正常對話，錯誤不再刷屏。
fn 推送錯誤(
    送: &Sender<回報>,
    上下文: &egui::Context,
    摘要: impl Into<String>,
    詳情: impl Into<String>,
) {
    推送(送, 上下文, 回報::錯誤(摘要.into(), 詳情.into()));
}

/// 從請求錯誤的全文裡抓出「請求失敗 · HTTP 429（限流）」這種短摘要，給錯誤列表用。
fn 錯誤摘要(詳情: &str) -> String {
    for (碼, 註) in [
        ("HTTP 429", "限流／額度"),
        ("HTTP 400", "請求格式"),
        ("HTTP 401", "金鑰錯誤"),
        ("HTTP 403", "權限不足"),
        ("HTTP 404", "找不到"),
        ("HTTP 500", "伺服器錯誤"),
        ("HTTP 502", "閘道錯誤"),
        ("HTTP 503", "服務不可用"),
    ] {
        if 詳情.contains(碼) {
            return format!("請求失敗 · {}（{}）", 碼, 註);
        }
    }
    "請求失敗".to_string()
}

fn 狀態文字(適配器: &dyn 後端適配器) -> String {
    format!(
        "{} ｜ {} ｜ 工具：{}",
        適配器.名稱(),
        適配器.模型(),
        適配器.工具設定().狀態()
    )
}

fn 工具名稱(策略: 工具策略) -> &'static str {
    match 策略 {
        工具策略::開啟 => "on",
        工具策略::關閉 => "off",
        工具策略::自動 => "auto",
    }
}

/// 工具清单：萬用工具（模型自主搜尋／執行）+ 後端專屬服務工具
fn 建立利器(適配器: &dyn 後端適配器) -> Vec<Value> {
    // 變數模式才把 read_var / search_vars / rename_var / pin_var / name_turn 放進工具清單；
    // 後端專屬的服務端工具（DeepSeek 的兩個）另外接在後面
    let mut 工具 = adapter::建立工具清單帶(變數模式());
    工具.extend(適配器.服務端工具());
    工具
}

/// egui 內建字型不含中文字，直接載入 Windows 系統字型。
/// 回傳實際採用的路徑，方便在介面上顯示。
fn 載入中文字型(ctx: &egui::Context) -> String {
    // 優先選單一 TTF（可變字重檔），TTC 字型集合往後放
    let 候選 = [
        "C:/Windows/Fonts/mingliu.ttc",
        "C:/Windows/Fonts/simkai.ttf",
        "C:/Windows/Fonts/simsun.ttc",          
        "C:/Windows/Fonts/NotoSansTC-VF.ttf",
        "C:/Windows/Fonts/msjh.ttc",
        "C:/Windows/Fonts/msyh.ttc",
        
    ];
    for 路徑 in 候選 {
        let Ok(位元組) = std::fs::read(路徑) else {
            continue;
        };
        let mut 定義 = egui::FontDefinitions::default();
        定義.font_data.insert(
            "chinese".to_owned(),
            Arc::new(egui::FontData::from_owned(位元組).tweak(egui::FontTweak { scale: 1.45, y_offset_factor: -0.08, ..Default::default() })),
        );
        if let Some(家族) = 定義.families.get_mut(&egui::FontFamily::Proportional) {
            家族.insert(0, "chinese".to_owned());
        }
        if let Some(家族) = 定義.families.get_mut(&egui::FontFamily::Monospace) {
            家族.push("chinese".to_owned());
        }
        ctx.set_fonts(定義);
        return 路徑.to_string();
    }
    "內建字型（找不到系統中文字型，中文可能顯示為方塊）".to_string()
}

// ===================================
// 背景工作執行緒，所有 async 皆存在於此
// ===================================

/// 一段獨立會話：各自的對話上下文與談資，切換時互不干擾。
struct 會話 {
    名稱: String,
    訊息: Vec<Message<'static>>,
    談資: String,
    /// 學生按過幾次「給我提示」。老師可據此判斷卡關程度，也是匯出紀錄的重點欄位。
    提示次數: usize,
    /// 模型自己寫的長期記憶。與使用者的談資分開存放，模型只能追加、不能改使用者那段。
    模型談資: String,
    /// 跨清空累計的提示次數（永久不歸零，匯出報告要看這個）
    累計提示次數: usize,
    /// 每次「清空對話」的時間紀錄（永久保留，匯出報告要看）
    重置紀錄: Vec<String>,
    /// 歷史變數（context_mode = "vars" 時使用）：舊輪次打包成具名變數
    變數: Vec<歷史變數>,
}

impl 會話 {
    fn 新(名稱: impl Into<String>) -> Self {
        Self {
            名稱: 名稱.into(),
            訊息: Vec::new(),
            談資: String::new(),
            提示次數: 0,
            模型談資: String::new(),
            累計提示次數: 0,
            重置紀錄: Vec::new(),
            變數: Vec::new(),
        }
    }
}

/// 把談資包成 <shared_memory> 標籤，接在系統提示詞後方。
/// 業界慣例以該標籤界定「共享記憶」範圍，模型能辨識其為背景脈絡而非當前指令。
// ---- 會話持久化（可選，config 的 persist_sessions 控制）----
const 會話檔: &str = "sessions.json";

fn 是否持久化() -> bool {
    adapter::設定布林("", "persist_sessions", "AI_PERSIST_SESSIONS", false)
}

/// 存檔用的訊息鏡像：不含 Cow 借用，確保反序列化後能直接成為 'static。
#[derive(serde::Serialize, serde::Deserialize, Clone)]
struct 訊息存檔 {
    role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tool_calls: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
    /// 思考模式的思維鏈。DeepSeek 帶 tools 時要求歷史輪完整回傳，所以必須存
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reasoning_content: Option<String>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct 會話存檔 {
    名稱: String,
    訊息: Vec<訊息存檔>,
    談資: String,
    目前: bool,
    /// 舊的 sessions.json 沒有這個欄位，補預設值才讀得進來
    #[serde(default)]
    提示次數: usize,
    #[serde(default)]
    模型談資: String,
    #[serde(default)]
    累計提示次數: usize,
    #[serde(default)]
    重置紀錄: Vec<String>,
    #[serde(default)]
    變數: Vec<歷史變數>,
}

const 天干: [&str; 10] = ["甲", "乙", "丙", "丁", "戊", "己", "庚", "辛", "壬", "癸"];

/// 未命名會話的預設名：甲、乙、丙…超過十個就接 甲2、乙2
fn 天干名(序: usize) -> String {
    let 字 = 天干[序 % 10];
    let 輪 = 序 / 10;
    if 輪 == 0 { 字.to_string() } else { format!("{}{}", 字, 輪 + 1) }
}

/// 挑一個還沒被用過的天干名，避免刪除後新增撞名
fn 新天干名(已用: &[String]) -> String {
    for i in 0.. {
        let 候選 = 天干名(i);
        if !已用.iter().any(|n| n == &候選) {
            return 候選;
        }
    }
    unreachable!("天干名無限生成，不會走到這裡")
}

/// 談資檔名：去掉 Windows 不接受的字元，並限長度
fn 談資檔名(名稱: &str) -> String {
    let 名 = 名稱.trim();
    let 名 = if 名.is_empty() { 天干名(0) } else { 名.to_string() };
    let 清: String = 名
        .chars()
        .map(|c| if "\\/:*?\"<>|".contains(c) || c.is_control() { '_' } else { c })
        .collect();
    let 截: String = 清.chars().take(40).collect();
    if 截.trim().is_empty() { 天干名(0) } else { 截 }
}

/// 談資落地位置：<根目錄>/談資/<會話名>.md
fn 談資路徑於(根: &std::path::Path, 名稱: &str) -> std::path::PathBuf {
    根.join("談資").join(format!("{}.md", 談資檔名(名稱)))
}

/// 談資落地位置（以目前工作目錄為根）
fn 談資路徑(名稱: &str) -> std::path::PathBuf {
    談資路徑於(std::path::Path::new(&adapter::證據路徑現值()), 名稱)
}

/// 把談資寫成檔案，模型用 read_file 就讀得到。
///
/// 空談資不建檔（避免留一堆空檔案），既有的空檔順手刪掉。
/// 檔案開頭加說明，讓模型知道這是唯讀的背景脈絡，不是叫它改的東西。
fn 寫談資檔(會話: &會話) {
    寫談資檔到(std::path::Path::new(&adapter::證據路徑現值()), 會話)
}

fn 寫談資檔到(根: &std::path::Path, 會話: &會話) {
    寫談資內容到(根, &會話.名稱, &會話.談資, &會話.模型談資)
}

/// 低階版：只吃三個欄位，讓呼叫端在持有 `&mut 會話.訊息` 時仍能寫檔
fn 寫談資內容到(根: &std::path::Path, 名稱: &str, 使用者: &str, 模型: &str) {
    let 路徑 = 談資路徑於(根, 名稱);
    let 使用者 = 使用者.trim();
    let 模型 = 模型.trim();
    if 使用者.is_empty() && 模型.is_empty() {
        let _ = std::fs::remove_file(&路徑);
        return;
    }
    if let Some(父) = 路徑.parent() {
        let _ = std::fs::create_dir_all(父);
    }
    let 內容 = format!(
        "# 談資（共享記憶）\n\n\
         > 這是本會話的背景脈絡，每次對話都會以 <shared_memory> 注入系統提示詞。\n\
         > 「使用者」段落由使用者維護，模型不可修改；「模型」段落你可以用 update_memory 追加。\n\n\
         ## 使用者\n\n{}\n\n## 模型\n\n{}\n",
        if 使用者.is_empty() { "（尚未填寫）" } else { 使用者 },
        if 模型.is_empty() { "（尚未記錄）" } else { 模型 }
    );
    let _ = std::fs::write(&路徑, 內容);
}

/// 把兩段記憶合成注入系統提示詞的內容。都空就回空字串（不注入）。
fn 合併記憶(使用者: &str, 模型: &str) -> String {
    let 使用者 = 使用者.trim();
    let 模型 = 模型.trim();
    if 使用者.is_empty() && 模型.is_empty() {
        return String::new();
    }
    let mut 出 = String::new();
    if !使用者.is_empty() {
        出.push_str("## 使用者\n");
        出.push_str(使用者);
    }
    if !模型.is_empty() {
        if !出.is_empty() {
            出.push_str("\n\n");
        }
        出.push_str("## 模型\n");
        出.push_str(模型);
    }
    出
}

/// 處理模型呼叫 update_memory：只能追加到「模型」段落，碰不到使用者那段。
fn 處理記憶更新(
    根: &std::path::Path,
    名稱: &str,
    使用者談資: &str,
    模型談資: &mut String,
    參數: &str,
) -> String {
    let 參數: serde_json::Value = serde_json::from_str(參數).unwrap_or(serde_json::json!({}));
    let 內容 = 參數
        .get("content")
        .and_then(|c| c.as_str())
        .unwrap_or("")
        .trim();
    if 內容.is_empty() {
        return "[記憶] content 是空的，沒有寫入。請放入要記住的事。".to_string();
    }
    for 段 in 內容.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if !模型談資.is_empty() {
            模型談資.push('\n');
        }
        模型談資.push_str("- ");
        模型談資.push_str(段);
    }
    // 上限 4000 字元：超過就從最舊的行開始丟，避免模型把記憶寫爆
    if 模型談資.chars().count() > 4000 {
        let 尾: String = 模型談資
            .chars()
            .rev()
            .take(4000)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        let 起 = 尾.find('\n').map(|i| i + 1).unwrap_or(0);
        *模型談資 = 尾[起..].to_string();
    }
    寫談資內容到(根, 名稱, 使用者談資, 模型談資);
    format!("[記憶] 已寫入「模型」段落，目前 {} 字", 模型談資.chars().count())
}

/// 對話紀錄的落地位置：<根目錄>/對話/<會話名>.json
fn 對話檔路徑於(根: &std::path::Path, 名稱: &str) -> std::path::PathBuf {
    根.join("對話").join(format!("{}.json", 談資檔名(名稱)))
}

fn 對話檔路徑(名稱: &str) -> std::path::PathBuf {
    對話檔路徑於(std::path::Path::new(&adapter::證據路徑現值()), 名稱)
}

/// 是否把上下文交給模型自己管（config 的 context_mode = "model"）
fn 模型管上下文() -> bool {
    adapter::設定值("", "context_mode", "CONTEXT_MODE", "auto")
        .trim()
        .eq_ignore_ascii_case("model")
}

// =======================
// 歷史變數模式（context_mode = "vars"）
// =======================
// 舊輪次不再整份重送：每輪結束後打包成具名變數，模型只看「名稱＋摘要＋字數」，
// 需要細節時呼叫 read_var / search_vars；可 rename_var / pin_var / name_turn。

fn 變數模式() -> bool {
    adapter::變數模式()
}

/// 最近幾輪仍完整顯示在對話中（預設 2，可用 config 的 vars_keep_turns 調）
fn 保留輪數() -> usize {
    adapter::設定值("", "vars_keep_turns", "VARS_KEEP_TURNS", "2")
        .parse::<usize>()
        .unwrap_or(2)
        .max(1)
}

/// 清掉名稱裡不允許的字元（保留中英文、數字、底線、連字號），並限長 24 字。
fn 淨化變數名(原始: &str) -> String {
    let mut 出 = String::new();
    for 字 in 原始.trim().chars() {
        if 字.is_alphanumeric() || 字 == '_' || 字 == '-' {
            出.push(字);
        } else if 字.is_whitespace() {
            出.push('_');
        }
        if 出.chars().count() >= 24 {
            break;
        }
    }
    let 出 = 出.trim_matches('_').to_string();
    if 出.is_empty() { "var".to_string() } else { 出 }
}

/// 產生不重複的變數名：撞名時自動加 _2、_3…；`排除序` 用於改名時排除自己。
fn 唯一變數名(既有: &[歷史變數], 想要: &str, 排除序: Option<usize>) -> String {
    let 基礎 = 淨化變數名(想要);
    let 已被用 = |名: &str| {
        既有
            .iter()
            .enumerate()
            .any(|(i, v)| Some(i) != 排除序 && v.名稱.eq_ignore_ascii_case(名))
    };
    if !已被用(&基礎) {
        return 基礎;
    }
    for n in 2..1000 {
        let 候選 = format!("{}_{}", 基礎, n);
        if !已被用(&候選) {
            return 候選;
        }
    }
    基礎
}

/// 自動命名的主題：取使用者輸入第一行的前幾個字
fn 自動主題(文字: &str) -> String {
    let 行 = 文字.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    let 短: String = 行
        .chars()
        .filter(|c| !"#*`>[]()".contains(*c))
        .take(10)
        .collect();
    let 名 = 淨化變數名(短.trim());
    if 名 == "var" { String::new() } else { 名 }
}

/// 自動摘要：優先取助手最後一次正式回答的第一行，其次使用者輸入
fn 自動摘要(片段: &[Message]) -> String {
    let 取一行 = |s: &str| -> String {
        s.lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("")
            .chars()
            .take(60)
            .collect()
    };
    for m in 片段.iter().rev() {
        if m.role == "assistant"
            && let Some(c) = m.content.as_deref().filter(|c| !c.trim().is_empty())
        {
            return 取一行(c);
        }
    }
    for m in 片段.iter() {
        if m.role == "user"
            && let Some(c) = m.content.as_deref().filter(|c| !c.trim().is_empty())
        {
            return 取一行(c);
        }
    }
    "（工具回合）".to_string()
}

/// 把一輪的訊息（使用者、助手、工具呼叫與結果）轉成給模型看的文字
fn 格式化輪次(片段: &[Message]) -> String {
    let mut 出 = String::new();
    for m in 片段 {
        match m.role.as_ref() {
            "user" => {
                let 文 = m.content.as_deref().unwrap_or("").trim();
                if !文.is_empty() {
                    出.push_str(&format!("【使用者】\n{}\n\n", 文));
                }
            }
            "assistant" => {
                if let Some(文) = m.content.as_deref().filter(|t| !t.trim().is_empty()) {
                    出.push_str(&format!("【助手】\n{}\n\n", 文.trim()));
                }
                if let Some(呼叫) = m.tool_calls.as_ref() {
                    let 名: Vec<&str> = 呼叫.iter().map(|t| t.function.name.as_str()).collect();
                    if !名.is_empty() {
                        出.push_str(&format!("【助手呼叫工具】{}\n\n", 名.join("、")));
                    }
                }
            }
            "tool" => {
                let 文 = m.content.as_deref().unwrap_or("").trim();
                let 截: String = 文.chars().take(4000).collect();
                出.push_str(&format!("【工具結果】\n{}\n\n", 截));
            }
            _ => {}
        }
    }
    出.trim_end().to_string()
}

/// 系統提示詞裡的「歷史變數」區塊：列出名稱、摘要、字數；釘選的把內容也附上
fn 變數提示詞(變數: &[歷史變數]) -> String {
    let mut 出 = String::from(
        "\n\n【歷史變數】舊輪次的對話已存成變數，你只看得到名稱、一行摘要與字數；\
         需要內容時呼叫 read_var(名稱)，名稱看不出來時用 search_vars(關鍵字)；\
         想替本輪命名可呼叫 name_turn(名稱, 摘要)（不呼叫就自動命名成 設{序}處地_{主題}）。\
         標記「釘選」的變數內容已附在下方，不必再讀。",
    );
    if 變數.is_empty() {
        出.push_str("\n（目前沒有歷史變數）");
        return 出;
    }
    出.push('\n');
    let mut 釘選預算 = 6000usize;
    for v in 變數 {
        let 字數 = v.內容.chars().count();
        出.push_str(&format!(
            "- {}{}：{}｜{} 字\n",
            v.名稱,
            if v.釘選 { "（釘選）" } else { "" },
            if v.摘要.trim().is_empty() { "（無摘要）" } else { v.摘要.trim() },
            字數
        ));
        if v.釘選 && 釘選預算 > 0 {
            let 上限 = 釘選預算.min(3000);
            let 取: String = v.內容.chars().take(上限).collect();
            let 實字 = 取.chars().count();
            出.push_str(&format!(
                "  ── 釘選內容 ──\n  {}\n",
                取.replace('\n', "\n  ")
            ));
            釘選預算 = 釘選預算.saturating_sub(實字);
        }
    }
    出
}

/// 一輪對話正常結束後，把它打包成歷史變數（只在 vars 模式）。
fn 收束本輪變數(會話: &mut 會話, 輪起點: usize, 待命名: &Option<(String, String)>) {
    if !變數模式() || 輪起點 >= 會話.訊息.len() {
        return;
    }
    let 片段 = &會話.訊息[輪起點..];
    let 有回應 = 片段.iter().any(|m| {
        m.role == "assistant"
            && (m.content.as_deref().map(|c| !c.trim().is_empty()).unwrap_or(false)
                || m.tool_calls.as_ref().map(|t| !t.is_empty()).unwrap_or(false))
    });
    if !有回應 {
        return;
    }
    let 內容 = 格式化輪次(片段);
    let 序 = 會話.變數.len() + 1;
    let (想名, 想摘要) = match 待命名 {
        Some((n, s)) => (n.clone(), s.clone()),
        None => (String::new(), String::new()),
    };
    let 預設名 = {
        let 主題 = 片段
            .iter()
            .find(|m| m.role == "user")
            .and_then(|m| m.content.as_deref())
            .map(自動主題)
            .unwrap_or_default();
        format!("設{}處地_{}", 序, if 主題.is_empty() { "對話".to_string() } else { 主題 })
    };
    let 名 = 唯一變數名(
        &會話.變數,
        if 想名.trim().is_empty() { &預設名 } else { 想名.trim() },
        None,
    );
    let 摘要 = if 想摘要.trim().is_empty() {
        自動摘要(片段)
    } else {
        想摘要.trim().chars().take(80).collect()
    };
    會話.變數.push(歷史變數 {
        名稱: 名,
        摘要,
        內容,
        釘選: false,
        序,
    });
}

/// 從後面數 `保留` 個使用者訊息，回傳那一輪在訊息裡的起始索引。
fn 最近輪次起點(訊息: &[Message], 保留: usize) -> usize {
    let mut 剩 = 保留.max(1);
    for (序, m) in 訊息.iter().enumerate().rev() {
        if m.role == "user" && m.tool_call_id.is_none() {
            剩 -= 1;
            if 剩 == 0 {
                return 序;
            }
        }
    }
    0
}

/// 處理歷史變數相關工具；回傳 None 代表不是變數工具，交回 adapter::執行工具。
fn 處理變數工具(
    名稱: &str,
    參數文字: &str,
    變數: &mut Vec<歷史變數>,
    待命名: &mut Option<(String, String)>,
) -> Option<String> {
    let 參數: serde_json::Value = serde_json::from_str(參數文字).unwrap_or_default();
    let 取字 = |鍵們: &[&str]| -> String {
        for k in 鍵們 {
            if let Some(v) = 參數.get(*k).and_then(|v| v.as_str()) {
                return v.trim().to_string();
            }
        }
        String::new()
    };
    let 清單字 = |變數: &[歷史變數]| -> String {
        if 變數.is_empty() {
            return "（目前沒有任何歷史變數）".to_string();
        }
        變數
            .iter()
            .map(|v| format!("{}（{}）", v.名稱, v.摘要))
            .collect::<Vec<_>>()
            .join("；")
    };
    match 名稱 {
        "read_var" => {
            let 名 = 取字(&["name", "名稱"]);
            if 名.is_empty() {
                return Some("[read_var] 未提供 name".to_string());
            }
            match 變數.iter().find(|v| v.名稱.eq_ignore_ascii_case(&名)) {
                Some(v) => {
                    let 上限 = 12000usize;
                    if v.內容.chars().count() > 上限 {
                        let 頭: String = v.內容.chars().take(上限).collect();
                        Some(format!(
                            "[變數 {}]（內容過長，僅顯示前 {} 字）\n{}",
                            v.名稱, 上限, 頭
                        ))
                    } else {
                        Some(format!("[變數 {}]\n{}", v.名稱, v.內容))
                    }
                }
                None => Some(format!(
                    "[read_var] 找不到變數「{}」。現有變數：{}",
                    名,
                    清單字(變數)
                )),
            }
        }
        "search_vars" => {
            let 詞 = 取字(&["keyword", "query", "關鍵字"]);
            if 詞.is_empty() {
                return Some("[search_vars] 未提供 keyword".to_string());
            }
            let 詞字: Vec<char> = 詞.to_lowercase().chars().collect();
            let mut 命中 = Vec::new();
            for v in 變數.iter() {
                let 名低 = v.名稱.to_lowercase();
                let 摘低 = v.摘要.to_lowercase();
                if 名低.contains(&詞.to_lowercase()) || 摘低.contains(&詞.to_lowercase()) {
                    命中.push(format!("- {}：{}", v.名稱, v.摘要));
                } else {
                    let 低: Vec<char> = v.內容.to_lowercase().chars().collect();
                    if 詞字.len() <= 低.len()
                        && let Some(位) = 低.windows(詞字.len()).position(|w| w == 詞字.as_slice())
                    {
                        let 起 = 位.saturating_sub(40);
                        let 片段: String = 低[起..].iter().take(120).collect();
                        命中.push(format!(
                            "- {}（片段）：…{}…",
                            v.名稱,
                            片段.replace('\n', " ")
                        ));
                    }
                }
                if 命中.len() >= 5 {
                    break;
                }
            }
            if 命中.is_empty() {
                Some(format!(
                    "[search_vars] 找不到含「{}」的變數。現有變數：{}",
                    詞,
                    清單字(變數)
                ))
            } else {
                Some(format!(
                    "[search_vars] 符合「{}」的變數：\n{}",
                    詞,
                    命中.join("\n")
                ))
            }
        }
        "rename_var" => {
            let 舊 = 取字(&["old_name", "舊名", "from"]);
            let 新 = 取字(&["new_name", "新名", "to"]);
            if 舊.is_empty() || 新.is_empty() {
                return Some("[rename_var] 需要 old_name 與 new_name".to_string());
            }
            match 變數.iter().position(|v| v.名稱.eq_ignore_ascii_case(&舊)) {
                Some(序) => {
                    let 新名 = 唯一變數名(變數, &新, Some(序));
                    變數[序].名稱 = 新名.clone();
                    Some(format!("[rename_var] 已改名：{} → {}", 舊, 新名))
                }
                None => Some(format!(
                    "[rename_var] 找不到變數「{}」。現有變數：{}",
                    舊,
                    清單字(變數)
                )),
            }
        }
        "pin_var" => {
            let 名 = 取字(&["name", "名稱"]);
            let 要釘 = 參數.get("pinned").and_then(|v| v.as_bool()).unwrap_or(true);
            match 變數.iter_mut().find(|v| v.名稱.eq_ignore_ascii_case(&名)) {
                Some(v) => {
                    v.釘選 = 要釘;
                    Some(format!(
                        "[pin_var] 已{}變數「{}」",
                        if 要釘 { "釘選" } else { "取消釘選" },
                        v.名稱
                    ))
                }
                None => Some(format!(
                    "[pin_var] 找不到變數「{}」。現有變數：{}",
                    名,
                    清單字(變數)
                )),
            }
        }
        "name_turn" => {
            let 名 = 取字(&["name", "名稱"]);
            let 摘要 = 取字(&["summary", "摘要"]);
            if 名.is_empty() && 摘要.is_empty() {
                return Some("[name_turn] 需要 name 或 summary".to_string());
            }
            *待命名 = Some((名, 摘要));
            Some("[name_turn] 已記下，本輪結束後會用這個名稱與摘要建立變數".to_string())
        }
        _ => None,
    }
}

/// 對話轉成模型看得懂也能改的 JSON（只存文字，圖片比照 sessions.json 不存）
#[allow(non_snake_case)]
fn 對話轉JSON(會話: &會話) -> Vec<serde_json::Value> {
    會話
        .訊息
        .iter()
        .map(|m| {
            let (role, content, tool_calls, tool_call_id) = m.拆存檔();
            let mut 物 = serde_json::Map::new();
            物.insert("role".into(), serde_json::json!(role));
            if let Some(c) = content {
                物.insert("content".into(), serde_json::json!(c));
            }
            if let Some(t) = tool_calls {
                物.insert("tool_calls".into(), t);
            }
            if let Some(i) = tool_call_id {
                物.insert("tool_call_id".into(), serde_json::json!(i));
            }
            if let Some(r) = m.推理.as_ref() {
                物.insert("reasoning_content".into(), serde_json::json!(r.to_string()));
            }
            serde_json::Value::Object(物)
        })
        .collect()
}

fn 寫對話檔到(根: &std::path::Path, 會話: &會話) {
    let 路徑 = 對話檔路徑於(根, &會話.名稱);
    if 會話.訊息.is_empty() {
        let _ = std::fs::remove_file(&路徑);
        return;
    }
    if let Some(父) = 路徑.parent() {
        let _ = std::fs::create_dir_all(父);
    }
    if let Ok(文字) = serde_json::to_string_pretty(&對話轉JSON(會話)) {
        let _ = std::fs::write(&路徑, 文字);
    }
}

/// 從檔案讀回對話。
///
/// 回傳 `Some` 代表「檔案內容與記憶體不同」，呼叫端應採用；
/// 回傳 `None` 代表檔案不存在、解析失敗、或與記憶體一致（不必覆蓋）。
/// 解析失敗一律當作沒改過——模型把 JSON 改壞不該讓整場對話消失。
fn 讀對話檔(根: &std::path::Path, 會話: &會話) -> Option<Vec<Message<'static>>> {
    let 文字 = std::fs::read_to_string(對話檔路徑於(根, &會話.名稱)).ok()?;
    let 資料: Vec<serde_json::Value> = serde_json::from_str(&文字).ok()?;
    if 資料.is_empty() {
        return None;
    }
    let mut 出: Vec<Message<'static>> = Vec::with_capacity(資料.len());
    for 項 in &資料 {
        let role = 項.get("role")?.as_str()?.to_string();
        let content = 項
            .get("content")
            .and_then(|c| c.as_str())
            .map(|c| c.to_string());
        let tool_calls = 項.get("tool_calls").cloned();
        let tool_call_id = 項
            .get("tool_call_id")
            .and_then(|i| i.as_str())
            .map(|i| i.to_string());
        let 推理 = 項
            .get("reasoning_content")
            .and_then(|r| r.as_str())
            .map(|r| r.to_string());
        出.push(Message::由存檔(role, content, tool_calls, tool_call_id, 推理));
    }
    // 與記憶體一致，故不覆蓋
    if 出.len() == 會話.訊息.len()
        && 出.iter().zip(會話.訊息.iter()).all(|(a, b)| {
            let (ar, ac, _, _) = a.拆存檔();
            let (br, bc, _, _) = b.拆存檔();
            ar == br && ac == bc
        })
    {
        return None;
    }
    Some(出)
}

fn 存會話(會話集: &[會話], 目前: usize) {
    // 談資一律落地成檔案（模型讀得到），不受 persist_sessions 影響
    for 會話 in 會話集 {
        寫談資檔(會話);
    }
    // 模型自主模式下，對話紀錄也同步成檔案，模型才能自己裁剪
    if 模型管上下文() {
        for 會話 in 會話集 {
            寫對話檔到(std::path::Path::new(&adapter::證據路徑現值()), 會話);
        }
    }
    if !是否持久化() {
        return;
    }
    let 資料: Vec<會話存檔> = 會話集
        .iter()
        .enumerate()
        .map(|(i, s)| 會話存檔 {
            名稱: s.名稱.clone(),
            訊息: s.訊息.iter().map(|m| {
                let (role, content, tool_calls, tool_call_id) = m.拆存檔();
                訊息存檔 {
                    role,
                    content,
                    tool_calls,
                    tool_call_id,
                    reasoning_content: m.推理.as_ref().map(|r| r.to_string()),
                }
            }).collect(),
            談資: s.談資.clone(),
            目前: i == 目前,
            提示次數: s.提示次數,
            模型談資: s.模型談資.clone(),
            累計提示次數: s.累計提示次數,
            重置紀錄: s.重置紀錄.clone(),
            變數: s.變數.clone(),
        })
        .collect();
    if let Ok(文字) = serde_json::to_string_pretty(&資料) {
        let _ = std::fs::write(會話檔, 文字);
    }
}

fn 讀會話() -> Option<(Vec<會話>, usize)> {
    if !是否持久化() {
        return None;
    }
    let 文字 = std::fs::read_to_string(會話檔).ok()?;
    let 資料: Vec<會話存檔> = serde_json::from_str(&文字).ok()?;
    if 資料.is_empty() {
        return None;
    }
    let mut 目前 = 0;
    let 會話集: Vec<會話> = 資料
        .into_iter()
        .enumerate()
        .map(|(i, d)| {
            if d.目前 {
                目前 = i;
            }
            會話 {
                名稱: d.名稱,
                訊息: d.訊息.into_iter()
                    .map(|m| Message::由存檔(m.role, m.content, m.tool_calls, m.tool_call_id, m.reasoning_content))
                    .collect(),
                談資: d.談資,
                提示次數: d.提示次數,
                模型談資: d.模型談資,
                累計提示次數: d.累計提示次數,
                重置紀錄: d.重置紀錄,
                變數: d.變數,
            }
        })
        .collect();
    Some((會話集, 目前))
}

/// 把會話集的名稱與目前索引送回 GUI 同步下拉／清單。
fn 同步會話清單(回報送: &Sender<回報>, ctx: &egui::Context, 會話集: &[會話], 目前: usize) {
    推送(回報送, ctx, 回報::會話清單(
        會話集.iter().map(|s| s.名稱.clone()).collect(),
        目前,
    ));
    if let Some(s) = 會話集.get(目前) {
        同步變數清單(回報送, ctx, &s.變數);
    }
}

/// 把目前會話的歷史變數清單（只帶摘要）送給 GUI 的「歷史變數」視窗。
fn 同步變數清單(回報送: &Sender<回報>, ctx: &egui::Context, 變數: &[歷史變數]) {
    let 清單: Vec<變數摘要> = 變數
        .iter()
        .map(|v| 變數摘要 {
            名稱: v.名稱.clone(),
            摘要: v.摘要.clone(),
            釘選: v.釘選,
            字數: v.內容.chars().count(),
        })
        .collect();
    推送(回報送, ctx, 回報::變數清單(清單));
}


/// 工具沒執行完就被中斷時，替剩下的 tool_calls 補上說明回覆——
/// 否則 assistant 的 tool_calls 配不到 tool 回覆，下一輪請求會被後端 400 拒絕。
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

/// 高風險操作的人工確認：送請求給 GUI，阻塞等學生按下確認或取消。
/// 逾時（120 秒）視為拒絕——寧可擋錯，不可放錯。
fn 請求人工確認(
    回報送: &Sender<回報>,
    ctx: &egui::Context,
    工具名: &str,
    參數: &str,
    原因: &str,
) -> bool {
    let 握把: Arc<(std::sync::Mutex<Option<bool>>, std::sync::Condvar)> =
        Arc::new((std::sync::Mutex::new(None), std::sync::Condvar::new()));
    let 摘要: String = format!("{} {}", 工具名, 參數).chars().take(300).collect();
    推送(
        回報送,
        ctx,
        回報::請求確認(摘要, 原因.to_string(), Arc::clone(&握把)),
    );
    let (鎖, 條件) = &*握把;
    let 截止 = std::time::Instant::now() + std::time::Duration::from_secs(120);
    let mut 值 = match 鎖.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    loop {
        if let Some(決定) = *值 {
            return 決定;
        }
        let 剩 = 截止.saturating_duration_since(std::time::Instant::now());
        if 剩.is_zero() {
            return false;
        }
        let (新, _) = match 條件.wait_timeout(值, 剩.min(std::time::Duration::from_millis(200))) {
            Ok(r) => r,
            Err(p) => p.into_inner(),
        };
        值 = 新;
    }
}

/// 把會話導成 Markdown。
///
/// 老師要看的不是「答案對不對」，是「過程長什麼樣」——
/// 問了幾次、用了幾次提示、有沒有一次貼上整份程式碼。
fn 匯出會話(會話: &會話) -> String {
    let mut 出 = String::new();
    出.push_str(&format!("# 會話紀錄：{}\n\n", 會話.名稱));
    出.push_str(&format!("- 匯出日期：{}\n", adapter::日期字串()));
    出.push_str(&format!("- 匯出時間：{}\n", adapter::時間字串()));
    出.push_str(&format!("- 提示使用次數（本輪）：{}\n", 會話.提示次數));
    出.push_str(&format!("- 累計提示次數：{}\n", 會話.累計提示次數));
    if 會話.重置紀錄.is_empty() {
        出.push_str("- 重置紀錄：無\n");
    } else {
        出.push_str(&format!("- 重置紀錄（共 {} 次）：{}\n", 會話.重置紀錄.len(), 會話.重置紀錄.join("、")));
    }
    出.push_str(&format!("- 訊息則數：{}\n\n---\n\n", 會話.訊息.len()));
    for (序, 訊息) in 會話.訊息.iter().enumerate() {
        let (角色, 內容, 工具, _) = 訊息.拆存檔();
        let 標題 = match 角色.as_str() {
            "user" => "使用者",
            "assistant" => "助手",
            "tool" => "工具結果",
            "system" => "系統",
            其他 => 其他,
        };
        出.push_str(&format!("## {}. {}\n\n", 序 + 1, 標題));
        if let Some(文字) = 內容.as_deref().filter(|t| !t.trim().is_empty()) {
            出.push_str(文字);
            出.push_str("\n\n");
        }
        if let Some(呼叫) = 工具 {
            let 名稱: Vec<&str> = 呼叫
                .as_array()
                .map(|組| {
                    組.iter()
                        .filter_map(|c| c.pointer("/function/name").and_then(|v| v.as_str()))
                        .collect()
                })
                .unwrap_or_default();
            if !名稱.is_empty() {
                出.push_str(&format!("> 工具呼叫：{}\n\n", 名稱.join("、")));
            }
        }
    }
    出
}

fn 組裝系統提示詞(
    系統提示詞: &str,
    談資: &str,
    提示次數: usize,
    會話名: &str,
    模型管上下文: bool,
) -> String {
    let 談資 = 談資.trim();
    let mut 出 = 系統提示詞.trim_end().to_string();
    if !談資.is_empty() {
        let 記憶 = format!("<shared_memory>\n{}\n</shared_memory>", 談資);
        出 = if 出.is_empty() { 記憶 } else { format!("{}\n\n{}", 出, 記憶) };
    }
    if 提示次數 > 0 {
        出.push_str(&提示進度(提示次數));
    }
    if 模型管上下文 {
        出.push_str(&format!(
            "\n\n【上下文】這場對話同步在 /app/對話/{}.json。\
             若上下文太長，你可以改寫該檔案——保留 role/content 結構，刪掉不需要的舊輪次或把長內容摘要成一段，\
             下一輪就會生效。不需要動它時就別動。",
            談資檔名(會話名)
        ));
    }
    // 自我驗證：寫完程式要自己跑起來看錯誤，不要只回「應該可以了」
    if !出.is_empty() {
        出.push_str("\n\n");
    }
    出.push_str(adapter::自我驗證提示);
    出
}

/// 提示次數達到這個數字後，模型可以給完整解法（但必須標記）。
/// 改這裡，`提示進度` 與按鈕 hover 文字會一起變。
const 提示程度: usize = 4;

/// 提示進度：讓模型知道學生已經用了幾次提示，決定要不要鬆手。
///
/// 門檻之前仍要引導；達到 `提示程度` 之後允許給完整解法，
/// 但必須留下「【已提供完整解法】」的標記，老師才看得出這題是誰解的。
fn 提示進度(次數: usize) -> String {
    if 次數 >= 提示程度 {
        format!(
            "\n\n【提示進度】學生已經用了 {} 次提示，明顯卡住。這次可以給出完整解法，\
             但必須在結尾單獨一行標註「【已提供完整解法】」，讓老師看得出來。",
            次數
        )
    } else {
        format!(
            "\n\n【提示進度】學生已經用了 {} 次提示。仍以引導為主，不要直接給完整解法。",
            次數
        )
    }
}

fn 啟動背景工作(指令收: Receiver<指令>, 回報送: Sender<回報>, 上下文: egui::Context) {
    std::thread::Builder::new()
        .name("ai-worker".into())
        .spawn(move || {
            let rt = match tokio::runtime::Runtime::new() {
                Ok(r) => r,
                Err(e) => {
                    推送錯誤(&回報送, &上下文, "無法建立 tokio runtime", e.to_string());
                    return;
                }
            };

            let 用戶 = reqwest::Client::new();
            let 初始供應商 = 讀取後端選擇();
            let mut 適配器 = match adapter::建立適配器(&初始供應商) {
                Ok(a) => a,
                Err(e) => {
                    推送錯誤(&回報送, &上下文, "無法建立適配器", e.to_string());
                    return;
                }
            };
            let (mut 會話集, mut 目前) = 讀會話()
                .unwrap_or_else(|| (vec![會話::新("預設會話")], 0));
            let 已恢復 = !會話集.is_empty() && 會話集.iter().any(|s| !s.訊息.is_empty() || !s.談資.is_empty());
            let mut 系統提示詞 = String::new();
            // 不在啟動時喚醒本機引擎（ling_server）：
            // 等使用者真的切換到那個供應商（見 指令::切換後端）或第一次送出訊息（見 adapter::寄柬）時才啟動。

            // 啟動時的能力探測也是異步，但在這裡用 block_on 完全沒問題，因為這條執行緒本來就專門負責等待，不是畫圖的主執行緒。
            rt.block_on(adapter::預備工具能力(&用戶, &mut *適配器));

            // 啟動 MCP 伺服器（config.json 的 mcp_servers）。沒設定就瞬間略過。
            let mcp設定 = adapter::mcp設定();
            if mcp設定.is_object() {
                let 數量 = rt.block_on(crate::mcp::啟動全部(&mcp設定));
                let 工具數 = crate::mcp::工具清單().len();
                推送(&回報送, &上下文, 回報::一行(format!(
                    "[MCP] 已啟動 {} 個伺服器，提供 {} 個工具",
                    數量, 工具數
                )));
            } else {
                // 即使沒設定也要初始化空的工具表，避免 工具清單() 回傳前 panic
                rt.block_on(crate::mcp::啟動全部(&serde_json::Value::Null));
            }

            推送(&回報送, &上下文, 回報::狀態(狀態文字(&*適配器)));
            推送(&回報送, &上下文, 回報::一行("[系統] 背景工作執行緒已就緒".into()));
            if 已恢復 {
                推送(&回報送, &上下文, 回報::一行(format!(
                    "[會話] 已從 {} 恢復 {} 個會話", 會話檔, 會話集.len()
                )));
            } else if 是否持久化() {
                推送(&回報送, &上下文, 回報::一行(format!("[會話] 已啟用持久化，變更將寫入 {}", 會話檔)));
            }
            同步會話清單(&回報送, &上下文, &會話集, 目前);

            // recv() 會阻塞等待，不燒 CPU；UI 關掉後通道斷開，執行緒自然結束
            while let Ok(指令) = 指令收.recv() {
                rt.block_on(處理指令(
                    指令,
                    &mut 適配器,
                    &mut 會話集,
                    &mut 目前,
                    &mut 系統提示詞,
                    &用戶,
                    &回報送,
                    &上下文,
                ));
            }
        })
        .expect("無法啟動背景工作執行緒");
}

/// 一則指令，便是一個完整的 智能體 回合（可能含多次工具呼叫）。
/// 邊運行邊回報，所以工具執行過程也能即時顯示在畫面上。
async fn 處理指令(
    指令: 指令,
    適配器: &mut Box<dyn 後端適配器>,
    會話集: &mut Vec<會話>,
    目前: &mut usize,
    系統提示詞: &mut String,
    用戶: &reqwest::Client,
    回報送: &Sender<回報>,
    ctx: &egui::Context,
) {
    match 指令 {
        指令::對話(文字, 圖片) => {
            推送(回報送, ctx, 回報::勞形(true));
            adapter::設停止(false); // 新的請求開始，清掉上次的停止旗標
            let 會話 = &mut 會話集[*目前];
            // 模型自主模式：先把模型可能改過的紀錄讀回來，再疊上這次的訊息
            if 模型管上下文() {
                let 根 = std::path::Path::new(&adapter::證據路徑現值()).to_path_buf();
                if let Some(檔案訊息) = 讀對話檔(&根, 會話) {
                    let 舊 = 會話.訊息.len();
                    let 新 = 檔案訊息.len();
                    會話.訊息 = 檔案訊息;
                    推送(
                        回報送,
                        ctx,
                        回報::一行(format!("[上下文] 已採用模型改寫的紀錄（{} → {} 則）", 舊, 新)),
                    );
                }
            }
            let 上下文 = &mut 會話.訊息;
            // 本輪起始位置（變數模式收束本輪時要從這裡切片）
            let 輪起點 = 上下文.len();
            // 模型可用 name_turn 工具替本輪命名與摘要，本輪結束時才建立變數
            let mut 待命名: Option<(String, String)> = None;
            let 記憶 = 合併記憶(&會話.談資, &會話.模型談資);
            let mut 完整系統提示詞 = 組裝系統提示詞(
                系統提示詞,
                &記憶,
                會話.提示次數,
                &會話.名稱,
                模型管上下文(),
            );
            if 變數模式() {
                完整系統提示詞.push_str(&變數提示詞(&會話.變數));
            }
            if 圖片.is_empty() {
                上下文.push(Message::起會("user", 文字));
            } else {
                推送(
                    回報送,
                    ctx,
                    回報::一行(format!("[圖片] 已附上 {} 張，隨訊息送出", 圖片.len())),
                );
                上下文.push(Message::帶圖("user", 文字, 圖片));
            }

            let 利器 = 建立利器(&**適配器);
            // 狀態雜湊：同一個工具+參數、或同一段錯誤，出現第二次就中斷並切換提示模式
            let mut 狀態追蹤 = adapter::狀態追蹤::default();

            '對話: for 第幾步 in 0..=最大工具步數 {
                if adapter::已停止() {
                    推送(回報送, ctx, 回報::一行("[系統] 已停止（機關停擺）".into()));
                    break '對話;
                }
                // 超窗自動降預算重試：第一次用正常預算，若後端回「超過上下文窗口」就砍半再試
                let 基礎預算: usize =
                    adapter::設定值("", "context_budget_chars", "CONTEXT_BUDGET_CHARS", "24000")
                        .parse()
                        .unwrap_or(24_000);
                // 模型自主模式把預算放寬四倍，但保留上限
                let 初始預算 = if 模型管上下文() { 基礎預算 * 4 } else { 基礎預算 };
                let mut 預算 = 初始預算;
                let mut 重試次數 = 0;
                let mut 限流重試次數 = 0;
                let (緩衝結果, 串流了內容, 串流了推理) = loop {
                    // 每次迴圈都重新從最新「上下文」組裝請求，模型才看得到上一步的工具結果
                    // 變數模式：只送最近幾輪，其餘舊輪次以「歷史變數表」呈現（見系統提示詞）
                    let 檢視: Vec<Message<'_>> = if 變數模式() {
                        let 起 = 最近輪次起點(上下文, 保留輪數());
                        上下文[起..].to_vec()
                    } else {
                        上下文.clone()
                    };
                    let mut 請求訊息: Vec<Message<'_>> = if 完整系統提示詞.trim().is_empty() {
                        檢視
                    } else {
                        let mut 暫時 = vec![Message::起會("system", 完整系統提示詞.as_str())];
                        暫時.extend(檢視);
                        暫時
                    };
                    let 丟棄 = crate::裁剪訊息(&mut 請求訊息, 預算);
                    if 丟棄 > 0 {
                        推送(
                            回報送,
                            ctx,
                            回報::一行(format!(
                                "[上下文] 已丟棄最舊的 {} 輪對話（超出預算 {} 字元）",
                                丟棄, 預算
                            )),
                        );
                    }
                    let 請求資訊 = 對話請求 {
                        model: Cow::Borrowed(適配器.模型()),
                        messages: &請求訊息,
                        tools: Some(&利器),
                    };

                    // 串流：增量邊到邊送給 GUI 顯示；最後仍組成一整包回應
                    let mut 本次內容 = false;
                    let mut 本次推理 = false;
                    let 這次 = {
                        let mut 回呼 = |片段: adapter::串流事件| {
                            match &片段 {
                                adapter::串流事件::內容(文) if !文.is_empty() => 本次內容 = true,
                                adapter::串流事件::推理(文) if !文.is_empty() => 本次推理 = true,
                                _ => {}
                            }
                            推送(回報送, ctx, 回報::串流片段(片段));
                        };
                        adapter::寄柬串流(用戶, &**適配器, &請求資訊, &mut 回呼).await
                    };
                    match 這次 {
                        Ok(b) => break (Ok(b), 本次內容, 本次推理),
                        Err(e) if adapter::是上下文過長(&e.to_string()) && 預算 > 400 && 重試次數 < 4 && !adapter::已停止() => {
                            重試次數 += 1;
                            預算 = (預算 / 2).max(400);
                            推送(
                                回報送,
                                ctx,
                                回報::一行(format!(
                                    "[上下文] 超過模型窗口，自動降預算重試（新預算 {} 字元）",
                                    預算
                                )),
                            );
                        }
                        // 429 限流：照 Retry-After 等一下再試（最多 2 次），別讓寫程式寫到一半直接中斷
                        Err(e) if adapter::是限流(&e.to_string()) && 限流重試次數 < 2 && !adapter::已停止() => {
                            限流重試次數 += 1;
                            let 全文 = e.to_string();
                            let 等 = adapter::限流等待秒數(&全文)
                                .unwrap_or(if 限流重試次數 == 1 { 2 } else { 5 })
                                .clamp(1, 60);
                            推送(
                                回報送,
                                ctx,
                                回報::一行(format!(
                                    "[系統] 後端限流（HTTP 429），{} 秒後自動重試（第 {}/2 次）",
                                    等, 限流重試次數
                                )),
                            );
                            // 用 等或停止 包住 sleep：等待期間按「機關停擺」也能馬上醒來
                            if adapter::等或停止(tokio::time::sleep(std::time::Duration::from_secs(等))).await.is_none() {
                                break (Err(e), false, false);
                            }
                        }
                        Err(e) => break (Err(e), false, false),
                    }
                };
                let 緩衝字段 = match 緩衝結果 {
                    Ok(b) => b,
                    Err(e) => {
                        if adapter::已停止() {
                            推送(回報送, ctx, 回報::一行("[系統] 已停止（機關停擺）".into()));
                        } else {
                            let 全文 = e.to_string();
                            推送錯誤(回報送, ctx, 錯誤摘要(&全文), 全文);
                        }
                        break;
                    }
                };
                // 串流途中被「機關停擺」打斷：保留已收到的部分進上下文，不執行工具
                if adapter::已停止() {
                    推送(回報送, ctx, 回報::一行("[系統] 已停止（機關停擺），保留已生成的部分".into()));
                    if let Ok(響應) = serde_json::from_slice::<對話響應>(&緩衝字段)
                        && let Some(首選) = 響應.choices.into_iter().next()
                    {
                        上下文.push(首選.訊息.轉為永久所有權());
                    }
                    break '對話;
                }

                let 響應: 對話響應 = match serde_json::from_slice(&緩衝字段) {
                    Ok(r) => r,
                    Err(e) => {
                        推送錯誤(
                            回報送,
                            ctx,
                            "回應解析失敗",
                            format!(
                                "{}；原始回傳：{}",
                                e,
                                String::from_utf8_lossy(&緩衝字段)
                            ),
                        );
                        break;
                    }
                };

                let Some(首選) = 響應.choices.into_iter().next() else {
                    推送(回報送, ctx, 回報::一行("[警告] 模型未回傳任何選項".into()));
                    break;
                };
                let mut 模型訊息 = 首選.訊息;
                let 允許工具 = 適配器.送出工具();
                // 保險：小模型把工具呼叫寫成 <tool_call> 文字但後端沒解析出來時，自己補解析
                if 允許工具
                    && 模型訊息.tool_calls.as_ref().map(|g| g.is_empty()).unwrap_or(true)
                    && let Some(內文) = 模型訊息.content.as_deref().map(str::to_string)
                    && 內文.contains("<tool_call>")
                {
                    let 對 = adapter::解析內嵌工具呼叫(&內文);
                    if !對.is_empty() {
                        let 乾淨 = adapter::去除工具呼叫區塊(&內文);
                        推送(
                            回報送,
                            ctx,
                            回報::一行(format!("[工具] 從文字裡解析出 {} 個工具呼叫（補救格式）", 對.len())),
                        );
                        模型訊息.content = if 乾淨.is_empty() { None } else { Some(Cow::Owned(乾淨)) };
                        模型訊息.tool_calls = Some(
                            對.iter()
                                .enumerate()
                                .map(|(i, (n, a))| ToolCall::新建(i, n, a))
                                .collect(),
                        );
                    }
                }

                if let Some(工具集) = 模型訊息
                    .tool_calls
                    .as_ref()
                    .filter(|組| 允許工具 && !組.is_empty())
                {
                    上下文.push(模型訊息.clone().轉為永久所有權());
                    let mut 中止對話 = false;
                    for (工具序, 工具) in 工具集.iter().enumerate() {
                        if adapter::已停止() {
                            補齊工具回覆(上下文, &工具集[工具序..], "[系統] 已停止（機關停擺），此工具未執行");
                            中止對話 = true;
                            break;
                        }
                        // 同一個工具、同一組參數出現第二次 → 模型在原地打轉，中斷並切提示模式
                        if 狀態追蹤.記錄呼叫(&工具.function.name, &工具.function.arguments)
                            == adapter::重複判斷::重複動作
                        {
                            推送(
                                回報送,
                                ctx,
                                回報::一行("[狀態] 偵測到重複的動作（同一工具與參數出現兩次），已中斷重試並強制切換為提示模式".into()),
                            );
                            adapter::設值("", "teaching_mode", "hint");
                            推送(回報送, ctx, 回報::強制教學模式(教學模式::提示));
                            補齊工具回覆(上下文, &工具集[工具序..], "[系統] 因重複動作中斷，此工具未執行");
                            中止對話 = true;
                            break;
                        }
                        推送(
                            回報送,
                            ctx,
                            回報::一行(format!("[工具] {}", 工具.function.name)),
                        );
                        // 高風險操作：必須學生親手確認（不依賴提示詞）
                        let 風險 = adapter::高風險原因(
                            &工具.function.name,
                            &工具.function.arguments,
                            &adapter::證據路徑現值(),
                        );
                        let 放行 = match &風險 {
                            Some(原因) => {
                                let 允許 = 請求人工確認(
                                    回報送,
                                    ctx,
                                    &工具.function.name,
                                    &工具.function.arguments,
                                    原因,
                                );
                                推送(
                                    回報送,
                                    ctx,
                                    回報::一行(if 允許 {
                                        format!("[確認] 學生已按下確認：{}", 原因)
                                    } else {
                                        format!("[確認] 學生取消：{}", 原因)
                                    }),
                                );
                                允許
                            }
                            None => true,
                        };
                        // update_memory 與歷史變數工具要動會話狀態，走不到 adapter 的無狀態通道
                        let 執行結果 = if !放行 {
                            "[已取消] 學生沒有確認這項高風險操作，未執行".to_string()
                        } else if 工具.function.name == "update_memory" {
                            處理記憶更新(
                                std::path::Path::new(&adapter::證據路徑現值()),
                                &會話.名稱,
                                &會話.談資,
                                &mut 會話.模型談資,
                                &工具.function.arguments,
                            )
                        } else if let Some(結果) = 處理變數工具(
                            &工具.function.name,
                            &工具.function.arguments,
                            &mut 會話.變數,
                            &mut 待命名,
                        ) {
                            if matches!(工具.function.name.as_str(), "rename_var" | "pin_var") {
                                同步變數清單(回報送, ctx, &會話.變數);
                            }
                            結果
                        } else {
                            adapter::執行工具(
                                用戶,
                                &工具.function.name,
                                &工具.function.arguments,
                                &adapter::證據路徑現值(),
                            )
                            .await
                        };
                        推送(
                            回報送,
                            ctx,
                            回報::一行(format!("[工具結果] {}", 執行結果.trim())),
                        );
                        上下文.push(Message {
                            role: Cow::Borrowed("tool"),
                            content: Some(Cow::Owned(執行結果.clone())),
                            tool_calls: None,
                            tool_call_id: Some(工具.id.clone()),
                            圖片: Vec::new(),
                            推理: None,
                        });
                        if 狀態追蹤.記錄結果(&執行結果) == adapter::重複判斷::重複錯誤 {
                            推送(
                                回報送,
                                ctx,
                                回報::一行("[狀態] 同樣的錯誤出現兩次，已中斷重試並強制切換為提示模式".into()),
                            );
                            adapter::設值("", "teaching_mode", "hint");
                            推送(回報送, ctx, 回報::強制教學模式(教學模式::提示));
                            補齊工具回覆(上下文, &工具集[工具序 + 1..], "[系統] 因重複錯誤中斷，此工具未執行");
                            中止對話 = true;
                            break;
                        }
                    }
                    if 中止對話 {
                        break '對話;
                    }
                    if 第幾步 == 最大工具步數 {
                        推送(
                            回報送,
                            ctx,
                            回報::一行(format!("[熔斷] 連續工具呼叫超過 {} 次", 最大工具步數)),
                        );
                        break;
                    }
                    continue;
                }

                // 思考模式的思維鏈：先顯示，再顯示正式回答（可用「顯示思考」開關關掉）
                // 串流時已經即時顯示過，就不再重複輸出
                if !串流了推理
                    && adapter::顯示思考()
                    && let Some(推理) = 模型訊息.推理.as_deref().filter(|t| !t.trim().is_empty()) {
                        推送(回報送, ctx, 回報::一行(format!("[思考] {}", 推理.trim())));
                    }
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
                if 有內容 {
                    if !串流了內容 {
                        推送(回報送, ctx, 回報::一行(format!("模型：{}", 模型訊息.content.as_deref().unwrap_or(""))));
                    }
                } else {
                    // 空回應要說清楚原因，不能只丟一句「未回傳文字」讓人猜
                    let 說明 = if 有推理 && !adapter::顯示思考() {
                        "[模型未回傳文字] 模型只輸出了思考內容（「顯示」目前關閉）；可勾選「顯示」查看，或把思考模式設為「關」"
                    } else if 有推理 {
                        "[模型未回傳文字] 模型只輸出了思考內容、沒有正式回答（可重試或換模型）"
                    } else if 有工具呼叫 {
                        "[模型未回傳文字] 模型只回傳了工具呼叫，但工具未啟用"
                    } else {
                        "[模型未回傳文字] 後端回傳了空內容（免費模型供應商暫時失敗或被限流很常見，可重試或換模型）"
                    };
                    推送(回報送, ctx, 回報::一行(說明.into()));
                }
                if 模型訊息.tool_calls.is_some() && !允許工具 {
                    推送(
                        回報送,
                        ctx,
                        回報::一行("[提示] 工具已停用，忽略模型回傳的 tool_calls".into()),
                    );
                }
                // 完全空的 assistant 訊息不要推進上下文：部分供應商會拒收空 content，
                // 也會讓下一輪模型看到一則沒有意義的空白回覆。
                if 有內容 || 有推理 || 有工具呼叫 {
                    上下文.push(模型訊息.轉為永久所有權());
                }
                // 變數模式：把這一輪打包成具名變數，下次只以「名稱＋摘要」出現
                收束本輪變數(會話, 輪起點, &待命名);
                if 變數模式() {
                    同步變數清單(回報送, ctx, &會話.變數);
                }
                break;
            }

            存會話(會話集, *目前);
            推送(回報送, ctx, 回報::勞形(false));
        }

        指令::切換後端(供應商) => match adapter::建立適配器(&供應商) {
            Ok(新適配器) => {
                // 把使用者選的後端寫進 config（單一來源 backend），下次啟動才記得
                adapter::設值("", "backend", &adapter::後端設定值(&供應商));
                
                if let Err(e) = adapter::確保本機引擎執行中(&*新適配器).await {
                    推送(回報送, ctx, 回報::一行(format!("[警告] {}", e)));
                        }
                *適配器 = 新適配器;
                adapter::預備工具能力(用戶, &mut **適配器).await;
                會話集[*目前].訊息.clear();
                會話集[*目前].變數.clear();
                同步變數清單(回報送, ctx, &會話集[*目前].變數);
                推送(
                    回報送,
                    ctx,
                    回報::一行(format!("[系統] 已切換至 {}，對話紀錄已清空", 適配器.名稱())),
                );
                推送(回報送, ctx, 回報::狀態(狀態文字(&**適配器)));
            }
            Err(e) => 推送錯誤(回報送, ctx, "切換後端失敗", e.to_string()),
        },

        指令::重載後端(供應商) => match adapter::建立適配器(&供應商) {
            Ok(新適配器) => {
                if let Err(e) = adapter::確保本機引擎執行中(&*新適配器).await {
                    推送(回報送, ctx, 回報::一行(format!("[警告] {}", e)));
                }
                *適配器 = 新適配器;
                adapter::預備工具能力(用戶, &mut **適配器).await;
                推送(回報送, ctx, 回報::狀態(狀態文字(&**適配器)));
            }
            Err(e) => 推送錯誤(回報送, ctx, "重新載入後端失敗", e.to_string()),
        },

        指令::重載MCP => {
            let 數量 = crate::mcp::重載(&adapter::mcp設定()).await;
            let 工具數 = crate::mcp::工具清單().len();
            推送(
                回報送,
                ctx,
                回報::一行(format!(
                    "[MCP] 設定已更新：{} 個伺服器、{} 個 MCP 工具（下一則對話生效）",
                    數量, 工具數
                )),
            );
        }

        指令::改模型(名稱) => {
            適配器.改模型(名稱);
            adapter::重探工具能力(用戶, &mut **適配器).await;
            推送(
                回報送,
                ctx,
                回報::一行(format!("[系統] 模型已設為 {}", 適配器.模型())),
            );
            推送(回報送, ctx, 回報::狀態(狀態文字(&**適配器)));
        }

        指令::設工具(策略) => {
            適配器.設工具策略(策略);
            adapter::預備工具能力(用戶, &mut **適配器).await;
            推送(回報送, ctx, 回報::狀態(狀態文字(&**適配器)));
        }

        指令::設系統提示詞(內容) => {
            *系統提示詞 = 內容.clone();
            let 摘要: String = 內容.chars().take(30).collect();
            let 尾巴 = if 內容.chars().count() > 30 { "…" } else { "" };
            推送(
                回報送,
                ctx,
                回報::一行(format!("[系統] 系統提示詞已更新：{}{}", 摘要, 尾巴)),
            );
        }

        指令::追加談資(內容) => {
            let 會話 = &mut 會話集[*目前];
            if !會話.談資.trim().is_empty() {
                會話.談資.push('\n');
            }
            會話.談資.push_str(內容.trim());
            let 字數 = 會話.談資.chars().count();
            推送(回報送, ctx, 回報::一行(format!(
                "[談資] 加以陟智（追加）→ 目前 {} 字，將以 <shared_memory> 注入系統提示詞", 字數
            )));
            存會話(會話集, *目前);
        }

        指令::重寫談資(內容) => {
            let 會話 = &mut 會話集[*目前];
            會話.談資 = 內容.trim().to_string();
            let 字數 = 會話.談資.chars().count();
            推送(回報送, ctx, 回報::一行(format!(
                "[談資] 筆走龍蛇（重寫）→ 目前 {} 字，將以 <shared_memory> 注入系統提示詞", 字數
            )));
            存會話(會話集, *目前);
        }

        指令::切換會話(索引) => {
            if 索引 < 會話集.len() {
                *目前 = 索引;
                推送(回報送, ctx, 回報::一行(format!(
                    "[會話] 已切換至「{}」（{} 則訊息，談資 {} 字）",
                    會話集[索引].名稱,
                    會話集[索引].訊息.len(),
                    會話集[索引].談資.chars().count()
                )));
                同步會話清單(回報送, ctx, 會話集, *目前);
                存會話(會話集, *目前);
            }
        }

        指令::新會話(名稱) => {
            let 名稱 = if 名稱.trim().is_empty() {
                let 已用: Vec<String> = 會話集.iter().map(|s| s.名稱.clone()).collect();
                新天干名(&已用)
            } else {
                名稱.trim().to_string()
            };
            會話集.push(會話::新(名稱.clone()));
            *目前 = 會話集.len() - 1;
            推送(回報送, ctx, 回報::一行(format!("[會話] 已新增並切換至「{}」", 名稱)));
            同步會話清單(回報送, ctx, 會話集, *目前);
            存會話(會話集, *目前);
        }

        指令::刪除會話(索引) => {
            if 會話集.len() <= 1 {
                推送(回報送, ctx, 回報::一行("[會話] 至少需保留一個會話，無法刪除".into()));
            } else if 索引 < 會話集.len() {
                let 移除 = 會話集.remove(索引);
                let 名稱 = 移除.名稱.clone();
                let _ = std::fs::remove_file(談資路徑(&移除.名稱));
                let _ = std::fs::remove_file(對話檔路徑(&移除.名稱));
                if *目前 >= 會話集.len() {
                    *目前 = 會話集.len() - 1;
                } else if *目前 > 索引 {
                    *目前 -= 1;
                }
                推送(回報送, ctx, 回報::一行(format!("[會話] 已刪除「{}」", 名稱)));
                同步會話清單(回報送, ctx, 會話集, *目前);
                存會話(會話集, *目前);
            }
        }

        指令::直接搜索(查詢, 筆數) => {
            match adapter::執行網頁搜索(用戶, &查詢, 筆數).await {
                Ok(文) => {
                    推送(回報送, ctx, 回報::一行(format!("[搜索] {}：\n{}", 查詢, 文)));
                }
                Err(e) => {
                    推送錯誤(回報送, ctx, "搜索失敗", e.to_string());
                }
            }
        }

        指令::清空 => {
            let 筆數 = 會話集[*目前].訊息.len();
            let 當時 = format!("{} {}", adapter::日期字串(), adapter::時間字串());
            會話集[*目前].訊息.clear();
            會話集[*目前].變數.clear();
            會話集[*目前].提示次數 = 0;
            會話集[*目前].重置紀錄.push(當時);
            同步變數清單(回報送, ctx, &會話集[*目前].變數);
            推送(回報送, ctx, 回報::提示次數(0));
            推送(
                回報送,
                ctx,
                回報::一行(format!("[系統] 已清空 {} 則對話紀錄", 筆數)),
            );
        }
        指令::記提示 => {
            let 會話 = &mut 會話集[*目前];
            會話.提示次數 += 1;
            會話.累計提示次數 += 1;
            let 次數 = 會話.提示次數;
            推送(回報送, ctx, 回報::提示次數(次數));
            推送(
                回報送,
                ctx,
                回報::一行(format!("[系統] 這是第 {} 次提示", 次數)),
            );
            存會話(會話集, *目前);
        }
        指令::改變數名(舊, 新) => {
            let 結果 = {
                let 會話 = &mut 會話集[*目前];
                match 會話.變數.iter().position(|v| v.名稱.eq_ignore_ascii_case(&舊)) {
                    Some(序) => {
                        let 新名 = 唯一變數名(&會話.變數, &新, Some(序));
                        會話.變數[序].名稱 = 新名.clone();
                        Ok(新名)
                    }
                    None => Err(format!("找不到變數「{}」", 舊)),
                }
            };
            match 結果 {
                Ok(新名) => {
                    存會話(會話集, *目前);
                    同步變數清單(回報送, ctx, &會話集[*目前].變數);
                    推送(回報送, ctx, 回報::一行(format!("[變數] 已改名：{} → {}", 舊, 新名)));
                }
                Err(e) => 推送錯誤(回報送, ctx, "變數改名失敗", e),
            }
        }

        指令::切換變數釘選(名, 釘) => {
            let 找到 = {
                let 會話 = &mut 會話集[*目前];
                match 會話.變數.iter_mut().find(|v| v.名稱.eq_ignore_ascii_case(&名)) {
                    Some(v) => {
                        v.釘選 = 釘;
                        Some(v.名稱.clone())
                    }
                    None => None,
                }
            };
            if let Some(顯示名) = 找到 {
                存會話(會話集, *目前);
                同步變數清單(回報送, ctx, &會話集[*目前].變數);
                推送(
                    回報送,
                    ctx,
                    回報::一行(format!(
                        "[變數] {}：{}",
                        if 釘 { "已釘選" } else { "已取消釘選" },
                        顯示名
                    )),
                );
            }
        }

        指令::匯出紀錄 => {
            let 會話 = &會話集[*目前];
            let 內容 = 匯出會話(會話);
            // 寫進使用者指定的工作目錄，而不是 exe 旁邊——學生要找得到、老師也收得到
            let 目錄 = std::path::Path::new(&adapter::證據路徑現值()).join("紀錄");
            let 檔名 = 目錄.join(format!(
                "{}-{}.md",
                adapter::日期字串(),
                adapter::時間字串().replace(':', "")
            ));
            let 結果 = std::fs::create_dir_all(&目錄).and_then(|_| std::fs::write(&檔名, &內容));
            match 結果 {
                Ok(_) => 推送(
                    回報送,
                    ctx,
                    回報::一行(format!("[系統] 紀錄已匯出：{}", 檔名.display())),
                ),
                Err(e) => 推送錯誤(回報送, ctx, "匯出失敗", e.to_string()),
            }
        }
    }
}

// =======================
// 前景：egui 應用程式
// =======================

pub struct GuiApp {
    輸入框: String,
    /// 待送出圖片（貼上或選檔加入），送出後清空
    待送圖片: Vec<圖片附件>,
    /// 附圖相關的提示文字（格式不支援、超過大小…）
    附件訊息: String,
    /// 全域配色
    外觀: 外觀設定,
    顯示外觀窗: bool,
    /// 背景圖片快取：(路徑, 貼圖)。路徑沒變就不重新解碼
    背景圖快取: Option<(String, egui::TextureHandle)>,
    聊天記錄: Vec<String>,
    狀態列: String,
    忙碌: bool,
    /// 注音／中文輸入法是否正在組字（Preedit 中）。
    /// 如此組字時`Enter`方為「選字」，而非「送出」。
    注音組字中: bool,
    /// logic() 算出的送出意圖，暫存給ui()方法使用，且0.37版本將update拆成兩階段
    待送出: bool,

    選定供應商: String,
    選定工具: 工具策略,
    選定教學: 教學模式,
    選定思考: 思考模式,
    /// 是否顯示模型的思考內容（勾選後寫進 config，下個回覆生效）
    顯示思考: bool,
    /// 目前會話用掉的提示次數（由背景工作執行緒回報）
    提示次數: usize,
    /// 等待學生確認的高風險操作：(操作說明, 原因, 結果握把)
    待確認: Option<(String, String, Arc<(std::sync::Mutex<Option<bool>>, std::sync::Condvar)>)>,
    /// 串流目前追加到哪一種行（None＝目前沒有在串流）
    串流中: Option<串流種類>,
    模型輸入: String,

    系統提示詞: String,
    顯示系統提示詞: bool,

    搜索詞: String,
    顯示搜索窗: bool,

    顯示監控窗: bool,
    監控頁: u8,

    顯示目錄窗: bool,
    瀏覽路徑: String,
    路徑輸入: String,
    子目錄: Vec<String>,
    已列路徑: String,
    目錄訊息: String,

    用wsl: bool,
    用podman: bool,

    顯示談資窗: bool,
    談資草稿: String,
    顯示變數窗: bool,
    變數清單: Vec<變數摘要>,
    變數名稱草稿: Vec<String>,
    會話清單: Vec<String>,
    目前會話: usize,
    新會話名: String,
    顯示會話窗: bool,

    指令送: Sender<指令>,
    回報收: Receiver<回報>,
    /// 上次檢查 config.json 是否有外部修改的時間（熱重載節流用）
    上次設定檢查: std::time::Instant,
    /// 錯誤紀錄（右側錯誤面板）：不混進聊天記錄
    錯誤清單: Vec<錯誤項目>,
    /// 右側錯誤面板是否打開（由右上角小圖標切換）
    顯示錯誤面板: bool,
    /// 目前展開詳情的是哪一筆錯誤
    展開錯誤: Option<usize>,
}

impl GuiApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let 字型 = 載入中文字型(&cc.egui_ctx);
        // 開場就把上次存下來的主題套上，不然第一幀會閃一下預設深色
        let 外觀 = 外觀設定::讀取();
        cc.egui_ctx.set_visuals(外觀.轉視覺());

        let (指令送, 指令收) = mpsc::channel();
        let (回報送, 回報收) = mpsc::channel();
        啟動背景工作(指令收, 回報送, cc.egui_ctx.clone());
        let 初始供應商 = 讀取後端選擇();
        let (用wsl, 用podman) = adapter::環境狀態();
        let 環境摘要 = format!(
            "[系統] 執行環境：{} + {}",
            if 用wsl { "WSL" } else { "Windows" },
            if 用podman { "Podman 沙箱" } else { "本機（無沙箱）" }
        );

        Self {
            輸入框: String::new(),
            待送圖片: Vec::new(),
            附件訊息: String::new(),
            外觀,
            顯示外觀窗: false,
            背景圖快取: None,
            聊天記錄: vec![format!("[系統] 中文字型：{}\n", 字型), 環境摘要],
            狀態列: "正在初始化…".into(),
            忙碌: false,
            注音組字中: false,
            待送出: false,
            選定供應商: 初始供應商,
            選定工具: 工具策略::自動,
            選定教學: adapter::教學模式現值(),
            選定思考: adapter::思考模式現值(),
            顯示思考: adapter::顯示思考(),
            提示次數: 0,
            待確認: None,
            串流中: None,
            模型輸入: String::new(),
            系統提示詞: String::new(),
            顯示系統提示詞: false,
            搜索詞: String::new(),
            顯示搜索窗: false,
            顯示監控窗: false,
            監控頁: 0,
            顯示目錄窗: false,
            瀏覽路徑: adapter::工作目錄顯示(),
            路徑輸入: String::new(),
            子目錄: Vec::new(),
            已列路徑: String::new(),
            目錄訊息: String::new(),
            用wsl: adapter::環境狀態().0,
            用podman: adapter::環境狀態().1,
            顯示談資窗: false,
            談資草稿: String::new(),
            顯示變數窗: false,
            變數清單: Vec::new(),
            變數名稱草稿: Vec::new(),
            會話清單: vec!["預設會話".to_string()],
            目前會話: 0,
            新會話名: String::new(),
            顯示會話窗: false,
            指令送,
            回報收,
            上次設定檢查: std::time::Instant::now(),
            錯誤清單: Vec::new(),
            顯示錯誤面板: false,
            展開錯誤: None,
        }
    }

    fn 送出(&mut self) {
        let 文字 = self.輸入框.trim().to_string();
        // 只有圖片、沒有文字也要能送（例如「這張圖哪裡錯？」直接貼圖）
        if (文字.is_empty() && self.待送圖片.is_empty()) || self.忙碌 {
            return;
        }
        let 圖片: Vec<String> = self.待送圖片.iter().map(|圖| 圖.資料網址.clone()).collect();
        self.輸入框.clear();
        self.待送圖片.clear();
        self.附件訊息.clear();
        if 圖片.is_empty() {
            self.聊天記錄.push(format!("爾曰：{}", 文字));
        } else {
            self.聊天記錄
                .push(format!("你：{}（附圖 {} 張）", 文字, 圖片.len()));
        }
        self.忙碌 = true;
        let _ = self.指令送.send(指令::對話(文字, 圖片));
    }

    /// 把一張圖片加進待送清單，順便更新提示文字
    fn 加入圖片(&mut self, 結果: Result<圖片附件, String>) {
        match 結果 {
            Ok(圖) => {
                self.附件訊息 = format!("已附加：{}", 圖.名稱);
                self.待送圖片.push(圖);
            }
            Err(訊息) => self.附件訊息 = 訊息,
        }
    }

    /// 從檔案路徑讀一張圖（拖放、選檔共用）
    fn 加入圖片檔(&mut self, 路徑: &std::path::Path, ctx: &egui::Context) {
        let 名稱 = 路徑
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "圖片".into());
        match std::fs::read(路徑) {
            Ok(位元) => self.加入圖片(圖片附件::由位元組(&名稱, &位元, ctx)),
            Err(e) => self.附件訊息 = format!("讀取 {} 失敗：{}", 名稱, e),
        }
    }

    /// 系統原生選檔對話框（rfd）。比自製瀏覽器快，而且能直接用系統的「最近使用」。
    fn 選擇圖片檔(&mut self, ctx: &egui::Context) {
        let 目前 = adapter::工作目錄顯示();
        let mut 對話 = rfd::FileDialog::new()
            .set_title("選擇要給模型的圖片")
            .add_filter("圖片", &["png", "jpg", "jpeg", "gif", "webp"]);
        if std::path::Path::new(&目前).is_dir() {
            對話 = 對話.set_directory(&目前);
        }
        if let Some(路徑組) = 對話.pick_files() {
            for 路徑 in 路徑組 {
                self.加入圖片檔(&路徑, ctx);
            }
        }
    }

    /// 系統原生資料夾選取。原本的自製瀏覽器保留（無需額外依賴），
    /// 這裡多一條「一次跳到目標資料夾」的路。
    fn 選擇工作目錄(&mut self) {
        let 目前 = adapter::工作目錄顯示();
        let mut 對話 = rfd::FileDialog::new().set_title("選擇工作目錄");
        if std::path::Path::new(&目前).is_dir() {
            對話 = 對話.set_directory(&目前);
        }
        if let Some(目錄) = 對話.pick_folder() {
            adapter::設證據路徑(&目錄.to_string_lossy());
            let 顯示 = adapter::工作目錄顯示();
            self.目錄訊息 = format!("已切換：{}", 顯示);
            self.瀏覽路徑 = 顯示;
            self.已列路徑.clear();
        }
    }

    /// config.json 被外部修改時（記事本改檔），把 GUI 顯示狀態與後端同步成最新設定
    fn 同步外部設定(&mut self, ctx: &egui::Context, 舊快照: &serde_json::Value) {
        // 外觀
        let 新外觀 = 外觀設定::讀取();
        if 新外觀 != self.外觀 {
            self.外觀 = 新外觀;
            self.背景圖快取 = None;
            ctx.set_visuals(self.外觀.轉視覺());
        }
        // 教學／思考／顯示思考
        self.選定教學 = adapter::教學模式現值();
        self.選定思考 = adapter::思考模式現值();
        self.顯示思考 = adapter::顯示思考();
        // 工具策略
        if let Some(策略) = 工具策略::解析(&adapter::設定值("", "tools", "AI_TOOLS", "auto"))
            && 策略 != self.選定工具
        {
            self.選定工具 = 策略;
            let _ = self.指令送.send(指令::設工具(策略));
        }
        // 執行環境
        let (用wsl, 用podman) = adapter::環境狀態();
        self.用wsl = 用wsl;
        self.用podman = 用podman;
        // 後端／供應商：請背景重建適配器（模型、金鑰、base_url 的修改都會生效，不清對話）
        let 供應商 = adapter::目前後端選擇();
        let 新供應商 = if 供應商.is_empty() {
            self.選定供應商.clone()
        } else {
            供應商
        };
        self.選定供應商 = 新供應商.clone();
        // 只有會影響適配器的設定變了才重建（改外觀／思考開關之類不用重連後端）
        let 新快照 = adapter::設定快照();
        let 後端相關 = ["backend", "deepseek", "coarena", "providers", "tools"];
        if 後端相關.iter().any(|k| 舊快照.get(k) != 新快照.get(k)) {
            let _ = self.指令送.send(指令::重載後端(新供應商));
        }
        if 舊快照.get("mcp_servers") != 新快照.get("mcp_servers") {
            let _ = self.指令送.send(指令::重載MCP);
        }
        self.聊天記錄.push("[系統] 已重新載入 config.json".to_string());
    }

    /// 畫全域背景：圖片優先，其次漸層；都沒開就交給 panel_fill 的純色。
    fn 畫背景(&mut self, ctx: &egui::Context) {
        let 矩形 = ctx.content_rect();
        if 矩形.width() <= 0.0 || 矩形.height() <= 0.0 {
            return;
        }
        let 畫家 = ctx.layer_painter(egui::LayerId::background());

        if let Some(路徑) = self.外觀.背景圖.clone() {
            let 需要載入 = self
                .背景圖快取
                .as_ref()
                .map(|(舊, _)| 舊 != &路徑)
                .unwrap_or(true);
            if 需要載入 {
                self.背景圖快取 = 載入背景貼圖(ctx, &路徑).map(|t| (路徑.clone(), t));
                if self.背景圖快取.is_none() {
                    // 載入失敗：清掉設定，免得每幀都重試
                    self.外觀.背景圖 = None;
                    self.外觀.存檔();
                    ctx.request_repaint();
                }
            }
            if let Some((_, 貼圖)) = &self.背景圖快取 {
                let [圖寬, 圖高] = 貼圖.size();
                let (圖寬, 圖高) = (圖寬 as f32, 圖高 as f32);
                let (視寬, 視高) = (矩形.width(), 矩形.height());
                // cover-fit：保持比例填滿畫面，置中裁切
                let 縮放 = (視寬 / 圖寬).max(視高 / 圖高);
                let 可視寬 = (視寬 / (圖寬 * 縮放)).min(1.0);
                let 可視高 = (視高 / (圖高 * 縮放)).min(1.0);
                let u0 = (1.0 - 可視寬) / 2.0;
                let v0 = (1.0 - 可視高) / 2.0;
                let uv = egui::Rect::from_min_max(
                    egui::pos2(u0, v0),
                    egui::pos2(u0 + 可視寬, v0 + 可視高),
                );
                畫家.image(貼圖.id(), 矩形, uv, egui::Color32::WHITE);
                // 半透明遮罩：讓文字在圖片上仍看得清楚
                let 罩 = egui::Color32::from_rgba_unmultiplied(
                    self.外觀.背景.r(),
                    self.外觀.背景.g(),
                    self.外觀.背景.b(),
                    150,
                );
                畫家.rect_filled(矩形, 0.0, 罩);
                return;
            }
        }

        if self.外觀.漸層 {
            let 起 = self.外觀.背景;
            let 迄 = self.外觀.漸層迄;
            let 中 = 混色(起, 迄, 0.5);
            let mut 網格 = egui::Mesh::default();
            網格.colored_vertex(矩形.left_top(), 起);
            網格.colored_vertex(矩形.right_top(), 中);
            網格.colored_vertex(矩形.right_bottom(), 迄);
            網格.colored_vertex(矩形.left_bottom(), 中);
            網格.add_triangle(0, 1, 2);
            網格.add_triangle(0, 2, 3);
            畫家.add(egui::Shape::mesh(網格));
        }
    }

    fn 收取回報(&mut self) {
        // try_recv 不阻塞：沒訊息就立刻回來畫下一幀
        while let Ok(回報) = self.回報收.try_recv() {
            match 回報 {
                回報::一行(文字) => {
                    self.串流中 = None;
                    self.聊天記錄.push(文字);
                }
                回報::串流片段(片段) => match 片段 {
                    adapter::串流事件::推理(文) => {
                        // 「顯示思考」關掉時，推理片段直接忽略
                        if self.顯示思考 && !文.is_empty() {
                            if self.串流中 != Some(串流種類::推理) {
                                self.聊天記錄.push("[思考] ".to_string());
                                self.串流中 = Some(串流種類::推理);
                            }
                            if let Some(末) = self.聊天記錄.last_mut() {
                                末.push_str(&文);
                            }
                        }
                    }
                    adapter::串流事件::內容(文) => {
                        if !文.is_empty() {
                            if self.串流中 != Some(串流種類::內容) {
                                self.聊天記錄.push("模型：".to_string());
                                self.串流中 = Some(串流種類::內容);
                            }
                            if let Some(末) = self.聊天記錄.last_mut() {
                                末.push_str(&文);
                            }
                        }
                    }
                },
                回報::狀態(文字) => self.狀態列 = 文字,
                回報::勞形(值) => self.忙碌 = 值,
                回報::會話清單(清單, 目前) => {
                    self.會話清單 = 清單;
                    self.目前會話 = 目前;
                }
                回報::提示次數(次數) => self.提示次數 = 次數,
                回報::強制教學模式(模式) => self.選定教學 = 模式,
                回報::請求確認(描述, 原因, 握把) => {
                    self.待確認 = Some((描述, 原因, 握把));
                }
                回報::錯誤(摘要, 詳情) => {
                    self.串流中 = None;
                    self.錯誤清單.push(錯誤項目 {
                        時間: adapter::時間字串(),
                        摘要,
                        詳情,
                    });
                    // 只留最近 100 筆，避免長時間使用一直長大
                    if self.錯誤清單.len() > 100 {
                        let 多 = self.錯誤清單.len() - 100;
                        self.錯誤清單.drain(..多);
                        if let Some(序) = self.展開錯誤.as_mut() {
                            *序 = 序.saturating_sub(多);
                        }
                    }
                }
                回報::變數清單(清單) => {
                    self.變數名稱草稿 = 清單.iter().map(|v| v.名稱.clone()).collect();
                    self.變數清單 = 清單;
                }
            }
        }
    }

    /// 在「任何」TextEdit 處理事件之前呼叫（頂部的模型輸入框也是 TextEdit，會抹除事件）。
    /// 一次讀取同時完成兩件事：
    ///   1. 追蹤注音是否正在組字（Preedit 中的 Enter 是選字，不是送出）
    ///   2. 判斷這一幀是否按了「全新的」Enter（排除按住不放的 key-repeat）
    /// 回傳：是否為有效的`送出Enter`(還需搭配輸入框有無焦點)
    fn 讀取輸入事件(&mut self, ctx: &egui::Context) -> bool {
        ctx.input(|i| {
            let mut 按下全新按鍵 = false;
            let mut 本幀剛選字 = false;
            for 事件 in &i.events {
                match 事件 {
                    //此時的 Enter 是「選字」
                    egui::Event::Ime(egui::ImeEvent::Preedit { .. }) => {
                        self.注音組字中 = true;
                    }
                    // 選字完成：清除組字狀態，但要記住「本幀剛選字」
                    // Windows 注音有時會把 Commit 與 Key::Enter 放在同一幀，
                    // 那個 Enter 是選字副作用，不能當成送出。
                    egui::Event::Ime(egui::ImeEvent::Commit(_)) => {
                        self.注音組字中 = false;
                        本幀剛選字 = true;
                    }
                    egui::Event::Key {
                        key: egui::Key::Enter,
                        pressed: true,
                        repeat: false,
                        ..
                    } => 按下全新按鍵 = true,
                    _ => {}
                }
            }
            按下全新按鍵 && !本幀剛選字
        })
    }
}

impl eframe::App for GuiApp {
    /// update為兩階段：logic只處理資料（收 channel、讀輸入事件）。
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.收取回報();
        // config.json 熱重載：每 300ms 比對一次修改時間，外部改檔立即同步
        if self.上次設定檢查.elapsed() >= std::time::Duration::from_millis(300) {
            self.上次設定檢查 = std::time::Instant::now();
            let 舊快照 = adapter::設定快照();
            if adapter::若設定已變更就重讀() {
                self.同步外部設定(ctx, &舊快照);
            }
        }
        // 必須在任何 TextEdit 之前讀，否則 Event::Ime / Key 會被吃掉。
        // logic() 在 ui() 之前執行，正好滿足這個時機需求。
        let 送出鍵 = self.讀取輸入事件(ctx);
        // 把結果暫存，讓 ui() 使用（logic 與 ui 是不同方法，無法共用區域變數）
        self.待送出 = 送出鍵 && !self.注音組字中 && !self.忙碌;

        // Ctrl+V：剪貼簿裡有圖片就當附件；沒有就放行，讓 egui 照常貼上文字
        let 按下貼上 = ctx.input(|i| {
            i.modifiers.command && !i.modifiers.shift && i.key_pressed(egui::Key::V)
        });
        if 按下貼上 && !self.忙碌
            && let Some(圖) = 剪貼簿圖片(ctx) {
                self.加入圖片(Ok(圖));
            }

        // 拖放：資料夾 → 切工作目錄；圖片 → 附件
        for 檔 in ctx.input(|i| i.raw.dropped_files.clone()) {
            let 路徑 = 檔.path().to_path_buf();
            if 路徑.as_os_str().is_empty() {
                continue;
            }
            if 路徑.is_dir() {
                adapter::設證據路徑(&路徑.to_string_lossy());
                let 顯示 = adapter::工作目錄顯示();
                self.目錄訊息 = format!("已切換：{}", 顯示);
                self.瀏覽路徑 = 顯示;
                self.已列路徑.clear();
            } else {
                self.加入圖片檔(&路徑, ctx);
            }
        }
    }

    /// 第二階段：只負責繪製。傳入的 Ui 沒有 margin，需自行包 Panel。
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let 可以送出 = self.待送出;
        self.畫背景(ui.ctx());

        egui::Panel::top("設定列").show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label("後端");
                let 原本供應商 = self.選定供應商.clone();
                let 選項 = adapter::通用供應商選項();
                let 顯示目前 = 選項
                    .iter()
                    .find(|(鍵, _)| *鍵 == self.選定供應商)
                    .map(|(鍵, 名)| {
                        if 名 == 鍵 {
                            鍵.clone()
                        } else {
                            format!("{}（{}）", 名, 鍵)
                        }
                    })
                    .unwrap_or_else(|| {
                        if self.選定供應商.is_empty() {
                            "（未指定）".to_string()
                        } else {
                            self.選定供應商.clone()
                        }
                    });
                egui::ComboBox::from_id_salt("後端選單")
                    .selected_text(顯示目前)
                    .width(170.0)
                    .show_ui(ui, |ui| {
                        // 所有後端都走通用後端，清單直接列出 config.json 的 providers
                        if 選項.is_empty() {
                            ui.label(egui::RichText::new("（config.json 尚無 providers）").small().weak());
                        }
                        for (鍵, 顯示名) in &選項 {
                            let 已選 = self.選定供應商 == *鍵;
                            let 標籤 = if 顯示名 == 鍵 {
                                鍵.clone()
                            } else {
                                format!("{}（{}）", 顯示名, 鍵)
                            };
                            if ui.selectable_label(已選, 標籤).clicked() {
                                self.選定供應商 = 鍵.clone();
                            }
                        }
                    });
                if self.選定供應商 != 原本供應商 && !self.忙碌 {
                    let _ = self
                        .指令送
                        .send(指令::切換後端(self.選定供應商.clone()));
                }

                ui.separator();
                ui.label("模型");
                ui.add_enabled(
                    !self.忙碌,
                    egui::TextEdit::singleline(&mut self.模型輸入)
                        .hint_text("輸入模型名稱")
                        .desired_width(180.0),
                );
                if ui
                    .add_enabled(
                        !self.忙碌 && !self.模型輸入.trim().is_empty(),
                        egui::Button::new("套用"),
                    )
                    .clicked()
                {
                    let _ = self
                        .指令送
                        .send(指令::改模型(self.模型輸入.trim().to_string()));
                }

                ui.separator();
                ui.label("工具");
                let 原工具 = self.選定工具;
                egui::ComboBox::from_id_salt("工具選單")
                    .selected_text(工具名稱(self.選定工具))
                    .width(70.0)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.選定工具, 工具策略::自動, "auto");
                        ui.selectable_value(&mut self.選定工具, 工具策略::開啟, "on");
                        ui.selectable_value(&mut self.選定工具, 工具策略::關閉, "off");
                    });
                if self.選定工具 != 原工具 && !self.忙碌 {
                    let _ = self.指令送.send(指令::設工具(self.選定工具));
                }

                ui.separator();
                // 教學模式只影響系統提示詞，不必重送指令，寫進 config 下次請求就生效
                ui.label("教學");
                let 原教學 = self.選定教學;
                egui::ComboBox::from_id_salt("教學選單")
                    .selected_text(self.選定教學.名稱())
                    .width(64.0)
                    .show_ui(ui, |ui| {
                        for 模式 in [教學模式::答案, 教學模式::提示, 教學模式::講解] {
                            ui.selectable_value(&mut self.選定教學, 模式, 模式.名稱());
                        }
                    });
                if self.選定教學 != 原教學 {
                    adapter::設值("", "教師模式", self.選定教學.鍵());
                }

                ui.separator();
                // 思考模式也只影響請求參數，寫進 config 下個請求就生效
                ui.label("思考");
                let 原思考 = self.選定思考;
                egui::ComboBox::from_id_salt("思考選單")
                    .selected_text(self.選定思考.名稱())
                    .width(64.0)
                    .show_ui(ui, |ui| {
                        for 模式 in [思考模式::自動, 思考模式::開, 思考模式::關] {
                            ui.selectable_value(&mut self.選定思考, 模式, 模式.名稱());
                        }
                    });
                if self.選定思考 != 原思考 {
                    adapter::設值("", "是否思考", self.選定思考.鍵());
                }
                let 原顯示思考 = self.顯示思考;
                ui.checkbox(&mut self.顯示思考, "顯示")
                    .on_hover_text("顯示／隱藏模型的思考內容（[思考] 那幾行）；不影響送給模型的內容");
                if self.顯示思考 != 原顯示思考 {
                    adapter::設值(
                        "",
                        "show_thinking",
                        if self.顯示思考 { "true" } else { "false" },
                    );
                }

                ui.separator();
                ui.label("系統");
                let 原wsl = self.用wsl;
                egui::ComboBox::from_id_salt("系統選單")
                    .selected_text(if self.用wsl { "WSL" } else { "Windows" })
                    .width(80.0)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.用wsl, false, "Windows");
                        ui.selectable_value(&mut self.用wsl, true, "WSL");
                    });
                if self.用wsl != 原wsl {
                    adapter::設環境(self.用wsl, self.用podman);
                }

                ui.label("沙箱");
                let 原podman = self.用podman;
                egui::ComboBox::from_id_salt("沙箱選單")
                    .selected_text(if self.用podman { "Podman" } else { "無" })
                    .width(65.0)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.用podman, true, "Podman");
                        ui.selectable_value(&mut self.用podman, false, "無沙箱（本機）");
                    });
                if self.用podman != 原podman {
                    adapter::設環境(self.用wsl, self.用podman);
                }

                ui.separator();
                let 目前目錄 = adapter::工作目錄顯示();
                let 顯示 = if 目前目錄.chars().count() > 28 {
                    format!("…{}", 目前目錄.chars().rev().take(26).collect::<String>().chars().rev().collect::<String>())
                } else {
                    目前目錄.clone()
                };
                if ui
                    .button(format!("工作目錄：{}", 顯示))
                    .on_hover_text(format!("容器內的/app，對應本機 {}\n點擊可切換磁碟與任意子目錄", 目前目錄))
                    .clicked()
                {
                    self.瀏覽路徑 = 目前目錄;
                    self.路徑輸入 = self.瀏覽路徑.clone();
                    self.已列路徑.clear();
                    self.目錄訊息.clear();
                    self.顯示目錄窗 = true;
                }

                ui.separator();
                // 只在引導模式下出現：答案模式沒有「提示」可言
                if self.選定教學 != 教學模式::答案 {
                    let 可提示 = !self.忙碌;
                    let 鈕 = ui.add_enabled(可提示, egui::Button::new("給我提示"));
                    if 鈕
                        .on_hover_text(format!(
                            "已用 {} 次。第 {} 次之後模型可以給完整解法，但會標記「已提供完整解法」",
                            self.提示次數, 提示程度
                        ))
                        .clicked()
                    {
                        let _ = self.指令送.send(指令::記提示);
                        self.聊天記錄.push("爾曰：我卡住了，給我一個提示".to_string());
                        self.忙碌 = true;
                        let _ = self.指令送.send(指令::對話(
                            "我卡住了，給我一個提示。請依教學模式給我方向，不要直接給完整程式碼。".to_string(),
                            Vec::new(),
                        ));
                    }
                    if self.提示次數 > 0 {
                        ui.label(
                            egui::RichText::new(format!("提示 {}", self.提示次數))
                                .small()
                                .weak(),
                        );
                    }
                }
                if ui
                    .button("匯出紀錄")
                    .on_hover_text("把這場對話導成Markdown，存到工作目錄的「紀錄」資料夾")
                    .clicked()
                {
                    let _ = self.指令送.send(指令::匯出紀錄);
                }
                ui.separator();
                if ui.button("網頁搜索").clicked() {
                    self.顯示搜索窗 = !self.顯示搜索窗;
                }
                if ui.button("談資").clicked() {
                    self.顯示談資窗 = !self.顯示談資窗;
                }
                if ui
                    .button("變數")
                    .on_hover_text("歷史變數（context_mode = vars）：舊輪次存成具名變數，可改名或釘選")
                    .clicked()
                {
                    self.顯示變數窗 = !self.顯示變數窗;
                }
                if ui.button("此起彼伏").clicked() {
                    self.顯示會話窗 = !self.顯示會話窗;
                }
                if ui.button("系統提示詞").clicked() {
                    self.顯示系統提示詞 = !self.顯示系統提示詞;
                }
                if ui
                    .button("外觀")
                    .on_hover_text("背景／文字／強調色與陰影")
                    .clicked(){
                    self.顯示外觀窗 = !self.顯示外觀窗;
                }
                if ui.add_enabled(!self.忙碌, egui::Button::new("清空對話")).clicked() {
                    self.聊天記錄.clear();
                    let _ = self.指令送.send(指令::清空);
                }

                // 三個監控按鈕 + 錯誤圖標推到工具列右上方
                let 間距 = (ui.available_width() - 300.0).max(0.0);
                ui.add_space(間距);
                if ui.button("記憶體").clicked() {
                    self.監控頁 = 0;
                    self.顯示監控窗 = true;
                }
                if ui.button("攔截次數").clicked() {
                    self.監控頁 = 1;
                    self.顯示監控窗 = true;
                }
                if ui.button("容器狀態").clicked() {
                    self.監控頁 = 2;
                    self.顯示監控窗 = true;
                }
                // 錯誤小圖標：只有出現過錯誤才顯示，數字是未讀筆數，點一下開右側面板
                if !self.錯誤清單.is_empty() {
                    let 顏色 = egui::Color32::from_rgb(255, 96, 96);
                    let 鈕 = ui
                        .add(
                            egui::Button::new(
                                egui::RichText::new(format!("⚠ {}", self.錯誤清單.len()))
                                    .color(顏色)
                                    .strong(),
                            )
                            .small(),
                        )
                        .on_hover_text("系統／請求錯誤紀錄，點一下看詳情");
                    if 鈕.clicked() {
                        self.顯示錯誤面板 = !self.顯示錯誤面板;
                    }
                }
            });
            ui.label(egui::RichText::new(&self.狀態列).small().weak());
        });

        // 右側錯誤面板：只有點右上角小圖標才會打開；錯誤不再混進聊天區
        if self.顯示錯誤面板 {
            let mut 要清空 = false;
            let mut 要關閉 = false;
            egui::Panel::right("錯誤面板")
                .default_size(360.0)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(format!("錯誤紀錄（{}）", self.錯誤清單.len()))
                                .strong(),
                        );
                        if ui
                            .add_enabled(!self.錯誤清單.is_empty(), egui::Button::new("清空").small())
                            .clicked()
                        {
                            要清空 = true;
                        }
                        if ui.button("關閉").clicked() {
                            要關閉 = true;
                        }
                    });
                    ui.separator();
                    if self.錯誤清單.is_empty() {
                        ui.label(egui::RichText::new("目前沒有錯誤").weak());
                    }
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        for 序 in (0..self.錯誤清單.len()).rev() {
                            let 項 = self.錯誤清單[序].clone();
                            let 展開 = self.展開錯誤 == Some(序);
                            let 標題 = format!("{}  {}", 項.時間, 項.摘要);
                            if ui.selectable_label(展開, 標題).clicked() {
                                self.展開錯誤 = if 展開 { None } else { Some(序) };
                            }
                            if 展開 {
                                ui.horizontal(|ui| {
                                    if ui.small_button("複製詳情").clicked() {
                                        ui.ctx().copy_text(項.詳情.clone());
                                    }
                                });
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(&項.詳情).monospace().small(),
                                    )
                                    .selectable(true)
                                    .wrap(),
                                );
                            }
                            ui.separator();
                        }
                    });
                });
            if 要清空 {
                self.錯誤清單.clear();
                self.展開錯誤 = None;
            }
            if 要關閉 {
                self.顯示錯誤面板 = false;
            }
        }

        egui::Window::new("系統提示詞")
            .open(&mut self.顯示系統提示詞)
            .default_size([520.0, 320.0])
            .resizable(true)
            .show(ui.ctx(), |ui| {
                ui.label("每則發送訊息給模型的指示。修改後按「套用」生效。");
                ui.add_space(4.0);
                ui.add_sized(
                    [480.0, 180.0],
                    egui::TextEdit::multiline(&mut self.系統提示詞)
                        .hint_text("例如：你是一位嚴謹的 Rust 工程師，回答請精簡並附程式碼。"),
                );
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("套用").clicked() {
                        let _ = self
                            .指令送
                            .send(指令::設系統提示詞(self.系統提示詞.clone()));
                    }
                    if ui.button("清空").clicked() {
                        self.系統提示詞.clear();
                        let _ = self.指令送.send(指令::設系統提示詞(String::new()));
                    }
                    ui.label(
                        egui::RichText::new(format!("{} 字", self.系統提示詞.chars().count()))
                            .small()
                            .weak(),
                    );
                });
            });

        if let Some((描述, 原因, 握把)) = self.待確認.clone() {
            let mut 決定: Option<bool> = None;
            egui::Window::new("需要你親自確認")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ui.ctx(), |ui| {
                    ui.label(egui::RichText::new("模型要求執行高風險操作").strong());
                    ui.label(format!("原因：{}", 原因));
                    ui.add_space(4.0);
                    ui.label("內容：");
                    ui.label(egui::RichText::new(&描述).monospace().small());
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui.button("確認執行").clicked() {
                            決定 = Some(true);
                        }
                        if ui.button("取消").clicked() {
                            決定 = Some(false);
                        }
                    });
                });
            if let Some(值) = 決定 {
                if let Ok(mut g) = 握把.0.lock() {
                    *g = Some(值);
                }
                握把.1.notify_all();
                self.待確認 = None;
            }
        }

        egui::Window::new("歷史變數")
            .open(&mut self.顯示變數窗)
            .default_size([580.0, 380.0])
            .resizable(true)
            .show(ui.ctx(), |ui| {
                ui.label("舊輪次會打包成具名變數，模型只看得到名稱與一行摘要，需要時它會呼叫 read_var 展開。你可以在這裡改名或釘選（釘選的內容會一直留在系統提示詞）。");
                ui.label(
                    egui::RichText::new(format!(
                        "模式：{}　保留最近 {} 輪完整顯示",
                        if 變數模式() { "vars" } else { "非 vars（請把 config.json 的 context_mode 設為 \"vars\"）" },
                        保留輪數()
                    ))
                    .small()
                    .weak(),
                );
                ui.separator();
                if self.變數清單.is_empty() {
                    ui.label(egui::RichText::new("目前沒有變數").weak());
                    return;
                }
                if self.變數名稱草稿.len() != self.變數清單.len() {
                    self.變數名稱草稿 = self.變數清單.iter().map(|v| v.名稱.clone()).collect();
                }
                let mut 改名: Option<(String, String)> = None;
                let mut 釘選: Option<(String, bool)> = None;
                egui::ScrollArea::vertical().show(ui, |ui| {
                    for 序 in 0..self.變數清單.len() {
                        let 資 = self.變數清單[序].clone();
                        ui.horizontal_wrapped(|ui| {
                            let 草 = &mut self.變數名稱草稿[序];
                            ui.add(egui::TextEdit::singleline(草).desired_width(170.0));
                            let 新名 = 草.trim().to_string();
                            if ui
                                .add_enabled(
                                    !新名.is_empty() && 新名 != 資.名稱,
                                    egui::Button::new("改名").small(),
                                )
                                .clicked()
                            {
                                改名 = Some((資.名稱.clone(), 新名));
                            }
                            let mut 釘 = 資.釘選;
                            if ui.checkbox(&mut 釘, "釘選").changed() {
                                釘選 = Some((資.名稱.clone(), 釘));
                            }
                            ui.label(
                                egui::RichText::new(format!("{}｜{} 字", 資.摘要, 資.字數))
                                    .small()
                                    .weak(),
                            );
                        });
                        ui.separator();
                    }
                });
                if let Some((舊, 新)) = 改名 {
                    let _ = self.指令送.send(指令::改變數名(舊, 新));
                }
                if let Some((名, 釘)) = 釘選 {
                    let _ = self.指令送.send(指令::切換變數釘選(名, 釘));
                }
            });

        egui::Window::new("談資（跨輪次對話摘要）")
            .open(&mut self.顯示談資窗)
            .default_size([540.0, 340.0])
            .resizable(true)
            .show(ui.ctx(), |ui| {
                ui.label("談資會以 <shared_memory> 標籤包覆，附在系統提示詞後方送給模型。");
                ui.add_space(4.0);
                let 回應 = ui.add_sized(
                    [510.0, 180.0],
                    egui::TextEdit::multiline(&mut self.談資草稿)
                        .hint_text("在此撰寫本輪次的對話摘要／背景脈絡…"),
                );
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.add_enabled(!self.忙碌, egui::Button::new("加以陟智（追加）")).clicked() {
                        let _ = self.指令送.send(指令::追加談資(self.談資草稿.clone()));
                    }
                    if ui.add_enabled(!self.忙碌, egui::Button::new("筆走龍蛇（重寫）")).clicked() {
                        let _ = self.指令送.send(指令::重寫談資(self.談資草稿.clone()));
                    }
                    ui.label(egui::RichText::new(format!("{} 字", self.談資草稿.chars().count())).small().weak());
                });
                ui.add_space(2.0);
                ui.label(
                    egui::RichText::new("加以陟智＝保留既有談資並追加；筆走龍蛇＝以本框內容整段取代")
                        .small()
                        .weak(),
                );
                let _ = 回應;
            });

        egui::Window::new("此起彼伏（會話切換）")
            .open(&mut self.顯示會話窗)
            .default_size([520.0, 320.0])
            .resizable(true)
            .show(ui.ctx(), |ui| {
                ui.label("點擊會話名稱即可切換；每個會話擁有各自的上下文與談資。");
                ui.add_space(4.0);
                let mut 待切換: Option<usize> = None;
                let mut 待刪除: Option<usize> = None;
                egui::ScrollArea::vertical().max_height(180.0).show(ui, |ui| {
                    for (索引, 名稱) in self.會話清單.iter().enumerate() {
                        egui::Frame::group(ui.style()).show(ui, |ui| {
                            ui.horizontal(|ui| {
                                let 選中 = 索引 == self.目前會話;
                                let 標籤 = if 選中 { format!("● {}", 名稱) } else { format!("○ {}", 名稱) };
                                if ui.selectable_label(選中, 標籤).clicked() {
                                    待切換 = Some(索引);
                                }
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if ui.add_enabled(self.會話清單.len() > 1, egui::Button::new("刪除")).clicked() {
                                        待刪除 = Some(索引);
                                    }
                                });
                            });
                        });
                    }
                });
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.add_sized([300.0, 22.0], egui::TextEdit::singleline(&mut self.新會話名).hint_text("新會話名稱"));
                    if ui.add_enabled(!self.忙碌, egui::Button::new("新增會話")).clicked() {
                        let _ = self.指令送.send(指令::新會話(self.新會話名.clone()));
                        self.新會話名.clear();
                    }
                });
                if let Some(索引) = 待切換
                    && 索引 != self.目前會話 {
                        self.目前會話 = 索引;
                        self.聊天記錄.clear();
                        let _ = self.指令送.send(指令::切換會話(索引));
                    }
                if let Some(索引) = 待刪除 {
                    self.會話清單.remove(索引);
                    if self.目前會話 >= self.會話清單.len() && !self.會話清單.is_empty() {
                        self.目前會話 = self.會話清單.len() - 1;
                    }
                    let _ = self.指令送.send(指令::刪除會話(索引));
                }
            });

        egui::Window::new("網頁搜索（直接搜尋，不經模型）")
            .open(&mut self.顯示搜索窗)
            .default_size([520.0, 180.0])
            .resizable(true)
            .show(ui.ctx(), |ui| {
                ui.label("直接上網搜尋，結果會顯示在聊天記錄，不會送給模型。");
                ui.add_space(6.0);
                ui.add_sized(
                    [480.0, 60.0],
                    egui::TextEdit::multiline(&mut self.搜索詞)
                        .hint_text("輸入搜尋關鍵字"),
                );
                ui.add_space(6.0);
                ui.horizontal(|ui: &mut egui::Ui| {
                    if ui.add_enabled(!self.忙碌, egui::Button::new("搜索")).clicked()
                        && !self.搜索詞.trim().is_empty()
                    {
                        let _ = self.指令送.send(指令::直接搜索(
                            self.搜索詞.trim().to_string(),
                            5,
                        ));
                    }
                    ui.label(egui::RichText::new("每次搜索資料固定為五筆").small().weak());
                });
            });

        egui::Window::new("系統監控")
            .open(&mut self.顯示監控窗)
            .default_size([460.0, 240.0])
            .resizable(true)
            .show(ui.ctx(), |ui| {
                ui.horizontal(|ui| {
                    if ui.selectable_label(self.監控頁 == 0, "行程記憶體").clicked() { self.監控頁 = 0; }
                    if ui.selectable_label(self.監控頁 == 1, "攔截次數").clicked() { self.監控頁 = 1; }
                    if ui.selectable_label(self.監控頁 == 2, "容器狀態").clicked() { self.監控頁 = 2; }
                });
                ui.separator();
                let 狀態 = adapter::執行狀態快照();
                match self.監控頁 {
                    0 => {
                        ui.label("目前行程（圖形介面 GUI）常駐記憶體占用：");
                        ui.heading(目前記憶體MB());
                        ui.separator();
                        ui.label("核心層（CLI 模式）獨立量測：");
                        ui.label("Working Set 約 12 MB ／ Private Bytes 約 3.2 MB");
                        ui.label(egui::RichText::new("GUI 數值較高係因載入 egui 渲染、字型與視窗系統；兩者皆不含模型推論。").small().weak());
                    }
                    1 => {
                        let 次數 = 狀態["攔截危險指令次數"].as_u64().unwrap_or(0);
                        ui.label("累計攔截危險指令次數：");
                        ui.heading(format!("{} 次", 次數));
                        ui.label(egui::RichText::new("包含路徑穿越、敏感檔案與高風險指令攔截。").small().weak());
                    }
                    _ => {
                        ui.label(format!("目前環境：{} + {}",
                            狀態["作業系統"].as_str().unwrap_or("?"),
                            狀態["沙箱"].as_str().unwrap_or("?")));
                        ui.label(format!("工作目錄（容器內 /app）：{}", adapter::工作目錄顯示()));
                        ui.separator();
                        ui.label("容器生命週期統計：");
                        ui.label(format!("執行次數：{}", 狀態["容器執行次數"].as_u64().unwrap_or(0)));
                        ui.label(format!("成功：{}　失敗：{}　熔斷：{}",
                            狀態["容器成功次數"].as_u64().unwrap_or(0),
                            狀態["容器失敗次數"].as_u64().unwrap_or(0),
                            狀態["容器熔斷次數"].as_u64().unwrap_or(0)));
                        ui.separator();
                        ui.label("最近狀態：");
                        ui.heading(狀態["最近容器狀態"].as_str().unwrap_or("未知"));
                    }
                }
            });

        // 原生對話框不能在視窗閉包裡開（.open() 已借用 self），先記旗標，關窗後再執行
        let mut 請求原生選取 = false;
        egui::Window::new("工作目錄（容器內 /app 的來源）")
            .open(&mut self.顯示目錄窗)
            .default_size([540.0, 420.0])
            .resizable(true)
            .show(ui.ctx(), |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label("磁碟");
                    for 碟 in 可用磁碟() {
                        let 根 = if 碟.ends_with('/') { 碟.clone() } else { format!("{}/", 碟) };
                        let 在此碟 = self.瀏覽路徑 == 根 || self.瀏覽路徑.starts_with(&根);
                        if ui.selectable_label(在此碟, 碟.clone()).clicked() {
                            self.瀏覽路徑 = 根;
                        }
                    }
                });

                ui.horizontal(|ui| {
                    if ui.button("上層").clicked() {
                        self.瀏覽路徑 = 上層目錄(&self.瀏覽路徑);
                    }
                    if ui.button("重整").clicked() {
                        self.已列路徑.clear();
                    }
                    ui.label(egui::RichText::new(&self.瀏覽路徑).strong());
                });

                ui.horizontal(|ui| {
                    ui.label("路徑");
                    let 編輯 = ui.add(
                        egui::TextEdit::singleline(&mut self.路徑輸入)
                            .desired_width(330.0)
                            .hint_text("輸入路徑後按 Enter（例：D:/專案/資料）"),
                    );
                    // 「探囊」按鈕與 Enter 功能完全重複，已移除；改由提示文字告知可按 Enter
                    let 前往 = 編輯.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if 前往 {
                        let 正規 = 正規目錄(&self.路徑輸入);
                        if std::path::Path::new(&正規).is_dir() {
                            self.瀏覽路徑 = 正規;
                            self.目錄訊息.clear();
                        } else {
                            self.目錄訊息 = format!("目錄不存在：{}", 正規);
                        }
                    }
                });

                ui.separator();
                if self.已列路徑 != self.瀏覽路徑 {
                    self.子目錄 = 列出子目錄(&self.瀏覽路徑);
                    self.已列路徑 = self.瀏覽路徑.clone();
                    self.路徑輸入 = self.瀏覽路徑.clone();
                }
                egui::ScrollArea::vertical()
                    .max_height(210.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if self.子目錄.is_empty() {
                            ui.label(egui::RichText::new("（無子目錄或無法讀取）").weak());
                        } else {
                            for 名 in &self.子目錄 {
                                if ui.selectable_label(false, format!("▸ {}", 名)).clicked() {
                                    self.瀏覽路徑 = if self.瀏覽路徑.ends_with('/') {
                                        format!("{}{}", self.瀏覽路徑, 名)
                                    } else {
                                        format!("{}/{}", self.瀏覽路徑, 名)
                                    };
                                }
                            }
                        }
                    });

                ui.separator();
                ui.label(format!("容器內 /app  等同  本機 {}", self.瀏覽路徑));
                ui.horizontal(|ui| {
                    if ui.button("選定此目錄").clicked() {
                        if std::path::Path::new(&self.瀏覽路徑).is_dir() {
                            adapter::設證據路徑(&self.瀏覽路徑);
                            self.目錄訊息 = "已套用，後續工具呼叫立即生效".to_string();
                            self.聊天記錄.push(format!(
                                "[系統] 工作目錄已切換為 {}（容器內 /app）",
                                self.瀏覽路徑
                            ));
                        } else {
                            self.目錄訊息 = "目錄不存在，無法套用".to_string();
                        }
                    }
                    // 系統原生對話框：一次跳到目標資料夾，不用一層層點
                    if ui
                        .button("瀏覽…")
                        .on_hover_text("用系統的資料夾選取視窗")
                        .clicked()
                    {
                        請求原生選取 = true;
                    }
                    if !self.目錄訊息.is_empty() {
                        ui.label(egui::RichText::new(&self.目錄訊息).small().weak());
                    }
                });
            });
        if 請求原生選取 {
            self.選擇工作目錄();
        }

        egui::Panel::bottom("輸入列").show(ui, |ui| {
            // 送出鍵與注音狀態已在 logic() 讀取（那時事件還沒被 TextEdit 吃掉）
            // ---- 待送圖片：縮圖預覽，可逐張移除 ----
            if !self.待送圖片.is_empty() {
                let mut 移除 = None;
                ui.horizontal_wrapped(|ui| {
                    for (序, 圖) in self.待送圖片.iter().enumerate() {
                        ui.allocate_ui(egui::vec2(72.0, 78.0), |ui| {
                            ui.vertical(|ui| {
                                match &圖.縮圖 {
                                    Some(貼圖) => {
                                        ui.add(
                                            egui::Image::new(
                                                egui::load::SizedTexture::from_handle(貼圖),
                                            )
                                            .fit_to_exact_size(egui::vec2(64.0, 64.0)),
                                        );
                                    }
                                    None => {
                                        ui.label("（無預覽）");
                                    }
                                }
                                let 短名: String = 圖.名稱.chars().take(8).collect();
                                if ui
                                    .small_button(format!("✕ {}", 短名))
                                    .on_hover_text(&圖.名稱)
                                    .clicked()
                                {
                                    移除 = Some(序);
                                }
                            });
                        });
                    }
                });
                if let Some(序) = 移除 {
                    self.待送圖片.remove(序);
                    self.附件訊息.clear();
                }
            }
            if !self.附件訊息.is_empty() {
                ui.label(egui::RichText::new(&self.附件訊息).small().weak());
            }

            // ---- 輸入框與按鈕：預留按鈕寬度，避免 multiline 把按鈕擠出視窗 ----
            let 按鈕寬 = 76.0;
            let 圖片鈕寬 = 52.0;
            let 間距 = ui.spacing().item_spacing.x;
            let 輸入框寬 = (ui.available_width() - 按鈕寬 - 圖片鈕寬 - 間距 * 2.0).max(80.0);

            ui.horizontal(|ui| {
                // 貼上幾十行提示詞時，multiline 會一直長高，把整個輸入列撐到看不見
                // （面板高度等於內容高度）。外面套一層限高的捲動區即可。
                let mut 有焦點 = false;
                egui::ScrollArea::vertical()
                    .id_salt("輸入框捲動區")
                    .max_height(160.0)
                    .max_width(輸入框寬)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.set_min_width(輸入框寬);
                        let 輸入框 = ui.add_enabled(
                            !self.忙碌,
                            egui::TextEdit::multiline(&mut self.輸入框)
                                .hint_text("輸入訊息（Enter 送出 · Shift+Enter 換行 · Ctrl+V 貼圖）")
                                .desired_rows(2)
                                .desired_width(輸入框寬)
                                // Enter 不再插入換行，改由我們判斷送出；换行改用 Shift+Enter
                                .return_key(egui::KeyboardShortcut::new(
                                    egui::Modifiers::SHIFT,
                                    egui::Key::Enter,
                                )),
                        );
                        有焦點 = 輸入框.has_focus();
                    });
                // Enter 送出（限非組字、非忙碌，且輸入框有焦點）
                if 可以送出 && 有焦點 {
                    self.送出();
                }

                // 按鈕固定在右側：圖片鈕忙碌時禁用；送出鈕同位置切換成「機關停擺」
                ui.add_enabled_ui(!self.忙碌, |ui| {
                    if ui
                        .add_sized([圖片鈕寬, 38.0], egui::Button::new("圖片"))
                        .on_hover_text("選擇圖片檔（也可 Ctrl+V 貼上或直接拖放檔案）")
                        .clicked()
                    {
                        self.選擇圖片檔(ui.ctx());
                    }
                });
                if self.忙碌 {
                    if ui
                        .add_sized([按鈕寬, 38.0], egui::Button::new("機關停擺"))
                        .on_hover_text("停止模型生成，保留已生成的部分")
                        .clicked()
                    {
                        adapter::設停止(true);
                    }
                } else if ui
                    .add_sized([按鈕寬, 38.0], egui::Button::new("送出"))
                    .clicked()
                {
                    self.送出();
                }
            });

            if self.忙碌 {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("模型處理中…（介面仍可操作）");
                });
            }
        });

        // ---- 外觀：全域配色 ----
        if self.顯示外觀窗 {
            let mut 套用 = false;
            let mut 存檔 = false;
            egui::Window::new("外觀")
                .default_size([300.0, 260.0])
                .resizable(false)
                .show(ui.ctx(), |ui| {
                    ui.label(egui::RichText::new("預設主題").strong());
                    ui.horizontal_wrapped(|ui| {
                        for (名, 設定) in [
                            ("深夜", 外觀設定::default()),
                            (
                                "終端",
                                外觀設定 {
                                    背景: egui::Color32::from_rgb(0x00, 0x0a, 0x06),
                                    面板: egui::Color32::from_rgb(0x05, 0x14, 0x0d),
                                    文字: egui::Color32::from_rgb(0x4a, 0xf0, 0x9a),
                                    強調: egui::Color32::from_rgb(0x00, 0xff, 0x9c),
                                    陰影: true,
                                    ..外觀設定::default()
                                },
                            ),
                            (
                                "紙張",
                                外觀設定 {
                                    背景: egui::Color32::from_rgb(0xf6, 0xf2, 0xe8),
                                    面板: egui::Color32::from_rgb(0xff, 0xfd, 0xf7),
                                    文字: egui::Color32::from_rgb(0x2b, 0x26, 0x1e),
                                    強調: egui::Color32::from_rgb(0xb4, 0x62, 0x2a),
                                    陰影: true,
                                    ..外觀設定::default()
                                },
                            ),
                            (
                                "藍灰",
                                外觀設定 {
                                    背景: egui::Color32::from_rgb(0x1d, 0x24, 0x2f),
                                    面板: egui::Color32::from_rgb(0x26, 0x30, 0x3d),
                                    文字: egui::Color32::from_rgb(0xdf, 0xe7, 0xf2),
                                    強調: egui::Color32::from_rgb(0x5a, 0xa9, 0xff),
                                    陰影: true,
                                    ..外觀設定::default()
                                },
                            ),
                        ] {
                            if ui.button(名).clicked() {
                                self.外觀 = 設定;
                                套用 = true;
                                存檔 = true;
                            }
                        }
                    });
                    ui.separator();
                    ui.label(egui::RichText::new("自訂").strong());
                    let mut 改了 = false;
                    改了 |= ui
                        .horizontal(|ui| {
                            ui.label("背景");
                            套用 |= ui.color_edit_button_srgba(&mut self.外觀.背景).changed();
                            ui.label("面板");
                            套用 |= ui.color_edit_button_srgba(&mut self.外觀.面板).changed();
                            false
                        })
                        .inner;
                    改了 |= ui
                        .horizontal(|ui| {
                            ui.label("文字");
                            套用 |= ui.color_edit_button_srgba(&mut self.外觀.文字).changed();
                            ui.label("強調");
                            套用 |= ui.color_edit_button_srgba(&mut self.外觀.強調).changed();
                            false
                        })
                        .inner;
                    let _ = 改了;
                    套用 |= ui.checkbox(&mut self.外觀.陰影, "視窗與彈窗陰影").changed();
                    ui.separator();
                    ui.label(egui::RichText::new("背景進階").strong());
                    套用 |= ui
                        .checkbox(&mut self.外觀.漸層, "漸層背景（背景色 → 漸層終點色）")
                        .changed();
                    ui.horizontal(|ui| {
                        ui.label("漸層終點");
                        套用 |= ui.color_edit_button_srgba(&mut self.外觀.漸層迄).changed();
                    });
                    ui.horizontal(|ui| {
                        if ui.button("選擇背景圖片…").clicked()
                            && let Some(路徑) = rfd::FileDialog::new()
                                .set_title("選擇背景圖片")
                                .add_filter("圖片", &["png", "jpg", "jpeg", "bmp", "webp"])
                                .pick_file()
                            {
                                self.外觀.背景圖 = Some(路徑.to_string_lossy().to_string());
                                套用 = true;
                                存檔 = true;
                            }
                        if self.外觀.背景圖.is_some() && ui.button("移除背景圖片").clicked() {
                            self.外觀.背景圖 = None;
                            套用 = true;
                            存檔 = true;
                        }
                    });
                    if let Some(路徑) = &self.外觀.背景圖 {
                        ui.label(egui::RichText::new(format!("背景圖：{}", 路徑)).small().weak());
                    }
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        if ui.button("套用並記住").clicked() {
                            self.外觀.存檔();
                            self.聊天記錄.push("[系統] 外觀已儲存到 config.json".to_string());
                        }
                        if ui.button("恢復預設").clicked() {
                            self.外觀 = 外觀設定::default();
                            套用 = true;
                            存檔 = true;
                        }
                    });
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new(
                            "背景圖片會自動裁切填滿視窗，並加上半透明遮罩以保持文字可讀。",
                        )
                        .small()
                        .weak(),
                    );
                });
            if 存檔 {
                self.外觀.存檔();
            }
            if 套用 {
                ui.ctx().set_visuals(self.外觀.轉視覺());
            }
        }

        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical()
                .stick_to_bottom(true)
                .auto_shrink([false; 2])
                .show(ui, |ui| {
                    for 行 in self.聊天記錄.iter() {
                        ui.add(egui::Label::new(egui::RichText::new(行)).selectable(true));
                        ui.add_space(3.0);
                    }
                });
        });

    }
}

/// 在`main()`呼叫eframe後，會接管主執行緒直至視窗關閉。
/// 視窗圖示（標題列／工作列用）。檔案圖示由 app.rc 嵌入 exe，這裡是執行期用。
fn 視窗圖示() -> Option<Arc<egui::IconData>> {
    let 位元組 = include_bytes!("../assets/icon.png");
    let 圖 = image::load_from_memory(位元組).ok()?.into_rgba8();
    let (寬, 高) = 圖.dimensions();
    Some(Arc::new(egui::IconData {
        rgba: 圖.into_raw(),
        width: 寬,
        height: 高,
    }))
}

pub fn 啟動() -> 結局<()> {
    let mut 視口 = egui::ViewportBuilder::default()
        .with_inner_size([960.0, 680.0])
        .with_min_inner_size([640.0, 420.0]);
    if let Some(圖示) = 視窗圖示() {
        視口 = 視口.with_icon(圖示);
    }
    let 選項 = eframe::NativeOptions {
        viewport: 視口,
        ..Default::default()
    };

    eframe::run_native(
        "馭笈 · 多後端對話",
        選項,
        Box::new(|cc| Ok(Box::new(GuiApp::new(cc)))),
    )
    .map_err(|e| format!("視窗啟動失敗：{}", e))?;
    Ok(())
}

#[cfg(test)]
mod 測試 {
    use super::*;

    #[test]
    fn 記憶體讀取回傳MB格式() {
        let 值 = 目前記憶體MB();
        assert!(值.ends_with(" MB"), "應該回傳像 '12.3 MB' 的字串，實際：{}", 值);
        // 兩次呼叫都很快（不能是開子行程那種量級）
        let 起 = std::time::Instant::now();
        for _ in 0..100 {
            let _ = 目前記憶體MB();
        }
        assert!(起.elapsed().as_millis() < 200, "100 次讀取不該超過 200ms");
    }

    #[test]
    fn 記憶合併與模型追加() {
        assert_eq!(合併記憶("", ""), "");
        let 兩段 = 合併記憶("使用者說的", "模型記的");
        assert!(兩段.contains("## 使用者"));
        assert!(兩段.contains("## 模型"));
        // 使用者段落必須排在模型之前，模型才不會把自己的話當成使用者指令
        assert!(兩段.find("## 使用者").unwrap() < 兩段.find("## 模型").unwrap());
        // 只有模型有內容時也要正常
        assert!(合併記憶("", "只有模型").starts_with("## 模型"));

        let 根 = std::env::temp_dir().join("yu4ji_記憶追加測試");
        let _ = std::fs::remove_dir_all(&根);
        let mut 模型 = String::new();
        let 回 = 處理記憶更新(&根, "測試丁", "使用者的設定", &mut 模型, r#"{"content":"專案用 Rust\n偏好繁體中文"}"#);
        assert!(回.contains("已寫入"));
        // 一行一件事，自動加條列符號
        assert!(模型.contains("- 專案用 Rust"));
        assert!(模型.contains("- 偏好繁體中文"));
        // 使用者那段不能被模型動到
        let 檔 = std::fs::read_to_string(談資路徑於(&根, "測試丁")).unwrap();
        assert!(檔.contains("使用者的設定"));
        // 空 content 要拒絕，不能寫進空行
        let 前 = 模型.clone();
        let 拒 = 處理記憶更新(&根, "測試丁", "使用者的設定", &mut 模型, r#"{"content":"   "}"#);
        assert!(拒.contains("沒有寫入"));
        assert_eq!(模型, 前);
        let _ = std::fs::remove_dir_all(&根);
    }

    #[test]
    fn 模型改寫紀錄會被採用() {
        let 根 = std::env::temp_dir().join("yu4ji_對話檔測試");
        let _ = std::fs::remove_dir_all(&根);
        let mut 會話 = 會話::新("測試乙");
        會話.訊息.push(Message::起會("user", "第一題"));
        會話.訊息.push(Message::起會("assistant", "第一答"));
        會話.訊息.push(Message::起會("user", "第二題"));
        寫對話檔到(&根, &會話);
        // 檔案剛寫完，內容與記憶體一致 → 不該採用
        assert!(讀對話檔(&根, &會話).is_none());

        // 模擬模型把前兩則摘要成一則
        let 改過 = serde_json::json!([
            {"role": "user", "content": "（前兩則摘要）第一題問了怎麼寫迴圈"},
            {"role": "user", "content": "第二題"}
        ]);
        std::fs::write(對話檔路徑於(&根, "測試乙"), serde_json::to_string(&改過).unwrap()).unwrap();
        let 採用 = 讀對話檔(&根, &會話).expect("改寫後應該被採用");
        assert_eq!(採用.len(), 2);
        assert!(採用[0].拆存檔().1.unwrap().contains("摘要"));
        let _ = std::fs::remove_dir_all(&根);
    }

    #[test]
    fn 壞掉的紀錄檔不會讓對話消失() {
        let 根 = std::env::temp_dir().join("yu4ji_壞檔測試");
        let _ = std::fs::remove_dir_all(&根);
        let mut 會話 = 會話::新("測試丙");
        會話.訊息.push(Message::起會("user", "你好"));
        std::fs::create_dir_all(根.join("對話")).unwrap();
        std::fs::write(對話檔路徑於(&根, "測試丙"), "{ 這不是合法 JSON").unwrap();
        // 解析失敗要回 None，呼叫端就會保留記憶體裡的內容
        assert!(讀對話檔(&根, &會話).is_none());
        let _ = std::fs::remove_dir_all(&根);
    }

    #[test]
    fn 談資落地成檔案且清空後刪檔() {
        let 根 = std::env::temp_dir().join("yu4ji_談資測試");
        let _ = std::fs::remove_dir_all(&根);
        let mut 會話 = 會話::新("測試甲");
        會話.談資 = "使用者偏好 Rust".to_string();

        寫談資檔到(&根, &會話);
        let 路 = 談資路徑於(&根, "測試甲");
        assert!(路.exists(), "談資檔應該被建立");
        let 內容 = std::fs::read_to_string(&路).unwrap();
        assert!(內容.contains("使用者偏好 Rust"));
        assert!(內容.contains("## 使用者"), "使用者段落要存在");
        assert!(內容.contains("## 模型"), "模型段落要存在");
        assert!(內容.contains("update_memory"), "要告訴模型怎麼寫自己的段落");
        assert!(內容.contains("不可修改"), "使用者那段仍是唯讀");
        assert!(內容.contains("<shared_memory>"), "要說明注入方式");

        // 清空談資 → 檔案該消失，不留空檔
        會話.談資.clear();
        寫談資檔到(&根, &會話);
        assert!(!路.exists(), "空談資不該留下檔案");
        let _ = std::fs::remove_dir_all(&根);
    }

    #[test]
    fn 未命名會話用天干命名且不撞名() {
        assert_eq!(天干名(0), "甲");
        assert_eq!(天干名(1), "乙");
        assert_eq!(天干名(9), "癸");
        assert_eq!(天干名(10), "甲2");

        // 刪掉「甲」之後再新增，不能又給「甲」
        let 已用 = vec!["甲".to_string(), "丙".to_string()];
        assert_eq!(新天干名(&已用), "乙");
    }

    #[test]
    fn 談資檔名去掉非法字元並限長() {
        assert_eq!(談資檔名("正常名稱"), "正常名稱");
        assert_eq!(談資檔名("含/斜線:與*星號"), "含_斜線_與_星號");
        assert_eq!(談資檔名("   "), "甲");
        // 超過 40 字要截斷，否則 Windows 路徑會爆
        let 長 = "字".repeat(60);
        assert_eq!(談資檔名(&長).chars().count(), 40);
    }

    #[test]
    fn 推理欄位會序列化並可還原() {
        // 後端回傳 reasoning_content 時要能解析進 Message
        let 原始 = r#"{"role":"assistant","content":"答案","reasoning_content":"我想想"}"#;
        let 原: Message = serde_json::from_str(原始).unwrap();
        assert_eq!(原.推理.as_deref(), Some("我想想"));

        // 再送回去時要帶 reasoning_content（DeepSeek 帶 tools 時要求）
        let 值 = serde_json::to_value(&原).unwrap();
        assert_eq!(值["reasoning_content"], "我想想");
        assert_eq!(值["content"], "答案");

        // 沒有推理的訊息不該多出這個欄位，否則會污染一般請求
        let 無 = Message::起會("user", "hi");
        let 值2 = serde_json::to_value(&無).unwrap();
        assert!(值2.get("reasoning_content").is_none());
    }

    #[test]
    fn 匯出紀錄包含累計與重置() {
        let mut 會話 = 會話::新("測試戊");
        會話.提示次數 = 1;
        會話.累計提示次數 = 5;
        會話.重置紀錄 = vec!["2026-12-17 21:00".to_string()];
        let 出 = 匯出會話(&會話);
        assert!(出.contains("提示使用次數（本輪）：1"));
        assert!(出.contains("累計提示次數：5"));
        assert!(出.contains("重置紀錄（共 1 次）：2026-12-17 21:00"));
    }

    #[test]
    fn 提示次數會寫進系統提示詞() {
        // 前兩次仍要引導
        let 兩次 = 組裝系統提示詞("你是助教", "", 2, "甲", false);
        assert!(兩次.contains("用了 2 次提示"));
        assert!(兩次.contains("仍以引導為主"));
        assert!(!兩次.contains("已提供完整解法"));

        // 第四次才是分水嶺（門檻已由 3 調為 4）：可以給完整解法，但必須留下標記
        let 三次 = 組裝系統提示詞("你是助教", "", 3, "甲", false);
        assert!(三次.contains("用了 3 次提示"));
        assert!(!三次.contains("【已提供完整解法】"));
        let 四次 = 組裝系統提示詞("你是助教", "", 4, "甲", false);
        assert!(四次.contains("用了 4 次提示"));
        assert!(四次.contains("【已提供完整解法】"));

        // 沒用過提示就不該有這段，否則答案模式會被污染
        assert!(!組裝系統提示詞("你是助教", "", 0, "甲", false).contains("提示進度"));
    }

    #[test]
    fn 匯出紀錄包含提示次數與訊息() {
        let mut 會話 = 會話::新("測試會話");
        會話.提示次數 = 2;
        會話.訊息.push(Message::起會("user", "怎麼寫迴圈"));
        會話.訊息.push(Message::起會("assistant", "先想想邊界條件"));
        let 出 = 匯出會話(&會話);
        assert!(出.contains("# 會話紀錄：測試會話"));
        assert!(出.contains("提示使用次數（本輪）：2"));
        assert!(出.contains("## 1. 使用者"));
        assert!(出.contains("怎麼寫迴圈"));
        assert!(出.contains("## 2. 助手"));
        assert!(出.contains("先想想邊界條件"));
    }

    #[test]
    fn 談資以shared_memory標籤注入() {
        let 結果 = 組裝系統提示詞("你是助手", "使用者偏好 Rust", 0, "甲", false);
        assert!(結果.contains("<shared_memory>"));
        assert!(結果.contains("</shared_memory>"));
        assert!(結果.contains("使用者偏好 Rust"));
        assert!(結果.starts_with("你是助手"));
    }

    #[test]
    fn 空談資不注入標籤() {
        let 無談資 = 組裝系統提示詞("你是助手", "   ", 0, "甲", false);
        assert!(!無談資.contains("<shared_memory>"));
        assert!(無談資.starts_with("你是助手"));
        // 自我驗證提示一定會附上，即使沒有系統提示詞與談資
        assert!(無談資.contains("【自我驗證】"));
        let 空 = 組裝系統提示詞("", "", 0, "甲", false);
        assert!(空.contains("【自我驗證】"));
        assert!(!空.contains("<shared_memory>"));
    }

    #[test]
    fn 訊息存檔往返不遺失() {
        let 原 = Message::起會("user", "測試內容");
        let (r, c, t, i) = 原.拆存檔();
        let 還原 = Message::由存檔(r, c, t, i, None);
        let (r2, c2, _, _) = 還原.拆存檔();
        assert_eq!(r2, "user");
        assert_eq!(c2.as_deref(), Some("測試內容"));
    }

    #[test]
    fn 無系統提示詞時僅有談資() {
        let 結果 = 組裝系統提示詞("", "背景脈絡", 0, "甲", false);
        assert!(結果.starts_with("<shared_memory>"));
        assert!(!結果.contains("\n\n<shared_memory>"));
    }

    #[test]
    fn 目錄路徑正規化() {
        assert_eq!(正規目錄(r"D:\專案\資料"), "D:/專案/資料");
        assert_eq!(正規目錄("D:"), "D:/");
        assert_eq!(正規目錄("D:/"), "D:/");
        assert_eq!(正規目錄("D:/專案/"), "D:/專案");
        // 使用者可能直接輸入碟根
        assert_eq!(正規目錄(r"C:\"), "C:/");
        assert_eq!(正規目錄("c:"), "C:/");
        assert_eq!(正規目錄("  c:/  "), "C:/");
    }

    #[test]
    fn 上層目錄逐級回退() {
        assert_eq!(上層目錄("D:/專案/資料"), "D:/專案");
        assert_eq!(上層目錄("D:/專案"), "D:/");
        assert_eq!(上層目錄("D:/"), "D:/");
        assert_eq!(上層目錄("C:/Users/acer"), "C:/Users");
    }

    #[test]
    fn 變數名淨化與去重() {
        assert_eq!(淨化變數名("  blink led  "), "blink_led");
        assert_eq!(淨化變數名("arduino/接線!"), "arduino接線");
        assert_eq!(淨化變數名("   "), "var");
        // 超過 24 字會被截斷
        assert!(淨化變數名(&"長".repeat(40)).chars().count() <= 24);

        let 既有 = vec![
            歷史變數 { 名稱: "blink".into(), 摘要: String::new(), 內容: String::new(), 釘選: false, 序: 1 },
            歷史變數 { 名稱: "blink_2".into(), 摘要: String::new(), 內容: String::new(), 釘選: false, 序: 2 },
        ];
        assert_eq!(唯一變數名(&既有, "blink", None), "blink_3");
        assert_eq!(唯一變數名(&既有, "新名字", None), "新名字");
        // 改名時排除自己，不會變成 blink_2
        assert_eq!(唯一變數名(&既有, "blink", Some(0)), "blink");
    }

    #[test]
    fn 變數工具讀搜改釘命名() {
        let mut 變數 = vec![
            歷史變數 {
                名稱: "blink".into(),
                摘要: "Arduino LED 每秒閃爍".into(),
                內容: "【使用者】\n寫 LED 閃爍\n【助手】\n已完成".into(),
                釘選: false,
                序: 1,
            },
            歷史變數 {
                名稱: "t2_接線".into(),
                摘要: "接線說明".into(),
                內容: "【使用者】\nLED 接 D13 與 GND".into(),
                釘選: false,
                序: 2,
            },
        ];
        let mut 待命名 = None;
        // read_var 展開內容；找不到時列出既有變數
        let 讀 = 處理變數工具("read_var", r#"{"name":"blink"}"#, &mut 變數, &mut 待命名).unwrap();
        assert!(讀.contains("寫 LED 閃爍"));
        let 無 = 處理變數工具("read_var", r#"{"name":"不存在"}"#, &mut 變數, &mut 待命名).unwrap();
        assert!(無.contains("找不到") && 無.contains("blink"));
        // search_vars 用內容片段找
        let 搜 = 處理變數工具("search_vars", r#"{"keyword":"D13"}"#, &mut 變數, &mut 待命名).unwrap();
        assert!(搜.contains("t2_接線"));
        // rename_var 改名並自動去重
        let 改 = 處理變數工具(
            "rename_var",
            r#"{"old_name":"t2_接線","new_name":"blink"}"#,
            &mut 變數,
            &mut 待命名,
        )
        .unwrap();
        assert!(改.contains("blink_2"));
        assert_eq!(變數[1].名稱, "blink_2");
        // pin_var 釘選與取消
        處理變數工具("pin_var", r#"{"name":"blink"}"#, &mut 變數, &mut 待命名).unwrap();
        assert!(變數[0].釘選);
        處理變數工具("pin_var", r#"{"name":"blink","pinned":false}"#, &mut 變數, &mut 待命名).unwrap();
        assert!(!變數[0].釘選);
        // name_turn 只記下待命名，不會立刻建立變數
        let 名 = 處理變數工具(
            "name_turn",
            r#"{"name":"led_blink","summary":"完成 LED 閃爍"}"#,
            &mut 變數,
            &mut 待命名,
        )
        .unwrap();
        assert!(名.contains("已記下"));
        assert_eq!(待命名, Some(("led_blink".to_string(), "完成 LED 閃爍".to_string())));
        // 非變數工具回 None
        assert!(處理變數工具("bash", r#"{"command":"ls"}"#, &mut 變數, &mut 待命名).is_none());
    }

    #[test]
    fn 變數提示詞列出摘要並附上釘選內容() {
        let 變數 = vec![
            歷史變數 {
                名稱: "接線".into(),
                摘要: "LED 接 D13".into(),
                內容: "完整接線內容".into(),
                釘選: true,
                序: 1,
            },
            歷史變數 {
                名稱: "t2_對話".into(),
                摘要: "一般討論".into(),
                內容: "不該出現的內容".into(),
                釘選: false,
                序: 2,
            },
        ];
        let 文 = 變數提示詞(&變數);
        assert!(文.contains("【歷史變數】"));
        assert!(文.contains("接線（釘選）：LED 接 D13"));
        assert!(文.contains("完整接線內容"));
        assert!(文.contains("t2_對話：一般討論"));
        assert!(!文.contains("不該出現的內容"), "未釘選的內容不該直接出現");
        // 沒有變數時也要有提示
        assert!(變數提示詞(&[]).contains("目前沒有歷史變數"));
    }

    #[test]
    fn 最近輪次起點只保留最後幾輪() {
        let 訊息: Vec<Message<'static>> = vec![
            Message::起會("user", "第一輪"),
            Message::起會("assistant", "回答一"),
            Message::起會("user", "第二輪"),
            Message::起會("assistant", "回答二"),
            Message::起會("user", "第三輪"),
        ];
        // 保留 1 輪：只從第三輪開始
        assert_eq!(最近輪次起點(&訊息, 1), 4);
        // 保留 2 輪：從第二輪開始
        assert_eq!(最近輪次起點(&訊息, 2), 2);
        // 保留很多輪：從頭開始
        assert_eq!(最近輪次起點(&訊息, 10), 0);
    }

    #[test]
    fn 格式化輪次含工具呼叫與結果() {
        let 片段 = vec![
            Message::起會("user", "編譯看看"),
            Message {
                role: std::borrow::Cow::Borrowed("assistant"),
                content: None,
                tool_calls: Some(vec![ToolCall {
                    id: "call_1".into(),
                    call_type: "function".into(),
                    function: crate::FunctionCall {
                        name: "bash".into(),
                        arguments: "{}".into(),
                    },
                }]),
                tool_call_id: None,
                圖片: Vec::new(),
                推理: None,
            },
            Message {
                role: std::borrow::Cow::Borrowed("tool"),
                content: Some(std::borrow::Cow::Owned("編譯成功".into())),
                tool_calls: None,
                tool_call_id: Some("call_1".into()),
                圖片: Vec::new(),
                推理: None,
            },
            Message::起會("assistant", "完成了"),
        ];
        let 文 = 格式化輪次(&片段);
        assert!(文.contains("【使用者】\n編譯看看"));
        assert!(文.contains("【助手呼叫工具】bash"));
        assert!(文.contains("【工具結果】\n編譯成功"));
        assert!(文.contains("【助手】\n完成了"));
    }
}
