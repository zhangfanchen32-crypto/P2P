//! 剪贴板同步（arboard 封装）

use anyhow::Result;

pub fn get_text() -> Result<String> {
    Ok(arboard::Clipboard::new()?.get_text()?)
}

pub fn sequence() -> u32 {
    unsafe { windows::Win32::System::DataExchange::GetClipboardSequenceNumber() }
}

pub fn changed_text() -> Result<Option<String>> {
    match arboard::Clipboard::new()?.get_text() {
        Ok(text) => Ok(Some(text)),
        Err(arboard::Error::ContentNotAvailable) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub fn set_text(text: &str) -> Result<()> {
    Ok(arboard::Clipboard::new()?.set_text(text.to_string())?)
}
