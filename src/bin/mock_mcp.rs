//! 測試用的極簡 MCP 伺服器（stdio / JSON-RPC）。
//!
//! 用途：驗證馭笈的 MCP 客戶端能不能正確完成
//! `initialize` → `notifications/initialized` → `tools/list` → `tools/call`。
//! 不依賴網路，也不依賴任何 MCP SDK。
//!
//! 執行：直接跑，它會從 stdin 讀 JSON、往 stdout 寫 JSON。

use serde_json::{json, Value};
use std::io::{self, BufRead, Write};

fn 回應(值: Value) {
    let mut 輸出 = io::stdout();
    let _ = writeln!(輸出, "{}", 值);
    let _ = 輸出.flush();
}

fn main() {
    let 輸入 = io::stdin();
    for 行 in 輸入.lock().lines() {
        let Ok(行) = 行 else { break };
        let 行 = 行.trim();
        if 行.is_empty() {
            continue;
        }
        let Ok(請求) = serde_json::from_str::<Value>(行) else {
            // 故意模擬「日誌混進 stdout」的情況，測試客戶端會不會跳過非 JSON 行
            eprintln!("[mock] 忽略非 JSON 輸入");
            continue;
        };

        let 方法 = 請求.get("method").and_then(|m| m.as_str()).unwrap_or("");
        let 編號 = 請求.get("id").cloned();

        // 通知沒有 id，不回覆
        let Some(編號) = 編號 else {
            continue;
        };

        let 結果 = match 方法 {
            "initialize" => json!({
                "protocolVersion": "2024-11-05",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "mock-mcp", "version": "0.1.0" }
            }),
            "tools/list" => json!({
                "tools": [
                    {
                        "name": "echo",
                        "description": "原樣回傳輸入的文字",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "text": { "type": "string", "description": "要回傳的文字" }
                            },
                            "required": ["text"]
                        }
                    },
                    {
                        "name": "add",
                        "description": "把兩個數字相加",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "a": { "type": "number" },
                                "b": { "type": "number" }
                            },
                            "required": ["a", "b"]
                        }
                    }
                ]
            }),
            "tools/call" => {
                let 參數 = 請求
                    .get("params")
                    .cloned()
                    .unwrap_or(Value::Null);
                let 工具 = 參數.get("name").and_then(|n| n.as_str()).unwrap_or("");
                let 引數 = 參數.get("arguments").cloned().unwrap_or(json!({}));
                let 文字 = match 工具 {
                    "echo" => format!(
                        "echo: {}",
                        引數.get("text").and_then(|t| t.as_str()).unwrap_or("")
                    ),
                    "add" => {
                        let a = 引數.get("a").and_then(|v| v.as_f64()).unwrap_or(0.0);
                        let b = 引數.get("b").and_then(|v| v.as_f64()).unwrap_or(0.0);
                        format!("{} + {} = {}", a, b, a + b)
                    }
                    _ => format!("未知工具：{}", 工具),
                };
                json!({
                    "content": [ { "type": "text", "text": 文字 } ]
                })
            }
            _ => {
                回應(json!({
                    "jsonrpc": "2.0",
                    "id": 編號,
                    "error": { "code": -32601, "message": format!("未支援的方法：{}", 方法) }
                }));
                continue;
            }
        };

        回應(json!({ "jsonrpc": "2.0", "id": 編號, "result": 結果 }));
    }
}
