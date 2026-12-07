//! P6 check 3: compare a random sample of the staging table against
//! `gettxout` (SPEC §9 P6).

use std::collections::HashMap;

use serde_json::{json, Value};

use crate::config::Config;
use crate::db::{self, Db};
use crate::exit::{code, AppError, AppResult, Phase};
use crate::rpc::{self, Request, RpcClient};
use crate::{bail_app, err};

/// At most this many mismatches are logged in full (SPEC §9 P6 check 3).
pub const MAX_LOGGED_MISMATCHES: usize = 20;

/// At least this share of the sampled rows must still be unspent.
pub const MIN_FOUND_RATIO: f64 = 0.90;

/// How many `gettxout` calls go into one HTTP batch.
const RPC_BATCH: usize = 1000;

/// A sampled row, as stored.
#[derive(Debug, Clone)]
struct Sampled {
    /// 32 bytes in display (explorer) byte order.
    txid: Vec<u8>,
    vout: i32,
    value_sats: i64,
    height: i32,
    coinbase: bool,
    script_pubkey: Vec<u8>,
}

impl Sampled {
    fn label(&self) -> String {
        format!("{}:{}", hex::encode(&self.txid), self.vout)
    }
}

/// What the sample check found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerifyOutcome {
    pub sampled: usize,
    pub found: usize,
    pub spent: usize,
    pub mismatches: usize,
}

/// The `TABLESAMPLE SYSTEM` percentage: `min(100, max(0.0001, 400 *
/// verify_sample / loaded_rows))` (SPEC §9 P6 check 3).
pub fn sample_percent(verify_sample: usize, loaded_rows: u64) -> f64 {
    if loaded_rows == 0 {
        return 100.0;
    }
    let raw = 400.0 * verify_sample as f64 / loaded_rows as f64;
    raw.clamp(0.0001, 100.0)
}

/// Render the sampling percentage as a plain decimal literal that PostgreSQL
/// reads as a `real`. `sample_percent` keeps the value inside
/// `[0.0001, 100]`, so neither exponents nor NaN/infinity can occur.
fn format_percent(pct: f64) -> String {
    debug_assert!(pct.is_finite() && (0.0001..=100.0).contains(&pct));
    format!("{:.6}", pct.clamp(0.0001, 100.0))
}

/// Run P6 check 3.
pub async fn run(
    cfg: &Config,
    client: &RpcClient,
    handle: &Db,
    loaded_rows: u64,
) -> AppResult<VerifyOutcome> {
    let pct = sample_percent(cfg.load.verify_sample, loaded_rows);
    let limit = cfg.load.verify_sample as i64;
    tracing::info!(
        phase = "P6",
        check = 3,
        verify_sample = cfg.load.verify_sample,
        tablesample_percent = pct,
        "sampling rows for the gettxout comparison"
    );

    let statement = db::sql::VERIFY_SAMPLE.replace("{{PERCENT}}", &format_percent(pct));
    let rows = handle
        .client
        .query(&statement, &[&limit])
        .await
        .map_err(|e| {
            db::db_err(
                code::CHECK,
                Phase::P6,
                "cannot sample utxoset_staging.utxos",
                &e,
            )
        })?;

    let sample: Vec<Sampled> = rows
        .iter()
        .map(|r| Sampled {
            txid: r.get("txid"),
            vout: r.get("vout"),
            value_sats: r.get("value_sats"),
            height: r.get("height"),
            coinbase: r.get("coinbase"),
            script_pubkey: r.get("script_pubkey"),
        })
        .collect();

    if sample.is_empty() {
        tracing::warn!(
            phase = "P6",
            check = 3,
            loaded_rows,
            "TABLESAMPLE returned no rows; nothing to compare against gettxout"
        );
        return Ok(VerifyOutcome {
            sampled: 0,
            found: 0,
            spent: 0,
            mismatches: 0,
        });
    }

    // --- Ask bitcoind about every sampled outpoint ----------------------
    let mut results: Vec<Value> = Vec::with_capacity(sample.len());
    for group in sample.chunks(RPC_BATCH) {
        let requests: Vec<Request> = group
            .iter()
            .map(|s| {
                Request::new(
                    "gettxout",
                    vec![json!(hex::encode(&s.txid)), json!(s.vout), json!(false)],
                )
            })
            .collect();
        let batch = client
            .batch(&requests)
            .await
            .map_err(|e| AppError::new(code::BITCOIND, Phase::P6, e.to_string()))?;
        for (s, res) in group.iter().zip(batch) {
            let value = res.map_err(|e| {
                err!(
                    code::BITCOIND,
                    Phase::P6,
                    "gettxout for {} failed: {}",
                    s.label(),
                    e
                )
            })?;
            results.push(value);
        }
    }

    // --- Resolve the height of every distinct `bestblock` ---------------
    let mut best_heights: HashMap<String, u64> = HashMap::new();
    let mut wanted: Vec<String> = Vec::new();
    for value in &results {
        if let Some(h) = value.get("bestblock").and_then(|v| v.as_str()) {
            if !best_heights.contains_key(h) && !wanted.iter().any(|w| w == h) {
                wanted.push(h.to_string());
            }
        }
    }
    for group in wanted.chunks(RPC_BATCH) {
        let requests: Vec<Request> = group
            .iter()
            .map(|h| Request::new("getblockheader", vec![json!(h), json!(true)]))
            .collect();
        let batch = client
            .batch(&requests)
            .await
            .map_err(|e| AppError::new(code::BITCOIND, Phase::P6, e.to_string()))?;
        for (hash, res) in group.iter().zip(batch) {
            let value = res.map_err(|e| {
                err!(
                    code::BITCOIND,
                    Phase::P6,
                    "getblockheader({}) failed: {}",
                    hash,
                    e
                )
            })?;
            let height = rpc::number_as_u64(&value["height"]).ok_or_else(|| {
                err!(
                    code::BITCOIND,
                    Phase::P6,
                    "getblockheader({}) returned no numeric height",
                    hash
                )
            })?;
            best_heights.insert(hash.clone(), height);
        }
    }

    // --- Compare ---------------------------------------------------------
    let mut found = 0usize;
    let mut spent = 0usize;
    let mut mismatch_rows = 0usize;
    let mut logged = 0usize;

    for (s, value) in sample.iter().zip(&results) {
        if value.is_null() {
            // The UTXO was spent since the snapshot: counted, not an error.
            spent += 1;
            continue;
        }
        found += 1;
        let diffs = compare(s, value, &best_heights);
        if !diffs.is_empty() {
            mismatch_rows += 1;
            if logged < MAX_LOGGED_MISMATCHES {
                logged += 1;
                tracing::error!(
                    phase = "P6",
                    check = 3,
                    outpoint = %s.label(),
                    stored_value_sats = s.value_sats,
                    stored_height = s.height,
                    stored_coinbase = s.coinbase,
                    stored_script_pubkey = %hex::encode(&s.script_pubkey),
                    gettxout = %value,
                    differences = %diffs.join("; "),
                    "sample mismatch"
                );
            }
        }
    }

    let outcome = VerifyOutcome {
        sampled: sample.len(),
        found,
        spent,
        mismatches: mismatch_rows,
    };

    if mismatch_rows > 0 {
        bail_app!(
            code::CHECK,
            Phase::P6,
            "{} of {} sampled rows do not match gettxout (first {} logged in full)",
            mismatch_rows,
            found,
            logged
        );
    }

    let ratio = found as f64 / sample.len() as f64;
    if ratio < MIN_FOUND_RATIO {
        bail_app!(
            code::CHECK,
            Phase::P6,
            "only {} of {} sampled rows ({:.1}%) were still unspent, below the {:.0}% floor; \
             missing rows on that scale point to a decoding bug such as the wrong txid byte order",
            found,
            sample.len(),
            ratio * 100.0,
            MIN_FOUND_RATIO * 100.0
        );
    }

    tracing::info!(
        phase = "P6",
        check = 3,
        sampled = outcome.sampled,
        found = outcome.found,
        spent = outcome.spent,
        found_ratio = format!("{:.2}%", ratio * 100.0),
        "sample matches gettxout"
    );
    Ok(outcome)
}

/// Compare one stored row against its `gettxout` result; returns a list of
/// differences, empty when everything matches.
fn compare(s: &Sampled, value: &Value, best_heights: &HashMap<String, u64>) -> Vec<String> {
    let mut diffs = Vec::new();

    // value: BTC as an exact decimal -> satoshis, without floating point.
    match value
        .get("value")
        .and_then(rpc::number_text)
        .as_deref()
        .and_then(rpc::btc_decimal_to_sats)
    {
        Some(sats) => {
            if i64::try_from(sats).ok() != Some(s.value_sats) {
                diffs.push(format!(
                    "value: stored {} sats, gettxout {} sats",
                    s.value_sats, sats
                ));
            }
        }
        None => diffs.push(format!(
            "value: cannot read gettxout amount {:?}",
            value.get("value")
        )),
    }

    let spk = value.get("scriptPubKey");

    // scriptPubKey.hex
    match spk.and_then(|v| v.get("hex")).and_then(|v| v.as_str()) {
        Some(hex_str) => {
            let stored = hex::encode(&s.script_pubkey);
            if !hex_str.eq_ignore_ascii_case(&stored) {
                diffs.push(format!(
                    "script_pubkey: stored {}, gettxout {}",
                    stored, hex_str
                ));
            }
        }
        None => diffs.push("script_pubkey: gettxout returned no scriptPubKey.hex".to_string()),
    }

    // coinbase
    match value.get("coinbase").and_then(|v| v.as_bool()) {
        Some(cb) => {
            if cb != s.coinbase {
                diffs.push(format!("coinbase: stored {}, gettxout {}", s.coinbase, cb));
            }
        }
        None => diffs.push("coinbase: gettxout returned no coinbase field".to_string()),
    }

    // height = (height of bestblock) - confirmations + 1
    let best = value.get("bestblock").and_then(|v| v.as_str());
    let confirmations = value.get("confirmations").and_then(rpc::number_as_i64);
    match (best.and_then(|b| best_heights.get(b)), confirmations) {
        (Some(&best_height), Some(conf)) => {
            let computed = best_height as i64 - conf + 1;
            if computed != i64::from(s.height) {
                diffs.push(format!(
                    "height: stored {}, gettxout {} (bestblock height {} - confirmations {} + 1)",
                    s.height, computed, best_height, conf
                ));
            }
        }
        _ => diffs.push(format!(
            "height: cannot compute from bestblock {:?} and confirmations {:?}",
            best, confirmations
        )),
    }

    diffs
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sampled() -> Sampled {
        Sampled {
            txid: hex::decode("4a5e1e4baab89f3a32518a88c31bc87f618f76673e2cc77ab2127b7afdeda33b")
                .unwrap(),
            vout: 0,
            value_sats: 5_000_000_000,
            height: 100,
            coinbase: true,
            script_pubkey: hex::decode("76a914000102030405060708090a0b0c0d0e0f1011121388ac")
                .unwrap(),
        }
    }

    fn gettxout(s: &Sampled, best_height: u64) -> Value {
        json!({
            "bestblock": "ff".repeat(32),
            "confirmations": best_height as i64 - i64::from(s.height) + 1,
            "value": format!("{}.{:08}", s.value_sats / 100_000_000, s.value_sats % 100_000_000),
            "scriptPubKey": {
                "asm": "...",
                "desc": "...",
                "hex": hex::encode(&s.script_pubkey),
                "type": "pubkeyhash",
                "address": "1BgGZ9tcN4rm9KBzDn7KprQz87SZ26SAMH",
            },
            "coinbase": s.coinbase,
        })
    }

    fn heights() -> HashMap<String, u64> {
        let mut m = HashMap::new();
        m.insert("ff".repeat(32), 900_000);
        m
    }

    #[test]
    fn percent_formula_matches_the_spec() {
        // 400 * 1000 / 164_012_345 = 0.00244%
        let p = sample_percent(1000, 164_012_345);
        assert!((p - 0.0024388).abs() < 1e-6, "{}", p);
        // Small tables clamp to 100%.
        assert_eq!(sample_percent(1000, 150), 100.0);
        assert_eq!(sample_percent(1000, 4000), 100.0);
        // The floor is 0.0001%.
        assert_eq!(sample_percent(1, 100_000_000_000), 0.0001);
        // An empty table cannot be sampled proportionally.
        assert_eq!(sample_percent(1000, 0), 100.0);
        // Exactly at the boundary: 400 * 1000 / 4_000_000 = 0.1%
        assert!((sample_percent(1000, 4_000_000) - 0.1).abs() < 1e-12);
    }

    #[test]
    fn percent_is_rendered_as_a_plain_decimal() {
        assert_eq!(format_percent(100.0), "100.000000");
        assert_eq!(format_percent(0.0001), "0.000100");
        assert_eq!(format_percent(0.1), "0.100000");
        // The smallest allowed value must not collapse to zero, which would
        // sample nothing at all.
        for sample in [1usize, 10, 1000, 100_000] {
            for rows in [1u64, 150, 4_000, 164_012_345, 10_000_000_000] {
                let text = format_percent(sample_percent(sample, rows));
                let back: f64 = text.parse().expect("parses back as a float");
                assert!(back > 0.0, "{} rows, sample {}: {}", rows, sample, text);
                assert!(back <= 100.0, "{} rows, sample {}: {}", rows, sample, text);
                assert!(
                    !text.contains('e') && !text.contains('E'),
                    "no exponent allowed: {}",
                    text
                );
            }
        }
    }

    #[test]
    fn matching_row_has_no_differences() {
        let s = sampled();
        let v = gettxout(&s, 900_000);
        assert!(compare(&s, &v, &heights()).is_empty());
    }

    #[test]
    fn the_address_and_type_fields_are_ignored() {
        // gettxout still reports them; the snapshot no longer stores them, so
        // they must not produce a difference either way.
        let s = sampled();
        let mut v = gettxout(&s, 900_000);
        v["scriptPubKey"]["address"] = json!("1SomethingCompletelyDifferent");
        v["scriptPubKey"]["type"] = json!("witness_v1_taproot");
        assert!(compare(&s, &v, &heights()).is_empty());

        let mut v = gettxout(&s, 900_000);
        v["scriptPubKey"].as_object_mut().unwrap().remove("address");
        v["scriptPubKey"].as_object_mut().unwrap().remove("type");
        assert!(compare(&s, &v, &heights()).is_empty());
    }

    #[test]
    fn detects_each_kind_of_difference() {
        let s = sampled();
        let heights = heights();

        let mut v = gettxout(&s, 900_000);
        v["value"] = json!("49.99999999");
        let d = compare(&s, &v, &heights);
        assert_eq!(d.len(), 1);
        assert!(d[0].starts_with("value:"), "{:?}", d);

        let mut v = gettxout(&s, 900_000);
        v["scriptPubKey"]["hex"] = json!("0014000102030405060708090a0b0c0d0e0f10111213");
        let d = compare(&s, &v, &heights);
        assert_eq!(d.len(), 1);
        assert!(d[0].starts_with("script_pubkey:"), "{:?}", d);

        let mut v = gettxout(&s, 900_000);
        v["scriptPubKey"].as_object_mut().unwrap().remove("hex");
        let d = compare(&s, &v, &heights);
        assert!(d.iter().any(|x| x.starts_with("script_pubkey:")), "{:?}", d);

        let mut v = gettxout(&s, 900_000);
        v["coinbase"] = json!(false);
        let d = compare(&s, &v, &heights);
        assert_eq!(d.len(), 1);
        assert!(d[0].starts_with("coinbase:"), "{:?}", d);

        let mut v = gettxout(&s, 900_000);
        v["confirmations"] = json!(1);
        let d = compare(&s, &v, &heights);
        assert_eq!(d.len(), 1);
        assert!(d[0].starts_with("height:"), "{:?}", d);

        let mut v = gettxout(&s, 900_000);
        v["bestblock"] = json!("ab".repeat(32));
        let d = compare(&s, &v, &heights);
        assert!(d.iter().any(|x| x.starts_with("height:")), "{:?}", d);

        let mut v = gettxout(&s, 900_000);
        v["value"] = json!("not-a-number");
        let d = compare(&s, &v, &heights);
        assert!(d.iter().any(|x| x.starts_with("value:")), "{:?}", d);
    }

    #[test]
    fn script_hex_comparison_is_case_insensitive() {
        let s = sampled();
        let mut v = gettxout(&s, 900_000);
        v["scriptPubKey"]["hex"] = json!(hex::encode(&s.script_pubkey).to_uppercase());
        assert!(compare(&s, &v, &heights()).is_empty());
    }

    #[test]
    fn height_arithmetic_for_the_tip() {
        let mut s = sampled();
        s.height = 900_000;
        let v = gettxout(&s, 900_000);
        assert_eq!(v["confirmations"], json!(1));
        assert!(compare(&s, &v, &heights()).is_empty());
    }

    #[test]
    fn thresholds_match_the_spec() {
        assert_eq!(MAX_LOGGED_MISMATCHES, 20);
        assert!((MIN_FOUND_RATIO - 0.90).abs() < f64::EPSILON);
    }
}
