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
//! `humans` comes from CS2's `status` ([`humans`]), `null` when it could not
//! be told. Written on every heartbeat; by [`keep_fresh`] whenever nothing
//! has written it for 40 s (the portal is unreachable); and as `"loading"`
//! right after a `load_match`/`load_backup` ([`MatchStateFile::loading`]),
//! so a match just loaded counts at once. A stale file means the agent is
//! not running — which the helper treats as "unknown". Replaced by rename
//! (one writer at a time, unique temp names); a failed write only costs
//! freshness.

use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::rcon;

/// How often [`keep_fresh`] looks whether the file needs refreshing.
const TICK: Duration = Duration::from_secs(15);
/// ... and refreshes it when nothing has written it for this long. With
/// RCON's own timeouts the file is never more than ~55 s old while the agent
/// runs (the helper's limit is 75 s).
const REFRESH_AFTER: Duration = Duration::from_secs(40);
/// After a `load_match`/`load_backup`, a reading of "no match" (or no
/// answer) is reported as `"loading"` for this long: MatchZy may not have
/// fetched the config yet, and a heartbeat that asked before the load must
/// not overwrite it with "idle".
const LOADING_GRACE: Duration = Duration::from_secs(60);
pub const LOADING: &str = "loading";

#[derive(Default)]
struct Writes {
    last: Option<Instant>,
    loaded_at: Option<Instant>,
    seq: u64,
}

pub struct MatchStateFile {
    path: PathBuf,
    /// Held across the whole write: one writer at a time.
    writes: Mutex<Writes>,
}

impl MatchStateFile {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            writes: Mutex::new(Writes::default()),
        }
    }

    /// Write what one look at the server showed. Silently does nothing on a
    /// host without the helper's run directory.
    pub fn record(&self, rcon_ok: bool, get5_status: Option<&Value>, status_output: Option<&str>) {
        let mut writes = self.writes.lock().unwrap_or_else(|e| e.into_inner());
        let mut doc = document(rcon_ok, get5_status, status_output, unix_now());
        let loading = writes
            .loaded_at
            .is_some_and(|at| at.elapsed() < LOADING_GRACE);
        if loading && rcon_ok && matches!(doc["gamestate"].as_str(), None | Some("none")) {
            doc["gamestate"] = json!(LOADING);
        }
        self.write(&mut writes, &doc);
    }

    /// A match (or backup) was just loaded: say so now, not at the next
    /// heartbeat.
    pub fn loading(&self) {
        let mut writes = self.writes.lock().unwrap_or_else(|e| e.into_inner());
        writes.loaded_at = Some(Instant::now());
        let doc = json!({
            "written_at": unix_now(),
            "rcon_ok": true,
            "gamestate": LOADING,
            "humans": null,
        });
        self.write(&mut writes, &doc);
    }

    fn write(&self, writes: &mut Writes, doc: &Value) {
        if !self.enabled() {
            return;
        }
        writes.seq += 1;
        let tmp =
            self.path
                .with_extension(format!("json.{}.{}.tmp", std::process::id(), writes.seq));
        let written = std::fs::write(&tmp, format!("{doc}\n"))
            .and_then(|()| std::fs::rename(&tmp, &self.path));
        match written {
            Ok(()) => writes.last = Some(Instant::now()),
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                tracing::debug!(error = %e, path = %self.path.display(), "could not write the match state");
            }
        }
    }

    /// No helper run directory (not a LinuxGSM host): nobody reads it.
    fn enabled(&self) -> bool {
        self.path.parent().is_some_and(std::path::Path::is_dir)
    }

    fn due(&self) -> bool {
        self.writes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last
            .is_none_or(|at| at.elapsed() >= REFRESH_AFTER)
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

/// Humans connected, from CS2's `status`: the humans count of the
/// `players : 2 humans, 1 bots (12 max) …` line (bots, and GOTV if CS2
/// counts it as one, are not humans); without that line, the rows of the
/// player table (`id time ping loss state rate adr name` … `#end`) whose
/// address is an `IPv4:port` — bots (`BOT`), GOTV/CSTV (no network
/// address) and the `[NoChan]` placeholder have none. `None` when there is
/// neither.
pub fn humans(status_output: &str) -> Option<u32> {
    let from_summary = status_output.lines().find_map(|line| {
        let rest = line.trim_start().strip_prefix("players")?;
        let rest = rest.trim_start().strip_prefix(':')?.trim_start();
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        let after = rest[digits.len()..].trim_start();
        if after.starts_with("human") {
            digits.parse().ok()
        } else {
            None
        }
    });
    from_summary.or_else(|| humans_from_table(status_output))
}

fn humans_from_table(status_output: &str) -> Option<u32> {
    let mut lines = status_output.lines();
    lines.find(|line| {
        let cols: Vec<&str> = line.split_whitespace().collect();
        cols.starts_with(&["id", "time", "ping", "loss", "state"]) && cols.contains(&"name")
    })?;
    let mut count = 0u32;
    for line in lines {
        let cols: Vec<&str> = line.split_whitespace().collect();
        match cols.as_slice() {
            [first, ..] if first.starts_with("#end") => break,
            [id, ..] if id.chars().all(|c| c.is_ascii_digit()) => {
                // Only the columns before the quoted name: a name can say
                // anything.
                let head = line.split('\'').next().unwrap_or("");
                if head.split_whitespace().any(is_ipv4_port) {
                    count += 1;
                }
            }
            _ => {}
        }
    }
    Some(count)
}

/// `203.0.113.9:27005`: four octets, a port.
fn is_ipv4_port(s: &str) -> bool {
    let Some((ip, port)) = s.split_once(':') else {
        return false;
    };
    let octets: Vec<&str> = ip.split('.').collect();
    octets.len() == 4
        && octets
            .iter()
            .all(|o| !o.is_empty() && o.len() <= 3 && o.parse::<u8>().is_ok())
        && !port.is_empty()
        && port.parse::<u16>().is_ok()
}

/// Keep the file fresh while no heartbeat writes it (no portal connection,
/// or a heartbeat interval longer than ours).
pub async fn keep_fresh(
    file: std::sync::Arc<MatchStateFile>,
    rcon_addr: String,
    rcon_password: String,
) {
    loop {
        tokio::time::sleep(TICK).await;
        if !file.enabled() || !file.due() {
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
    fn humans_from_the_table_without_a_players_line() {
        let table = "map : de_mirage\n\
  id     time ping loss      state   rate adr name\n\
65535 [NoChan]    0    0 challenging      0unknown ''\n\
  0     BOT    0    0     active      0 BOT 'Kyle'\n\
  1  00:10    0    0     active      0 BOT 'GOTV'\n\
  4  12:01    0    0     active      0 loopback 'CSTV'\n\
  5  12:01    0    0     active      0 0 'SourceTV'\n\
  6  00:03   80    0 connecting      0 'Named 10.0.0.1:27015'\n\
  2  05:23   31    0     active 786432 203.0.113.9:27005 'Player One'\n\
  3  00:12   58    2     active 786432 198.51.100.4:27005 'BOT fan'\n\
#end\n";
        assert_eq!(humans(table), Some(2));
        let empty = "  id     time ping loss      state   rate adr name\n#end\n";
        assert_eq!(humans(empty), Some(0));
        assert!(is_ipv4_port("203.0.113.9:27005"));
        for not in [
            "BOT",
            "loopback",
            "0",
            "1.2.3:4",
            "1.2.3.4",
            "1.2.3.400:5",
            "1.2.3.4:",
            "[::1]:27005",
        ] {
            assert!(!is_ipv4_port(not), "{not}");
        }
        // The summary line wins when there is one.
        assert_eq!(
            humans(&format!("players : 5 humans, 0 bots (10 max)\n{table}")),
            Some(5)
        );
    }

    #[test]
    fn a_load_is_recorded_at_once_and_not_overwritten_by_a_stale_idle() {
        let dir = std::env::temp_dir().join(format!("match-state-test-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("match-state.json");
        let read =
            || -> Value { serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap() };
        let file = MatchStateFile::new(path.clone());
        file.loading();
        assert_eq!(read()["gamestate"], "loading");
        // A heartbeat that asked before MatchZy had the match.
        file.record(
            true,
            Some(&json!({"gamestate": "none"})),
            Some("players : 0 humans, 0 bots"),
        );
        assert_eq!(read()["gamestate"], "loading");
        assert_eq!(read()["humans"], 0);
        // What MatchZy says once it has it.
        file.record(true, Some(&json!({"gamestate": "warmup"})), None);
        assert_eq!(read()["gamestate"], "warmup");
        // RCON down stays unknown, not "loading".
        file.record(false, None, None);
        assert_eq!(read()["gamestate"], Value::Null);
        std::fs::remove_dir_all(&dir).unwrap();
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
        let leftovers = std::fs::read_dir(&dir)
            .unwrap()
            .filter(|e| e.as_ref().unwrap().file_name() != "match-state.json")
            .count();
        assert_eq!(leftovers, 0);
        assert!(!file.due());
        std::fs::remove_dir_all(&dir).unwrap();

        let missing = MatchStateFile::new(dir.join("nope").join("match-state.json"));
        missing.record(true, None, None);
        assert!(!dir.exists());
    }
}
