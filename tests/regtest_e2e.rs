//! Integration tests (SPEC §15.2).
//!
//! Every test here is `#[ignore]`d so that a plain `cargo test` runs the unit
//! tests without Docker or bitcoind.
//!
//! Requirements:
//!   * `BITCOIND_EXE` points at a Bitcoin Core 32.1 `bitcoind` binary.
//!   * A usable Docker daemon (the PostgreSQL 18 container is started by
//!     `testcontainers`).
//!
//! Run them with:
//!   BITCOIND_EXE=/usr/local/bin/bitcoind \
//!   cargo test --test regtest_e2e -- --ignored --test-threads=1
//!
//! Optional environment variables:
//!   * `UTXOSET_TEST_PG_IMAGE`  (default `postgres`)
//!   * `UTXOSET_TEST_PG_TAG`    (default `18`)
//!   * `UTXOSET_TEST_PG_MEM`    (default `256MB`) - the value used for
//!     `shared_buffers` and `maintenance_work_mem` in the test container;
//!     production uses 2GB each (SPEC §6.2), which a CI container rarely has.

use std::io::Write;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tempfile::TempDir;
use testcontainers::core::{IntoContainerPort, Mount, WaitFor};
use testcontainers::runners::SyncRunner;
use testcontainers::{Container, GenericImage, ImageExt};

// ---------------------------------------------------------------------------
// Exit codes (SPEC §14)
// ---------------------------------------------------------------------------

const EXIT_OK: i32 = 0;
const EXIT_NOT_SYNCED: i32 = 10;
const EXIT_ALREADY_RUNNING: i32 = 11;
const EXIT_CONFIG: i32 = 20;
const EXIT_BITCOIND: i32 = 21;
const EXIT_WRONG_NETWORK: i32 = 22;
const EXIT_DISK_DUMP: i32 = 24;
const EXIT_DISK_DB: i32 = 25;
const EXIT_DATABASE: i32 = 26;
const EXIT_CHAIN_CHANGED: i32 = 31;
const EXIT_DECODE: i32 = 40;
const EXIT_SWAP_GAVE_UP: i32 = 60;

const BIN: &str = env!("CARGO_BIN_EXE_utxoset-snapshot");

// ---------------------------------------------------------------------------
// Shared async runtime (for RPC and SQL in the tests themselves)
// ---------------------------------------------------------------------------

fn rt() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime")
    })
}

fn free_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port");
    let port = l.local_addr().expect("local addr").port();
    drop(l);
    port
}

// ---------------------------------------------------------------------------
// bitcoind on regtest
// ---------------------------------------------------------------------------

/// How the test node authenticates its own RPC calls, and what the job is
/// configured to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NodeAuth {
    /// bitcoind's generated cookie file.
    Cookie,
    /// `-rpcuser`/`-rpcpassword` on the node, `auth = "userpass"` in the job.
    ///
    /// This is the documented default, so the test matches production. The
    /// hashed `rpcauth=` alternative reaches the identical HTTP Basic code
    /// path in the job — it only changes how bitcoind stores the credential,
    /// which the job never sees. Using the cleartext form here also proves the
    /// job works when bitcoind writes **no cookie file at all**.
    UserPass,
}

const TEST_RPC_USER: &str = "utxoset";
const TEST_RPC_PASSWORD: &str = "test-only-rpc-password";

struct Bitcoind {
    dir: TempDir,
    rpc_port: u16,
    auth: NodeAuth,
    child: Child,
}

impl Bitcoind {
    fn start_with(auth: NodeAuth, extra: &[&str]) -> Bitcoind {
        let exe = std::env::var("BITCOIND_EXE")
            .expect("set BITCOIND_EXE to a Bitcoin Core 32.1 bitcoind binary");
        let dir = tempfile::tempdir().expect("temp datadir");
        let rpc_port = free_port();
        let datadir = dir.path().to_path_buf();

        let mut cmd = Command::new(&exe);
        cmd.arg("-regtest")
            .arg(format!("-datadir={}", datadir.display()))
            .arg("-txindex=0")
            .arg("-acceptnonstdtxn=1")
            .arg("-permitbaremultisig=1")
            .arg("-fallbackfee=0.0001")
            .arg(format!("-rpcport={}", rpc_port))
            .arg("-rpcbind=127.0.0.1")
            .arg("-rpcallowip=127.0.0.1")
            .arg("-listen=0")
            .arg("-dnsseed=0")
            .arg("-discover=0")
            .arg("-printtoconsole=0");
        if auth == NodeAuth::UserPass {
            cmd.arg(format!("-rpcuser={}", TEST_RPC_USER))
                .arg(format!("-rpcpassword={}", TEST_RPC_PASSWORD));
        }
        cmd.args(extra).stdout(Stdio::null()).stderr(Stdio::null());
        let child = cmd
            .spawn()
            .unwrap_or_else(|e| panic!("cannot start {}: {}", exe, e));

        let node = Bitcoind {
            dir,
            rpc_port,
            auth,
            child,
        };
        node.wait_ready();
        node
    }

    fn datadir(&self) -> PathBuf {
        self.dir.path().to_path_buf()
    }

    fn cookie_path(&self) -> PathBuf {
        self.datadir().join("regtest").join(".cookie")
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.rpc_port)
    }

    /// The credentials this node accepts, for the test's own RPC calls.
    fn credentials(&self) -> Result<(String, String), String> {
        match self.auth {
            NodeAuth::UserPass => Ok((TEST_RPC_USER.to_string(), TEST_RPC_PASSWORD.to_string())),
            NodeAuth::Cookie => {
                let cookie =
                    std::fs::read_to_string(self.cookie_path()).map_err(|e| e.to_string())?;
                let cookie = cookie.trim_end().to_string();
                let (user, pass) = cookie.split_once(':').ok_or("malformed cookie")?;
                Ok((user.to_string(), pass.to_string()))
            }
        }
    }

    fn wait_ready(&self) {
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            if Instant::now() > deadline {
                panic!("bitcoind did not become ready within 90 s");
            }
            let credentials_ready = match self.auth {
                NodeAuth::UserPass => true,
                NodeAuth::Cookie => self.cookie_path().exists(),
            };
            if credentials_ready {
                if let Ok(v) = self.try_call("getblockchaininfo", vec![]) {
                    assert_eq!(v["chain"], json!("regtest"), "expected a regtest node");
                    return;
                }
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    fn try_call(&self, method: &str, params: Vec<Value>) -> Result<Value, String> {
        let (user, pass) = self.credentials()?;
        let url = self.url();
        let body = json!({"jsonrpc": "1.0", "id": 1, "method": method, "params": params});
        rt().block_on(async move {
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(120))
                .build()
                .map_err(|e| e.to_string())?;
            let resp = client
                .post(&url)
                .basic_auth(user, Some(pass))
                .json(&body)
                .send()
                .await
                .map_err(|e| e.to_string())?;
            let text = resp.text().await.map_err(|e| e.to_string())?;
            let v: Value = serde_json::from_str(&text).map_err(|e| format!("{}: {}", e, text))?;
            match v.get("error") {
                Some(Value::Null) | None => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
                Some(e) => Err(e.to_string()),
            }
        })
    }

    fn call(&self, method: &str, params: Vec<Value>) -> Value {
        self.try_call(method, params)
            .unwrap_or_else(|e| panic!("RPC {} failed: {}", method, e))
    }

    /// A batch of `gettxout` calls, one result per outpoint.
    fn gettxout(&self, txid_hex: &str, vout: i64) -> Value {
        self.call("gettxout", vec![json!(txid_hex), json!(vout), json!(false)])
    }

    fn height(&self) -> u64 {
        self.call("getblockcount", vec![]).as_u64().unwrap()
    }

    fn header_time(&self, height: u64) -> i64 {
        let hash = self.call("getblockhash", vec![json!(height)]);
        let header = self.call("getblockheader", vec![hash, json!(true)]);
        header["time"].as_i64().unwrap()
    }
}

impl Drop for Bitcoind {
    fn drop(&mut self) {
        let _ = self.try_call("stop", vec![]);
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(200))
                }
                _ => break,
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ---------------------------------------------------------------------------
// PostgreSQL 18 in a container
// ---------------------------------------------------------------------------

/// The test `pg_hba.conf`: the production `local` lines plus `host` lines that
/// trust `postgres` and `utxoset_writer` over TCP (SPEC §15.2).
const TEST_PG_HBA: &str = "\
# TYPE  DATABASE  USER            ADDRESS          METHOD
local   all       postgres                         trust
local   utxoset   utxoset_writer                   trust
host    all       postgres        0.0.0.0/0        trust
host    all       postgres        ::/0             trust
host    utxoset   utxoset_writer  0.0.0.0/0        trust
host    utxoset   utxoset_writer  ::/0             trust
host    utxoset   utxoset_reader  0.0.0.0/0        trust
host    utxoset   utxoset_reader  ::/0             trust
";

struct Postgres {
    container: Container<GenericImage>,
    host_port: u16,
    socket_dir: PathBuf,
    _dir: TempDir,
}

impl Postgres {
    fn start() -> Postgres {
        let dir = tempfile::tempdir().expect("temp dir for the container mounts");
        let hba = dir.path().join("pg_hba.conf");
        std::fs::write(&hba, TEST_PG_HBA).expect("write the test pg_hba.conf");
        set_mode(&hba, 0o644);

        let socket_dir = dir.path().join("pg-socket");
        std::fs::create_dir_all(&socket_dir).expect("create the socket dir");
        // In production this folder is 0750 and owned by uid 999:bitcoin; in a
        // test we cannot chown, so it is world-writable instead.
        set_mode(&socket_dir, 0o777);
        set_mode(dir.path(), 0o755);

        let mem = std::env::var("UTXOSET_TEST_PG_MEM").unwrap_or_else(|_| "256MB".to_string());
        let image = std::env::var("UTXOSET_TEST_PG_IMAGE").unwrap_or_else(|_| "postgres".into());
        let tag = std::env::var("UTXOSET_TEST_PG_TAG").unwrap_or_else(|_| "18".into());

        let request = GenericImage::new(image, tag)
            .with_exposed_port(5432.tcp())
            .with_wait_for(WaitFor::message_on_either_std(
                "database system is ready to accept connections",
            ))
            .with_env_var("POSTGRES_PASSWORD", "unused-after-init")
            .with_env_var("POSTGRES_DB", "utxoset")
            .with_env_var("TZ", "UTC")
            .with_mount(Mount::bind_mount(
                hba.to_string_lossy().to_string(),
                "/etc/postgresql/pg_hba.conf",
            ))
            .with_mount(Mount::bind_mount(
                socket_dir.to_string_lossy().to_string(),
                "/var/run/utxoset-socket",
            ))
            .with_shm_size(1024 * 1024 * 1024)
            .with_cmd([
                "postgres",
                "-c",
                "listen_addresses=*",
                "-c",
                "hba_file=/etc/postgresql/pg_hba.conf",
                "-c",
                "unix_socket_directories=/var/run/postgresql,/var/run/utxoset-socket",
                "-c",
                "wal_level=minimal",
                "-c",
                "max_wal_senders=0",
                "-c",
                "archive_mode=off",
                "-c",
                &format!("shared_buffers={}", mem),
                "-c",
                &format!("maintenance_work_mem={}", mem),
                "-c",
                "max_wal_size=1GB",
                "-c",
                "work_mem=16MB",
                "-c",
                "timezone=UTC",
            ]);

        let container = request.start().expect("start the PostgreSQL 18 container");
        let host_port = container
            .get_host_port_ipv4(5432.tcp())
            .expect("mapped port");

        let pg = Postgres {
            container,
            host_port,
            socket_dir,
            _dir: dir,
        };
        pg.wait_ready();
        pg
    }

    fn wait_ready(&self) {
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            if self.try_sql("SELECT 1").is_ok() {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "PostgreSQL did not accept connections within 120 s"
            );
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    fn conn_string(&self) -> String {
        format!(
            "host=127.0.0.1 port={} user=postgres dbname=utxoset application_name=utxoset-test",
            self.host_port
        )
    }

    fn try_sql(&self, query: &str) -> Result<Vec<tokio_postgres::Row>, String> {
        let cs = self.conn_string();
        let q = query.to_string();
        rt().block_on(async move {
            let (client, connection) = tokio_postgres::connect(&cs, tokio_postgres::NoTls)
                .await
                .map_err(|e| e.to_string())?;
            let task = tokio::spawn(async move {
                let _ = connection.await;
            });
            let rows = client
                .query(q.as_str(), &[])
                .await
                .map_err(|e| e.to_string());
            drop(client);
            task.abort();
            rows
        })
    }

    fn sql(&self, query: &str) -> Vec<tokio_postgres::Row> {
        self.try_sql(query)
            .unwrap_or_else(|e| panic!("SQL failed: {}\n{}", e, query))
    }

    fn one(&self, query: &str) -> tokio_postgres::Row {
        let rows = self.sql(query);
        assert_eq!(rows.len(), 1, "expected one row from: {}", query);
        rows.into_iter().next().unwrap()
    }

    fn count(&self, query: &str) -> i64 {
        self.one(query).get::<_, i64>(0)
    }

    fn stop(&self) {
        self.container.stop().expect("stop the container");
    }

    fn start_again(&self) {
        self.container.start().expect("start the container again");
        self.wait_ready();
    }
}

fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .unwrap_or_else(|e| panic!("chmod {:o} {}: {}", mode, path.display(), e));
}

// ---------------------------------------------------------------------------
// The harness: config file + node + database
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DbMode {
    /// Connect over TCP (the mapped container port).
    Tcp,
    /// Connect through the mounted socket folder, as in production.
    Socket,
}

struct Harness {
    node: Bitcoind,
    pg: Postgres,
    work: TempDir,
    config: PathBuf,
}

impl Harness {
    fn new() -> Harness {
        Harness::with(DbMode::Tcp, NodeAuth::Cookie, &[])
    }

    fn with(db_mode: DbMode, auth: NodeAuth, node_extra: &[&str]) -> Harness {
        let node = Bitcoind::start_with(auth, node_extra);
        let pg = Postgres::start();
        let work = tempfile::tempdir().expect("work dir");
        let dump_dir = work.path().join("utxo-dumps");
        let log_dir = work.path().join("logs");
        std::fs::create_dir_all(&dump_dir).unwrap();
        std::fs::create_dir_all(&log_dir).unwrap();

        let (host, port) = match db_mode {
            DbMode::Tcp => ("127.0.0.1".to_string(), pg.host_port),
            DbMode::Socket => (pg.socket_dir.to_string_lossy().to_string(), 5432),
        };

        let (auth_name, rpc_user) = match auth {
            NodeAuth::UserPass => ("userpass", TEST_RPC_USER),
            NodeAuth::Cookie => ("cookie", ""),
        };

        let config = work.path().join("config.toml");
        let toml = format!(
            r#"
[bitcoind]
rpc_url           = "{rpc_url}"
auth              = "{auth_name}"
rpc_user          = "{rpc_user}"
rpc_password      = "{rpc_password}"
cookie_file       = "{cookie}"
rpc_timeout_s     = 120
network           = "regtest"
sync_wait_minutes = 1

[dump]
dir             = "{dump_dir}"
min_free_gb     = 1
keep_on_failure = true

[database]
host                  = "{host}"
port                  = {port}
dbname                = "utxoset"
user                  = "utxoset_writer"
admin_user            = "postgres"
data_fs_path          = "{data_fs}"
min_free_gb           = 1
swap_lock_timeout_s   = 2
swap_max_wait_minutes = 1

[load]
decode_threads = 2
batch_size     = 64
verify_sample  = 1000

[schedule]
day  = "sunday"
time = "03:00"

[logging]
level     = "debug"
format    = "text"
dir       = "{log_dir}"
keep_runs = 5
"#,
            rpc_url = node.url(),
            auth_name = auth_name,
            rpc_user = rpc_user,
            rpc_password = TEST_RPC_PASSWORD,
            cookie = node.cookie_path().display(),
            dump_dir = dump_dir.display(),
            host = host,
            port = port,
            data_fs = work.path().display(),
            log_dir = log_dir.display(),
        );
        std::fs::write(&config, toml).expect("write the test config");

        let h = Harness {
            node,
            pg,
            work,
            config,
        };
        let out = h.run(&["init-db"]);
        assert_eq!(code(&out), EXIT_OK, "init-db failed:\n{}", render(&out));
        h
    }

    fn dump_dir(&self) -> PathBuf {
        self.work.path().join("utxo-dumps")
    }

    fn log_dir(&self) -> PathBuf {
        self.work.path().join("logs")
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_with_env(args, &[])
    }

    fn run_with_env(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        let mut cmd = Command::new(BIN);
        cmd.arg("--config").arg(&self.config).args(args);
        for (k, v) in env {
            cmd.env(k, v);
        }
        cmd.output()
            .unwrap_or_else(|e| panic!("cannot run {}: {}", BIN, e))
    }

    /// Spawn the binary without waiting, for the concurrency tests.
    fn spawn(&self, args: &[&str]) -> Child {
        Command::new(BIN)
            .arg("--config")
            .arg(&self.config)
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| panic!("cannot spawn {}: {}", BIN, e))
    }

    fn dump_files(&self) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = std::fs::read_dir(self.dump_dir())
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.starts_with("utxo-"))
                    .unwrap_or(false)
            })
            .collect();
        out.sort();
        out
    }
}

fn code(out: &Output) -> i32 {
    out.status.code().unwrap_or(-1)
}

fn render(out: &Output) -> String {
    format!(
        "exit {:?}\n--- stdout ---\n{}\n--- stderr ---\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

// ---------------------------------------------------------------------------
// Building a varied UTXO set (SPEC §15.2)
// ---------------------------------------------------------------------------

/// A valid compressed public key (the secp256k1 generator point).
const CPK: &str = "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";
/// The same key, uncompressed.
const UPK: &str = "0479be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798483ada7726a3c4655da4fbfc0e1108a8fd17b448a68554199c47d08ffb10d4b8";

fn hexbytes(s: &str) -> Vec<u8> {
    hex::decode(s).expect("valid hex")
}

/// The exotic scriptPubKeys the decoder has to get right.
fn exotic_scripts() -> Vec<(&'static str, Vec<u8>)> {
    let mut v: Vec<(&'static str, Vec<u8>)> = Vec::new();

    // P2PK with a compressed key: <33> <key> OP_CHECKSIG
    let mut s = vec![0x21u8];
    s.extend_from_slice(&hexbytes(CPK));
    s.push(0xac);
    v.push(("p2pk-compressed", s));

    // P2PK with an uncompressed key: <65> <key> OP_CHECKSIG
    let mut s = vec![0x41u8];
    s.extend_from_slice(&hexbytes(UPK));
    s.push(0xac);
    v.push(("p2pk-uncompressed", s));

    // P2PK-like with an invalid key: Core's Solver still calls this `pubkey`,
    // but the compressor cannot compress it, so it is stored raw.
    let mut s = vec![0x41u8, 0x04];
    s.extend_from_slice(&[0u8; 64]);
    s.push(0xac);
    v.push(("p2pk-invalid-key", s));

    // Bare 1-of-1 multisig: OP_1 <33> <key> OP_1 OP_CHECKMULTISIG
    let mut s = vec![0x51u8, 0x21];
    s.extend_from_slice(&hexbytes(CPK));
    s.extend_from_slice(&[0x51, 0xae]);
    v.push(("bare-multisig", s));

    // P2A: OP_1 <2> 0x4e 0x73
    v.push(("p2a", vec![0x51, 0x02, 0x4e, 0x73]));

    // A witness v2 program with a 32-byte program: witness_unknown
    let mut s = vec![0x52u8, 0x20];
    s.extend_from_slice(&[0x11u8; 32]);
    v.push(("witness-v2", s));

    // A non-standard script: bare OP_1
    v.push(("nonstandard", vec![0x51]));

    // OP_RETURN: provably unspendable, so it must never reach the UTXO set.
    v.push(("op-return", vec![0x6a, 0x04, 0x01, 0x02, 0x03, 0x04]));

    v
}

/// Mine blocks to a wallet address.
fn mine(node: &Bitcoind, blocks: u64) {
    let address = node.call("getnewaddress", vec![json!(""), json!("bech32")]);
    node.call("generatetoaddress", vec![json!(blocks), address]);
}

fn create_wallet(node: &Bitcoind) {
    // Bitcoin Core 32.x only has descriptor wallets.
    node.call(
        "createwallet",
        vec![
            json!("testwallet"),
            json!(false),
            json!(false),
            json!(""),
            json!(false),
            json!(true),
        ],
    );
}

/// Build, fund, sign, send and mine one transaction with the given outputs.
fn send_outputs(node: &Bitcoind, outputs: &[(&str, Vec<u8>)], amount_btc: f64) -> String {
    use bitcoin::absolute::LockTime;
    use bitcoin::transaction::Version;
    use bitcoin::{Amount, ScriptBuf, Transaction, TxOut};

    let sats = (amount_btc * 100_000_000.0).round() as u64;
    let tx = Transaction {
        version: Version::TWO,
        lock_time: LockTime::ZERO,
        input: Vec::new(),
        output: outputs
            .iter()
            .map(|(_, script)| TxOut {
                value: Amount::from_sat(sats),
                script_pubkey: ScriptBuf::from_bytes(script.clone()),
            })
            .collect(),
    };
    let raw = bitcoin::consensus::encode::serialize_hex(&tx);

    let funded = node.call("fundrawtransaction", vec![json!(raw)]);
    let funded_hex = funded["hex"].as_str().expect("funded hex").to_string();
    let signed = node.call("signrawtransactionwithwallet", vec![json!(funded_hex)]);
    assert_eq!(
        signed["complete"],
        json!(true),
        "signing failed: {}",
        signed
    );
    let signed_hex = signed["hex"].as_str().expect("signed hex").to_string();
    let txid = node.call("sendrawtransaction", vec![json!(signed_hex)]);
    txid.as_str().expect("txid").to_string()
}

/// Create the varied UTXO set described in SPEC §15.2.
fn build_utxo_set(node: &Bitcoind) {
    create_wallet(node);
    mine(node, 101);

    // Outputs of every wallet address type.
    for kind in ["legacy", "p2sh-segwit", "bech32", "bech32m"] {
        let address = node.call("getnewaddress", vec![json!(""), json!(kind)]);
        node.call("sendtoaddress", vec![address, json!(0.01)]);
    }
    mine(node, 1);

    // The exotic scripts, each in its own transaction so that one rejection
    // does not hide the others.
    for (name, script) in exotic_scripts() {
        let txid = send_outputs(node, &[(name, script)], 0.001);
        assert_eq!(txid.len(), 64, "{} did not produce a txid", name);
    }
    mine(node, 1);

    // Spend some outputs so that the set is not purely additive.
    let address = node.call("getnewaddress", vec![json!(""), json!("bech32")]);
    node.call("sendtoaddress", vec![address, json!(1.5)]);
    mine(node, 1);

    // Leave coinbase outputs unspent: `mine` above already did that.
    assert!(node.height() >= 104);
}

// ---------------------------------------------------------------------------
// Assertions shared by the scenarios
// ---------------------------------------------------------------------------

fn btc_to_sats(text: &str) -> i64 {
    let t = text.trim();
    let (whole, frac) = t.split_once('.').unwrap_or((t, ""));
    let mut digits = [b'0'; 8];
    for (i, b) in frac.bytes().take(8).enumerate() {
        digits[i] = b;
    }
    let frac: i64 = std::str::from_utf8(&digits).unwrap().parse().unwrap();
    whole.parse::<i64>().unwrap() * 100_000_000 + frac
}

fn exact_amount(v: &Value) -> i64 {
    match v {
        Value::Number(n) => btc_to_sats(&n.to_string()),
        Value::String(s) => btc_to_sats(s),
        other => panic!("not an amount: {}", other),
    }
}

/// Assert that the live table agrees with the node, with no new blocks mined
/// since the snapshot (SPEC §15.2 scenario 1).
fn assert_table_matches_node(h: &Harness) {
    let info = h.node.call("gettxoutsetinfo", vec![json!("none")]);
    let txouts = info["txouts"].as_i64().expect("txouts");
    let total = exact_amount(&info["total_amount"]);

    let row = h
        .pg
        .one("SELECT count(*)::bigint AS n, coalesce(sum(value_sats), 0)::bigint AS s FROM utxoset.utxos");
    let n: i64 = row.get("n");
    let s: i64 = row.get("s");
    assert_eq!(n, txouts, "row count differs from gettxoutsetinfo.txouts");
    assert_eq!(s, total, "sum(value_sats) differs from total_amount");

    // snapshot_info must describe the same tip.
    let si = h.pg.one(
        "SELECT block_height, block_hash, utxo_count, total_sats, \
         to_char(block_time AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS') AS bt \
         FROM utxoset.snapshot_info",
    );
    let height: i32 = si.get("block_height");
    let hash: String = si.get("block_hash");
    assert_eq!(
        i64::from(height),
        info["height"].as_i64().unwrap(),
        "snapshot_info.block_height differs from the node's tip"
    );
    assert_eq!(
        hash,
        info["bestblock"].as_str().unwrap(),
        "snapshot_info.block_hash differs from the node's tip"
    );
    assert_eq!(si.get::<_, i64>("utxo_count"), n);
    assert_eq!(si.get::<_, i64>("total_sats"), s);

    // Every row must match gettxout.
    let best_height = h.node.height();
    let rows = h.pg.sql(
        "SELECT encode(txid, 'hex') AS txid, vout, value_sats, height, coinbase, \
                encode(script_pubkey, 'hex') AS spk \
         FROM utxoset.utxos ORDER BY txid, vout",
    );
    assert!(!rows.is_empty(), "the table must not be empty");
    for r in &rows {
        let txid: String = r.get("txid");
        let vout: i32 = r.get("vout");
        let out = h.node.gettxout(&txid, i64::from(vout));
        assert!(
            !out.is_null(),
            "gettxout({}:{}) is null but the row is in the snapshot",
            txid,
            vout
        );
        assert_eq!(
            exact_amount(&out["value"]),
            r.get::<_, i64>("value_sats"),
            "value differs for {}:{}",
            txid,
            vout
        );
        assert_eq!(
            out["scriptPubKey"]["hex"].as_str().unwrap(),
            r.get::<_, String>("spk"),
            "script differs for {}:{}",
            txid,
            vout
        );
        assert_eq!(
            out["coinbase"].as_bool().unwrap(),
            r.get::<_, bool>("coinbase"),
            "coinbase differs for {}:{}",
            txid,
            vout
        );
        let conf = out["confirmations"].as_i64().unwrap();
        assert_eq!(
            best_height as i64 - conf + 1,
            i64::from(r.get::<_, i32>("height")),
            "height differs for {}:{}",
            txid,
            vout
        );
    }

    // No OP_RETURN script may be present.
    assert_eq!(
        h.pg.count(
            "SELECT count(*)::bigint FROM utxoset.utxos \
             WHERE get_byte(script_pubkey, 0) = 106"
        ),
        0,
        "an OP_RETURN script reached the UTXO table"
    );

    // created_at must equal the header time of each row's height.
    let heights = h.pg.sql(
        "SELECT DISTINCT height, extract(epoch FROM created_at)::bigint AS t \
         FROM utxoset.utxos ORDER BY height",
    );
    assert!(!heights.is_empty());
    for r in heights {
        let height: i32 = r.get("height");
        let t: i64 = r.get("t");
        assert_eq!(
            t,
            h.node.header_time(height as u64),
            "created_at differs for height {}",
            height
        );
    }

    // Both indexes must exist in utxoset, and nothing in utxoset_staging.
    let idx = h.pg.sql(
        "SELECT indexname FROM pg_indexes \
         WHERE schemaname = 'utxoset' AND tablename = 'utxos' ORDER BY indexname",
    );
    let names: Vec<String> = idx.iter().map(|r| r.get::<_, String>(0)).collect();
    assert_eq!(
        names,
        vec![
            "utxos_created_at_idx".to_string(),
            "utxos_script_pubkey_idx".to_string()
        ],
        "both indexes must have moved into utxoset"
    );
    assert_eq!(
        h.pg.count(
            "SELECT count(*)::bigint FROM pg_class c \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = 'utxoset_staging'"
        ),
        0,
        "utxoset_staging must be empty after the swap"
    );

    // The dump and sidecar must be gone.
    assert!(
        h.dump_files().is_empty(),
        "dump files left behind: {:?}",
        h.dump_files()
    );
}

// ---------------------------------------------------------------------------
// Scenario 1: a full run
// ---------------------------------------------------------------------------

#[test]
#[ignore = "needs BITCOIND_EXE and Docker"]
fn scenario_1_full_run() {
    let h = Harness::new();
    build_utxo_set(&h.node);

    let out = h.run(&["check"]);
    assert_eq!(code(&out), EXIT_OK, "check failed:\n{}", render(&out));

    let out = h.run(&["run"]);
    assert_eq!(code(&out), EXIT_OK, "run failed:\n{}", render(&out));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("snapshot OK: height"),
        "the summary line is missing:\n{}",
        stderr
    );

    assert_table_matches_node(&h);

    // The script_pubkey index must be the one the planner picks for an
    // exact-match lookup, which is what it exists for.
    let plan = h.pg.sql(
        "EXPLAIN SELECT value_sats FROM utxoset.utxos \
         WHERE script_pubkey = decode('0014000102030405060708090a0b0c0d0e0f10111213', 'hex')",
    );
    let plan: Vec<String> = plan.iter().map(|r| r.get::<_, String>(0)).collect();
    assert!(
        plan.iter().any(|l| l.contains("utxos_script_pubkey_idx")),
        "an exact-match lookup should use utxos_script_pubkey_idx, plan was:\n{}",
        plan.join("\n")
    );

    // The exotic scripts must be in the table byte for byte, which is what
    // exercises every branch of the script decompressor.
    for (name, script) in exotic_scripts() {
        let present = h.pg.count(&format!(
            "SELECT count(*)::bigint FROM utxoset.utxos \
             WHERE script_pubkey = decode('{}', 'hex')",
            hex::encode(&script)
        ));
        if name == "op-return" {
            assert_eq!(present, 0, "an OP_RETURN output must never be stored");
        } else {
            assert_eq!(present, 1, "the {} output is missing from the table", name);
        }
    }

    // A per-run log file must exist.
    let logs: Vec<_> = std::fs::read_dir(h.log_dir())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("run-") && n.ends_with(".log"))
        .collect();
    assert_eq!(logs.len(), 1, "expected one run log, found {:?}", logs);

    // `status` must print the snapshot.
    let out = h.run(&["status"]);
    assert_eq!(code(&out), EXIT_OK, "status failed:\n{}", render(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("block_height:"), "{}", stdout);
    assert!(stdout.contains("utxos_created_at_idx"), "{}", stdout);
    assert!(stdout.contains("utxos_script_pubkey_idx"), "{}", stdout);
}

// ---------------------------------------------------------------------------
// Scenario 1b: the same, through the mounted socket folder
// ---------------------------------------------------------------------------

#[test]
#[ignore = "needs BITCOIND_EXE and Docker"]
fn scenario_1b_full_run_over_the_unix_socket() {
    let h = Harness::with(DbMode::Socket, NodeAuth::Cookie, &[]);
    build_utxo_set(&h.node);

    let out = h.run(&["run"]);
    assert_eq!(
        code(&out),
        EXIT_OK,
        "run over the socket failed:\n{}",
        render(&out)
    );
    assert_table_matches_node(&h);
}

// ---------------------------------------------------------------------------
// Scenario 1c: explicit RPC credentials instead of the cookie
// ---------------------------------------------------------------------------

#[test]
#[ignore = "needs BITCOIND_EXE and Docker"]
fn scenario_1c_full_run_with_explicit_credentials() {
    let h = Harness::with(DbMode::Tcp, NodeAuth::UserPass, &[]);

    // Setting rpcuser/rpcpassword makes bitcoind write no cookie file at all,
    // so this also proves the job never falls back to one.
    assert!(
        !h.node.cookie_path().exists(),
        "bitcoind must not write a cookie when rpcpassword is set"
    );

    build_utxo_set(&h.node);

    let out = h.run(&["check"]);
    assert_eq!(
        code(&out),
        EXIT_OK,
        "check with explicit credentials failed:\n{}",
        render(&out)
    );

    let out = h.run(&["run"]);
    assert_eq!(
        code(&out),
        EXIT_OK,
        "run with explicit credentials failed:\n{}",
        render(&out)
    );
    assert_table_matches_node(&h);

    // The password must never reach the log file or the journal.
    let logs = h.log_dir();
    let mut checked = 0usize;
    for entry in std::fs::read_dir(&logs).unwrap() {
        let path = entry.unwrap().path();
        let body = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(
            !body.contains(TEST_RPC_PASSWORD),
            "the RPC password leaked into {}",
            path.display()
        );
        checked += 1;
    }
    assert!(checked > 0, "expected at least one run log to inspect");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains(TEST_RPC_PASSWORD),
        "the RPC password leaked onto stderr"
    );
    // The user name is fine to log, and confirms which mode was used.
    assert!(
        stderr.contains("userpass"),
        "the log should record the auth mode:\n{}",
        stderr
    );
}

#[test]
#[ignore = "needs BITCOIND_EXE and Docker"]
fn scenario_1d_wrong_password_is_rejected() {
    let h = Harness::with(DbMode::Tcp, NodeAuth::UserPass, &[]);
    build_utxo_set(&h.node);

    // A wrong password reaches bitcoind and is refused there.
    let out = h.run_with_env(
        &["check"],
        &[("UTXOSET_BITCOIND_RPC_PASSWORD", "not-the-password")],
    );
    assert_eq!(
        code(&out),
        EXIT_BITCOIND,
        "a wrong password must exit 21:\n{}",
        render(&out)
    );
    assert!(
        render(&out).contains("401") || render(&out).to_lowercase().contains("rejected"),
        "the error should name the authentication failure:\n{}",
        render(&out)
    );
    // ... and the wrong password must not be echoed back either.
    assert!(
        !render(&out).contains("not-the-password"),
        "the attempted password leaked into the output:\n{}",
        render(&out)
    );

    // An empty password or user is a config error, caught before any RPC call.
    for (key, value) in [
        ("UTXOSET_BITCOIND_RPC_PASSWORD", ""),
        ("UTXOSET_BITCOIND_RPC_USER", ""),
    ] {
        let out = h.run_with_env(&["check"], &[(key, value)]);
        assert_eq!(code(&out), EXIT_CONFIG, "{}: {}", key, render(&out));
    }
}

#[test]
#[ignore = "needs BITCOIND_EXE and Docker"]
fn scenario_1e_cookie_mode_against_a_password_node_explains_itself() {
    // rpcpassword= suppresses the cookie file entirely, so asking for cookie
    // auth against such a node cannot work. The error has to say why, rather
    // than just "No such file or directory".
    let h = Harness::with(DbMode::Tcp, NodeAuth::UserPass, &[]);
    build_utxo_set(&h.node);
    assert!(!h.node.cookie_path().exists());

    let out = h.run_with_env(
        &["check"],
        &[
            ("UTXOSET_BITCOIND_AUTH", "cookie"),
            (
                "UTXOSET_BITCOIND_COOKIE_FILE",
                h.node.cookie_path().to_str().unwrap(),
            ),
        ],
    );
    assert_eq!(
        code(&out),
        EXIT_BITCOIND,
        "cookie auth against a password-only node must exit 21:\n{}",
        render(&out)
    );
    let text = render(&out);
    assert!(
        text.contains("rpcpassword="),
        "the error should name the cause:\n{}",
        text
    );
    assert!(
        text.contains("rpcauth=") && text.contains("userpass"),
        "the error should name both ways out:\n{}",
        text
    );
}

// ---------------------------------------------------------------------------
// Scenario 2: a second run fully replaces the table
// ---------------------------------------------------------------------------

#[test]
#[ignore = "needs BITCOIND_EXE and Docker"]
fn scenario_2_second_run_replaces_everything() {
    let h = Harness::new();
    build_utxo_set(&h.node);
    assert_eq!(code(&h.run(&["run"])), EXIT_OK);

    let first = h.pg.one(
        "SELECT count(*)::bigint AS n, block_height FROM utxoset.utxos, utxoset.snapshot_info \
         GROUP BY block_height",
    );
    let first_rows: i64 = first.get("n");
    let first_height: i32 = first.get("block_height");

    // Pick an outpoint that exists now and will be spent.
    let victim = h.pg.one(
        "SELECT encode(txid, 'hex') AS txid, vout FROM utxoset.utxos \
         WHERE NOT coinbase ORDER BY txid LIMIT 1",
    );
    let victim_txid: String = victim.get("txid");
    let victim_vout: i32 = victim.get("vout");

    // Spend everything the wallet holds into a fresh address, then mine.
    let address = h
        .node
        .call("getnewaddress", vec![json!(""), json!("bech32m")]);
    h.node.call(
        "sendtoaddress",
        vec![address, json!(1.0), json!(""), json!(""), json!(true)],
    );
    mine(&h.node, 3);

    assert_eq!(code(&h.run(&["run"])), EXIT_OK);
    assert_table_matches_node(&h);

    let second = h.pg.one(
        "SELECT count(*)::bigint AS n, block_height FROM utxoset.utxos, utxoset.snapshot_info \
         GROUP BY block_height",
    );
    let second_height: i32 = second.get("block_height");
    assert!(
        second_height > first_height,
        "snapshot_info was not updated: {} -> {}",
        first_height,
        second_height
    );
    let _ = first_rows;
    let _: i64 = second.get("n");

    // The spent output must be gone, unless the wallet happened not to spend it.
    let spent_now = h
        .node
        .gettxout(&victim_txid, i64::from(victim_vout))
        .is_null();
    let still_in_table = h.pg.count(&format!(
        "SELECT count(*)::bigint FROM utxoset.utxos \
         WHERE txid = decode('{}', 'hex') AND vout = {}",
        victim_txid, victim_vout
    ));
    if spent_now {
        assert_eq!(
            still_in_table, 0,
            "{}:{} was spent but is still in the table",
            victim_txid, victim_vout
        );
    } else {
        assert_eq!(
            still_in_table, 1,
            "{}:{} is unspent but missing from the table",
            victim_txid, victim_vout
        );
    }

    // Exactly one row in snapshot_info, always.
    assert_eq!(
        h.pg.count("SELECT count(*)::bigint FROM utxoset.snapshot_info"),
        1
    );
}

// ---------------------------------------------------------------------------
// Scenario 3: a pruned node
// ---------------------------------------------------------------------------

#[test]
#[ignore = "needs BITCOIND_EXE and Docker"]
fn scenario_3_pruned_node() {
    // -prune=1 selects manual pruning via the pruneblockchain RPC.
    let h = Harness::with(DbMode::Tcp, NodeAuth::Cookie, &["-prune=1"]);
    build_utxo_set(&h.node);
    mine(&h.node, 50);

    let tip = h.node.height();
    let target = tip.saturating_sub(20);
    h.node.call("pruneblockchain", vec![json!(target)]);
    let info = h.node.call("getblockchaininfo", vec![]);
    assert_eq!(info["pruned"], json!(true), "the node should be pruned");

    let out = h.run(&["run"]);
    assert_eq!(
        code(&out),
        EXIT_OK,
        "a run against a pruned node must succeed (block dates come from headers):\n{}",
        render(&out)
    );
    assert_table_matches_node(&h);
}

// ---------------------------------------------------------------------------
// Scenario 4: failure cases
// ---------------------------------------------------------------------------

#[test]
#[ignore = "needs BITCOIND_EXE and Docker"]
fn scenario_4a_corrupted_dump_is_rejected() {
    let h = Harness::new();
    build_utxo_set(&h.node);

    // Take a dump without loading it: run once, then re-create the dump by
    // calling dumptxoutset ourselves so that the sidecar is ours to write.
    assert_eq!(code(&h.run(&["run"])), EXIT_OK);
    let before = h.pg.count("SELECT count(*)::bigint FROM utxoset.utxos");
    let before_height: i32 =
        h.pg.one("SELECT block_height FROM utxoset.snapshot_info")
            .get("block_height");

    let (dump, sidecar) = make_dump(&h, "corrupt");

    // 1. Flip one byte in the body.
    let mut bytes = std::fs::read(&dump).unwrap();
    assert!(bytes.len() > 60, "the dump is suspiciously small");
    let at = bytes.len() - 1;
    bytes[at] ^= 0xff;
    std::fs::write(&dump, &bytes).unwrap();
    let out = h.run(&["load", "--file", dump.to_str().unwrap()]);
    assert_eq!(
        code(&out),
        EXIT_DECODE,
        "a corrupted dump must exit 40:\n{}",
        render(&out)
    );
    assert_live_unchanged(&h, before, before_height);

    // 2. Truncate the file.
    let (dump, _sidecar2) = make_dump(&h, "truncate");
    let bytes = std::fs::read(&dump).unwrap();
    std::fs::write(&dump, &bytes[..bytes.len() / 2]).unwrap();
    let out = h.run(&["load", "--file", dump.to_str().unwrap()]);
    assert_eq!(
        code(&out),
        EXIT_DECODE,
        "a truncated dump must exit 40:\n{}",
        render(&out)
    );
    assert_live_unchanged(&h, before, before_height);
    let _ = sidecar;
}

#[test]
#[ignore = "needs BITCOIND_EXE and Docker"]
fn scenario_4b_database_down() {
    let h = Harness::new();
    build_utxo_set(&h.node);
    assert_eq!(code(&h.run(&["run"])), EXIT_OK);

    h.pg.stop();
    let out = h.run(&["run"]);
    assert_eq!(
        code(&out),
        EXIT_DATABASE,
        "a stopped database must exit 26:\n{}",
        render(&out)
    );
    h.pg.start_again();
    // Nothing was dumped, so nothing is left behind.
    assert!(h.dump_files().is_empty(), "{:?}", h.dump_files());
}

#[test]
#[ignore = "needs BITCOIND_EXE and Docker"]
fn scenario_4c_low_disk_space() {
    let h = Harness::new();
    build_utxo_set(&h.node);

    let out = h.run_with_env(&["run"], &[("UTXOSET_DUMP_MIN_FREE_GB", "100000000")]);
    assert_eq!(
        code(&out),
        EXIT_DISK_DUMP,
        "an impossible dump.min_free_gb must exit 24:\n{}",
        render(&out)
    );

    let out = h.run_with_env(&["run"], &[("UTXOSET_DATABASE_MIN_FREE_GB", "100000000")]);
    assert_eq!(
        code(&out),
        EXIT_DISK_DB,
        "an impossible database.min_free_gb must exit 25:\n{}",
        render(&out)
    );
}

#[test]
#[ignore = "needs BITCOIND_EXE and Docker"]
fn scenario_4d_chain_changed_between_dump_and_p3() {
    let h = Harness::new();
    build_utxo_set(&h.node);
    assert_eq!(code(&h.run(&["run"])), EXIT_OK);
    let before = h.pg.count("SELECT count(*)::bigint FROM utxoset.utxos");
    let before_height: i32 =
        h.pg.one("SELECT block_height FROM utxoset.snapshot_info")
            .get("block_height");

    // A deterministic version of the same check: the sidecar claims a base
    // hash that the chain does not have at that height, which is exactly what
    // a reorg between P2 and P3 looks like to P3.
    let (dump, sidecar) = make_dump(&h, "tampered");
    let mut sc: Value = serde_json::from_str(&std::fs::read_to_string(&sidecar).unwrap()).unwrap();
    sc["base_hash"] = json!("00".repeat(32));
    std::fs::write(&sidecar, serde_json::to_string_pretty(&sc).unwrap()).unwrap();
    let out = h.run(&["load", "--file", dump.to_str().unwrap()]);
    assert_eq!(
        code(&out),
        EXIT_CHAIN_CHANGED,
        "a base hash the chain does not have must exit 31:\n{}",
        render(&out)
    );
    assert_live_unchanged(&h, before, before_height);

    // And now for real: invalidate the tip and mine a different block at the
    // same height, so the dump's base hash no longer exists.
    let (dump, _sc) = make_dump(&h, "reorg");
    let tip = h.node.call("getbestblockhash", vec![]);
    h.node.call("invalidateblock", vec![tip]);
    mine(&h.node, 1);
    let out = h.run(&["load", "--file", dump.to_str().unwrap()]);
    assert_eq!(
        code(&out),
        EXIT_CHAIN_CHANGED,
        "a reorg between P2 and P3 must exit 31:\n{}",
        render(&out)
    );
    assert_live_unchanged(&h, before, before_height);
}

#[test]
#[ignore = "needs BITCOIND_EXE and Docker"]
fn scenario_4e_reader_released_within_the_wait_time() {
    let h = Harness::new();
    build_utxo_set(&h.node);
    assert_eq!(code(&h.run(&["run"])), EXIT_OK);

    // Hold a read lock on utxoset.utxos, then release it after a few seconds.
    let cs = h.pg.conn_string();
    let holder = std::thread::spawn(move || {
        rt().block_on(async move {
            let (client, connection) = tokio_postgres::connect(&cs, tokio_postgres::NoTls)
                .await
                .expect("connect");
            let task = tokio::spawn(async move {
                let _ = connection.await;
            });
            client.batch_execute("BEGIN").await.unwrap();
            client
                .query("SELECT count(*) FROM utxoset.utxos", &[])
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_secs(12)).await;
            client.batch_execute("COMMIT").await.unwrap();
            drop(client);
            task.abort();
        })
    });
    std::thread::sleep(Duration::from_secs(1));

    let out = h.run(&["run"]);
    holder.join().expect("the reader thread");
    assert_eq!(
        code(&out),
        EXIT_OK,
        "the swap should retry until the reader releases the table:\n{}",
        render(&out)
    );
    assert_table_matches_node(&h);
}

#[test]
#[ignore = "needs BITCOIND_EXE and Docker"]
fn scenario_4f_reader_never_releases_then_swap_finishes_the_job() {
    let h = Harness::new();
    build_utxo_set(&h.node);
    assert_eq!(code(&h.run(&["run"])), EXIT_OK);
    let before = h.pg.count("SELECT count(*)::bigint FROM utxoset.utxos");
    let before_height: i32 =
        h.pg.one("SELECT block_height FROM utxoset.snapshot_info")
            .get("block_height");

    mine(&h.node, 2);

    // A reader that holds the table for longer than swap_max_wait_minutes.
    let cs = h.pg.conn_string();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        rt().block_on(async move {
            let (client, connection) = tokio_postgres::connect(&cs, tokio_postgres::NoTls)
                .await
                .expect("connect");
            let task = tokio::spawn(async move {
                let _ = connection.await;
            });
            client.batch_execute("BEGIN").await.unwrap();
            client
                .query("SELECT count(*) FROM utxoset.utxos", &[])
                .await
                .unwrap();
            let _ = tokio::task::spawn_blocking(move || release_rx.recv()).await;
            client.batch_execute("COMMIT").await.unwrap();
            drop(client);
            task.abort();
        })
    });
    std::thread::sleep(Duration::from_secs(1));

    // swap_max_wait_minutes is 1 in the test config.
    let out = h.run(&["run"]);
    assert_eq!(
        code(&out),
        EXIT_SWAP_GAVE_UP,
        "the swap must give up with exit 60:\n{}",
        render(&out)
    );
    assert_live_unchanged(&h, before, before_height);
    // The staging table and its sidecar are kept.
    assert_eq!(
        h.pg.count(
            "SELECT count(*)::bigint FROM pg_class c \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = 'utxoset_staging' AND c.relname = 'utxos'"
        ),
        1,
        "the staging table must be kept for `swap`"
    );
    let left = h.dump_files();
    assert!(
        left.iter().any(|p| p
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.ends_with(".json"))
            .unwrap_or(false)),
        "the sidecar must be kept: {:?}",
        left
    );

    // Release the reader, then finish the job.
    release_tx.send(()).ok();
    holder.join().expect("the reader thread");
    let out = h.run(&["swap"]);
    assert_eq!(
        code(&out),
        EXIT_OK,
        "`swap` must finish the job:\n{}",
        render(&out)
    );
    assert_table_matches_node(&h);
}

#[test]
#[ignore = "needs BITCOIND_EXE and Docker"]
fn scenario_4g_second_run_hits_the_lock() {
    let h = Harness::new();
    build_utxo_set(&h.node);

    let first = h.spawn(&["run"]);
    // Give the first run time to take the lock.
    std::thread::sleep(Duration::from_millis(1500));
    let second = h.run(&["run"]);
    let first_out = first.wait_with_output().expect("first run");

    assert_eq!(
        code(&second),
        EXIT_ALREADY_RUNNING,
        "a second run must exit 11:\n{}",
        render(&second)
    );
    assert_eq!(
        first_out.status.code(),
        Some(EXIT_OK),
        "the first run must still succeed:\n{}",
        render(&first_out)
    );
}

#[test]
#[ignore = "needs BITCOIND_EXE and Docker"]
fn scenario_4h_not_synced_skips_with_exit_10() {
    let h = Harness::new();
    build_utxo_set(&h.node);

    // A fresh regtest node is out of initial block download once blocks are
    // mined, so simulate "not synced" by pointing the program at a node whose
    // headers are ahead: invalidate the tip so blocks < headers.
    let tip = h.node.call("getbestblockhash", vec![]);
    h.node.call("invalidateblock", vec![tip]);

    let info = h.node.call("getblockchaininfo", vec![]);
    let blocks = info["blocks"].as_u64().unwrap();
    let headers = info["headers"].as_u64().unwrap();
    if blocks == headers && !info["initialblockdownload"].as_bool().unwrap() {
        // The node still reports itself synced; nothing to assert here.
        eprintln!("note: the node reports itself synced after invalidateblock; skipping");
        return;
    }

    let out = h.run_with_env(&["run"], &[("UTXOSET_BITCOIND_SYNC_WAIT_MINUTES", "0")]);
    assert_eq!(
        code(&out),
        EXIT_NOT_SYNCED,
        "an unsynced node must exit 10:\n{}",
        render(&out)
    );
}

#[test]
#[ignore = "needs BITCOIND_EXE and Docker"]
fn scenario_4i_wrong_network_is_refused() {
    let h = Harness::new();
    build_utxo_set(&h.node);
    let out = h.run_with_env(&["run"], &[("UTXOSET_BITCOIND_NETWORK", "main")]);
    assert_eq!(
        code(&out),
        EXIT_WRONG_NETWORK,
        "a network mismatch must exit 22:\n{}",
        render(&out)
    );
}

// ---------------------------------------------------------------------------
// Helpers for the failure scenarios
// ---------------------------------------------------------------------------

/// Ask bitcoind for a dump and write a sidecar for it, as P2 would.
fn make_dump(h: &Harness, label: &str) -> (PathBuf, PathBuf) {
    let dump = h.dump_dir().join(format!("utxo-{}.dat", label));
    let sidecar = h.dump_dir().join(format!("utxo-{}.json", label));
    let _ = std::fs::remove_file(&dump);
    let _ = std::fs::remove_file(&sidecar);

    let result = h.node.call(
        "dumptxoutset",
        vec![json!(dump.to_string_lossy()), json!("latest")],
    );
    let netinfo = h.node.call("getnetworkinfo", vec![]);

    let sc = json!({
        "dump_file": dump.to_string_lossy(),
        "snapshot_taken_at": "2026-12-13T03:00:00Z",
        "network": "regtest",
        "bitcoind_version": netinfo["subversion"],
        "coins_written": result["coins_written"],
        "base_height": result["base_height"],
        "base_hash": result["base_hash"],
        "txoutset_hash": result["txoutset_hash"],
        "nchaintx": result["nchaintx"],
        "stage": "dumped",
    });
    let mut f = std::fs::File::create(&sidecar).unwrap();
    f.write_all(serde_json::to_string_pretty(&sc).unwrap().as_bytes())
        .unwrap();
    f.sync_all().unwrap();
    (dump, sidecar)
}

/// The live table and `snapshot_info` must be untouched by a failed run.
fn assert_live_unchanged(h: &Harness, rows: i64, height: i32) {
    assert_eq!(
        h.pg.count("SELECT count(*)::bigint FROM utxoset.utxos"),
        rows,
        "the live table changed after a failure"
    );
    let si: i32 =
        h.pg.one("SELECT block_height FROM utxoset.snapshot_info")
            .get("block_height");
    assert_eq!(si, height, "snapshot_info changed after a failure");
}

// ---------------------------------------------------------------------------
// Acceptance criteria (SPEC §15.4)
// ---------------------------------------------------------------------------

#[test]
#[ignore = "needs BITCOIND_EXE and Docker"]
fn acceptance_reader_role_is_read_only_and_cannot_see_staging() {
    let h = Harness::new();
    build_utxo_set(&h.node);
    assert_eq!(code(&h.run(&["run"])), EXIT_OK);

    let reader = format!(
        "host=127.0.0.1 port={} user=utxoset_reader dbname=utxoset",
        h.pg.host_port
    );

    // It can read both tables without a password.
    let rows = sql_as(&reader, "SELECT count(*) FROM utxoset.utxos").expect("reader can select");
    assert_eq!(rows.len(), 1);
    sql_as(&reader, "SELECT count(*) FROM utxoset.snapshot_info")
        .expect("reader can read snapshot_info");

    // It cannot write.
    assert!(
        sql_as(&reader, "DELETE FROM utxoset.utxos").is_err(),
        "the reader must not be able to write"
    );
    assert!(
        sql_as(&reader, "CREATE TABLE utxoset.nope (x int)").is_err(),
        "the reader must not be able to create tables"
    );

    // It cannot see utxoset_staging.
    assert!(
        sql_as(&reader, "SELECT 1 FROM utxoset_staging.utxos").is_err(),
        "the reader must not be able to read utxoset_staging"
    );

    // utxoset_writer and postgres are reachable in the test hba (production
    // has no host lines for them at all; SPEC §6.3).
    let writer = format!(
        "host=127.0.0.1 port={} user=utxoset_writer dbname=utxoset",
        h.pg.host_port
    );
    sql_as(&writer, "SELECT 1").expect("the writer is trusted over TCP in the test hba");
}

fn sql_as(conn: &str, query: &str) -> Result<Vec<tokio_postgres::Row>, String> {
    let cs = conn.to_string();
    let q = query.to_string();
    rt().block_on(async move {
        let (client, connection) = tokio_postgres::connect(&cs, tokio_postgres::NoTls)
            .await
            .map_err(|e| e.to_string())?;
        let task = tokio::spawn(async move {
            let _ = connection.await;
        });
        let rows = client
            .query(q.as_str(), &[])
            .await
            .map_err(|e| e.to_string());
        drop(client);
        task.abort();
        rows
    })
}
