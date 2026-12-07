//! The run phases P1-P8 (SPEC §9).

pub mod block_dates;
pub mod cleanup;
pub mod dump;
pub mod finalize;
pub mod load;
pub mod precheck;
pub mod swap;
pub mod verify;

use std::time::Duration;

/// How long each phase took, for the summary line (SPEC §12).
#[derive(Debug, Default, Clone, Copy)]
pub struct Timings {
    pub dump: Option<Duration>,
    pub dates: Option<Duration>,
    pub load: Option<Duration>,
    pub indexes: Option<Duration>,
    pub total: Duration,
}

impl Timings {
    /// Render the trailing part of the summary line, e.g.
    /// `dump 14m, dates 3m, load 11m, indexes 12m, total 41m`.
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if let Some(d) = self.dump {
            parts.push(format!("dump {}", crate::util::fmt_duration(d)));
        }
        if let Some(d) = self.dates {
            parts.push(format!("dates {}", crate::util::fmt_duration(d)));
        }
        if let Some(d) = self.load {
            parts.push(format!("load {}", crate::util::fmt_duration(d)));
        }
        if let Some(d) = self.indexes {
            parts.push(format!("indexes {}", crate::util::fmt_duration(d)));
        }
        parts.push(format!("total {}", crate::util::fmt_duration(self.total)));
        parts.join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_line_shape() {
        let t = Timings {
            dump: Some(Duration::from_secs(14 * 60)),
            dates: Some(Duration::from_secs(3 * 60)),
            load: Some(Duration::from_secs(11 * 60)),
            indexes: Some(Duration::from_secs(12 * 60)),
            total: Duration::from_secs(41 * 60),
        };
        assert_eq!(
            t.summary(),
            "dump 14m, dates 3m, load 11m, indexes 12m, total 41m"
        );
    }

    #[test]
    fn summary_line_skips_phases_that_did_not_run() {
        let t = Timings {
            dates: Some(Duration::from_secs(60)),
            total: Duration::from_secs(120),
            ..Default::default()
        };
        assert_eq!(t.summary(), "dates 1m, total 2m");
    }
}
