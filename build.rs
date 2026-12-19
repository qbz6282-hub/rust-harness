use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=app.rc");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    // 版本號從 Cargo.toml 來，避免每次改版都要手動同步 app.rc 的 FILEVERSION／FileVersion
    let 版本 = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".to_string());
    let 數字: Vec<&str> = 版本.split('.').collect();
    let 四位 = format!(
        "{},{},{},0",
        數字.first().unwrap_or(&"0"),
        數字.get(1).unwrap_or(&"0"),
        數字.get(2).unwrap_or(&"0")
    );

    let 原樣 = std::fs::read_to_string("app.rc").expect("讀不到 app.rc");
    // 圖示用絕對路徑，避免產生的 rc 放在 OUT_DIR 後相對路徑解析不到
    let 圖示 = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("assets")
        .join("icon.ico");
    // rc 字串會把單一反斜線當轉義（\a → 響鈴），路徑裡的反斜線必須寫成兩個
    let 圖示 = 圖示.to_string_lossy().replace('\\', "\\\\");

    let mut 產出 = String::with_capacity(原樣.len() + 64);
    for 行 in 原樣.lines() {
        let 去空 = 行.trim_start();
        if 去空.starts_with("FILEVERSION ") {
            產出.push_str(&format!("FILEVERSION {}\n", 四位));
        } else if 去空.starts_with("PRODUCTVERSION ") {
            產出.push_str(&format!("PRODUCTVERSION {}\n", 四位));
        } else if 去空.starts_with("VALUE \"FileVersion\"") {
            產出.push_str(&format!("            VALUE \"FileVersion\", \"{}\"\n", 版本));
        } else if 去空.starts_with("VALUE \"ProductVersion\"") {
            產出.push_str(&format!("            VALUE \"ProductVersion\", \"{}\"\n", 版本));
        } else if 去空.starts_with("1 ICON ") {
            產出.push_str(&format!("1 ICON \"{}\"\n", 圖示));
        } else {
            產出.push_str(行);
            產出.push('\n');
        }
    }

    let 輸出 = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("app.rc");
    std::fs::write(&輸出, 產出).expect("寫不出產生的 app.rc");

    embed_resource::compile(&輸出, embed_resource::NONE)
        .manifest_optional()
        .unwrap();
}
