//! Device-local dictation history with 30-day rolling retention.
//!
//! Stored under `data_dir()/history.json` (never the roaming profile). Only updated on
//! the UI thread, which refreshes Options right after every mutation.
use crate::{
    app::Dictation,
    settings::{Settings, atomic_write, data_dir},
    stats::StatsStore,
};
use serde::{Deserialize, Serialize};
use std::{
    cell::RefCell,
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};
use time::{Date, OffsetDateTime, UtcOffset};

pub const RETENTION_DAYS: i64 = 30;
const RETENTION_MS: i64 = RETENTION_DAYS * 86_400_000;
const PREVIEW_CHARS: usize = 220;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Entry {
    /// Strictly increasing UTC Unix timestamp in milliseconds; also the stable row ID.
    pub at: i64,
    pub text: String,
    pub spoken_ms: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct History {
    pub entries: Vec<Entry>,
}

/// UI-thread history store and its atomic JSON persistence.
pub struct HistoryStore {
    pub value: History,
    path: PathBuf,
    /// Set when an existing file couldn't be read or safely backed up; blocks writes so we never clobber it.
    blocked: Option<String>,
}

fn now_ms() -> i64 {
    (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}

fn backup_corrupt(path: &Path, now: i64) -> io::Result<()> {
    let base = path.file_name().unwrap_or_default().to_os_string();
    let mut first = base.clone();
    first.push(".bad");
    let candidate = path.with_file_name(first);
    let destination = if !candidate.exists() {
        candidate
    } else {
        let mut stamped = base;
        stamped.push(format!(".{now}.bad"));
        path.with_file_name(stamped)
    };
    fs::rename(path, destination)
}

fn prune_entries(entries: &mut Vec<Entry>, now: i64) -> bool {
    let cutoff = now.saturating_sub(RETENTION_MS);
    let before = entries.len();
    entries.retain(|entry| entry.at >= cutoff);
    entries.len() != before
}

impl HistoryStore {
    /// Loads history from the device-local data directory.
    pub fn load() -> io::Result<Self> {
        Ok(Self::at(data_dir()?.join("history.json")))
    }

    /// Loads an explicit path, moving any corrupt file aside to `*.bad` instead of clobbering it.
    /// Non-`NotFound` read errors or failed backups keep the store blocked from overwriting disk.
    pub fn at(path: PathBuf) -> Self {
        Self::at_time(path, now_ms())
    }

    fn at_time(path: PathBuf, now: i64) -> Self {
        let (mut value, blocked) = match fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<History>(&bytes) {
                Ok(mut history) => {
                    history.entries.sort_by_key(|e| std::cmp::Reverse(e.at));
                    (history, None)
                }
                Err(_) => match backup_corrupt(&path, now) {
                    Ok(()) => (History::default(), None),
                    Err(error) => (
                        History::default(),
                        Some(format!("Couldn't back up unreadable history file: {error}")),
                    ),
                },
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => (History::default(), None),
            Err(error) => (
                History::default(),
                Some(format!("Couldn't read history file: {error}")),
            ),
        };
        if blocked.is_none()
            && prune_entries(&mut value.entries, now)
            && let Ok(bytes) = serde_json::to_vec_pretty(&value)
        {
            let _ = atomic_write(&path, &bytes);
        }
        Self {
            value,
            path,
            blocked,
        }
    }

    fn check_writable(&self) -> io::Result<()> {
        match &self.blocked {
            Some(reason) => Err(io::Error::other(reason.clone())),
            None => Ok(()),
        }
    }

    /// Sample history for `--options-tour` so real user transcripts never appear in screenshots.
    pub fn fixture() -> Self {
        let now = now_ms();
        let hour = 3_600_000;
        let day = 86_400_000;
        let entries = vec![
            Entry {
                at: now - 15 * 60_000,
                text: "Can you check why the Windows paste worker fell back to FocusChanged when the terminal lost focus? Keep the fix minimal and leave the Linux runtime alone.".into(),
                spoken_ms: 8_200,
            },
            Entry {
                at: now - 42 * 60_000,
                text: "Let's ship the 30-day rolling retention without a settings dropdown. Keeping the toolbar to just search and a single toggle feels way calmer and matches the rest of WispX.".into(),
                spoken_ms: 9_600,
            },
            Entry {
                at: now - 3 * hour,
                text: "git rebase -i origin/main".into(),
                spoken_ms: 1_900,
            },
            Entry {
                at: now - day - 2 * hour,
                text: "Sounds good, I'll review the PR right after dinner.".into(),
                spoken_ms: 3_100,
            },
            Entry {
                at: now - 4 * day,
                text: "Move Paragraph and Label into components.slint so Listen and History share the same wrapped text helper.".into(),
                spoken_ms: 5_400,
            },
        ];
        Self {
            value: History { entries },
            path: std::env::temp_dir().join("wispx-tour-history.json"),
            blocked: None,
        }
    }

    /// Prunes entries older than 30 days and persists if anything was dropped.
    pub fn prune(&mut self) -> io::Result<bool> {
        self.prune_at(now_ms())
    }

    fn prune_at(&mut self, now: i64) -> io::Result<bool> {
        self.check_writable()?;
        let mut next = self.value.clone();
        if !prune_entries(&mut next.entries, now) {
            return Ok(false);
        }
        atomic_write(&self.path, &serde_json::to_vec_pretty(&next)?)?;
        self.value = next;
        Ok(true)
    }

    /// Records a finished dictation and prunes anything older than 30 days.
    pub fn record(&mut self, text: &str, spoken: Duration) -> io::Result<bool> {
        self.record_at(text, spoken, now_ms())
    }

    fn record_at(&mut self, text: &str, spoken: Duration, now: i64) -> io::Result<bool> {
        self.check_writable()?;
        if text.trim().is_empty() {
            return Ok(false);
        }
        let max_at = self.value.entries.iter().map(|e| e.at).max();
        let at = max_at.map_or(now, |m| now.max(m + 1));
        let mut next = self.value.clone();
        next.entries.insert(
            0,
            Entry {
                at,
                text: text.to_owned(),
                spoken_ms: spoken.as_millis() as u64,
            },
        );
        prune_entries(&mut next.entries, at);
        atomic_write(&self.path, &serde_json::to_vec_pretty(&next)?)?;
        self.value = next;
        Ok(true)
    }

    /// Deletes one entry by its timestamp ID and persists the remaining list.
    pub fn remove(&mut self, at: i64) -> io::Result<bool> {
        self.check_writable()?;
        let Some(pos) = self.value.entries.iter().position(|e| e.at == at) else {
            return Ok(false);
        };
        let mut next = self.value.clone();
        next.entries.remove(pos);
        atomic_write(&self.path, &serde_json::to_vec_pretty(&next)?)?;
        self.value = next;
        Ok(true)
    }

    /// Clears all saved history; retains the in-memory entries if saving fails.
    pub fn clear(&mut self) -> io::Result<()> {
        self.check_writable()?;
        let empty = History::default();
        atomic_write(&self.path, &serde_json::to_vec_pretty(&empty)?)?;
        self.value = empty;
        Ok(())
    }

    pub fn get(&self, at: i64) -> Option<&Entry> {
        self.value.entries.iter().find(|e| e.at == at)
    }
}

/// Records aggregate stats and, when enabled, appends the finished dictation to local history.
pub fn remember(
    dictation: &Dictation,
    settings: &Settings,
    stats: &RefCell<StatsStore>,
    history: &RefCell<HistoryStore>,
) {
    if let Err(error) = stats.borrow_mut().record(&dictation.text, dictation.spoken) {
        eprintln!("Statistics: {error}");
    }
    if settings.save_history
        && let Err(error) = history
            .borrow_mut()
            .record(&dictation.text, dictation.spoken)
    {
        eprintln!("History: {error}");
    }
}

/// Condenses whitespace and truncates long transcripts cleanly for the 3-line row preview.
pub fn preview_text(text: &str) -> String {
    let cleaned = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let count = cleaned.chars().count();
    if count <= PREVIEW_CHARS {
        return cleaned;
    }
    let mut end = cleaned
        .char_indices()
        .nth(PREVIEW_CHARS)
        .map_or(cleaned.len(), |(i, _)| i);
    if let Some(space) = cleaned[..end].rfind(' ')
        && space >= end / 2
    {
        end = space;
    }
    format!("{}…", cleaned[..end].trim_end())
}

/// Formats a UTC millisecond timestamp into a local 12-hour clock label like `2:41 PM`.
pub fn format_time(at_ms: i64, offset: UtcOffset) -> String {
    let dt = local_datetime(at_ms, offset);
    let hour24 = dt.hour();
    let (hour12, suffix) = match hour24 {
        0 => (12, "AM"),
        1..=11 => (hour24, "AM"),
        12 => (12, "PM"),
        _ => (hour24 - 12, "PM"),
    };
    format!("{hour12}:{:02} {suffix}", dt.minute())
}

/// Local calendar date for a UTC millisecond timestamp.
pub fn local_date(at_ms: i64, offset: UtcOffset) -> Date {
    local_datetime(at_ms, offset).date()
}

fn local_datetime(at_ms: i64, offset: UtcOffset) -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(at_ms) * 1_000_000)
        .unwrap_or(OffsetDateTime::UNIX_EPOCH)
        .to_offset(offset)
}

/// Plain section label for a day group: `Today`, `Yesterday`, or `Fri, Nov 27`.
pub fn day_label(date: Date, today: Date) -> String {
    if date == today {
        return "Today".into();
    }
    if date == today - time::Duration::days(1) {
        return "Yesterday".into();
    }
    let weekday = match date.weekday() {
        time::Weekday::Monday => "Mon",
        time::Weekday::Tuesday => "Tue",
        time::Weekday::Wednesday => "Wed",
        time::Weekday::Thursday => "Thu",
        time::Weekday::Friday => "Fri",
        time::Weekday::Saturday => "Sat",
        time::Weekday::Sunday => "Sun",
    };
    let month = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ][date.month() as usize - 1];
    if date.year() == today.year() {
        format!("{weekday}, {month} {}", date.day())
    } else {
        format!("{weekday}, {month} {}, {}", date.day(), date.year())
    }
}

#[cfg(test)]
mod tests {
    // Failure modes:
    // - Nothing must be saved while `save_history` is off.
    // - Empty or whitespace-only text must not create entries or files.
    // - Two dictations in the same millisecond collide on ID.
    // - Pruning keeps expired entries (>30 days) or drops valid ones (<=30 days).
    // - A corrupt history.json is silently overwritten instead of backed up to `.bad`.
    // - Single-item remove deletes the wrong item or fails to persist.
    // - Clear leaves entries behind on disk.
    // - Preview breaks inside UTF-8 code points or mangles short text.
    use super::*;
    use crate::{app::Delivery, stats};
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_dir(tag: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        std::env::temp_dir().join(format!(
            "wispx-history-{tag}-{}-{}-{}",
            std::process::id(),
            OffsetDateTime::now_utc().unix_timestamp_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ))
    }

    #[test]
    fn remember_skips_history_when_toggle_is_off_and_saves_when_on() {
        let dir = temp_dir("toggle");
        let stats = RefCell::new(StatsStore::at(dir.join("stats.json")));
        let history = RefCell::new(HistoryStore::at(dir.join("history.json")));
        let dictation = Dictation {
            text: "hello world".into(),
            delivery: Delivery::Pasted,
            spoken: Duration::from_secs(2),
        };
        let mut settings = Settings::default();
        assert!(!settings.save_history);
        remember(&dictation, &settings, &stats, &history);
        assert!(history.borrow().value.entries.is_empty());
        assert!(!dir.join("history.json").exists());
        assert_eq!(stats.borrow().value.summary(stats::today()).total_words, 2);

        settings.save_history = true;
        remember(&dictation, &settings, &stats, &history);
        assert_eq!(history.borrow().value.entries.len(), 1);
        assert_eq!(history.borrow().value.entries[0].text, "hello world");
        assert!(dir.join("history.json").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn whitespace_is_ignored_and_same_millisecond_ids_stay_unique() {
        let dir = temp_dir("ids");
        let path = dir.join("history.json");
        let mut store = HistoryStore::at(path.clone());
        assert!(
            !store
                .record_at("  \t\n ", Duration::from_secs(1), 1_000)
                .unwrap()
        );
        assert!(!path.exists());

        let base = 1_700_000_000_000;
        assert!(
            store
                .record_at("first", Duration::from_secs(1), base)
                .unwrap()
        );
        assert!(
            store
                .record_at("second", Duration::from_secs(2), base)
                .unwrap()
        );
        assert_eq!(store.value.entries.len(), 2);
        assert_eq!(store.value.entries[0].text, "second");
        assert_eq!(store.value.entries[1].text, "first");
        assert!(store.value.entries[0].at > store.value.entries[1].at);

        let reloaded = HistoryStore::at_time(path.clone(), base + 10);
        assert_eq!(reloaded.value.entries, store.value.entries);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pruning_drops_only_entries_older_than_thirty_days() {
        let dir = temp_dir("prune");
        let path = dir.join("history.json");
        let now = 1_800_000_000_000_i64;
        let seed = History {
            entries: vec![
                Entry {
                    at: now - RETENTION_MS + 1_000,
                    text: "just inside".into(),
                    spoken_ms: 1_000,
                },
                Entry {
                    at: now - RETENTION_MS - 1_000,
                    text: "just expired".into(),
                    spoken_ms: 1_000,
                },
            ],
        };
        atomic_write(&path, &serde_json::to_vec_pretty(&seed).unwrap()).unwrap();
        let mut store = HistoryStore::at_time(path.clone(), now);
        assert_eq!(store.value.entries.len(), 1);
        assert_eq!(store.value.entries[0].text, "just inside");

        // Recording after another day passes prunes the old entry too.
        let later = now + 86_400_000;
        assert!(
            store
                .record_at("fresh", Duration::from_secs(1), later)
                .unwrap()
        );
        assert_eq!(store.value.entries.len(), 1);
        assert_eq!(store.value.entries[0].text, "fresh");

        // Explicit prune (used when refreshing Options in a long-running tray session) drops expired entries without a restart or new dictation.
        assert!(!store.prune_at(later + RETENTION_MS - 1_000).unwrap());
        assert!(store.prune_at(later + RETENTION_MS + 1_000).unwrap());
        assert!(store.value.entries.is_empty());
        assert!(
            HistoryStore::at_time(path, later + RETENTION_MS + 2_000)
                .value
                .entries
                .is_empty()
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn corrupt_file_is_moved_aside_and_unreadable_path_refuses_to_overwrite() {
        let dir = temp_dir("corrupt");
        let path = dir.join("history.json");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&path, b"{not valid json").unwrap();
        let mut store = HistoryStore::at(path.clone());
        assert!(store.value.entries.is_empty());
        let backup = dir.join("history.json.bad");
        assert_eq!(fs::read(&backup).unwrap(), b"{not valid json");
        store.record("fresh entry", Duration::from_secs(1)).unwrap();
        assert_eq!(fs::read(&backup).unwrap(), b"{not valid json");
        assert_eq!(HistoryStore::at(path.clone()).value.entries.len(), 1);

        // A second corrupt file gets a timestamped backup instead of overwriting the first `.bad`.
        fs::write(&path, b"{corrupt again").unwrap();
        let store2 = HistoryStore::at_time(path.clone(), 1_900_000_000_000);
        assert!(store2.value.entries.is_empty());
        assert_eq!(fs::read(&backup).unwrap(), b"{not valid json");
        assert_eq!(
            fs::read(dir.join("history.json.1900000000000.bad")).unwrap(),
            b"{corrupt again"
        );

        // A non-NotFound read failure (reading a directory path) blocks writes instead of clobbering.
        let dir_as_file = dir.join("blocked");
        fs::create_dir_all(&dir_as_file).unwrap();
        let mut blocked = HistoryStore::at(dir_as_file);
        assert!(
            blocked
                .record("should fail", Duration::from_secs(1))
                .is_err()
        );
        assert!(blocked.clear().is_err());
        assert!(blocked.prune().is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn remove_and_clear_persist() {
        let dir = temp_dir("mutate");
        let path = dir.join("history.json");
        let mut store = HistoryStore::at(path.clone());
        let now = 1_750_000_000_000;
        store.record_at("one", Duration::from_secs(1), now).unwrap();
        store
            .record_at("two", Duration::from_secs(1), now + 100)
            .unwrap();
        let id_one = store.value.entries[1].at;
        assert!(store.remove(id_one).unwrap());
        assert!(!store.remove(id_one).unwrap());
        let reloaded = HistoryStore::at_time(path.clone(), now + 200);
        assert_eq!(reloaded.value.entries.len(), 1);
        assert_eq!(reloaded.value.entries[0].text, "two");

        store.clear().unwrap();
        assert!(store.value.entries.is_empty());
        assert!(
            HistoryStore::at_time(path, now + 300)
                .value
                .entries
                .is_empty()
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn formatting_and_preview_handle_dates_and_unicode() {
        let today = Date::from_calendar_date(2026, time::Month::December, 1).unwrap();
        assert_eq!(day_label(today, today), "Today");
        assert_eq!(
            day_label(today - time::Duration::days(1), today),
            "Yesterday"
        );
        assert_eq!(
            day_label(
                Date::from_calendar_date(2026, time::Month::November, 27).unwrap(),
                today
            ),
            "Fri, Nov 27"
        );
        let afternoon_utc = OffsetDateTime::new_utc(today, time::Time::from_hms(14, 5, 0).unwrap());
        assert_eq!(
            format_time(
                (afternoon_utc.unix_timestamp_nanos() / 1_000_000) as i64,
                UtcOffset::UTC
            ),
            "2:05 PM"
        );
        let long = "héllo ".repeat(60);
        let preview = preview_text(&long);
        assert!(preview.ends_with('…'));
        assert!(preview.chars().count() <= PREVIEW_CHARS + 1);
    }
}
