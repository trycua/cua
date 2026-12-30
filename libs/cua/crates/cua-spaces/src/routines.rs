//! Routines: recurring tasks a Bot runs on a schedule.
//!
//! A routine is a saved prompt plus a clock, owned by one Bot (one long-lived
//! agent thread). When it comes due the store hands it to a
//! [`RoutineRunner`], which gives that Bot another turn in the shared Space.
//! The store keeps three things apart:
//!
//! - **persistence**: every mutation is written through a [`RoutineStorage`]
//!   as a JSON array, the same shape the TypeScript and Swift SDKs write;
//! - **the clock**: [`RoutineStore::tick`] takes the instant to evaluate, so
//!   the scheduler is testable without sleeping;
//! - **the firing**: delegated to the runner, so the store never sees a Space.
//!
//! A scheduler that was asleep fires a due routine **once** on waking, never
//! once per missed slot, and a refused firing still uses its slot. The slot is
//! saved as used before the runner is called, so a crash part-way never fires
//! the routine twice.
//!
//! The saved list may hold entries this version cannot read (a newer SDK wrote
//! them). They are not listed and never fire, but every save writes them back
//! unchanged. A list that cannot be read at all is never written over: every
//! change fails with [`RoutineStoreError::Unreadable`] until it is repaired.
//!
//! ```
//! use cua_spaces::routines::{MemoryStorage, RoutineStore, Schedule};
//! let mut store = RoutineStore::new(Box::new(MemoryStorage::default()));
//! let r = store.create("inbox", "Morning sweep", "Triage the inbox",
//!                      Schedule::DailyAt { hour: 8, minute: 0 }, true, chrono::Utc::now())?;
//! assert_eq!(r.schedule.label(), "Every day at 8:00 AM");
//! # Ok::<(), cua_spaces::routines::RoutineStoreError>(())
//! ```

use chrono::{
    DateTime, Datelike, Days, Duration as ChronoDuration, Local, LocalResult, NaiveDate, TimeZone,
    Utc,
};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, PoisonError};
use std::time::Duration;

/// The three recurrence shapes. `weekday` is 1 = Sunday … 7 = Saturday.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Schedule {
    EveryMinutes {
        minutes: i64,
    },
    DailyAt {
        hour: u32,
        minute: u32,
    },
    WeeklyOn {
        weekday: u32,
        hour: u32,
        minute: u32,
    },
}

const WEEKDAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

/// `8:05 AM`.
pub fn clock_label(hour: u32, minute: u32) -> String {
    let h = if hour.is_multiple_of(12) {
        12
    } else {
        hour % 12
    };
    format!("{h}:{minute:02} {}", if hour < 12 { "AM" } else { "PM" })
}

/// 0 (Sunday) to 6 for a schedule's weekday (1 = Sunday).
fn weekday_index(weekday: u32) -> u32 {
    (weekday % 7 + 6) % 7
}

/// Local midnight-based slot: `date` at `hour:minute:00`, or the next
/// instant that exists when a DST gap swallows it.
fn local_at(date: NaiveDate, hour: u32, minute: u32) -> Option<DateTime<Utc>> {
    let naive = date.and_hms_opt(hour, minute, 0)?;
    match Local.from_local_datetime(&naive) {
        LocalResult::Single(t) => Some(t.with_timezone(&Utc)),
        LocalResult::Ambiguous(first, _) => Some(first.with_timezone(&Utc)),
        LocalResult::None => Local
            .from_local_datetime(&(naive + ChronoDuration::hours(1)))
            .earliest()
            .map(|t| t.with_timezone(&Utc)),
    }
}

impl Schedule {
    /// The first slot strictly after `reference`, in local time; `None` for
    /// an invalid schedule.
    pub fn next_fire(&self, reference: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let local = reference.with_timezone(&Local).date_naive();
        match *self {
            Schedule::EveryMinutes { minutes } => {
                let every = ChronoDuration::try_minutes(minutes).filter(|_| minutes > 0)?;
                reference.checked_add_signed(every)
            }
            Schedule::DailyAt { hour, minute } => {
                let today = local_at(local, hour, minute)?;
                if today > reference {
                    Some(today)
                } else {
                    local_at(local.succ_opt()?, hour, minute)
                }
            }
            Schedule::WeeklyOn {
                weekday,
                hour,
                minute,
            } => {
                let want = weekday_index(weekday);
                let have = local.weekday().num_days_from_sunday();
                let ahead = (want + 7 - have) % 7;
                let day = local.checked_add_days(Days::new(ahead.into()))?;
                let c = local_at(day, hour, minute)?;
                if c > reference {
                    Some(c)
                } else {
                    local_at(day.checked_add_days(Days::new(7))?, hour, minute)
                }
            }
        }
    }

    /// The one-line description: `Every day at 8:00 AM`.
    pub fn label(&self) -> String {
        match *self {
            Schedule::EveryMinutes { minutes: 1 } => "Every minute".into(),
            Schedule::EveryMinutes { minutes: 60 } => "Every hour".into(),
            Schedule::EveryMinutes { minutes } if minutes > 0 && minutes % 60 == 0 => {
                format!("Every {} hours", minutes / 60)
            }
            Schedule::EveryMinutes { minutes } => format!("Every {minutes} minutes"),
            Schedule::DailyAt { hour, minute } => {
                format!("Every day at {}", clock_label(hour, minute))
            }
            Schedule::WeeklyOn {
                weekday,
                hour,
                minute,
            } => format!(
                "Every {} at {}",
                WEEKDAYS[weekday_index(weekday) as usize],
                clock_label(hour, minute)
            ),
        }
    }
}

/// ISO 8601 in UTC with whole seconds, the portable form every SDK reads.
pub mod iso {
    use chrono::{DateTime, SecondsFormat, Utc};
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn format(d: &DateTime<Utc>) -> String {
        d.to_rfc3339_opts(SecondsFormat::Secs, true)
    }
    pub fn parse(s: &str) -> Result<DateTime<Utc>, chrono::ParseError> {
        DateTime::parse_from_rfc3339(s).map(|d| d.with_timezone(&Utc))
    }
    pub fn serialize<S: Serializer>(d: &DateTime<Utc>, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&format(d))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<DateTime<Utc>, D::Error> {
        let s = String::deserialize(d)?;
        parse(&s).map_err(serde::de::Error::custom)
    }
    pub mod option {
        use chrono::{DateTime, Utc};
        use serde::{Deserialize, Deserializer, Serializer};
        pub fn serialize<S: Serializer>(
            d: &Option<DateTime<Utc>>,
            s: S,
        ) -> Result<S::Ok, S::Error> {
            match d {
                Some(d) => super::serialize(d, s),
                None => s.serialize_none(),
            }
        }
        pub fn deserialize<'de, D: Deserializer<'de>>(
            d: D,
        ) -> Result<Option<DateTime<Utc>>, D::Error> {
            Option::<String>::deserialize(d)?
                .map(|s| super::parse(&s).map_err(serde::de::Error::custom))
                .transpose()
        }
    }
}

fn whole_seconds(d: DateTime<Utc>) -> DateTime<Utc> {
    DateTime::from_timestamp(d.timestamp(), 0).unwrap_or(d)
}

fn default_true() -> bool {
    true
}

/// One routine. The JSON keys are the ones every SDK writes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Routine {
    pub id: String,
    /// The Bot that runs it. A routine never spans Bots; a group chat does.
    #[serde(rename = "botID")]
    pub bot_id: String,
    pub title: String,
    /// The text handed to the Bot when it fires.
    pub prompt: String,
    pub schedule: Schedule,
    #[serde(rename = "isEnabled", default = "default_true")]
    pub is_enabled: bool,
    #[serde(rename = "createdAt", with = "iso")]
    pub created_at: DateTime<Utc>,
    /// Seconds the runner gets to start the Bot's turn; `None` or 0 is the
    /// store's [`RoutineStore::fire_timeout`].
    #[serde(
        rename = "timeoutSeconds",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub timeout_seconds: Option<u64>,
    /// When the scheduler last started a firing.
    #[serde(
        rename = "lastFiredAt",
        with = "iso::option",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub last_fired_at: Option<DateTime<Utc>>,
    /// Names the last firing: unique, and saved before the runner is called.
    /// A runner can use it to recognise a firing it already has.
    #[serde(
        rename = "lastClaimID",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub last_claim_id: Option<String>,
    /// The agent run the last firing produced.
    #[serde(rename = "lastRunID", default, skip_serializing_if = "Option::is_none")]
    pub last_run_id: Option<String>,
    /// The scheduler's words about the last firing.
    #[serde(
        rename = "lastOutcome",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub last_outcome: Option<String>,
}

impl Routine {
    /// When this routine next fires after `reference`; `None` when disabled.
    pub fn next_fire(&self, reference: DateTime<Utc>) -> Option<DateTime<Utc>> {
        if !self.is_enabled {
            return None;
        }
        let from = self.last_fired_at.map_or(reference, |l| l.max(reference));
        self.schedule.next_fire(from)
    }

    /// Whether the scheduler should fire it at `now`. Measured from the last
    /// firing, not the tick, so a sleeping scheduler fires once on waking.
    pub fn is_due(&self, now: DateTime<Utc>) -> bool {
        self.is_enabled
            && self
                .schedule
                .next_fire(self.last_fired_at.unwrap_or(self.created_at))
                .is_some_and(|next| next <= now)
    }

    /// The text a runner hands the Bot: `[routine] <title>: <prompt>`.
    pub fn turn_text(&self) -> String {
        format!("{ROUTINE_PREFIX} {}: {}", self.title, self.prompt)
    }
}

/// Marks a routine-originated turn in a transcript.
pub const ROUTINE_PREFIX: &str = "[routine]";

/// What happened when a routine fired. A refusal is not a failure.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum RoutineFiring {
    Started {
        #[serde(rename = "runId")]
        run_id: String,
    },
    Refused {
        reason: String,
    },
    Failed {
        reason: String,
    },
}

impl RoutineFiring {
    /// `started run <id>`, `refused: <why>`, `failed: <why>`.
    pub fn summary(&self) -> String {
        match self {
            RoutineFiring::Started { run_id } => format!("started run {run_id}"),
            RoutineFiring::Refused { reason } => format!("refused: {reason}"),
            RoutineFiring::Failed { reason } => format!("failed: {reason}"),
        }
    }
    pub fn run_id(&self) -> Option<&str> {
        match self {
            RoutineFiring::Started { run_id } => Some(run_id),
            _ => None,
        }
    }
}

/// Gives a Bot its routine turn. Never errors: a refusal is a result.
///
/// The future is dropped when the routine's time limit passes. Work that must
/// not stop part-way belongs in a task of its own.
#[async_trait::async_trait]
pub trait RoutineRunner: Send + Sync {
    async fn fire(&self, routine: &Routine) -> RoutineFiring;
}

/// A change to the routines that did not happen.
#[derive(Debug, thiserror::Error)]
pub enum RoutineStoreError {
    /// The saved list exists but cannot be read. It was left as it is.
    #[error("the saved routines could not be read and were left as they are ({0})")]
    Unreadable(#[source] std::io::Error),
    /// The list could not be written. The change was not made.
    #[error("could not save the routines ({0})")]
    Save(#[source] std::io::Error),
}

/// Where the routine list lives.
pub trait RoutineStorage: Send + Sync {
    /// `None` only when nothing was saved yet; anything else that keeps it
    /// from the text is an error, or the next save would replace a list
    /// nobody read.
    fn load(&self) -> std::io::Result<Option<String>>;
    fn save(&self, json: &str) -> std::io::Result<()>;
}

/// A JSON file. A save replaces it whole, so a crash leaves the old list or
/// the new one. The file is readable by its owner only (0600), as is a
/// directory made for it (0700); an existing directory keeps its mode.
pub struct FileStorage(pub PathBuf);

impl RoutineStorage for FileStorage {
    fn load(&self) -> std::io::Result<Option<String>> {
        match std::fs::read_to_string(&self.0) {
            Ok(s) => Ok(Some(s)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
    fn save(&self, json: &str) -> std::io::Result<()> {
        cua_home::guard_write(&self.0)?;
        let dir = self.0.parent().filter(|d| !d.as_os_str().is_empty());
        if let Some(dir) = dir {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
            builder.create(dir)?;
        }
        cua_home::write_private(&self.0, json.as_bytes())?;
        // The rename must outlive a power cut too: a lost claim fires twice.
        // Some file systems cannot sync a directory; the list is saved.
        #[cfg(unix)]
        let _ = std::fs::File::open(dir.unwrap_or(std::path::Path::new(".")))
            .and_then(|d| d.sync_all());
        Ok(())
    }
}

/// In memory.
#[derive(Default)]
pub struct MemoryStorage(pub std::sync::Mutex<Option<String>>);

impl RoutineStorage for MemoryStorage {
    fn load(&self) -> std::io::Result<Option<String>> {
        Ok(self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone())
    }
    fn save(&self, json: &str) -> std::io::Result<()> {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(json.to_string());
        Ok(())
    }
}

/// One line of the scheduler's log, newest first.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FiringRecord {
    #[serde(rename = "routineID")]
    pub routine_id: String,
    pub title: String,
    #[serde(with = "iso")]
    pub at: DateTime<Utc>,
    pub firing: RoutineFiring,
}

/// A fresh id (UUID v4 form, upper case, like the Swift SDK's).
pub fn new_id() -> String {
    let mut v: [u8; 16] = rand::random();
    v[6] = (v[6] & 0x0f) | 0x40;
    v[8] = (v[8] & 0x3f) | 0x80;
    let hex: String = v.iter().map(|x| format!("{x:02X}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// Every key of a saved routine this version reads and writes.
const KNOWN_KEYS: [&str; 12] = [
    "id",
    "botID",
    "title",
    "prompt",
    "schedule",
    "isEnabled",
    "createdAt",
    "timeoutSeconds",
    "lastFiredAt",
    "lastClaimID",
    "lastRunID",
    "lastOutcome",
];

/// An object's members, each value as its source text: that keeps what a
/// parsed value would lose, such as integers over 64 bits.
type Members = BTreeMap<String, Box<RawValue>>;

/// A saved entry: its text, and the id of the routine read from it (`None`
/// when it was not read).
#[derive(Clone)]
struct SavedEntry {
    id: Option<String>,
    raw: String,
}

/// Reads a saved list entry by entry. Fails when it is not a JSON array.
fn read_list(json: &str) -> serde_json::Result<(Vec<Routine>, Vec<SavedEntry>)> {
    let (mut routines, mut saved, mut ids) = (vec![], vec![], HashSet::new());
    if json.trim().is_empty() {
        return Ok((routines, saved));
    }
    for raw in serde_json::from_str::<Vec<Box<RawValue>>>(json)? {
        let raw = raw.get().to_string();
        // serde also reads a struct from an array; only an object is an entry.
        let routine = Some(&raw)
            .filter(|raw| raw.starts_with('{'))
            .and_then(|raw| serde_json::from_str::<Routine>(raw).ok())
            // A second entry with the same id cannot be addressed, so it is only kept.
            .filter(|r| ids.insert(r.id.clone()));
        saved.push(SavedEntry {
            id: routine.as_ref().map(|r| r.id.clone()),
            raw,
        });
        routines.extend(routine);
    }
    Ok((routines, saved))
}

/// `routine` as saved, over the entry it was read from, whose other fields stay.
fn render_entry(routine: &Routine, raw: Option<&str>) -> serde_json::Result<String> {
    let mut fields: Members = raw.map_or(Ok(Members::new()), serde_json::from_str)?;
    let old_schedule = fields
        .get("schedule")
        .and_then(|s| serde_json::from_str::<Members>(s.get()).ok());
    fields.retain(|k, _| !KNOWN_KEYS.contains(&k.as_str()));
    fields.append(&mut serde_json::from_str(&serde_json::to_string(routine)?)?);
    if let Some(mut merged) = old_schedule {
        let mut new: Members = serde_json::from_str(&serde_json::to_string(&routine.schedule)?)?;
        let kind = |m: &Members| m.get("kind").map(|k| k.get().to_string());
        if kind(&merged) == kind(&new) {
            merged.append(&mut new);
            fields.insert("schedule".into(), serde_json::value::to_raw_value(&merged)?);
        }
    }
    let mut lines = vec![];
    for (k, v) in &fields {
        lines.push(format!("{}: {}", serde_json::to_string(k)?, v.get()));
    }
    Ok(format!("{{\n    {}\n  }}", lines.join(",\n    ")))
}

/// Routines: storage, editing, and the clock that fires them.
pub struct RoutineStore {
    /// The saved routines this version can read. Change them through the
    /// methods, which save.
    pub routines: Vec<Routine>,
    /// What the scheduler did, newest first (at most 50).
    pub log: Vec<FiringRecord>,
    /// How long a runner gets to start a Bot's turn, for routines without
    /// their own [`Routine::timeout_seconds`].
    pub fire_timeout: Duration,
    storage: Box<dyn RoutineStorage>,
    runner: Option<Arc<dyn RoutineRunner>>,
    /// The list as this store last read or wrote it.
    saved: Vec<SavedEntry>,
    saved_text: Option<String>,
    /// The newest [`spawn_scheduler`] loop; an older one sees it and ends.
    scheduler: u64,
}

impl RoutineStore {
    pub fn new(storage: Box<dyn RoutineStorage>) -> Self {
        let mut s = Self {
            routines: vec![],
            log: vec![],
            fire_timeout: Duration::from_secs(120),
            storage,
            runner: None,
            saved: vec![],
            saved_text: None,
            scheduler: 0,
        };
        // The log has the reason, and every change reports it again.
        let _ = s.load();
        s
    }

    pub fn attach(&mut self, runner: Arc<dyn RoutineRunner>) {
        self.runner = Some(runner);
    }

    /// Reads the list back. When it cannot be read, `routines` stays as it
    /// was, the log says why, and every change fails until it can be.
    pub fn load(&mut self) -> Result<(), RoutineStoreError> {
        let read = self.read().and_then(|text| match text {
            Some(text) => self.adopt(text),
            None => {
                self.routines.clear();
                self.saved.clear();
                self.saved_text = None;
                Ok(())
            }
        });
        if let Err(e) = &read {
            self.note(e.to_string());
        }
        read
    }

    fn read(&self) -> Result<Option<String>, RoutineStoreError> {
        self.storage.load().map_err(RoutineStoreError::Unreadable)
    }

    fn adopt(&mut self, text: String) -> Result<(), RoutineStoreError> {
        let (routines, saved) =
            read_list(&text).map_err(|e| RoutineStoreError::Unreadable(e.into()))?;
        self.routines = routines;
        self.saved = saved;
        self.saved_text = Some(text);
        let kept = self.saved.iter().filter(|s| s.id.is_none()).count();
        if kept > 0 {
            let entries = if kept == 1 { "entry" } else { "entries" };
            self.note(format!(
                "{kept} saved {entries} this version cannot read will not run (kept in the file)"
            ));
        }
        Ok(())
    }

    /// Applies `change` to the list as it is saved now, then writes it.
    /// Another process's changes are read first. `change` returns `None` for
    /// "nothing to do"; on an error nothing changed, here or in storage.
    fn commit<T>(
        &mut self,
        change: impl FnOnce(&mut Vec<Routine>) -> Option<T>,
    ) -> Result<Option<T>, RoutineStoreError> {
        // A list that has gone missing is written again from memory.
        if let Some(text) = self.read()?
            && self.saved_text.as_ref() != Some(&text)
        {
            self.adopt(text)?;
        }
        let mut next = self.routines.clone();
        let Some(out) = change(&mut next) else {
            return Ok(None);
        };
        let saved = self
            .render(&next)
            .map_err(|e| RoutineStoreError::Save(e.into()))?;
        let text = if saved.is_empty() {
            "[]".to_string()
        } else {
            let raw: Vec<&str> = saved.iter().map(|s| s.raw.as_str()).collect();
            format!("[\n  {}\n]", raw.join(",\n  "))
        };
        self.storage.save(&text).map_err(RoutineStoreError::Save)?;
        self.routines = next;
        self.saved = saved;
        self.saved_text = Some(text);
        Ok(Some(out))
    }

    /// The saved entries in their order with `next`'s values, then the new ones.
    fn render(&self, next: &[Routine]) -> serde_json::Result<Vec<SavedEntry>> {
        let mut saved = vec![];
        let mut old = HashSet::new();
        for entry in &self.saved {
            let Some(id) = &entry.id else {
                saved.push(entry.clone());
                continue;
            };
            old.insert(id);
            if let Some(r) = next.iter().find(|r| r.id == *id) {
                saved.push(SavedEntry {
                    id: entry.id.clone(),
                    raw: render_entry(r, Some(&entry.raw))?,
                });
            }
        }
        for r in next.iter().filter(|r| !old.contains(&r.id)) {
            saved.push(SavedEntry {
                id: Some(r.id.clone()),
                raw: render_entry(r, None)?,
            });
        }
        Ok(saved)
    }

    /// Writes the list. Every method that changes it already does.
    pub fn save(&mut self) -> Result<(), RoutineStoreError> {
        self.commit(|_| Some(())).map(|_| ())
    }

    pub fn routines_for(&self, bot_id: &str) -> Vec<Routine> {
        let mut v: Vec<_> = self
            .routines
            .iter()
            .filter(|r| r.bot_id == bot_id)
            .cloned()
            .collect();
        v.sort_by_key(|r| r.created_at);
        v
    }

    pub fn routine(&self, id: &str) -> Option<&Routine> {
        self.routines.iter().find(|r| r.id == id)
    }

    /// Adds a routine. On an error it was neither saved nor added.
    pub fn create(
        &mut self,
        bot_id: &str,
        title: &str,
        prompt: &str,
        schedule: Schedule,
        enabled: bool,
        now: DateTime<Utc>,
    ) -> Result<Routine, RoutineStoreError> {
        let r = Routine {
            id: new_id(),
            bot_id: bot_id.into(),
            title: title.into(),
            prompt: prompt.into(),
            schedule,
            is_enabled: enabled,
            created_at: whole_seconds(now),
            timeout_seconds: None,
            last_fired_at: None,
            last_claim_id: None,
            last_run_id: None,
            last_outcome: None,
        };
        self.commit(|all| {
            all.push(r.clone());
            Some(())
        })?;
        Ok(r)
    }

    /// Replaces the routine with the same id. Its firing history only moves
    /// forward, so saving a copy taken before a firing does not fire it again.
    pub fn update(&mut self, mut routine: Routine) -> Result<(), RoutineStoreError> {
        self.commit(|all| {
            let saved = all.iter_mut().find(|r| r.id == routine.id)?;
            if saved.last_fired_at >= routine.last_fired_at {
                routine.last_fired_at = saved.last_fired_at;
                routine.last_claim_id = saved.last_claim_id.take();
                routine.last_run_id = saved.last_run_id.take();
                routine.last_outcome = saved.last_outcome.take();
            }
            *saved = routine;
            Some(())
        })
        .map(|_| ())
    }

    pub fn delete(&mut self, id: &str) -> Result<(), RoutineStoreError> {
        self.commit(|all| {
            let at = all.iter().position(|r| r.id == id)?;
            all.remove(at);
            Some(())
        })
        .map(|_| ())
    }

    /// Enable or disable without deleting; the firing history is kept.
    pub fn set_enabled(&mut self, id: &str, enabled: bool) -> Result<(), RoutineStoreError> {
        self.commit(|all| {
            all.iter_mut().find(|r| r.id == id)?.is_enabled = enabled;
            Some(())
        })
        .map(|_| ())
    }

    pub fn due(&self, now: DateTime<Utc>) -> Vec<Routine> {
        self.routines
            .iter()
            .filter(|r| r.is_due(now))
            .cloned()
            .collect()
    }

    /// Saves that `routine`'s slot is used, before anything runs. `None` when
    /// there is nothing to fire: it is gone, or (`if_due`) no longer due.
    fn claim(
        &mut self,
        routine: &Routine,
        now: DateTime<Utc>,
        if_due: bool,
    ) -> Option<Result<Claimed, FiringRecord>> {
        let claimed = self.commit(|all| {
            let saved = all.iter_mut().find(|r| r.id == routine.id)?;
            if if_due && !saved.is_due(now) {
                return None;
            }
            saved.last_fired_at = Some(whole_seconds(now));
            saved.last_claim_id = Some(new_id());
            saved.last_outcome = Some("starting".into());
            // A scheduled firing takes the routine as it is saved now.
            let mut fired = if if_due {
                saved.clone()
            } else {
                routine.clone()
            };
            fired.last_fired_at = saved.last_fired_at;
            fired.last_claim_id = saved.last_claim_id.clone();
            fired.last_outcome = saved.last_outcome.clone();
            Some(fired)
        });
        match claimed {
            Ok(routine) => routine.map(|routine| {
                Ok(Claimed {
                    limit: routine
                        .timeout_seconds
                        .filter(|s| *s > 0)
                        .map_or(self.fire_timeout, Duration::from_secs),
                    runner: self.runner.clone(),
                    routine,
                })
            }),
            Err(e) => {
                let reason = format!("not started: {e}");
                Some(Err(self.record(
                    routine,
                    RoutineFiring::Failed { reason },
                    now,
                )))
            }
        }
    }

    /// Saves the outcome of the firing `claimed` names, unless a newer one has
    /// replaced it.
    fn settle(
        &mut self,
        claimed: &Routine,
        firing: RoutineFiring,
        now: DateTime<Utc>,
    ) -> FiringRecord {
        let saved = self.commit(|all| {
            let r = all
                .iter_mut()
                .find(|r| r.id == claimed.id && r.last_claim_id == claimed.last_claim_id)?;
            if let Some(run) = firing.run_id() {
                r.last_run_id = Some(run.to_string());
            }
            r.last_outcome = Some(firing.summary());
            Some(())
        });
        if let Err(e) = saved {
            self.note(format!(
                "the outcome of \"{}\" was not saved: {e}",
                claimed.title
            ));
        }
        self.record(claimed, firing, now)
    }

    fn record(
        &mut self,
        routine: &Routine,
        firing: RoutineFiring,
        now: DateTime<Utc>,
    ) -> FiringRecord {
        let rec = FiringRecord {
            routine_id: routine.id.clone(),
            title: routine.title.clone(),
            at: whole_seconds(now),
            firing,
        };
        self.push(rec.clone());
        rec
    }

    fn no_such_routine(&mut self, routine: &Routine, now: DateTime<Utc>) -> FiringRecord {
        let reason = "there is no such routine".into();
        self.record(routine, RoutineFiring::Failed { reason }, now)
    }

    async fn run(
        &mut self,
        routine: &Routine,
        now: DateTime<Utc>,
        if_due: bool,
    ) -> Option<FiringRecord> {
        Some(match self.claim(routine, now, if_due)? {
            Ok(claimed) => {
                let firing = claimed.start().await;
                self.settle(&claimed.routine, firing, now)
            }
            Err(failed) => failed,
        })
    }

    /// Fires one routine now, whatever the clock says ("Run now").
    /// [`fire_shared`] does it without holding the store meanwhile.
    pub async fn fire(&mut self, routine: &Routine, now: DateTime<Utc>) -> FiringRecord {
        match self.run(routine, now, false).await {
            Some(record) => record,
            None => self.no_such_routine(routine, now),
        }
    }

    /// Evaluates the clock once and fires whatever is due, one at a time.
    /// [`tick_shared`] serves Bots side by side.
    pub async fn tick(&mut self, now: DateTime<Utc>) -> Vec<FiringRecord> {
        let mut out = vec![];
        for r in self.due(now) {
            out.extend(self.run(&r, now, true).await);
        }
        out
    }

    fn push(&mut self, record: FiringRecord) {
        self.log.insert(0, record);
        self.log.truncate(50);
    }

    fn note(&mut self, text: String) {
        self.push(FiringRecord {
            routine_id: String::new(),
            title: "Routines".into(),
            at: whole_seconds(Utc::now()),
            firing: RoutineFiring::Failed { reason: text },
        });
    }
}

/// A firing whose slot is saved as used.
struct Claimed {
    routine: Routine,
    runner: Option<Arc<dyn RoutineRunner>>,
    limit: Duration,
}

impl Claimed {
    async fn start(&self) -> RoutineFiring {
        let Some(runner) = &self.runner else {
            return RoutineFiring::Failed {
                reason: "no runner attached: not connected to a Space".into(),
            };
        };
        tokio::time::timeout(self.limit, runner.fire(&self.routine))
            .await
            .unwrap_or_else(|_| RoutineFiring::Failed {
                reason: format!("timed out after {} s", self.limit.as_secs_f64()),
            })
    }
}

async fn run_shared(
    store: &tokio::sync::Mutex<RoutineStore>,
    routine: &Routine,
    now: DateTime<Utc>,
    if_due: bool,
) -> Option<FiringRecord> {
    let claimed = store.lock().await.claim(routine, now, if_due)?;
    Some(match claimed {
        Ok(claimed) => {
            let firing = claimed.start().await;
            store.lock().await.settle(&claimed.routine, firing, now)
        }
        Err(failed) => failed,
    })
}

/// [`RoutineStore::fire`] on a shared store, without holding its lock while
/// the Bot is being started.
pub async fn fire_shared(
    store: &tokio::sync::Mutex<RoutineStore>,
    routine: &Routine,
    now: DateTime<Utc>,
) -> FiringRecord {
    match run_shared(store, routine, now, false).await {
        Some(record) => record,
        None => store.lock().await.no_such_routine(routine, now),
    }
}

/// One tick against a shared store, without holding its lock while a Bot is
/// being started (so readers are never blocked by a firing). Bots are served
/// side by side, and one Bot's routines in turn.
pub async fn tick_shared(
    store: &tokio::sync::Mutex<RoutineStore>,
    now: DateTime<Utc>,
) -> Vec<FiringRecord> {
    tick_loop(store, now, None).await
}

/// [`tick_shared`] for the scheduler loop `mine`, which starts nothing more
/// once a newer loop has replaced it.
async fn tick_loop(
    store: &tokio::sync::Mutex<RoutineStore>,
    now: DateTime<Utc>,
    mine: Option<u64>,
) -> Vec<FiringRecord> {
    let mut by_bot: BTreeMap<String, Vec<Routine>> = BTreeMap::new();
    for r in store.lock().await.due(now) {
        by_bot.entry(r.bot_id.clone()).or_default().push(r);
    }
    let bots = by_bot.into_values().map(|routines| async move {
        let mut out = vec![];
        for r in routines {
            if mine.is_some() && mine != Some(store.lock().await.scheduler) {
                break;
            }
            out.extend(run_shared(store, &r, now, true).await);
        }
        out
    });
    futures_util::future::join_all(bots).await.concat()
}

/// The background loop: one for every routine, ticking every `every`. Abort
/// the handle to stop it. A store has one loop: spawning another ends the
/// first.
pub fn spawn_scheduler(
    store: Arc<tokio::sync::Mutex<RoutineStore>>,
    every: Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mine = {
            let mut s = store.lock().await;
            s.scheduler += 1;
            s.scheduler
        };
        while store.lock().await.scheduler == mine {
            tick_loop(&store, Utc::now(), Some(mine)).await;
            tokio::time::sleep(every).await;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Timelike;
    use std::sync::Mutex;

    fn t0() -> DateTime<Utc> {
        // Friday 25 September 2026, 9:30 local.
        local_at(NaiveDate::from_ymd_opt(2026, 9, 25).unwrap(), 9, 30).unwrap()
    }

    #[derive(Default)]
    struct Runner {
        fired: Mutex<Vec<String>>,
        refuse: bool,
    }
    #[async_trait::async_trait]
    impl RoutineRunner for Runner {
        async fn fire(&self, r: &Routine) -> RoutineFiring {
            let mut f = self.fired.lock().unwrap();
            f.push(r.id.clone());
            if self.refuse {
                RoutineFiring::Refused {
                    reason: "mid-turn".into(),
                }
            } else {
                RoutineFiring::Started {
                    run_id: format!("run-{}", f.len() - 1),
                }
            }
        }
    }

    #[test]
    fn slots_are_strictly_after_the_reference_in_local_time() {
        let t = t0();
        assert_eq!(
            Schedule::EveryMinutes { minutes: 5 }.next_fire(t),
            Some(t + ChronoDuration::minutes(5))
        );
        assert_eq!(Schedule::EveryMinutes { minutes: 0 }.next_fire(t), None);
        let l = |d: DateTime<Utc>| {
            let x = d.with_timezone(&Local);
            (
                x.day(),
                x.hour(),
                x.minute(),
                x.weekday().num_days_from_sunday(),
            )
        };
        assert_eq!(
            l(Schedule::DailyAt { hour: 8, minute: 0 }
                .next_fire(t)
                .unwrap()),
            (26, 8, 0, 6)
        );
        assert_eq!(
            l(Schedule::DailyAt {
                hour: 10,
                minute: 15
            }
            .next_fire(t)
            .unwrap()),
            (25, 10, 15, 5)
        );
        assert_eq!(
            l(Schedule::DailyAt {
                hour: 9,
                minute: 30
            }
            .next_fire(t)
            .unwrap())
            .0,
            26
        );
        let monday = Schedule::WeeklyOn {
            weekday: 2,
            hour: 9,
            minute: 0,
        };
        assert_eq!(l(monday.next_fire(t).unwrap()), (28, 9, 0, 1));
        let friday = Schedule::WeeklyOn {
            weekday: 6,
            hour: 17,
            minute: 0,
        };
        assert_eq!(l(friday.next_fire(t).unwrap()), (25, 17, 0, 5));
    }

    #[test]
    fn labels_match_the_other_sdks() {
        assert_eq!(
            Schedule::EveryMinutes { minutes: 1 }.label(),
            "Every minute"
        );
        assert_eq!(
            Schedule::EveryMinutes { minutes: 15 }.label(),
            "Every 15 minutes"
        );
        assert_eq!(Schedule::EveryMinutes { minutes: 60 }.label(), "Every hour");
        assert_eq!(
            Schedule::EveryMinutes { minutes: 120 }.label(),
            "Every 2 hours"
        );
        assert_eq!(
            Schedule::DailyAt { hour: 0, minute: 5 }.label(),
            "Every day at 12:05 AM"
        );
        assert_eq!(
            Schedule::WeeklyOn {
                weekday: 2,
                hour: 13,
                minute: 0
            }
            .label(),
            "Every Monday at 1:00 PM"
        );
    }

    #[tokio::test]
    async fn fires_once_after_sleeping_and_persists() {
        let storage = Arc::new(MemoryStorage::default());
        struct Shared(Arc<MemoryStorage>);
        impl RoutineStorage for Shared {
            fn load(&self) -> std::io::Result<Option<String>> {
                self.0.load()
            }
            fn save(&self, j: &str) -> std::io::Result<()> {
                self.0.save(j)
            }
        }
        let runner = Arc::new(Runner::default());
        let mut s = RoutineStore::new(Box::new(Shared(storage.clone())));
        s.attach(runner.clone());
        let r = s
            .create(
                "inbox",
                "Sweep",
                "Triage",
                Schedule::EveryMinutes { minutes: 1 },
                true,
                t0(),
            )
            .unwrap();
        assert!(s.tick(t0() + ChronoDuration::seconds(30)).await.is_empty());
        let wake = t0() + ChronoDuration::hours(12);
        let fired = s.tick(wake).await;
        assert_eq!(fired.len(), 1, "a backlog fires once");
        assert!(s.tick(wake).await.is_empty());
        let reloaded = RoutineStore::new(Box::new(Shared(storage.clone())));
        let saved = reloaded.routine(&r.id).unwrap();
        assert_eq!(saved.last_fired_at, Some(wake));
        assert_eq!(saved.last_run_id.as_deref(), Some("run-0"));
        assert_eq!(saved.last_outcome.as_deref(), Some("started run run-0"));
        assert!(reloaded.due(wake).is_empty());
        // The portable shape.
        let raw = storage.load().unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let mut keys: Vec<_> = v[0].as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "botID",
                "createdAt",
                "id",
                "isEnabled",
                "lastClaimID",
                "lastFiredAt",
                "lastOutcome",
                "lastRunID",
                "prompt",
                "schedule",
                "title"
            ]
        );
        assert_eq!(
            v[0]["schedule"],
            serde_json::json!({"kind": "everyMinutes", "minutes": 1})
        );
        assert!(!v[0]["createdAt"].as_str().unwrap().contains('.'));
    }

    #[tokio::test]
    async fn refusal_uses_the_slot_and_no_runner_fails() {
        let mut s = RoutineStore::new(Box::new(MemoryStorage::default()));
        s.attach(Arc::new(Runner {
            refuse: true,
            ..Default::default()
        }));
        let r = s
            .create(
                "b",
                "T",
                "p",
                Schedule::EveryMinutes { minutes: 1 },
                true,
                t0(),
            )
            .unwrap();
        let at = t0() + ChronoDuration::seconds(61);
        let rec = s.tick(at).await;
        assert_eq!(rec[0].firing.summary(), "refused: mid-turn");
        assert!(s.due(at).is_empty());
        assert_eq!(
            s.routine(&r.id).unwrap().last_outcome.as_deref(),
            Some("refused: mid-turn")
        );
        let mut bare = RoutineStore::new(Box::new(MemoryStorage::default()));
        let r2 = bare
            .create(
                "b",
                "T",
                "p",
                Schedule::EveryMinutes { minutes: 1 },
                true,
                t0(),
            )
            .unwrap();
        assert!(matches!(
            bare.fire(&r2, t0()).await.firing,
            RoutineFiring::Failed { .. }
        ));
        assert_eq!(r2.turn_text(), "[routine] T: p");
    }

    #[test]
    fn reads_what_the_swift_sdk_writes_and_survives_corruption() {
        let swift = r#"[{"botID":"b","createdAt":"2026-09-25T09:30:00Z","id":"X","isEnabled":false,"lastFiredAt":"2026-09-25T10:30:00Z","prompt":"p","schedule":{"hour":8,"kind":"dailyAt","minute":0},"title":"T"}]"#;
        let s = RoutineStore::new(Box::new(MemoryStorage(Mutex::new(Some(swift.into())))));
        assert!(!s.routines[0].is_enabled);
        assert_eq!(
            s.routines[0].schedule,
            Schedule::DailyAt { hour: 8, minute: 0 }
        );
        let bad = RoutineStore::new(Box::new(MemoryStorage(Mutex::new(Some("{nope".into())))));
        assert!(bad.routines.is_empty());
        assert!(bad.log[0].firing.summary().contains("could not be read"));
    }

    #[tokio::test]
    async fn the_scheduler_loop_fires_a_due_routine() {
        let runner = Arc::new(Runner::default());
        let mut s = RoutineStore::new(Box::new(MemoryStorage::default()));
        s.attach(runner.clone());
        s.create(
            "b",
            "T",
            "p",
            Schedule::EveryMinutes { minutes: 1 },
            true,
            Utc::now() - ChronoDuration::seconds(61),
        )
        .unwrap();
        let store = Arc::new(tokio::sync::Mutex::new(s));
        let h = spawn_scheduler(store.clone(), Duration::from_millis(20));
        for _ in 0..100 {
            if !runner.fired.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
        h.abort();
        assert_eq!(runner.fired.lock().unwrap().len(), 1);
        assert!(store.lock().await.routines[0].last_fired_at.is_some());
    }

    // --- what a save must never lose ------------------------------------

    /// The list all three SDKs are tested with: two routines (one with fields
    /// of a newer SDK) and one entry whose schedule this version does not know.
    const PRESERVATION: &str = include_str!("../assets/routines-preservation.json");

    fn add(s: &mut RoutineStore, bot: &str, title: &str) -> Result<Routine, RoutineStoreError> {
        let every = Schedule::EveryMinutes { minutes: 1 };
        s.create(bot, title, "p", every, true, t0())
    }

    fn open(file: &std::path::Path) -> RoutineStore {
        RoutineStore::new(Box::new(FileStorage(file.into())))
    }

    fn values(text: &str) -> Vec<serde_json::Value> {
        serde_json::from_str(text).unwrap()
    }

    /// Storage the test keeps a handle on, whose saves can be made to fail.
    #[derive(Clone, Default)]
    struct Shared(Arc<(MemoryStorage, std::sync::atomic::AtomicBool)>);
    impl Shared {
        fn text(&self) -> String {
            self.0.0.load().unwrap().unwrap_or_default()
        }
        fn fail_saves(&self, fail: bool) {
            self.0.1.store(fail, std::sync::atomic::Ordering::SeqCst);
        }
    }
    impl RoutineStorage for Shared {
        fn load(&self) -> std::io::Result<Option<String>> {
            self.0.0.load()
        }
        fn save(&self, json: &str) -> std::io::Result<()> {
            if self.0.1.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(std::io::Error::other("disk full"));
            }
            self.0.0.save(json)
        }
    }

    #[tokio::test]
    async fn every_change_keeps_the_entries_and_fields_this_version_does_not_know() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("routines.json");
        std::fs::write(&file, PRESERVATION).unwrap();
        let read = || std::fs::read_to_string(&file).unwrap();
        // The source text, integers past 64 bits included.
        let unknown = &PRESERVATION
            [PRESERVATION.rfind("{\n    \"id\"").unwrap()..=PRESERVATION.rfind('}').unwrap()];
        let mut before = values(PRESERVATION);
        let mut s = open(&file);
        s.attach(Arc::new(Runner::default()));
        assert_eq!(s.routines.len(), 2);
        assert!(
            s.log[0]
                .firing
                .summary()
                .contains("1 saved entry this version cannot read")
        );

        let added = add(&mut s, "inbox", "New").unwrap();
        let saved = values(&read());
        assert_eq!(saved[..3], before[..]);
        assert_eq!(saved[3]["id"], added.id);
        assert!(read().contains(unknown), "{}", read());

        let (sweep, report) = (s.routines[0].clone(), s.routines[1].clone());
        s.set_enabled(&report.id, true).unwrap();
        s.update(Routine {
            title: "Sweep".into(),
            schedule: Schedule::DailyAt { hour: 7, minute: 5 },
            ..sweep.clone()
        })
        .unwrap();
        s.fire(&added, t0()).await;
        s.delete(&added.id).unwrap();
        before[0]["title"] = "Sweep".into();
        before[0]["schedule"]["hour"] = 7.into();
        before[0]["schedule"]["minute"] = 5.into();
        before[1]["isEnabled"] = true.into();
        assert_eq!(values(&read()), before);
        assert!(read().contains(unknown) && read().contains("9007199254740993"));
        // A different kind of schedule leaves nothing of the old one.
        s.update(Routine {
            schedule: Schedule::EveryMinutes { minutes: 1 },
            ..sweep
        })
        .unwrap();
        assert_eq!(
            values(&read())[0]["schedule"],
            serde_json::json!({"kind": "everyMinutes", "minutes": 1})
        );
    }

    #[test]
    fn a_file_that_cannot_be_read_refuses_every_change_and_is_left_as_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("routines.json");
        let known: Routine = serde_json::from_value(values(PRESERVATION).swap_remove(0)).unwrap();
        let refuses = |s: &mut RoutineStore, bytes: &[u8]| {
            for r in [
                add(s, "b", "T").map(|_| ()),
                s.update(known.clone()),
                s.set_enabled(&known.id, false),
                s.delete(&known.id),
                s.save(),
            ] {
                assert!(matches!(r, Err(RoutineStoreError::Unreadable(_))), "{r:?}");
            }
            assert_eq!(std::fs::read(&file).unwrap(), bytes);
        };
        for bytes in [
            &PRESERVATION.as_bytes()[..PRESERVATION.len() - 20],
            br#"{"version":2,"routines":[]}"#,
            b"[\"\xff\"]",
        ] {
            std::fs::write(&file, bytes).unwrap();
            let mut s = open(&file);
            assert!(s.log[0].firing.summary().contains("could not be read"));
            assert!(s.load().is_err());
            refuses(&mut s, bytes);
            assert!(s.routines.is_empty());
            // Repaired: the same store works again.
            std::fs::write(&file, PRESERVATION).unwrap();
            add(&mut s, "b", "T").unwrap();
            assert_eq!(values(&std::fs::read_to_string(&file).unwrap()).len(), 4);
            // Damaged after it was read: still not written over.
            std::fs::write(&file, bytes).unwrap();
            refuses(&mut s, bytes);
        }
        // Any read error but "no such file": a directory is in its place.
        let mut s = open(dir.path());
        assert!(matches!(
            add(&mut s, "b", "T"),
            Err(RoutineStoreError::Unreadable(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_written_whole_and_private_and_a_missing_one_is_a_first_run() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("new/deep");
        let file = dir.join("routines.json");
        let mode = |p: &std::path::Path| p.metadata().unwrap().permissions().mode() & 0o777;
        let mut s = open(&file);
        assert!(s.routines.is_empty() && s.log.is_empty());
        add(&mut s, "b", "A").unwrap();
        assert_eq!((mode(&file), mode(&dir)), (0o600, 0o700));
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        add(&mut s, "b", "B").unwrap();
        assert_eq!(mode(&file), 0o600);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "no temp file");
    }

    #[test]
    fn a_failed_save_is_returned_and_changes_nothing_and_another_writer_is_kept() {
        let storage = Shared::default();
        let mut s = RoutineStore::new(Box::new(storage.clone()));
        let r = add(&mut s, "b", "Mine").unwrap();
        let text = storage.text();
        storage.fail_saves(true);
        for failed in [
            add(&mut s, "b", "T").map(|_| ()),
            s.update(Routine {
                title: "x".into(),
                ..r.clone()
            }),
            s.set_enabled(&r.id, false),
            s.delete(&r.id),
        ] {
            let e = failed.unwrap_err();
            assert!(matches!(e, RoutineStoreError::Save(_)), "{e:?}");
            assert!(e.to_string().contains("disk full"));
        }
        assert_eq!(s.routines, [r]);
        assert_eq!(storage.text(), text);
        storage.fail_saves(false);
        let mut other = RoutineStore::new(Box::new(storage.clone()));
        add(&mut other, "b", "Other process").unwrap();
        add(&mut s, "b", "Mine too").unwrap();
        let titles: Vec<_> = s.routines.iter().map(|r| r.title.as_str()).collect();
        assert_eq!(titles, ["Mine", "Other process", "Mine too"]);
        assert_eq!(values(&storage.text()).len(), 3);
    }

    // --- one firing per slot --------------------------------------------

    /// Never answers for titles starting with "Stuck"; checks every claim is
    /// saved by the time it is called.
    struct Checked(Shared, Mutex<Vec<String>>);
    #[async_trait::async_trait]
    impl RoutineRunner for Checked {
        async fn fire(&self, r: &Routine) -> RoutineFiring {
            let saved = values(&self.0.text())
                .into_iter()
                .find(|v| v["id"] == r.id)
                .unwrap();
            assert_eq!(saved["lastClaimID"], *r.last_claim_id.as_ref().unwrap());
            assert_eq!(saved["lastOutcome"], "starting");
            self.1.lock().unwrap().push(r.title.clone());
            if r.title.starts_with("Stuck") {
                std::future::pending::<()>().await;
            }
            RoutineFiring::Started {
                run_id: format!("run-{}", r.title),
            }
        }
    }

    fn checked(storage: &Shared) -> (RoutineStore, Arc<Checked>) {
        let runner = Arc::new(Checked(storage.clone(), Mutex::default()));
        let mut s = RoutineStore::new(Box::new(storage.clone()));
        s.attach(runner.clone());
        (s, runner)
    }

    #[tokio::test]
    async fn the_claim_is_saved_first_so_a_crash_never_fires_twice() {
        let storage = Shared::default();
        let (mut s, runner) = checked(&storage);
        let r = add(&mut s, "b", "Stuck").unwrap();
        let at = t0() + ChronoDuration::seconds(61);
        // The process dies while the runner is at work.
        let died = tokio::time::timeout(Duration::from_millis(20), s.tick(at)).await;
        assert!(died.is_err());
        assert_eq!(runner.1.lock().unwrap().len(), 1);
        let (mut s, runner) = checked(&storage);
        assert_eq!(s.routines[0].last_outcome.as_deref(), Some("starting"));
        assert!(s.tick(at).await.is_empty());
        // Saving a copy from before the firing does not bring the slot back.
        s.update(Routine {
            title: "Edited".into(),
            ..r.clone()
        })
        .unwrap();
        assert_eq!(s.routines[0].title, "Edited");
        assert!(s.tick(at).await.is_empty());
        // Two stores that both think it is due: one fires.
        let later = at + ChronoDuration::seconds(61);
        let (mut twin, _) = checked(&storage);
        assert_eq!((s.due(later).len(), twin.due(later).len()), (1, 1));
        assert_eq!(s.tick(later).await.len(), 1);
        assert!(twin.tick(later).await.is_empty());
        // No claim, no firing.
        storage.fail_saves(true);
        let failed = s.tick(later + ChronoDuration::seconds(61)).await;
        assert!(failed[0].firing.summary().contains("not started: "));
        assert_eq!(runner.1.lock().unwrap().len(), 1);
        storage.fail_saves(false);
        s.delete(&r.id).unwrap();
        assert_eq!(
            s.fire(&r, later).await.firing.summary(),
            "failed: there is no such routine"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_stuck_routine_times_out_and_holds_up_no_other_bot() {
        let storage = Shared::default();
        let (mut s, runner) = checked(&storage);
        s.fire_timeout = Duration::from_secs(60);
        let mut stuck = add(&mut s, "a", "Stuck").unwrap();
        stuck.timeout_seconds = Some(5);
        s.update(stuck.clone()).unwrap();
        assert_eq!(values(&storage.text())[0]["timeoutSeconds"], 5);
        add(&mut s, "a", "Same Bot").unwrap();
        let other = add(&mut s, "b", "Other").unwrap();
        let store = Arc::new(tokio::sync::Mutex::new(s));
        let at = t0() + ChronoDuration::seconds(61);
        let began = tokio::time::Instant::now();
        let tick = tokio::spawn({
            let store = store.clone();
            async move { tick_shared(&store, at).await }
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(*runner.1.lock().unwrap(), ["Stuck", "Other"]);
        let run = |s: &RoutineStore, id: &str| s.routine(id).unwrap().last_run_id.clone();
        assert_eq!(
            run(&*store.lock().await, &other.id).as_deref(),
            Some("run-Other")
        );
        let fired = tick.await.unwrap();
        assert_eq!(began.elapsed().as_secs(), 5);
        let summaries: Vec<_> = fired.iter().map(|f| f.firing.summary()).collect();
        assert_eq!(
            summaries,
            [
                "failed: timed out after 5 s",
                "started run run-Same Bot",
                "started run run-Other"
            ]
        );
        assert!(store.lock().await.due(at).is_empty(), "the slot is used");
        // Without its own limit, the store's.
        stuck.timeout_seconds = None;
        store.lock().await.update(stuck.clone()).unwrap();
        let rec = fire_shared(&store, &stuck, at).await;
        assert_eq!(rec.firing.summary(), "failed: timed out after 60 s");
    }

    #[tokio::test(start_paused = true)]
    async fn a_second_scheduler_replaces_the_first() {
        let (s, _) = checked(&Shared::default());
        let store = Arc::new(tokio::sync::Mutex::new(s));
        let first = spawn_scheduler(store.clone(), Duration::from_secs(1));
        tokio::time::sleep(Duration::from_millis(10)).await;
        let second = spawn_scheduler(store.clone(), Duration::from_secs(1));
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(first.is_finished() && !second.is_finished());
        second.abort();
    }

    /// A saved schedule nothing can compute never fires. It must not panic:
    /// the scheduler asks every routine, so one would stop them all.
    #[test]
    fn a_schedule_out_of_range_never_fires() {
        for minutes in [i64::MAX, i64::MAX / 60_000, 200_000_000_000] {
            let s = Schedule::EveryMinutes { minutes };
            assert_eq!(s.next_fire(t0()), None, "{minutes}");
        }
        let weekly = Schedule::WeeklyOn {
            weekday: u32::MAX,
            hour: 9,
            minute: 0,
        };
        assert!(weekly.next_fire(t0()).is_some());
        assert!(weekly.label().starts_with("Every "));
        // The last week of the calendar has no next slot.
        let end = DateTime::<Utc>::MAX_UTC - ChronoDuration::days(2);
        assert_eq!(weekly.next_fire(end), None);
    }
}
