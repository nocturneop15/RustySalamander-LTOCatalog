//! The catalog database's layout and its version (`schema` in the table
//! `meta`). What a file is, is found out before anything is written to it;
//! a catalog of an older version is copied next to it, the copy checked,
//! and only then upgraded, all in one transaction.
//!
//! To change the layout: add a step at the end of [`STEPS`] and a test of
//! it. New catalogs are made by the same steps. A step is never changed
//! once released.

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ltfs::Time;
use rusqlite::backup::{Backup, StepResult};
use rusqlite::config::DbConfig;
use rusqlite::{params, Connection, ErrorCode, OpenFlags, OptionalExtension};

use crate::Result;

/// The first layout, version 1. Its columns came in several releases, which
/// all left the version at 1: the first step adds those missing.
pub(crate) const FIRST: &str = "
CREATE TABLE IF NOT EXISTS tapes(
    barcode TEXT PRIMARY KEY COLLATE NOCASE,
    uuid TEXT NOT NULL DEFAULT '',
    name TEXT NOT NULL DEFAULT '',
    generation INTEGER NOT NULL DEFAULT 0,
    updated INTEGER, updated_ns INTEGER,
    capacity INTEGER, remaining INTEGER,
    files INTEGER NOT NULL DEFAULT 0, bytes INTEGER NOT NULL DEFAULT 0,
    write_protected INTEGER NOT NULL DEFAULT 0,
    location TEXT NOT NULL DEFAULT '',
    note TEXT NOT NULL DEFAULT '',
    seen INTEGER, imported INTEGER
);
CREATE TABLE IF NOT EXISTS entries(
    tape TEXT NOT NULL COLLATE NOCASE,
    parent TEXT NOT NULL COLLATE NOCASE,
    name TEXT NOT NULL COLLATE NOCASE,
    dir INTEGER NOT NULL,
    size INTEGER NOT NULL,
    mtime INTEGER NOT NULL, mtime_ns INTEGER NOT NULL,
    readonly INTEGER NOT NULL,
    PRIMARY KEY(tape, parent, name)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT);
INSERT OR IGNORE INTO meta VALUES('schema', '1');
";

/// Changes the layout to the next version. Runs inside a transaction: it
/// must not begin or commit one.
pub(crate) type Step = fn(&Connection) -> Result<()>;

/// The steps from version 1 on: the first makes version 2 of version 1.
pub(crate) const STEPS: &[Step] = &[tape_columns];

/// The version this program reads and writes.
pub const VERSION: u32 = 1 + STEPS.len() as u32;

/// 1 → 2: the columns added since the first catalogs. Each missing one is
/// added on its own: a catalog may have any of them.
fn tape_columns(db: &Connection) -> Result<()> {
    // a tape's settings: appendable, not overwritable, no retention, as
    // every tape was before there were settings (Format then erased tapes
    // with files: now only once they are made overwritable)
    const COLUMNS: [(&str, &str, &str); 8] = [
        ("condition", "TEXT NOT NULL DEFAULT ''", ""),
        ("condition_time", "INTEGER", ""),
        ("appendable", "INTEGER NOT NULL DEFAULT 1", ""),
        ("overwritable", "INTEGER NOT NULL DEFAULT 0", ""),
        ("retention_days", "INTEGER NOT NULL DEFAULT 0", ""),
        ("confirmed", "INTEGER", ""),
        // data written: as far as the catalog knows, its last index with files
        ("data_written", "INTEGER", "UPDATE tapes SET data_written = COALESCE(updated, imported) WHERE files > 0"),
        ("policy_set", "INTEGER", ""),
    ];
    let cols: Vec<String> = db.prepare("SELECT name FROM pragma_table_info('tapes')")?.query_map([], |r| r.get(0))?.collect::<Result<_>>()?;
    for (name, kind, fill) in COLUMNS {
        if !cols.iter().any(|c| c == name) {
            db.execute_batch(&format!("ALTER TABLE tapes ADD COLUMN {name} {kind}; {fill}"))?;
        }
    }
    Ok(())
}

/// An upgrade of a catalog: from and to which version, and the copy made
/// before it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upgrade {
    pub from: u32,
    pub to: u32,
    /// The copy's file name, in the catalog's folder.
    pub copy: String,
}

/// Why a catalog can't be opened. Except for `Sqlite`, the file is as it was.
#[derive(Debug)]
pub enum OpenError {
    /// Written by a newer version of this program.
    Newer {
        found: u32,
        known: u32,
    },
    /// A catalog whose version can't be read.
    NoVersion,
    /// Not a database, or another program's.
    NotCatalog,
    /// It has to be upgraded, but no good copy of it could be made first.
    Copy {
        file: PathBuf,
        error: String,
    },
    /// The upgrade failed and was taken back.
    Upgrade {
        from: u32,
        to: u32,
        error: String,
    },
    Sqlite(rusqlite::Error),
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            OpenError::Newer { found, known } => {
                write!(
                    f,
                    "it was written by a newer version of this program (its schema is {found}, this version knows up to {known}): update this one. The catalog wasn't changed"
                )
            }
            OpenError::NoVersion => write!(f, "its schema version can't be read. The catalog wasn't changed"),
            OpenError::NotCatalog => write!(f, "the file isn't a tape catalog. It wasn't changed"),
            OpenError::Copy { file, error } => {
                write!(f, "it has to be upgraded, but the copy made first, {}, failed: {error}. The catalog wasn't changed", file.display())
            }
            OpenError::Upgrade { from, to, error } => write!(f, "its upgrade from schema {from} to {to} failed: {error}. The catalog is as it was"),
            OpenError::Sqlite(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for OpenError {}

impl From<rusqlite::Error> for OpenError {
    fn from(e: rusqlite::Error) -> OpenError {
        match e.sqlite_error_code() {
            Some(ErrorCode::NotADatabase) => OpenError::NotCatalog,
            _ => OpenError::Sqlite(e),
        }
    }
}

/// What a file is.
enum State {
    New,
    Version(u32),
}

/// Find out what the file is; only reads.
fn state(db: &Connection, known: u32) -> std::result::Result<State, OpenError> {
    let tables: Vec<String> = db.prepare("SELECT name FROM sqlite_master WHERE type = 'table'")?.query_map([], |r| r.get(0))?.collect::<Result<_>>()?;
    if tables.is_empty() {
        return Ok(State::New);
    }
    if !["tapes", "entries", "meta"].iter().all(|t| tables.iter().any(|n| n == t)) {
        return Err(OpenError::NotCatalog);
    }
    let found: Option<Option<String>> = db.query_row("SELECT CAST(value AS TEXT) FROM meta WHERE key = 'schema'", [], |r| r.get(0)).optional()?;
    match found.flatten().and_then(|v| v.trim().parse::<u32>().ok()) {
        None | Some(0) => Err(OpenError::NoVersion),
        Some(found) if found > known => Err(OpenError::Newer { found, known }),
        Some(v) => Ok(State::Version(v)),
    }
}

/// `<file>-wal`, where SQLite keeps the latest changes.
fn wal(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push("-wal");
    s.into()
}

/// Open the database `path` and bring it to the version this program
/// knows. The upgrade, when there was one.
pub(crate) fn open(path: &Path) -> std::result::Result<(Connection, Option<Upgrade>), OpenError> {
    open_with(path, STEPS, path)
}

/// [`open`] with these steps, the copy named after `copy_as`.
fn open_with(path: &Path, steps: &[Step], copy_as: &Path) -> std::result::Result<(Connection, Option<Upgrade>), OpenError> {
    let pending = std::fs::metadata(wal(path)).is_ok_and(|m| m.len() > 0);
    let db = Connection::open(path)?;
    db.busy_timeout(Duration::from_secs(10))?;
    // a file that is refused isn't changed by closing it either: the
    // changes waiting in its log stay there
    if pending {
        db.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    }
    let done = match state(&db, 1 + steps.len() as u32)? {
        State::Version(v) if v as usize == 1 + steps.len() => None,
        _ => bring_up(&db, path, steps, copy_as)?,
    };
    db.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, false)?;
    Ok((db, done))
}

/// Make a new catalog, or upgrade an older one, after a copy of it.
fn bring_up(db: &Connection, path: &Path, steps: &[Step], copy_as: &Path) -> std::result::Result<Option<Upgrade>, OpenError> {
    let to = 1 + steps.len() as u32;
    // from here on nobody else writes; another program may be upgrading it
    // now, its copy can take a while
    db.busy_timeout(Duration::from_secs(120))?;
    db.execute_batch("BEGIN IMMEDIATE")?;
    db.busy_timeout(Duration::from_secs(10))?;
    let r = (|| {
        // it may have been made or upgraded since it was looked at
        let from = match state(db, to)? {
            State::Version(v) if v == to => return Ok(None),
            State::Version(v) => v,
            State::New => {
                create(db, steps)?;
                return Ok(None);
            }
        };
        let copy = copy(db, path, copy_as, from)?;
        let name = copy.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let r = (|| {
            for step in &steps[from as usize - 1..] {
                step(db)?;
            }
            set(db, "schema", &to.to_string())?;
            set(db, "upgrade", &format!("{from}|{to}|{name}"))
        })();
        if let Err(e) = r {
            // the catalog stays as it is: a copy at every try is no use
            let _ = std::fs::remove_file(&copy);
            return Err(OpenError::Upgrade { from, to, error: e.to_string() });
        }
        Ok(Some(Upgrade { from, to, copy: name }))
    })();
    let r = r.and_then(|done| {
        db.execute_batch("COMMIT").map_err(|e| match &done {
            Some(u) => OpenError::Upgrade { from: u.from, to, error: e.to_string() },
            None => e.into(),
        })?;
        Ok(done)
    });
    if r.is_err() {
        let _ = db.execute_batch("ROLLBACK");
    }
    r
}

/// The tables of a new catalog.
pub(crate) fn create(db: &Connection, steps: &[Step]) -> Result<()> {
    db.execute_batch(FIRST)?;
    for step in steps {
        step(db)?;
    }
    set(db, "schema", &(1 + steps.len()).to_string())
}

fn set(db: &Connection, key: &str, value: &str) -> Result<()> {
    db.execute("INSERT OR REPLACE INTO meta VALUES(?1, ?2)", params![key, value])?;
    Ok(())
}

/// The catalog's last upgrade, as it was noted in it.
pub(crate) fn last_upgrade(db: &Connection) -> Result<Option<Upgrade>> {
    let v: Option<String> = db.query_row("SELECT value FROM meta WHERE key = 'upgrade'", [], |r| r.get(0)).optional()?;
    Ok(v.and_then(|v| {
        let mut p = v.splitn(3, '|');
        Some(Upgrade { from: p.next()?.parse().ok()?, to: p.next()?.parse().ok()?, copy: p.next()?.to_owned() })
    }))
}

/// Copy the catalog `path` to a new file named after `copy_as`, and check
/// the copy. `db` holds the catalog's write lock, so it can't change
/// meanwhile. A copy that isn't good is deleted.
fn copy(db: &Connection, path: &Path, copy_as: &Path, version: u32) -> std::result::Result<PathBuf, OpenError> {
    let (file, created) = new_file(copy_as, version);
    let r = created.map_err(|e| e.to_string()).and_then(|()| {
        let r = write_copy(path, &file).map_err(|e| e.to_string()).and_then(|()| check_copy(db, &file, version));
        if r.is_err() {
            let _ = std::fs::remove_file(&file);
        }
        r
    });
    match r {
        Ok(()) => Ok(file),
        Err(error) => Err(OpenError::Copy { file, error }),
    }
}

/// Make an empty file for a copy, `catalog.schema-1.2026-12-18-153000.sqlite`
/// (UTC); never one that is there.
fn new_file(of: &Path, version: u32) -> (PathBuf, std::io::Result<()>) {
    let part = |p: Option<&std::ffi::OsStr>| p.map(|p| p.to_string_lossy().into_owned());
    let stem = part(of.file_stem()).unwrap_or_else(|| "catalog".into());
    let ext = part(of.extension()).unwrap_or_else(|| "sqlite".into());
    let now = Time::now().format();
    let stamp = format!("{}-{}", &now[..10], now[11..19].replace(':', ""));
    let mut n = 1;
    loop {
        let again = if n == 1 { String::new() } else { format!("-{n}") };
        let file = of.with_file_name(format!("{stem}.schema-{version}.{stamp}{again}.{ext}"));
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&file) {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 1000 => n += 1,
            r => return (file, r.map(drop)),
        }
    }
}

/// Copy with SQLite's backup, which takes the changes in the write-ahead
/// log too. It reads over a connection of its own: one that is writing
/// can't be copied from.
fn write_copy(from: &Path, to: &Path) -> Result<()> {
    let from = Connection::open_with_flags(from, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_URI)?;
    from.busy_timeout(Duration::from_secs(10))?;
    let mut db = Connection::open(to)?;
    match Backup::new(&from, &mut db)?.step(-1)? {
        StepResult::Done => {}
        _ => return Err(rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY), None)),
    }
    // one file, without a write-ahead log of its own
    db.pragma_update(None, "journal_mode", "DELETE")?;
    db.close().map_err(|(_, e)| e)
}

/// Whether the copy is whole: SQLite's check, the version, and as many
/// tapes and entries as the catalog `db` has.
fn check_copy(db: &Connection, file: &Path, version: u32) -> std::result::Result<(), String> {
    let text = |e: rusqlite::Error| e.to_string();
    let copy = Connection::open_with_flags(file, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_URI).map_err(text)?;
    let says: String = copy.query_row("PRAGMA integrity_check(1)", [], |r| r.get(0)).map_err(text)?;
    if says != "ok" {
        return Err(format!("its check found damage: {says}"));
    }
    if !matches!(state(&copy, version), Ok(State::Version(v)) if v == version) {
        return Err("its schema version isn't the catalog's".into());
    }
    let counts = |c: &Connection| c.query_row("SELECT (SELECT COUNT(*) FROM tapes), (SELECT COUNT(*) FROM entries)", [], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)));
    let (a, b) = (counts(db).map_err(text)?, counts(&copy).map_err(text)?);
    if a != b {
        return Err(format!("it holds {} tapes and {} entries, the catalog {} and {}", b.0, b.1, a.0, a.1));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Catalog;
    use std::fs;

    /// A folder of its own for a test's catalog.
    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lto-schema-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A catalog of the first layout, with a tape and its file.
    fn first(file: &Path) -> Connection {
        let db = Connection::open(file).unwrap();
        db.execute_batch(FIRST).unwrap();
        db.execute_batch(
            "INSERT INTO tapes(barcode, uuid, note, files, updated, imported) VALUES('OLD001L5', 'uuid-1', 'vault', 1, 77, 78);
             INSERT INTO entries VALUES('OLD001L5', '', 'a.txt', 0, 5, 1, 0, 0);",
        )
        .unwrap();
        db
    }

    fn copies(dir: &Path) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).filter(|p| p.to_string_lossy().contains(".schema-")).collect();
        v.sort();
        v
    }

    fn version(file: &Path) -> String {
        Connection::open(file).unwrap().query_row("SELECT value FROM meta WHERE key = 'schema'", [], |r| r.get(0)).unwrap()
    }

    fn columns(db: &Connection) -> Vec<String> {
        db.prepare("SELECT name FROM pragma_table_info('tapes')").unwrap().query_map([], |r| r.get(0)).unwrap().collect::<Result<_>>().unwrap()
    }

    /// The first layout, one with only some of the later columns, and the
    /// last one before versions: each is copied once and keeps its data.
    #[test]
    fn older_catalogs_are_copied_and_upgraded() {
        for (name, before) in [("first", ""), ("half", "ALTER TABLE tapes ADD COLUMN condition TEXT NOT NULL DEFAULT '';"), ("last", "all")] {
            let dir = folder(name);
            let file = dir.join("catalog.sqlite");
            let db = first(&file);
            match before {
                "all" => tape_columns(&db).unwrap(),
                sql => db.execute_batch(sql).unwrap(),
            }
            let old = columns(&db);
            drop(db);
            let c = Catalog::open(&file).unwrap();
            let t = c.tape("OLD001L5").unwrap().unwrap();
            assert_eq!((t.note.as_str(), t.files, t.appendable, t.overwritable), ("vault", 1, true, false));
            assert_eq!(t.data_written.map(|d| d.secs), Some(77));
            assert_eq!(c.children("OLD001L5", "").unwrap().unwrap().len(), 1);
            let up = c.upgraded().unwrap().clone();
            assert_eq!((up.from, up.to), (1, VERSION));
            let made = copies(&dir);
            assert_eq!(made, [dir.join(&up.copy)]);
            assert!(up.copy.starts_with("catalog.schema-1.2") && up.copy.ends_with(".sqlite"), "{}", up.copy);
            drop(c);
            // opened again: nothing to do, but it is still told
            let c = Catalog::open(&file).unwrap();
            assert_eq!((c.upgraded(), c.last_upgrade().unwrap()), (None, Some(up)));
            assert_eq!(copies(&dir).len(), 1);
            drop(c);
            // the copy is the old catalog, and can be used in its place
            assert_eq!((version(&made[0]), columns(&Connection::open(&made[0]).unwrap())), ("1".to_string(), old));
            assert_eq!(Catalog::open(&made[0]).unwrap().tape("OLD001L5").unwrap().unwrap().note, "vault");
            fs::remove_dir_all(&dir).unwrap();
        }
    }

    /// A new catalog has the version and the columns of an upgraded one,
    /// and no copy.
    #[test]
    fn a_new_catalog_is_not_copied() {
        let dir = folder("new");
        let (new, old) = (dir.join("new.sqlite"), dir.join("old.sqlite"));
        let c = Catalog::open(&new).unwrap();
        assert!(c.upgraded().is_none() && c.last_upgrade().unwrap().is_none() && copies(&dir).is_empty());
        drop(first(&old));
        assert_eq!(columns(&c.db), columns(&Catalog::open(&old).unwrap().db));
        drop(c);
        assert_eq!(version(&new), VERSION.to_string());
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Changes only in the write-ahead log, of a program that has the
    /// catalog open, are in the copy.
    #[test]
    fn the_copy_has_what_is_in_the_log() {
        let dir = folder("wal");
        let file = dir.join("catalog.sqlite");
        let db = first(&file);
        db.pragma_update(None, "journal_mode", "WAL").unwrap();
        db.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
        db.execute("INSERT INTO tapes(barcode) VALUES('NEW001L5')", []).unwrap();
        assert!(fs::metadata(wal(&file)).unwrap().len() > 0);
        let c = Catalog::open(&file).unwrap();
        let copy = Connection::open(dir.join(&c.upgraded().unwrap().copy)).unwrap();
        assert_eq!(copy.query_row("SELECT COUNT(*) FROM tapes", [], |r| r.get::<_, i64>(0)).unwrap(), 2);
        assert_eq!(c.tapes().unwrap().len(), 2);
        drop((copy, c, db));
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A newer catalog, one without a version, another program's database
    /// and a file that is none are refused and stay as they are.
    #[test]
    fn other_files_are_left_alone() {
        let dir = folder("other");
        let file = dir.join("catalog.sqlite");
        let refused = |file: &Path| {
            let before = fs::read(file).unwrap();
            let log = fs::read(wal(file)).ok();
            let e = Catalog::open(file).err().unwrap();
            assert!(fs::read(file).unwrap() == before && copies(&dir).is_empty(), "{e}");
            if log.as_ref().is_some_and(|l| !l.is_empty()) {
                assert!(fs::read(wal(file)).ok() == log, "{e}");
            }
            e
        };
        let db = first(&file);
        db.execute("UPDATE meta SET value = '99' WHERE key = 'schema'", []).unwrap();
        drop(db);
        assert!(matches!(refused(&file), OpenError::Newer { found: 99, known: VERSION }));
        // with changes still in its log, left by a program that died
        let db = Connection::open(&file).unwrap();
        db.pragma_update(None, "journal_mode", "WAL").unwrap();
        db.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true).unwrap();
        db.execute("UPDATE tapes SET note = 'later'", []).unwrap();
        drop(db);
        assert!(fs::metadata(wal(&file)).unwrap().len() > 0);
        assert!(matches!(refused(&file), OpenError::Newer { .. }));
        for bad in ["UPDATE meta SET value = 'x'", "UPDATE meta SET value = NULL", "DELETE FROM meta"] {
            let file = dir.join("bad.sqlite");
            let db = first(&file);
            db.execute_batch(bad).unwrap();
            drop(db);
            assert!(matches!(refused(&file), OpenError::NoVersion), "{bad}");
            fs::remove_file(&file).unwrap();
        }
        let file = dir.join("other.sqlite");
        Connection::open(&file).unwrap().execute_batch("CREATE TABLE tapes(x); INSERT INTO tapes VALUES(1)").unwrap();
        assert!(matches!(refused(&file), OpenError::NotCatalog));
        let file = dir.join("letter.txt");
        fs::write(&file, "Dear catalog, I am not a database. ".repeat(100)).unwrap();
        assert!(matches!(refused(&file), OpenError::NotCatalog));
        fs::remove_dir_all(&dir).unwrap();
    }

    /// No copy, or a bad one: no upgrade. A step that fails is taken back
    /// with those before it.
    #[test]
    fn a_failure_changes_nothing() {
        let dir = folder("fail");
        let file = dir.join("catalog.sqlite");
        drop(first(&file));
        let before = fs::read(&file).unwrap();
        // nowhere to put the copy
        let e = open_with(&file, STEPS, &dir.join("nowhere").join("catalog.sqlite")).err().unwrap();
        assert!(matches!(e, OpenError::Copy { .. }), "{e}");
        assert!(fs::read(&file).unwrap() == before);
        // the second step fails after changing things
        let steps: &[Step] = &[tape_columns, |db| db.execute_batch("DELETE FROM tapes; CREATE TABLE jobs(x); SELECT nonsense")];
        let e = open_with(&file, steps, &file).err().unwrap();
        assert!(matches!(e, OpenError::Upgrade { from: 1, to: 3, .. }), "{e}");
        assert!(fs::read(&file).unwrap() == before && copies(&dir).is_empty());
        // a damaged catalog has no good copy
        let db = Connection::open(&file).unwrap();
        for i in 0..2000 {
            db.execute("INSERT INTO entries VALUES('OLD001L5', '', ?1, 0, 5, 1, 0, 0)", [format!("file {i}")]).unwrap();
        }
        drop(db);
        let mut damaged = fs::read(&file).unwrap();
        let at = damaged.len() - 3 * 4096;
        damaged[at..at + 4096].fill(0xff);
        fs::write(&file, &damaged).unwrap();
        let e = Catalog::open(&file).err().unwrap();
        assert!(matches!(e, OpenError::Copy { .. }), "{e}");
        assert!(fs::read(&file).unwrap() == damaged && copies(&dir).is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    /// From version 2 only the later steps run; the copy says 2.
    #[test]
    fn a_later_step_is_added_to_the_list() {
        let dir = folder("later");
        let file = dir.join("catalog.sqlite");
        drop(Catalog::open(&file).unwrap());
        let mut steps = STEPS.to_vec();
        steps.push(|db| db.execute_batch("CREATE TABLE later(x)"));
        let (db, up) = open_with(&file, &steps, &file).unwrap();
        let up = up.unwrap();
        assert_eq!((up.from, up.to), (VERSION, VERSION + 1));
        assert!(up.copy.contains(&format!(".schema-{VERSION}.")));
        drop(db);
        assert!(matches!(Catalog::open(&file).err().unwrap(), OpenError::Newer { .. }), "this version doesn't know it");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Several programs opening it at once: one upgrades, the others wait.
    #[test]
    fn it_is_upgraded_once() {
        let dir = folder("once");
        for (name, mode) in [("a.sqlite", "DELETE"), ("b.sqlite", "WAL")] {
            let file = dir.join(name);
            first(&file).pragma_update(None, "journal_mode", mode).unwrap();
            let all: Vec<_> = (0..4)
                .map(|_| {
                    let file = file.clone();
                    std::thread::spawn(move || open(&file).map(|(_, up)| up.is_some()).map_err(|e| e.to_string()))
                })
                .collect();
            let did: Vec<bool> = all.into_iter().map(|t| t.join().unwrap().unwrap()).collect();
            assert_eq!(did.iter().filter(|d| **d).count(), 1);
        }
        assert_eq!(copies(&dir).len(), 2);
        // and new ones are made once
        let file = dir.join("new.sqlite");
        let all: Vec<_> = (0..4)
            .map(|_| {
                let file = file.clone();
                std::thread::spawn(move || open(&file).map(drop).map_err(|e| e.to_string()))
            })
            .collect();
        for t in all {
            t.join().unwrap().unwrap();
        }
        fs::remove_dir_all(&dir).unwrap();
    }
}
