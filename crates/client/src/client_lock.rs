use std::num::NonZeroU32;
use std::time::{Duration, Instant};

use anyhow::{ensure, Result};
use ring::{
    pbkdf2,
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};

const ROUNDS: NonZeroU32 = NonZeroU32::new(600_000).unwrap();

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PasswordVerifier {
    salt: [u8; 16],
    hash: [u8; 32],
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ClientLock {
    password: Option<PasswordVerifier>,
    #[serde(default)]
    auto_lock: bool,
    #[serde(skip)]
    locked: bool,
    #[serde(skip)]
    retry_after: Option<Instant>,
}

impl ClientLock {
    pub fn has_password(&self) -> bool {
        self.password.is_some()
    }
    pub fn is_locked(&self) -> bool {
        self.locked
    }
    pub fn auto_lock(&self) -> bool {
        self.auto_lock
    }

    pub fn set_auto_lock(&mut self, enabled: bool) -> Result<()> {
        ensure!(!enabled || self.has_password(), "请先设置安全密码");
        self.auto_lock = enabled;
        Ok(())
    }

    pub fn change_password(&mut self, current: &str, next: &str, confirmation: &str) -> Result<()> {
        ensure!(!self.locked, "请先解锁客户端");
        ensure!(next == confirmation, "两次输入的安全密码不一致");
        ensure!(
            (8..=64).contains(&next.chars().count()) && !next.trim().is_empty(),
            "安全密码需为 8–64 个字符"
        );
        if self.has_password() {
            self.verify(current)?;
        }
        let mut salt = [0; 16];
        SystemRandom::new()
            .fill(&mut salt)
            .map_err(|_| anyhow::anyhow!("生成随机盐失败"))?;
        let mut hash = [0; 32];
        pbkdf2::derive(
            pbkdf2::PBKDF2_HMAC_SHA256,
            ROUNDS,
            &salt,
            next.as_bytes(),
            &mut hash,
        );
        self.password = Some(PasswordVerifier { salt, hash });
        Ok(())
    }

    pub fn lock(&mut self) -> Result<()> {
        ensure!(self.has_password(), "请先设置安全密码");
        self.locked = true;
        Ok(())
    }

    pub(crate) fn lock_for_assistance(&mut self, local_preview: bool) {
        if self.auto_lock && !local_preview {
            let _ = self.lock();
        }
    }

    pub fn unlock(&mut self, password: &str) -> Result<()> {
        if self.locked {
            self.verify(password)?;
            self.locked = false;
        }
        Ok(())
    }

    fn verify(&mut self, password: &str) -> Result<()> {
        ensure!(
            !self
                .retry_after
                .is_some_and(|deadline| deadline > Instant::now()),
            "请稍等两秒再试"
        );
        let verifier = self
            .password
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("尚未设置安全密码"))?;
        if password.len() > 256
            || pbkdf2::verify(
                pbkdf2::PBKDF2_HMAC_SHA256,
                ROUNDS,
                &verifier.salt,
                password.as_bytes(),
                &verifier.hash,
            )
            .is_err()
        {
            self.retry_after = Some(Instant::now() + Duration::from_secs(2));
            anyhow::bail!("安全密码错误");
        }
        self.retry_after = None;
        Ok(())
    }
}

#[test]
fn lock_rejects_wrong_password_and_ignores_preview() -> Result<()> {
    let mut lock = ClientLock::default();
    assert!(lock.lock().is_err());
    assert!(lock.set_auto_lock(true).is_err());
    lock.change_password("", "测试-锁定密码123", "测试-锁定密码123")?;
    lock.set_auto_lock(true)?;
    lock.lock_for_assistance(true);
    assert!(!lock.is_locked());
    lock.lock_for_assistance(false);
    assert!(lock.is_locked());
    assert!(lock.unlock("wrong").is_err());
    assert!(lock.unlock("测试-锁定密码123").is_err());
    lock.retry_after = None;
    lock.unlock("测试-锁定密码123")?;
    lock.lock()?;
    let saved = serde_json::to_string(&lock)?;
    assert!(!saved.contains("测试"));
    let restored: ClientLock = serde_json::from_str(&saved)?;
    assert!(!restored.is_locked() && restored.auto_lock() && restored.has_password());
    Ok(())
}
