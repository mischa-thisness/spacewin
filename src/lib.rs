//! SpaceWin library crate shared by `spacewin.exe` (CLI) and `spacewin-daemon.exe` (tray daemon).

pub mod agent_server;
pub mod agent_token;
pub mod config;
pub mod core;
pub mod daemon;
pub mod defaults;
pub mod engine;
pub mod log;
pub mod session;
pub mod win32;
