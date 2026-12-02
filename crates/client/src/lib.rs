//! 控制端 + 配置层

pub mod config;
pub mod client_lock;
mod clipboard_sync;
pub mod session;
mod incoming_file;
pub mod view;
pub mod wan;

pub use config::{load_config, save_config, Config};
