//! Error type -> exit code mapping (SPEC §14).

use std::fmt;

/// Run phases, used for log context and error reporting (SPEC §9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Before any phase: CLI parsing, config loading, logging setup.
    Start,
    P1,
    P2,
    P3,
    P4,
    P5,
    P6,
    P7,
    P8,
}

impl Phase {
    pub fn as_str(self) -> &'static str {
        match self {
            Phase::Start => "start",
            Phase::P1 => "P1",
            Phase::P2 => "P2",
            Phase::P3 => "P3",
            Phase::P4 => "P4",
            Phase::P5 => "P5",
            Phase::P6 => "P6",
            Phase::P7 => "P7",
            Phase::P8 => "P8",
        }
    }
}

impl fmt::Display for Phase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Exit codes from SPEC §14.
pub mod code {
    /// success
    pub const OK: i32 = 0;
    /// node not synced after waiting `sync_wait_minutes` (skipped)
    pub const NOT_SYNCED: i32 = 10;
    /// another run already in progress (skipped)
    pub const ALREADY_RUNNING: i32 = 11;
    /// config error (including `install-timer` not run as root, missing service unit)
    pub const CONFIG: i32 = 20;
    /// bitcoind unavailable, RPC auth failed, or version < 28.0
    pub const BITCOIND: i32 = 21;
    /// wrong network
    pub const WRONG_NETWORK: i32 = 22;
    /// dump folder error (missing, not writable, leftovers can't be deleted)
    pub const DUMP_DIR: i32 = 23;
    /// low disk space for the dump
    pub const DISK_DUMP: i32 = 24;
    /// low disk space for the database
    pub const DISK_DB: i32 = 25;
    /// database unavailable, not initialised, or `init-db` failed
    pub const DATABASE: i32 = 26;
    /// dump failed
    pub const DUMP_FAILED: i32 = 30;
    /// chain changed during the run (P3)
    pub const CHAIN_CHANGED: i32 = 31;
    /// decode error (bad or unsupported dump file)
    pub const DECODE: i32 = 40;
    /// load error (database error during COPY)
    pub const LOAD: i32 = 41;
    /// index build failed
    pub const INDEX: i32 = 50;
    /// check failed (count, supply or `gettxout` sample)
    pub const CHECK: i32 = 51;
    /// swap gave up after `swap_max_wait_minutes`
    pub const SWAP_GAVE_UP: i32 = 60;
    /// unexpected internal error
    pub const INTERNAL: i32 = 70;
}

/// An error that carries the exit code, the phase and the cause (SPEC §14).
#[derive(Debug)]
pub struct AppError {
    pub code: i32,
    pub phase: Phase,
    pub message: String,
}

impl AppError {
    pub fn new(code: i32, phase: Phase, message: impl Into<String>) -> Self {
        AppError {
            code,
            phase,
            message: message.into(),
        }
    }
}

impl fmt::Display for AppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.phase, self.message)
    }
}

impl std::error::Error for AppError {}

pub type AppResult<T> = Result<T, AppError>;

/// Build an [`AppError`]. Usage: `err!(code::CONFIG, Phase::Start, "...{}", x)`.
#[macro_export]
macro_rules! err {
    ($code:expr, $phase:expr, $($arg:tt)*) => {
        $crate::exit::AppError::new($code, $phase, format!($($arg)*))
    };
}

/// Return early with an [`AppError`].
#[macro_export]
macro_rules! bail_app {
    ($code:expr, $phase:expr, $($arg:tt)*) => {
        return Err($crate::err!($code, $phase, $($arg)*))
    };
}
