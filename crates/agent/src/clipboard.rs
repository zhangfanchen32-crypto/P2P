//! 剪贴板同步（arboard 封装）

use anyhow::Result;

pub fn get_text() -> Result<String> {
    Ok(arboard::Clipboard::new()?.get_text()?)
}

pub fn set_text(text: &str) -> Result<()> {
    Ok(arboard::Clipboard::new()?.set_text(text.to_string())?)
}
