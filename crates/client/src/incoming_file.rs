use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};
use tempfile::NamedTempFile;

/// A transfer publishes its destination only after the sender and receiver
/// agree on completion. Dropping this object discards incomplete data.
pub(crate) struct IncomingFile {
    pub name: String,
    pub received: u64,
    pub size: u64,
    destination: PathBuf,
    staging: Result<NamedTempFile>,
}

impl IncomingFile {
    pub fn new(directory: &Path, name: &str, size: u64) -> Self {
        let name = crate::session::sanitize_name(name);
        let destination = directory.join(&name);
        let staging = (|| {
            ensure!(Path::new(&name).file_name().is_some(), "文件名无效");
            std::fs::create_dir_all(directory)?;
            Ok(NamedTempFile::new_in(directory)?)
        })();
        Self {
            name,
            received: 0,
            size,
            destination,
            staging,
        }
    }

    pub fn write(&mut self, data: &[u8]) -> bool {
        let Ok(file) = &mut self.staging else {
            return false;
        };
        if data.len() as u64 > self.size - self.received {
            self.staging = Err(anyhow::anyhow!("收到的数据超过声明的文件大小"));
            return false;
        }
        if let Err(e) = file.write_all(data) {
            self.staging = Err(e.into());
            return false;
        }
        self.received += data.len() as u64;
        true
    }

    pub fn finish(self, sender_ok: bool, reason: String) -> Result<PathBuf> {
        let file = self.staging?;
        ensure!(sender_ok, "发送端未完成传输：{reason}");
        ensure!(
            self.received == self.size,
            "文件不完整：{}/{} 字节",
            self.received,
            self.size
        );
        file.as_file().sync_all().context("写盘失败")?;
        file.persist(&self.destination)
            .context("保存接收文件失败")?;
        Ok(self.destination)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_complete_transfers_replace_destination() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("test.txt");
        std::fs::write(&path, b"old")?;
        for (data, complete, acknowledge) in [
            (&b"ab"[..], false, false),
            (b"ab", true, true),
            (b"abcd", true, true),
            (b"abc", true, false),
        ] {
            let mut incoming = IncomingFile::new(dir.path(), "test.txt", 3);
            incoming.write(data);
            if complete {
                assert!(incoming.finish(acknowledge, String::new()).is_err());
            } else {
                drop(incoming);
            }
            assert_eq!(std::fs::read(&path)?, b"old");
            assert_eq!(std::fs::read_dir(dir.path())?.count(), 1);
        }
        let mut retry = IncomingFile::new(dir.path(), "test.txt", 3);
        assert!(retry.write(b"abc"));
        retry.finish(true, String::new())?;
        assert_eq!(std::fs::read(path)?, b"abc");
        Ok(())
    }
}
