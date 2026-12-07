//! P8: clean up after a successful swap (SPEC §9 P8).

use std::path::Path;

use crate::util;

/// Delete the dump and its sidecar. Only called after the P7 commit.
///
/// A failed deletion is a warning, not an error: the new data is already live,
/// and the next run's P1 removes the files.
pub fn run(dump_file: &Path, sidecar_file: &Path) -> u64 {
    let mut freed = 0u64;
    for path in [dump_file, sidecar_file] {
        let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        match std::fs::remove_file(path) {
            Ok(()) => {
                freed += size;
                tracing::info!(
                    phase = "P8",
                    file = %path.display(),
                    bytes = size,
                    "deleted"
                );
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tracing::info!(phase = "P8", file = %path.display(), "already gone");
            }
            Err(e) => {
                tracing::warn!(
                    phase = "P8",
                    file = %path.display(),
                    error = %e,
                    "cannot delete the file; the next run's P1 will remove it"
                );
            }
        }
    }
    tracing::info!(
        phase = "P8",
        freed = %util::fmt_bytes(freed),
        bytes = freed,
        "clean-up finished"
    );
    freed
}

/// Delete the dump and sidecar after a failure, when
/// `dump.keep_on_failure = false` (SPEC §9 "Clean-up after a failure").
pub fn discard_on_failure(dump_file: &Path, sidecar_file: &Path, keep_on_failure: bool) {
    if keep_on_failure {
        if dump_file.exists() {
            tracing::info!(
                phase = "P8",
                file = %dump_file.display(),
                "keeping the dump for `load --file` (dump.keep_on_failure = true)"
            );
        }
        return;
    }
    for path in [dump_file, sidecar_file] {
        match std::fs::remove_file(path) {
            Ok(()) => tracing::info!(
                phase = "P8",
                file = %path.display(),
                "deleted after the failure (dump.keep_on_failure = false)"
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!(
                phase = "P8",
                file = %path.display(),
                error = %e,
                "cannot delete the file"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deletes_both_files_and_reports_the_space() {
        let dir = tempfile::tempdir().unwrap();
        let dump = dir.path().join("utxo-20260101T000000Z.dat");
        let side = dir.path().join("utxo-20260101T000000Z.json");
        std::fs::write(&dump, vec![0u8; 100]).unwrap();
        std::fs::write(&side, vec![0u8; 20]).unwrap();
        let freed = run(&dump, &side);
        assert_eq!(freed, 120);
        assert!(!dump.exists());
        assert!(!side.exists());
    }

    #[test]
    fn missing_files_are_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let dump = dir.path().join("gone.dat");
        let side = dir.path().join("gone.json");
        assert_eq!(run(&dump, &side), 0);
    }

    #[test]
    fn keep_on_failure_leaves_the_files_alone() {
        let dir = tempfile::tempdir().unwrap();
        let dump = dir.path().join("utxo-20260101T000000Z.dat");
        let side = dir.path().join("utxo-20260101T000000Z.json");
        std::fs::write(&dump, b"a").unwrap();
        std::fs::write(&side, b"b").unwrap();
        discard_on_failure(&dump, &side, true);
        assert!(dump.exists());
        assert!(side.exists());
        discard_on_failure(&dump, &side, false);
        assert!(!dump.exists());
        assert!(!side.exists());
    }
}
