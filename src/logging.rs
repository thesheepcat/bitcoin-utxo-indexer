//! Per-run log file plus stderr, with retention (SPEC §12).

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use time::macros::format_description;
use time::OffsetDateTime;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::fmt::time::UtcTime;
use tracing_subscriber::prelude::*;

use crate::config::Config;
use crate::err;
use crate::exit::{code, AppResult, Phase};
use crate::util;

/// The per-run log file, if one was created.
#[derive(Debug, Clone)]
pub struct LogHandle {
    pub file: Option<PathBuf>,
}

/// A writer that shares one append-mode file handle across threads.
struct SharedFile(Arc<std::fs::File>);

impl Write for SharedFile {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        (&*self.0).write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        (&*self.0).flush()
    }
}

fn level_filter(level: &str) -> LevelFilter {
    match level {
        "error" => LevelFilter::ERROR,
        "warn" => LevelFilter::WARN,
        "debug" => LevelFilter::DEBUG,
        _ => LevelFilter::INFO,
    }
}

/// Install the tracing subscriber.
///
/// `with_file` is true for the commands that write a per-run log file: `run`,
/// `load` and `swap`. The others log to stderr only.
pub fn init(cfg: &Config, with_file: bool, started: OffsetDateTime) -> AppResult<LogHandle> {
    let filter = level_filter(&cfg.logging.level);
    let json = cfg.logging.format == "json";
    let timer = UtcTime::new(format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    ));

    let mut layers: Vec<
        Box<dyn tracing_subscriber::Layer<tracing_subscriber::Registry> + Send + Sync>,
    > = Vec::new();

    if json {
        layers.push(
            tracing_subscriber::fmt::layer()
                .json()
                .flatten_event(true)
                .with_timer(timer.clone())
                .with_target(true)
                .with_writer(std::io::stderr)
                .boxed(),
        );
    } else {
        layers.push(
            tracing_subscriber::fmt::layer()
                .with_timer(timer.clone())
                .with_target(false)
                .with_ansi(false)
                .with_writer(std::io::stderr)
                .boxed(),
        );
    }

    let mut handle = LogHandle { file: None };

    if with_file {
        prepare_dir(&cfg.logging.dir)?;
        rotate(&cfg.logging.dir, cfg.logging.keep_runs)?;
        let path = cfg
            .logging
            .dir
            .join(format!("run-{}.log", util::fmt_compact(started)));
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| {
                err!(
                    code::CONFIG,
                    Phase::Start,
                    "cannot create log file {}: {}",
                    path.display(),
                    e
                )
            })?;
        let file = Arc::new(file);
        let make = move || SharedFile(Arc::clone(&file));
        if json {
            layers.push(
                tracing_subscriber::fmt::layer()
                    .json()
                    .flatten_event(true)
                    .with_timer(timer)
                    .with_target(true)
                    .with_writer(make)
                    .boxed(),
            );
        } else {
            layers.push(
                tracing_subscriber::fmt::layer()
                    .with_timer(timer)
                    .with_target(false)
                    .with_ansi(false)
                    .with_writer(make)
                    .boxed(),
            );
        }
        handle.file = Some(path);
    }

    tracing_subscriber::registry()
        .with(layers)
        .with(filter)
        .init();

    Ok(handle)
}

fn prepare_dir(dir: &Path) -> AppResult<()> {
    if !dir.exists() {
        std::fs::create_dir_all(dir).map_err(|e| {
            err!(
                code::CONFIG,
                Phase::Start,
                "cannot create log directory {}: {}",
                dir.display(),
                e
            )
        })?;
    }
    if !dir.is_dir() {
        return Err(err!(
            code::CONFIG,
            Phase::Start,
            "log directory {} is not a directory",
            dir.display()
        ));
    }
    Ok(())
}

/// Delete the oldest `run-*.log` files so that at most `keep_runs` remain once
/// the new one has been created (SPEC §12 "Retention").
pub fn rotate(dir: &Path, keep_runs: usize) -> AppResult<Vec<PathBuf>> {
    let mut names = existing_run_logs(dir)?;
    names.sort();
    let keep_existing = keep_runs.saturating_sub(1);
    let mut removed = Vec::new();
    if names.len() > keep_existing {
        let drop_count = names.len() - keep_existing;
        for path in names.into_iter().take(drop_count) {
            match std::fs::remove_file(&path) {
                Ok(()) => removed.push(path),
                Err(e) => {
                    return Err(err!(
                        code::CONFIG,
                        Phase::Start,
                        "cannot delete old log file {}: {}",
                        path.display(),
                        e
                    ))
                }
            }
        }
    }
    Ok(removed)
}

fn existing_run_logs(dir: &Path) -> AppResult<Vec<PathBuf>> {
    let mut out = Vec::new();
    let entries = std::fs::read_dir(dir).map_err(|e| {
        err!(
            code::CONFIG,
            Phase::Start,
            "cannot list log directory {}: {}",
            dir.display(),
            e
        )
    })?;
    for entry in entries {
        let entry = entry.map_err(|e| {
            err!(
                code::CONFIG,
                Phase::Start,
                "cannot list log directory {}: {}",
                dir.display(),
                e
            )
        })?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with("run-") && name.ends_with(".log") {
            out.push(entry.path());
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch(dir: &Path, name: &str) {
        std::fs::write(dir.join(name), b"x").unwrap();
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn rotation_keeps_the_newest_minus_one() {
        let dir = tempfile::tempdir().unwrap();
        for i in 1..=5 {
            touch(dir.path(), &format!("run-2026010{}T000000Z.log", i));
        }
        touch(dir.path(), "other.txt");
        // keep_runs = 3 leaves room for 2 existing files plus the new one.
        let removed = rotate(dir.path(), 3).unwrap();
        assert_eq!(removed.len(), 3);
        assert_eq!(
            names(dir.path()),
            vec![
                "other.txt".to_string(),
                "run-20260104T000000Z.log".to_string(),
                "run-20260105T000000Z.log".to_string(),
            ]
        );
    }

    #[test]
    fn rotation_with_keep_runs_one_removes_everything() {
        let dir = tempfile::tempdir().unwrap();
        for i in 1..=3 {
            touch(dir.path(), &format!("run-2026010{}T000000Z.log", i));
        }
        let removed = rotate(dir.path(), 1).unwrap();
        assert_eq!(removed.len(), 3);
        assert!(names(dir.path()).is_empty());
    }

    #[test]
    fn rotation_is_a_noop_when_under_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "run-20260101T000000Z.log");
        let removed = rotate(dir.path(), 12).unwrap();
        assert!(removed.is_empty());
        assert_eq!(names(dir.path()).len(), 1);
    }

    #[test]
    fn rotation_ignores_unrelated_files() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "notes.md");
        touch(dir.path(), "run-20260101T000000Z.log.gz");
        touch(dir.path(), "xrun-20260101T000000Z.log");
        let removed = rotate(dir.path(), 1).unwrap();
        assert!(removed.is_empty());
        assert_eq!(names(dir.path()).len(), 3);
    }

    #[test]
    fn level_filter_mapping() {
        assert_eq!(level_filter("error"), LevelFilter::ERROR);
        assert_eq!(level_filter("warn"), LevelFilter::WARN);
        assert_eq!(level_filter("info"), LevelFilter::INFO);
        assert_eq!(level_filter("debug"), LevelFilter::DEBUG);
    }
}
