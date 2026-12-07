//! TOML config loading, validation and environment overrides (SPEC §8.2).

use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::err;
use crate::exit::{code, AppResult, Phase};

/// The declared type of a config key, used for typed environment overrides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ty {
    Str,
    Int,
    Bool,
}

/// Every key of the config file: (section, key, type).
///
/// Used to apply `UTXOSET_<SECTION>_<KEY>` environment overrides with the right
/// TOML type before deserialisation (SPEC §8.2, "Overrides (for tests)").
const SCHEMA: &[(&str, &str, Ty)] = &[
    ("bitcoind", "rpc_url", Ty::Str),
    ("bitcoind", "auth", Ty::Str),
    ("bitcoind", "rpc_user", Ty::Str),
    ("bitcoind", "rpc_password", Ty::Str),
    ("bitcoind", "cookie_file", Ty::Str),
    ("bitcoind", "rpc_timeout_s", Ty::Int),
    ("bitcoind", "network", Ty::Str),
    ("bitcoind", "sync_wait_minutes", Ty::Int),
    ("dump", "dir", Ty::Str),
    ("dump", "min_free_gb", Ty::Int),
    ("dump", "keep_on_failure", Ty::Bool),
    ("database", "host", Ty::Str),
    ("database", "port", Ty::Int),
    ("database", "dbname", Ty::Str),
    ("database", "user", Ty::Str),
    ("database", "admin_user", Ty::Str),
    ("database", "data_fs_path", Ty::Str),
    ("database", "min_free_gb", Ty::Int),
    ("database", "swap_lock_timeout_s", Ty::Int),
    ("database", "swap_max_wait_minutes", Ty::Int),
    ("load", "decode_threads", Ty::Int),
    ("load", "batch_size", Ty::Int),
    ("load", "verify_sample", Ty::Int),
    ("schedule", "day", Ty::Str),
    ("schedule", "time", Ty::Str),
    ("logging", "level", Ty::Str),
    ("logging", "format", Ty::Str),
    ("logging", "dir", Ty::Str),
    ("logging", "keep_runs", Ty::Int),
];

/// The Bitcoin network the node runs on (SPEC §8.2 `bitcoind.network`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Network {
    Main,
    Test,
    Testnet4,
    Signet,
    Regtest,
}

impl Network {
    pub fn parse(s: &str) -> Option<Network> {
        match s {
            "main" => Some(Network::Main),
            "test" => Some(Network::Test),
            "testnet4" => Some(Network::Testnet4),
            "signet" => Some(Network::Signet),
            "regtest" => Some(Network::Regtest),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Network::Main => "main",
            Network::Test => "test",
            Network::Testnet4 => "testnet4",
            Network::Signet => "signet",
            Network::Regtest => "regtest",
        }
    }

    /// The `chain` field returned by `getblockchaininfo` (SPEC §9 P1 check 5).
    pub fn chain_name(self) -> &'static str {
        match self {
            Network::Main => "main",
            Network::Test => "test",
            Network::Testnet4 => "testnet4",
            Network::Signet => "signet",
            Network::Regtest => "regtest",
        }
    }

    /// Network magic bytes in the dump header (SPEC §10.1, verified against
    /// Bitcoin Core 32.1 `src/kernel/chainparams.cpp` and
    /// `contrib/utxo-tools/utxo_to_sqlite.py`).
    pub fn magic(self) -> [u8; 4] {
        match self {
            Network::Main => [0xf9, 0xbe, 0xb4, 0xd9],
            Network::Test => [0x0b, 0x11, 0x09, 0x07],
            Network::Testnet4 => [0x1c, 0x16, 0x3f, 0x28],
            Network::Signet => [0x0a, 0x03, 0xcf, 0x40],
            Network::Regtest => [0xfa, 0xbf, 0xb5, 0xda],
        }
    }
}

/// A configuration value that must never reach a log.
///
/// `Debug` and `Display` both redact, so `Config` can keep deriving `Debug`
/// and `log_config` cannot leak the value even by accident. The only way to
/// read it is [`Secret::expose`], which is called in exactly one place.
#[derive(Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    /// The value itself. Call this only where the secret is used, never where
    /// it might be formatted.
    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Say whether it is set, which is useful, without saying what it is.
        f.write_str(if self.0.is_empty() {
            "<unset>"
        } else {
            "<redacted>"
        })
    }
}

impl std::fmt::Display for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self, f)
    }
}

impl From<&str> for Secret {
    fn from(s: &str) -> Secret {
        Secret(s.to_string())
    }
}

/// How the job authenticates to bitcoind's RPC interface.
///
/// There are three strategies on bitcoind's side but only two here, because
/// bitcoind's two credential schemes are indistinguishable over the wire:
///
/// | `bitcoin.conf` | this value | what the job sends |
/// |---|---|---|
/// | `rpcuser=` + `rpcpassword=` | `userpass` | HTTP Basic `user:password` |
/// | `rpcauth=<user>:<salt>$<hash>` | `userpass` | HTTP Basic `user:password` |
/// | neither | `cookie` | HTTP Basic from the cookie file |
///
/// Whether bitcoind checks the password against cleartext or against a salted
/// HMAC happens entirely inside bitcoind. Adding a third value here would be a
/// setting that could be wrong with no consequence, so the choice between the
/// two credential schemes is recorded in `bitcoin.conf`, where it takes effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RpcAuth {
    /// Explicit credentials: `rpc_user` plus `rpc_password`. Works with
    /// either `rpcuser=`/`rpcpassword=` or `rpcauth=` in `bitcoin.conf`.
    UserPass,
    /// bitcoind's generated cookie file. Requires that `bitcoin.conf` does
    /// *not* set `rpcpassword=`, which suppresses the cookie entirely.
    Cookie,
}

impl RpcAuth {
    pub fn parse(s: &str) -> Option<RpcAuth> {
        match s {
            "userpass" => Some(RpcAuth::UserPass),
            "cookie" => Some(RpcAuth::Cookie),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            RpcAuth::UserPass => "userpass",
            RpcAuth::Cookie => "cookie",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BitcoindConfig {
    pub rpc_url: String,
    /// `userpass` or `cookie`. See [`RpcAuth`]: `userpass` covers both of
    /// bitcoind's credential schemes, `rpcuser`/`rpcpassword` and `rpcauth`.
    pub auth: String,
    /// The RPC user name, when `auth = "userpass"`. Empty otherwise.
    pub rpc_user: String,
    /// The RPC password, when `auth = "userpass"`. Empty otherwise. Must
    /// match the `rpcpassword=` (or `rpcauth=`) line in `bitcoin.conf`.
    /// Typed as [`Secret`], so it cannot be logged.
    pub rpc_password: Secret,
    /// Absolute path to bitcoind's cookie file, when `auth = "cookie"`.
    /// Empty otherwise.
    pub cookie_file: PathBuf,
    pub rpc_timeout_s: u64,
    pub network: String,
    pub sync_wait_minutes: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DumpConfig {
    pub dir: PathBuf,
    pub min_free_gb: u64,
    pub keep_on_failure: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DatabaseConfig {
    pub host: String,
    pub port: u16,
    pub dbname: String,
    pub user: String,
    pub admin_user: String,
    pub data_fs_path: PathBuf,
    pub min_free_gb: u64,
    pub swap_lock_timeout_s: u64,
    pub swap_max_wait_minutes: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoadConfig {
    pub decode_threads: usize,
    pub batch_size: usize,
    pub verify_sample: usize,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduleConfig {
    pub day: String,
    pub time: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoggingConfig {
    pub level: String,
    pub format: String,
    pub dir: PathBuf,
    pub keep_runs: usize,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub bitcoind: BitcoindConfig,
    pub dump: DumpConfig,
    pub database: DatabaseConfig,
    pub load: LoadConfig,
    pub schedule: ScheduleConfig,
    pub logging: LoggingConfig,
}

impl Config {
    /// The parsed network (validated at load time).
    pub fn network(&self) -> Network {
        Network::parse(&self.bitcoind.network).expect("validated at load time")
    }

    /// How to authenticate to bitcoind (validated at load time).
    pub fn rpc_auth(&self) -> RpcAuth {
        RpcAuth::parse(&self.bitcoind.auth).expect("validated at load time")
    }

    /// Number of decoder worker threads (`0` = number of CPU cores).
    pub fn decode_threads(&self) -> usize {
        if self.load.decode_threads > 0 {
            self.load.decode_threads
        } else {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
        }
    }

    /// `true` when `database.host` is a Unix socket folder (SPEC §8.3).
    pub fn db_host_is_socket(&self) -> bool {
        self.database.host.starts_with('/')
    }

    /// The lock file path (SPEC §8.7).
    pub fn lock_path(&self) -> PathBuf {
        self.dump.dir.join(".utxoset-snapshot.lock")
    }

    /// Load and validate the config, applying environment overrides.
    pub fn load(path: &Path) -> AppResult<Config> {
        let text = std::fs::read_to_string(path).map_err(|e| {
            err!(
                code::CONFIG,
                Phase::Start,
                "cannot read config file {}: {}",
                path.display(),
                e
            )
        })?;
        let mut table: toml::Table = toml::from_str(&text).map_err(|e| {
            err!(
                code::CONFIG,
                Phase::Start,
                "invalid TOML in {}: {}",
                path.display(),
                e
            )
        })?;

        apply_env_overrides(&mut table, &|name| std::env::var(name).ok())?;

        let cfg: Config = toml::Value::Table(table).try_into().map_err(|e| {
            err!(
                code::CONFIG,
                Phase::Start,
                "invalid config in {}: {}",
                path.display(),
                e
            )
        })?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Semantic validation (SPEC §8.2 "Validation").
    pub fn validate(&self) -> AppResult<()> {
        let cfg_err = |m: String| err!(code::CONFIG, Phase::Start, "{}", m);

        if Network::parse(&self.bitcoind.network).is_none() {
            return Err(cfg_err(format!(
                "bitcoind.network must be one of main, test, testnet4, signet, regtest (got {:?})",
                self.bitcoind.network
            )));
        }

        // rpc_url must be a usable plain-HTTP URL.
        if !(self.bitcoind.rpc_url.starts_with("http://")
            || self.bitcoind.rpc_url.starts_with("https://"))
        {
            return Err(cfg_err(format!(
                "bitcoind.rpc_url must start with http:// or https:// (got {:?})",
                self.bitcoind.rpc_url
            )));
        }
        // Credentials embedded in the URL would be logged with it at start-up,
        // so they are refused outright: use `rpc_user` and `rpc_password`.
        let authority = self
            .bitcoind
            .rpc_url
            .split_once("//")
            .map(|(_, rest)| rest.split(['/', '?', '#']).next().unwrap_or(rest))
            .unwrap_or("");
        if authority.contains('@') {
            return Err(cfg_err(
                "bitcoind.rpc_url must not embed credentials: put them in \
                 bitcoind.rpc_user and bitcoind.rpc_password"
                    .into(),
            ));
        }

        // Authentication.
        let auth = RpcAuth::parse(&self.bitcoind.auth).ok_or_else(|| {
            cfg_err(format!(
                "bitcoind.auth must be userpass or cookie (got {:?})",
                self.bitcoind.auth
            ))
        })?;
        match auth {
            RpcAuth::UserPass => {
                if self.bitcoind.rpc_user.is_empty() {
                    return Err(cfg_err(
                        "bitcoind.rpc_user must be set when bitcoind.auth = \"userpass\"".into(),
                    ));
                }
                if self.bitcoind.rpc_user.contains(':') {
                    return Err(cfg_err(format!(
                        "bitcoind.rpc_user must not contain a colon (got {:?})",
                        self.bitcoind.rpc_user
                    )));
                }
                if self.bitcoind.rpc_password.is_empty() {
                    return Err(cfg_err(
                        "bitcoind.rpc_password must be set when bitcoind.auth = \
                         \"userpass\"; it must match the rpcpassword= or rpcauth= \
                         line in bitcoin.conf"
                            .into(),
                    ));
                }
            }
            RpcAuth::Cookie => {
                if !self.bitcoind.cookie_file.is_absolute() {
                    return Err(cfg_err(format!(
                        "bitcoind.cookie_file must be an absolute path when \
                         bitcoind.auth = \"cookie\" (got {:?})",
                        self.bitcoind.cookie_file
                    )));
                }
            }
        }

        // Absolute paths.
        for (name, p) in [
            ("dump.dir", self.dump.dir.as_path()),
            (
                "database.data_fs_path",
                self.database.data_fs_path.as_path(),
            ),
            ("logging.dir", self.logging.dir.as_path()),
        ] {
            if !p.is_absolute() {
                return Err(cfg_err(format!(
                    "{} must be an absolute path (got {:?})",
                    name, p
                )));
            }
        }

        // database.host: absolute socket folder path, or a host name.
        if self.database.host.is_empty() {
            return Err(cfg_err(
                "database.host must be an absolute socket folder path or a host name".into(),
            ));
        }
        if self.database.host.starts_with('/') {
            if !Path::new(&self.database.host).is_absolute() {
                return Err(cfg_err(format!(
                    "database.host looks like a path but is not absolute (got {:?})",
                    self.database.host
                )));
            }
        } else if !is_valid_hostname(&self.database.host) {
            return Err(cfg_err(format!(
                "database.host must be an absolute socket folder path or a host name (got {:?})",
                self.database.host
            )));
        }

        if self.database.dbname.is_empty() {
            return Err(cfg_err("database.dbname must not be empty".into()));
        }
        if self.database.user.is_empty() {
            return Err(cfg_err("database.user must not be empty".into()));
        }
        if self.database.admin_user.is_empty() {
            return Err(cfg_err("database.admin_user must not be empty".into()));
        }

        // Schedule.
        if weekday_index(&self.schedule.day).is_none() {
            return Err(cfg_err(format!(
                "schedule.day must be a weekday name, monday..sunday (got {:?})",
                self.schedule.day
            )));
        }
        parse_hh_mm(&self.schedule.time).ok_or_else(|| {
            cfg_err(format!(
                "schedule.time must be HH:MM, 24-hour (got {:?})",
                self.schedule.time
            ))
        })?;

        // Logging.
        if !matches!(
            self.logging.level.as_str(),
            "error" | "warn" | "info" | "debug"
        ) {
            return Err(cfg_err(format!(
                "logging.level must be one of error, warn, info, debug (got {:?})",
                self.logging.level
            )));
        }
        if !matches!(self.logging.format.as_str(), "text" | "json") {
            return Err(cfg_err(format!(
                "logging.format must be text or json (got {:?})",
                self.logging.format
            )));
        }

        // Numbers. Unsigned types already reject negative values; these keys
        // additionally must not be zero.
        for (name, v) in [
            ("bitcoind.rpc_timeout_s", self.bitcoind.rpc_timeout_s),
            ("database.port", self.database.port as u64),
            (
                "database.swap_lock_timeout_s",
                self.database.swap_lock_timeout_s,
            ),
            (
                "database.swap_max_wait_minutes",
                self.database.swap_max_wait_minutes,
            ),
            ("load.batch_size", self.load.batch_size as u64),
            ("load.verify_sample", self.load.verify_sample as u64),
            ("logging.keep_runs", self.logging.keep_runs as u64),
        ] {
            if v == 0 {
                return Err(cfg_err(format!("{} must be at least 1", name)));
            }
        }

        Ok(())
    }
}

/// Apply `UTXOSET_<SECTION>_<KEY>` overrides to the parsed TOML table.
fn apply_env_overrides(
    table: &mut toml::Table,
    getenv: &dyn Fn(&str) -> Option<String>,
) -> AppResult<()> {
    for (section, key, ty) in SCHEMA {
        let name = format!(
            "UTXOSET_{}_{}",
            section.to_ascii_uppercase(),
            key.to_ascii_uppercase()
        );
        let Some(raw) = getenv(&name) else { continue };
        let value = match ty {
            Ty::Str => toml::Value::String(raw),
            Ty::Int => toml::Value::Integer(raw.trim().parse::<i64>().map_err(|_| {
                err!(
                    code::CONFIG,
                    Phase::Start,
                    "environment override {} must be an integer (got {:?})",
                    name,
                    raw
                )
            })?),
            Ty::Bool => toml::Value::Boolean(match raw.trim() {
                "true" | "1" => true,
                "false" | "0" => false,
                _ => {
                    return Err(err!(
                        code::CONFIG,
                        Phase::Start,
                        "environment override {} must be true or false (got {:?})",
                        name,
                        raw
                    ))
                }
            }),
        };
        let entry = table
            .entry(section.to_string())
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        match entry {
            toml::Value::Table(t) => {
                t.insert(key.to_string(), value);
            }
            other => {
                return Err(err!(
                    code::CONFIG,
                    Phase::Start,
                    "config section [{}] must be a table, found {}",
                    section,
                    other.type_str()
                ))
            }
        }
    }
    Ok(())
}

/// `monday` = 0 .. `sunday` = 6.
pub fn weekday_index(day: &str) -> Option<usize> {
    const DAYS: [&str; 7] = [
        "monday",
        "tuesday",
        "wednesday",
        "thursday",
        "friday",
        "saturday",
        "sunday",
    ];
    DAYS.iter().position(|d| *d == day)
}

/// The systemd `OnCalendar` day abbreviation for a weekday name.
pub fn weekday_systemd(day: &str) -> Option<&'static str> {
    const ABBR: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
    weekday_index(day).map(|i| ABBR[i])
}

/// Parse `HH:MM` (24-hour) into `(hour, minute)`.
pub fn parse_hh_mm(s: &str) -> Option<(u8, u8)> {
    let (h, m) = s.split_once(':')?;
    if h.len() != 2 || m.len() != 2 {
        return None;
    }
    if !h.bytes().all(|b| b.is_ascii_digit()) || !m.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let h: u8 = h.parse().ok()?;
    let m: u8 = m.parse().ok()?;
    if h > 23 || m > 59 {
        return None;
    }
    Some((h, m))
}

fn is_valid_hostname(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 253
        && s.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    pub const EXAMPLE: &str = include_str!("../deploy/config.example.toml");

    fn parse_example() -> Config {
        let table: toml::Table = toml::from_str(EXAMPLE).expect("example config parses");
        let cfg: Config = toml::Value::Table(table)
            .try_into()
            .expect("example config deserialises");
        cfg.validate().expect("example config is valid");
        cfg
    }

    /// Replace one `key = value` line of the example config, whatever its
    /// alignment, so the tests do not depend on the comment layout.
    fn set_key(text: &str, key: &str, value: &str) -> String {
        let mut out = Vec::new();
        let mut replaced = false;
        for line in text.lines() {
            let is_target = line
                .split_once('=')
                .map(|(lhs, _)| lhs.trim() == key)
                .unwrap_or(false);
            if is_target && !replaced {
                out.push(format!("{} = {}", key, value));
                replaced = true;
            } else {
                out.push(line.to_string());
            }
        }
        assert!(replaced, "key {} not found in the example config", key);
        out.join("\n")
    }

    fn parse(text: &str) -> Config {
        let table: toml::Table = toml::from_str(text).expect("parses");
        toml::Value::Table(table).try_into().expect("deserialises")
    }

    #[test]
    fn example_config_is_valid() {
        let cfg = parse_example();
        assert_eq!(cfg.bitcoind.rpc_url, "http://127.0.0.1:8332");
        assert_eq!(cfg.bitcoind.rpc_timeout_s, 60);
        assert_eq!(cfg.rpc_auth(), RpcAuth::UserPass);
        assert_eq!(cfg.bitcoind.rpc_user, "utxoset");
        assert_eq!(cfg.bitcoind.rpc_password.expose(), "CHANGE_ME");
        assert_eq!(cfg.network(), Network::Main);
        assert_eq!(cfg.dump.min_free_gb, 15);
        assert!(cfg.dump.keep_on_failure);
        assert_eq!(cfg.database.port, 5432);
        assert_eq!(cfg.database.host, "/var/lib/utxoset/pg-socket");
        assert!(cfg.db_host_is_socket());
        assert_eq!(cfg.load.batch_size, 100_000);
        assert_eq!(cfg.load.verify_sample, 1000);
        assert_eq!(cfg.schedule.day, "sunday");
        assert_eq!(cfg.schedule.time, "03:00");
        assert_eq!(cfg.logging.keep_runs, 12);
        assert_eq!(
            cfg.lock_path(),
            PathBuf::from("/var/lib/bitcoind/utxo-dumps/.utxoset-snapshot.lock")
        );
    }

    #[test]
    fn the_password_can_never_be_logged() {
        let cfg = parse(&set_key(EXAMPLE, "rpc_password", "\"hunter2-leak-me\""));
        assert_eq!(cfg.bitcoind.rpc_password.expose(), "hunter2-leak-me");

        // Debug over the WHOLE config, which is what log_config formats.
        let dumped = format!("{:?}", cfg);
        assert!(
            !dumped.contains("hunter2-leak-me"),
            "the password leaked into Debug output:\n{}",
            dumped
        );
        assert!(dumped.contains("<redacted>"), "{}", dumped);

        // Display too, since tracing can use either sigil.
        assert_eq!(format!("{}", cfg.bitcoind.rpc_password), "<redacted>");

        // An unset one says so, which is useful and still safe.
        let cfg = parse(&set_key(
            &set_key(EXAMPLE, "auth", "\"cookie\""),
            "rpc_password",
            "\"\"",
        ));
        assert_eq!(format!("{:?}", cfg.bitcoind.rpc_password), "<unset>");
    }

    #[test]
    fn auth_mode_parsing() {
        assert_eq!(RpcAuth::parse("userpass"), Some(RpcAuth::UserPass));
        assert_eq!(RpcAuth::parse("cookie"), Some(RpcAuth::Cookie));
        for bad in ["", "UserPass", "none", "rpcauth", "userpass "] {
            assert_eq!(RpcAuth::parse(bad), None, "{:?}", bad);
        }
        assert_eq!(RpcAuth::UserPass.as_str(), "userpass");
        assert_eq!(RpcAuth::Cookie.as_str(), "cookie");
    }

    #[test]
    fn userpass_auth_requires_a_user_and_an_absolute_password_file() {
        // The example config is the happy path.
        parse_example();

        // No user.
        let cfg = parse(&set_key(EXAMPLE, "rpc_user", "\"\""));
        let e = cfg.validate().unwrap_err();
        assert_eq!(e.code, code::CONFIG);
        assert!(e.message.contains("rpc_user must be set"), "{}", e);

        // A colon would make the Basic auth field ambiguous.
        let cfg = parse(&set_key(EXAMPLE, "rpc_user", "\"utx:oset\""));
        assert!(cfg.validate().unwrap_err().message.contains("colon"));

        // An empty password.
        let cfg = parse(&set_key(EXAMPLE, "rpc_password", "\"\""));
        let e = cfg.validate().unwrap_err();
        assert_eq!(e.code, code::CONFIG);
        assert!(e.message.contains("rpc_password must be set"), "{}", e);

        // cookie_file is irrelevant in this mode, so an empty one is fine.
        let cfg = parse(&set_key(EXAMPLE, "cookie_file", "\"\""));
        cfg.validate().expect("cookie_file is unused for userpass");
    }

    #[test]
    fn cookie_auth_requires_an_absolute_cookie_file() {
        let base = set_key(EXAMPLE, "auth", "\"cookie\"");
        let cfg = parse(&base);
        assert_eq!(cfg.rpc_auth(), RpcAuth::Cookie);
        cfg.validate().expect("the cookie path stays supported");

        // rpc_user and rpc_password are irrelevant in this mode.
        let text = set_key(&base, "rpc_user", "\"\"");
        let text = set_key(&text, "rpc_password", "\"\"");
        parse(&text)
            .validate()
            .expect("userpass keys are unused for cookie auth");

        // But the cookie file must be absolute.
        let cfg = parse(&set_key(&base, "cookie_file", "\".cookie\""));
        let e = cfg.validate().unwrap_err();
        assert_eq!(e.code, code::CONFIG);
        assert!(
            e.message.contains("cookie_file must be an absolute path"),
            "{}",
            e
        );
    }

    #[test]
    fn unknown_auth_mode_is_rejected() {
        let cfg = parse(&set_key(EXAMPLE, "auth", "\"rpcauth\""));
        let e = cfg.validate().unwrap_err();
        assert_eq!(e.code, code::CONFIG);
        assert!(e.message.contains("must be userpass or cookie"), "{}", e);
    }

    #[test]
    fn rpc_url_must_not_embed_credentials() {
        // Credentials in the URL would be logged with it at start-up.
        for bad in [
            "\"http://utxoset:secret@127.0.0.1:8332\"",
            "\"http://utxoset@127.0.0.1:8332\"",
            "\"http://utxoset:secret@127.0.0.1:8332/\"",
        ] {
            let cfg = parse(&set_key(EXAMPLE, "rpc_url", bad));
            let e = cfg.validate().unwrap_err();
            assert_eq!(e.code, code::CONFIG, "{}", bad);
            assert!(
                e.message.contains("must not embed credentials"),
                "{}: {}",
                bad,
                e
            );
        }
        // An @ elsewhere in the URL is not credentials.
        let cfg = parse(&set_key(
            EXAMPLE,
            "rpc_url",
            "\"http://127.0.0.1:8332/path?q=a@b\"",
        ));
        cfg.validate().expect("an @ in the path or query is fine");
    }

    #[test]
    fn unknown_key_is_rejected() {
        let text = format!("{}\n[extra]\nfoo = 1\n", EXAMPLE);
        let table: toml::Table = toml::from_str(&text).unwrap();
        let res: Result<Config, _> = toml::Value::Table(table).try_into();
        assert!(res.is_err(), "unknown section must be rejected");

        let text = EXAMPLE.replace("keep_runs = 12", "keep_runs = 12\nnonsense = 3");
        let table: toml::Table = toml::from_str(&text).unwrap();
        let res: Result<Config, _> = toml::Value::Table(table).try_into();
        assert!(res.is_err(), "unknown key must be rejected");
    }

    #[test]
    fn missing_key_is_rejected() {
        let text = EXAMPLE.replace("keep_runs = 12", "");
        let table: toml::Table = toml::from_str(&text).unwrap();
        let res: Result<Config, _> = toml::Value::Table(table).try_into();
        assert!(res.is_err(), "missing key must be rejected");
    }

    #[test]
    fn env_overrides_are_typed_and_applied() {
        let mut table: toml::Table = toml::from_str(EXAMPLE).unwrap();
        let env = |n: &str| -> Option<String> {
            match n {
                "UTXOSET_DATABASE_PORT" => Some("55432".to_string()),
                "UTXOSET_DATABASE_HOST" => Some("127.0.0.1".to_string()),
                "UTXOSET_BITCOIND_NETWORK" => Some("regtest".to_string()),
                "UTXOSET_DUMP_KEEP_ON_FAILURE" => Some("false".to_string()),
                "UTXOSET_LOAD_DECODE_THREADS" => Some("2".to_string()),
                _ => None,
            }
        };
        apply_env_overrides(&mut table, &env).unwrap();
        let cfg: Config = toml::Value::Table(table).try_into().unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.database.port, 55432);
        assert_eq!(cfg.database.host, "127.0.0.1");
        assert!(!cfg.db_host_is_socket());
        assert_eq!(cfg.network(), Network::Regtest);
        assert!(!cfg.dump.keep_on_failure);
        assert_eq!(cfg.load.decode_threads, 2);
        assert_eq!(cfg.decode_threads(), 2);
    }

    #[test]
    fn env_override_rejects_bad_integer() {
        let mut table: toml::Table = toml::from_str(EXAMPLE).unwrap();
        let env = |n: &str| -> Option<String> {
            if n == "UTXOSET_DATABASE_PORT" {
                Some("not-a-number".to_string())
            } else {
                None
            }
        };
        let e = apply_env_overrides(&mut table, &env).unwrap_err();
        assert_eq!(e.code, code::CONFIG);
    }

    #[test]
    fn validation_rejects_bad_values() {
        let cases = [
            (
                "network           = \"main\"",
                "network           = \"wat\"",
            ),
            (
                "dir             = \"/var/lib/bitcoind/utxo-dumps\"",
                "dir             = \"relative/path\"",
            ),
            ("day  = \"sunday\"", "day  = \"someday\""),
            ("time = \"03:00\"", "time = \"3:00\""),
            ("time = \"03:00\"", "time = \"24:00\""),
            ("level     = \"info\"", "level     = \"trace\""),
            ("format    = \"text\"", "format    = \"xml\""),
            ("keep_runs = 12", "keep_runs = 0"),
            ("verify_sample  = 1000", "verify_sample  = 0"),
            ("batch_size     = 100000", "batch_size     = 0"),
            ("rpc_timeout_s     = 60", "rpc_timeout_s     = 0"),
            ("swap_lock_timeout_s   = 5", "swap_lock_timeout_s   = 0"),
            ("swap_max_wait_minutes = 10", "swap_max_wait_minutes = 0"),
            (
                "rpc_url           = \"http://127.0.0.1:8332\"",
                "rpc_url           = \"127.0.0.1:8332\"",
            ),
        ];
        for (from, to) in cases {
            let text = EXAMPLE.replace(from, to);
            assert_ne!(text, EXAMPLE, "test replacement {:?} did not apply", from);
            let table: toml::Table = toml::from_str(&text).unwrap();
            let cfg: Config = toml::Value::Table(table)
                .try_into()
                .unwrap_or_else(|e| panic!("deserialise {:?}: {}", to, e));
            let res = cfg.validate();
            assert!(res.is_err(), "{:?} must be rejected", to);
            assert_eq!(res.unwrap_err().code, code::CONFIG);
        }
    }

    #[test]
    fn validation_accepts_zero_for_optional_numbers() {
        let text = EXAMPLE
            .replace("sync_wait_minutes = 120", "sync_wait_minutes = 0")
            .replace("min_free_gb     = 15", "min_free_gb     = 0");
        assert!(text.contains("decode_threads = 0"));
        let table: toml::Table = toml::from_str(&text).unwrap();
        let cfg: Config = toml::Value::Table(table).try_into().unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.bitcoind.sync_wait_minutes, 0);
        assert_eq!(cfg.dump.min_free_gb, 0);
        assert!(cfg.decode_threads() >= 1);
    }

    #[test]
    fn negative_number_is_rejected() {
        let text = EXAMPLE.replace("keep_runs = 12", "keep_runs = -1");
        let table: toml::Table = toml::from_str(&text).unwrap();
        let res: Result<Config, _> = toml::Value::Table(table).try_into();
        assert!(res.is_err(), "negative keep_runs must be rejected");
    }

    #[test]
    fn hostname_or_socket_path_accepted() {
        for host in ["localhost", "db.example.com", "127.0.0.1", "/tmp/sock"] {
            let text = EXAMPLE.replace(
                "host                  = \"/var/lib/utxoset/pg-socket\"",
                &format!("host                  = \"{}\"", host),
            );
            let table: toml::Table = toml::from_str(&text).unwrap();
            let cfg: Config = toml::Value::Table(table).try_into().unwrap();
            cfg.validate().unwrap_or_else(|e| panic!("{}: {}", host, e));
        }
        for host in ["", "bad host", "a..b"] {
            let text = EXAMPLE.replace(
                "host                  = \"/var/lib/utxoset/pg-socket\"",
                &format!("host                  = {:?}", host),
            );
            let table: toml::Table = toml::from_str(&text).unwrap();
            let cfg: Config = toml::Value::Table(table).try_into().unwrap();
            assert!(cfg.validate().is_err(), "{:?} must be rejected", host);
        }
    }

    #[test]
    fn weekday_mapping_covers_all_days() {
        let expect = [
            ("monday", "Mon"),
            ("tuesday", "Tue"),
            ("wednesday", "Wed"),
            ("thursday", "Thu"),
            ("friday", "Fri"),
            ("saturday", "Sat"),
            ("sunday", "Sun"),
        ];
        for (i, (day, abbr)) in expect.iter().enumerate() {
            assert_eq!(weekday_index(day), Some(i));
            assert_eq!(weekday_systemd(day), Some(*abbr));
        }
        assert_eq!(weekday_index("Monday"), None);
        assert_eq!(weekday_systemd("funday"), None);
    }

    #[test]
    fn hh_mm_parsing() {
        assert_eq!(parse_hh_mm("00:00"), Some((0, 0)));
        assert_eq!(parse_hh_mm("03:00"), Some((3, 0)));
        assert_eq!(parse_hh_mm("23:59"), Some((23, 59)));
        for bad in [
            "24:00", "03:60", "3:00", "03:0", "0300", "03:00:00", "aa:bb", "",
        ] {
            assert_eq!(parse_hh_mm(bad), None, "{:?} must not parse", bad);
        }
    }

    #[test]
    fn network_magic_and_mapping() {
        assert_eq!(Network::Main.magic(), [0xf9, 0xbe, 0xb4, 0xd9]);
        assert_eq!(Network::Test.magic(), [0x0b, 0x11, 0x09, 0x07]);
        assert_eq!(Network::Testnet4.magic(), [0x1c, 0x16, 0x3f, 0x28]);
        assert_eq!(Network::Signet.magic(), [0x0a, 0x03, 0xcf, 0x40]);
        assert_eq!(Network::Regtest.magic(), [0xfa, 0xbf, 0xb5, 0xda]);
    }
}
