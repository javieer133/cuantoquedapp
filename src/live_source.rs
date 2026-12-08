//! Live Codex source for the long-running icon: keeps one `codex app-server` process alive
//! between polls and turns its answer into `LimitsEvent`s.
//!
//! Live data is a bonus over the session files, so every failure is silent here: the process
//! is dropped, the poll returns nothing, and the next poll starts a fresh process. The files
//! keep the report complete and show how old their data is.
//!
//! The executable is looked up again before each new process: Codex updates itself and
//! removes the folder of the old version, so a path kept from startup would fail forever.
use std::path::PathBuf;

use chrono::{DateTime, Utc};

use crate::{
    app_server::{AppServer, DEFAULT_TIMEOUT},
    binary_search::Locator,
    codex_binary::{Locations, find_codex_binary},
    debug_log::debug_log,
    live_codex::events_from_answer,
    reading::LimitsEvent,
};

pub struct LiveSource {
    locate: Locator,
    server: Option<AppServer>,
}

impl LiveSource {
    /// Looks for the native `codex` using the real environment.
    pub fn from_environment() -> Self {
        let locations = Locations::from_environment();
        Self::with_locator(Box::new(move || find_codex_binary(&locations)))
    }

    /// Always the same executable. `None` makes every poll return nothing.
    pub fn with_binary(binary: Option<PathBuf>) -> Self {
        Self::with_locator(Box::new(move || binary.clone()))
    }

    /// `locate` is asked each time a new process is needed; `None` means Codex is not found.
    pub fn with_locator(locate: Locator) -> Self {
        LiveSource {
            locate,
            server: None,
        }
    }

    /// Live events stamped with `now`, or an empty list if anything goes wrong.
    pub fn poll(&mut self, now: DateTime<Utc>) -> Vec<LimitsEvent> {
        if self.server.is_none() {
            let Some(binary) = (self.locate)() else {
                debug_log("codex: no executable found (set CUANTOQUEDAPP_CODEX)");
                return Vec::new();
            };
            match AppServer::start(&binary, DEFAULT_TIMEOUT) {
                Ok(server) => self.server = Some(server),
                Err(error) => {
                    debug_log(&format!("codex: {error}"));
                    return Vec::new();
                }
            }
        }
        let Some(server) = &mut self.server else {
            return Vec::new();
        };
        let events = match server.read_rate_limits(DEFAULT_TIMEOUT) {
            Ok(answer) => events_from_answer(&answer, now)
                // Not the error text: it could quote values from the answer.
                .inspect_err(|_| debug_log("codex: limits answer not understood"))
                .ok(),
            Err(error) => {
                debug_log(&format!("codex: {error}"));
                None
            }
        };
        if events.is_none() {
            // Dropping the client kills the process; the next poll starts a new one.
            self.server = None;
        }
        events.unwrap_or_default()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-11-20T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn temp_folder(name: &str) -> PathBuf {
        let folder =
            std::env::temp_dir().join(format!("cuantoquedapp-live-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        folder
    }

    /// A fake `codex` that answers one limits request and then exits, so the second poll
    /// finds a dead process.
    fn one_shot_codex(name: &str) -> PathBuf {
        let path = temp_folder(name).join("codex");
        write_one_shot_codex(&path, 42);
        path
    }

    fn write_one_shot_codex(path: &std::path::Path, used_percent: u32) {
        let script = r#"#!/bin/sh
while IFS= read -r line; do
  id=${line#*\"id\":}; id=${id%%,*}
  case "$line" in
    *'"method":"initialize"'*) echo "{\"id\":$id,\"result\":{}}" ;;
    *'"method":"account/rateLimits/read"'*)
      echo "{\"id\":$id,\"result\":{\"rateLimits\":{\"limitId\":\"codex\",\"primary\":{\"usedPercent\":USED,\"windowDurationMins\":300,\"resetsAt\":1795231411}}}}"
      exit 0 ;;
  esac
done
"#
        .replace("USED", &used_percent.to_string());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, script).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Where Codex keeps one downloaded version of its native binary.
    fn release(home: &std::path::Path, version: &str) -> PathBuf {
        home.join("packages/app-server-daemon/releases")
            .join(format!("{version}-aarch64-apple-darwin"))
    }

    /// A source that searches `home` like the app searches `~/.codex`.
    fn source_in(home: &std::path::Path) -> LiveSource {
        let locations = Locations {
            codex_home: Some(home.to_path_buf()),
            ..Locations::default()
        };
        LiveSource::with_locator(Box::new(move || find_codex_binary(&locations)))
    }

    fn used(events: &[LimitsEvent]) -> Option<f64> {
        Some(events.first()?.rate_limits.primary.as_ref()?.used_percent)
    }

    #[test]
    fn without_a_binary_every_poll_is_empty() {
        let mut source = LiveSource::with_binary(None);
        assert!(source.poll(now()).is_empty());
    }

    #[test]
    fn a_binary_that_cannot_start_is_silent() {
        let mut source =
            LiveSource::with_binary(Some(PathBuf::from("/nonexistent/cuantoquedapp/codex")));
        assert!(source.poll(now()).is_empty());
        assert!(source.poll(now()).is_empty());
    }

    #[test]
    fn a_failed_poll_restarts_the_process_on_the_next_one() {
        let binary = one_shot_codex("restart");
        let mut source = LiveSource::with_binary(Some(binary.clone()));

        let first = source.poll(now());
        assert_eq!(first.len(), 1);
        assert_eq!(
            first[0].rate_limits.primary.as_ref().unwrap().used_percent,
            42.0
        );

        // The process exited after answering: this poll fails silently and drops it...
        assert!(source.poll(now()).is_empty());
        assert!(source.server.is_none());
        // ...and the following one starts a fresh process that works again.
        assert_eq!(source.poll(now()).len(), 1);

        drop(source);
        let _ = std::fs::remove_dir_all(binary.parent().unwrap());
    }

    #[test]
    fn after_codex_updates_itself_the_new_version_is_used() {
        let home = temp_folder("update");
        let old = release(&home, "0.173.0");
        write_one_shot_codex(&old.join("bin/codex"), 42);
        let mut source = source_in(&home);
        assert_eq!(used(&source.poll(now())), Some(42.0));

        // Codex installs a new version and removes the old folder, as its updater does.
        write_one_shot_codex(&release(&home, "0.174.0").join("bin/codex"), 7);
        std::fs::remove_dir_all(&old).unwrap();

        // The old process is gone: this poll fails and drops it...
        assert!(source.poll(now()).is_empty());
        // ...and the next one starts the new version instead of the removed path.
        assert_eq!(used(&source.poll(now())), Some(7.0));

        drop(source);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn codex_installed_after_startup_is_found() {
        let home = temp_folder("late-install");
        let mut source = source_in(&home);
        assert!(source.poll(now()).is_empty(), "nothing installed yet");

        write_one_shot_codex(&release(&home, "0.174.0").join("bin/codex"), 15);
        assert_eq!(used(&source.poll(now())), Some(15.0));

        drop(source);
        let _ = std::fs::remove_dir_all(&home);
    }
}
