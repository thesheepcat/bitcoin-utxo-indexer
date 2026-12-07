# utxoset-snapshot

Once a week, take a full snapshot of the Bitcoin UTXO set from a running,
pruned Bitcoin Core node and load it into PostgreSQL, replacing the previous
snapshot atomically.

One table, one row per unspent output — roughly 164 million rows and about
20 GB as of late 2026. Clients read it over plain TCP with no password.

> Sizes and timings throughout this file are **estimates**. Nothing here has
> been measured on a real mainnet run yet; record the real numbers after the
> first one.

---

## Contents

- [What it does](#what-it-does)
- [Architecture](#architecture)
- [The database](#the-database)
- [Querying the data](#querying-the-data)
- [Where everything lives](#where-everything-lives)
- [Requirements](#requirements)
- [Installation](#installation)
- [Configuration](#configuration)
- [Commands](#commands)
- [Scheduling](#scheduling)
- [Exit codes](#exit-codes)
- [Logs](#logs)
- [Troubleshooting](#troubleshooting)
- [Building and testing](#building-and-testing)

---

## What it does

Every week, at a day and time you choose (UTC), the program:

1. asks the running node for a dump of its UTXO set (`dumptxoutset … latest`);
2. decodes the dump and loads it into a staging table in PostgreSQL;
3. indexes and checks the new table;
4. swaps it in inside one transaction, completely replacing the old snapshot;
5. records what it did in a one-row table;
6. deletes the dump file.

The node is never stopped and its database is never read directly. Readers see
either the whole old snapshot or the whole new one, never a mixture — the swap
only moves metadata, so it takes milliseconds.

For every unspent output it stores the transaction id, the output index, the
block height and time it was created, the amount, whether it came from a
coinbase, and the full scriptPubKey.


---

## Architecture

```
┌───────────────────────────┐   RPC over HTTP, Basic auth, 127.0.0.1:8332
│ bitcoind (pruned)         │◄──────────────────────────────────────────────┐
│ systemd: bitcoind.service │                                               │
│ config: bitcoin.conf      │                                               │
│ writes utxo-<ts>.dat      │                                               │
└─────────────┬─────────────┘                                               │
              │ dump file, same machine                                     │
              ▼                                                             │
┌────────────────────────────────────────────────────────────────────────┐  │
│ utxoset-snapshot                                                       │──┘
│ systemd: utxoset-snapshot.service + .timer                             │
│                                                                        │
│ P1 pre-checks → P2 dump → P3 block dates (in memory)                   │
│ → P4 decode (parallel) → P5 binary COPY → P6 indexes + checks          │
│ → P7 swap (one transaction) → P8 clean-up                              │
└────────────────────────────┬───────────────────────────────────────────┘
                             │ Unix socket, role utxoset_writer, no password
                             ▼
┌────────────────────────────────────────────────────────────────────────┐
│ PostgreSQL 18 (Docker Compose, container utxoset-postgres)             │
│ database utxoset                                                       │
│   schema utxoset:          utxos, snapshot_info                        │
│                            readable by utxoset_reader, from anywhere   │
│   schema utxoset_staging:  utxos while loading (private)               │
└────────────────────────────────────────────────────────────────────────┘
```

### The eight phases

| | What happens | Typical time |
|---|---|---|
| **P1** | Pre-checks: lock, config, logging, node reachable, right network, node synced, database reachable and initialised, leftovers removed, dump folder usable, disk space. Nothing is changed if any check fails. | seconds |
| **P2** | `dumptxoutset <path> latest`. Core hashes the whole UTXO set, then writes `<path>.incomplete` and renames it. Progress is logged every minute. | 10–20 min |
| **P3** | Fetch every block header's timestamp, heights 0 to the dump's base height, in batches of 1000. Kept in memory (~4 MB), never stored. Catches a reorg during the run. | a few min |
| **P4+P5** | One reader thread parses the dump, N worker threads decompress and encode rows, one writer feeds a binary `COPY … FREEZE` — all inside one transaction, so the create and the load skip the WAL. | 5–15 min |
| **P6** | Build both indexes, `ANALYZE`, then check the row count, the supply limit, and a random sample of rows against `gettxout`. | 10–15 min |
| **P7** | One transaction: drop the old table, move the staging table into `utxoset`, update `snapshot_info`. Retries for up to 10 minutes if clients hold the old table. Never terminates a client session. | ms |
| **P8** | Delete the dump and its sidecar file. | — |

Total: roughly 30–60 minutes per run on an NVMe SSD. Peak extra disk use is the
dump (~10 GB) plus the new table and its indexes (~25 GB) alongside the live
copy.

### Authentication

| Who | Connects to | How |
|---|---|---|
| The job | bitcoind | an RPC user and password set in `bitcoin.conf`. Three variants are supported — see below. |
| The job (`utxoset_writer`) and `init-db` (`postgres`) | PostgreSQL | a Unix socket in a folder only `root` and the `bitcoin` group can enter — no password |
| External clients (`utxoset_reader`) | PostgreSQL, port 5432 | no password, from anywhere; read-only, 20 connections, 10 minutes per query |

`utxoset_writer` and `postgres` have no `host` lines in `pg_hba.conf` at all, so
they cannot log in over the network under any circumstances.

**Accepted risk:** anyone who finds port 5432 can read the data — which is
public blockchain data — and can use up the 20 reader connections and some CPU.

#### Three ways to authenticate to bitcoind

All three are supported. The choice is made in `bitcoin.conf`; `config.toml`
only needs to know whether credentials are involved at all.

| | `bitcoin.conf` | `config.toml` | Secrets on disk | `bitcoin-cli` with no arguments |
|---|---|---|---|---|
| **1. User + password** *(standard)* | `rpcuser=` + `rpcpassword=` | `auth = "userpass"` + `rpc_password` | the password, in those 2 files | yes — `bitcoin-cli` reads the same `bitcoin.conf` |
| **2. Hashed** | `rpcauth=<user>:<salt>$<hash>` | `auth = "userpass"` + `rpc_password` | password in `config.toml`, hash in `bitcoin.conf` | yes |
| **3. Cookie** | nothing | `auth = "cookie"` | none | yes |

Options 1 and 2 use the **same** `config.toml`. The job sends HTTP Basic
`user:password` either way and cannot tell which bitcoind is using — the only
difference is how bitcoind stores the credential. So switching between them
means editing `bitcoin.conf` and restarting the node; nothing here changes.

**Why option 1 is the default here.** Nothing sensitive is reachable over this
node's RPC: it is pruned and has no wallet, so an attacker with RPC access gets
public chain data, `dumptxoutset` and `stop`. The salted hash in option 2
protects against `bitcoin.conf` being read by something that shouldn't be able
to authenticate — which matters on a node holding coins, and much less here.

**What option 1 costs you.** Only one thing: the password sits in cleartext in
both config files instead of one. `rpcpassword=` does make bitcoind write **no cookie
file at all**, but that costs you nothing in practice — `bitcoin-cli` reads the
same `bitcoin.conf` and picks the credentials up by itself, so this still works
with no arguments:

```bash
# No -rpcuser/-rpcpassword needed: bitcoin-cli reads the credentials out of
# /var/lib/bitcoind/bitcoin.conf, the same file bitcoind read them from.
sudo -u bitcoin bitcoin-cli -datadir=/var/lib/bitcoind getblockchaininfo
```

**What option 2 buys you**, then, is narrower than it first looks: `bitcoin.conf`
holds only a verifier, so the file can be read, copied into a backup or pasted
into a support thread without leaking anything that grants RPC access. The
cleartext then exists in exactly one file. Worth it if that file travels;
otherwise option 1 is simpler for the same result.

**Option 3 needs no credentials anywhere**, because the job runs as the same
`bitcoin` user as bitcoind and can simply read the cookie. It is the least
moving parts; what it gives up is the ability to point the job at a node it
does not share a Unix user with.

#### Keeping the password contained

The password lives in exactly two places, and they mirror each other:
`rpcpassword=` in `bitcoin.conf`, and `rpc_password` in `config.toml`. Both are
mode `0640` and readable only by the `bitcoin` group.

- **It cannot be logged.** `rpc_password` has its own type whose `Debug` and
  `Display` both print `<redacted>`, so the start-up line that dumps the whole
  configuration prints `rpc_password=<redacted>`. That is enforced by the type,
  not by remembering to exclude a field, and a unit test asserts it over the
  entire config struct.
- **`rpc_url` is refused if it embeds credentials** (`http://user:pass@…`),
  because that field is logged verbatim.
- **It is read fresh on every command**, so changing it needs no restart of the
  job — only of bitcoind, to pick up the new `bitcoin.conf`.

---

## The database

### `utxoset.utxos` — one row per unspent output

```sql
CREATE TABLE utxoset.utxos (
  value_sats     bigint       NOT NULL,  -- amount in satoshis
  created_at     timestamptz  NOT NULL,  -- header time of the block at `height`
  height         integer      NOT NULL,  -- block that created the output
  vout           integer      NOT NULL,  -- output index
  coinbase       boolean      NOT NULL,  -- created by a coinbase transaction
  txid           bytea        NOT NULL,  -- 32 bytes, explorer (display) order
  script_pubkey  bytea        NOT NULL   -- full, decompressed scriptPubKey
);

CREATE INDEX utxos_created_at_idx    ON utxoset.utxos (created_at);
CREATE INDEX utxos_script_pubkey_idx ON utxoset.utxos USING hash (script_pubkey);
```

No primary key and no other indexes. The scriptPubKey index is a **hash**
index rather than a B-tree, because the UTXO set contains a script of 9 923
bytes and an index tuple cannot exceed 8 191 — see
[Troubleshooting](#troubleshooting) for the full reason. It serves exact `=`
lookups, which is all an address query needs. `txid` is stored in **display order** —
the order explorers show and `gettxout` expects — so `encode(txid, 'hex')`
gives you the familiar id directly.

### `utxoset.snapshot_info` — exactly one row

| Column | Meaning |
|---|---|
| `snapshot_taken_at` | UTC time just before `dumptxoutset` was called |
| `block_height`, `block_hash` | the tip the snapshot describes |
| `block_time` | header timestamp of that block |
| `utxo_count`, `total_sats` | what was loaded |
| `load_finished_at` | when the data went live (the swap commit) |
| `bitcoind_version` | e.g. `/Satoshi:32.1.0/` |

Always read `snapshot_info` to find out how old the data is.

### `utxoset_staging.utxos`

Exists only while a run is loading, or after a swap that gave up. Not readable
by `utxoset_reader`.

---

## Querying the data

Connect as `utxoset_reader` with no password:

```bash
# No password: pg_hba.conf trusts this role, and the role can only read.
# Replace your-server with the host; from the server itself you can use the
# socket instead: host=/var/lib/utxoset/pg-socket
psql "host=your-server port=5432 dbname=utxoset user=utxoset_reader"
```

```sql
SELECT * FROM utxoset.snapshot_info;

SELECT count(*), sum(value_sats) FROM utxoset.utxos;

-- Outputs created in a given week (uses utxos_created_at_idx)
SELECT count(*) FROM utxoset.utxos
WHERE created_at >= '2026-01-01' AND created_at < '2026-01-08';
```

### Looking up an address

The database does not know what an address is. Convert the address to its
scriptPubKey on your side, then query that — the lookup uses
`utxos_script_pubkey_idx` and is fast.

| Address | Decode to get | scriptPubKey |
|---|---|---|
| `1…` (P2PKH) | base58check → 20-byte hash | `76a914` + hash + `88ac` |
| `3…` (P2SH) | base58check → 20-byte hash | `a914` + hash + `87` |
| `bc1q…` (P2WPKH) | bech32 → 20-byte program | `0014` + program |
| `bc1q…` (P2WSH) | bech32 → 32-byte program | `0020` + program |
| `bc1p…` (P2TR) | bech32m → 32-byte program | `5120` + program |

For example, `1A1zP1eP5QGefi2DMPTfTL5SLmv7DivfNa` decodes to the hash160
`62e907b15cbf27d5425399ebf6f0fb50ebb88f18`, so the query is:

```sql
SELECT encode(txid, 'hex') AS txid, vout, value_sats, height
FROM utxoset.utxos
WHERE script_pubkey = '\x76a91462e907b15cbf27d5425399ebf6f0fb50ebb88f1888ac'::bytea;
```

(That one is the genesis block's coinbase output, which Bitcoin Core never puts
in the UTXO set, so it returns no rows — it is here to show the conversion, not
as a sample result.)

Any Bitcoin library will do the decoding for you. Verify with `EXPLAIN` that
your query uses `utxos_script_pubkey_idx` — it only does so for an exact `=`
match on the whole column. Being a hash index, it supports nothing else: no
ranges, no `ORDER BY`, and no prefix match, so you cannot use it to ask for
every script beginning with `0014`. Classifying output types scans the whole
table anyway, where no index would help.

### Script types

Also not stored. Derive it from the first bytes of `script_pubkey`:

```sql
SELECT
  CASE
    WHEN get_byte(script_pubkey, 0) = 0  AND length(script_pubkey) = 22 THEN 'p2wpkh'
    WHEN get_byte(script_pubkey, 0) = 0  AND length(script_pubkey) = 34 THEN 'p2wsh'
    WHEN get_byte(script_pubkey, 0) = 81 AND length(script_pubkey) = 34 THEN 'p2tr'
    WHEN get_byte(script_pubkey, 0) = 118 THEN 'p2pkh'
    WHEN get_byte(script_pubkey, 0) = 169 THEN 'p2sh'
    ELSE 'other'
  END AS kind,
  count(*)
FROM utxoset.utxos GROUP BY 1 ORDER BY 2 DESC;
```

That is a full scan of the table — minutes, not milliseconds. It is a rough
classification, not Bitcoin Core's `Solver()`; if you need exact types, do it
in your client.

---

## Where everything lives

Three components, three groups of files. The one thing worth memorising is in
the last table: there are exactly **two** secrets in the whole system, and only
one of them exists in two places.

### Bitcoin node

| What | Where | Owner / mode |
|---|---|---|
| `bitcoind` binary | `/usr/local/bin/bitcoind` | `root:root` 0755 |
| `bitcoin-cli` binary | `/usr/local/bin/bitcoin-cli` | `root:root` 0755 |
| Data directory | `/var/lib/bitcoind` | `bitcoin:bitcoin` 0750 |
| **Config + RPC password** | `/var/lib/bitcoind/bitcoin.conf` | `bitcoin:bitcoin` 0640 |
| Block files (pruned) | `/var/lib/bitcoind/blocks/` | `bitcoin:bitcoin` |
| UTXO database | `/var/lib/bitcoind/chainstate/` | `bitcoin:bitcoin` |
| The node's own log | `/var/lib/bitcoind/debug.log` | `bitcoin:bitcoin` |
| Cookie file | `/var/lib/bitcoind/.cookie` | `bitcoin:bitcoin` 0600 |
| systemd unit | `/etc/systemd/system/bitcoind.service` | `root:root` 0644 |

`bitcoin.conf` holds `prune=550`, `rpcuser=` and `rpcpassword=`. Only `-datadir`
is on the command line, because Core looks for the config file *inside* the data
directory — which is also why that one option cannot move into the file. The
cookie file **does not exist** while `rpcpassword=` is set; that is expected, and
`bitcoin-cli` does not need it.

### Database

| What | Where | Owner / mode |
|---|---|---|
| Compose project | `/opt/utxoset-snapshot/compose.yaml` | `root:root` 0644 |
| Client auth rules | `/opt/utxoset-snapshot/pg_hba.conf` | `root:root` 0644 |
| **Superuser password** | `/etc/utxoset-snapshot/db.env` | `root:root` 0600 |
| Socket directory | `/var/lib/utxoset/pg-socket` | `999:bitcoin` 0750 |
| The socket itself | `/var/lib/utxoset/pg-socket/.s.PGSQL.5432` | created by the container |
| Table data | Docker volume `utxoset_utxoset-pgdata` | under `/var/lib/docker/volumes/` |
| Container | `utxoset-postgres` | — |
| Network port | `5432`, all interfaces | — |

UID 999 is the `postgres` user inside the official image. The **0750 on the
socket directory is the entire access control on write access**, because
`pg_hba.conf` asks for no password from anyone — see
[Querying the data](#querying-the-data) for what the network port exposes.
`db.env` holds a password the image demands at first initialisation and nothing
uses afterwards. `docker volume ls` prints the volume's exact name;
`data_fs_path = "/var/lib"` in `config.toml` is the free-space probe for it.

### utxoset-snapshot (the job)

| What | Where | Owner / mode |
|---|---|---|
| Binary | `/usr/local/bin/utxoset-snapshot` | `root:root` 0755 |
| **Config + RPC password** | `/etc/utxoset-snapshot/config.toml` | `root:bitcoin` 0640 |
| Dump files | `/var/lib/bitcoind/utxo-dumps/utxo-<ts>.dat` | `bitcoin:bitcoin` 0750 dir |
| Dump sidecars | `/var/lib/bitcoind/utxo-dumps/utxo-<ts>.json` | `bitcoin:bitcoin` |
| Run lock | `/var/lib/bitcoind/utxo-dumps/.utxoset-snapshot.lock` | `bitcoin:bitcoin` |
| Per-run logs | `/var/log/utxoset-snapshot/run-<ts>.log` | `bitcoin:bitcoin` 0750 |
| Journal | `journalctl -u utxoset-snapshot` | — |
| systemd service | `/etc/systemd/system/utxoset-snapshot.service` | `root:root` 0644 |
| systemd timer | `/etc/systemd/system/utxoset-snapshot.timer` | `root:root` 0644 |

`<ts>` is `YYYYMMDDTHHMMSSZ`. The dumps sit under the *node's* data directory
rather than the job's, because **bitcoind** is the process that writes them and
the job only reads them. The lock makes a second concurrent run exit 11. Old
logs are pruned to `keep_runs`. The `.timer` is generated by `install-timer`
from `[schedule]`; the `.service` deliberately has no `[Install]` section, so it
can only be started by the timer or by hand.

### The secrets, and where they are not

| Secret | Lives in | Must match | Used by |
|---|---|---|---|
| RPC password | `/var/lib/bitcoind/bitcoin.conf` (`rpcpassword=`) **and** `/etc/utxoset-snapshot/config.toml` (`rpc_password`) | each other, exactly | every RPC call. Logged only as `<redacted>` |
| `POSTGRES_PASSWORD` | `/etc/utxoset-snapshot/db.env` | nothing | the image, once, at first initialisation |

There is no third password. The database roles authenticate with `trust`, so
`utxoset_writer` and `utxoset_reader` have none — file permissions and
`pg_hba.conf` do that job instead.

The RPC password is the only value that exists in two files, which makes it the
only one that can disagree with itself. Every `exit 21 / HTTP 401` traces back
to those two lines differing.

---

## Requirements

### Hardware

| | |
|---|---|
| Disk | **150 GB** or more: OS, pruned node (~15 GB), two copies of the table and its indexes during a run (~25 GB each), the dump (~10 GB, temporary), margin. SSD strongly recommended. |
| RAM | 8 GB minimum, **16 GB recommended**. |
| CPU | Any modern multi-core CPU; decoding and index builds use several cores. |

### Software

- Linux with systemd (x86_64 or arm64)
- Bitcoin Core **32.1** — `bitcoind` and `bitcoin-cli` in `/usr/local/bin`,
  release signatures verified. The decoder reads UTXO dump **format version 2**
  and checks the version, the network magic and the base block hash in the
  file's header; a future Core release that changes the format will fail the
  run with exit 40 rather than load anything wrong.
- Docker Engine with the Compose plugin
- `openssl`, to generate one throwaway password at install time
- A Rust stable toolchain, on the build machine only

---

## Installation

Do these in order. Everything in `deploy/` is a template to copy.

### 1. User and folders

```bash
# A system account with no login shell and no password. It owns the node's
# data directory, runs bitcoind, and runs this job. Nothing logs in as it.
sudo useradd --system --home-dir /var/lib/bitcoind --shell /usr/sbin/nologin bitcoin

# `install -d` creates the directory AND sets owner and mode in one step, so
# the permissions are never briefly wrong. On a directory that already exists
# it only resets owner and mode — it never touches the contents.
sudo install -d -o bitcoin -g bitcoin -m 0750 /var/lib/bitcoind             # the node's data directory
sudo install -d -o bitcoin -g bitcoin -m 0750 /var/lib/bitcoind/utxo-dumps  # dumps, sidecars and the run lock
sudo install -d -o bitcoin -g bitcoin -m 0750 /var/log/utxoset-snapshot     # one log file per run
sudo install -d -o root    -g bitcoin -m 0750 /etc/utxoset-snapshot         # config: root writes, bitcoin reads
sudo install -d -o root    -g root    -m 0755 /opt/utxoset-snapshot         # the database's compose project
```

Those five directories are everything that has to exist before anything is
installed into them. The remaining paths are created by later steps; for the
whole map — binaries, config files, chain data, dumps, logs, and which two
files hold a password — see
[Where everything lives](#where-everything-lives).

### 2. Bitcoin Core

Install the 32.1 binaries. Everything except the data directory is configured
in `bitcoin.conf`; the unit only says where that directory is, because Core
looks for the file *inside* it.

**Pick a password first.** Any strong random string; the same value goes in two
places, `rpcpassword=` here and `rpc_password` in `config.toml` in step 4:

```bash
# Prints one strong random password. Keep it to hand: the same value is needed
# twice, here and in step 4, and it is not recoverable once the terminal is gone.
openssl rand -base64 32
```

```bash
# The template goes INSIDE the data directory: Core looks for bitcoin.conf
# under -datadir and nowhere else, so /etc is the wrong place for it.
sudo cp deploy/bitcoin.conf.example /var/lib/bitcoind/bitcoin.conf
# bitcoind runs as `bitcoin`, so `bitcoin` must be able to read the file.
sudo chown bitcoin:bitcoin /var/lib/bitcoind/bitcoin.conf
# 0640, because the file holds a cleartext password: owner reads and writes,
# group reads, everyone else is shut out.
sudo chmod 0640 /var/lib/bitcoind/bitcoin.conf
# Set rpcpassword= to the password printed above. Leave prune=550 alone.
sudo $EDITOR /var/lib/bitcoind/bitcoin.conf

# The unit passes only -datadir, so every other setting stays in bitcoin.conf.
sudo cp deploy/bitcoind.service /etc/systemd/system/
# Always needed after adding or editing a unit file: systemd re-reads them.
sudo systemctl daemon-reload
# `enable` starts it on every boot; `--now` also starts it this minute.
sudo systemctl enable --now bitcoind
```

`/var/lib/bitcoind/bitcoin.conf` holds:

| Setting | Why |
|---|---|
| `prune=550` | **Keep this line forever.** Once a node has pruned, it refuses to start without a prune setting, because going back to a full node means downloading the whole chain again. Losing it is the easiest way to break the node — and now that it lives in a file rather than on the command line, that is easier to do by accident. |
| `txindex=0` | Not needed, and incompatible with pruning anyway. |
| `rpcuser=utxoset` + `rpcpassword=…` | The job's credentials. The same password goes in `rpc_password` in `config.toml`, step 4. |
| `dbcache=4000` | Commented out by default. Uncomment for a first sync — it holds ~4 GB of RAM and makes every shutdown slow. |

The template also carries the two alternatives, commented out: `rpcauth=` for a
hashed credential, and cookie-only. See
[Three ways to authenticate](#three-ways-to-authenticate-to-bitcoind) for which
to pick; swapping later means editing this file and restarting bitcoind, plus at
most one line of `config.toml`.

<details>
<summary><strong>If you want the hashed <code>rpcauth=</code> credential instead</strong></summary>

Core generates it with `share/rpcauth/rpcauth.py`, which the **binary** release
does not ship. This computes the identical value, checked against Core 32.1's
script (16-byte hex salt, HMAC-SHA-256 keyed with the salt string):

```bash
# Reads nothing and writes nothing: it only prints the two halves of the
# credential, which you then paste into two different files by hand.
python3 - <<'EOF'
import hmac                                      # the HMAC-SHA-256 Core uses
from secrets import token_hex, token_urlsafe     # a CSPRNG, not `random`
user = "utxoset"                 # must equal rpc_user in config.toml
password = token_urlsafe(32)     # generated here; Core never stores it
salt = token_hex(16)             # 16 random bytes as 32 hex characters
# Keyed with the salt STRING, not its decoded bytes. That is the detail most
# reimplementations get wrong, and it produces a line bitcoind silently rejects.
digest = hmac.new(salt.encode(), password.encode(), "sha256").hexdigest()
print(f"rpcauth={user}:{salt}${digest}")   # this whole line goes in bitcoin.conf
print(f"password: {password}")             # this value goes in config.toml
EOF
```

Put the `rpcauth=` line in `bitcoin.conf` *instead of* `rpcuser`/`rpcpassword`,
and the password in `rpc_password`. `config.toml` is otherwise unchanged —
`auth = "userpass"` covers both. A `$` in the value is literal in
`bitcoin.conf`; it would have needed `$$` escaping in a systemd unit, which is
one reason the config file is the better home for it.

</details>

Options on the command line would *override* the file, so keep `ExecStart`
minimal. The RPC interface listens on `127.0.0.1` by default, which is what the
job needs; adding `rpcbind`/`rpcallowip` is only for a job on another host, and
Core's RPC has no TLS.

Wait for the initial sync. `bitcoin-cli` reads the same `bitcoin.conf`, so it
authenticates itself with no extra arguments:

```bash
# Watch "blocks" climb towards "headers". The node is ready for this job when
# "initialblockdownload" turns false. Read-only and safe to repeat as often
# as you like, including while the initial sync is running.
sudo -u bitcoin bitcoin-cli -datadir=/var/lib/bitcoind getblockchaininfo
```

When `"initialblockdownload": false`, comment `dbcache` back out in
`bitcoin.conf` and `systemctl restart bitcoind`. No `daemon-reload` is needed —
nothing in the unit changed.

*Moving an existing node:* run `bitcoin-cli stop`, wait for it to exit fully,
merge these settings into the node's existing `bitcoin.conf`, point `-datadir`
at the existing folder, then enable the unit.

### 3. PostgreSQL

```bash
# One throwaway password: the official image refuses to initialise without one,
# and nothing ever uses it afterwards, because pg_hba.conf never asks for one.
# Created empty and root-only first, so the secret is never written into a
# world-readable file even for an instant.
sudo install -m 0600 -o root -g root /dev/null /etc/utxoset-snapshot/db.env
# `sudo tee` is what lets a redirect write to a root-owned file; >/dev/null
# keeps tee from echoing the password back to your terminal.
echo "POSTGRES_PASSWORD=$(openssl rand -hex 32)" | sudo tee /etc/utxoset-snapshot/db.env >/dev/null

# The Unix socket directory, shared between the container and the job.
sudo mkdir -p /var/lib/utxoset/pg-socket
# 999 is the postgres user INSIDE the official image, which is what has to
# write the socket; group `bitcoin` is what lets the job connect to it.
sudo chown 999:bitcoin /var/lib/utxoset/pg-socket
# 0750 is the entire protection on the database: no password is ever asked
# for, so anyone who can reach this directory can read every row.
sudo chmod 0750 /var/lib/utxoset/pg-socket

# The compose project lives outside the data directory, because it belongs to
# the database rather than to the node.
sudo mkdir -p /opt/utxoset-snapshot
# These two files are all the database needs: compose.yaml defines the
# container and its tuning, pg_hba.conf says who may connect without a password.
sudo cp deploy/compose.yaml deploy/pg_hba.conf /opt/utxoset-snapshot/
cd /opt/utxoset-snapshot      # `docker compose` reads compose.yaml from the CWD
sudo docker compose up -d     # pulls the PostgreSQL 18 image and starts it detached
sudo docker compose ps        # repeat until it says "healthy"; step 5 needs that
```

The compose file sets `wal_level=minimal`, `max_wal_senders=0` and
`archive_mode=off`, which is what lets the load skip the WAL entirely. The
trade-off is no streaming replication and no point-in-time recovery — fine
here, because the data can always be rebuilt from the next dump.

> Published Docker ports bypass `ufw` and `iptables` INPUT rules. Port 5432 is
> meant to be open; do not assume a firewall rule will restrict it.

### 4. The program and its configuration

```bash
# Release, not debug: the decode and COPY phases are several times slower
# without optimisations, which turns a 40-minute run into hours.
cargo build --release
# `install` copies and sets the mode in one step. 0755 so any user can run it;
# the binary holds no secrets, the config file does.
sudo install -m 0755 target/release/utxoset-snapshot /usr/local/bin/

# Already created in step 1 — harmless, and here in case you jumped straight in.
sudo mkdir -p /etc/utxoset-snapshot
# The example config is a working file with every key present and commented,
# not a stub: only the password and the paths normally need changing.
sudo cp deploy/config.example.toml /etc/utxoset-snapshot/config.toml
# root:bitcoin — root edits it, the job reads it as a member of that group.
sudo chown root:bitcoin /etc/utxoset-snapshot/config.toml
# 0640, because this file holds the RPC password: the same protection
# bitcoin.conf has, since it holds the same password.
sudo chmod 0640 /etc/utxoset-snapshot/config.toml
# Set rpc_password, and check the paths in [dump] and [database] match the
# directories you created in steps 1 and 3.
sudo $EDITOR /etc/utxoset-snapshot/config.toml
```

Set `rpc_password` to the **same password** you put in `rpcpassword=` in step 2.
`0640 root:bitcoin` lets the job read the file and nobody else — the same
protection `bitcoin.conf` has, which holds the same password.

### 5. Create the database objects

```bash
# Run it as `bitcoin`, not as root: it takes the run lock in dump.dir, and a
# root-owned lock file would break every later run. Idempotent — safe to
# repeat at any time, including after an upgrade.
sudo -u bitcoin utxoset-snapshot init-db
```

Creates the roles `utxoset_writer` and `utxoset_reader`, the schemas `utxoset`
and `utxoset_staging`, and the `snapshot_info` table. Safe to run again at any
time.

### 6. Check the socket permissions

```bash
# Must connect and print the (still empty) snapshot_info. Proves the job can
# reach the database through the socket as the `bitcoin` user.
sudo -u bitcoin utxoset-snapshot status

# Must FAIL with "permission denied". The 0750 on the socket folder is the
# only thing protecting the database from other local users, so this is the
# one check in the install that is supposed to produce an error. If it
# succeeds, re-do the chown and chmod in step 3.
sudo -u nobody psql "host=/var/lib/utxoset/pg-socket port=5432 \
  dbname=utxoset user=utxoset_writer" -c 'SELECT 1'
```

### 7. Install the service and timer

```bash
# The unit the timer triggers. There is nothing to `enable` here: the file
# deliberately has no [Install] section, so it can only ever be started by
# the timer or by hand.
sudo cp deploy/utxoset-snapshot.service /etc/systemd/system/
# As ROOT, not as `bitcoin`: this one writes into /etc/systemd/system. It
# reads [schedule], writes the .timer, runs daemon-reload, enables the timer
# and prints the next run time for you to check.
sudo utxoset-snapshot install-timer
```

`install-timer` reads `[schedule]`, writes
`/etc/systemd/system/utxoset-snapshot.timer`, reloads systemd, enables the
timer and prints the next run time.

### 8. First run, by hand

```bash
# A read-only dress rehearsal: every P1 check, nothing written, nothing
# deleted, no lock taken. Must exit 0 — but read the output too, because an
# unsynced node is only a warning here and still exits 0.
sudo -u bitcoin utxoset-snapshot check

# One real run now, exactly as the timer would start it. Type=oneshot, so
# this BLOCKS until the run finishes (~40 min on mainnet); add --no-block if
# you would rather have the prompt back and watch the journal instead.
sudo systemctl start utxoset-snapshot.service

# Follow the run live, from another terminal if you did not pass --no-block.
# Ctrl-C stops watching; it does not stop the run.
journalctl -fu utxoset-snapshot

# Afterwards: the height, the UTXO count, the total supply and the table sizes.
sudo -u bitcoin utxoset-snapshot status
```

---

## Configuration

`/etc/utxoset-snapshot/config.toml`, owned `root:bitcoin`, mode 0640. Every key
is required; unknown keys are rejected. All times are UTC. A bad value exits 20
before anything happens.

### `[bitcoind]`

| Key | Example | Meaning |
|---|---|---|
| `rpc_url` | `"http://127.0.0.1:8332"` | Plain HTTP. No TLS. **Refused if it embeds credentials** (`http://user:pass@…`), because this value is logged at start-up. |
| `auth` | `"userpass"` | `"userpass"` or `"cookie"` — see below. Two values cover bitcoind's three strategies. |
| `rpc_user` | `"utxoset"` | The user from the `rpcuser=` or `rpcauth=` line in `bitcoin.conf`. Required for `userpass`, must not contain `:`. Ignored for `cookie`; use `""`. |
| `rpc_password` | `"CHANGE_ME"` | The password, matching `rpcpassword=` or the `rpcauth=` hash in `bitcoin.conf`. Required for `userpass`. Ignored for `cookie`; use `""`. Never logged — the start-up line prints `<redacted>`. |
| `cookie_file` | `"/var/lib/bitcoind/.cookie"` | Absolute path to bitcoind's cookie. Required for `cookie`. Ignored for `userpass`; use `""`. |
| `rpc_timeout_s` | `60` | Applies to every call **except** `dumptxoutset`, which has no timeout. |
| `network` | `"main"` | `main`, `test`, `testnet4`, `signet`, `regtest`. Checked against the node and against the dump's header. |
| `sync_wait_minutes` | `120` | P1 re-checks every 60 s for this long; then exits 10 and skips the run. |

**`auth = "userpass"`** (the default) pairs `rpc_user` with `rpc_password` and
sends them as HTTP Basic credentials. It works with
**either** credential scheme in `bitcoin.conf` — `rpcuser=`/`rpcpassword=`
or the hashed `rpcauth=` — because the job sends the same thing for both and
cannot tell which bitcoind is using. Switching between them is a `bitcoin.conf`
edit and a node restart; nothing changes here.

**`auth = "cookie"`** uses bitcoind's generated cookie file instead, and needs
no credentials anywhere. Two conditions: `bitcoin.conf` must not set
`rpcpassword=` (which suppresses the cookie entirely), and the job must be able
to read the file — it is `0600`, owned by the user running bitcoind, so either
run both as the same user or set `rpccookieperms=group` and put the job's user
in bitcoind's group.

The cookie is re-read at the start of every command, because bitcoind
regenerates it on each restart.

Whichever you pick, the keys for the other mode must still be **present** in
the file — set them to `""`. Every key is required; only its *value* may be
unused.


### `[dump]`

| Key | Example | Meaning |
|---|---|---|
| `dir` | `"/var/lib/bitcoind/utxo-dumps"` | Absolute. bitcoind writes here, the job reads here. Also holds the lock file. |
| `min_free_gb` | `15` | Free space required before dumping. |
| `keep_on_failure` | `true` | Keep the dump after a failure so `load --file` can retry without re-dumping. |

### `[database]`

| Key | Example | Meaning |
|---|---|---|
| `host` | `"/var/lib/utxoset/pg-socket"` | A path means a Unix socket folder; anything else is a host name. |
| `port` | `5432` | With a socket, this picks the socket file `.s.PGSQL.<port>` — keep it at the **container-internal** port, not a mapped one. |
| `dbname` | `"utxoset"` | |
| `user` | `"utxoset_writer"` | |
| `admin_user` | `"postgres"` | Used by `init-db` only. |
| `data_fs_path` | `"/var/lib"` | Any readable path on the filesystem holding the Docker volume; used for the free-space check. |
| `min_free_gb` | `40` | If this is the same filesystem as `dump.dir`, both reservations are required together. |
| `swap_lock_timeout_s` | `5` | How long each swap attempt waits for the lock. |
| `swap_max_wait_minutes` | `10` | Total retry budget before giving up with exit 60. |

### `[load]`

| Key | Example | Meaning |
|---|---|---|
| `decode_threads` | `0` | `0` means one per CPU core. |
| `batch_size` | `100000` | UTXOs handed between threads at a time. |
| `verify_sample` | `1000` | Rows compared against `gettxout` in P6. |

### `[schedule]`

| Key | Example | Meaning |
|---|---|---|
| `day` | `"sunday"` | `monday` … `sunday`, lower case. |
| `time` | `"03:00"` | `HH:MM`, 24-hour, **UTC**. |

Changing these takes effect only after `sudo utxoset-snapshot install-timer`.

### `[logging]`

| Key | Example | Meaning |
|---|---|---|
| `level` | `"info"` | `error`, `warn`, `info`, `debug`. |
| `format` | `"text"` | `text` or `json`. |
| `dir` | `"/var/log/utxoset-snapshot"` | One file per run. |
| `keep_runs` | `12` | Oldest files are deleted at the start of each run so at most this many remain. |

### Overrides for testing

Any key can be overridden with `UTXOSET_<SECTION>_<KEY>`, upper case:

```bash
# Point a single command at a different database, leaving config.toml alone.
# The variables apply only to this one process, not to the timer.
UTXOSET_DATABASE_HOST=127.0.0.1 UTXOSET_DATABASE_PORT=55432 \
  utxoset-snapshot --config ./test.toml check

# Try a different password without editing config.toml. Useful for confirming
# which of the two files is wrong after a 401.
UTXOSET_BITCOIND_RPC_PASSWORD=other-password utxoset-snapshot check

# Switch the whole authentication mode for one command. Both variables are
# needed together: `auth` alone would use whatever cookie_file config.toml
# happens to hold, which is empty in the userpass default.
UTXOSET_BITCOIND_AUTH=cookie \
  UTXOSET_BITCOIND_COOKIE_FILE=/var/lib/bitcoind/.cookie \
  utxoset-snapshot check
```

> `UTXOSET_BITCOIND_RPC_PASSWORD` works because every key is overridable, but
> **do not use it in production.** A process's environment is readable from
> `/proc/<pid>/environ`, is captured in core dumps, and — if you set it with
> `Environment=` in a systemd unit — is printed by `systemctl show` to any
> user. `config.toml` at `0640` is better protected. This is a testing
> affordance.

---

## Commands

Global option: `--config <path>`, default `/etc/utxoset-snapshot/config.toml`.

| Command | Run as | What it does | Lock |
|---|---|---|---|
| `run` | `bitcoin` (the timer) | The full job, P1–P8. | yes |
| `check` | admin | P1 checks only, read-only. Writes nothing, deletes nothing, never waits for sync — an unsynced node is reported as a warning and still exits 0. | no |
| `load --file <dump.dat>` | admin | P3–P8 on an existing dump and its sidecar. No new dump. Still talks to bitcoind for block dates and the sample check. | yes |
| `swap` | admin | P7–P8 for a staging table left behind by exit 60. | yes |
| `status` | admin | Prints `snapshot_info` and the table and index sizes. | no |
| `init-db` | admin, once | Creates roles, schemas and `snapshot_info`. Idempotent. | yes |
| `install-timer` | **root** | Writes and enables the systemd timer from `[schedule]`. | no |

Only one of the locking commands can run at a time; a second one exits 11.

```bash
sudo -u bitcoin utxoset-snapshot check     # P1 only; writes nothing, takes no lock
sudo -u bitcoin utxoset-snapshot status    # what the live snapshot currently holds
sudo -u bitcoin utxoset-snapshot run       # the whole job, P1-P8; what the timer runs

# P3-P8 against a dump you already have, skipping dumptxoutset entirely: the
# fast way to retry a run that failed after the dump succeeded. The sidecar
# written next to it must still be there — same name, .json instead of .dat.
# It still talks to bitcoind, for the block dates and the sample check.
sudo -u bitcoin utxoset-snapshot load --file /var/lib/bitcoind/utxo-dumps/utxo-20261213T030000Z.dat

sudo -u bitcoin utxoset-snapshot swap      # finish a P7 that gave up with exit 60
sudo utxoset-snapshot install-timer        # root only: writes into /etc/systemd/system
```

---

## Scheduling

```bash
systemctl list-timers utxoset-snapshot.timer     # next and last run
sudo systemctl start utxoset-snapshot.service    # run now, same as a scheduled run
systemctl status utxoset-snapshot.service        # how the last run ended
journalctl -u utxoset-snapshot                   # journal output
ls /var/log/utxoset-snapshot/                    # per-run log files
```

The timer uses `Persistent=true`, so if the machine was off at the scheduled
time the job runs at the next boot and P1 waits for the node to catch up.

The service treats exit codes **10** and **11** as success, because "the node
was not synced" and "a run was already in progress" are skips, not failures.

No notifications are sent. Nothing tells you about a failure except
`systemctl status` and the logs.

---

## Exit codes

| Code | Meaning | systemd |
|---|---|---|
| 0 | success | success |
| 10 | node not synced after waiting — run skipped | success |
| 11 | another run already in progress — skipped | success |
| 20 | config error (also: `install-timer` not run as root, missing service unit) | failure |
| 21 | bitcoind unavailable, credentials missing or rejected, or version below 28.0 | failure |
| 22 | wrong network | failure |
| 23 | dump folder missing, not writable, or leftovers could not be deleted | failure |
| 24 | not enough disk space for the dump | failure |
| 25 | not enough disk space for the database | failure |
| 26 | database unavailable, not initialised, or `init-db` failed | failure |
| 30 | dump failed | failure |
| 31 | the chain changed during the run | failure |
| 40 | bad or unsupported dump file | failure |
| 41 | database error during the load | failure |
| 50 | index build failed | failure |
| 51 | a check failed (row count, supply, or the `gettxout` sample) | failure |
| 60 | the swap gave up — run `swap` later | failure |
| 70 | unexpected internal error | failure |

**The live table and `snapshot_info` are untouched by every one of these.** A
failed run leaves the previous snapshot exactly as it was.

---

## Logs

`run`, `load` and `swap` write `<logging.dir>/run-<YYYYMMDDTHHMMSSZ>.log` and
also log to stderr, which systemd captures. The other commands log to stderr
only.

Every line carries a UTC timestamp, a level and the phase (`P1`…`P8`). Set
`format = "json"` for machine-readable output. The RPC cookie is never logged.

A successful run ends with one summary line:

```
snapshot OK: height 980123, 164,012,345 UTXOs, 19,876,543.21000000 BTC,
dump 14m, dates 3m, load 11m, indexes 12m, total 41m
```

Bitcoin Core logs the dump separately in its own `debug.log`.

---

## Troubleshooting

**Exit 21, "cannot reach bitcoind".** Is the node running, and is `rpc_url`
right? Confirm by hand:

```bash
# If this works, bitcoind is up and reachable, so the fault is in config.toml
# rather than in the node. If it fails the same way, start with the node.
sudo -u bitcoin bitcoin-cli -datadir=/var/lib/bitcoind getblockchaininfo
```

**Exit 21, "bitcoind rejected the credentials (HTTP 401)".** `rpc_user` and
`rpc_password` in `config.toml` do not match what `bitcoin.conf` expects.
Common causes: `bitcoin.conf` was edited without restarting bitcoind;
`rpc_user` does not match `rpcuser=`; a stray space or quote crept into either
value; or, with `rpcauth=`, the hash and the password came from different runs
of the generator. Test both ends:

```bash
# Proves bitcoind accepts what is in bitcoin.conf (bitcoin-cli reads that file):
sudo -u bitcoin bitcoin-cli -datadir=/var/lib/bitcoind getblockchaininfo

# Proves the JOB's password matches. It prompts, so type what is in
# rpc_password rather than putting it in your shell history:
curl -s --user utxoset --data '{"jsonrpc":"1.0","id":1,"method":"getblockchaininfo","params":[]}' \
  http://127.0.0.1:8332/
```

If the first works and the second returns `401`, the two files disagree:
`rpc_password` in `config.toml` is not the password in `bitcoin.conf`.

If in doubt, set one fresh password in both places at once: `rpcpassword=` in
`bitcoin.conf`, the same string in `rpc_password` in `config.toml`, then
restart bitcoind.
With `rpcauth=` you must regenerate the hash and the password together — they
come from one run of the generator and are not independently editable.

**Exit 20, "rpc_user must be set" or "rpc_password must be set".**
`auth = "userpass"` needs both. If you meant cookie authentication, set
`auth = "cookie"` and point `cookie_file` at the node's cookie —
`<datadir>/.cookie` on mainnet, `<datadir>/regtest/.cookie` on regtest.

**Exit 26, "cannot read config file … Permission denied"** when running as
`bitcoin`. `config.toml` must be `0640 root:bitcoin`; a `0600 root:root` file
is readable only by root.

**No cookie file exists at all.** Expected, and not a fault: the default setup
uses `rpcpassword=`, which suppresses cookie generation entirely. The job does
not need a cookie when `auth = "userpass"`; the program says so explicitly if
you set `auth = "cookie"` against such a node. `bitcoin-cli` is unaffected: it
reads the credentials from `bitcoin.conf`. If you specifically want the cookie
file to exist, replace `rpcuser=`/`rpcpassword=` with an `rpcauth=` line, which
does not suppress it, or drop credentials altogether and use `auth = "cookie"`.

**Exit 26, "the database is not initialised".** Run `init-db`. If it says
"cannot connect", check that the container is healthy
(`docker compose ps`) and that the socket folder is `999:bitcoin` mode 0750
with the job running as a member of the `bitcoin` group.

**Exit 10 every week.** The node is not keeping up. Raise
`sync_wait_minutes`, or look at why it is behind.

**Exit 60.** A client held `utxoset.utxos` for longer than
`swap_max_wait_minutes`. The new data is loaded, verified and waiting. Once the
client lets go, run `utxoset-snapshot swap` to finish. Nothing is lost.

**Exit 40 after a dump.** The dump file is corrupt or truncated. With
`keep_on_failure = true` it is still there; a fresh `run` discards it and dumps
again.

**Exit 50 with SQLSTATE 54000.** An index entry was too large. This is why
`utxos_script_pubkey_idx` is a hash index: the main-chain UTXO set holds a
scriptPubKey of 9 923 bytes, and an index tuple can never exceed 8 191 — the
largest length its 13-bit header field can represent. A heap tuple that big is
fine, because TOAST compresses it and otherwise stores it out of line, but an
index tuple has no out-of-line escape: it can only try compression, and an
incompressible long script makes a B-tree build fail outright. Hashing the
value sidesteps the limit entirely. The run logs the longest script it saw as
`max_script_len` at the end of P5, so that number is worth a look if this
appears again.

**A run takes far longer than an hour.** Check the per-phase times in the
summary line. A slow P2 usually means a slow disk; a slow P6 usually means
`maintenance_work_mem` is being capped by available memory.

---

## Building and testing

```bash
cargo build --release          # binary at target/release/utxoset-snapshot
cargo test                     # unit tests: no Docker, no bitcoind needed
cargo clippy --all-targets     # lints the tests too; must be warning-free
cargo fmt --check              # reports unformatted files; `cargo fmt` rewrites them
```

The integration tests need a regtest node and a PostgreSQL container, so they
are `#[ignore]`d:

```bash
# BITCOIND_EXE must point at a real binary: the tests start their own regtest
# node and their own PostgreSQL container, then tear both down. --ignored is
# what opts them in, and --test-threads=1 is required because they share the
# node, the container and the fixed ports.
BITCOIND_EXE=/usr/local/bin/bitcoind \
  cargo test --test regtest_e2e -- --ignored --test-threads=1
```

They build a varied UTXO set on regtest, run the whole job, and compare every
row against `gettxout`, then exercise the failure paths — a corrupt dump, a
stopped database, impossible disk requirements, a reorg, a blocking reader, a
second run hitting the lock, and an unsynced node.

Both authentication modes are covered. One scenario runs the whole job with
explicit credentials against a node that writes **no cookie file at all**, and
asserts that the password appears in neither the run log nor stderr; another
checks that a wrong password, a missing password file and an empty `rpc_user`
fail with the right exit codes.
