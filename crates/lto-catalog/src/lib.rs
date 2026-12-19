//! The offline catalog: every tape ever seen, what its LTFS volume holds
//! (folders and files, as of an index generation) and where the tape is.
//! Browsing needs no tape; reading and writing check the tape's index
//! generation against the catalog's.

pub mod place;
mod schema;

use std::collections::BTreeMap;
use std::path::Path;

use ltfs::{Index, Node, Time};
use rusqlite::{params, Connection, OptionalExtension};

pub use rusqlite::Error;
pub use schema::{OpenError, Upgrade, VERSION as SCHEMA_VERSION};

pub type Result<T> = std::result::Result<T, Error>;

/// What the catalog knows about a tape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tape {
    pub barcode: String,
    /// The LTFS volume's UUID; empty when the tape isn't known to hold LTFS.
    pub uuid: String,
    /// The volume's name (its root folder's).
    pub name: String,
    /// The index generation the catalog holds.
    pub generation: u64,
    /// When that index was written.
    pub updated: Option<Time>,
    pub capacity: Option<u64>,
    pub remaining: Option<u64>,
    pub files: u64,
    pub bytes: u64,
    pub write_protected: bool,
    /// Where the tape is (`slot 3`, `drive 1`, `mail slot`), empty when outside the library.
    pub location: String,
    /// The user's note (`offsite: bank vault`).
    pub note: String,
    /// When the library last reported it.
    pub seen: Option<Time>,
    /// When its index was last read into the catalog.
    pub imported: Option<Time>,
    /// What went wrong with it, most recent last (see [`Condition`]);
    /// empty when nothing is known against it.
    pub condition: Vec<Condition>,
    /// When the last of that was noticed.
    pub condition_time: Option<Time>,
    /// New files may be written onto it (backups, copies), until it is
    /// full. A tape that isn't is closed: nothing on it changes any more.
    pub appendable: bool,
    /// What it holds may be erased (Format, or reused by a backup). Off
    /// until the person turns it on; a tape with a retention becomes
    /// overwritable by itself once the retention runs out.
    pub overwritable: bool,
    /// Days its data is kept after the tape was last written (0: none):
    /// until then it isn't overwritten, whatever [`Self::overwritable`] says;
    /// afterwards it is, whatever that says.
    pub retention_days: u32,
    /// When data was last written onto it, as far as the catalog knows (the
    /// last index it recorded with files on it): its retention counts from
    /// then, whether or not the files are still in the index (deleting them
    /// doesn't free the tape). `None`: no data written on this volume.
    pub data_written: Option<Time>,
    /// When its settings (overwritable, retention) were last changed here;
    /// `None`: never. Each index written onto the tape carries them with
    /// this time, so a catalog that is behind the tape (an older copy) can't
    /// loosen what the tape says.
    pub policy_set: Option<Time>,
    /// When a load last showed the cartridge to hold just what the catalog
    /// has for it (its volume and index, or no volume), if it has stayed in
    /// the libraries and drives since; `None` when not, or when the catalog
    /// was found wrong about it.
    pub confirmed: Option<Time>,
}

impl Default for Tape {
    fn default() -> Tape {
        Tape {
            barcode: String::new(),
            uuid: String::new(),
            name: String::new(),
            generation: 0,
            updated: None,
            capacity: None,
            remaining: None,
            files: 0,
            bytes: 0,
            write_protected: false,
            location: String::new(),
            note: String::new(),
            seen: None,
            imported: None,
            condition: Vec::new(),
            condition_time: None,
            appendable: true,
            overwritable: false,
            retention_days: 0,
            data_written: None,
            policy_set: None,
            confirmed: None,
        }
    }
}

/// What may be done to a tape's data: its settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    /// See [`Tape::appendable`].
    pub appendable: bool,
    /// See [`Tape::overwritable`].
    pub overwritable: bool,
    /// See [`Tape::retention_days`].
    pub retention_days: u32,
}

impl Default for Policy {
    fn default() -> Policy {
        Policy { appendable: true, overwritable: false, retention_days: 0 }
    }
}

/// The longest retention a tape can have: 100 years.
pub const MAX_RETENTION_DAYS: u32 = 36_500;

/// Why a tape's data may not be erased.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protection {
    /// Its settings don't let it be overwritten.
    NotOverwritable,
    /// Its retention runs out at this time.
    Retained(Time),
}

/// Something wrong with a tape, as the catalog remembers it until a check
/// of the whole tape reads it without a fault.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Condition {
    /// The label or index in this partition (`a`, `b`) couldn't be read.
    Index(char),
    /// A read of the tape failed (the tape couldn't be read there).
    Read,
    /// A write onto the tape failed.
    Write,
    /// The drive raised this TapeAlert flag about the tape.
    Alert(u8),
    /// A check of the whole tape found this many files that can't be read.
    Unreadable(u64),
    /// A check of the whole tape read this many files back other than
    /// they were written (their checksums differ).
    Mismatch(u64),
}

impl Condition {
    /// As kept in the catalog: `index:b`, `read`, `write`, `alert:4`,
    /// `unreadable:3`.
    pub fn key(&self) -> String {
        match self {
            Condition::Index(p) => format!("index:{p}"),
            Condition::Read => "read".into(),
            Condition::Write => "write".into(),
            Condition::Alert(f) => format!("alert:{f}"),
            Condition::Unreadable(n) => format!("unreadable:{n}"),
            Condition::Mismatch(n) => format!("mismatch:{n}"),
        }
    }

    /// From the catalog; `None` for what this version doesn't know.
    pub fn parse(key: &str) -> Option<Condition> {
        let (k, v) = key.split_once(':').unwrap_or((key, ""));
        match k {
            "index" => v.chars().next().filter(|c| c.is_ascii_lowercase()).map(Condition::Index),
            "read" => Some(Condition::Read),
            "write" => Some(Condition::Write),
            "alert" => v.parse().ok().filter(|f| (1..=64).contains(f)).map(Condition::Alert),
            "unreadable" => v.parse().ok().map(Condition::Unreadable),
            "mismatch" => v.parse().ok().map(Condition::Mismatch),
            _ => None,
        }
    }

    /// In English (the log, `ltocat`).
    pub fn text(&self) -> String {
        match self {
            Condition::Index(p) => format!("the index or label in partition {p} can't be read"),
            Condition::Read => "a read failed".into(),
            Condition::Write => "a write failed".into(),
            Condition::Alert(f) => match lto_scsi::tapealert::describe(*f) {
                Some(a) => format!("TapeAlert {f}: {}", a.text),
                None => format!("TapeAlert {f}"),
            },
            Condition::Unreadable(n) => format!("{n} files can't be read"),
            Condition::Mismatch(n) => format!("{n} files read back other than written"),
        }
    }
}

impl Tape {
    /// Whether its contents are in the catalog.
    pub fn is_ltfs(&self) -> bool {
        !self.uuid.is_empty()
    }
    /// Whether the library has it now.
    pub fn in_library(&self) -> bool {
        !self.location.is_empty()
    }

    /// Its settings.
    pub fn policy(&self) -> Policy {
        Policy { appendable: self.appendable, overwritable: self.overwritable, retention_days: self.retention_days }
    }

    /// When its retention runs out: [`Self::retention_days`] after data was
    /// last written onto it ([`Self::data_written`]; files deleted from the
    /// index since don't shorten it). `None`: no retention, or no data ever
    /// written on the volume.
    pub fn retained_until(&self) -> Option<Time> {
        if self.retention_days == 0 {
            return None;
        }
        let written = self.data_written.or_else(|| if self.files > 0 { self.updated.or(self.imported) } else { None })?;
        Some(Time { secs: written.secs.saturating_add(self.retention_days as i64 * 86_400), nanos: 0 })
    }

    /// Whether what it holds may be erased (or removed from its index) at
    /// `now`: never while its retention runs, even with its files deleted;
    /// then a tape without files may; one with a retention that ran out
    /// (overwritable by itself then, whatever [`Self::overwritable`] says);
    /// one without a retention when it is overwritable. Only changing the
    /// tape's settings shortens a retention.
    pub fn may_overwrite(&self, now: Time) -> std::result::Result<(), Protection> {
        let until = self.retained_until();
        if let Some(u) = until.filter(|u| u.secs > now.secs) {
            return Err(Protection::Retained(u));
        }
        if self.files == 0 || until.is_some() || self.overwritable {
            Ok(())
        } else {
            Err(Protection::NotOverwritable)
        }
    }

    /// Whether files may be removed from its index (deleted, or replaced)
    /// at `now`: not while its retention runs.
    pub fn may_remove(&self, now: Time) -> std::result::Result<(), Protection> {
        match self.retained_until() {
            Some(u) if u.secs > now.secs => Err(Protection::Retained(u)),
            _ => Ok(()),
        }
    }

    /// Its retention ran out at `now` (so it is overwritable by itself).
    pub fn retention_over(&self, now: Time) -> bool {
        self.retained_until().is_some_and(|u| u.secs <= now.secs)
    }
}

/// An item of a tape's volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Its LTFS name.
    pub name: String,
    pub dir: bool,
    pub size: u64,
    pub modified: Time,
    pub readonly: bool,
}

pub struct Catalog {
    db: Connection,
    upgraded: Option<Upgrade>,
}

fn time(secs: Option<i64>, ns: Option<i64>) -> Option<Time> {
    secs.map(|s| Time { secs: s, nanos: ns.unwrap_or(0) as u32 })
}

/// The parent folder and name of a path inside a tape (`\`-separated).
fn split(path: &str) -> (String, String) {
    let parts = ltfs::index::split(path);
    match parts.split_last() {
        Some((name, dirs)) => (dirs.join("\\"), (*name).to_owned()),
        None => (String::new(), String::new()),
    }
}

/// Whether `path` is on a network share: a UNC path, or a drive letter
/// mapped to one.
pub fn on_network(path: &Path) -> bool {
    let s = path.to_string_lossy();
    let s = s.strip_prefix(r"\\?\").map(|r| r.strip_prefix("UNC\\").map(|u| format!(r"\\{u}")).unwrap_or_else(|| r.to_owned())).unwrap_or_else(|| s.into_owned());
    if s.starts_with(r"\\") || s.starts_with("//") {
        return true;
    }
    #[cfg(windows)]
    {
        let b = s.as_bytes();
        if b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic() {
            let root: Vec<u16> = format!("{}:\\", b[0] as char).encode_utf16().chain(Some(0)).collect();
            // DRIVE_REMOTE
            return unsafe { windows_sys::Win32::Storage::FileSystem::GetDriveTypeW(root.as_ptr()) } == 4;
        }
    }
    false
}

impl Catalog {
    /// Open (or create) the catalog at `path`. On a local disk it keeps a
    /// write-ahead log (WAL); on a network share, where SQLite's WAL can't
    /// work (its readers and writers must share the computer's memory), a
    /// rollback journal, every change written through. A catalog in use
    /// from several computers at once belongs on none of them: keep it
    /// local, and copies on the share.
    ///
    /// A catalog of an older version is upgraded, after a copy of it was
    /// made next to it ([`Catalog::upgraded`]); one of a newer version, or
    /// a file that is no catalog, is refused and not changed.
    pub fn open(path: &Path) -> std::result::Result<Catalog, OpenError> {
        let (db, upgraded) = schema::open(path)?;
        if on_network(path) {
            db.pragma_update(None, "journal_mode", "DELETE")?;
            db.pragma_update(None, "synchronous", "FULL")?;
        } else {
            db.pragma_update(None, "journal_mode", "WAL")?;
            db.pragma_update(None, "synchronous", "NORMAL")?;
        }
        Ok(Catalog { db, upgraded })
    }

    /// A catalog in memory (tests).
    pub fn in_memory() -> Result<Catalog> {
        let db = Connection::open_in_memory()?;
        schema::create(&db, schema::STEPS)?;
        Ok(Catalog { db, upgraded: None })
    }

    /// The upgrade made when it was opened now.
    pub fn upgraded(&self) -> Option<&Upgrade> {
        self.upgraded.as_ref()
    }

    /// The last upgrade it ever had.
    pub fn last_upgrade(&self) -> Result<Option<Upgrade>> {
        schema::last_upgrade(&self.db)
    }

    fn tape_row(r: &rusqlite::Row) -> rusqlite::Result<Tape> {
        Ok(Tape {
            barcode: r.get(0)?,
            uuid: r.get(1)?,
            name: r.get(2)?,
            generation: r.get::<_, i64>(3)? as u64,
            updated: time(r.get(4)?, r.get(5)?),
            capacity: r.get::<_, Option<i64>>(6)?.map(|v| v as u64),
            remaining: r.get::<_, Option<i64>>(7)?.map(|v| v as u64),
            files: r.get::<_, i64>(8)? as u64,
            bytes: r.get::<_, i64>(9)? as u64,
            write_protected: r.get::<_, i64>(10)? != 0,
            location: r.get(11)?,
            note: r.get(12)?,
            seen: time(r.get(13)?, None),
            imported: time(r.get(14)?, None),
            condition: r.get::<_, String>(15)?.split(';').filter_map(Condition::parse).collect(),
            condition_time: time(r.get(16)?, None),
            appendable: r.get::<_, i64>(17)? != 0,
            overwritable: r.get::<_, i64>(18)? != 0,
            retention_days: r.get::<_, i64>(19)?.clamp(0, MAX_RETENTION_DAYS as i64) as u32,
            confirmed: time(r.get(20)?, None),
            data_written: time(r.get(21)?, None),
            policy_set: time(r.get(22)?, None),
        })
    }

    const TAPE_COLS: &'static str = "barcode, uuid, name, generation, updated, updated_ns, capacity, remaining, files, bytes, write_protected, location, note, seen, imported, condition, condition_time, appendable, overwritable, retention_days, confirmed, data_written, policy_set";

    /// Every tape, by barcode.
    pub fn tapes(&self) -> Result<Vec<Tape>> {
        let mut st = self.db.prepare(&format!("SELECT {} FROM tapes ORDER BY barcode", Self::TAPE_COLS))?;
        let rows = st.query_map([], Self::tape_row)?;
        rows.collect()
    }

    pub fn tape(&self, barcode: &str) -> Result<Option<Tape>> {
        self.db.query_row(&format!("SELECT {} FROM tapes WHERE barcode = ?1", Self::TAPE_COLS), [barcode], Self::tape_row).optional()
    }

    /// The tape whose LTFS volume has this UUID (a tape seen before,
    /// wherever it is now).
    pub fn tape_by_uuid(&self, uuid: &str) -> Result<Option<Tape>> {
        if uuid.is_empty() {
            return Ok(None);
        }
        self.db.query_row(&format!("SELECT {} FROM tapes WHERE uuid = ?1 COLLATE NOCASE", Self::TAPE_COLS), [uuid], Self::tape_row).optional()
    }

    fn ensure(&self, barcode: &str) -> Result<()> {
        self.db.execute("INSERT OR IGNORE INTO tapes(barcode) VALUES(?1)", [barcode])?;
        Ok(())
    }

    /// Put a tape's index into the catalog, replacing what it held for it.
    pub fn import(&mut self, barcode: &str, index: &Index, capacity: Option<u64>, remaining: Option<u64>, write_protected: bool) -> Result<()> {
        let tx = self.db.transaction()?;
        tx.execute("INSERT OR IGNORE INTO tapes(barcode) VALUES(?1)", [barcode])?;
        tx.execute("DELETE FROM entries WHERE tape = ?1", [barcode])?;
        let (mut files, mut bytes) = (0u64, 0u64);
        {
            let mut ins = tx.prepare("INSERT OR REPLACE INTO entries(tape, parent, name, dir, size, mtime, mtime_ns, readonly) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)")?;
            let mut err = None;
            index.walk(&mut |path, node| {
                if err.is_some() {
                    return;
                }
                let (parent, name) = split(path);
                let (dir, size, ro) = match node {
                    Node::Dir(d) => (true, 0, d.readonly),
                    Node::File(f) => {
                        files += 1;
                        bytes += f.length;
                        (false, f.length, f.readonly)
                    }
                };
                let m = node.times().modify;
                if let Err(e) = ins.execute(params![barcode, parent, name, dir as i64, size as i64, m.secs, m.nanos as i64, ro as i64]) {
                    err = Some(e);
                }
            });
            if let Some(e) = err {
                return Err(e);
            }
        }
        tx.execute(
            "UPDATE tapes SET uuid = ?2, name = ?3, generation = ?4, updated = ?5, updated_ns = ?6, capacity = COALESCE(?7, capacity), remaining = COALESCE(?8, remaining),
             files = ?9, bytes = ?10, write_protected = ?11, imported = ?12,
             data_written = CASE WHEN ?9 > 0 THEN MAX(?5, COALESCE(CASE WHEN uuid = ?2 THEN data_written END, 0)) WHEN uuid = ?2 THEN data_written ELSE NULL END
             WHERE barcode = ?1",
            params![
                barcode,
                index.volume_uuid,
                index.root.name,
                index.generation as i64,
                index.update_time.secs,
                index.update_time.nanos as i64,
                capacity.map(|v| v as i64),
                remaining.map(|v| v as i64),
                files as i64,
                bytes as i64,
                write_protected as i64,
                Time::now().secs
            ],
        )?;
        tx.commit()
    }

    /// Record a tape that holds no LTFS volume (blank, or another format).
    pub fn mark_not_ltfs(&mut self, barcode: &str, write_protected: bool) -> Result<()> {
        let tx = self.db.transaction()?;
        tx.execute("INSERT OR IGNORE INTO tapes(barcode) VALUES(?1)", [barcode])?;
        tx.execute("DELETE FROM entries WHERE tape = ?1", [barcode])?;
        tx.execute(
            "UPDATE tapes SET uuid = '', name = '', generation = 0, files = 0, bytes = 0, write_protected = ?2, imported = ?3, confirmed = ?3, data_written = NULL WHERE barcode = ?1",
            params![barcode, write_protected as i64, Time::now().secs],
        )?;
        tx.commit()
    }

    /// The tape no longer holds the volume the catalog has for it (it was
    /// erased, or formatted by something else): everything the catalog knew
    /// of that volume goes (its listing, its settings, what was wrong with
    /// it), as for a tape imported for the first time; where it is and its
    /// note stay. `write_protected`: `None` keeps what the catalog has.
    pub fn start_over(&mut self, barcode: &str, write_protected: Option<bool>) -> Result<()> {
        let tx = self.db.transaction()?;
        tx.execute("INSERT OR IGNORE INTO tapes(barcode) VALUES(?1)", [barcode])?;
        tx.execute("DELETE FROM entries WHERE tape = ?1", [barcode])?;
        tx.execute(
            "UPDATE tapes SET uuid = '', name = '', generation = 0, updated = NULL, updated_ns = NULL, remaining = NULL, files = 0, bytes = 0,
             write_protected = COALESCE(?2, write_protected), imported = ?3, condition = '', condition_time = NULL,
             appendable = 1, overwritable = 0, retention_days = 0, confirmed = NULL, data_written = NULL, policy_set = NULL WHERE barcode = ?1",
            params![barcode, write_protected.map(|w| w as i64), Time::now().secs],
        )?;
        tx.commit()
    }

    /// The library's inventory: where each tape it holds is. Tapes it
    /// doesn't hold are marked as outside it.
    pub fn set_locations(&mut self, locations: &[(String, String)]) -> Result<()> {
        let tx = self.db.transaction()?;
        tx.execute("UPDATE tapes SET location = ''", [])?;
        let now = Time::now().secs;
        for (barcode, loc) in locations {
            tx.execute("INSERT OR IGNORE INTO tapes(barcode) VALUES(?1)", [barcode])?;
            tx.execute("UPDATE tapes SET location = ?2, seen = ?3 WHERE barcode = ?1", params![barcode, loc, now])?;
        }
        // out of the libraries and drives: it may come back changed
        tx.execute("UPDATE tapes SET confirmed = NULL WHERE location = ''", [])?;
        tx.commit()
    }

    /// The cartridge was just shown to hold what the catalog has for the
    /// tape (`true`: now), or the catalog was found wrong about it (`false`).
    pub fn set_confirmed(&self, barcode: &str, yes: bool) -> Result<()> {
        self.db.execute("UPDATE tapes SET confirmed = ?2 WHERE barcode = ?1", params![barcode, yes.then(|| Time::now().secs)])?;
        Ok(())
    }

    pub fn set_note(&self, barcode: &str, note: &str) -> Result<()> {
        self.ensure(barcode)?;
        self.db.execute("UPDATE tapes SET note = ?2 WHERE barcode = ?1", params![barcode, note])?;
        Ok(())
    }

    /// Keep the tape's data at least `days` after it was last written: a
    /// backup's retention, applied to the tapes it wrote. A longer
    /// retention the tape already has stays.
    pub fn keep_at_least(&self, barcode: &str, days: u32) -> Result<()> {
        self.ensure(barcode)?;
        self.db.execute(
            "UPDATE tapes SET retention_days = ?2, policy_set = MAX(?3, COALESCE(policy_set, 0) + 1) WHERE barcode = ?1 AND retention_days < ?2",
            params![barcode, days.min(MAX_RETENTION_DAYS) as i64, Time::now().secs],
        )?;
        Ok(())
    }

    /// The tape's settings: whether it takes new files, whether it may be
    /// overwritten, and how long its data is kept.
    pub fn set_policy(&self, barcode: &str, policy: Policy) -> Result<()> {
        self.set_policy_at(barcode, policy, Time::now())
    }

    /// [`Self::set_policy`], as if done at `at` ([`Tape::policy_set`]).
    pub fn set_policy_at(&self, barcode: &str, policy: Policy, at: Time) -> Result<()> {
        self.ensure(barcode)?;
        self.db.execute(
            // always later than the last change (a tape written in the same
            // second carries that one): a change is never taken for older
            "UPDATE tapes SET appendable = ?2, overwritable = ?3, retention_days = ?4, policy_set = MAX(?5, COALESCE(policy_set, 0) + 1) WHERE barcode = ?1",
            params![barcode, policy.appendable as i64, policy.overwritable as i64, policy.retention_days.min(MAX_RETENTION_DAYS) as i64, at.secs],
        )?;
        Ok(())
    }

    /// Remember `what` against the tape, with what it had already
    /// (a check's count of unreadable files replaces the last one's).
    pub fn add_condition(&self, barcode: &str, what: &[Condition]) -> Result<()> {
        if what.is_empty() {
            return Ok(());
        }
        self.ensure(barcode)?;
        let mut all = self.tape(barcode)?.map(|t| t.condition).unwrap_or_default();
        for c in what {
            if matches!(c, Condition::Unreadable(_)) {
                all.retain(|o| !matches!(o, Condition::Unreadable(_)));
            }
            if !all.contains(c) {
                all.push(c.clone());
            }
        }
        let text = all.iter().map(|c| c.key()).collect::<Vec<_>>().join(";");
        self.db.execute("UPDATE tapes SET condition = ?2, condition_time = ?3 WHERE barcode = ?1", params![barcode, text, Time::now().secs])?;
        Ok(())
    }

    /// Nothing is known against the tape any more (a check read all of it).
    pub fn clear_condition(&self, barcode: &str) -> Result<()> {
        self.db.execute("UPDATE tapes SET condition = '', condition_time = NULL WHERE barcode = ?1", [barcode])?;
        Ok(())
    }

    pub fn set_space(&self, barcode: &str, capacity: Option<u64>, remaining: Option<u64>) -> Result<()> {
        self.db.execute(
            "UPDATE tapes SET capacity = COALESCE(?2, capacity), remaining = COALESCE(?3, remaining) WHERE barcode = ?1",
            params![barcode, capacity.map(|v| v as i64), remaining.map(|v| v as i64)],
        )?;
        Ok(())
    }

    /// Forget a tape and its contents.
    pub fn forget(&self, barcode: &str) -> Result<()> {
        self.db.execute("DELETE FROM entries WHERE tape = ?1", [barcode])?;
        self.db.execute("DELETE FROM tapes WHERE barcode = ?1", [barcode])?;
        Ok(())
    }

    /// The item at `path` of a tape ("" is its root: `None` here).
    pub fn entry(&self, barcode: &str, path: &str) -> Result<Option<Entry>> {
        let (parent, name) = split(path);
        if name.is_empty() {
            return Ok(None);
        }
        self.db
            .query_row("SELECT name, dir, size, mtime, mtime_ns, readonly FROM entries WHERE tape = ?1 AND parent = ?2 AND name = ?3", params![barcode, parent, name], entry_row)
            .optional()
    }

    /// Whether `path` is a folder of the tape (its root is one).
    pub fn is_dir(&self, barcode: &str, path: &str) -> Result<bool> {
        if ltfs::index::split(path).is_empty() {
            return Ok(self.tape(barcode)?.is_some_and(|t| t.is_ltfs()));
        }
        Ok(self.entry(barcode, path)?.is_some_and(|e| e.dir))
    }

    /// The items in the folder `path` of a tape; `None` when it isn't a folder.
    pub fn children(&self, barcode: &str, path: &str) -> Result<Option<Vec<Entry>>> {
        if !self.is_dir(barcode, path)? {
            return Ok(None);
        }
        let parent = ltfs::index::split(path).join("\\");
        let mut st = self.db.prepare_cached("SELECT name, dir, size, mtime, mtime_ns, readonly FROM entries WHERE tape = ?1 AND parent = ?2")?;
        let rows = st.query_map(params![barcode, parent], entry_row)?;
        rows.collect::<Result<Vec<_>>>().map(Some)
    }

    /// The files at or below `path` of a tape: (path, size).
    pub fn files_under(&self, barcode: &str, path: &str) -> Result<Vec<(String, u64)>> {
        let p = ltfs::index::split(path).join("\\");
        if let Some(e) = self.entry(barcode, &p)? {
            if !e.dir {
                return Ok(vec![(p, e.size)]);
            }
        }
        let like = if p.is_empty() { "%".to_string() } else { format!("{}\\%", p.replace('!', "!!").replace('%', "!%").replace('_', "!_")) };
        let mut st = self.db.prepare_cached("SELECT parent, name, size FROM entries WHERE tape = ?1 AND dir = 0 AND (parent = ?2 OR parent LIKE ?3 ESCAPE '!')")?;
        let rows = st.query_map(params![barcode, p, like], |r| {
            let (parent, name, size): (String, String, i64) = (r.get(0)?, r.get(1)?, r.get(2)?);
            Ok((if parent.is_empty() { name } else { format!("{parent}\\{name}") }, size as u64))
        })?;
        rows.collect()
    }

    /// Files whose name contains `text` (ignoring ASCII case), on any tape:
    /// (barcode, path, size), at most `limit`.
    pub fn search(&self, text: &str, limit: usize) -> Result<Vec<(String, String, u64)>> {
        let like = format!("%{}%", text.replace('!', "!!").replace('%', "!%").replace('_', "!_"));
        let mut st = self.db.prepare("SELECT tape, parent, name, size FROM entries WHERE name LIKE ?1 ESCAPE '!' ORDER BY tape, parent, name LIMIT ?2")?;
        let rows = st.query_map(params![like, limit as i64], |r| {
            let (tape, parent, name, size): (String, String, String, i64) = (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?);
            Ok((tape, if parent.is_empty() { name } else { format!("{parent}\\{name}") }, size as u64))
        })?;
        rows.collect()
    }
}

/// What to look for in the catalog ([`Catalog::find`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Find<'a> {
    /// Names containing the text (any case).
    Contains(&'a str),
    /// Names matching a mask: `*` any characters, `?` one (`*.mkv`).
    Mask(&'a str),
}

impl Find<'_> {
    /// As a LIKE pattern, `!` escaping.
    fn like(&self) -> String {
        let esc = |s: &str| s.replace('!', "!!").replace('%', "!%").replace('_', "!_");
        match self {
            Find::Contains(t) => format!("%{}%", esc(t)),
            Find::Mask(m) => esc(m).replace('*', "%").replace('?', "_"),
        }
    }
}

/// A file or folder found in the catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub tape: String,
    /// Its path on the tape (LTFS names, `\`-separated).
    pub path: String,
    pub entry: Entry,
}

impl Catalog {
    /// Files and folders whose name matches `what`, on every tape or only
    /// on `tape`; at most `limit`, by tape and path.
    pub fn find(&self, what: &Find, tape: Option<&str>, limit: usize) -> Result<Vec<Found>> {
        let mut st = self.db.prepare(
            "SELECT tape, parent, name, dir, size, mtime, mtime_ns, readonly FROM entries \
             WHERE name LIKE ?1 ESCAPE '!' AND (?2 IS NULL OR tape = ?2) ORDER BY tape, parent, name LIMIT ?3",
        )?;
        let rows = st.query_map(params![what.like(), tape, limit as i64], |r| {
            let (tape, parent, name): (String, String, String) = (r.get(0)?, r.get(1)?, r.get(2)?);
            let entry = Entry {
                name: name.clone(),
                dir: r.get::<_, i64>(3)? != 0,
                size: r.get::<_, i64>(4)? as u64,
                modified: Time { secs: r.get(5)?, nanos: r.get::<_, i64>(6)? as u32 },
                readonly: r.get::<_, i64>(7)? != 0,
            };
            Ok(Found { tape, path: if parent.is_empty() { name } else { format!("{parent}\\{name}") }, entry })
        })?;
        rows.collect()
    }
}

/// Everything in a folder of a job, whichever tapes it is on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JobTree {
    /// Its folders (paths from the job's name).
    pub dirs: Vec<(String, Time)>,
    /// Its files, each once, with the tape it is to be read from.
    pub files: Vec<Found>,
}

/// Which of two copies of an item is shown and read: the newest; of the
/// same time the larger, then one on a tape nothing is known against, then
/// one on a tape in a library or drive.
type Rank = (i64, u32, u64, bool, bool);

fn rank(e: &Entry, t: &Tape) -> Rank {
    (e.modified.secs, e.modified.nanos, e.size, t.condition.is_empty(), t.in_library())
}

/// Names are the same whatever their (ASCII) case, as in the database.
fn key(s: &str) -> String {
    s.to_ascii_lowercase()
}

/// Put `e`, on `t`, among the items merged so far; a folder wins over a
/// file of the same name.
fn merge(all: &mut BTreeMap<String, (Entry, Rank)>, e: Entry, t: &Tape) {
    let r = rank(&e, t);
    let better = all.get(&key(&e.name)).is_none_or(|(o, or)| (o.dir, *or) < (e.dir, r));
    if better {
        all.insert(key(&e.name), (e, r));
    }
}

/// The jobs: every backup and archive writes into a top folder of its own,
/// on each tape it needs, so the top folders of one name, on any tapes,
/// are one job.
impl Catalog {
    /// Every job: its name, and when it was last written.
    pub fn jobs(&self) -> Result<Vec<Entry>> {
        let mut all = BTreeMap::new();
        for t in self.tapes()? {
            for e in self.children(&t.barcode, "")?.unwrap_or_default().into_iter().filter(|e| e.dir) {
                merge(&mut all, e, &t);
            }
        }
        Ok(all.into_values().map(|(e, _)| e).collect())
    }

    /// The items in a folder of a job (`path` from the job's name; empty:
    /// the jobs), from every tape it is on; `None` when it isn't a folder.
    pub fn job_children(&self, path: &str) -> Result<Option<Vec<Entry>>> {
        if ltfs::index::split(path).is_empty() {
            return self.jobs().map(Some);
        }
        let mut found = false;
        let mut all = BTreeMap::new();
        for t in self.tapes()? {
            let Some(items) = self.children(&t.barcode, path)? else { continue };
            found = true;
            for e in items {
                merge(&mut all, e, &t);
            }
        }
        Ok(found.then(|| all.into_values().map(|(e, _)| e).collect()))
    }

    /// The file or folder `path` of a job with everything in it (empty:
    /// every job); `None` when no tape has it.
    pub fn job_tree(&self, path: &str) -> Result<Option<JobTree>> {
        let p = ltfs::index::split(path).join("\\");
        if p.is_empty() {
            let mut all = JobTree::default();
            for j in self.jobs()? {
                let t = self.job_tree(&j.name)?.unwrap_or_default();
                all.dirs.extend(t.dirs);
                all.files.extend(t.files);
            }
            return Ok(Some(all));
        }
        let like = format!("{}\\%", p.replace('!', "!!").replace('%', "!%").replace('_', "!_"));
        let mut st =
            self.db.prepare_cached("SELECT name, dir, size, mtime, mtime_ns, readonly, parent FROM entries WHERE tape = ?1 AND (parent = ?2 OR parent LIKE ?3 ESCAPE '!')")?;
        let mut dirs: BTreeMap<String, (String, Time)> = BTreeMap::new();
        let mut files: BTreeMap<String, (Found, Rank)> = BTreeMap::new();
        for t in self.tapes()? {
            let Some(top) = self.entry(&t.barcode, &p)? else { continue };
            // a file right in a tape's root belongs to no job
            if !top.dir && !p.contains('\\') {
                continue;
            }
            let mut items = Vec::new();
            if top.dir {
                for r in st.query_map(params![t.barcode, p, like], |r| Ok((r.get::<_, String>(6)?, entry_row(r)?)))? {
                    let (parent, e) = r?;
                    items.push((format!("{parent}\\{}", e.name), e));
                }
            }
            items.push((p.clone(), top));
            for (path, e) in items {
                let k = key(&path);
                if e.dir {
                    let at = dirs.entry(k).or_insert_with(|| (path, e.modified));
                    at.1 = at.1.max(e.modified);
                    continue;
                }
                let r = rank(&e, &t);
                if files.get(&k).is_none_or(|(_, o)| *o < r) {
                    files.insert(k, (Found { tape: t.barcode.clone(), path, entry: e }, r));
                }
            }
        }
        if dirs.is_empty() && files.is_empty() {
            return Ok(None);
        }
        // a folder wins over a file of the same name, as in the listing
        files.retain(|k, _| !dirs.contains_key(k));
        Ok(Some(JobTree { dirs: dirs.into_values().collect(), files: files.into_values().map(|(f, _)| f).collect() }))
    }
}

fn entry_row(r: &rusqlite::Row) -> rusqlite::Result<Entry> {
    Ok(Entry {
        name: r.get(0)?,
        dir: r.get::<_, i64>(1)? != 0,
        size: r.get::<_, i64>(2)? as u64,
        modified: Time { secs: r.get(3)?, nanos: r.get::<_, i64>(4)? as u32 },
        readonly: r.get::<_, i64>(5)? != 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ltfs::{File, Times};

    /// A catalog on a share keeps a rollback journal; a local one its WAL.
    #[test]
    fn a_catalog_on_a_share_has_no_wal() {
        assert!(on_network(Path::new(r"\\server\share\catalog.sqlite")));
        assert!(on_network(Path::new(r"\\?\UNC\server\share\catalog.sqlite")));
        let local = std::env::temp_dir().join(format!("lto-catalog-wal-{}.sqlite", std::process::id()));
        if !on_network(&local) {
            let c = Catalog::open(&local).unwrap();
            let mode: String = c.db.query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap();
            assert_eq!(mode, "wal");
            drop(c);
        }
        for ext in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{ext}", local.display()));
        }
    }

    /// Found by a part of the name or by a mask, any case, on one tape or all.
    #[test]
    fn find_by_name_or_mask() {
        let mut c = Catalog::in_memory().unwrap();
        let mut ix = Index::new("uuid-1", "test", "");
        let now = Time::now();
        ix.make_dirs("filmy\\1987", now).unwrap();
        for name in ["Arabesky 1080p.mkv", "arabesky.srt", "100%_hotovo.txt"] {
            let f = File {
                name: name.into(),
                length: 5,
                readonly: false,
                open_for_write: false,
                times: Times::all(now),
                uid: ix.next_uid(),
                xattrs: Vec::new(),
                extents: Vec::new(),
                symlink: None,
                extra: Vec::new(),
            };
            ix.put("filmy\\1987", Node::File(f), now).unwrap();
        }
        c.import("LTO001L5", &ix, None, None, false).unwrap();
        let paths = |f: Vec<Found>| f.into_iter().map(|f| format!("{}\\{}", f.tape, f.path)).collect::<Vec<_>>();
        assert_eq!(paths(c.find(&Find::Contains("ARABESK"), None, 100).unwrap()), ["LTO001L5\\filmy\\1987\\Arabesky 1080p.mkv", "LTO001L5\\filmy\\1987\\arabesky.srt"]);
        assert_eq!(paths(c.find(&Find::Mask("*.mkv"), None, 100).unwrap()), ["LTO001L5\\filmy\\1987\\Arabesky 1080p.mkv"]);
        assert_eq!(paths(c.find(&Find::Mask("19??"), None, 100).unwrap()), ["LTO001L5\\filmy\\1987"]);
        assert_eq!(c.find(&Find::Contains("%_"), None, 100).unwrap().len(), 1, "% and _ are literal");
        assert!(c.find(&Find::Contains("arabesky"), Some("LTO002L5"), 100).unwrap().is_empty());
        assert_eq!(c.find(&Find::Contains("a"), None, 2).unwrap().len(), 2, "limited");
    }

    fn file(name: &str, len: u64) -> Node {
        Node::File(File {
            name: name.into(),
            length: len,
            readonly: false,
            open_for_write: false,
            times: Times::all(Time { secs: 100, nanos: 5 }),
            uid: 0,
            xattrs: vec![],
            extents: vec![],
            symlink: None,
            extra: vec![],
        })
    }

    #[test]
    fn import_and_browse() {
        let mut c = Catalog::in_memory().unwrap();
        let mut ix = Index::new("uuid-1", "t", "Vol");
        let now = Time::now();
        ix.put("photos\\2026", file("a_1.jpg", 10), now).unwrap();
        ix.put("photos", file("b.jpg", 20), now).unwrap();
        ix.put("", file("readme.txt", 3), now).unwrap();
        ix.make_dirs("empty", now).unwrap();
        ix.generation = 5;
        c.import("ABC123L5", &ix, Some(1000), Some(900), false).unwrap();

        let t = c.tape("abc123l5").unwrap().unwrap();
        assert_eq!((t.generation, t.files, t.bytes, t.name.as_str(), t.is_ltfs()), (5, 3, 33, "Vol", true));
        let mut root: Vec<String> = c.children("ABC123L5", "").unwrap().unwrap().into_iter().map(|e| e.name).collect();
        root.sort();
        assert_eq!(root, ["empty", "photos", "readme.txt"]);
        assert_eq!(c.children("ABC123L5", "PHOTOS").unwrap().unwrap().len(), 2);
        assert!(c.children("ABC123L5", "readme.txt").unwrap().is_none());
        assert!(c.children("ABC123L5", "nope").unwrap().is_none());
        assert_eq!(c.children("ABC123L5", "empty").unwrap().unwrap(), vec![]);
        let e = c.entry("ABC123L5", "photos\\2026\\a_1.jpg").unwrap().unwrap();
        assert_eq!((e.size, e.modified), (10, Time { secs: 100, nanos: 5 }));
        let mut under = c.files_under("ABC123L5", "photos").unwrap();
        under.sort();
        assert_eq!(under, vec![("photos\\2026\\a_1.jpg".to_string(), 10), ("photos\\b.jpg".to_string(), 20)]);
        assert_eq!(c.files_under("ABC123L5", "").unwrap().len(), 3);
        assert_eq!(c.search("A_1", 10).unwrap(), vec![("ABC123L5".to_string(), "photos\\2026\\a_1.jpg".to_string(), 10)]);
        assert_eq!(c.search("_", 10).unwrap().len(), 1, "_ is literal");

        // imported again: replaced
        ix.remove("photos", now);
        ix.generation = 6;
        c.import("ABC123L5", &ix, None, None, true).unwrap();
        let t = c.tape("ABC123L5").unwrap().unwrap();
        assert_eq!((t.generation, t.files, t.capacity, t.write_protected), (6, 1, Some(1000), true));
        assert!(c.children("ABC123L5", "photos").unwrap().is_none());

        c.set_locations(&[("ABC123L5".into(), "slot 3".into()), ("NEW001L5".into(), "mail slot".into())]).unwrap();
        assert_eq!(c.tape("NEW001L5").unwrap().unwrap().location, "mail slot");
        assert!(!c.tape("NEW001L5").unwrap().unwrap().is_ltfs());
        c.set_locations(&[]).unwrap();
        assert!(!c.tape("ABC123L5").unwrap().unwrap().in_library());
        c.set_note("ABC123L5", "offsite").unwrap();
        assert_eq!(c.tapes().unwrap().len(), 2);
        c.forget("ABC123L5").unwrap();
        assert_eq!(c.tapes().unwrap().len(), 1);
        assert!(c.files_under("ABC123L5", "").unwrap().is_empty());
    }

    /// A tape's settings: appendable and not overwritable at first (old
    /// catalogs too), kept across imports; retention keeps a tape with files
    /// from being overwritten until it runs out, whatever the setting says.
    #[test]
    fn settings_and_retention() {
        let db_file = std::env::temp_dir().join(format!("lto-cat-policy-{}.sqlite", std::process::id()));
        let _ = std::fs::remove_file(&db_file);
        {
            let db = Connection::open(&db_file).unwrap();
            db.execute_batch(schema::FIRST).unwrap();
            db.execute("INSERT INTO tapes(barcode) VALUES('OLD001L5')", []).unwrap();
        }
        let mut c = Catalog::open(&db_file).unwrap();
        let old = c.tape("OLD001L5").unwrap().unwrap();
        assert_eq!(old.policy(), Policy::default());
        assert_eq!((old.appendable, old.overwritable, old.retention_days), (true, false, 0));

        let mut ix = Index::new("uuid-p", "t", "Vol");
        let written = Time { secs: 1_000_000, nanos: 0 };
        ix.update_time = written;
        // empty: nothing to protect
        c.import("OLD001L5", &ix, None, None, false).unwrap();
        assert_eq!(c.tape("OLD001L5").unwrap().unwrap().may_overwrite(Time::now()), Ok(()));
        ix.put("", file("a", 1), written).unwrap();
        ix.update_time = written;
        c.import("OLD001L5", &ix, None, None, false).unwrap();
        let t = c.tape("OLD001L5").unwrap().unwrap();
        assert_eq!(t.may_overwrite(Time::now()), Err(Protection::NotOverwritable));

        c.set_policy("OLD001L5", Policy { appendable: false, overwritable: true, retention_days: 10 }).unwrap();
        // kept when the tape is read again
        c.import("OLD001L5", &ix, None, None, false).unwrap();
        let t = c.tape("OLD001L5").unwrap().unwrap();
        assert_eq!(t.policy(), Policy { appendable: false, overwritable: true, retention_days: 10 });
        let until = Time { secs: written.secs + 10 * 86_400, nanos: 0 };
        assert_eq!(t.retained_until(), Some(until));
        // overwritable, but retained: refused until the retention runs out
        assert_eq!(t.may_overwrite(Time { secs: until.secs - 1, nanos: 0 }), Err(Protection::Retained(until)));
        assert_eq!(t.may_overwrite(Time { secs: until.secs + 1, nanos: 0 }), Ok(()));
        // the retention changed in the settings: overwritable now
        c.set_policy("OLD001L5", Policy { retention_days: 0, ..t.policy() }).unwrap();
        assert_eq!(c.tape("OLD001L5").unwrap().unwrap().may_overwrite(Time { secs: until.secs - 1, nanos: 0 }), Ok(()));
        // not overwritable, with a retention: overwritable by itself once it
        // runs out
        c.set_policy("OLD001L5", Policy { appendable: true, overwritable: false, retention_days: 10 }).unwrap();
        let t = c.tape("OLD001L5").unwrap().unwrap();
        assert_eq!(t.may_overwrite(Time { secs: until.secs - 1, nanos: 0 }), Err(Protection::Retained(until)));
        assert!(!t.retention_over(Time { secs: until.secs - 1, nanos: 0 }));
        assert_eq!(t.may_overwrite(Time { secs: until.secs + 1, nanos: 0 }), Ok(()));
        assert!(t.retention_over(Time { secs: until.secs + 1, nanos: 0 }));
        // its files deleted from the index: still retained, from when the
        // data was written (the index written later doesn't count)
        let mut emptied = ix.clone();
        emptied.remove("a", written);
        emptied.update_time = Time { secs: written.secs + 5 * 86_400, nanos: 0 };
        c.import("OLD001L5", &emptied, None, None, false).unwrap();
        let t = c.tape("OLD001L5").unwrap().unwrap();
        assert_eq!((t.files, t.data_written), (0, Some(written)));
        assert_eq!(t.may_overwrite(Time { secs: until.secs - 1, nanos: 0 }), Err(Protection::Retained(until)));
        assert_eq!(t.may_remove(Time { secs: until.secs - 1, nanos: 0 }), Err(Protection::Retained(until)));
        assert_eq!(t.may_overwrite(Time { secs: until.secs + 1, nanos: 0 }), Ok(()));
        // another volume on it (formatted): nothing written on that one yet
        c.import("OLD001L5", &Index::new("uuid-q", "t", "New"), None, None, false).unwrap();
        let t = c.tape("OLD001L5").unwrap().unwrap();
        assert_eq!((t.data_written, t.retained_until()), (None, None));
        c.import("OLD001L5", &ix, None, None, false).unwrap();
        // a backup's retention: longer kept, shorter doesn't shorten it
        c.keep_at_least("OLD001L5", 30).unwrap();
        assert_eq!(c.tape("OLD001L5").unwrap().unwrap().retention_days, 30);
        c.keep_at_least("OLD001L5", 5).unwrap();
        assert_eq!(c.tape("OLD001L5").unwrap().unwrap().retention_days, 30);
        // a new tape: the defaults; too long a retention is cut
        c.set_policy("NEW001L5", Policy { retention_days: u32::MAX, ..Policy::default() }).unwrap();
        assert_eq!(c.tape("NEW001L5").unwrap().unwrap().retention_days, MAX_RETENTION_DAYS);
        drop(c);
        let _ = std::fs::remove_file(&db_file);
    }

    /// A tape's condition is kept, added to, and cleared; a catalog from
    /// before conditions gets the columns.
    #[test]
    fn conditions_are_remembered() {
        let file = std::env::temp_dir().join(format!("lto-cat-cond-{}.sqlite", std::process::id()));
        let _ = std::fs::remove_file(&file);
        {
            let db = Connection::open(&file).unwrap();
            db.execute_batch(schema::FIRST).unwrap();
            db.execute("INSERT INTO tapes(barcode, note) VALUES('OLD001L5', 'vault')", []).unwrap();
        }
        let c = Catalog::open(&file).unwrap();
        let old = c.tape("OLD001L5").unwrap().unwrap();
        assert!(old.condition.is_empty() && old.condition_time.is_none());
        assert_eq!(old.note, "vault");
        c.add_condition("OLD001L5", &[Condition::Index('b'), Condition::Alert(4)]).unwrap();
        c.add_condition("OLD001L5", &[Condition::Alert(4), Condition::Unreadable(3)]).unwrap();
        c.add_condition("OLD001L5", &[Condition::Unreadable(2)]).unwrap();
        let t = c.tape("OLD001L5").unwrap().unwrap();
        assert_eq!(t.condition, [Condition::Index('b'), Condition::Alert(4), Condition::Unreadable(2)]);
        assert!(t.condition_time.is_some());
        assert_eq!(Condition::Alert(4).text(), "TapeAlert 4: the tape is damaged, or the drive is faulty: copy the data off it");
        c.clear_condition("OLD001L5").unwrap();
        assert!(c.tape("OLD001L5").unwrap().unwrap().condition.is_empty());
        // keys this version doesn't know are passed over
        assert_eq!(Condition::parse("alert:99"), None);
        assert_eq!(Condition::parse("future:1"), None);
        drop(c);
        let _ = std::fs::remove_file(&file);
    }

    /// A job is the top folder of its name on every tape: its files merged,
    /// the newest of two copies, of the same copy the one at hand; files
    /// right on a tape are no job.
    #[test]
    fn jobs_are_merged_from_their_tapes() {
        let mut c = Catalog::in_memory().unwrap();
        let at = |secs| Time { secs, nanos: 0 };
        let mut put = |tape: &str, files: &[(&str, u64, i64)]| {
            let mut ix = Index::new(&format!("uuid-{tape}"), "test", "");
            for (p, length, t) in files {
                let (dir, name) = p.rsplit_once('\\').unwrap_or(("", p));
                ix.make_dirs(dir, at(1)).unwrap();
                let f = File {
                    name: name.into(),
                    length: *length,
                    readonly: false,
                    open_for_write: false,
                    times: Times::all(at(*t)),
                    uid: ix.next_uid(),
                    xattrs: Vec::new(),
                    extents: Vec::new(),
                    symlink: None,
                    extra: Vec::new(),
                };
                ix.put(dir, Node::File(f), at(1)).unwrap();
            }
            c.import(tape, &ix, None, None, false).unwrap();
        };
        put("AAA001L5", &[(r"Backup 1\docs\a.txt", 1, 10), (r"Backup 1\docs\same.txt", 5, 10), (r"Backup 1\docs\old.txt", 5, 10), ("loose.txt", 1, 1)]);
        put("AAA002L5", &[(r"Backup 1\docs\b_%.txt", 2, 10), (r"Backup 1\docs\same.txt", 5, 10), (r"Backup 1\docs\old.txt", 6, 20), (r"Other\x.txt", 1, 1)]);
        c.set_locations(&[("AAA002L5".into(), "slot 1".into())]).unwrap();
        let names = |v: Vec<Entry>| v.into_iter().map(|e| e.name).collect::<Vec<_>>();
        assert_eq!(names(c.jobs().unwrap()), ["Backup 1", "Other"]);
        assert_eq!(names(c.job_children("backup 1").unwrap().unwrap()), ["docs"]);
        let docs = c.job_children(r"Backup 1\docs").unwrap().unwrap();
        assert_eq!(docs.iter().find(|e| e.name == "old.txt").unwrap().size, 6, "the newest");
        assert_eq!(names(docs), ["a.txt", "b_%.txt", "old.txt", "same.txt"]);
        assert!(c.job_children(r"Backup 1\nothing").unwrap().is_none() && c.job_children("loose.txt").unwrap().is_none());
        let tree = c.job_tree("Backup 1").unwrap().unwrap();
        assert_eq!(tree.dirs.iter().map(|d| d.0.as_str()).collect::<Vec<_>>(), ["Backup 1", r"Backup 1\docs"]);
        let from: Vec<(&str, &str)> = tree.files.iter().map(|f| (f.entry.name.as_str(), f.tape.as_str())).collect();
        assert_eq!(from, [("a.txt", "AAA001L5"), ("b_%.txt", "AAA002L5"), ("old.txt", "AAA002L5"), ("same.txt", "AAA002L5")]);
        let one = c.job_tree(r"Backup 1\docs\a.txt").unwrap().unwrap();
        assert_eq!((one.files.len(), one.dirs.len()), (1, 0));
        assert!(c.job_tree("loose.txt").unwrap().is_none() && c.job_tree("Backup 2").unwrap().is_none());
        assert_eq!(c.job_tree("").unwrap().unwrap().files.len(), 5);
    }
}
