//! Finds the Codex conversation running in a pane, so it can be resumed after
//! a restart even when Codex's own hook cannot say which pane it belongs to.
//!
//! The hook is the normal source of a pane's session id, but interactive Codex
//! runs hooks inside a shared background `codex app-server`. That process
//! inherits the environment of whichever terminal first started it, so the
//! hook either has no pane id at all (started outside Vrspi) or the *same*
//! pane id for every Codex session on the machine (started inside one pane).
//! Either way the hook cannot attribute a session to a pane.
//!
//! Codex does record every conversation as
//! `$CODEX_HOME/sessions/YYYY/MM/DD/rollout-<time>-<id>.jsonl`, and the id is a
//! UUIDv7, so its first 48 bits are the creation time in Unix milliseconds.
//! Interactive Codex creates that file at startup or, under the shared
//! app-server, only when the first prompt is sent. So a pane is looked up when
//! its Codex appears and again each time a turn ends, and its conversation is
//! the interactive session in the pane's directory, created since the process
//! appeared, that was written most recently: the turn that just ended wrote
//! it. File names alone rule out everything older; only the remaining few
//! files are opened, and only their first line is read.
//!
//! Each lookup is a few directory reads on a short-lived thread, off the
//! render and detection paths, and lookups stop once the pane has its id.

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Hook source the discovered session is recorded under, so a restore resumes
/// it exactly as it would a hook-reported one.
pub(crate) const SOURCE: &str = "herdr:codex";
pub(crate) const AGENT: &str = "codex";

/// How far before the process was seen a session may have been created. The
/// detector polls, so the process is usually seen a little *before* Codex has
/// created its session, but a slow poll can see it after.
const EARLIEST_BEFORE_DETECTION: Duration = Duration::from_secs(10);
/// Allowance for a clock or file timestamp slightly ahead of this one.
const CLOCK_SLACK: Duration = Duration::from_secs(5);
/// Day directories searched at most, so a Codex left open for weeks does not
/// turn one lookup into a long walk.
const MAX_DAYS: i64 = 8;
/// The first line holds the session metadata, including the full system
/// instructions, so it can be tens of kilobytes; anything past this is not a
/// rollout we understand.
const MAX_META_LINE_BYTES: u64 = 1024 * 1024;
/// When one lookup looks, measured from its start. The later tries cover a
/// rollout that is created or flushed a moment after the trigger.
pub(crate) const ATTEMPTS: [Duration; 3] = [
    Duration::from_millis(300),
    Duration::from_millis(1500),
    Duration::from_secs(4),
];

/// A Codex pane still waiting for its session id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingPane {
    /// Directory Codex was started in.
    pub cwd: PathBuf,
    /// When the pane's Codex process was first seen, Unix milliseconds.
    pub detected_at_ms: u64,
}

/// An interactive Codex session found on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Candidate {
    pub id: String,
    pub created_at_ms: u64,
    pub cwd: PathBuf,
    /// When Codex last wrote the conversation, Unix milliseconds.
    pub modified_at_ms: u64,
}

/// `$CODEX_HOME`, or `~/.codex` when it is not set.
pub(crate) fn codex_home() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("CODEX_HOME").filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(home));
    }
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(|home| PathBuf::from(home).join(".codex"))
}

/// Creation time encoded in a UUIDv7, in Unix milliseconds.
pub(crate) fn uuid_v7_unix_ms(id: &str) -> Option<u64> {
    let hex: String = id.chars().filter(|ch| *ch != '-').collect();
    if hex.len() != 32 || !hex.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return None;
    }
    // The version nibble is the 13th hex digit; anything but 7 carries no time.
    if hex.as_bytes()[12] != b'7' {
        return None;
    }
    u64::from_str_radix(&hex[..12], 16).ok()
}

/// The session id in `rollout-<time>-<uuid>.jsonl`: the last 36 characters
/// before the extension.
pub(crate) fn rollout_id(file_name: &str) -> Option<&str> {
    let stem = file_name.strip_prefix("rollout-")?.strip_suffix(".jsonl")?;
    let id = stem.get(stem.len().checked_sub(36)?..)?;
    uuid_v7_unix_ms(id).map(|_| id)
}

/// Day directories that can hold a session created between `from_ms` and
/// `to_ms`.
///
/// Codex names them by local date, which this does not know, so one extra day
/// is searched on either side.
fn day_dirs(sessions: &Path, from_ms: u64, to_ms: u64) -> Vec<PathBuf> {
    let day = |unix_ms: u64| i64::try_from(unix_ms / 86_400_000).unwrap_or(i64::MAX);
    let last = day(to_ms).saturating_add(1);
    let first = day(from_ms)
        .saturating_sub(1)
        .max(last.saturating_sub(MAX_DAYS));
    let mut dirs = Vec::new();
    for day in first..=last {
        let Ok(when) = time::OffsetDateTime::from_unix_timestamp(day.saturating_mul(86_400)) else {
            continue;
        };
        dirs.push(
            sessions
                .join(format!("{:04}", when.year()))
                .join(format!("{:02}", u8::from(when.month())))
                .join(format!("{:02}", when.day())),
        );
    }
    dirs
}

/// Interactive sessions created between `detected_at_ms` (less a little
/// slack) and `now_ms`.
pub(crate) fn candidates(codex_home: &Path, detected_at_ms: u64, now_ms: u64) -> Vec<Candidate> {
    let earliest = detected_at_ms.saturating_sub(EARLIEST_BEFORE_DETECTION.as_millis() as u64);
    let latest = now_ms.saturating_add(CLOCK_SLACK.as_millis() as u64);
    let mut found = Vec::new();
    for dir in day_dirs(&codex_home.join("sessions"), earliest, latest) {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(id) = name.to_str().and_then(rollout_id) else {
                continue;
            };
            let Some(created_at_ms) = uuid_v7_unix_ms(id) else {
                continue;
            };
            if created_at_ms < earliest || created_at_ms > latest {
                continue;
            }
            let modified_at_ms = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(created_at_ms, |at| at.as_millis() as u64);
            if let Some(cwd) = interactive_session_cwd(&entry.path(), id) {
                found.push(Candidate {
                    id: id.to_string(),
                    created_at_ms,
                    cwd,
                    modified_at_ms,
                });
            }
        }
    }
    found
}

/// The directory of an interactive session, from its first line.
///
/// Sessions Codex starts for itself, such as `codex exec` runs or sub-agents,
/// are not what a pane shows and are skipped. A session whose metadata names a
/// different id is not trusted at all.
fn interactive_session_cwd(path: &Path, id: &str) -> Option<PathBuf> {
    let file = std::fs::File::open(path).ok()?;
    let mut line = Vec::new();
    BufReader::new(file.take(MAX_META_LINE_BYTES))
        .read_until(b'\n', &mut line)
        .ok()?;
    let meta: serde_json::Value = serde_json::from_slice(&line).ok()?;
    if meta.get("type").and_then(|value| value.as_str()) != Some("session_meta") {
        return None;
    }
    let payload = meta.get("payload")?;
    let recorded_id = payload
        .get("id")
        .or_else(|| payload.get("session_id"))
        .and_then(|value| value.as_str())?;
    if recorded_id != id {
        return None;
    }
    let originator = payload.get("originator").and_then(|value| value.as_str());
    if originator.is_some_and(|originator| !originator.contains("tui")) {
        return None;
    }
    if payload
        .get("thread_source")
        .and_then(|value| value.as_str())
        .is_some_and(|source| source != "user")
    {
        return None;
    }
    payload
        .get("cwd")
        .and_then(|value| value.as_str())
        .map(PathBuf::from)
}

fn same_dir(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    // `/tmp` and `/private/tmp` are one directory on macOS; compare what the
    // paths resolve to before calling them different.
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

/// The session that belongs to `pane`: started in its directory since its
/// Codex appeared, not held by another pane, and written most recently. Ties,
/// such as two sessions not yet written past creation, go to the one created
/// closest to when the process appeared.
pub(crate) fn choose(
    pane: &PendingPane,
    candidates: &[Candidate],
    taken: &HashSet<String>,
) -> Option<String> {
    candidates
        .iter()
        .filter(|candidate| !taken.contains(&candidate.id))
        .filter(|candidate| same_dir(&candidate.cwd, &pane.cwd))
        .max_by(|left, right| {
            left.modified_at_ms
                .cmp(&right.modified_at_ms)
                .then_with(|| {
                    right
                        .created_at_ms
                        .abs_diff(pane.detected_at_ms)
                        .cmp(&left.created_at_ms.abs_diff(pane.detected_at_ms))
                })
        })
        .map(|candidate| candidate.id.clone())
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |at| at.as_millis() as u64)
}

/// One lookup, retried briefly on the [`ATTEMPTS`] schedule.
///
/// Blocking, for the short-lived lookup thread. `still_wanted` is checked
/// before each try so a pane whose hook reported in the meantime stops
/// costing anything.
pub(crate) fn discover(
    codex_home: &Path,
    pane: &PendingPane,
    taken: &HashSet<String>,
    mut still_wanted: impl FnMut() -> bool,
) -> Option<String> {
    let started = std::time::Instant::now();
    for due in ATTEMPTS {
        if let Some(wait) = due.checked_sub(started.elapsed()) {
            std::thread::sleep(wait);
        }
        if !still_wanted() {
            return None;
        }
        let found = candidates(codex_home, pane.detected_at_ms, now_ms());
        if let Some(id) = choose(pane, &found, taken) {
            return Some(id);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "01a2238f-61b1-71c0-bc30-8b486d76a218";
    /// `ID`'s embedded time: 2026-11-28T19:08:48.945Z.
    const ID_MS: u64 = 1_795_892_928_945;

    fn meta(id: &str, cwd: &str, originator: &str, thread_source: &str) -> String {
        format!(
            "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\",\"cwd\":\"{cwd}\",\"originator\":\"{originator}\",\"thread_source\":\"{thread_source}\",\"base_instructions\":\"long\"}}}}\n{{\"type\":\"turn\"}}\n"
        )
    }

    /// Ten minutes after `ID`: when the lookups in these tests run.
    const NOW_MS: u64 = ID_MS + 600_000;

    fn rollout_path(home: &Path, id: &str) -> PathBuf {
        let created = uuid_v7_unix_ms(id).expect("v7 id");
        let when =
            time::OffsetDateTime::from_unix_timestamp((created / 1000) as i64).expect("time");
        home.join("sessions")
            .join(format!("{:04}", when.year()))
            .join(format!("{:02}", u8::from(when.month())))
            .join(format!("{:02}", when.day()))
            .join(format!("rollout-2026-11-28T19-08-48-{id}.jsonl"))
    }

    fn set_written_at(home: &Path, id: &str, unix_ms: u64) {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(rollout_path(home, id))
            .unwrap();
        file.set_modified(std::time::UNIX_EPOCH + Duration::from_millis(unix_ms))
            .unwrap();
    }

    fn write_rollout(home: &Path, id: &str, body: &str) {
        let path = rollout_path(home, id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, body).unwrap();
        set_written_at(home, id, uuid_v7_unix_ms(id).unwrap());
    }

    /// A v7 id created `offset_ms` after `ID`.
    fn id_at(offset_ms: i64, tail: &str) -> String {
        let ms = (ID_MS as i64 + offset_ms) as u64;
        let hex = format!("{ms:012x}");
        format!("{}-{}-7{}", &hex[..8], &hex[8..12], tail)
    }

    fn temp_home(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "vrspi-codex-sessions-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_v7_id_carries_its_creation_time() {
        assert_eq!(uuid_v7_unix_ms(ID), Some(ID_MS));
        // A v4 id has no time in it and must not be read as one.
        assert_eq!(
            uuid_v7_unix_ms("c39cba6e-55c7-4a16-996e-009b6c7945d1"),
            None
        );
        assert_eq!(uuid_v7_unix_ms("not-an-id"), None);
    }

    #[test]
    fn the_id_is_read_from_the_rollout_file_name() {
        assert_eq!(
            rollout_id(&format!("rollout-2026-11-28T19-08-48-{ID}.jsonl")),
            Some(ID)
        );
        assert_eq!(rollout_id("rollout-short.jsonl"), None);
        assert_eq!(rollout_id(&format!("other-{ID}.jsonl")), None);
    }

    #[test]
    fn the_pane_gets_the_interactive_session_started_in_its_directory() {
        let home = temp_home("match");
        let pane_dir = home.join("project");
        let other_dir = home.join("elsewhere");
        std::fs::create_dir_all(&pane_dir).unwrap();
        std::fs::create_dir_all(&other_dir).unwrap();
        let ours = id_at(600, "1c0-bc30-8b486d76a218");
        let elsewhere = id_at(400, "2c0-bc30-8b486d76a218");
        let exec_run = id_at(500, "3c0-bc30-8b486d76a218");
        let subagent = id_at(550, "4c0-bc30-8b486d76a218");
        let pane = pane_dir.display().to_string();
        write_rollout(&home, &ours, &meta(&ours, &pane, "codex-tui", "user"));
        write_rollout(
            &home,
            &elsewhere,
            &meta(
                &elsewhere,
                &other_dir.display().to_string(),
                "codex-tui",
                "user",
            ),
        );
        write_rollout(
            &home,
            &exec_run,
            &meta(&exec_run, &pane, "codex_exec", "user"),
        );
        write_rollout(
            &home,
            &subagent,
            &meta(&subagent, &pane, "codex-tui", "subagent"),
        );

        let pending = PendingPane {
            cwd: pane_dir.clone(),
            detected_at_ms: ID_MS,
        };
        let found = candidates(&home, ID_MS, NOW_MS);
        assert_eq!(
            choose(&pending, &found, &HashSet::new()),
            Some(ours.clone())
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn two_codex_panes_in_one_directory_each_get_their_own_session() {
        // The room launches several agents in the same checkout seconds
        // apart, and under the shared app-server each one's conversation is
        // only created when it is first prompted, in whatever order.
        let home = temp_home("pair");
        let dir = home.join("checkout");
        std::fs::create_dir_all(&dir).unwrap();
        let cwd = dir.display().to_string();
        let early = PendingPane {
            cwd: dir.clone(),
            detected_at_ms: ID_MS,
        };
        let late = PendingPane {
            cwd: dir.clone(),
            detected_at_ms: ID_MS + 5_000,
        };
        // The later pane is prompted first: its conversation exists alone,
        // and its turn ending is what triggers its lookup.
        let lates = id_at(60_000, "bbb-bc30-8b486d76a218");
        write_rollout(&home, &lates, &meta(&lates, &cwd, "codex-tui", "user"));
        set_written_at(&home, &lates, ID_MS + 70_000);
        let found = candidates(&home, late.detected_at_ms, ID_MS + 70_000);
        assert_eq!(choose(&late, &found, &HashSet::new()), Some(lates.clone()));

        // Then the earlier pane is prompted. Its turn wrote its own
        // conversation last, and the other one is already held.
        let earlys = id_at(120_000, "aaa-bc30-8b486d76a218");
        write_rollout(&home, &earlys, &meta(&earlys, &cwd, "codex-tui", "user"));
        set_written_at(&home, &earlys, ID_MS + 130_000);
        let found = candidates(&home, early.detected_at_ms, ID_MS + 130_000);
        let taken: HashSet<String> = [lates.clone()].into_iter().collect();
        assert_eq!(choose(&early, &found, &taken), Some(earlys.clone()));
        // Even before the other pane's claim is known, the conversation
        // written by the turn that just ended wins.
        assert_eq!(choose(&early, &found, &HashSet::new()), Some(earlys));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_conversation_started_long_after_launch_is_still_found() {
        // Under the shared app-server Codex creates the conversation on the
        // first prompt, which can be hours after the pane opened.
        let home = temp_home("late-prompt");
        let dir = home.join("p");
        std::fs::create_dir_all(&dir).unwrap();
        let hours_later = id_at(3 * 3_600_000, "fff-bc30-8b486d76a218");
        write_rollout(
            &home,
            &hours_later,
            &meta(
                &hours_later,
                &dir.display().to_string(),
                "codex-tui",
                "user",
            ),
        );
        let pending = PendingPane {
            cwd: dir,
            detected_at_ms: ID_MS,
        };
        let found = candidates(&home, ID_MS, ID_MS + 3 * 3_600_000 + 10_000);
        assert_eq!(choose(&pending, &found, &HashSet::new()), Some(hours_later));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_session_outside_the_launch_window_is_not_this_panes() {
        let home = temp_home("window");
        let dir = home.join("p");
        std::fs::create_dir_all(&dir).unwrap();
        let cwd = dir.display().to_string();
        // Yesterday's conversation in the same checkout.
        let old = id_at(-3_600_000, "ccc-bc30-8b486d76a218");
        write_rollout(&home, &old, &meta(&old, &cwd, "codex-tui", "user"));
        let pending = PendingPane {
            cwd: dir,
            detected_at_ms: ID_MS,
        };
        assert_eq!(
            choose(&pending, &candidates(&home, ID_MS, NOW_MS), &HashSet::new()),
            None
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_rollout_whose_metadata_disagrees_with_its_name_is_ignored() {
        let home = temp_home("mismatch");
        let dir = home.join("p");
        std::fs::create_dir_all(&dir).unwrap();
        let named = id_at(300, "ddd-bc30-8b486d76a218");
        let claimed = id_at(300, "eee-bc30-8b486d76a218");
        write_rollout(
            &home,
            &named,
            &meta(&claimed, &dir.display().to_string(), "codex-tui", "user"),
        );
        assert!(candidates(&home, ID_MS, NOW_MS).is_empty());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn discovery_stops_as_soon_as_the_pane_no_longer_needs_it() {
        let home = temp_home("stop");
        let pending = PendingPane {
            cwd: home.clone(),
            detected_at_ms: ID_MS,
        };
        let started = std::time::Instant::now();
        // The first check, after the first scheduled wait, says the pane no
        // longer needs a lookup, so no scan runs at all.
        let mut checks = 0;
        let found = discover(&home, &pending, &HashSet::new(), || {
            checks += 1;
            false
        });
        assert_eq!(found, None);
        assert_eq!(checks, 1);
        assert!(started.elapsed() < Duration::from_secs(5));
        let _ = std::fs::remove_dir_all(&home);
    }
}
