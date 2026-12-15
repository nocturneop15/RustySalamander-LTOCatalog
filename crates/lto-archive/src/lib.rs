//! Jobs on a tape library with an offline catalog. The plugin and `ltocat`
//! both use them:
//!
//! - [`Archive::inventory`]: where every tape is;
//! - [`Archive::import`]: read a tape's index into the catalog;
//! - [`Archive::read`]: files from tapes, each tape read front to back;
//! - [`Archive::write`], [`Archive::mkdir`], [`Archive::rename`],
//!   [`Archive::delete`]: change a tape's volume;
//! - [`Archive::format`]: make a tape an empty LTFS volume;
//! - [`Archive::verify`]: read every file of tapes, to find what can't be.
//!
//! A tape whose label or index can't be read in one partition is used with
//! the other partition's, read-only ([`Ui::index_damaged`] says so). After
//! each use of a drive its TapeAlert flags are read: what they say about
//! the tape goes into the catalog ([`lto_catalog::Condition`]), and
//! everything they say waits in [`Archive::take_notices`] for the person.
//!
//! The tapes are in any number of libraries and standalone drives
//! ([`lto_scsi::site::Site`]). A tape in a standalone drive is identified by
//! the barcode in its cartridge memory, else by its LTFS volume: the
//! volume's UUID in the catalog, or the volume serial of its VOL1 label.
//!
//! A job that needs a tape no library or drive has asks [`Ui::missing_tape`]
//! what to do. Paths here are LTFS names, `\`-separated, the tape's barcode
//! first.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ltfs::{File, Index, Node, Time, Times, Volume};
use lto_catalog::{Catalog, Condition, Protection, Tape};
use lto_scsi::library::{Lease, LoadError};
use lto_scsi::log;
use lto_scsi::site::{Devices, Places, Site};
use lto_scsi::tape::{attr, TapeDrive};

mod backup;
pub mod digest;
mod prefetch;
pub mod restore;
pub use backup::{
    archive_set, archive_set_name, backup_set_name, clear_archive, dated, delete_source, set_archive, set_folder, BackupOptions, BackupReport, DeleteReport, DeleteSource,
    FileDone, FileId, InterimIndex, NewTapeProblem, TapeDone, COMMIT_EVERY,
};

/// What to do about a tape that no library or drive has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// It was put into a mail slot (or a magazine) or a drive: look again.
    Retry,
    /// Go on without it.
    Skip,
    /// Stop the job.
    Cancel,
    /// Scan the libraries' barcodes again and look at every tape in them
    /// (a magazine of fresh tapes put in): an answer to [`Ui::new_tape`];
    /// elsewhere taken as [`Answer::Retry`].
    Rescan,
}

/// What a job is doing now, for the person to follow it (the program's
/// status bar, `ltocat`'s output).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step<'a> {
    /// Looking for the libraries and drives.
    Devices,
    /// Getting the tape into a drive (a robot moving it, or waiting for one).
    Loading(&'a str),
    /// Waiting for a library to read what was put into its mail slot.
    Settling(&'a str),
    /// The tape is in this drive; its LTFS volume is being read.
    Mounting(&'a str, &'a str),
    /// Formatting the tape (minutes; can't be stopped halfway).
    Formatting(&'a str),
    /// Reading a file from the tape (tape, path).
    Reading(&'a str, &'a str),
    /// Writing a file onto the tape (tape, path).
    Writing(&'a str, &'a str),
    /// Writing the tape's index after a change.
    WritingIndex(&'a str),
    /// Backing up a folder onto this tape: (done, of) files and bytes, and
    /// the average speed of writing data so far in this backup, bytes a
    /// second (loading tapes and writing indexes not counted; None before
    /// any data was written).
    Backup { tape: &'a str, files: (u64, u64), bytes: (u64, u64), speed: Option<u64> },
    /// Waiting for a new tape for a backup to show up in a mail slot.
    NewTape,
    /// Scanning the libraries' barcodes again (the person asked, after
    /// changing magazines).
    Rescanning,
    /// Checking this tape: (done, of) files and bytes read, and the average
    /// speed of reading its data so far, bytes a second (loading the tape
    /// not counted; None before any data was read).
    Verifying { tape: &'a str, files: (u64, u64), bytes: (u64, u64), speed: Option<u64> },
    /// An archive deleting from disk the files found the same on the
    /// tapes: (done, of) files.
    Deleting { files: (u64, u64) },
}

/// One partition's label or index of a tape couldn't be read: the other
/// partition's was used, and the tape is read-only.
#[derive(Debug, Clone)]
pub struct IndexWarning {
    pub barcode: String,
    /// What couldn't be read.
    pub damage: Vec<ltfs::Damage>,
    /// The index used: its partition, generation and when it was written.
    pub partition: char,
    pub generation: u64,
    pub written: Time,
    /// The generation the catalog holds for the volume, when it is newer
    /// than the one used: files written since are listed in the catalog,
    /// but can't be read from the tape.
    pub catalog_generation: Option<u64>,
}

/// Something a drive said during a job, for the person (TapeAlert).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    /// The drive's name.
    pub drive: String,
    /// The tape that was in it.
    pub barcode: String,
    /// The TapeAlert flag raised; see [`lto_scsi::tapealert::describe`].
    pub flag: u8,
}

/// What a check of a tape found ([`Archive::verify`]).
#[derive(Debug, Clone, Default)]
pub struct VerifyReport {
    pub barcode: String,
    /// Files and bytes on the tape, and those read.
    pub total_files: u64,
    pub total_bytes: u64,
    pub files: u64,
    pub bytes: u64,
    /// Files that couldn't be read: (path on the tape, why).
    pub bad: Vec<(String, String)>,
    /// Files read whole whose data isn't what was written: its SHA-256
    /// differs from the one kept with the file (path on the tape, why).
    pub checksum_bad: Vec<(String, String)>,
    /// Files read whole and found the same as written (by their SHA-256).
    pub checksum_ok: u64,
    /// Files read whole that have no SHA-256 kept with them (written by
    /// another program, or before this one kept it): only shown readable.
    pub no_checksum: u64,
    /// One partition's label or index couldn't be read.
    pub damaged_index: bool,
    /// Skipped at the person's word (it wasn't put in).
    pub skipped: bool,
    /// Why the tape couldn't be checked (to the end).
    pub error: Option<String>,
}

/// How a job talks to the person behind it.
pub trait Ui {
    /// What the job is doing now; the default says nothing.
    fn step(&self, step: Step) {
        let _ = step;
    }
    /// Whether the person wants the job to stop.
    fn cancelled(&self) -> bool {
        false
    }
    /// No library or drive has the tape: ask for it. `places` says where
    /// it can be put (libraries' mail slots, standalone drives and what
    /// they hold). `skip` says whether skipping it is possible (a read of
    /// several tapes).
    fn missing_tape(&self, barcode: &str, tape: Option<&Tape>, skip: bool, places: &Places) -> Answer;
    /// A backup's tapes are full and `left` bytes are still to go: ask for
    /// a new tape (Retry: it was put in; Rescan: the libraries' tapes were
    /// changed, scan them again and use the fresh ones; anything else stops
    /// the backup). `problem` says why the last one put in wasn't taken.
    /// The default stops.
    fn new_tape(&self, left: u64, places: &Places, problem: Option<NewTapeProblem>) -> Answer {
        let _ = (left, places, problem);
        Answer::Cancel
    }
    /// The new tape put in for a backup isn't an LTFS volume (blank, or
    /// another format): Retry formats it and uses it, Skip asks for another
    /// tape, Cancel stops the backup. The default stops.
    ///
    /// **Destructive:** Retry erases the tape.
    fn confirm_format(&self, barcode: &str) -> Answer {
        let _ = barcode;
        Answer::Cancel
    }
    /// A backup's tapes are full, and `tape` holds files but may be
    /// overwritten (its settings let it be, and its retention has run out):
    /// Retry erases it and uses it, Skip passes it over, Cancel stops the
    /// backup. The default passes it over: nothing is erased unasked.
    ///
    /// **Destructive:** Retry erases the tape and the files on it.
    fn confirm_overwrite(&self, tape: &Tape) -> Answer {
        let _ = tape;
        Answer::Skip
    }
    /// A tape's label or index couldn't be read in one partition; the job
    /// goes on with the other partition's, read-only, once this returns
    /// (the plugin shows it in a window the person closes). The default
    /// says nothing.
    fn index_damaged(&self, warning: &IndexWarning) {
        let _ = warning;
    }
    /// Format was asked for `barcode`, but the cartridge in the drive
    /// `drive` can't be shown to be that tape (`why`: it is blank, or what it
    /// says doesn't settle it): true formats the tape in that drive. The
    /// default doesn't.
    ///
    /// **Destructive:** true erases a cartridge that may be another tape.
    fn confirm_format_unidentified(&self, barcode: &str, drive: &str, why: &str) -> bool {
        let _ = (barcode, drive, why);
        false
    }
    /// The cartridge loaded as `tape` doesn't hold the volume the catalog
    /// has for it (`found`: none at all, or another one, maybe one the
    /// catalog has under another barcode): it was erased or formatted again.
    /// True clears the catalog's listing and settings of the tape (and of
    /// that other barcode), as if it were imported for the first time; the
    /// volume on it, if any, is then read in. The default keeps them.
    ///
    /// **Destructive** (to the catalog): true forgets what the catalog
    /// listed on the tape; the tape itself is unchanged.
    fn confirm_start_over(&self, tape: &Tape, found: &OnTape) -> bool {
        let _ = (tape, found);
        false
    }
    /// An archive's files are on the tapes: `files` (`bytes`) to delete
    /// from disk (read back the same, when they were checked; `not_same`
    /// weren't). True deletes them. The default keeps them.
    ///
    /// **Destructive:** true deletes the files from disk for good.
    fn confirm_delete(&self, files: u64, bytes: u64, not_same: u64) -> bool {
        let _ = (files, bytes, not_same);
        false
    }
    /// The cartridge in the standalone drive `drive` is taken for `barcode`
    /// only by a guess: its memory holds no barcode, and its LTFS label's
    /// serial `serial` begins `barcode` (the catalog's only tape not yet
    /// imported that does). True uses it as that tape and writes the
    /// barcode into its memory, so it isn't asked again; the default
    /// doesn't use it.
    ///
    /// **Destructive** if wrong: what the job writes goes onto another
    /// cartridge, listed under `barcode`.
    fn confirm_identity(&self, barcode: &str, drive: &str, serial: &str) -> bool {
        let _ = (barcode, drive, serial);
        false
    }
    /// A backup's tape failed with `error` (it couldn't be read or written)
    /// and `left` bytes are still to go: Retry goes on with another tape,
    /// anything else stops the backup. The default stops.
    fn tape_failed(&self, barcode: &str, error: &str, left: u64) -> Answer {
        let _ = (barcode, error, left);
        Answer::Cancel
    }
}

/// The xattr of a volume's root folder that carries the tape's protection.
const PROTECTION_XATTR: &str = "ltocatalog.protection";

/// A tape's protection as written onto it with each index
/// (`overwritable=0;retention=30;set=<seconds>`): the catalog's settings
/// when the index was written, and when they were last set there. Format
/// takes the stricter of the tape's and the catalog's, unless the
/// catalog's were set later than the tape's (a deliberate change).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TapeProtection {
    overwritable: bool,
    retention_days: u32,
    /// When they were set (seconds; 0: never).
    set: i64,
}

impl TapeProtection {
    fn text(&self) -> String {
        format!("overwritable={};retention={};set={}", self.overwritable as u8, self.retention_days, self.set)
    }

    /// From an index; `None` when it has none (written by other software,
    /// or before 0.5.2). One that can't be read is taken as strict as can be.
    fn of(index: &Index) -> Option<TapeProtection> {
        let x = index.root.xattrs.iter().find(|x| x.key == PROTECTION_XATTR)?;
        let mut p = TapeProtection { overwritable: false, retention_days: lto_catalog::MAX_RETENTION_DAYS, set: i64::MAX };
        let mut parsed = (None, None, None);
        for part in x.value.split(';') {
            match part.split_once('=') {
                Some(("overwritable", v)) => parsed.0 = v.parse::<u8>().ok().map(|v| v == 1),
                Some(("retention", v)) => parsed.1 = v.parse::<u32>().ok(),
                Some(("set", v)) => parsed.2 = v.parse::<i64>().ok(),
                _ => {}
            }
        }
        if let (Some(o), Some(r), Some(s)) = parsed {
            p = TapeProtection { overwritable: o, retention_days: r.min(lto_catalog::MAX_RETENTION_DAYS), set: s };
        }
        Some(p)
    }
}

/// What a cartridge holds instead of the volume the catalog has for its
/// barcode ([`Ui::confirm_start_over`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OnTape {
    /// No LTFS volume (blank, erased, or another format).
    Nothing,
    /// Another LTFS volume; `belongs_to`: the barcode the catalog has it
    /// under.
    Volume { uuid: String, belongs_to: Option<String> },
}

/// A Ui that asks nothing: missing tapes stop the job.
pub struct NoUi;

impl Ui for NoUi {
    fn missing_tape(&self, _: &str, _: Option<&Tape>, _: bool, _: &Places) -> Answer {
        Answer::Cancel
    }
}

/// Why a job failed.
#[derive(Debug)]
pub enum Error {
    /// No library and no tape drive could be used.
    NoLibrary(String),
    /// No library or drive has the tape, and the person didn't put it in.
    NotInLibrary(String),
    /// The tape isn't in the catalog (it was never imported).
    NotInCatalog(String),
    /// The tape holds no LTFS volume.
    NotLtfs(String),
    /// The tape's settings say it takes no new files: nothing is written
    /// onto it (nor deleted or renamed on it).
    NotAppendable(String),
    /// The tape holds files that may not be erased: it isn't overwritable,
    /// or its retention hasn't run out. Its settings have to change first.
    Protected {
        barcode: String,
        why: Protection,
    },
    /// The catalog's contents of the tape were older than the tape's; they
    /// have been updated, and the change was not made.
    StaleCatalog(String),
    /// Items that aren't on the tape.
    Missing(Vec<String>),
    /// Tapes skipped at the person's request.
    Skipped(Vec<String>),
    /// Not enough space on the tape: (needed, free) bytes.
    NoSpace(u64, u64),
    /// Not possible (writing at the top level, a name in use…).
    Refused(String),
    /// A file read whole from a tape isn't what was written there: its
    /// SHA-256 differs from the one kept with it. It wasn't finished on
    /// disk.
    Checksum(String),
    /// The drive that was to hold `wanted` holds a cartridge that says it is
    /// `found` (the library's drives matched to the wrong tape devices, or
    /// tapes moved outside this program); nothing was done to it.
    WrongTape {
        wanted: String,
        found: String,
        drive: String,
    },
    /// The tape mounted as `barcode` holds another LTFS volume than the one
    /// the catalog has for it (`belongs_to`: the tape the catalog has that
    /// volume for); nothing was done to it, the catalog wasn't changed.
    OtherVolume {
        barcode: String,
        catalog: String,
        tape: String,
        belongs_to: Option<String>,
    },
    Cancelled,
    Library(lto_scsi::Error),
    Ltfs(ltfs::Error),
    Catalog(lto_catalog::Error),
    Io(io::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::NoLibrary(m) => write!(f, "no tape library or drive can be used: {m}"),
            Error::NotInLibrary(b) => write!(f, "tape {b} is in no library or tape drive"),
            Error::NotInCatalog(b) => write!(f, "tape {b} is not in the catalog; import it first"),
            Error::NotLtfs(b) => write!(f, "tape {b} isn't formatted for LTFS"),
            Error::NotAppendable(b) => write!(f, "tape {b} is set not to take new files (it isn't appendable): nothing was written onto it. Make it appendable to write onto it: Tape settings in the plugin, or ltocat tape {b} --appendable yes"),
            Error::Protected { barcode, why: Protection::NotOverwritable } => {
                write!(f, "tape {barcode} holds files and isn't overwritable: it wasn't erased. Make it overwritable first: Tape settings in the plugin, or ltocat tape {barcode} --overwritable yes")
            }
            Error::Protected { barcode, why: Protection::Retained(until) } => {
                write!(f, "tape {barcode} holds files kept until {} (its retention): it wasn't erased. Shorten its retention first: Tape settings in the plugin, or ltocat tape {barcode} --retention <days>", &until.format()[..10])
            }
            Error::StaleCatalog(b) => write!(f, "the catalog of tape {b} was out of date; it has been updated from the tape, check the files and try again"),
            Error::Missing(p) => write!(f, "not on the tape: {}", p.join(", ")),
            Error::Skipped(b) => write!(f, "tapes skipped: {}", b.join(", ")),
            Error::NoSpace(need, free) => write!(f, "not enough space on the tape: {need} bytes needed, {free} free"),
            Error::Refused(m) => write!(f, "{m}"),
            Error::Checksum(p) => write!(f, "\"{p}\" was read from the tape, but its data isn't what was written (its SHA-256 differs); it wasn't copied"),
            Error::WrongTape { wanted, found, drive } => write!(
                f,
                "drive {drive} was to hold tape {wanted}, but the cartridge in it says it is {found}; nothing was done to it. The library's drives may be matched to the wrong tape devices, or tapes were moved outside this program: run an inventory, and check `ltocat selftest`"
            ),
            Error::OtherVolume { barcode, catalog, tape, belongs_to } => {
                write!(f, "the tape mounted as {barcode} holds the LTFS volume {tape}, but the catalog has the volume {catalog} for {barcode}")?;
                if let Some(b) = belongs_to {
                    write!(f, " (the volume in the drive is tape {b}'s)")?;
                }
                write!(f, "; nothing was done to it and the catalog wasn't changed. Run an inventory; if the tape was formatted again by another program, forget it (take it out of the catalog), then import it")
            }
            Error::Cancelled => write!(f, "cancelled"),
            Error::Library(e) => write!(f, "{e}"),
            Error::Ltfs(e) => write!(f, "{e}"),
            Error::Catalog(e) => write!(f, "the catalog: {e}"),
            Error::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<lto_scsi::Error> for Error {
    fn from(e: lto_scsi::Error) -> Error {
        Error::Library(e)
    }
}
impl From<ltfs::Error> for Error {
    fn from(e: ltfs::Error) -> Error {
        match e {
            ltfs::Error::Cancelled => Error::Cancelled,
            e => Error::Ltfs(e),
        }
    }
}
impl From<lto_catalog::Error> for Error {
    fn from(e: lto_catalog::Error) -> Error {
        Error::Catalog(e)
    }
}
impl From<io::Error> for Error {
    fn from(e: io::Error) -> Error {
        if e.kind() == io::ErrorKind::Interrupted {
            Error::Cancelled
        } else {
            Error::Io(e)
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// Where files read from tapes go.
pub trait ReadSink {
    /// A folder (empty ones too): `path` starts with the barcode.
    fn dir(&mut self, path: &str, modified: Time) -> io::Result<()>;
    /// A file begins; false: not wanted, skip it.
    fn begin(&mut self, path: &str, size: u64, modified: Time) -> io::Result<bool>;
    /// The next bytes of the file begun; false: stop everything.
    fn write(&mut self, data: &[u8]) -> io::Result<bool>;
    /// The file is complete.
    fn end(&mut self) -> io::Result<()>;
}

/// The tape devices and the catalog.
pub struct Archive {
    devices: Box<dyn Devices>,
    site: Mutex<Option<Arc<Site>>>,
    pub catalog: Mutex<Catalog>,
    creator: String,
    /// What the drives said since the last [`Archive::take_notices`].
    notices: Mutex<Vec<Notice>>,
    /// Bytes a copy onto a tape reads from disk ahead of the tape
    /// ([`Archive::set_read_ahead`]; 0: none).
    read_ahead: std::sync::atomic::AtomicU64,
    /// The libraries scanned every slot's barcode since this was opened
    /// ([`Archive::rescanned`]).
    rescanned: std::sync::atomic::AtomicBool,
}

/// How long to wait for a library to read what was put into its mail slot
/// (an IBM TS3100 takes about a minute after its door is closed).
pub const SETTLE_LIMIT: Duration = Duration::from_secs(180);
/// After Retry, how long to look for the tape before asking again (a tape
/// put into a mail slot takes a while to show up).
pub const RETRY_WAIT: Duration = Duration::from_secs(30);
/// Between two looks at a library that is still reading its mail slot.
const SETTLE_PAUSE: Duration = Duration::from_secs(3);

/// Split `BARCODE\path` into the barcode and the path inside the tape.
pub fn split_tape(path: &str) -> (String, String) {
    let parts = ltfs::index::split(path);
    match parts.split_first() {
        Some((b, rest)) => ((*b).to_owned(), rest.join("\\")),
        None => (String::new(), String::new()),
    }
}

/// What a cartridge says it is.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Said {
    /// The barcode in its cartridge memory (written by a library, by
    /// Format, or by other LTFS software).
    Barcode(String),
    /// The volume serial of its LTFS VOL1 label: the barcode's first six
    /// characters.
    Serial(String),
}

impl Said {
    /// Whether it is the tape `barcode`. A barcode in the memory may be
    /// written whole or cut to six characters.
    fn is(&self, barcode: &str) -> bool {
        let want: String = barcode.trim().to_uppercase();
        match self {
            Said::Barcode(b) => {
                let b = b.trim().to_uppercase();
                let (short, long) = if b.len() <= want.len() { (&b, &want) } else { (&want, &b) };
                b == want || (short.len() >= 6 && long.starts_with(short.as_str()))
            }
            Said::Serial(s) => {
                let alnum: String = want.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
                alnum.starts_with(&s.to_uppercase())
            }
        }
    }

    fn text(&self) -> String {
        match self {
            Said::Barcode(b) => b.trim().to_owned(),
            Said::Serial(s) => format!("{s}…"),
        }
    }
}

/// What the cartridge in `drive` says it is, `None` when it says nothing
/// (a new tape, or one that can't be read): the barcode in its memory, else
/// the volume serial of its LTFS label.
fn cartridge_says(drive: &mut TapeDrive) -> Option<Said> {
    if let Ok(Some(v)) = drive.read_attribute(0, attr::BARCODE) {
        let b = lto_scsi::ascii(&v);
        if !b.trim().is_empty() {
            return Some(Said::Barcode(b.trim().to_owned()));
        }
    }
    match ltfs::volume::identify(drive) {
        Ok(Some((volser, _))) if !volser.trim().is_empty() => Some(Said::Serial(volser.trim().to_owned())),
        _ => None,
    }
}

/// How the cartridge in a standalone drive was told ([`Archive::identify`]).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Told {
    /// The barcode in its memory.
    Memory,
    /// Its LTFS volume, which the catalog has under the barcode.
    Volume,
    /// The catalog's one tape not imported yet whose barcode begins with
    /// its label's serial (this one): a guess.
    Guessed(String),
    /// Its label's serial, a tape the catalog doesn't know.
    Serial,
    /// Blank, taken for the tape to format.
    Blank,
}

impl Told {
    fn text(&self) -> String {
        match self {
            Told::Memory => "from the barcode in its memory".into(),
            Told::Volume => "from its LTFS volume, known to the catalog".into(),
            Told::Guessed(s) => format!("GUESSED: its memory holds no barcode, its LTFS label's serial {s} begins that barcode of a tape not imported yet"),
            Told::Serial => "from its LTFS label's serial (a tape the catalog doesn't know)".into(),
            Told::Blank => "blank, taken for the tape to format".into(),
        }
    }
}

impl Archive {
    pub fn new(devices: Box<dyn Devices>, catalog: Catalog, creator: &str) -> Archive {
        Archive {
            devices,
            site: Mutex::new(None),
            catalog: Mutex::new(catalog),
            creator: creator.to_owned(),
            notices: Mutex::new(Vec::new()),
            read_ahead: std::sync::atomic::AtomicU64::new(0),
            rescanned: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Whether the libraries scanned every slot's barcode (INITIALIZE
    /// ELEMENT STATUS) since this was opened: where the tapes are is then
    /// what the libraries read, not what they kept.
    pub fn rescanned(&self) -> bool {
        self.rescanned.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Whether the catalog is sure about the tape: the libraries were
    /// rescanned, the tape is in one of them (or a drive), and a load showed
    /// the cartridge to hold what the catalog has for it, without it leaving
    /// the libraries since ([`Tape::confirmed`]).
    pub fn sure_of(&self, t: &Tape) -> bool {
        self.rescanned() && t.in_library() && t.confirmed.is_some()
    }

    /// How many bytes a copy onto a tape ([`Archive::write`]) reads from
    /// disk ahead of the tape, while it writes (0: none, each file is read
    /// when it is written). A backup has its own, in its options.
    pub fn set_read_ahead(&self, bytes: u64) {
        self.read_ahead.store(bytes, std::sync::atomic::Ordering::Relaxed);
    }

    /// The libraries and drives, opened the first time they are needed.
    pub fn site(&self) -> Result<Arc<Site>> {
        let mut l = self.site.lock().unwrap();
        if let Some(site) = &*l {
            return Ok(site.clone());
        }
        let site = Arc::new(Site::open(&*self.devices).map_err(|e| Error::NoLibrary(e.to_string()))?);
        *l = Some(site.clone());
        drop(l);
        // where everything is, at once
        let _ = site.refresh(false, &|d| self.identify(d, None));
        let _ = self.record_locations(&site);
        Ok(site)
    }

    /// The libraries and drives if they are open already (for status lines).
    pub fn site_if_open(&self) -> Option<Arc<Site>> {
        self.site.lock().unwrap().clone()
    }

    /// Look for the devices again at their next use (a library or drive
    /// connected since), unless a job is using them now.
    pub fn reopen_if_idle(&self) {
        let mut l = self.site.lock().unwrap();
        if l.as_ref().is_some_and(|s| Arc::strong_count(s) == 1) {
            *l = None;
        }
    }

    /// The LTFS label of the tape (got into a drive as a job would), or
    /// `None` when it holds no LTFS volume.
    pub fn label(&self, barcode: &str, ui: &dyn Ui) -> Result<Option<ltfs::Label>> {
        let site = self.site()?;
        let mut lease = self.acquire(&site, barcode, ui, false, false)?.expect("no skip");
        Ok(ltfs::probe(lease.drive())?)
    }

    /// Get `barcode` into a drive (asking for it as a job would) and leave
    /// it there: the drive's name.
    pub fn load(&self, barcode: &str, ui: &dyn Ui) -> Result<String> {
        let site = self.site()?;
        let lease = self.acquire(&site, barcode, ui, false, false)?.expect("no skip");
        Ok(lease.drive_name.clone())
    }

    fn record_locations(&self, site: &Site) -> Result<()> {
        self.catalog.lock().unwrap().set_locations(&site.locations())?;
        Ok(())
    }

    /// Read the libraries' inventories again, look into the standalone
    /// drives, and record where every tape is.
    pub fn inventory(&self, rescan: bool) -> Result<Arc<Site>> {
        let site = self.site()?;
        site.refresh(rescan, &|d| self.identify(d, None))?;
        if rescan {
            self.rescanned.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.record_locations(&site)?;
        Ok(site)
    }

    /// Which tape is in a standalone drive (loaded and ready):
    ///
    /// 1. the barcode in its cartridge memory (written by a library, by
    ///    Format, or by other LTFS software);
    /// 2. its LTFS volume's UUID, for a tape the catalog has seen;
    /// 3. the volume serial of its VOL1 label (the barcode's first six
    ///    characters): the catalog's one tape not yet imported whose barcode
    ///    starts with it, else, for a tape never seen, the serial itself.
    ///
    /// A tape without LTFS and without a barcode is unknown, except to a
    /// Format, which takes it as `blank_as`.
    fn identify(&self, drive: &mut TapeDrive, blank_as: Option<&str>) -> Option<String> {
        let found = self.identify_inner(drive, blank_as);
        match &found {
            Some((b, how)) => log!("identify the cartridge in a drive: {b}, {}", how.text()),
            None => log!("identify the cartridge in a drive: unknown"),
        }
        found.map(|(b, _)| b)
    }

    fn identify_inner(&self, drive: &mut TapeDrive, blank_as: Option<&str>) -> Option<(String, Told)> {
        if let Ok(Some(v)) = drive.read_attribute(0, attr::BARCODE) {
            let b = lto_scsi::ascii(&v);
            if !b.is_empty() {
                return Some((b.to_uppercase(), Told::Memory));
            }
        }
        match ltfs::volume::identify(drive) {
            Ok(Some((volser, label))) => {
                let cat = self.catalog.lock().unwrap();
                if let Ok(Some(t)) = cat.tape_by_uuid(&label.volume_uuid) {
                    return Some((t.barcode, Told::Volume));
                }
                let volser = volser.to_uppercase();
                if volser.is_empty() {
                    return None;
                }
                let tapes = cat.tapes().unwrap_or_default();
                // a full barcode beginning with the serial, of a tape not imported yet
                let fresh: Vec<&Tape> = tapes.iter().filter(|t| t.uuid.is_empty() && t.barcode.len() > volser.len() && t.barcode.to_uppercase().starts_with(&volser)).collect();
                match fresh[..] {
                    [one] => Some((one.barcode.clone(), Told::Guessed(volser))),
                    // a tape of that name holds another volume: can't tell
                    [] if !tapes.iter().any(|t| t.barcode.eq_ignore_ascii_case(&volser) && !t.uuid.is_empty()) => Some((volser, Told::Serial)),
                    _ => None,
                }
            }
            Ok(None) => blank_as.map(|b| (b.to_owned(), Told::Blank)),
            Err(_) => None,
        }
    }

    /// Get `barcode` into a drive, asking for it while no library or drive
    /// has it. In a library, the cartridge put into the drive is checked to
    /// be that tape ([`cartridge_says`]); if it says it is another one,
    /// [`Error::WrongTape`]. `blank`: a tape without LTFS or barcode in a standalone drive
    /// is taken as this one (for Format).
    fn acquire<'s>(&self, site: &'s Site, barcode: &str, ui: &dyn Ui, skip: bool, blank: bool) -> Result<Option<Lease<'s>>> {
        let blank_as = blank.then_some(barcode);
        let identify = |d: &mut TapeDrive| self.identify(d, blank_as);
        // a library still reading its mail slot was waited for
        let mut waited = false;
        log!("acquire {barcode}: skip {skip}, blank {blank}");
        loop {
            ui.step(Step::Loading(barcode));
            // two cartridges carry the barcode: which one a robot (or the
            // catalog) would take can't be told, so neither is used. Read
            // again first: what was last read may be old.
            if site.duplicated(barcode).is_some() {
                let _ = site.refresh(false, &identify);
                if let Some(places) = site.duplicated(barcode) {
                    log!("acquire {barcode}: REFUSED: more than one cartridge carries it: {}", places.join(", "));
                    return Err(Error::Refused(format!(
                        "tape {barcode} wasn't used: more than one cartridge carries that barcode ({}). Take out all of them but one, or label them apart",
                        places.join(", ")
                    )));
                }
            }
            match site.acquire(barcode, &identify, &|| ui.cancelled()) {
                Ok(mut l) => {
                    log!("acquire {barcode}: in {}{}", l.drive_name, if l.standalone() { " (standalone)" } else { "" });
                    // a standalone drive's cartridge taken for the tape only
                    // because its label's serial begins the barcode: used
                    // when the person says it is the tape (Format asks in
                    // may_format)
                    if l.standalone() && !blank {
                        if let Some((_, Told::Guessed(volser))) = self.identify_inner(l.drive(), None) {
                            let drive = l.drive_name.clone();
                            let yes = ui.confirm_identity(barcode, &drive, &volser);
                            log!("acquire {barcode}: the cartridge in {drive} was guessed from its serial {volser}; asked: {}", if yes { "it is" } else { "no" });
                            if !yes {
                                drop(l);
                                return Err(Error::Refused(format!(
                                    "the cartridge in drive {drive} wasn't used as tape {barcode}: its memory holds no barcode, and only its LTFS label's serial {volser} begins that barcode"
                                )));
                            }
                            // the barcode into its memory: the cartridge says
                            // it from now on, and isn't asked about again
                            let mut tag = [b' '; 32];
                            for (i, b) in barcode.bytes().take(32).enumerate() {
                                tag[i] = b;
                            }
                            if let Err(e) = l.drive().write_attribute(0, attr::BARCODE, lto_scsi::tape::FORMAT_ASCII, &tag) {
                                log!("acquire {barcode}: the barcode couldn't be written into the cartridge's memory: {e}");
                            }
                        }
                    }
                    // a library's drive: the cartridge in it must agree that it is
                    // the tape, before anything is read or written (a format of
                    // the wrong tape destroys it)
                    if !l.standalone() {
                        let said = cartridge_says(l.drive());
                        log!("acquire {barcode}: the cartridge says {}", said.as_ref().map(|s| s.text()).unwrap_or_else(|| "nothing".into()));
                        if let Some(found) = said.filter(|s| !s.is(barcode)) {
                            let drive = l.drive_name.clone();
                            drop(l);
                            let _ = site.refresh(false, &identify);
                            let _ = self.record_locations(site);
                            return Err(Error::WrongTape { wanted: barcode.to_owned(), found: found.text(), drive });
                        }
                    }
                    let _ = self.record_locations(site);
                    ui.step(Step::Mounting(barcode, &l.drive_name));
                    return Ok(Some(l));
                }
                Err(LoadError::Cancelled) => return Err(Error::Cancelled),
                Err(LoadError::Scsi(e)) => {
                    log!("acquire {barcode}: failed: {e}");
                    return Err(e.into());
                }
                Err(LoadError::NotInLibrary(_)) => {
                    log!("acquire {barcode}: in no library or drive");
                    // everything was looked at again: record where things are
                    let _ = self.record_locations(site);
                    // a tape just put into a mail slot, not read yet: wait for it
                    // before asking
                    if !waited && site.settling() {
                        waited = true;
                        self.settle(site, barcode, &identify, ui, Duration::ZERO)?;
                        continue;
                    }
                    let tape = self.catalog.lock().unwrap().tape(barcode)?;
                    // no empty standalone drive: eject the idle one's tape
                    let ejected = site.make_room();
                    let places = Places { ejected, ..site.places() };
                    let answer = ui.missing_tape(barcode, tape.as_ref(), skip, &places);
                    log!("acquire {barcode}: asked for it, answer {answer:?}");
                    match answer {
                        Answer::Retry | Answer::Rescan => {
                            // pressed before the library read its mail slot: wait for that
                            waited = true;
                            self.settle(site, barcode, &identify, ui, RETRY_WAIT)?;
                            self.record_locations(site)?;
                        }
                        Answer::Skip if skip => return Ok(None),
                        Answer::Skip | Answer::Cancel => return Err(if ui.cancelled() { Error::Cancelled } else { Error::NotInLibrary(barcode.to_owned()) }),
                    }
                }
            }
        }
    }

    /// Read the libraries and drives again, until `barcode` is where it can
    /// be used (a library's robot can reach it, or a standalone drive holds
    /// it), every few seconds: for `patience` (after Retry, the tape may take
    /// a while to show up), and longer while a library is still taking in
    /// its mail slot (it hasn't read the barcode of a tape put there, or
    /// answers "not ready" meanwhile), for at most [`SETTLE_LIMIT`]. Cancel
    /// stops the wait.
    fn settle(&self, site: &Site, barcode: &str, identify: lto_scsi::site::Identify, ui: &dyn Ui, patience: Duration) -> Result<()> {
        let start = Instant::now();
        loop {
            let busy = match site.refresh(false, identify) {
                Ok(()) => None,
                Err(e) if e.sense().is_some_and(|s| s.key == lto_scsi::sense::key::NOT_READY) => Some(e),
                Err(e) => return Err(e.into()),
            };
            let here = site.reachable(barcode) || site.loaded().iter().any(|b| b.eq_ignore_ascii_case(barcode));
            if busy.is_none() && (here || (!site.settling() && start.elapsed() >= patience)) {
                return Ok(());
            }
            if start.elapsed() >= SETTLE_LIMIT {
                return match busy {
                    Some(e) => Err(e.into()),
                    None => Ok(()),
                };
            }
            ui.step(Step::Settling(barcode));
            let pause = Instant::now();
            while pause.elapsed() < SETTLE_PAUSE {
                if ui.cancelled() {
                    return Err(Error::Cancelled);
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }

    /// Put the volume's index into the catalog, with the space left.
    fn record(&self, v: &mut Volume) -> Result<()> {
        let dp = ltfs::volume::part_number(v.label.data_partition) as u8;
        let (remaining, capacity) = v.drive().capacity(dp).unwrap_or((None, None));
        // a WORM tape is listed as write-protected: no backup picks it
        let wp = v.read_only.is_some() && (v.drive().write_protected().unwrap_or(false) || v.drive().worm().unwrap_or(false));
        let (files, bytes) = v.index.totals();
        log!(
            "catalog {}: recorded volume {}, generation {}, {files} files, {}; free: {} of {}",
            v.barcode,
            v.index.volume_uuid,
            v.index.generation,
            lto_scsi::log::bytes(bytes),
            lto_scsi::log::or_unknown(remaining.map(lto_scsi::log::bytes)),
            lto_scsi::log::or_unknown(capacity.map(lto_scsi::log::bytes))
        );
        let mut cat = self.catalog.lock().unwrap();
        cat.import(&v.barcode, &v.index, capacity, remaining, wp)?;
        // read from both partitions as written: the catalog is the tape's
        cat.set_confirmed(&v.barcode, v.damage.is_empty())?;
        Ok(())
    }

    /// Whether the catalog holds the volume's index as it is on the tape;
    /// if not, it is updated, and false comes back.
    fn sync(&self, v: &mut Volume) -> Result<bool> {
        let known = self.catalog.lock().unwrap().tape(&v.barcode)?;
        let current = known.as_ref().is_some_and(|t| t.uuid == v.index.volume_uuid && t.generation == v.index.generation);
        match &known {
            Some(t) => log!(
                "catalog {}: holds volume {} generation {} (written {}, imported {}); the tape holds {} generation {} (written {}): {}",
                v.barcode,
                if t.uuid.is_empty() { "(none)" } else { t.uuid.as_str() },
                t.generation,
                lto_scsi::log::or_unknown(t.updated.map(|x| x.format())),
                lto_scsi::log::or_unknown(t.imported.map(|x| x.format())),
                v.index.volume_uuid,
                v.index.generation,
                v.index.update_time.format(),
                if current { "the same" } else { "OUT OF DATE, updated from the tape" }
            ),
            None => log!("catalog {}: not in the catalog; the tape holds {} generation {}", v.barcode, v.index.volume_uuid, v.index.generation),
        }
        // another volume than the catalog's for this barcode, or a volume
        // the catalog has under another barcode: never recorded under this one
        let owner = self.catalog.lock().unwrap().tape_by_uuid(&v.index.volume_uuid)?.map(|o| o.barcode).filter(|o| !o.eq_ignore_ascii_case(&v.barcode));
        let catalogs = known.as_ref().map(|t| t.uuid.clone()).unwrap_or_default();
        if (!catalogs.is_empty() && catalogs != v.index.volume_uuid) || owner.is_some() {
            let belongs_to = owner;
            log!("catalog {}: ANOTHER VOLUME in the drive ({} belongs to {}): stopped", v.barcode, v.index.volume_uuid, belongs_to.as_deref().unwrap_or("no tape in the catalog"));
            self.catalog.lock().unwrap().set_confirmed(&v.barcode, false)?;
            return Err(Error::OtherVolume { barcode: v.barcode.clone(), catalog: catalogs, tape: v.index.volume_uuid.clone(), belongs_to });
        }
        if current {
            self.catalog.lock().unwrap().set_confirmed(&v.barcode, v.damage.is_empty())?;
        }
        if !current {
            // one partition's index couldn't be read and the other's is
            // older than the catalog's: the catalog isn't set back
            if !v.damage.is_empty() && self.catalog_is_newer(v)? {
                log!("catalog {}: kept: newer than the index that could be read", v.barcode);
                return Ok(false);
            }
            self.record(v)?;
        }
        Ok(current)
    }

    /// Read the tape's index into the catalog (whether it holds LTFS at
    /// all, too). The volume's index comes back, `None` for a tape without LTFS.
    pub fn import(&self, barcode: &str, ui: &dyn Ui) -> Result<Option<Index>> {
        log!("job: import {barcode}");
        let site = self.site()?;
        let mut lease = self.acquire(&site, barcode, ui, false, false)?.expect("no skip");
        let drive = lease.drive();
        if ltfs::probe(drive)?.is_none() {
            let wp = drive.write_protected().unwrap_or(false) || drive.worm().unwrap_or(false);
            // the catalog has a volume for this barcode: its listing is
            // thrown away only when the person says so
            if let Err(e) = self.volume_gone(barcode, Some(wp), ui) {
                drop(lease);
                return Err(e);
            }
            self.catalog.lock().unwrap().mark_not_ltfs(barcode, wp)?;
            return Ok(None);
        }
        let r = self.mount(drive, barcode, ui).and_then(|mut v| {
            // another volume than the catalog has for the barcode, or
            // another tape's: never recorded in its place
            self.same_identity(barcode, Some(&v.index.volume_uuid))?;
            if v.damage.is_empty() || !self.catalog_is_newer(&v)? {
                self.record(&mut v)?;
            }
            Ok(Some(v.index.clone()))
        });
        self.after_use(&mut lease, barcode, r.as_ref().err());
        r
    }

    /// The cartridge loaded as `barcode` holds no LTFS volume. When the
    /// catalog has one for it, the person is asked whether the tape was
    /// erased or formatted by something else: yes clears the catalog's
    /// listing and settings of it (as for a tape never imported); no leaves
    /// them and refuses (the cartridge may not be that tape).
    fn volume_gone(&self, barcode: &str, write_protected: Option<bool>, ui: &dyn Ui) -> Result<()> {
        let known = self.catalog.lock().unwrap().tape(barcode)?.filter(|t| !t.uuid.is_empty());
        let Some(t) = known else { return Ok(()) };
        if !ui.confirm_start_over(&t, &OnTape::Nothing) {
            self.catalog.lock().unwrap().set_confirmed(barcode, false)?;
            return self.same_identity(barcode, None);
        }
        log!(
            "catalog {barcode}: STARTED OVER: the tape holds no LTFS volume; the listing of volume {} ({} files, generation {}) and the tape's settings were cleared",
            t.uuid,
            t.files,
            t.generation
        );
        self.catalog.lock().unwrap().start_over(barcode, write_protected)?;
        Ok(())
    }

    /// The cartridge loaded as `barcode` holds the LTFS volume `uuid`, but
    /// the catalog has another one for the barcode, or has `uuid` under
    /// another barcode (formatted again; or, before 0.3.5, formatted in the
    /// wrong drive). The person is asked: yes clears the catalog's listing
    /// and settings of the barcode and of the other one, so the volume is
    /// recorded as it is on the tape; no leaves them (and the job then
    /// refuses the tape).
    fn volume_moved(&self, barcode: &str, uuid: &str, ui: &dyn Ui) -> Result<()> {
        let (known, owner) = {
            let cat = self.catalog.lock().unwrap();
            (cat.tape(barcode)?, cat.tape_by_uuid(uuid)?.filter(|o| !o.barcode.eq_ignore_ascii_case(barcode)))
        };
        let differs = known.as_ref().is_some_and(|t| !t.uuid.is_empty() && t.uuid != uuid);
        if !differs && owner.is_none() {
            return Ok(());
        }
        let t = known.unwrap_or_else(|| Tape { barcode: barcode.to_owned(), ..Tape::default() });
        let found = OnTape::Volume { uuid: uuid.to_owned(), belongs_to: owner.as_ref().map(|o| o.barcode.clone()) };
        if !ui.confirm_start_over(&t, &found) {
            self.catalog.lock().unwrap().set_confirmed(barcode, false)?;
            log!("catalog {barcode}: kept as it is; the tape holding the volume {uuid} is refused");
            return Err(Error::OtherVolume { barcode: barcode.to_owned(), catalog: t.uuid.clone(), tape: uuid.to_owned(), belongs_to: owner.map(|o| o.barcode) });
        }
        let mut cat = self.catalog.lock().unwrap();
        log!(
            "catalog {barcode}: STARTED OVER: the tape holds the volume {uuid}; the listing of volume {} ({} files, generation {}) and the tape's settings were cleared",
            if t.uuid.is_empty() { "(none)" } else { t.uuid.as_str() },
            t.files,
            t.generation
        );
        cat.start_over(barcode, None)?;
        if let Some(o) = owner {
            log!(
                "catalog {}: STARTED OVER: its volume {uuid} ({} files, generation {}) is on the tape {barcode}; its listing and settings were cleared",
                o.barcode,
                o.files,
                o.generation
            );
            cat.start_over(&o.barcode, None)?;
        }
        Ok(())
    }

    /// Whether the cartridge mounted as `barcode`, holding the LTFS volume
    /// `uuid` (`None`: none), may be recorded as that tape: the catalog has
    /// no other volume for the barcode, and the volume isn't another
    /// tape's. Giving a barcode another volume is done on purpose: the tape
    /// is forgotten first (Forget tape), then imported.
    fn same_identity(&self, barcode: &str, uuid: Option<&str>) -> Result<()> {
        let cat = self.catalog.lock().unwrap();
        let known = cat.tape(barcode)?.map(|t| t.uuid).filter(|u| !u.is_empty());
        match uuid {
            Some(u) => {
                if let Some(o) = cat.tape_by_uuid(u)?.filter(|o| !o.barcode.eq_ignore_ascii_case(barcode)) {
                    log!("import {barcode}: REFUSED: the cartridge holds tape {}'s volume {u}", o.barcode);
                    return Err(Error::OtherVolume { barcode: barcode.to_owned(), catalog: known.unwrap_or_default(), tape: u.to_owned(), belongs_to: Some(o.barcode) });
                }
                match known {
                    Some(k) if k != u => {
                        log!("import {barcode}: REFUSED: the cartridge holds the volume {u}, the catalog has {k}");
                        Err(Error::OtherVolume { barcode: barcode.to_owned(), catalog: k, tape: u.to_owned(), belongs_to: None })
                    }
                    _ => Ok(()),
                }
            }
            None => match known {
                Some(k) => {
                    log!("import {barcode}: REFUSED: the cartridge holds no LTFS volume, the catalog has {k}");
                    Err(Error::Refused(format!(
                        "the catalog has the LTFS volume {k} for tape {barcode}, but the cartridge in the drive holds none; its listing was kept. If the tape was erased or formatted otherwise, take it out of the catalog first (Forget tape), then import it"
                    )))
                }
                None => Ok(()),
            },
        }
    }

    /// What the drives said since this was last asked (TapeAlert flags),
    /// in the order they said it.
    pub fn take_notices(&self) -> Vec<Notice> {
        std::mem::take(&mut *self.notices.lock().unwrap())
    }

    /// Mount the tape's volume in `drive`. When one partition's label or
    /// index can't be read, the person is told ([`Ui::index_damaged`]) and
    /// the catalog notes it.
    fn mount<'d>(&self, drive: &'d mut TapeDrive, barcode: &str, ui: &dyn Ui) -> Result<Volume<'d>> {
        let mut v = match Volume::mount(drive, barcode, &self.creator) {
            Err(ltfs::Error::NotLtfs(_)) => {
                self.volume_gone(barcode, None, ui)?;
                // no volume, as the catalog now has it
                self.catalog.lock().unwrap().set_confirmed(barcode, true)?;
                return Err(Error::NotLtfs(barcode.to_owned()));
            }
            r => r?,
        };
        // another volume than the catalog's: cleared only when the person says so
        self.volume_moved(barcode, &v.index.volume_uuid, ui)?;
        // the catalog recorded a newer generation of this volume than the
        // tape gives: its newest index is gone from the tape (both copies).
        // Nothing explains that, so the tape is taken as damaged: read-only,
        // and the catalog keeps its newer listing
        if v.damage.is_empty() {
            let known = self.catalog.lock().unwrap().tape(barcode)?;
            if let Some(t) = known.filter(|t| t.uuid == v.index.volume_uuid && t.generation > v.index.generation) {
                let error = format!("its newest index (generation {}, in the catalog) isn't on the tape, which gives generation {}", t.generation, v.index.generation);
                log!("warning {barcode}: ROLLED BACK: {error}");
                v.damage.push(ltfs::Damage { partition: v.label.data_partition, label: false, error });
                v.read_only = Some("the tape's newest index can't be found (it gives an older one than the catalog holds): copy its files onto another tape".into());
            }
        }
        if !v.damage.is_empty() {
            let catalog_generation = {
                let cat = self.catalog.lock().unwrap();
                cat.add_condition(barcode, &v.damage.iter().map(|d| Condition::Index(d.partition)).collect::<Vec<_>>())?;
                cat.tape(barcode)?.filter(|t| t.uuid == v.index.volume_uuid && t.generation > v.index.generation).map(|t| t.generation)
            };
            let w = IndexWarning {
                barcode: barcode.to_owned(),
                damage: v.damage.clone(),
                partition: v.index.location.partition,
                generation: v.index.generation,
                written: v.index.update_time,
                catalog_generation,
            };
            log!(
                "warning {barcode}: {} can't be read; the index of partition {} (generation {}, written {}) is used, read-only; the catalog's generation: {}",
                lto_scsi::log::list(w.damage.iter().map(|d| format!("the {} of partition {} ({})", if d.label { "label" } else { "index" }, d.partition, d.error))),
                w.partition,
                w.generation,
                w.written.format(),
                lto_scsi::log::or_unknown(w.catalog_generation)
            );
            ui.index_damaged(&w);
        }
        Ok(v)
    }

    /// Whether the catalog holds a newer generation of the volume than the
    /// index read from the tape (one partition's couldn't be read): the
    /// catalog is kept then, not set back.
    fn catalog_is_newer(&self, v: &Volume) -> Result<bool> {
        let t = self.catalog.lock().unwrap().tape(&v.barcode)?;
        Ok(t.is_some_and(|t| t.uuid == v.index.volume_uuid && t.generation > v.index.generation))
    }

    /// A drive was used for `barcode` (the job failed with `failure`): read
    /// its TapeAlert flags. Those about the tape, and a failure to read or
    /// write it, go into the catalog; all wait for the person in
    /// [`Self::take_notices`]. The flags about the tape come back.
    fn after_use(&self, lease: &mut Lease, barcode: &str, failure: Option<&Error>) -> Vec<u8> {
        let drive_name = lease.drive_name.clone();
        let flags = match lease.drive().tape_alerts() {
            Ok(f) => f,
            Err(e) => {
                log!("tapealert {drive_name}: can't be read: {e}");
                Vec::new()
            }
        };
        let mut conds = Vec::new();
        let mut tape_flags = Vec::new();
        for f in &flags {
            let Some(a) = lto_scsi::tapealert::describe(*f) else { continue };
            log!("tapealert {drive_name} ({barcode}): flag {f}: {}", a.text);
            if a.concern == lto_scsi::tapealert::Concern::Tape {
                conds.push(Condition::Alert(*f));
                tape_flags.push(*f);
            }
            self.notices.lock().unwrap().push(Notice { drive: drive_name.clone(), barcode: barcode.to_owned(), flag: *f });
        }
        if let Some(c) = failure.and_then(medium_condition) {
            conds.push(c);
        }
        if !conds.is_empty() {
            log!("catalog {barcode}: condition {}", lto_scsi::log::list(conds.iter().map(|c| c.text())));
            if let Err(e) = self.catalog.lock().unwrap().add_condition(barcode, &conds) {
                log!("catalog {barcode}: the condition can't be recorded: {e}");
            }
        }
        tape_flags
    }

    /// Mount `barcode`'s volume (asking for the tape if needed) and run `f`.
    fn with_volume<R>(&self, barcode: &str, ui: &dyn Ui, f: impl FnOnce(&mut Volume) -> Result<R>) -> Result<R> {
        Ok(self.with_volume_or_skip(barcode, ui, false, f)?.expect("no skip"))
    }

    /// [`Self::with_volume`]; with `skip`, the person asked for the tape
    /// may skip it instead: `None`.
    fn with_volume_or_skip<R>(&self, barcode: &str, ui: &dyn Ui, skip: bool, f: impl FnOnce(&mut Volume) -> Result<R>) -> Result<Option<R>> {
        let site = self.site()?;
        let Some(mut lease) = self.acquire(&site, barcode, ui, skip, false)? else {
            return Ok(None);
        };
        let r = self.mount(lease.drive(), barcode, ui).and_then(|mut v| f(&mut v));
        self.after_use(&mut lease, barcode, r.as_ref().err());
        r.map(Some)
    }

    /// Scan the libraries' barcodes again (a magazine changed) and record
    /// where every tape is; a library still busy taking in what was done to
    /// it is waited for, up to [`SETTLE_LIMIT`].
    pub fn rescan(&self, ui: &dyn Ui) -> Result<()> {
        let start = Instant::now();
        loop {
            ui.step(Step::Rescanning);
            match self.inventory(true) {
                Ok(_) => return Ok(()),
                Err(Error::Library(e)) if e.sense().is_some_and(|s| s.key == lto_scsi::sense::key::NOT_READY) && start.elapsed() < SETTLE_LIMIT => {
                    log!("rescan: a library isn't ready yet ({e}): waiting");
                }
                Err(e) => return Err(e),
            }
            let pause = Instant::now();
            while pause.elapsed() < SETTLE_PAUSE {
                if ui.cancelled() {
                    return Err(Error::Cancelled);
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }

    /// Whether the tape's settings let new files be written onto it (a tape
    /// the catalog doesn't know does).
    fn may_append(&self, barcode: &str) -> Result<()> {
        match self.catalog.lock().unwrap().tape(barcode)? {
            Some(t) if !t.appendable => {
                log!("{barcode}: REFUSED: it isn't appendable (its settings)");
                Err(Error::NotAppendable(t.barcode))
            }
            _ => Ok(()),
        }
    }

    /// Whether files may be taken out of the tape's index (deleted, or
    /// replaced) now: not while its retention runs.
    fn may_remove(&self, barcode: &str) -> Result<()> {
        if let Some(t) = self.catalog.lock().unwrap().tape(barcode)? {
            if let Err(why) = t.may_remove(Time::now()) {
                log!("{barcode}: REFUSED to delete or replace files: {why:?} (its retention)");
                return Err(Error::Protected { barcode: t.barcode, why });
            }
        }
        Ok(())
    }

    /// Whether the tape's settings let what it holds be erased now.
    fn may_erase(&self, barcode: &str) -> Result<()> {
        if let Some(t) = self.catalog.lock().unwrap().tape(barcode)? {
            if let Err(why) = t.may_overwrite(Time::now()) {
                log!("{barcode}: REFUSED to erase: {} files on it, {why:?} (its settings)", t.files);
                return Err(Error::Protected { barcode: t.barcode, why });
            }
        }
        Ok(())
    }

    /// Read `items` (paths starting with the barcode; a folder with
    /// everything inside, a bare barcode the whole tape) into `sink`. Tapes
    /// already in a drive are read first, the rest one after the other; the
    /// files of each tape in the order they are on it.
    pub fn read(&self, items: &[String], sink: &mut dyn ReadSink, ui: &dyn Ui) -> Result<()> {
        log!("job: read {} items", items.len());
        let mut by_tape: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for it in items {
            let (b, p) = split_tape(it);
            if b.is_empty() {
                continue;
            }
            by_tape.entry(b.to_uppercase()).or_default().push(p);
        }
        if by_tape.is_empty() {
            return Ok(());
        }
        let site = self.site()?;
        let loaded: Vec<String> = site.loaded().into_iter().map(|t| t.to_uppercase()).collect();
        let mut order: Vec<String> = by_tape.keys().cloned().collect();
        order.sort_by_key(|b| !loaded.contains(b));
        let (mut missing, mut skipped) = (Vec::new(), Vec::new());
        for barcode in order {
            if ui.cancelled() {
                return Err(Error::Cancelled);
            }
            let paths = &by_tape[&barcode];
            let Some(mut lease) = self.acquire(&site, &barcode, ui, true, false)? else {
                skipped.push(barcode);
                continue;
            };
            let r = self.mount(lease.drive(), &barcode, ui).and_then(|mut v| self.read_tape(&mut v, &barcode, paths, sink, ui, &mut missing));
            self.after_use(&mut lease, &barcode, r.as_ref().err());
            r?;
        }
        if !missing.is_empty() {
            return Err(Error::Missing(missing));
        }
        if !skipped.is_empty() {
            return Err(Error::Skipped(skipped));
        }
        Ok(())
    }

    /// Read `paths` (a folder with everything inside, "" the whole tape) of
    /// the mounted tape into `sink`, each file once, in the order they are
    /// on the tape; paths not on it go into `missing`.
    fn read_tape(&self, v: &mut Volume, barcode: &str, paths: &[String], sink: &mut dyn ReadSink, ui: &dyn Ui, missing: &mut Vec<String>) -> Result<()> {
        self.sync(v)?;
        // what to read: folders and files, each file once
        let mut dirs: Vec<(String, Time)> = Vec::new();
        let mut files: BTreeMap<String, File> = BTreeMap::new();
        for p in paths {
            if ui.cancelled() {
                return Err(Error::Cancelled);
            }
            let node = if p.is_empty() { None } else { v.index.find(p).cloned() };
            match (p.is_empty(), node) {
                (true, _) => collect(&Node::Dir(v.index.root.clone()), "", &mut dirs, &mut files),
                (false, Some(n)) => collect(&n, &canonical(&v.index, p), &mut dirs, &mut files),
                (false, None) => missing.push(format!("{barcode}\\{p}")),
            }
        }
        for (d, t) in &dirs {
            sink.dir(&join(barcode, d), *t)?;
        }
        for (path, f) in in_tape_order(files) {
            if ui.cancelled() {
                return Err(Error::Cancelled);
            }
            ui.step(Step::Reading(barcode, &path));
            if !sink.begin(&join(barcode, &path), f.length, f.times.modify)? {
                // not wanted, or the person stopped everything
                if ui.cancelled() {
                    return Err(Error::Cancelled);
                }
                continue;
            }
            let mut stopped = false;
            // the data is checked against the SHA-256 kept with the file
            // before the file is finished (a folder on disk gives it its name
            // only then)
            let kept = digest::stored(&f);
            let mut hash = kept.as_ref().map(|_| digest::Hasher::default());
            v.read_file(&f, &mut |b| {
                if let Some(h) = &mut hash {
                    h.update(b);
                }
                let go = sink.write(b)? && !ui.cancelled();
                stopped |= !go;
                Ok(go)
            })
            .map_err(|e| if stopped { Error::Cancelled } else { e.into() })?;
            if let (Some(want), Some(h)) = (kept, hash) {
                let got = h.hex();
                if got != want {
                    log!("read {barcode}: \"{path}\" SHA-256 DIFFERS: {got}, written {want}: not finished");
                    return Err(Error::Checksum(join(barcode, &path)));
                }
            }
            sink.end()?;
        }
        Ok(())
    }

    /// Check tapes: read every file of each (in the order they are on it,
    /// the data thrown away), going on past files that can't be read. A tape
    /// read to the end without a fault is cleared of what the catalog held
    /// against it; one with faults gets them noted. A tape not put in when
    /// asked for is skipped.
    pub fn verify(&self, tapes: &[String], ui: &dyn Ui) -> Result<Vec<VerifyReport>> {
        log!("job: verify {}", lto_scsi::log::list(tapes));
        let site = self.site()?;
        let mut out = Vec::new();
        for barcode in tapes.iter().map(|b| b.trim().to_uppercase()).filter(|b| !b.is_empty()) {
            if ui.cancelled() {
                return Err(Error::Cancelled);
            }
            let mut report = VerifyReport { barcode: barcode.clone(), ..VerifyReport::default() };
            let Some(mut lease) = self.acquire(&site, &barcode, ui, true, false)? else {
                report.skipped = true;
                out.push(report);
                continue;
            };
            let r = self.mount(lease.drive(), &barcode, ui).and_then(|mut v| self.verify_tape(&mut v, &mut report, ui));
            let tape_flags = self.after_use(&mut lease, &barcode, r.as_ref().err());
            match r {
                Err(Error::Cancelled) => return Err(Error::Cancelled),
                Err(e) => report.error = Some(e.to_string()),
                Ok(()) => {}
            }
            let cat = self.catalog.lock().unwrap();
            if report.bad.is_empty() && report.checksum_bad.is_empty() && report.error.is_none() && !report.damaged_index && tape_flags.is_empty() {
                log!("verify {barcode}: all {} files read, nothing wrong", report.files);
                cat.clear_condition(&barcode)?;
            } else {
                // what was found wrong stays noted (and keeps the tape out
                // of a backup's pool) until a check finds nothing
                let mut found = Vec::new();
                if !report.bad.is_empty() {
                    found.extend([Condition::Read, Condition::Unreadable(report.bad.len() as u64)]);
                }
                if !report.checksum_bad.is_empty() {
                    found.push(Condition::Mismatch(report.checksum_bad.len() as u64));
                }
                if !found.is_empty() {
                    cat.add_condition(&barcode, &found)?;
                }
            }
            drop(cat);
            log!(
                "verify {barcode}: {} of {} files read, {} can't be read; checksums: {} the same, {} DIFFERENT, {} files without one{}",
                report.files,
                report.total_files,
                report.bad.len(),
                report.checksum_ok,
                report.checksum_bad.len(),
                report.no_checksum,
                report.error.as_deref().map(|e| format!("; stopped: {e}")).unwrap_or_default()
            );
            out.push(report);
        }
        Ok(out)
    }

    /// [`Self::verify`] of the mounted tape.
    fn verify_tape(&self, v: &mut Volume, report: &mut VerifyReport, ui: &dyn Ui) -> Result<()> {
        report.damaged_index = !v.damage.is_empty();
        if !report.damaged_index || !self.catalog_is_newer(v)? {
            self.sync(v)?;
        }
        let mut dirs = Vec::new();
        let mut files: BTreeMap<String, File> = BTreeMap::new();
        collect(&Node::Dir(v.index.root.clone()), "", &mut dirs, &mut files);
        report.total_files = files.len() as u64;
        report.total_bytes = files.values().map(|f| f.length).sum();
        let barcode = report.barcode.clone();
        // time spent reading the files' data, for the average speed
        let mut reading = Duration::ZERO;
        for (path, f) in in_tape_order(files) {
            if ui.cancelled() {
                return Err(Error::Cancelled);
            }
            ui.step(Step::Verifying {
                tape: &barcode,
                files: (report.files, report.total_files),
                bytes: (report.bytes, report.total_bytes),
                speed: backup::speed(report.bytes, reading),
            });
            let mut read = 0u64;
            let began = Instant::now();
            let mut shown = began;
            let kept = digest::stored(&f);
            let mut hash = kept.as_ref().map(|_| digest::Hasher::default());
            let r = v.read_file(&f, &mut |b| {
                read += b.len() as u64;
                if let Some(h) = &mut hash {
                    h.update(b);
                }
                if shown.elapsed() >= Duration::from_secs(1) {
                    shown = Instant::now();
                    let speed = backup::speed(report.bytes + read, reading + began.elapsed());
                    ui.step(Step::Verifying { tape: &barcode, files: (report.files, report.total_files), bytes: (report.bytes + read, report.total_bytes), speed });
                }
                Ok(!ui.cancelled())
            });
            reading += began.elapsed();
            report.bytes += read;
            match r {
                Ok(()) => {
                    report.files += 1;
                    match (kept, hash) {
                        (Some(want), Some(h)) => {
                            let got = h.hex();
                            if got == want {
                                log!("verify {barcode}: \"{path}\" {read} bytes read, SHA-256 the same as written");
                                report.checksum_ok += 1;
                            } else {
                                log!("verify {barcode}: \"{path}\" {read} bytes read, SHA-256 DIFFERS: {got}, written {want}");
                                report.checksum_bad.push((path, format!("its data isn't what was written (SHA-256 {got}, written {want})")));
                            }
                        }
                        _ => {
                            log!("verify {barcode}: \"{path}\" {read} bytes read (no SHA-256 kept with it)");
                            report.no_checksum += 1;
                        }
                    }
                }
                Err(ltfs::Error::Cancelled) => return Err(Error::Cancelled),
                // the tape couldn't be read there, or the data isn't all
                // there: noted, and on with the next file
                Err(e @ ltfs::Error::Corrupt(_)) => {
                    log!("verify {barcode}: \"{path}\" isn't whole: {e}");
                    report.bad.push((path, e.to_string()));
                }
                Err(ltfs::Error::Scsi(e)) if e.is_medium() => {
                    log!("verify {barcode}: \"{path}\" can't be read: {e}");
                    report.bad.push((path, e.to_string()));
                }
                // the drive or its connection: no use going on
                Err(e) => return Err(e.into()),
            }
        }
        log!(
            "verify {barcode}: {} read in {:.1} s: {}/s on average",
            lto_scsi::log::bytes(report.bytes),
            reading.as_secs_f64(),
            lto_scsi::log::or_unknown(backup::speed(report.bytes, reading).map(lto_scsi::log::bytes))
        );
        Ok(())
    }

    /// Check that a change can be made to the tape's volume: writable, and
    /// the catalog current (else it is updated and the change refused).
    fn ready_to_change(&self, v: &mut Volume) -> Result<()> {
        self.may_append(&v.barcode)?;
        if let Err(e) = v.writable() {
            log!("{}: can't be changed: {e}", v.barcode);
            return Err(e.into());
        }
        if !self.sync(v)? {
            return Err(Error::StaleCatalog(v.barcode.clone()));
        }
        Ok(())
    }

    /// Write the volume's index and put it into the catalog.
    fn commit(&self, v: &mut Volume) -> Result<()> {
        self.stamp(v)?;
        v.commit()?;
        self.record(v)
    }

    /// Put the tape's protection (its settings as the catalog has them now,
    /// and when they were set) into the index about to be written, so the
    /// tape carries it ([`TapeProtection`]).
    fn stamp(&self, v: &mut Volume) -> Result<()> {
        let Some(t) = self.catalog.lock().unwrap().tape(&v.barcode)? else { return Ok(()) };
        let p = TapeProtection { overwritable: t.overwritable, retention_days: t.retention_days, set: t.policy_set.map_or(0, |s| s.secs) };
        let xattrs = &mut v.index.root.xattrs;
        xattrs.retain(|x| x.key != PROTECTION_XATTR);
        xattrs.push(ltfs::index::Xattr { key: PROTECTION_XATTR.into(), value: p.text(), base64: false });
        Ok(())
    }

    /// Write the volume's index to the data partition only (see
    /// [`Volume::sync`]) and put it into the catalog.
    fn sync_index(&self, v: &mut Volume) -> Result<()> {
        self.stamp(v)?;
        v.sync()?;
        self.record(v)
    }

    /// Copy files and folders from disk onto a tape: `(path on disk, path
    /// on the tape)`, folders with everything inside. An item already at a
    /// path is replaced. `progress(done, total)` in bytes; false cancels
    /// (what was written before stays, in a consistent index).
    pub fn write(&self, barcode: &str, items: &[(PathBuf, String)], ui: &dyn Ui, progress: &mut dyn FnMut(u64, u64) -> bool) -> Result<()> {
        log!("job: write {} items onto {barcode}", items.len());
        let mut plan: Vec<(PathBuf, String, bool)> = Vec::new();
        for (disk, dest) in items {
            if ltfs::index::split(dest).is_empty() {
                return Err(Error::Refused("files can be copied only into a tape's folder".into()));
            }
            expand(disk, dest, &mut plan)?;
        }
        let total: u64 = plan.iter().filter(|(_, _, d)| !d).map(|(p, _, _)| fs::metadata(p).map(|m| m.len()).unwrap_or(0)).sum();
        self.may_append(barcode)?;
        let known = self.catalog.lock().unwrap().tape(barcode)?;
        if let Some(free) = known.as_ref().and_then(|t| t.remaining) {
            if total > free {
                return Err(Error::NoSpace(total, free));
            }
        }
        self.with_volume(barcode, ui, |v| {
            self.ready_to_change(v)?;
            if let Some(free) = v.remaining()? {
                if total > free {
                    return Err(Error::NoSpace(total, free));
                }
            }
            // a file already there is replaced: not while the tape's
            // retention runs
            if plan.iter().any(|(_, dest, d)| !d && matches!(v.index.find(dest), Some(Node::File(_)))) {
                self.may_remove(barcode)?;
            }
            let mut done = 0u64;
            let mut first_error = None;
            // the files, read from disk while the tape writes
            let files: Vec<(usize, PathBuf)> = plan.iter().enumerate().filter(|(_, (_, _, d))| !d).map(|(i, (p, _, _))| (i, p.clone())).collect();
            let read_ahead = self.read_ahead.load(std::sync::atomic::Ordering::Relaxed);
            log!("write: {} files, {}, read ahead {}", files.len(), lto_scsi::log::bytes(total), lto_scsi::log::bytes(read_ahead));
            let mut prefetch = prefetch::Prefetch::start(files, read_ahead);
            for (i, (disk, dest, is_dir)) in plan.iter().enumerate() {
                let now = Time::now();
                if *is_dir {
                    let t = fs::metadata(disk).ok().map(|m| times_of(&m, now)).unwrap_or(Times::all(now));
                    match v.index.make_dirs(dest, now) {
                        Ok(d) => d.times = t,
                        Err(e) => {
                            first_error = Some(Error::Refused(e));
                            break;
                        }
                    }
                    continue;
                }
                let (dir, name) = parent_and_name(dest);
                if matches!(v.index.find(dest), Some(Node::Dir(_))) {
                    first_error = Some(Error::Refused(format!("a folder named \"{name}\" is in the way")));
                    break;
                }
                ui.step(Step::Writing(barcode, dest));
                let r = (|| -> Result<()> {
                    // in step: each file is read to its end, or the copy stops
                    let meta = match prefetch.next_file() {
                        Some((j, m)) if j == i => m.map_err(|e| Error::Io(io::Error::new(e.kind(), format!("\"{}\": {e}", disk.display()))))?,
                        _ => return Err(Error::Refused(format!("\"{}\" wasn't read", disk.display()))),
                    };
                    let mut f = prefetch.reader();
                    let mut hashing = digest::Hashing::new(&mut f);
                    let (extents, length) = v.write_data(&mut hashing, &mut |n| {
                        done += n;
                        progress(done, total) && !ui.cancelled()
                    })?;
                    let sum = hashing.attribute(length);
                    let uid = v.index.next_uid();
                    let file = File {
                        name: name.clone(),
                        length,
                        readonly: meta.permissions().readonly(),
                        open_for_write: false,
                        times: times_of(&meta, now),
                        uid,
                        xattrs: sum.into_iter().collect(),
                        extents,
                        symlink: None,
                        extra: Vec::new(),
                    };
                    v.index.put(&dir, Node::File(file), now).map_err(Error::Refused)?;
                    Ok(())
                })();
                if let Err(e) = r {
                    first_error = Some(e);
                    break;
                }
            }
            // what was written gets an index, whatever stopped it
            ui.step(Step::WritingIndex(barcode));
            let committed = self.commit(v);
            match (first_error, committed) {
                (Some(e), _) => Err(e),
                (None, r) => r,
            }
        })
    }

    /// Make a folder on a tape.
    pub fn mkdir(&self, barcode: &str, path: &str, ui: &dyn Ui) -> Result<()> {
        log!("job: make folder {path:?} on {barcode}");
        if ltfs::index::split(path).is_empty() {
            return Err(Error::Refused("tapes can't be made as folders; use Format tape".into()));
        }
        self.may_append(barcode)?;
        self.with_volume(barcode, ui, |v| {
            self.ready_to_change(v)?;
            if v.index.find(path).is_some() {
                return Err(Error::Io(io::Error::new(io::ErrorKind::AlreadyExists, format!("\"{path}\" already exists"))));
            }
            v.index.make_dirs(path, Time::now()).map_err(Error::Refused)?;
            self.commit(v)
        })
    }

    /// Rename or move an item within a tape.
    pub fn rename(&self, barcode: &str, old: &str, new: &str, ui: &dyn Ui) -> Result<()> {
        log!("job: rename {old:?} to {new:?} on {barcode}");
        if ltfs::index::split(old).is_empty() || ltfs::index::split(new).is_empty() {
            return Err(Error::Refused("tapes can't be renamed".into()));
        }
        self.may_append(barcode)?;
        self.with_volume(barcode, ui, |v| {
            self.ready_to_change(v)?;
            if v.index.find(old).is_none() {
                return Err(Error::Missing(vec![old.to_owned()]));
            }
            let same = old.to_lowercase() == new.to_lowercase();
            if !same && v.index.find(new).is_some() {
                return Err(Error::Io(io::Error::new(io::ErrorKind::AlreadyExists, format!("\"{new}\" already exists"))));
            }
            v.index.rename(old, new, Time::now()).map_err(Error::Refused)?;
            self.commit(v)
        })
    }

    /// Delete items of a tape (from its index: LTFS never frees space).
    pub fn delete(&self, barcode: &str, paths: &[String], ui: &dyn Ui) -> Result<()> {
        log!("job: delete {} items on {barcode}", paths.len());
        if paths.iter().any(|p| ltfs::index::split(p).is_empty()) {
            return Err(Error::Refused("tapes can't be deleted; use Forget tape to take one out of the catalog".into()));
        }
        self.may_append(barcode)?;
        self.may_remove(barcode)?;
        self.with_volume(barcode, ui, |v| {
            self.ready_to_change(v)?;
            // read in from the tape: still retained?
            self.may_remove(barcode)?;
            let now = Time::now();
            for p in paths {
                v.index.remove(p, now);
            }
            self.commit(v)
        })
    }

    /// Format a tape as an empty LTFS volume. Everything on it is lost: a
    /// tape the catalog has files on is formatted only when its settings
    /// let it be overwritten and its retention has run out
    /// ([`Error::Protected`]).
    /// In a standalone drive, a tape without LTFS and without a barcode in
    /// its memory is taken as `barcode` (a new tape); a tape that is
    /// another one is never formatted in its place. The cartridge in the
    /// drive must be shown to be the tape ([`Self::may_format`]); one that
    /// can't (blank, or unreadable) is formatted only once the person
    /// confirms ([`Ui::confirm_format_unidentified`]).
    pub fn format(&self, barcode: &str, name: &str, ui: &dyn Ui) -> Result<Index> {
        self.format_checked(barcode, name, ui, false)
    }

    /// [`Self::format`]; `blank_confirmed`: the person already said that
    /// this very tape, just put in and found without LTFS, is to be
    /// formatted (a new tape for a backup).
    pub(crate) fn format_checked(&self, barcode: &str, name: &str, ui: &dyn Ui, blank_confirmed: bool) -> Result<Index> {
        log!("job: format {barcode}, name {name:?}");
        self.may_erase(barcode)?;
        let site = self.site()?;
        let mut lease = self.acquire(&site, barcode, ui, false, true)?.expect("no skip");
        let drive_name = lease.drive_name.clone();
        // the cartridge is the tape, and (read in) its settings still let it
        // be erased: the catalog may be behind the tape
        if let Err(e) = self.may_format(lease.drive(), barcode, &drive_name, ui, blank_confirmed).and_then(|()| self.may_erase_loaded(lease.drive(), barcode)) {
            drop(lease);
            // it may have been taken for this tape only to be formatted
            site.forget(&drive_name);
            return Err(e);
        }
        let drive = lease.drive();
        ui.step(Step::Formatting(barcode));
        let r = ltfs::format(drive, barcode, name, &self.creator);
        let f = match r {
            Ok(f) => f,
            Err(e) => {
                drop(lease);
                // it was taken for this tape only to be formatted
                site.forget(&drive_name);
                return Err(e.into());
            }
        };
        let (remaining, capacity) = drive.capacity(1).unwrap_or((None, None));
        log!("catalog {barcode}: recorded the new volume {}, generation {}", f.index.volume_uuid, f.index.generation);
        let mut cat = self.catalog.lock().unwrap();
        cat.import(barcode, &f.index, capacity, remaining, false)?;
        // just written: the catalog is the tape
        cat.set_confirmed(barcode, true)?;
        drop(cat);
        Ok(f.index)
    }

    /// The settings checked again with the tape loaded: the catalog may be
    /// behind it (an older copy of the catalog, or files written by another
    /// program), and an index with files (or written later) changes what may
    /// be erased. When the cartridge holds the catalog's volume, its index
    /// is read into the catalog first; one that can't be read leaves the
    /// catalog's as it is.
    ///
    /// It fails closed: a volume the catalog has for the tape whose label or
    /// index can't be read isn't formatted (what it holds, and how long it
    /// is to be kept, can't be known); taking it out of the catalog (Forget
    /// tape) and formatting it then, confirmed, is the way. The settings
    /// that decide are the stricter of the catalog's and those written on
    /// the tape with its last index, unless the catalog's were changed after
    /// that ([`TapeProtection`]).
    fn may_erase_loaded(&self, drive: &mut TapeDrive, barcode: &str) -> Result<()> {
        let known = self.catalog.lock().unwrap().tape(barcode)?.filter(|t| t.is_ltfs());
        let unreadable = |what: String| {
            log!("format {barcode}: REFUSED: {what}");
            Error::Refused(format!(
                "tape {barcode} wasn't formatted: {what}, so whether it may be erased can't be known. If it is to be erased anyway, take it out of the catalog first (Forget tape), then format it"
            ))
        };
        // the tape as loaded: its index, and the protection written with it
        let mut on_tape: Option<Tape> = None;
        match ltfs::volume::identify(drive) {
            Ok(Some((_, label))) => {
                let ours = known.as_ref().is_some_and(|t| t.uuid == label.volume_uuid);
                match Volume::mount(drive, barcode, &self.creator) {
                    Ok(mut v) => {
                        if ours {
                            self.sync(&mut v)?;
                        }
                        if let Some(p) = TapeProtection::of(&v.index) {
                            let (files, bytes) = v.index.totals();
                            let written = (files > 0).then_some(v.index.update_time);
                            on_tape = Some(Tape {
                                barcode: barcode.to_owned(),
                                uuid: v.index.volume_uuid.clone(),
                                files,
                                bytes,
                                updated: Some(v.index.update_time),
                                data_written: written,
                                overwritable: p.overwritable,
                                retention_days: p.retention_days,
                                policy_set: Some(Time { secs: p.set, nanos: 0 }),
                                ..Tape::default()
                            });
                        }
                    }
                    // a volume the catalog doesn't know, formatting confirmed
                    // by the person: nothing of the catalog's to protect
                    Err(e) if !ours => log!("format {barcode}: the index of the volume {} can't be read ({e}); the person confirmed", label.volume_uuid),
                    Err(e) => return Err(unreadable(format!("its index can't be read ({e})"))),
                }
            }
            Ok(None) => {}
            Err(e) if known.is_some() => return Err(unreadable(format!("its label can't be read ({e})"))),
            Err(_) => {}
        }
        let Some(mut t) = self.catalog.lock().unwrap().tape(barcode)? else { return Ok(()) };
        if let Some(tape) = on_tape {
            let catalog_set = t.policy_set.map_or(0, |s| s.secs);
            let tape_set = tape.policy_set.map_or(0, |s| s.secs);
            if t.uuid != tape.uuid {
                // the catalog has nothing on this volume (forgotten, or
                // another one): what the tape says decides
                log!(
                    "format {barcode}: the catalog doesn't have the volume {}: the tape's settings decide (overwritable {}, retention {} days)",
                    tape.uuid,
                    tape.overwritable,
                    tape.retention_days
                );
                t = tape.clone();
            } else if catalog_set > tape_set {
                log!("format {barcode}: the catalog's settings were changed after the tape was last written: they decide");
            } else {
                log!(
                    "format {barcode}: the tape says overwritable {}, retention {} days (set {}); the catalog overwritable {}, retention {} days (set {}): the stricter decides",
                    tape.overwritable,
                    tape.retention_days,
                    tape_set,
                    t.overwritable,
                    t.retention_days,
                    catalog_set
                );
                t.overwritable &= tape.overwritable;
                t.retention_days = t.retention_days.max(tape.retention_days);
            }
            // what is on the tape counts, whatever the catalog listed
            t.files = t.files.max(tape.files);
            t.data_written = t.data_written.max(tape.data_written);
        }
        if let Err(why) = t.may_overwrite(Time::now()) {
            log!("{barcode}: REFUSED to erase: {} files on it, {why:?}", t.files);
            return Err(Error::Protected { barcode: t.barcode, why });
        }
        Ok(())
    }

    /// Whether the cartridge in `drive` may be formatted as `barcode`. It
    /// is that tape when it holds the LTFS volume the catalog has for the
    /// barcode, or when its memory holds the whole barcode (not only its
    /// start). It is refused when it holds another tape's volume, or
    /// another volume than the catalog's. Otherwise (blank, a volume the
    /// catalog doesn't know, a label that can't be read) the person is
    /// asked, the drive named.
    fn may_format(&self, drive: &mut TapeDrive, barcode: &str, drive_name: &str, ui: &dyn Ui, blank_confirmed: bool) -> Result<()> {
        let want = barcode.trim().to_uppercase();
        let memory = drive.read_attribute(0, attr::BARCODE).ok().flatten().map(|v| lto_scsi::ascii(&v).trim().to_uppercase()).filter(|b| !b.is_empty());
        let says_so = memory.as_deref() == Some(want.as_str());
        let memory_text = match &memory {
            None => "its memory holds no barcode".to_owned(),
            Some(m) if says_so => format!("its memory says {m}"),
            Some(m) => format!("its memory says {m}, not the whole barcode"),
        };
        let known_uuid = self.catalog.lock().unwrap().tape(barcode)?.map(|t| t.uuid).filter(|u| !u.is_empty());
        let unclear = match ltfs::volume::identify(drive) {
            Ok(Some((_, label))) => {
                let owner = self.catalog.lock().unwrap().tape_by_uuid(&label.volume_uuid)?;
                if let Some(o) = owner.filter(|o| !o.barcode.eq_ignore_ascii_case(barcode)) {
                    log!("format {barcode}: REFUSED: the cartridge in {drive_name} holds tape {}'s volume {}", o.barcode, label.volume_uuid);
                    return Err(Error::OtherVolume { barcode: barcode.to_owned(), catalog: known_uuid.unwrap_or_default(), tape: label.volume_uuid, belongs_to: Some(o.barcode) });
                }
                match known_uuid {
                    Some(u) if u == label.volume_uuid => {
                        log!("format {barcode}: the cartridge in {drive_name} holds its volume {u}");
                        return Ok(());
                    }
                    Some(u) => {
                        log!("format {barcode}: REFUSED: the cartridge in {drive_name} holds the volume {}, the catalog has {u}", label.volume_uuid);
                        return Err(Error::OtherVolume { barcode: barcode.to_owned(), catalog: u, tape: label.volume_uuid, belongs_to: None });
                    }
                    None if says_so => return Ok(()),
                    None => format!("it holds an LTFS volume the catalog doesn't know ({}), and {memory_text}", label.volume_uuid),
                }
            }
            Ok(None) if says_so || blank_confirmed => return Ok(()),
            Ok(None) if known_uuid.is_some() => format!("the catalog has an LTFS volume on this tape, but the cartridge holds none, and {memory_text}"),
            Ok(None) => format!("it is blank (or in another format), and {memory_text}"),
            // the catalog's volume, maybe: never formatted unread (see may_erase_loaded)
            Err(e) if known_uuid.is_some() => {
                log!("format {barcode}: REFUSED: the label of the cartridge in {drive_name} can't be read ({e})");
                return Err(Error::Refused(format!(
                    "tape {barcode} wasn't formatted: its label can't be read ({e}), so whether it may be erased can't be known. If it is to be erased anyway, take it out of the catalog first (Forget tape), then format it"
                )));
            }
            Err(e) => format!("its label can't be read ({e}), and {memory_text}"),
        };
        let yes = ui.confirm_format_unidentified(barcode, drive_name, &unclear);
        log!("format {barcode}: the cartridge in {drive_name} isn't shown to be it: {unclear}; asked: {}", if yes { "format it" } else { "no" });
        if yes {
            Ok(())
        } else {
            Err(Error::Refused(format!("tape {barcode} wasn't formatted: the cartridge in drive {drive_name} can't be shown to be it ({unclear})")))
        }
    }
}

/// Files in the order they are on the tape (by their first block).
fn in_tape_order(files: BTreeMap<String, File>) -> Vec<(String, File)> {
    let mut list: Vec<(String, File)> = files.into_iter().collect();
    list.sort_by_key(|(_, f)| f.extents.first().map(|e| (e.partition, e.start_block)).unwrap_or(('\0', 0)));
    list
}

/// The SCSI error inside a job's error, if it is one.
fn scsi_of(e: &Error) -> Option<&lto_scsi::Error> {
    match e {
        Error::Library(e) | Error::Ltfs(ltfs::Error::Scsi(e)) => Some(e),
        _ => None,
    }
}

/// What a job's failure says about its tape: it couldn't be read, or
/// written, there (a medium error).
fn medium_condition(e: &Error) -> Option<Condition> {
    let s = scsi_of(e).filter(|s| s.is_medium())?;
    match s {
        lto_scsi::Error::Check { op, .. } if op.starts_with("WRITE") => Some(Condition::Write),
        _ => Some(Condition::Read),
    }
}

fn join(barcode: &str, path: &str) -> String {
    if path.is_empty() {
        barcode.to_owned()
    } else {
        format!("{barcode}\\{path}")
    }
}

fn parent_and_name(path: &str) -> (String, String) {
    let parts = ltfs::index::split(path);
    let (name, dirs) = parts.split_last().map(|(n, d)| (n.to_string(), d.join("\\"))).unwrap_or_default();
    (dirs, name)
}

/// The path as the index spells it (the person may have typed another case).
fn canonical(index: &Index, path: &str) -> String {
    let mut out = Vec::new();
    let mut dir = &index.root;
    for p in ltfs::index::split(path) {
        let Some(n) = dir.children.iter().find(|c| c.name() == p).or_else(|| dir.children.iter().find(|c| c.name().to_lowercase() == p.to_lowercase())) else {
            return path.to_owned();
        };
        out.push(n.name().to_owned());
        if let Node::Dir(d) = n {
            dir = d;
        }
    }
    out.join("\\")
}

/// The folders and files of `node` at `path`.
fn collect(node: &Node, path: &str, dirs: &mut Vec<(String, Time)>, files: &mut BTreeMap<String, File>) {
    match node {
        Node::File(f) => {
            if f.symlink.is_none() {
                files.insert(path.to_owned(), f.clone());
            }
        }
        Node::Dir(d) => {
            if !path.is_empty() {
                dirs.push((path.to_owned(), d.times.modify));
            }
            for c in &d.children {
                let p = if path.is_empty() { c.name().to_owned() } else { format!("{path}\\{}", c.name()) };
                collect(c, &p, dirs, files);
            }
        }
    }
}

/// What is to be written for `disk` going to `dest`: folders first, then
/// their contents.
fn expand(disk: &Path, dest: &str, out: &mut Vec<(PathBuf, String, bool)>) -> Result<()> {
    let meta = fs::symlink_metadata(disk)?;
    if meta.is_dir() {
        out.push((disk.to_path_buf(), dest.to_owned(), true));
        let mut entries: Vec<_> = fs::read_dir(disk)?.collect::<io::Result<_>>()?;
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let name = e.file_name().to_string_lossy().into_owned();
            expand(&e.path(), &format!("{dest}\\{name}"), out)?;
        }
    } else if meta.is_file() {
        out.push((disk.to_path_buf(), dest.to_owned(), false));
    }
    // links and other things are left out
    Ok(())
}

fn times_of(m: &fs::Metadata, now: Time) -> Times {
    let t = |r: io::Result<std::time::SystemTime>| r.map(Time::from).unwrap_or(now);
    let modify = t(m.modified());
    Times { creation: t(m.created()), change: modify, modify, access: t(m.accessed()), backup: Some(now) }
}

#[cfg(test)]
mod tests;
