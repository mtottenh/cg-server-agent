//! `match-state.json`: what the update helper looks at before it stops or
//! restarts the server from cron or by hand (README, "Match guard").
//!
//! The helper has no RCON and must not get it; the agent already asks
//! MatchZy every heartbeat. So the agent writes what it saw into the run
//! directory it shares with the helper:
//!
//! ```json
//! {"written_at": 1764979200, "rcon_ok": true, "gamestate": "none", "humans": 0}
//! ```
//!
//! `gamestate` is `get5_status`'s, `null` when MatchZy did not answer;
//! `humans` comes from the `players : N humans, …` line of CS2's `status`,
//! `null` when there was none. Written on every heartbeat, and every 30 s by
//! [`keep_fresh`] while no heartbeat does it (the portal is unreachable), so
//! a stale file means the agent is not running — which the helper treats as
//! "unknown". Replaced by rename; a failed write only costs freshness.

use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::rcon;

/// How often the file is refreshed when no heartbeat has done it.
const REFRESH: Duration = Duration::from_secs(30);

pub struct MatchStateFile {
    path: PathBuf,
    last_write: Mutex<Option<Instant>>,
}

impl MatchStateFile {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            last_write: Mutex::new(None),
        }
    }

    /// Write what one look at the server showed. Silently does nothing on a
    /// host without the helper's run directory.
    pub fn record(&self, rcon_ok: bool, get5_status: Option<&Value>, status_output: Option<&str>) {
        let Some(dir) = self.path.parent() else {
            return;
        };
        if !dir.is_dir() {
            return;
        }
        let doc = document(rcon_ok, get5_status, status_output, unix_now());
        let tmp = self.path.with_extension("json.tmp");
        let written = std::fs::write(&tmp, format!("{doc}\n"))
            .and_then(|()| std::fs::rename(&tmp, &self.path));
        match written {
            Ok(()) => {
                *self.last_write.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
            }
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                tracing::debug!(error = %e, path = %self.path.display(), "could not write the match state");
            }
        }
    }

    fn due(&self) -> bool {
        self.last_write
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_none_or(|at| at.elapsed() >= REFRESH + Duration::from_secs(15))
    }
}

/// The file's content.
pub fn document(
    rcon_ok: bool,
    get5_status: Option<&Value>,
    status_output: Option<&str>,
    written_at: u64,
) -> Value {
    let gamestate = if rcon_ok {
        get5_status
            .and_then(|s| s.get("gamestate"))
            .and_then(Value::as_str)
    } else {
        None
    };
    let humans = if rcon_ok {
        status_output.and_then(humans)
    } else {
        None
    };
    json!({
        "written_at": written_at,
        "rcon_ok": rcon_ok,
        "gamestate": gamestate,
        "humans": humans,
    })
}

/// Humans connected, from the `players : 2 humans, 1 bots (12 max) …` line
/// of CS2's `status`. `None` when there is no such line.
pub fn humans(status_output: &str) -> Option<u32> {
    status_output.lines().find_map(|line| {
        let rest = line.trim_start().strip_prefix("players")?;
        let rest = rest.trim_start().strip_prefix(':')?.trim_start();
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        let after = rest[digits.len()..].trim_start();
        if after.starts_with("human") {
            digits.parse().ok()
        } else {
            None
        }
    })
}

/// Keep the file fresh while no heartbeat writes it (no portal connection,
/// or a heartbeat interval longer than ours).
pub async fn keep_fresh(
    file: std::sync::Arc<MatchStateFile>,
    rcon_addr: String,
    rcon_password: String,
) {
    loop {
        tokio::time::sleep(REFRESH).await;
        // No helper run directory (not a LinuxGSM host): nobody reads it.
        if !file.due() || !file.path.parent().is_some_and(std::path::Path::is_dir) {
            continue;
        }
        match rcon::exec(&rcon_addr, &rcon_password, "get5_status").await {
            Ok(output) => {
                let status = crate::run::extract_json(&output);
                let status_output = rcon::exec(&rcon_addr, &rcon_password, "status").await.ok();
                file.record(true, status.as_ref(), status_output.as_deref());
            }
            Err(_) => file.record(false, None, None),
        }
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CS2_STATUS: &str = "hostname: CS2 10 Mans #1\n\
version : 1.40.7.3/14073 10529 secure  public\n\
map     : de_ancient\n\
players : 2 humans, 1 bots (12 max) (not hibernating) (unreserved)\n\
\n\
  id     time ping loss      state   rate adr name\n\
  0     BOT    0    0     active      0 BOT 'Kyle'\n\
#end\n";

    #[test]
    fn humans_from_the_players_line() {
        assert_eq!(humans(CS2_STATUS), Some(2));
        assert_eq!(
            humans("players  : 0 humans, 0 bots (10 max) (hibernating)"),
            Some(0)
        );
        assert_eq!(humans("players : 1 human, 0 bots (10/0 max)"), Some(1));
        assert_eq!(humans("map : de_mirage\n#end"), None);
        assert_eq!(humans("players : lots"), None);
    }

    #[test]
    fn document_shapes() {
        let idle = json!({"gamestate": "none", "matchid": ""});
        assert_eq!(
            document(true, Some(&idle), Some(CS2_STATUS), 42),
            json!({"written_at": 42, "rcon_ok": true, "gamestate": "none", "humans": 2})
        );
        assert_eq!(
            document(true, None, None, 42),
            json!({"written_at": 42, "rcon_ok": true, "gamestate": null, "humans": null})
        );
        assert_eq!(
            document(false, Some(&idle), Some(CS2_STATUS), 42),
            json!({"written_at": 42, "rcon_ok": false, "gamestate": null, "humans": null})
        );
    }

    #[test]
    fn record_writes_by_rename_and_skips_a_missing_dir() {
        let dir = std::env::temp_dir().join(format!("match-state-test-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = MatchStateFile::new(dir.join("match-state.json"));
        assert!(file.due());
        file.record(true, Some(&json!({"gamestate": "live"})), None);
        let doc: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("match-state.json")).unwrap())
                .unwrap();
        assert_eq!(doc["gamestate"], "live");
        assert!(!dir.join("match-state.json.tmp").exists());
        assert!(!file.due());
        std::fs::remove_dir_all(&dir).unwrap();

        let missing = MatchStateFile::new(dir.join("nope").join("match-state.json"));
        missing.record(true, None, None);
        assert!(!dir.exists());
    }
}
