//! The run-state sidecar file written next to each dump (SPEC §8.6).

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::err;
use crate::exit::{code, AppError, AppResult, Phase};

/// How far the run got.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Stage {
    /// After P2: the dump exists.
    #[serde(rename = "dumped")]
    Dumped,
    /// After P5: the staging table is loaded and committed.
    #[serde(rename = "loaded")]
    Loaded,
    /// After P6: indexes built and all checks passed.
    #[serde(rename = "verified")]
    Verified,
}

impl Stage {
    pub fn as_str(self) -> &'static str {
        match self {
            Stage::Dumped => "dumped",
            Stage::Loaded => "loaded",
            Stage::Verified => "verified",
        }
    }
}

/// The sidecar contents.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Sidecar {
    pub dump_file: PathBuf,
    /// UTC time just before `dumptxoutset` was called, RFC 3339.
    pub snapshot_taken_at: String,
    pub network: String,
    pub bitcoind_version: String,
    pub coins_written: u64,
    pub base_height: u32,
    /// `base_hash` in display byte order, lowercase hex.
    pub base_hash: String,
    pub txoutset_hash: String,
    pub nchaintx: u64,
    /// Header time of the base block, RFC 3339. Added in P3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_time: Option<String>,
    /// Rows reported by `COPY`. Added in P5.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loaded_rows: Option<u64>,
    /// Sum of all amounts. Added in P5.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_sats: Option<u64>,
    pub stage: Stage,
}

/// The sidecar path for a dump file: `utxo-<ts>.dat` -> `utxo-<ts>.json`.
pub fn sidecar_path(dump_file: &Path) -> PathBuf {
    dump_file.with_extension("json")
}

impl Sidecar {
    /// Write atomically: to a temporary file, fsync, then rename.
    pub fn write(&self, path: &Path, phase: Phase) -> AppResult<()> {
        let json = serde_json::to_vec_pretty(self).map_err(|e| {
            err!(
                code::INTERNAL,
                phase,
                "cannot serialise the sidecar file: {}",
                e
            )
        })?;
        let tmp = path.with_extension("json.tmp");
        let io_err = |what: &str, e: std::io::Error| -> AppError {
            err!(
                code::DUMP_DIR,
                phase,
                "cannot {} sidecar file {}: {}",
                what,
                path.display(),
                e
            )
        };
        {
            let mut f = std::fs::File::create(&tmp).map_err(|e| io_err("create", e))?;
            f.write_all(&json).map_err(|e| io_err("write", e))?;
            f.write_all(b"\n").map_err(|e| io_err("write", e))?;
            f.sync_all().map_err(|e| io_err("fsync", e))?;
        }
        std::fs::rename(&tmp, path).map_err(|e| io_err("rename", e))?;
        Ok(())
    }

    /// Read and parse a sidecar file.
    pub fn read(path: &Path, phase: Phase) -> AppResult<Sidecar> {
        let text = std::fs::read_to_string(path).map_err(|e| {
            err!(
                code::DUMP_DIR,
                phase,
                "cannot read sidecar file {}: {}",
                path.display(),
                e
            )
        })?;
        serde_json::from_str(&text).map_err(|e| {
            err!(
                code::DUMP_DIR,
                phase,
                "invalid sidecar file {}: {}",
                path.display(),
                e
            )
        })
    }

    /// `loaded_rows`, or an error when the sidecar has not reached P5.
    pub fn require_loaded_rows(&self, phase: Phase) -> AppResult<u64> {
        self.loaded_rows.ok_or_else(|| {
            err!(
                code::DUMP_DIR,
                phase,
                "sidecar for {} has no loaded_rows (stage {})",
                self.dump_file.display(),
                self.stage.as_str()
            )
        })
    }

    /// `total_sats`, or an error when the sidecar has not reached P5.
    pub fn require_total_sats(&self, phase: Phase) -> AppResult<u64> {
        self.total_sats.ok_or_else(|| {
            err!(
                code::DUMP_DIR,
                phase,
                "sidecar for {} has no total_sats (stage {})",
                self.dump_file.display(),
                self.stage.as_str()
            )
        })
    }

    /// `block_time`, or an error when the sidecar has not reached P3.
    pub fn require_block_time(&self, phase: Phase) -> AppResult<String> {
        self.block_time.clone().ok_or_else(|| {
            err!(
                code::DUMP_DIR,
                phase,
                "sidecar for {} has no block_time (stage {})",
                self.dump_file.display(),
                self.stage.as_str()
            )
        })
    }
}

/// Find the newest sidecar in `dir` whose `stage` is `verified` (SPEC §8.1,
/// the `swap` command). File names carry the timestamp, so the
/// lexicographically largest name is the newest.
pub fn latest_verified(dir: &Path) -> AppResult<Option<(PathBuf, Sidecar)>> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    let entries = std::fs::read_dir(dir).map_err(|e| {
        err!(
            code::DUMP_DIR,
            Phase::P7,
            "cannot list dump directory {}: {}",
            dir.display(),
            e
        )
    })?;
    for entry in entries {
        let entry = entry.map_err(|e| {
            err!(
                code::DUMP_DIR,
                Phase::P7,
                "cannot list dump directory {}: {}",
                dir.display(),
                e
            )
        })?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with("utxo-") && name.ends_with(".json") {
            candidates.push(entry.path());
        }
    }
    candidates.sort();
    for path in candidates.into_iter().rev() {
        let sc = Sidecar::read(&path, Phase::P7)?;
        if sc.stage == Stage::Verified {
            return Ok(Some((path, sc)));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Sidecar {
        Sidecar {
            dump_file: PathBuf::from("/var/lib/bitcoind/utxo-dumps/utxo-20261213T030000Z.dat"),
            snapshot_taken_at: "2026-12-13T03:00:00Z".to_string(),
            network: "main".to_string(),
            bitcoind_version: "/Satoshi:32.1.0/".to_string(),
            coins_written: 164_012_345,
            base_height: 980_123,
            base_hash: "0".repeat(64),
            txoutset_hash: "a".repeat(64),
            nchaintx: 1_234_567_890,
            block_time: None,
            loaded_rows: None,
            total_sats: None,
            stage: Stage::Dumped,
        }
    }

    #[test]
    fn path_derivation() {
        assert_eq!(
            sidecar_path(Path::new("/d/utxo-20261213T030000Z.dat")),
            PathBuf::from("/d/utxo-20261213T030000Z.json")
        );
    }

    #[test]
    fn round_trip_and_progressive_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("utxo-20261213T030000Z.json");

        let mut sc = sample();
        sc.write(&path, Phase::P2).unwrap();
        let back = Sidecar::read(&path, Phase::P2).unwrap();
        assert_eq!(back.stage, Stage::Dumped);
        assert_eq!(back.coins_written, 164_012_345);
        assert_eq!(back.base_height, 980_123);
        assert_eq!(back.nchaintx, 1_234_567_890);
        assert!(back.block_time.is_none());
        assert!(back.require_block_time(Phase::P3).is_err());
        assert!(back.require_loaded_rows(Phase::P5).is_err());
        assert!(back.require_total_sats(Phase::P5).is_err());

        // P3 adds block_time.
        sc.block_time = Some("2026-12-13T02:51:12Z".to_string());
        sc.write(&path, Phase::P3).unwrap();
        let back = Sidecar::read(&path, Phase::P3).unwrap();
        assert_eq!(
            back.require_block_time(Phase::P3).unwrap(),
            "2026-12-13T02:51:12Z"
        );

        // P5 adds loaded_rows and total_sats and moves the stage.
        sc.loaded_rows = Some(164_012_345);
        sc.total_sats = Some(1_987_654_321_000_000);
        sc.stage = Stage::Loaded;
        sc.write(&path, Phase::P5).unwrap();
        let back = Sidecar::read(&path, Phase::P5).unwrap();
        assert_eq!(back.stage, Stage::Loaded);
        assert_eq!(back.require_loaded_rows(Phase::P5).unwrap(), 164_012_345);
        assert_eq!(
            back.require_total_sats(Phase::P5).unwrap(),
            1_987_654_321_000_000
        );

        // P6 moves the stage to verified.
        sc.stage = Stage::Verified;
        sc.write(&path, Phase::P6).unwrap();
        assert_eq!(
            Sidecar::read(&path, Phase::P6).unwrap().stage,
            Stage::Verified
        );

        // No temporary file is left behind.
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left, vec!["utxo-20261213T030000Z.json".to_string()]);
    }

    #[test]
    fn stage_names_match_the_spec() {
        let json = serde_json::to_string(&Stage::Dumped).unwrap();
        assert_eq!(json, "\"dumped\"");
        assert_eq!(serde_json::to_string(&Stage::Loaded).unwrap(), "\"loaded\"");
        assert_eq!(
            serde_json::to_string(&Stage::Verified).unwrap(),
            "\"verified\""
        );
    }

    #[test]
    fn reading_a_broken_sidecar_fails() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("utxo-x.json");
        std::fs::write(&path, b"{not json").unwrap();
        assert!(Sidecar::read(&path, Phase::P7).is_err());
        std::fs::write(&path, b"{}").unwrap();
        assert!(Sidecar::read(&path, Phase::P7).is_err());
    }

    #[test]
    fn latest_verified_picks_the_newest_verified_one() {
        let dir = tempfile::tempdir().unwrap();

        let mut old = sample();
        old.stage = Stage::Verified;
        old.base_height = 1;
        old.write(&dir.path().join("utxo-20260101T000000Z.json"), Phase::P7)
            .unwrap();

        let mut newer = sample();
        newer.stage = Stage::Verified;
        newer.base_height = 2;
        newer
            .write(&dir.path().join("utxo-20260202T000000Z.json"), Phase::P7)
            .unwrap();

        // A still newer one that is not verified must be skipped.
        let mut newest = sample();
        newest.stage = Stage::Loaded;
        newest.base_height = 3;
        newest
            .write(&dir.path().join("utxo-20260303T000000Z.json"), Phase::P7)
            .unwrap();

        let (path, sc) = latest_verified(dir.path()).unwrap().unwrap();
        assert_eq!(sc.base_height, 2);
        assert!(path.ends_with("utxo-20260202T000000Z.json"));
    }

    #[test]
    fn latest_verified_returns_none_when_there_is_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert!(latest_verified(dir.path()).unwrap().is_none());
        let mut sc = sample();
        sc.stage = Stage::Dumped;
        sc.write(&dir.path().join("utxo-20260101T000000Z.json"), Phase::P7)
            .unwrap();
        assert!(latest_verified(dir.path()).unwrap().is_none());
    }
}
