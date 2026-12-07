//! The `install-timer` command (SPEC §13.2).

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::config::{self, Config};
use crate::exit::{code, AppResult, Phase};
use crate::{bail_app, err};

/// Where the units live.
pub const SYSTEMD_DIR: &str = "/etc/systemd/system";
pub const SERVICE_NAME: &str = "utxoset-snapshot.service";
pub const TIMER_NAME: &str = "utxoset-snapshot.timer";

/// The `OnCalendar` expression for a weekday and `HH:MM`, always UTC.
pub fn on_calendar(day: &str, time: &str) -> Option<String> {
    let abbr = config::weekday_systemd(day)?;
    let (h, m) = config::parse_hh_mm(time)?;
    Some(format!("{} *-*-* {:02}:{:02}:00 UTC", abbr, h, m))
}

/// The full timer unit file.
pub fn timer_unit(day: &str, time: &str) -> Option<String> {
    let on_calendar = on_calendar(day, time)?;
    Some(format!(
        "[Unit]\n\
         Description=Weekly UTXO set snapshot\n\
         \n\
         [Timer]\n\
         OnCalendar={}\n\
         Persistent=true\n\
         Unit={}\n\
         \n\
         [Install]\n\
         WantedBy=timers.target\n",
        on_calendar, SERVICE_NAME
    ))
}

/// Run `install-timer`.
pub fn install(cfg: &Config) -> AppResult<()> {
    install_in(cfg, Path::new(SYSTEMD_DIR), true)
}

/// The same, with the unit directory and `systemctl` calls made optional so
/// the behaviour can be tested without touching the real system.
pub fn install_in(cfg: &Config, systemd_dir: &Path, run_systemctl: bool) -> AppResult<()> {
    // 1. Must run as root.
    if !nix::unistd::geteuid().is_root() {
        bail_app!(
            code::CONFIG,
            Phase::Start,
            "install-timer must run as root (try: sudo utxoset-snapshot install-timer)"
        );
    }

    // 2. Read and validate [schedule]: already done by config validation.
    let unit = timer_unit(&cfg.schedule.day, &cfg.schedule.time).ok_or_else(|| {
        err!(
            code::CONFIG,
            Phase::Start,
            "invalid [schedule]: day {:?}, time {:?}",
            cfg.schedule.day,
            cfg.schedule.time
        )
    })?;

    // 3. The service unit must already be installed.
    let service_path = systemd_dir.join(SERVICE_NAME);
    if !service_path.exists() {
        bail_app!(
            code::CONFIG,
            Phase::Start,
            "{} does not exist: install the service unit first (deploy/{})",
            service_path.display(),
            SERVICE_NAME
        );
    }

    // 4. Write the timer unit with mode 0644.
    let timer_path = systemd_dir.join(TIMER_NAME);
    write_unit(&timer_path, &unit)?;
    tracing::info!(
        phase = "start",
        file = %timer_path.display(),
        on_calendar = %on_calendar(&cfg.schedule.day, &cfg.schedule.time).unwrap_or_default(),
        "timer unit written"
    );

    if !run_systemctl {
        return Ok(());
    }

    // 5. Reload systemd and enable the timer.
    systemctl(&["daemon-reload"])?;
    systemctl(&["enable", "--now", TIMER_NAME])?;

    // 6. Print the next run time.
    match Command::new("systemctl")
        .args(["list-timers", TIMER_NAME, "--no-pager"])
        .output()
    {
        Ok(out) => {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                if !line.trim().is_empty() {
                    println!("{}", line);
                }
            }
        }
        Err(e) => tracing::warn!(
            phase = "start",
            error = %e,
            "cannot run `systemctl list-timers`"
        ),
    }
    Ok(())
}

fn write_unit(path: &PathBuf, contents: &str) -> AppResult<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let tmp = path.with_extension("timer.tmp");
    {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o644)
            .open(&tmp)
            .map_err(|e| {
                err!(
                    code::CONFIG,
                    Phase::Start,
                    "cannot create {}: {}",
                    tmp.display(),
                    e
                )
            })?;
        f.write_all(contents.as_bytes()).map_err(|e| {
            err!(
                code::CONFIG,
                Phase::Start,
                "cannot write {}: {}",
                tmp.display(),
                e
            )
        })?;
        f.sync_all().map_err(|e| {
            err!(
                code::CONFIG,
                Phase::Start,
                "cannot fsync {}: {}",
                tmp.display(),
                e
            )
        })?;
    }
    // Make sure the mode is right even if the file already existed.
    std::fs::set_permissions(&tmp, std::os::unix::fs::PermissionsExt::from_mode(0o644)).map_err(
        |e| {
            err!(
                code::CONFIG,
                Phase::Start,
                "cannot set the mode of {}: {}",
                tmp.display(),
                e
            )
        },
    )?;
    std::fs::rename(&tmp, path).map_err(|e| {
        err!(
            code::CONFIG,
            Phase::Start,
            "cannot install {}: {}",
            path.display(),
            e
        )
    })?;
    Ok(())
}

fn systemctl(args: &[&str]) -> AppResult<()> {
    let out = Command::new("systemctl").args(args).output().map_err(|e| {
        err!(
            code::CONFIG,
            Phase::Start,
            "cannot run `systemctl {}`: {}",
            args.join(" "),
            e
        )
    })?;
    if !out.status.success() {
        bail_app!(
            code::CONFIG,
            Phase::Start,
            "`systemctl {}` failed: {}{}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim(),
            String::from_utf8_lossy(&out.stdout).trim()
        );
    }
    tracing::info!(phase = "start", command = %format!("systemctl {}", args.join(" ")), "ok");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn on_calendar_for_every_day() {
        let expect = [
            ("monday", "Mon *-*-* 03:00:00 UTC"),
            ("tuesday", "Tue *-*-* 03:00:00 UTC"),
            ("wednesday", "Wed *-*-* 03:00:00 UTC"),
            ("thursday", "Thu *-*-* 03:00:00 UTC"),
            ("friday", "Fri *-*-* 03:00:00 UTC"),
            ("saturday", "Sat *-*-* 03:00:00 UTC"),
            ("sunday", "Sun *-*-* 03:00:00 UTC"),
        ];
        for (day, want) in expect {
            assert_eq!(on_calendar(day, "03:00").as_deref(), Some(want), "{}", day);
        }
    }

    #[test]
    fn on_calendar_times() {
        assert_eq!(
            on_calendar("sunday", "00:00").as_deref(),
            Some("Sun *-*-* 00:00:00 UTC")
        );
        assert_eq!(
            on_calendar("sunday", "23:59").as_deref(),
            Some("Sun *-*-* 23:59:00 UTC")
        );
        assert_eq!(
            on_calendar("friday", "09:05").as_deref(),
            Some("Fri *-*-* 09:05:00 UTC")
        );
    }

    #[test]
    fn on_calendar_rejects_bad_input() {
        assert!(on_calendar("someday", "03:00").is_none());
        assert!(on_calendar("sunday", "3:00").is_none());
        assert!(on_calendar("sunday", "24:00").is_none());
        assert!(on_calendar("Sunday", "03:00").is_none());
    }

    #[test]
    fn timer_unit_matches_the_spec() {
        let unit = timer_unit("sunday", "03:00").unwrap();
        assert_eq!(
            unit,
            "[Unit]\n\
             Description=Weekly UTXO set snapshot\n\
             \n\
             [Timer]\n\
             OnCalendar=Sun *-*-* 03:00:00 UTC\n\
             Persistent=true\n\
             Unit=utxoset-snapshot.service\n\
             \n\
             [Install]\n\
             WantedBy=timers.target\n"
        );
        // No [Install] section in the service unit, and none missing here.
        assert!(unit.contains("WantedBy=timers.target"));
        assert!(unit.contains("Persistent=true"));
    }

    #[test]
    fn deployed_service_unit_has_the_expected_shape() {
        let service = include_str!("../deploy/utxoset-snapshot.service");
        assert!(service.contains("Type=oneshot"));
        assert!(service.contains("SuccessExitStatus=10 11"));
        assert!(service.contains("TimeoutStartSec=6h"));
        assert!(service.contains("LogsDirectory=utxoset-snapshot"));
        assert!(
            !service.contains("[Install]"),
            "the service unit has no [Install] section; the timer starts it"
        );
    }

    #[test]
    fn install_requires_root() {
        // The test process is not root in normal CI, so this must be refused
        // before anything is written.
        if nix::unistd::geteuid().is_root() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let table: toml::Table =
            toml::from_str(include_str!("../deploy/config.example.toml")).unwrap();
        let cfg: Config = toml::Value::Table(table).try_into().unwrap();
        let e = install_in(&cfg, dir.path(), false).unwrap_err();
        assert_eq!(e.code, code::CONFIG);
        assert!(e.message.contains("must run as root"), "{}", e);
        assert!(
            std::fs::read_dir(dir.path()).unwrap().next().is_none(),
            "nothing may be written when not root"
        );
    }

    #[test]
    fn unit_file_is_written_with_mode_0644() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(TIMER_NAME);
        write_unit(&path, "hello\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "hello\n");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644, "mode was {:o}", mode);
        // Overwriting keeps the mode.
        write_unit(&path, "again\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "again\n");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
        // No temporary file is left behind.
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left, vec![TIMER_NAME.to_string()]);
    }
}
