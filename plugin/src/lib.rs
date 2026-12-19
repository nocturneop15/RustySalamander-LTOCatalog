//! The LTO Catalog plugin: LTFS tapes in a tape library (a TS3100 with LTO
//! drives, or any SCSI medium changer) as folders, browsed from an offline
//! catalog without loading a tape. Copying out of a tape or onto one has the
//! library's robot load it; a tape that isn't in the library is asked for.
//!
//! The connection `lto://library` lists the tapes by barcode; inside each,
//! its LTFS volume as the catalog last saw it. Names LTFS allows but Windows
//! doesn't are shown with those characters in the private-use area
//! ([`ltfs::names`]).

mod ask;
mod backupwin;
mod report;
mod tapeswin;

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ltfs::names::{from_windows, safe_relative, to_windows};
use ltfs::Time;
use lto_archive::{Answer, Archive, Fit, IndexWarning, InterimIndex, NewTapes, Offers, OnTape, ReadSink, Step, TapesAnswer, Ui, VerifyReport, WhyNot};
use lto_catalog::place::{self, Settings};
use lto_catalog::{Catalog, Condition, OpenError, Policy, Protection, Tape, Upgrade};
use lto_catalog::{Find, Found};
use lto_scsi::library::Devices;
use lto_scsi::log;
use lto_scsi::site::{Ejected, Holds, Places};
use sal_plugin_api::ui::decode;
use sal_plugin_api::{
    export_plugin, join_inner, mount_of, n_, tr, trf, Command, Field, FieldKind, FolderPlugin, Form, Index, Item, ItemMark, Mount, Plugin, Progress, Reply, Results, Sink, Values,
    ATTR_DIRECTORY,
};

/// The most a catalog search finds.
const SEARCH_LIMIT: usize = 10_000;

/// The word typed to confirm formatting tapes.
const ERASE: &str = "ERASE";

/// The connection's scheme and authority: `lto://library`.
const SCHEME: &str = "lto";
const AUTHORITY: &str = "library";
const ATTR_READONLY: u32 = 0x1;

/// Answers questions about missing tapes in tests: (barcode, skip possible,
/// where it can be put).
type Asker = Box<dyn Fn(&str, bool, &Places) -> Answer + Send + Sync>;

pub struct LtoCatalog {
    data: PathBuf,
    settings: Mutex<Settings>,
    archive: Mutex<Arc<Archive>>,
    /// Windows for questions while a job runs.
    asks: sal_window::Windows,
    /// The program's look, from the last command (for the question windows).
    look: Mutex<Values>,
    asker: Option<Asker>,
    /// Answers whether to format a cartridge that can't be shown to be the
    /// tape, in tests (a person put in new tapes).
    format_answer: Option<bool>,
    /// The command running now (the program shows its step, with Cancel).
    cmd: CommandState,
    /// Catalog searches, by their connection's authority (`search-3`).
    searches: Mutex<BTreeMap<String, Arc<Vec<Found>>>>,
    next_search: std::sync::atomic::AtomicUsize,
    /// The warnings shown (their text), newest last: for the tests.
    warned: Mutex<Vec<String>>,
}

/// The state of the command [`LtoCatalog::run`] is running.
#[derive(Default)]
struct CommandState {
    running: AtomicBool,
    /// Cancel was pressed: the command stops at the next point it can.
    cancel: AtomicBool,
    /// What it is doing, translated.
    step: Mutex<String>,
}

/// Marks a command as running while it lives.
struct Running<'a>(&'a LtoCatalog);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.cmd.running.store(false, Ordering::Relaxed);
        self.0.cmd.step.lock().unwrap().clear();
    }
}

/// A step of a job in words.
fn step_text(step: Step) -> String {
    match step {
        Step::Devices => tr("looking for tape libraries and drives…"),
        Step::Loading(b) => trf("{barcode}: getting it into a drive…", &[("barcode", &b)]),
        Step::Settling(b) => trf("{barcode}: waiting for the library to read its mail slot…", &[("barcode", &b)]),
        Step::Mounting(b, d) => trf("{barcode} is in {drive}: reading its LTFS volume…", &[("barcode", &b), ("drive", &d)]),
        Step::Formatting(b) => trf("{barcode}: formatting (a few minutes; it can't be stopped halfway)…", &[("barcode", &b)]),
        Step::Reading(b, p) => trf("{barcode}: reading {path}", &[("barcode", &b), ("path", &to_inner(p))]),
        Step::Writing(b, p) => trf("{barcode}: writing {path}", &[("barcode", &b), ("path", &to_inner(p))]),
        Step::WritingIndex(b) => trf("{barcode}: writing its index…", &[("barcode", &b)]),
        Step::Backup { tape, files, bytes, speed: None } => trf(
            "{barcode}: backing up, {n} of {total} files, {done} of {all}…",
            &[("barcode", &tape), ("n", &files.0), ("total", &files.1), ("done", &size_text(bytes.0)), ("all", &size_text(bytes.1))],
        ),
        Step::Backup { tape, files, bytes, speed: Some(s) } => trf(
            "{barcode}: backing up, {n} of {total} files, {done} of {all}, average {speed}/s…",
            &[("barcode", &tape), ("n", &files.0), ("total", &files.1), ("done", &size_text(bytes.0)), ("all", &size_text(bytes.1)), ("speed", &size_text(s))],
        ),
        Step::NewTape => tr("waiting for you to choose new tapes…"),
        Step::Rescanning => tr("scanning the libraries' barcodes again…"),
        Step::Deleting { files } => trf("deleting the files found the same on the tapes, {n} of {total}…", &[("n", &files.0), ("total", &files.1)]),
        Step::Verifying { tape, files, bytes, speed: Some(s) } => trf(
            "{barcode}: checking, {n} of {total} files, {done} of {all}, average {speed}/s…",
            &[("barcode", &tape), ("n", &files.0), ("total", &files.1), ("done", &size_text(bytes.0)), ("all", &size_text(bytes.1)), ("speed", &size_text(s))],
        ),
        Step::Verifying { tape, files, bytes, speed: None } => trf(
            "{barcode}: checking, {n} of {total} files, {done} of {all}…",
            &[("barcode", &tape), ("n", &files.0), ("total", &files.1), ("done", &size_text(bytes.0)), ("all", &size_text(bytes.1))],
        ),
    }
}

/// What TapeAlert flag `flag` means, for people.
fn alert_text(flag: u8) -> String {
    match flag {
        1 => tr("the drive has severe trouble reading this tape"),
        2 => tr("the drive has severe trouble writing this tape"),
        3 => tr("an error that couldn't be recovered while reading, writing or positioning"),
        4 => tr("the tape is damaged, or the drive is faulty: copy the data off it"),
        5 => tr("read failure: the tape is damaged, or the drive is faulty"),
        6 => tr("write failure: the tape is damaged, or the drive is faulty"),
        7 => tr("the tape has reached the end of its life: copy the data onto another tape"),
        8 => tr("the tape isn't data grade"),
        15 => tr("the cartridge memory chip has failed"),
        18 | 51 => tr("the tape's directory is damaged: reading may be slow"),
        19 => tr("the tape is nearing the end of its life"),
        20 => tr("the drive needs cleaning now"),
        21 => tr("the drive is due for its routine cleaning"),
        22 => tr("the cleaning cartridge is used up"),
        23 => tr("the cleaning cartridge isn't a valid one"),
        30 => tr("the drive has a hardware fault: switch it off and on again"),
        31 | 39 => tr("the drive has a hardware fault: run its diagnostics"),
        38 => tr("the drive predicts that it will fail"),
        52 | 53 => tr("the tape's system area is damaged"),
        55 | 56 => tr("the tape couldn't be loaded or unloaded"),
        f => match lto_scsi::tapealert::describe(f) {
            Some(a) => trf("TapeAlert {n}: {text}", &[("n", &f), ("text", &a.text)]),
            None => trf("TapeAlert {n}", &[("n", &f)]),
        },
    }
}

/// What the catalog holds against a tape, for people.
fn condition_text(c: &Condition) -> String {
    match c {
        Condition::Index(p) => trf("its index in partition {partition} can't be read", &[("partition", p)]),
        Condition::Read => tr("reading it failed"),
        Condition::Write => tr("writing it failed"),
        Condition::Alert(f) => alert_text(*f),
        Condition::Unreadable(n) => trf("{n} files can't be read", &[("n", n)]),
        Condition::Mismatch(n) => trf("{n} files read back other than written", &[("n", n)]),
    }
}

/// "Damaged: …" for a tape the catalog holds something against; empty if
/// nothing.
fn damaged_text(t: &Tape) -> String {
    if t.condition.is_empty() {
        return String::new();
    }
    trf("Damaged: {what}", &[("what", &t.condition.iter().map(condition_text).collect::<Vec<_>>().join("; "))])
}

export_plugin!(LtoCatalog);

/// A list in a setting: comma- or semicolon-separated.
fn list(s: &str) -> Vec<String> {
    s.split([',', ';']).map(|d| d.trim().to_owned()).filter(|d| !d.is_empty()).collect()
}

/// A number from an environment variable.
fn env_count(name: &str, default: usize) -> usize {
    std::env::var(name).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(default)
}

/// The tape devices: the simulator when `LTOCATALOG_SIM` is set (`1` for
/// files in the plugin's data folder, or the first library's file), with
/// `LTOCATALOG_SIM_LIBRARIES` libraries (1) and `LTOCATALOG_SIM_DRIVES`
/// standalone drives (0); else the hardware.
fn devices(data: &Path, s: &Settings) -> Result<Box<dyn Devices>, String> {
    if let Some(v) = std::env::var_os("LTOCATALOG_SIM").filter(|v| !v.is_empty()) {
        let file = if v == "1" { data.join("sim-library.bin") } else { PathBuf::from(v) };
        let (libraries, drives) = (env_count("LTOCATALOG_SIM_LIBRARIES", 1), env_count("LTOCATALOG_SIM_DRIVES", 0));
        return lto_sim::SimSite::persistent(&file, libraries, drives).map(|l| Box::new(l) as Box<dyn Devices>).map_err(|e| format!("{}: {e}", file.display()));
    }
    Ok(Box::new(lto_scsi::windows::WindowsDevices { changers: list(&s.changer), drives: list(&s.drives) }))
}

/// Start or stop the detailed log, as the settings say.
fn apply_log(data: &Path, s: &Settings) {
    if !s.log_on() {
        if lto_scsi::log::enabled() {
            log!("the log is turned off in Library settings");
        }
        lto_scsi::log::close();
        return;
    }
    let file = place::log_file(data);
    if lto_scsi::log::path().as_deref() == Some(file.as_path()) {
        return;
    }
    if lto_scsi::log::open(&file).is_ok() {
        log!("{}", version_and_settings(data, s));
    }
}

/// The first line of a log: the version and the settings.
fn version_and_settings(data: &Path, s: &Settings) -> String {
    format!(
        "LTO Catalog {} (interface {}), settings: changers {}, drives {}, catalog \"{}\", backup index {}, read ahead {} MB",
        env!("CARGO_PKG_VERSION"),
        sal_plugin_api::abi::VERSION,
        if s.changer.trim().is_empty() { "every one found" } else { s.changer.trim() },
        if s.drives.trim().is_empty() { "all" } else { s.drives.trim() },
        s.catalog_path(data).display(),
        lto_archive::InterimIndex::from_key(&s.backup_index).key(),
        s.read_ahead_mb()
    )
}

/// The job a command runs, named for its log; `None` for what isn't one
/// (forms, lists, settings, a tape ejected…).
fn job_of(command: &str, input: &Values) -> Option<&'static str> {
    match command {
        "import_do" => Some("import"),
        "format_do" => Some("format"),
        "backup_do" if input.get("mode").is_some_and(|m| m == "archive") => Some("archive"),
        "backup_do" => Some("backup"),
        "verify_do" => Some("check"),
        _ => None,
    }
}

/// What a command was given, for the log: the fields of the forms, not the
/// program's look.
fn logged_input(input: &Values) -> String {
    const FIELDS: [&str; 34] = [
        "folder",
        "what",
        "clear",
        "barcode",
        "barcodes",
        "confirm",
        "name",
        "note",
        "which",
        "catalog",
        "changer",
        "drives",
        "backup_index",
        "log",
        "selected",
        "other",
        "match",
        "query",
        "tape",
        "path",
        "rescan",
        "items",
        "mode",
        "verify",
        "delete",
        "panel",
        "source_items",
        "other_selected",
        "read_ahead",
        "name",
        "dated",
        "retention",
        "appendable",
        "overwritable",
    ];
    input.iter().filter(|(k, _)| FIELDS.contains(&k.as_str()) || k.starts_with("tape:") || k.starts_with("pick:")).map(|(k, v)| format!("{k}={v:?}")).collect::<Vec<_>>().join(", ")
}

/// The commands that run while another (a tape job) does: they read only
/// the catalog, never a tape or a library ([`FolderPlugin::alongside`]).
const ALONGSIDE: [&str; 3] = ["open", "search", "search_do"];

/// Why the catalog can't be opened, for people.
fn open_error_text(e: &OpenError) -> String {
    match e {
        OpenError::Newer { found, known } => trf(
            "it was written by a newer version of this plugin (its schema is {found}, this version knows up to {known}). Update the plugin. The catalog wasn't changed.",
            &[("found", found), ("known", known)],
        ),
        OpenError::NoVersion => tr("its schema version can't be read. The catalog wasn't changed."),
        OpenError::NotCatalog => tr("the file isn't a tape catalog. It wasn't changed."),
        OpenError::Copy { file, error } => {
            trf("it has to be upgraded, but the copy made first, {copy}, failed: {error}. The catalog wasn't changed.", &[("copy", &file.display()), ("error", error)])
        }
        OpenError::Upgrade { from, to, error } => {
            trf("its upgrade from schema {from} to {to} failed: {error}. The catalog is as it was.", &[("from", from), ("to", to), ("error", error)])
        }
        OpenError::Sqlite(e) => e.to_string(),
    }
}

/// An upgrade of the catalog `file`, for people.
fn upgrade_text(file: &Path, u: &Upgrade) -> String {
    trf(
        "The catalog was upgraded from schema {from} to {to}. A copy from before the upgrade: {copy}",
        &[("from", &u.from), ("to", &u.to), ("copy", &file.with_file_name(&u.copy).display())],
    )
}

fn open_archive(data: &Path, s: &Settings) -> Result<Archive, String> {
    let path = s.catalog_path(data);
    if let Some(d) = path.parent() {
        let _ = fs::create_dir_all(d);
    }
    let cat = Catalog::open(&path).map_err(|e| {
        log!("the catalog \"{}\" can't be opened: {e}", path.display());
        trf("The catalog {file} can't be opened: {error}", &[("file", &path.display()), ("error", &open_error_text(&e))])
    })?;
    if let Some(u) = cat.upgraded() {
        log!("the catalog \"{}\" was upgraded from schema {} to {}; a copy from before: \"{}\"", path.display(), u.from, u.to, u.copy);
    }
    let a = Archive::new(devices(data, s)?, cat, &ltfs::creator());
    a.set_read_ahead(s.read_ahead_mb() << 20);
    Ok(a)
}

impl Plugin for LtoCatalog {
    const ID: &'static str = "ltocatalog";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");
    const NAME: &'static str = n_("LTO tape catalog");
    const DESCRIPTION: &'static str = n_(
        "LTFS tapes in an LTO tape library, browsed from an offline catalog; the library loads a tape when files are copied from or to it. Start with Plugins → Open tape catalog.",
    );
    // windows drawn by the program (interface 9); with older programs the
    // insert-tape question can't be shown
    const PROGRAM_MIN: &'static str = "0.9.4-beta";
    // the program's update check: releases `ltocatalog-v<version>` of this
    // repository, with `ltocatalog-<version>-api<n>.zip`
    const UPDATES: sal_plugin_api::Updates = sal_plugin_api::Updates { repo: "nocturneop15/RustySalamander-LTOCatalog", tag: "ltocatalog-v", changelog: "CHANGELOG.md" };

    fn start(dir: &Path) -> Result<Self, String> {
        // its own folder, or %APPDATA% in multi-user mode (lto_catalog::place)
        let data = sal_plugin_api::data_dir(dir);
        let settings = Settings::load(&place::settings_file(&data));
        apply_log(&data, &settings);
        let archive = open_archive(&data, &settings)?;
        Ok(LtoCatalog::with(data, settings, archive, None))
    }
}

impl LtoCatalog {
    fn with(data: PathBuf, settings: Settings, archive: Archive, asker: Option<Asker>) -> LtoCatalog {
        LtoCatalog {
            data,
            settings: Mutex::new(settings),
            archive: Mutex::new(Arc::new(archive)),
            asks: sal_window::Windows::new(sal_ui::icon::program, [ask::WIDTH, 160.0]),
            look: Mutex::new(Values::new()),
            asker,
            format_answer: None,
            cmd: CommandState::default(),
            searches: Mutex::new(BTreeMap::new()),
            next_search: std::sync::atomic::AtomicUsize::new(0),
            warned: Mutex::new(Vec::new()),
        }
    }

    /// The results of the catalog search `file` is in, if it is one.
    fn search_of(&self, file: &Path) -> Option<Arc<Vec<Found>>> {
        let (s, a, _) = mount_of(file)?;
        if s != SCHEME {
            return None;
        }
        self.searches.lock().unwrap().get(&a).cloned()
    }

    /// Whether files can be read from `file`: the catalog, or a search's results.
    fn readable(&self, file: &Path) -> bool {
        is_ours(file) || self.search_of(file).is_some()
    }

    fn search_form(&self, values: &Values) -> Reply {
        let chosen = chosen_tapes(values);
        let choice = |id: &str, label: String| (id.to_owned(), label);
        Reply::Form(Form {
            title: tr("Search the catalog"),
            ok: tr("Search"),
            command: "search_do".into(),
            fields: vec![
                field("text", tr("Name"), FieldKind::Text, values.get("text").map(String::as_str).unwrap_or("")),
                field("match", tr("Look for"), FieldKind::Choice(vec![choice("contains", tr("names containing it")), choice("mask", tr("names matching a mask (*.mkv)"))]), "contains"),
                field("tape", tr("Only on tape"), FieldKind::Text, if chosen.len() == 1 { &chosen[0] } else { "" }),
                note(tr("A mask: * any characters, ? one. Only on tape: a barcode, or empty for every tape. The catalog is searched; no tape is loaded. Found files are copied out of the results like out of the tapes.")),
            ],
        })
    }

    /// A catalog search: its results in RustySalamander's results window.
    fn cmd_search(&self, values: &Values) -> io::Result<Reply> {
        let text = values.get("text").map(|t| t.trim()).unwrap_or("");
        if text.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, tr("Type a name, or a part of one, to look for.")));
        }
        if text.chars().any(char::is_control) || text.chars().count() > 256 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, tr("A name to look for has at most 256 characters, without line breaks.")));
        }
        let tape = typed_barcode(values, "tape")?;
        let what = if values.get("match").map(String::as_str) == Some("mask") { Find::Mask(text) } else { Find::Contains(text) };
        let found = self.archive().catalog.lock().unwrap().find(&what, (!tape.is_empty()).then_some(tape.as_str()), SEARCH_LIMIT).map_err(|e| io::Error::other(e.to_string()))?;
        if found.is_empty() {
            return Ok(Reply::Message(trf("Nothing in the catalog is named like \"{text}\".", &[("text", &text)])));
        }
        let n = found.len();
        let authority = format!("search-{}", self.next_search.fetch_add(1, Ordering::Relaxed) + 1);
        self.searches.lock().unwrap().insert(authority.clone(), Arc::new(found));
        let title = if n == SEARCH_LIMIT {
            trf("Tape catalog: \"{text}\" (the first {n} found)", &[("text", &text), ("n", &n)])
        } else {
            trf("Tape catalog: \"{text}\" ({n} found)", &[("text", &text), ("n", &n)])
        };
        Ok(Reply::Results(Results {
            title,
            name: trf("tapes: {text}", &[("text", &text)]),
            mount: Mount { scheme: SCHEME.into(), authority, folder: String::new() },
            flat: String::new(),
            again: "search".into(),
            refresh: String::new(),
        }))
    }

    /// A command starts: it runs until the returned guard is dropped,
    /// saying `what` until a job says more.
    fn begin(&self, what: String) -> Running<'_> {
        self.cmd.cancel.store(false, Ordering::Relaxed);
        *self.cmd.step.lock().unwrap() = what;
        self.cmd.running.store(true, Ordering::Relaxed);
        Running(self)
    }

    /// What the running command does now.
    fn say(&self, what: String) {
        *self.cmd.step.lock().unwrap() = what;
    }

    /// The job interface of the running command (Cancel in the program
    /// stops it).
    fn command_ui(&self) -> JobUi<'_> {
        JobUi::new(self, &self.cmd.cancel)
    }

    fn archive(&self) -> Arc<Archive> {
        self.archive.lock().unwrap().clone()
    }

    /// What copying `items` (paths in the panel) out of the catalog reads:
    /// a job's files each from the tape that has it.
    fn copy_out(a: &Archive, items: &[String]) -> io::Result<Vec<CopyOut>> {
        let cat = a.catalog.lock().unwrap();
        let err = |e: lto_catalog::Error| io::Error::other(e.to_string());
        let mut out: Vec<CopyOut> = Vec::new();
        let mut add = |new: CopyOut| match out.iter_mut().find(|c| c.prefix == new.prefix && c.job == new.job) {
            Some(c) => {
                c.paths.extend(new.paths);
                c.dirs.extend(new.dirs);
                c.bytes += new.bytes;
            }
            None => out.push(new),
        };
        for i in items {
            // the top itself: both views
            let views = match view(i) {
                View::Root => vec![view(&tr(BY_TAPE)), view(&tr(BY_JOB))],
                v => vec![v],
            };
            for v in views {
                match v {
                    View::Root => {}
                    View::Tape { prefix, inner } => {
                        let paths = match inner.is_empty() {
                            true => cat.tapes().map_err(err)?.into_iter().filter(|t| t.is_ltfs()).map(|t| t.barcode).collect(),
                            false => vec![to_ltfs(&inner)],
                        };
                        for p in paths {
                            let (b, path) = lto_archive::split_tape(&p);
                            let bytes = cat.files_under(&b, &path).map(|v| v.iter().map(|(_, s)| s).sum()).unwrap_or(0);
                            let dirs = if path.is_empty() { vec![(join_inner(&prefix, &b), Time::now())] } else { Vec::new() };
                            add(CopyOut { prefix: prefix.clone(), job: false, paths: vec![p], dirs, bytes });
                        }
                    }
                    View::Job { prefix, path } => {
                        let Some(tree) = cat.job_tree(&path).map_err(err)? else {
                            return Err(io_err(lto_archive::Error::Missing(vec![join_inner(&prefix, &path)])));
                        };
                        let dirs = tree.dirs.into_iter().map(|(d, t)| (join_inner(&prefix, &d), t)).collect();
                        let bytes = tree.files.iter().map(|f| f.entry.size).sum();
                        let paths = tree.files.into_iter().map(|f| join_inner(&f.tape, &f.path)).collect();
                        add(CopyOut { prefix, job: true, paths, dirs, bytes });
                    }
                }
            }
        }
        Ok(out)
    }

    /// Read `copies` into `sink`; a tape in no library or drive is asked for.
    fn read_out(a: &Archive, copies: &[CopyOut], sink: &mut dyn ReadSink, ui: &dyn Ui) -> lto_archive::Result<()> {
        for c in copies {
            for (d, t) in &c.dirs {
                sink.dir(d, *t)?;
            }
            a.read(&c.paths, &mut InView { sink: &mut *sink, prefix: &c.prefix, job: c.job }, ui)?;
        }
        Ok(())
    }

    /// Ask for a missing tape, saying where it can be put.
    fn ask_tape(&self, barcode: &str, tape: Option<&Tape>, skip: bool, places: &Places) -> Answer {
        if let Some(a) = &self.asker {
            return a(barcode, skip, places);
        }
        let (text, mut detail) = ask_text(barcode, places);
        if let Some(t) = tape {
            if !t.note.is_empty() {
                detail.push(trf("Note: {note}", &[("note", &t.note)]));
            }
            if t.is_ltfs() && !t.name.is_empty() {
                detail.push(trf("Volume: {name}", &[("name", &t.name)]));
            }
            let damaged = damaged_text(t);
            if !damaged.is_empty() {
                detail.push(damaged);
            }
        }
        let mut buttons = vec![tr("Retry")];
        if skip {
            buttons.push(tr("Skip this tape"));
        }
        buttons.push(tr("Cancel"));
        let cancel = buttons.len() - 1;
        let look = self.look.lock().unwrap().clone();
        match ask::ask(&self.asks, look, tr("Insert tape"), text, detail.join("\n"), buttons, 0, cancel) {
            Some(0) => Answer::Retry,
            Some(1) if skip => Answer::Skip,
            _ => Answer::Cancel,
        }
    }

    /// A backup's tapes are full: have the person choose others, from every
    /// tape in the libraries and drives.
    fn ask_new_tapes(&self, ask: &NewTapes, cancelled: &dyn Fn() -> bool) -> TapesAnswer {
        // what was shown last stays when the devices can't be read
        let last: RefCell<Vec<tapeswin::Row>> = RefCell::new(Vec::new());
        let read = |rescan: bool| match (ask.look)(rescan) {
            Ok(o) => {
                let shown = shown_tapes(&o);
                *last.borrow_mut() = shown.rows.clone();
                shown
            }
            Err(e) => tapeswin::Shown { rows: last.borrow().clone(), notes: vec![io_err(e).to_string()] },
        };
        let q = tapeswin::Question {
            title: tr("Back up to tapes"),
            text: trf("The tapes are full; {size} is still to back up. Tick the tapes to go on with; they are used in barcode order.", &[("size", &size_text(ask.left))]),
            refused: ask.refused.iter().map(|(b, w)| trf("Tape {barcode} wasn't used: {reason}.", &[("barcode", b), ("reason", &why_not_text(*w))])).collect(),
            first: read(false),
        };
        let look = self.look.lock().unwrap().clone();
        tapeswin::ask(&self.asks, look, q, &read, cancelled).unwrap_or(TapesAnswer::Stop)
    }

    /// An archive's files were read back from the tapes: delete those
    /// found the same from disk? Keep is the default.
    fn ask_delete(&self, files: u64, bytes: u64, not_same: u64) -> bool {
        let text =
            trf("{files} files ({size}) are on the tapes and were read back the same as on disk. Delete them from disk now?", &[("files", &files), ("size", &size_text(bytes))]);
        let mut detail = tr("They are deleted for good, not moved to the Recycle Bin, and so are the folders left empty.");
        if not_same > 0 {
            detail.push('\n');
            detail.push_str(&trf("{n} files weren't read back the same: they stay on disk either way.", &[("n", &not_same)]));
        }
        let look = self.look.lock().unwrap().clone();
        ask::ask(&self.asks, look, tr("Archive to tapes"), text, detail, vec![tr("Delete from disk"), tr("Keep them")], 1, 1) == Some(0)
    }

    fn ask_tape_failed(&self, barcode: &str, error: &str, left: u64) -> Answer {
        let text = trf("Tape {barcode} failed: {error}", &[("barcode", &barcode), ("error", &error)]);
        let detail = trf(
            "{size} is still to back up. What its last index holds is safe on the tape; the rest is written onto the next tape. The tape is noted as damaged in the catalog.",
            &[("size", &size_text(left))],
        );
        let look = self.look.lock().unwrap().clone();
        match ask::ask(&self.asks, look, tr("Back up to tapes"), text, detail, vec![tr("Go on with another tape"), tr("Stop the backup")], 0, 1) {
            Some(0) => Answer::Retry,
            _ => Answer::Cancel,
        }
    }

    /// A warning in a modal window; `wait`: until it is closed.
    fn warn(&self, title: String, text: String, detail: String, wait: bool) {
        log!("warning: {text} {detail}");
        self.warned.lock().unwrap().push(format!("{text}\n{detail}"));
        let look = self.look.lock().unwrap().clone();
        ask::warn(&self.asks, look, title, text, detail, wait);
    }

    /// A tape's index can't be read in one partition: said before the job
    /// goes on with the other partition's.
    fn warn_index(&self, w: &IndexWarning) {
        let time = w.written.format()[..19].replace('T', " ");
        let what = [("barcode", &w.barcode as &dyn std::fmt::Display), ("partition", &w.partition), ("generation", &w.generation), ("time", &time)];
        let text = trf("Part of tape {barcode} can't be read. Its index was read from the other copy, in partition {partition} (generation {generation}, written {time}). The tape is used read-only: nothing is written onto it.", &what);
        let mut detail: Vec<String> = w
            .damage
            .iter()
            .map(|d| {
                if d.label {
                    trf("Not readable: the label in partition {partition} ({error}).", &[("partition", &d.partition), ("error", &d.error)])
                } else {
                    trf("Not readable: the index in partition {partition} ({error}).", &[("partition", &d.partition), ("error", &d.error)])
                }
            })
            .collect();
        if let Some(g) = w.catalog_generation {
            detail.push(trf(
                "The catalog lists generation {catalog} of the tape: files written after generation {generation} are listed, but can't be read from it.",
                &[("catalog", &g), ("generation", &w.generation)],
            ));
        }
        detail.push(tr("Copy its files onto another tape and stop using it. Plugins → Check tapes… finds the files that can't be read."));
        self.warn(tr("Damaged tape"), text, detail.join("\n"), true);
    }

    /// What the drives reported since this was last asked, for people;
    /// empty if nothing.
    fn notices_text(&self) -> String {
        let notices = self.archive().take_notices();
        if notices.is_empty() {
            return String::new();
        }
        let mut lines = vec![tr("The tape drives reported:")];
        for n in notices {
            let line = trf("{drive} (tape {barcode}): {alert}", &[("drive", &n.drive), ("barcode", &n.barcode), ("alert", &alert_text(n.flag))]);
            if !lines.contains(&line) {
                lines.push(line);
            }
        }
        lines.join("\n")
    }

    /// What the drives reported during a file operation, in a modal window
    /// (the operation doesn't wait for it).
    fn show_notices(&self) {
        let text = self.notices_text();
        if !text.is_empty() {
            self.warn(tr("Tape drives"), text, String::new(), false);
        }
    }

    /// Format was asked for `barcode`, but the cartridge in `drive` can't
    /// be shown to be it: whether to format it all the same.
    fn ask_format_unidentified(&self, barcode: &str, drive: &str, why: &str) -> bool {
        if let Some(a) = self.format_answer {
            return a;
        }
        let text = trf(
            "The cartridge in drive {drive} can't be shown to be tape {barcode}: {why}. Format the cartridge in that drive as {barcode}? Anything on it is erased.",
            &[("drive", &drive), ("barcode", &barcode), ("why", &why)],
        );
        let look = self.look.lock().unwrap().clone();
        ask::ask(&self.asks, look, tr("Format a tape"), text, String::new(), vec![tr("Format it"), tr("Leave it")], 1, 1) == Some(0)
    }

    /// The cartridge loaded as a tape holds no LTFS volume, but the catalog
    /// has one for it: whether to clear the catalog's listing and settings
    /// of it. Enter keeps them.
    fn ask_start_over(&self, t: &Tape, found: &OnTape) -> bool {
        let none = String::new();
        let other = match found {
            OnTape::Volume { belongs_to: Some(o), .. } => o,
            _ => &none,
        };
        let what = [("barcode", &t.barcode as &dyn std::fmt::Display), ("files", &t.files), ("size", &size_text(t.bytes)), ("other", other)];
        let (title, text) = match found {
            OnTape::Nothing => (
                tr("Tape not formatted"),
                trf("Tape {barcode} isn't formatted for LTFS, but the catalog still lists {files} files ({size}) on it. If the tape was erased or formatted by something else (a library's test, another program), clear the catalog's listing and settings of it, as for a tape imported for the first time? If the cartridge loaded isn't really {barcode}, keep them.", &what),
            ),
            OnTape::Volume { belongs_to: Some(_), .. } => (
                tr("Another volume on the tape"),
                trf("The cartridge loaded as tape {barcode} says it is {barcode}, but it holds the LTFS volume the catalog has under tape {other}. If the tapes were formatted again (by another program, or by a version of this plugin before 0.3.5, which could format the tape in the wrong drive), clear the catalog's listings and settings of {barcode} and {other}, and read the volume on the tape as {barcode}'s? If the cartridge loaded isn't really {barcode}, keep them.", &what),
            ),
            OnTape::Volume { belongs_to: None, .. } => (
                tr("Another volume on the tape"),
                trf("Tape {barcode} holds another LTFS volume than the catalog has for it (the catalog lists {files} files, {size}, on it). If the tape was formatted again (by another program, or by a version of this plugin before 0.3.5, which could format the tape in the wrong drive), clear the catalog's listing and settings of it, and read the volume on the tape? If the cartridge loaded isn't really {barcode}, keep them.", &what),
            ),
        };
        let mut detail = Vec::new();
        if !t.name.is_empty() {
            detail.push(trf("Volume: {name}", &[("name", &t.name)]));
        }
        if let Some(when) = t.updated {
            detail.push(trf("Last written: {date}", &[("date", &date_text(when))]));
        }
        let look = self.look.lock().unwrap().clone();
        ask::ask(&self.asks, look, title, text, detail.join("\n"), vec![tr("Clear its listing"), tr("Keep it")], 1, 1) == Some(0)
    }

    /// A tape with files, overwritable and past its retention, would be
    /// erased for a backup: whether to. Enter takes the safe answer.
    fn ask_overwrite(&self, t: &Tape) -> Answer {
        let what = [("barcode", &t.barcode as &dyn std::fmt::Display), ("files", &t.files), ("size", &size_text(t.bytes))];
        let text = trf("The tapes are full. Tape {barcode} holds {files} files ({size}), and its settings let it be overwritten. Erase it and use it for this backup? Everything on it is lost.", &what);
        let mut detail = Vec::new();
        if !t.name.is_empty() {
            detail.push(trf("Volume: {name}", &[("name", &t.name)]));
        }
        if let Some(when) = t.updated {
            detail.push(trf("Last written: {date}", &[("date", &date_text(when))]));
        }
        if !t.note.is_empty() {
            detail.push(trf("Note: {note}", &[("note", &t.note)]));
        }
        let look = self.look.lock().unwrap().clone();
        match ask::ask(&self.asks, look, tr("Back up to tapes"), text, detail.join("\n"), vec![tr("Erase and use it"), tr("Use another tape"), tr("Stop the backup")], 1, 2) {
            Some(0) => Answer::Retry,
            Some(1) => Answer::Skip,
            _ => Answer::Cancel,
        }
    }
}

/// What a standalone drive holds, for people.
fn holds_text(h: &Holds) -> String {
    match h {
        Holds::Empty => tr("empty"),
        Holds::Tape(b) => b.clone(),
        Holds::Unknown => tr("a tape that can't be identified"),
    }
}

/// The question for a missing tape: where to put it, and what the
/// standalone drives hold (after one was emptied to make room).
fn ask_text(barcode: &str, places: &Places) -> (String, Vec<String>) {
    let libs = places.libraries.join(", ");
    let drives = places.drives.iter().map(|(d, _)| d.as_str()).collect::<Vec<_>>().join(", ");
    let text = match (places.libraries.len(), places.drives.len()) {
        (1, 0) => trf("Tape {barcode} is not in the library. Put it into the mail slot (or a magazine), then press Retry.", &[("barcode", &barcode)]),
        (_, 0) => trf(
            "Tape {barcode} is in none of the libraries. Put it into the mail slot of one of them ({libraries}), then press Retry.",
            &[("barcode", &barcode), ("libraries", &libs)],
        ),
        (0, 1) => trf("Tape {barcode} is not in the drive. Insert it into drive {drive}, then press Retry.", &[("barcode", &barcode), ("drive", &drives)]),
        (0, _) => trf("Tape {barcode} is in none of the drives. Insert it into one of them ({drives}), then press Retry.", &[("barcode", &barcode), ("drives", &drives)]),
        _ => trf(
            "Tape {barcode} is in no library or drive. Put it into the mail slot of {libraries}, or insert it into drive {drives}, then press Retry.",
            &[("barcode", &barcode), ("libraries", &libs), ("drives", &drives)],
        ),
    };
    let mut detail = Vec::new();
    if let Some((d, h)) = &places.ejected {
        detail.push(match h {
            Holds::Tape(b) => trf("Tape {tape} was ejected from drive {drive} to make room.", &[("tape", b), ("drive", d)]),
            _ => trf("The tape in drive {drive} was ejected to make room.", &[("drive", d)]),
        });
    }
    for (d, h) in &places.drives {
        match h {
            Holds::Tape(b) => detail.push(trf("Drive {drive} holds tape {tape}.", &[("drive", d), ("tape", b)])),
            Holds::Unknown => {
                detail.push(trf("Drive {drive} holds a tape that can't be identified: no barcode in its memory, and its volume isn't in the catalog.", &[("drive", d)]))
            }
            Holds::Empty => {}
        }
    }
    (text, detail)
}

/// The plugin as a job's [`Ui`].
struct JobUi<'a> {
    plugin: &'a LtoCatalog,
    cancelled: &'a AtomicBool,
    /// An operation of the program's (a copy): its progress, asked now and
    /// then while no data flows (a tape being fetched, a question
    /// answered), so that its Cancel stops the job then too. False: cancel.
    poll: Option<&'a dyn Fn() -> bool>,
    polled: Cell<Instant>,
}

/// How often the program's progress is asked while no data flows.
const POLL_EVERY: Duration = Duration::from_millis(250);

impl<'a> JobUi<'a> {
    fn new(plugin: &'a LtoCatalog, cancelled: &'a AtomicBool) -> JobUi<'a> {
        JobUi { plugin, cancelled, poll: None, polled: Cell::new(Instant::now()) }
    }

    /// Cancelled when `poll` (the operation's progress) says so.
    fn polling(plugin: &'a LtoCatalog, cancelled: &'a AtomicBool, poll: &'a dyn Fn() -> bool) -> JobUi<'a> {
        JobUi { poll: Some(poll), ..JobUi::new(plugin, cancelled) }
    }
}

impl Ui for JobUi<'_> {
    fn cancelled(&self) -> bool {
        if self.cancelled.load(Ordering::Relaxed) {
            return true;
        }
        if let Some(poll) = self.poll {
            if self.polled.get().elapsed() >= POLL_EVERY {
                self.polled.set(Instant::now());
                if !poll() {
                    self.cancelled.store(true, Ordering::Relaxed);
                    return true;
                }
            }
        }
        false
    }
    fn step(&self, step: Step) {
        self.plugin.say(step_text(step));
    }
    fn new_tapes(&self, ask: &NewTapes) -> TapesAnswer {
        let a = self.plugin.ask_new_tapes(ask, &|| self.cancelled());
        log!("asked for new tapes ({} left to write; not used before: {:?}): {a:?}", lto_scsi::log::bytes(ask.left), ask.refused);
        a
    }
    fn confirm_overwrite(&self, tape: &Tape) -> Answer {
        let a = self.plugin.ask_overwrite(tape);
        log!("asked whether to erase {} ({} files) for the backup: {a:?}", tape.barcode, tape.files);
        if a == Answer::Cancel {
            self.cancelled.store(true, Ordering::Relaxed);
        }
        a
    }
    fn confirm_format_unidentified(&self, barcode: &str, drive: &str, why: &str) -> bool {
        let yes = self.plugin.ask_format_unidentified(barcode, drive, why);
        log!("asked whether to format the cartridge in {drive} as {barcode}: {}", if yes { "format" } else { "leave it" });
        yes
    }
    fn confirm_identity(&self, barcode: &str, drive: &str, serial: &str) -> bool {
        let yes = self.plugin.ask_identity(barcode, drive, serial);
        log!("asked whether the cartridge in {drive} (serial {serial}) is {barcode}: {}", if yes { "it is" } else { "leave it" });
        yes
    }
    fn missing_tape(&self, barcode: &str, tape: Option<&Tape>, skip: bool, places: &Places) -> Answer {
        let a = self.plugin.ask_tape(barcode, tape, skip, places);
        if a == Answer::Cancel {
            self.cancelled.store(true, Ordering::Relaxed);
        }
        a
    }
    fn index_damaged(&self, w: &IndexWarning) {
        self.plugin.warn_index(w);
    }
    fn confirm_start_over(&self, t: &Tape, found: &OnTape) -> bool {
        let yes = self.plugin.ask_start_over(t, found);
        log!("asked whether to clear the listing of {} ({found:?} on it, {} files in the catalog): {}", t.barcode, t.files, if yes { "clear" } else { "keep" });
        yes
    }
    fn confirm_delete(&self, files: u64, bytes: u64, not_same: u64) -> bool {
        let yes = self.plugin.ask_delete(files, bytes, not_same);
        log!("asked whether to delete the {files} files found the same on the tapes: {}", if yes { "delete" } else { "keep" });
        yes
    }
    fn tape_failed(&self, barcode: &str, error: &str, left: u64) -> Answer {
        let a = self.plugin.ask_tape_failed(barcode, error, left);
        log!("asked whether to go on after {barcode} failed: {a:?}");
        a
    }
}

/// An inner path (Windows names, the barcode first) as an LTFS path.
fn to_ltfs(inner: &str) -> String {
    let parts = ltfs::index::split(inner);
    let mut out: Vec<String> = Vec::new();
    for (i, p) in parts.iter().enumerate() {
        out.push(if i == 0 { p.to_uppercase() } else { from_windows(p) });
    }
    out.join("\\")
}

/// An LTFS path (the barcode first) as an inner path.
fn to_inner(path: &str) -> String {
    ltfs::index::split(path).into_iter().enumerate().map(|(i, p)| if i == 0 { p.to_owned() } else { to_windows(p) }).collect::<Vec<_>>().join("\\")
}

/// The catalog's two views, its folders at the top (translated; the
/// English names work too).
const BY_TAPE: &str = n_("By tape");
const BY_JOB: &str = n_("By job");

/// What a path in the catalog is. `prefix` is the view's folder as the path
/// has it: what is copied out keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum View {
    /// The top: the two views.
    Root,
    /// Tapes: `inner` starts with the barcode (empty: the list of tapes).
    /// Without a prefix: a path from before there were views.
    Tape { prefix: String, inner: String },
    /// Jobs: `path` (LTFS names) starts with the job's name (empty: the
    /// list of jobs).
    Job { prefix: String, path: String },
}

fn view(inner: &str) -> View {
    let parts = ltfs::index::split(inner);
    let Some(first) = parts.first() else { return View::Root };
    let is = |name: &str| first.eq_ignore_ascii_case(name) || first.to_lowercase() == tr(name).to_lowercase();
    let prefix = (*first).to_owned();
    if is(BY_TAPE) {
        View::Tape { prefix, inner: parts[1..].join("\\") }
    } else if is(BY_JOB) {
        View::Job { prefix, path: parts[1..].iter().map(|p| from_windows(p)).collect::<Vec<_>>().join("\\") }
    } else {
        View::Tape { prefix: String::new(), inner: parts.join("\\") }
    }
}

/// The tape and the path on it that `inner` stands for, for a change: only
/// tapes are changed, a job is several tapes' files. `no_tape`: what to say
/// when it is no item of a tape.
fn on_tape(inner: &str, no_tape: &str) -> io::Result<(String, String)> {
    match view(inner) {
        View::Tape { inner, .. } => {
            let (b, p) = lto_archive::split_tape(&to_ltfs(&inner));
            if p.is_empty() {
                return Err(refused(no_tape));
            }
            Ok((b, p))
        }
        View::Job { .. } => Err(refused(n_("Jobs are only for browsing and copying out. To change what is on a tape, open it under By tape."))),
        View::Root => Err(refused(no_tape)),
    }
}

/// What a copy out of the catalog reads, of one view.
struct CopyOut {
    prefix: String,
    /// Of jobs: the barcode isn't in the paths copied out.
    job: bool,
    /// What to read: paths starting with the barcode.
    paths: Vec<String>,
    /// Folders to make, as copied out (a job's files are read one by one).
    dirs: Vec<(String, Time)>,
    bytes: u64,
}

/// Gives what is read from tapes to `sink` under the paths of the view it
/// was asked for in.
struct InView<'a> {
    sink: &'a mut dyn ReadSink,
    prefix: &'a str,
    job: bool,
}

impl InView<'_> {
    fn path(&self, path: &str) -> String {
        let p = if self.job { path.split_once('\\').map_or("", |(_, p)| p) } else { path };
        join_inner(self.prefix, p)
    }
}

impl ReadSink for InView<'_> {
    fn dir(&mut self, path: &str, t: Time) -> io::Result<()> {
        let p = self.path(path);
        self.sink.dir(&p, t)
    }
    fn begin(&mut self, path: &str, size: u64, modified: Time) -> io::Result<bool> {
        let p = self.path(path);
        self.sink.begin(&p, size, modified)
    }
    fn write(&mut self, data: &[u8]) -> io::Result<bool> {
        self.sink.write(data)
    }
    fn end(&mut self) -> io::Result<()> {
        self.sink.end()
    }
}

fn is_ours(file: &Path) -> bool {
    mount_of(file).is_some_and(|(s, a, _)| s == SCHEME && a == AUTHORITY)
}

fn not_ours() -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, tr("This isn't the tape catalog."))
}

/// A job's error as the program shows it.
fn io_err(e: lto_archive::Error) -> io::Error {
    log!("error: {e}");
    use io::ErrorKind as K;
    use lto_archive::Error as E;
    let (kind, msg) = match e {
        E::Cancelled => return io::Error::new(K::Interrupted, tr("Cancelled.")),
        E::NoRoom { tape, drive } => (K::Other, trf("Tape {barcode} in drive {drive} can't be put away: every slot of the library is full, and its mail slot is full or its door is open. Take a tape out of the mail slot (or a magazine), then start again.", &[("barcode", &tape), ("drive", &drive)])),
        E::NotInLibrary(b) => (K::NotFound, trf("Tape {barcode} is in no library or tape drive.", &[("barcode", &b)])),
        E::NotInCatalog(b) => (K::NotFound, trf("Tape {barcode} is not in the catalog yet. Import it first: Plugins → Import tapes….", &[("barcode", &b)])),
        E::NotLtfs(b) => (K::InvalidData, trf("Tape {barcode} isn't formatted for LTFS. Format it first: Plugins → Format a tape….", &[("barcode", &b)])),
        E::NotAppendable(b) => (K::PermissionDenied, trf("Tape {barcode} is set not to take new files: nothing was written onto it. To write onto it, tick Appendable in its settings (Plugins → Tape settings…).", &[("barcode", &b)])),
        E::Protected { barcode, why: Protection::NotOverwritable } => (
            K::PermissionDenied,
            trf("Tape {barcode} holds files and isn't overwritable: nothing was erased. To erase it, tick Overwritable in its settings (Plugins → Tape settings…).", &[("barcode", &barcode)]),
        ),
        E::Protected { barcode, why: Protection::Retained(until) } => (
            K::PermissionDenied,
            trf("Tape {barcode} holds files kept until {date} (its retention): nothing was erased. To erase it sooner, shorten its retention in its settings (Plugins → Tape settings…).", &[("barcode", &barcode), ("date", &date_text(until))]),
        ),
        E::StaleCatalog(b) => (
            K::Other,
            trf("The catalog of tape {barcode} was out of date and has been updated from the tape. Nothing was changed; check the files and try again.", &[("barcode", &b)]),
        ),
        E::OtherVolume { barcode, belongs_to, .. } => (
            K::InvalidData,
            match belongs_to {
                Some(other) => trf("The tape loaded as {barcode} holds tape {other}'s LTFS volume. Nothing was written and the catalog wasn't changed. Run Inventory the libraries and drives, and check which tape is where.", &[("barcode", &barcode), ("other", &other)]),
                None => trf("The tape loaded as {barcode} holds another LTFS volume than the catalog has for it. Nothing was written and the catalog wasn't changed. Run Inventory the libraries and drives; if the tape was formatted again by another program, take it out of the catalog first (Forget tape), then import it.", &[("barcode", &barcode)]),
            },
        ),
        E::Missing(list) => (K::NotFound, trf("Not on the tape: {items}", &[("items", &list.iter().map(|p| to_inner(p)).collect::<Vec<_>>().join(", "))])),
        E::Skipped(list) => (K::Other, trf("These tapes were skipped, their files weren't copied: {tapes}", &[("tapes", &list.join(", "))])),
        E::NoSpace(need, free) => (K::StorageFull, trf("Not enough space on the tape: {need} bytes needed, {free} bytes free.", &[("need", &need), ("free", &free)])),
        E::NoLibrary(m) => (K::NotFound, trf("No tape library or drive can be used: {reason}", &[("reason", &m)])),
        E::WrongTape { wanted, found, drive } => {
            let text = trf("Drive {drive} was to hold tape {wanted}, but the cartridge in it says it is {found}. Nothing was done to it. The library's drives may be matched to the wrong tape devices, or tapes were moved at the library's panel: run Inventory and try again; if it happens again, send the output of \"ltocat selftest\".", &[("drive", &drive), ("wanted", &wanted), ("found", &found)]);
            (K::InvalidData, text)
        }
        E::Checksum(p) => (K::InvalidData, trf("{path} was read from the tape, but its data isn't what was written (its checksum differs). It wasn't copied; the copy stopped there.", &[("path", &to_inner(&p))])),
        E::Io(e) => return e,
        E::Ltfs(ltfs::Error::Full) => (K::StorageFull, tr("The tape is full. The files copied before it filled up are on it.")),
        E::Ltfs(ltfs::Error::ReadOnly(m)) => (K::PermissionDenied, trf("The tape can't be written: {reason}", &[("reason", &m)])),
        other => (K::Other, other.to_string()),
    };
    io::Error::new(kind, msg)
}

fn refused(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, tr(msg))
}

/// Writes files read from tapes into a folder on disk (the program's
/// folder for the copy): each file whole or not at all, never through a
/// link or a junction ([`lto_archive::restore`]). A file already there is
/// replaced once the new one is whole: the program asks about replacing
/// before it moves the files on.
struct ToDisk<'a> {
    out: lto_archive::restore::ToFolder,
    done: &'a Cell<u64>,
    total: u64,
    /// The operation's progress (done, total); false: cancel.
    progress: &'a dyn Fn(u64, u64) -> bool,
    cancelled: &'a AtomicBool,
}

impl ToDisk<'_> {
    /// A name on the tape that can't be used on disk, said so.
    fn check(path: &str) -> io::Result<()> {
        if !safe_relative(&to_inner(path)) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, trf("A name on the tape can't be used on disk: {name}", &[("name", &path)])));
        }
        Ok(())
    }

    fn report(&mut self) -> bool {
        let go = (self.progress)(self.done.get(), self.total);
        if !go {
            self.cancelled.store(true, Ordering::Relaxed);
        }
        go
    }
}

impl ReadSink for ToDisk<'_> {
    fn dir(&mut self, path: &str, _: Time) -> io::Result<()> {
        Self::check(path)?;
        self.out.make_dir(path).map(|_| ())
    }
    fn begin(&mut self, path: &str, size: u64, modified: Time) -> io::Result<bool> {
        Self::check(path)?;
        self.out.begin_file(path, size, modified)?;
        let go = self.report();
        if !go {
            self.out.abandon();
        }
        Ok(go)
    }
    fn write(&mut self, data: &[u8]) -> io::Result<bool> {
        self.out.write_data(data)?;
        self.done.set(self.done.get() + data.len() as u64);
        Ok(self.report())
    }
    fn end(&mut self) -> io::Result<()> {
        self.out.finish().map(|_| ())
    }
}

/// Gives files read from tapes to the program's sink (dragging out).
struct ToSink<'a> {
    sink: &'a mut dyn Sink,
    cancelled: &'a AtomicBool,
}

impl ReadSink for ToSink<'_> {
    fn dir(&mut self, _: &str, _: Time) -> io::Result<()> {
        Ok(())
    }
    fn begin(&mut self, path: &str, size: u64, _: Time) -> io::Result<bool> {
        Ok(self.sink.begin(&to_inner(path), size))
    }
    fn write(&mut self, data: &[u8]) -> io::Result<bool> {
        let go = self.sink.write(data);
        if !go {
            self.cancelled.store(true, Ordering::Relaxed);
        }
        Ok(go)
    }
    fn end(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The read-ahead buffer typed in the settings, in MB; empty: the default.
fn read_ahead_value(v: &str) -> io::Result<String> {
    let v = v.trim();
    if v.is_empty() {
        return Ok(String::new());
    }
    match v.parse::<u64>() {
        Ok(n) if n <= place::MAX_READ_AHEAD_MB => Ok(n.to_string()),
        _ => Err(io::Error::new(io::ErrorKind::InvalidInput, trf("The read-ahead buffer is a number of MB from 0 to {max}.", &[("max", &place::MAX_READ_AHEAD_MB)]))),
    }
}

/// The files and folders to offer: those selected in the panel showing a
/// folder on disk (the active one, else the other), or that folder.
fn disk_selection(values: &Values) -> Vec<PathBuf> {
    for (dir, sel) in [("panel", "selected"), ("other", "other_selected")] {
        let Some(dir) = values.get(dir).map(PathBuf::from).filter(|p| !is_ours(p) && p.is_dir()) else { continue };
        let items: Vec<PathBuf> = values.get(sel).and_then(|s| decode(s)).unwrap_or_default().into_iter().map(PathBuf::from).filter(|p| !is_ours(p) && p.exists()).collect();
        return if items.is_empty() { vec![dir] } else { items };
    }
    Vec::new()
}

/// The form's files and folders (where the program can't show the
/// dialog): those listed and ticked, and a folder typed.
fn form_items(values: &Values) -> Vec<PathBuf> {
    let listed: Vec<PathBuf> = values.get("source_items").and_then(|s| decode(s)).unwrap_or_default().into_iter().map(PathBuf::from).collect();
    let mut out: Vec<PathBuf> = listed.into_iter().enumerate().filter(|(i, _)| values.get(&format!("pick:{i}")).is_some_and(|v| !v.is_empty())).map(|(_, p)| p).collect();
    if let Some(f) = values.get("folder").map(|f| f.trim()).filter(|f| !f.is_empty()) {
        out.push(PathBuf::from(f));
    }
    out
}

/// The barcodes of the tapes selected in the panel (or under the cursor),
/// when it shows the catalog.
fn chosen_tapes(values: &Values) -> Vec<String> {
    let mut paths: Vec<String> = values.get("selected").and_then(|s| decode(s)).unwrap_or_default();
    if paths.is_empty() {
        paths.extend(values.get("cursor").filter(|c| !c.is_empty()).cloned());
    }
    let mut out = Vec::new();
    for p in paths {
        if let Some((s, a, inner)) = mount_of(Path::new(&p)) {
            if s == SCHEME && a == AUTHORITY {
                // a job is on several tapes: none of them is chosen
                let View::Tape { inner, .. } = view(&inner) else { continue };
                if let Some(b) = ltfs::index::split(&inner).first() {
                    let b = b.to_uppercase();
                    if !out.contains(&b) {
                        out.push(b);
                    }
                }
            }
        }
    }
    out
}

/// What a check of tapes found, for people.
fn verify_report(reports: &[VerifyReport]) -> String {
    let mut lines = Vec::new();
    for r in reports {
        if !lines.is_empty() {
            lines.push(String::new());
        }
        if r.skipped {
            lines.push(trf("{barcode}: skipped, it wasn't put in.", &[("barcode", &r.barcode)]));
            continue;
        }
        if r.bad.is_empty() && r.checksum_bad.is_empty() && r.error.is_none() {
            lines.push(trf("{barcode}: all {n} files read ({size}); nothing is wrong.", &[("barcode", &r.barcode), ("n", &r.files), ("size", &size_text(r.bytes))]));
        }
        if !r.checksum_bad.is_empty() {
            lines.push(trf(
                "{barcode}: {bad} files were read, but their data isn't what was written (its checksum differs). Don't rely on these copies.",
                &[("barcode", &r.barcode), ("bad", &r.checksum_bad.len())],
            ));
            lines.extend(r.checksum_bad.iter().take(20).map(|(p, why)| format!("  {}: {why}", to_inner(p))));
            if r.checksum_bad.len() > 20 {
                lines.push(trf("… and {n} more", &[("n", &(r.checksum_bad.len() - 20))]));
            }
        }
        if r.no_checksum > 0 && r.files > 0 {
            lines.push(trf(
                "{barcode}: {n} files have no checksum on the tape (written by another program, or by an earlier version): they were only shown to be readable.",
                &[("barcode", &r.barcode), ("n", &r.no_checksum)],
            ));
        }
        if !r.bad.is_empty() {
            lines.push(trf(
                "{barcode}: {bad} of {total} files can't be read; the others were read. Copy what can be read onto another tape.",
                &[("barcode", &r.barcode), ("bad", &r.bad.len()), ("total", &r.total_files)],
            ));
            lines.extend(r.bad.iter().take(20).map(|(p, why)| format!("  {}: {why}", to_inner(p))));
            if r.bad.len() > 20 {
                lines.push(trf("… and {n} more", &[("n", &(r.bad.len() - 20))]));
            }
        }
        if let Some(e) = &r.error {
            lines.push(trf(
                "{barcode}: the check stopped after {n} of {total} files: {error}",
                &[("barcode", &r.barcode), ("n", &r.files), ("total", &r.total_files), ("error", e)],
            ));
        }
        if r.damaged_index {
            lines.push(trf("{barcode}: one copy of its index can't be read; it is used read-only.", &[("barcode", &r.barcode)]));
        }
    }
    lines.join("\n")
}

/// A tape in a list to tick: barcode, where it is, what it holds, its free
/// space and its note.
fn tape_label(t: &Tape) -> String {
    let what = if t.is_ltfs() {
        let mut w = trf("LTFS, {files} files, {size}", &[("files", &t.files), ("size", &size_text(t.bytes))]);
        if let Some(r) = t.remaining {
            w.push_str(&trf(", {size} free", &[("size", &size_text(r))]));
        }
        w
    } else if t.imported.is_some() {
        tr("no LTFS volume")
    } else {
        tr("not imported")
    };
    let mut label = format!("{}  ·  {}  ·  {what}", t.barcode, t.location);
    if !t.note.is_empty() {
        let mut n: String = t.note.chars().take(60).collect();
        if t.note.chars().count() > 60 {
            n.push('…');
        }
        label.push_str("  ·  ");
        label.push_str(&trf("Note: {note}", &[("note", &n)]));
    }
    let settings = settings_text(t);
    if !settings.is_empty() {
        label.push_str("  ·  ");
        label.push_str(&settings);
    }
    let damaged = damaged_text(t);
    if !damaged.is_empty() {
        label.push_str("  ·  ⚠ ");
        label.push_str(&damaged);
    }
    label
}

/// Why a tape can't be used for a backup whose tapes are full, for people.
fn why_not_text(w: WhyNot) -> String {
    match w {
        WhyNot::HasFiles => tr("it holds files that may not be erased"),
        WhyNot::Full => tr("it is full"),
        WhyNot::SameFolder => tr("it already holds this backup's folder, from another backup"),
        WhyNot::NotAppendable => tr("it is set not to take new files"),
        WhyNot::WriteProtected => tr("it is write-protected"),
        WhyNot::Damaged => tr("it is damaged"),
        WhyNot::Duplicate => tr("more than one cartridge carries its barcode"),
        WhyNot::Failed => tr("it failed in this backup"),
        WhyNot::Gone => tr("it is in no library or drive"),
        WhyNot::NotConfirmed => tr("formatting it wasn't confirmed"),
    }
}

/// The tapes offered for a backup whose tapes are full, as the window
/// shows them.
fn shown_tapes(o: &Offers) -> tapeswin::Shown {
    let rows = o
        .tapes
        .iter()
        .map(|t| {
            let mut label = tape_label(&t.tape);
            let more = match t.fit {
                Fit::Ready => String::new(),
                Fit::Unformatted => tr("to be formatted"),
                Fit::No(w) => trf("can't be used: {reason}", &[("reason", &why_not_text(w))]),
            };
            if !more.is_empty() {
                label.push_str("  ·  ");
                label.push_str(&more);
            }
            tapeswin::Row { barcode: t.tape.barcode.clone(), label, sure: t.sure, usable: !matches!(t.fit, Fit::No(_)), format: t.fit == Fit::Unformatted }
        })
        .collect();
    let mut notes = Vec::new();
    if o.busy {
        notes.push(tr("A library is still reading its tapes: more may show up."));
    }
    for (d, _) in o.places.drives.iter().filter(|(_, h)| *h == Holds::Unknown) {
        notes.push(trf("Drive {drive} holds a tape that can't be identified: no barcode in its memory, and its volume isn't in the catalog.", &[("drive", d)]));
    }
    tapeswin::Shown { rows, notes }
}

/// A date, for people: `2026-12-02`.
fn date_text(t: Time) -> String {
    t.format()[..10].to_owned()
}

/// What a tape's settings say, when it isn't as a tape is at first
/// (appendable, not overwritable, no retention): empty then.
fn settings_text(t: &Tape) -> String {
    let mut out = Vec::new();
    if !t.appendable {
        out.push(tr("not appendable"));
    }
    match t.retained_until() {
        Some(until) if until.secs > Time::now().secs => out.push(trf("kept until {date}", &[("date", &date_text(until))])),
        Some(_) if !t.overwritable => out.push(tr("overwritable: its retention ran out")),
        _ if t.overwritable => out.push(tr("overwritable")),
        _ => {}
    }
    out.join(", ")
}

fn field(id: &str, label: String, kind: FieldKind, value: &str) -> Field {
    Field { id: id.into(), label, kind, value: value.into(), enabled_if: None }
}

fn note(text: String) -> Field {
    Field { id: String::new(), label: text, kind: FieldKind::Note, value: String::new(), enabled_if: None }
}

fn size_text(b: u64) -> String {
    const U: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{b} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

/// What happens when a backup's ticked tapes are full (the dialog and the
/// form say it).
pub(crate) const POOL_TEXT: &str = n_("When the ticked tapes are full, the backup goes on with appendable tapes with room (one outside the libraries is asked for), then with tapes that may be erased (overwritable, or past their retention), erased after you confirm; then you choose from all the tapes in the libraries and drives. A file larger than a whole tape is left out. Without the date, a later backup of the same name goes into the same folder and replaces its files of the same name.");

/// Barcodes typed in a field, separated by commas or spaces.
fn barcodes_in(text: &str) -> Vec<String> {
    text.split([',', ';', ' ', '\t', '\n']).map(|s| s.trim().to_uppercase()).filter(|s| !s.is_empty()).collect()
}

/// Whether `b` can be a cartridge's barcode: letters A–Z and digits, at
/// most 16 (LTO labels have 8, such as LTO001L5). Anything else would end
/// up in the catalog, in tape paths and on the tape.
fn barcode_ok(b: &str) -> bool {
    b.len() <= 16 && b.chars().all(|c| c.is_ascii_alphanumeric())
}

fn bad_barcode(b: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        trf("\"{barcode}\" isn't a barcode: a barcode has letters A–Z and digits only, at most 16, such as LTO001L5.", &[("barcode", &b.chars().take(40).collect::<String>())]),
    )
}

/// The barcode typed into the field `key`, upper case; empty if none.
fn typed_barcode(values: &Values, key: &str) -> io::Result<String> {
    let b = values.get(key).map(|b| b.trim().to_uppercase()).unwrap_or_default();
    if barcode_ok(&b) {
        Ok(b)
    } else {
        Err(bad_barcode(&b))
    }
}

/// Cleaning cartridges have barcodes starting with CLN.
fn is_cleaning(barcode: &str) -> bool {
    barcode.to_uppercase().starts_with("CLN")
}

impl LtoCatalog {
    fn mount() -> Reply {
        Reply::Mount(Mount { scheme: SCHEME.into(), authority: AUTHORITY.into(), folder: String::new() })
    }

    /// Where every tape is: as the libraries last read their barcodes, or
    /// (`rescan`) after they scan every slot again (INITIALIZE ELEMENT
    /// STATUS; slow, the libraries' own scan).
    fn cmd_inventory(&self, rescan: bool) -> io::Result<Reply> {
        let a = self.archive();
        // libraries and drives connected since are found too
        a.reopen_if_idle();
        let mut unscanned = Vec::new();
        if rescan {
            a.rescan(&self.command_ui()).map_err(io_err)?;
            unscanned = a.site().map(|s| s.unscanned()).unwrap_or_default();
        } else {
            a.inventory(false).map_err(io_err)?;
        }
        let tapes = a.catalog.lock().unwrap().tapes().map_err(|e| io::Error::other(e.to_string()))?;
        let inside: Vec<&Tape> = tapes.iter().filter(|t| t.in_library() && !is_cleaning(&t.barcode)).collect();
        let new: Vec<&str> = inside.iter().filter(|t| t.imported.is_none()).map(|t| t.barcode.as_str()).collect();
        let mut msg = trf("Tapes in the libraries and drives: {n}.", &[("n", &inside.len())]);
        if !rescan {
            msg.push('\n');
            msg.push_str(&tr("As the libraries last read the barcodes. After tapes or magazines were changed by hand, use Rescan the libraries' barcodes."));
        }
        if !unscanned.is_empty() {
            msg.push('\n');
            msg.push_str(&trf("{library} answered at once, from the barcodes it last read, without scanning its slots. It scans them when a magazine or its door is closed: take a magazine out and put it back, then use Rescan again.", &[("library", &unscanned.join(", "))]));
        }
        if !new.is_empty() {
            msg.push('\n');
            msg.push_str(&trf("Not in the catalog yet: {tapes}. Use Import tapes… to read them.", &[("tapes", &new.join(", "))]));
        }
        Ok(Reply::Message(msg))
    }

    fn cmd_import_form(&self, values: &Values) -> Reply {
        let chosen = chosen_tapes(values);
        let which = if chosen.is_empty() { "new" } else { "list" };
        Reply::Form(Form {
            title: tr("Import tapes"),
            ok: tr("Import"),
            command: "import_do".into(),
            fields: vec![
                note(tr("Each tape is loaded and its index read into the catalog. This takes a minute or two per tape.")),
                field(
                    "which",
                    tr("Tapes"),
                    FieldKind::Choice(vec![
                        ("new".into(), tr("Tapes in the library that aren't in the catalog yet")),
                        ("all".into(), tr("Every tape in the library")),
                        ("list".into(), tr("These tapes:")),
                    ]),
                    which,
                ),
                Field { enabled_if: Some(("which".into(), "list".into())), ..field("barcodes", tr("Barcodes"), FieldKind::Text, &chosen.join(", ")) },
            ],
        })
    }

    fn cmd_import(&self, values: &Values) -> io::Result<Reply> {
        let a = self.archive();
        let which = values.get("which").map(String::as_str).unwrap_or("new");
        let barcodes: Vec<String> = if which == "list" {
            let list = barcodes_in(values.get("barcodes").map(String::as_str).unwrap_or(""));
            if let Some(bad) = list.iter().find(|b| !barcode_ok(b)) {
                return Err(bad_barcode(bad));
            }
            list
        } else {
            a.inventory(false).map_err(io_err)?;
            let tapes = a.catalog.lock().unwrap().tapes().map_err(|e| io::Error::other(e.to_string()))?;
            tapes.into_iter().filter(|t| t.in_library() && !is_cleaning(&t.barcode) && (which == "all" || t.imported.is_none())).map(|t| t.barcode).collect()
        };
        if barcodes.is_empty() {
            return Ok(Reply::Message(tr("There are no tapes to import.")));
        }
        let ui = self.command_ui();
        let mut lines = Vec::new();
        let total = barcodes.len();
        for (n, b) in barcodes.iter().enumerate() {
            if ui.cancelled() {
                lines.push(trf("Cancelled: {n} tapes weren't imported.", &[("n", &(total - n))]));
                break;
            }
            self.say(trf("tape {n} of {total}: {barcode}", &[("n", &(n + 1)), ("total", &total), ("barcode", b)]));
            lines.push(match a.import(b, &ui) {
                Ok(Some(ix)) => {
                    let (n, s) = ix.totals();
                    trf("{barcode}: {files} files, {size}", &[("barcode", &b), ("files", &n), ("size", &size_text(s))])
                }
                Ok(None) => trf("{barcode}: no LTFS volume", &[("barcode", &b)]),
                Err(e) => format!("{b}: {}", io_err(e)),
            });
        }
        Ok(Reply::Message(lines.join("\n")))
    }

    /// The cartridge in standalone drive `drive` is taken for `barcode` only
    /// because its label's serial begins it: whether it is that tape.
    fn ask_identity(&self, barcode: &str, drive: &str, serial: &str) -> bool {
        let text = trf(
            "The cartridge in drive {drive} has no barcode in its memory, and its LTFS label's serial {serial} only begins the barcode {barcode}. Is it tape {barcode}? If so, the barcode is written into its memory, and this isn't asked again.",
            &[("drive", &drive), ("barcode", &barcode), ("serial", &serial)],
        );
        let look = self.look.lock().unwrap().clone();
        ask::ask(&self.asks, look, tr("Which tape is it?"), text, String::new(), vec![tr("It is that tape"), tr("Leave it")], 1, 1) == Some(0)
    }

    /// The tapes in the libraries and drives, each to tick (those selected
    /// in the panel ticked), a barcode for another, the volume name and the
    /// confirmation.
    fn cmd_format_form(&self, values: &Values) -> io::Result<Reply> {
        let chosen = chosen_tapes(values);
        let mut fields = vec![note(tr("Formatting erases everything on the tapes and makes each an empty LTFS volume."))];
        let a = self.archive();
        match a.inventory(false) {
            Ok(_) => {
                let tapes = a.catalog.lock().unwrap().tapes().map_err(|e| io::Error::other(e.to_string()))?;
                let inside: Vec<&Tape> = tapes.iter().filter(|t| t.in_library() && !is_cleaning(&t.barcode)).collect();
                if inside.is_empty() {
                    fields.push(note(tr("No tape is in a library or drive now.")));
                }
                for t in inside {
                    let ticked = if chosen.contains(&t.barcode.to_uppercase()) { "1" } else { "" };
                    fields.push(field(&format!("tape:{}", t.barcode), tape_label(t), FieldKind::Check, ticked));
                }
            }
            Err(e) => fields.push(note(io_err(e).to_string())),
        }
        let listed = |b: &String| fields.iter().any(|f| f.id == format!("tape:{b}"));
        let other = chosen.iter().find(|b| !listed(b)).cloned().unwrap_or_default();
        fields.push(field("barcode", tr("Another tape (barcode)"), FieldKind::Text, &other));
        fields.push(field("name", tr("Volume name"), FieldKind::Text, ""));
        fields.push(note(tr("Another tape: one that isn't listed, such as a new one in a standalone drive. Volume name: empty names each tape by its barcode.")));
        fields.push(field("confirm", trf("Type {word} to confirm", &[("word", &ERASE)]), FieldKind::Text, ""));
        Ok(Reply::Form(Form { title: tr("Format tapes"), ok: tr("Format"), command: "format_do".into(), fields }))
    }

    /// A job's own log, `logs\<job> <date> <time>.log` next to the main
    /// log, while it lives (see [`lto_scsi::log::start_job`]). None while
    /// the log is off, or within another job (its log goes on).
    fn job_log(&self, job: &str) -> Option<lto_scsi::log::JobLog> {
        if !lto_scsi::log::enabled() || lto_scsi::log::current_job().is_some() {
            return None;
        }
        let dir = place::job_logs(&place::log_file(&self.data));
        let file = lto_scsi::log::job_file(&dir, &lto_archive::dated(job));
        log!("{job}: logged in \"{}\"", file.display());
        match lto_scsi::log::start_job(&file) {
            Ok(j) => {
                log!("{}", version_and_settings(&self.data, &self.settings.lock().unwrap()));
                log!("{job}: its own log; what else the plugin does is in \"{}\"", place::log_file(&self.data).display());
                lto_scsi::log::prune(&dir, place::JOB_LOGS_KEPT);
                Some(j)
            }
            Err(e) => {
                log!("{job}: its log \"{}\" can't be written ({e}): it goes on here", file.display());
                None
            }
        }
    }

    /// Back up or archive: the dialog (the files and folders selected in a
    /// panel on disk, or its folder; the LTFS tapes in the libraries and
    /// drives, those selected in the panel ticked), then the job. Where the
    /// program can't show it, a form.
    fn cmd_backup_form(&self, values: &Values, job: &mut Option<lto_scsi::log::JobLog>) -> io::Result<Reply> {
        let chosen = chosen_tapes(values);
        let mut setup = backupwin::Setup { items: disk_selection(values), ..Default::default() };
        let a = self.archive();
        match a.inventory(false) {
            Ok(_) => {
                let tapes = a.catalog.lock().unwrap().tapes().map_err(|e| io::Error::other(e.to_string()))?;
                let blank = a.unformatted().map_err(io_err)?;
                let to_format = |t: &Tape| blank.iter().any(|b| b.barcode == t.barcode);
                let usable: Vec<&Tape> = tapes.iter().filter(|t| t.in_library() && (t.is_ltfs() && t.appendable && !is_cleaning(&t.barcode) || to_format(t))).collect();
                if usable.is_empty() {
                    setup.tapes_note = Some(tr("No usable tape is in a library or drive now: new tapes are asked for."));
                }
                let now = Time::now();
                setup.tapes = usable
                    .iter()
                    .map(|t| backupwin::TapeChoice {
                        barcode: t.barcode.clone(),
                        label: if to_format(t) { format!("{}  ·  {}", tape_label(t), tr("to be formatted")) } else { tape_label(t) },
                        ticked: chosen.contains(&t.barcode.to_uppercase()),
                        sure: a.sure_of(t),
                        // nothing known to be on an unformatted one: ticked by itself
                        overwritable: !to_format(t) && t.may_overwrite(now).is_ok(),
                        format: to_format(t),
                    })
                    .collect();
            }
            Err(e) => setup.tapes_note = Some(io_err(e).to_string()),
        }
        drop(a);
        let look = self.look.lock().unwrap().clone();
        self.say(tr("choosing what to back up…"));
        match backupwin::ask(&self.asks, look, setup.clone()) {
            Some(Some(choice)) => {
                // the job begins: its own log, from here
                if job.is_none() {
                    *job = self.job_log(if choice.archive { "archive" } else { "backup" });
                    log!("command backup: chose {choice:?}");
                }
                self.run_backup(choice)
            }
            Some(None) => {
                log!("back up or archive: cancelled in the dialog");
                Ok(Reply::Done)
            }
            None => Ok(Self::backup_form(&setup)),
        }
    }

    /// The dialog as a form, where the program can't show it.
    fn backup_form(setup: &backupwin::Setup) -> Reply {
        let choice = |id: &str, label: String| (id.to_owned(), label);
        let names: Vec<String> = setup.items.iter().map(|p| p.display().to_string()).collect();
        let mut fields = vec![
            field(
                "mode",
                tr("Do"),
                FieldKind::Choice(vec![
                    choice("backup", tr("Back up: the files stay on disk")),
                    choice("archive", tr("Archive: the files will be deleted from their original location once they are on the tapes")),
                ]),
                "backup",
            ),
            field("name", tr("Name of the folder on the tapes (empty: Backup or Archive)"), FieldKind::Text, ""),
            field("dated", tr("Append the date and time"), FieldKind::Check, "1"),
            field("what", tr("Options"), FieldKind::Choice(vec![choice("all", tr("All files")), choice("archive", tr("Only files with the Archive attribute"))]), "all"),
            field("clear", tr("Clear the Archive attribute of the files backed up"), FieldKind::Check, "1"),
            field("verify", tr("Check the data right after it is written: each tape's files are read back and compared with the files on disk"), FieldKind::Check, ""),
            field("retention", tr("Keep the data on the tapes for days (0: as each tape's settings say)"), FieldKind::Text, "0"),
            note(tr(backupwin::RETENTION_TEXT)),
            field(
                "delete",
                tr("Delete"),
                FieldKind::Choice(vec![
                    choice(backupwin::DeleteMode::AutoChecked.key(), tr("Delete without asking, once the data is checked")),
                    choice(backupwin::DeleteMode::Ask.key(), tr("Ask before deleting, once everything is written and checked")),
                ]),
                backupwin::DeleteMode::Ask.key(),
            ),
            note(tr("Deleted for good, not moved to the Recycle Bin, and so are the folders left empty. A file that wasn't read back the same, or changed meanwhile, stays.")),
            note(tr("Files and folders")),
            field("source_items", String::new(), FieldKind::Hidden, &sal_plugin_api::ui::encode(&names)),
        ];
        for (i, p) in setup.items.iter().enumerate() {
            fields.push(field(&format!("pick:{i}"), p.display().to_string(), FieldKind::Check, "1"));
        }
        fields.push(field("folder", tr("Browse…"), FieldKind::Folder, ""));
        fields.push(note(tr("Tapes to use, filled in barcode order:")));
        if let Some(n) = &setup.tapes_note {
            fields.push(note(n.clone()));
        }
        for t in &setup.tapes {
            // no colors in a form: said in words
            let label = if t.sure { format!("{}  ·  {}", t.label, tr("checked since the rescan")) } else { t.label.clone() };
            fields.push(field(&format!("tape:{}", t.barcode), label, FieldKind::Check, if t.ticked { "1" } else { "" }));
        }
        if setup.tapes.iter().any(|t| t.format) {
            fields.push(note(tr("A ticked tape that isn't formatted is formatted when its turn comes, which erases what is on it. One found to hold LTFS files is left alone.")));
            fields.push(field("confirm", trf("To format the ticked tapes that aren't: type {word}", &[("word", &ERASE)]), FieldKind::Text, ""));
        }
        fields.push(note(tr(POOL_TEXT)));
        Reply::Form(Form { title: tr("Back up or archive"), ok: tr("Start"), command: "backup_do".into(), fields })
    }

    /// The form's answer.
    fn cmd_backup(&self, values: &Values) -> io::Result<Reply> {
        let on = |k: &str| values.get(k).is_some_and(|v| !v.is_empty());
        let choice = backupwin::Choice {
            archive: values.get("mode").is_some_and(|m| m == "archive"),
            archive_only: values.get("what").is_some_and(|w| w == "archive"),
            clear: on("clear"),
            verify: on("verify"),
            delete: backupwin::DeleteMode::from_key(values.get("delete").map(String::as_str).unwrap_or("")),
            name: values.get("name").cloned().unwrap_or_default(),
            // not in the answer: on, as the form starts
            dated: values.get("dated").is_none_or(|v| !v.is_empty()),
            retention_days: backupwin::retention_days(values.get("retention").map(String::as_str).unwrap_or("")).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?,
            items: form_items(values),
            tapes: values.iter().filter(|(k, v)| k.starts_with("tape:") && !v.is_empty()).map(|(k, _)| k[5..].to_uppercase()).collect(),
            format: values.get("confirm").is_some_and(|c| c.trim().eq_ignore_ascii_case(ERASE)),
        };
        self.run_backup(choice)
    }

    /// Back up or archive what was chosen: a folder alone whole (its content
    /// in "Backup <date> <time>\<folder>"), else the items, in
    /// "Backup <date> <time>\<their folder>" (from several folders: in the
    /// dated folder). It ends with its report.
    fn run_backup(&self, c: backupwin::Choice) -> io::Result<Reply> {
        if c.items.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, tr("Choose the files and folders to back up.")));
        }
        for p in &c.items {
            let text = p.to_string_lossy();
            if text.chars().any(char::is_control) || is_ours(p) || !p.exists() {
                let shown: String = text.chars().filter(|c| !c.is_control()).take(200).collect();
                return Err(io::Error::new(io::ErrorKind::InvalidInput, trf("\"{path}\" isn't a file or folder on disk.", &[("path", &shown)])));
            }
        }
        if let Some(bad) = c.tapes.iter().find(|b| !barcode_ok(b)) {
            return Err(bad_barcode(bad));
        }
        if !c.format {
            let a = self.archive();
            let cat = a.catalog.lock().unwrap();
            let blank = |b: &String| cat.tape(b).ok().flatten().is_some_and(|t| t.in_library() && !t.is_ltfs());
            if c.tapes.iter().any(blank) {
                return Ok(Reply::Message(trf("The backup didn't start: {error}", &[("error", &backupwin::not_confirmed())])));
            }
        }
        let opts = {
            let s = self.settings.lock().unwrap();
            c.options(InterimIndex::from_key(&s.backup_index), s.read_ahead_mb() << 20)
        };
        // the folder on the tapes: the name (Backup or Archive), dated
        let top = backupwin::folder_name(&c.name, c.archive).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let top = if c.dated { lto_archive::dated(&top) } else { top };
        let set = backupwin::target(&top, &c.items);
        let whole = (c.items.len() == 1 && c.items[0].is_dir()).then(|| c.items[0].clone());
        let ui = self.command_ui();
        // the job ends with its report, whatever happened; one that couldn't
        // start says why the same way
        let r = match &whole {
            Some(d) => self.archive().backup(d, &set, &c.tapes, opts, &ui),
            None => self.archive().backup_items(&c.items, &set, &c.tapes, opts, &ui),
        };
        match r {
            Ok(r) => {
                // a summary that fits the screen, green or red, with the full
                // report to save; a message where the window can't be shown
                let report = report::backup(&r, opts, &c.items);
                let look = self.look.lock().unwrap().clone();
                if report::show(&self.asks, look, report.clone()) {
                    Ok(Reply::Done)
                } else {
                    Ok(Reply::Message(report.short()))
                }
            }
            Err(e) => Ok(Reply::Message(trf("The backup didn't start: {error}", &[("error", &io_err(e).to_string())]))),
        }
    }

    /// The tapes to check: those in the libraries and drives with an LTFS
    /// volume (those selected in the panel ticked), and a barcode for another.
    fn cmd_verify_form(&self, values: &Values) -> io::Result<Reply> {
        let chosen = chosen_tapes(values);
        let mut fields = vec![note(tr("Every file of the ticked tapes is read, to find what can't be. Nothing is written, and the data read is thrown away; a full tape takes hours. A tape read without a fault is no longer noted as damaged."))];
        let a = self.archive();
        match a.inventory(false) {
            Ok(_) => {
                let tapes = a.catalog.lock().unwrap().tapes().map_err(|e| io::Error::other(e.to_string()))?;
                let usable: Vec<&Tape> = tapes.iter().filter(|t| t.in_library() && t.is_ltfs() && !is_cleaning(&t.barcode)).collect();
                if usable.is_empty() {
                    fields.push(note(tr("No LTFS tape is in a library or drive now.")));
                }
                for t in usable {
                    let ticked = if chosen.contains(&t.barcode.to_uppercase()) { "1" } else { "" };
                    fields.push(field(&format!("tape:{}", t.barcode), tape_label(t), FieldKind::Check, ticked));
                }
            }
            Err(e) => fields.push(note(io_err(e).to_string())),
        }
        let listed = |b: &String| fields.iter().any(|f| f.id == format!("tape:{b}"));
        let other = chosen.iter().find(|b| !listed(b)).cloned().unwrap_or_default();
        fields.push(field("barcode", tr("Another tape (barcode)"), FieldKind::Text, &other));
        Ok(Reply::Form(Form { title: tr("Check tapes"), ok: tr("Check"), command: "verify_do".into(), fields }))
    }

    fn cmd_verify(&self, values: &Values) -> io::Result<Reply> {
        let mut list: Vec<String> = values.iter().filter(|(k, v)| k.starts_with("tape:") && !v.is_empty()).map(|(k, _)| k[5..].to_uppercase()).collect();
        if let Some(bad) = list.iter().find(|b| !barcode_ok(b)) {
            return Err(bad_barcode(bad));
        }
        let typed = typed_barcode(values, "barcode")?;
        if !typed.is_empty() && !list.contains(&typed) {
            list.push(typed);
        }
        list.sort();
        if list.is_empty() {
            return Ok(Reply::Message(tr("Nothing was done: no tape was ticked or typed.")));
        }
        let ui = self.command_ui();
        let reports = self.archive().verify(&list, &ui).map_err(io_err)?;
        Ok(Reply::Message(verify_report(&reports)))
    }

    fn cmd_format(&self, values: &Values) -> io::Result<Reply> {
        // the tapes ticked, and the one typed
        let mut list: Vec<String> = values.iter().filter(|(k, v)| k.starts_with("tape:") && !v.is_empty()).map(|(k, _)| k[5..].to_uppercase()).collect();
        if let Some(bad) = list.iter().find(|b| !barcode_ok(b)) {
            return Err(bad_barcode(bad));
        }
        let typed = typed_barcode(values, "barcode")?;
        if !typed.is_empty() && !list.contains(&typed) {
            list.push(typed);
        }
        list.sort();
        if list.is_empty() {
            return Ok(Reply::Message(tr("Nothing was done: no tape was ticked or typed.")));
        }
        // ERASE, or for one tape its barcode again
        let confirm = values.get("confirm").map(|b| b.trim().to_uppercase()).unwrap_or_default();
        if confirm != ERASE && !(list.len() == 1 && confirm == list[0]) {
            return Ok(Reply::Message(trf("Nothing was done: type {word} to confirm.", &[("word", &ERASE)])));
        }
        // the name goes into the tape's index (XML), which can't hold control characters
        let name = values.get("name").map(|n| n.trim()).unwrap_or("");
        if name.chars().any(char::is_control) || name.chars().count() > 256 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, tr("A volume name can have at most 256 characters, without line breaks or other control characters.")));
        }
        // no name: each tape is named by its barcode
        let name_of = |barcode: &str| if name.is_empty() { barcode.to_owned() } else { name.to_owned() };
        let ui = self.command_ui();
        if let [barcode] = &list[..] {
            let ix = self.archive().format(barcode, &name_of(barcode), &ui).map_err(io_err)?;
            return Ok(Reply::Message(trf("Tape {barcode} is now an empty LTFS volume ({uuid}).", &[("barcode", barcode), ("uuid", &ix.volume_uuid)])));
        }
        let (total, mut lines) = (list.len(), Vec::new());
        for (n, b) in list.iter().enumerate() {
            if ui.cancelled() {
                lines.push(trf("Cancelled: {n} tapes weren't formatted.", &[("n", &(total - n))]));
                break;
            }
            self.say(trf("tape {n} of {total}: {barcode}", &[("n", &(n + 1)), ("total", &total), ("barcode", b)]));
            lines.push(match self.archive().format(b, &name_of(b), &ui) {
                Ok(_) => trf("{barcode}: an empty LTFS volume", &[("barcode", b)]),
                Err(e) => format!("{b}: {}", io_err(e)),
            });
        }
        Ok(Reply::Message(lines.join("\n")))
    }

    fn one_tape_form(&self, values: &Values, title: String, ok: String, command: &str, extra: Vec<Field>) -> Reply {
        let chosen = chosen_tapes(values);
        let mut fields = vec![field("barcode", tr("Barcode"), FieldKind::Text, chosen.first().map(String::as_str).unwrap_or(""))];
        fields.extend(extra);
        Reply::Form(Form { title, ok, command: command.into(), fields })
    }

    fn cmd_eject(&self, values: &Values) -> io::Result<Reply> {
        let b = typed_barcode(values, "barcode")?;
        let a = self.archive();
        let site = a.inventory(false).map_err(io_err)?;
        let ui = self.command_ui();
        let out = site.eject(&b, &|| ui.cancelled()).map_err(|e| match e {
            lto_scsi::library::LoadError::Cancelled => io_err(lto_archive::Error::Cancelled),
            lto_scsi::library::LoadError::NoRoom { tape, drive } => io_err(lto_archive::Error::NoRoom { tape, drive }),
            lto_scsi::library::LoadError::NotInLibrary(b) => io_err(lto_archive::Error::NotInLibrary(b)),
            other => io::Error::other(other.to_string()),
        })?;
        a.inventory(false).map_err(io_err)?;
        Ok(Reply::Message(match out {
            Ejected::MailSlot(_) => trf("Tape {barcode} is in the mail slot.", &[("barcode", &b)]),
            Ejected::Drive(d) => trf("Tape {barcode} came out of drive {drive}.", &[("barcode", &b), ("drive", &d)]),
        }))
    }

    /// A tape's settings: its note, whether it takes new files, whether
    /// it may be overwritten, and its retention; filled in from the tape
    /// selected in the panel.
    fn tape_settings_form(&self, values: &Values) -> Reply {
        let chosen = chosen_tapes(values);
        let t = chosen.first().and_then(|b| self.archive().catalog.lock().unwrap().tape(b).ok().flatten()).unwrap_or_default();
        let on = |b: bool| if b { "1" } else { "" };
        let mut extra = vec![
            field("note", tr("Note (where the tape is kept)"), FieldKind::Text, &t.note),
            field("appendable", tr("Appendable: new files may be written onto it, until it is full"), FieldKind::Check, on(t.appendable)),
            field("overwritable", tr("Overwritable: what it holds may be erased (Format, or reused by a backup)"), FieldKind::Check, on(t.overwritable)),
            field(
                "retention",
                tr("Retention: days its data is kept after the tape was last written (0: none); until then it isn't erased, afterwards it is overwritable by itself"),
                FieldKind::Text,
                &t.retention_days.to_string(),
            ),
        ];
        if let Some(until) = t.retained_until().filter(|u| u.secs > Time::now().secs) {
            extra.push(note(trf("Its data is kept until {date}: until then it isn't erased, even when it is overwritable.", &[("date", &date_text(until))])));
        }
        extra.push(note(tr("A tape that isn't appendable takes nothing more: no copies or backups onto it, no deleting or renaming on it. When a backup's ticked tapes are full, it goes on with appendable tapes with room; tapes that may be erased (overwritable, or past their retention) are erased for it after you confirm.")));
        self.one_tape_form(values, tr("Tape settings"), tr("Save"), "note_do", extra)
    }

    fn cmd_note(&self, values: &Values) -> io::Result<Reply> {
        let b = typed_barcode(values, "barcode")?;
        if b.is_empty() {
            return Ok(Reply::Done);
        }
        // one line of text, as the status shows it
        let note: String = values.get("note").map(|n| n.trim()).unwrap_or("").chars().map(|c| if c.is_control() { ' ' } else { c }).take(1000).collect();
        let on = |k: &str| values.get(k).is_some_and(|v| !v.is_empty());
        let days = values.get("retention").map(|d| d.trim()).filter(|d| !d.is_empty()).unwrap_or("0");
        let retention_days = match days.parse::<u32>() {
            Ok(d) if d <= lto_catalog::MAX_RETENTION_DAYS => d,
            _ => {
                let shown: String = days.chars().filter(|c| !c.is_control()).take(40).collect();
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    trf("\"{days}\" isn't a retention: a whole number of days, 0 to {max}.", &[("days", &shown), ("max", &lto_catalog::MAX_RETENTION_DAYS)]),
                ));
            }
        };
        // a form without the settings (an older one): they stay as they are
        let policy = if values.contains_key("retention") { Some(Policy { appendable: on("appendable"), overwritable: on("overwritable"), retention_days }) } else { None };
        let a = self.archive();
        let cat = a.catalog.lock().unwrap();
        cat.set_note(&b, &note).map_err(|e| io::Error::other(e.to_string()))?;
        if let Some(p) = policy {
            log!("tape {b}: settings: appendable {}, overwritable {}, retention {} days", p.appendable, p.overwritable, p.retention_days);
            cat.set_policy(&b, p).map_err(|e| io::Error::other(e.to_string()))?;
        }
        Ok(Reply::Done)
    }

    fn cmd_forget(&self, values: &Values) -> io::Result<Reply> {
        let b = typed_barcode(values, "barcode")?;
        let confirm = values.get("confirm").map(|b| b.trim().to_uppercase()).unwrap_or_default();
        if b.is_empty() || b != confirm {
            return Ok(Reply::Message(tr("Nothing was done: the barcode typed again doesn't match.")));
        }
        self.archive().catalog.lock().unwrap().forget(&b).map_err(|e| io::Error::other(e.to_string()))?;
        Ok(Reply::Message(trf("Tape {barcode} is no longer in the catalog. The tape itself is unchanged.", &[("barcode", &b)])))
    }

    fn cmd_status(&self) -> io::Result<Reply> {
        let a = self.archive();
        let mut lines = Vec::new();
        a.reopen_if_idle();
        match a.inventory(false) {
            Ok(site) => {
                for lib in &site.libraries {
                    lines.push(trf("Library: {vendor} {product} ({device})", &[("vendor", &lib.identity.vendor), ("product", &lib.name), ("device", &lib.changer_name)]));
                    for (i, d) in lib.drives.iter().enumerate() {
                        let holds = d.tape().unwrap_or_else(|| tr("empty"));
                        lines.push(trf("Drive {n}: {device}, serial {serial}: {tape}", &[("n", &(i + 1)), ("device", &d.name), ("serial", &d.serial), ("tape", &holds)]));
                    }
                }
                for d in &site.standalone {
                    lines.push(trf("Standalone drive {device}, serial {serial}: {tape}", &[("device", &d.name), ("serial", &d.serial), ("tape", &holds_text(&d.holds()))]));
                }
                if site.libraries.is_empty() {
                    lines.push(tr("No tape library was found: tapes are put into the drives by hand."));
                }
                lines.extend(site.all_notes());
            }
            Err(e) => lines.push(io_err(e).to_string()),
        }
        lines.push(String::new());
        let (tapes, upgrade) = {
            let cat = a.catalog.lock().unwrap();
            let err = |e: lto_catalog::Error| io::Error::other(e.to_string());
            (cat.tapes().map_err(err)?, cat.last_upgrade().map_err(err)?)
        };
        if let Some(u) = upgrade {
            let file = self.settings.lock().unwrap().catalog_path(&self.data);
            lines.push(upgrade_text(&file, &u));
            lines.push(String::new());
        }
        for t in tapes.iter().filter(|t| !is_cleaning(&t.barcode)) {
            let place = if t.in_library() { t.location.clone() } else { tr("in no library or drive") };
            let what = if t.is_ltfs() {
                trf(
                    "{files} files, {size}, {free} free",
                    &[("files", &t.files), ("size", &size_text(t.bytes)), ("free", &t.remaining.map(size_text).unwrap_or_else(|| "?".into()))],
                )
            } else if t.imported.is_some() {
                tr("no LTFS volume")
            } else {
                tr("not imported")
            };
            let note = if t.note.is_empty() { String::new() } else { format!(" — {}", t.note) };
            let settings = settings_text(t);
            let note = if settings.is_empty() { note } else { format!("{note} — {settings}") };
            let damaged = damaged_text(t);
            let damaged = if damaged.is_empty() { damaged } else { format!(" — ⚠ {damaged}") };
            lines.push(format!("{}  ({place}): {what}{note}{damaged}", t.barcode));
        }
        Ok(Reply::Message(lines.join("\n")))
    }

    fn cmd_settings_form(&self) -> Reply {
        let s = self.settings.lock().unwrap().clone();
        let choice = |id: &str, label: String| (id.to_owned(), label);
        Reply::Form(Form {
            title: tr("Library settings"),
            ok: tr("Save"),
            command: "settings_do".into(),
            fields: vec![
                note(tr("Leave the devices empty to find every library and drive. Drives no library claims are standalone: tapes are put into them by hand. The program needs to run as administrator to reach the devices.")),
                field("changer", tr("Changers (\\\\.\\Changer0 or scsi:port:bus:target:lun, comma-separated)"), FieldKind::Text, &s.changer),
                field("drives", tr("Tape drives, in libraries and standalone (\\\\.\\Tape0, \\\\.\\Tape1)"), FieldKind::Text, &s.drives),
                field("catalog", tr("Catalog file"), FieldKind::File, &s.catalog_path(&self.data).display().to_string()),
                field(
                    "backup_index",
                    tr("During a backup, every 100 GB, write the index"),
                    FieldKind::Choice(vec![
                        choice(InterimIndex::DataPartition.key(), tr("at the end of the data only (a few seconds; as IBM LTFS does)")),
                        choice(InterimIndex::BothPartitions.key(), tr("into the index partition too (the tape moves there and back, a minute or two)")),
                    ]),
                    InterimIndex::from_key(&s.backup_index).key(),
                ),
                note(tr("At the end of each tape the index is always written into both partitions. After a failure, the newest index is at the end of the data; this plugin and IBM LTFS find it there.")),
                field("read_ahead", trf("While writing onto tapes, read ahead from disk (MB, 0 to {max}; 0: off)", &[("max", &place::MAX_READ_AHEAD_MB)]), FieldKind::Text, &s.read_ahead_mb().to_string()),
                note(tr("While the tape writes, the next files are read from disk into this buffer, so a slow disk (a network share, many small files) doesn't stop the tape. For backups, archives and copies onto a tape; it takes as much memory while they run.")),
                field("log", trf("Write a detailed log ({file})", &[("file", &place::log_file(&self.data).display())]), FieldKind::Check, if s.log_on() { "1" } else { "" }),
            ],
        })
    }

    fn cmd_settings(&self, values: &Values) -> io::Result<Reply> {
        let mut s = Settings {
            changer: values.get("changer").cloned().unwrap_or_default(),
            drives: values.get("drives").cloned().unwrap_or_default(),
            catalog: values.get("catalog").cloned().unwrap_or_default(),
            backup_index: InterimIndex::from_key(values.get("backup_index").map(String::as_str).unwrap_or("")).key().to_owned(),
            read_ahead: read_ahead_value(values.get("read_ahead").map(String::as_str).unwrap_or(""))?,
            log: if values.get("log").is_some_and(|v| !v.is_empty()) { String::new() } else { "off".into() },
        };
        if Path::new(s.catalog.trim()) == place::default_catalog(&self.data) {
            s.catalog.clear();
        }
        // never a device or a folder: SQLite writes to what it opens
        if !s.catalog.trim().is_empty() {
            let p = place::check_catalog_path(&s.catalog)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, trf("The catalog file can't be used: {reason}", &[("reason", &e)])))?;
            s.catalog = p.display().to_string();
        }
        // a line break or NUL in a device name is a mistake, never a device
        if (s.changer.clone() + &s.drives).chars().any(char::is_control) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, tr("A device name can't contain line breaks or other control characters.")));
        }
        let archive = open_archive(&self.data, &s).map_err(io::Error::other)?;
        let mut said = tr("Saved. The library is opened again when it is needed.");
        if let Some(u) = archive.catalog.lock().unwrap().upgraded() {
            said = format!("{said}\n\n{}", upgrade_text(&s.catalog_path(&self.data), u));
        }
        s.save(&place::settings_file(&self.data))?;
        apply_log(&self.data, &s);
        *self.settings.lock().unwrap() = s;
        *self.archive.lock().unwrap() = Arc::new(archive);
        Ok(Reply::Message(said))
    }
}

impl FolderPlugin for LtoCatalog {
    fn id(&self) -> &str {
        Self::ID
    }

    fn handles(&self, _name: &str) -> bool {
        false
    }

    fn can_write(&self, file: &Path) -> bool {
        is_ours(file)
    }

    fn status(&self) -> String {
        let a = self.archive();
        let tapes = a.catalog.lock().unwrap().tapes().unwrap_or_default();
        let files: u64 = tapes.iter().map(|t| t.files).sum();
        let mut s = trf("Catalog: {tapes} tapes, {files} files", &[("tapes", &tapes.iter().filter(|t| t.is_ltfs()).count()), ("files", &files)]);
        if let Some(site) = a.site_if_open() {
            s.push_str("; ");
            s.push_str(&trf("libraries: {libraries}, drives: {drives}", &[("libraries", &site.libraries.len()), ("drives", &site.drive_count())]));
        }
        s
    }

    /// The tapes the catalog is sure about (`Archive::sure_of`), green in
    /// the list of tapes.
    fn marks(&self, file: &Path, folder: &str) -> Vec<(String, ItemMark)> {
        if !is_ours(file) || !matches!(view(folder), View::Tape { inner, .. } if inner.is_empty()) {
            return Vec::new();
        }
        let a = self.archive();
        let tapes = a.catalog.lock().unwrap().tapes().unwrap_or_default();
        tapes.into_iter().filter(|t| a.sure_of(t)).map(|t| (t.barcode, ItemMark::Confirmed)).collect()
    }

    fn list(&self, file: &Path, folder: &str) -> io::Result<Index> {
        // a search's results: all at once, the program browses their folders
        if let Some(found) = self.search_of(file) {
            let items = found
                .iter()
                .enumerate()
                .map(|(i, f)| Item {
                    path: to_inner(&format!("{}\\{}", f.tape, f.path)),
                    dir: f.entry.dir,
                    size: f.entry.size,
                    modified: Some(f.entry.modified.to_system()),
                    attrs: if f.entry.dir { ATTR_DIRECTORY } else { 0 } | if f.entry.readonly { ATTR_READONLY } else { 0 },
                    index: Some(i as u32),
                })
                .collect();
            return Ok(Index { items, complete: true });
        }
        if !is_ours(file) {
            return Err(not_ours());
        }
        let a = self.archive();
        let cat = a.catalog.lock().unwrap();
        let err = |e: lto_catalog::Error| io::Error::other(e.to_string());
        // an item of a tape or a job, as a panel's
        let item = |e: lto_catalog::Entry| Item {
            path: join_inner(folder, &to_windows(&e.name)),
            dir: e.dir,
            size: e.size,
            modified: Some(e.modified.to_system()),
            attrs: if e.dir { ATTR_DIRECTORY } else { 0 } | if e.readonly { ATTR_READONLY } else { 0 },
            index: None,
        };
        let inner = match view(folder) {
            View::Root => {
                let top = |name: &str| Item { path: tr(name), dir: true, size: 0, modified: None, attrs: ATTR_DIRECTORY, index: None };
                return Ok(Index { items: vec![top(BY_TAPE), top(BY_JOB)], complete: false });
            }
            View::Job { path, .. } => {
                return match cat.job_children(&path).map_err(err)? {
                    Some(children) => Ok(Index { items: children.into_iter().map(item).collect(), complete: false }),
                    None => Err(io::Error::new(io::ErrorKind::NotFound, trf("\"{folder}\" isn't a folder.", &[("folder", &folder)]))),
                };
            }
            View::Tape { inner, .. } => inner,
        };
        if inner.is_empty() {
            let items = cat
                .tapes()
                .map_err(err)?
                .into_iter()
                .filter(|t| !is_cleaning(&t.barcode))
                .map(|t| Item {
                    path: join_inner(folder, &t.barcode),
                    dir: true,
                    size: 0,
                    modified: t.updated.map(|u| u.to_system()),
                    attrs: ATTR_DIRECTORY | if t.write_protected { ATTR_READONLY } else { 0 },
                    index: None,
                })
                .collect();
            return Ok(Index { items, complete: false });
        }
        let (barcode, path) = lto_archive::split_tape(&to_ltfs(&inner));
        match cat.children(&barcode, &path).map_err(err)? {
            Some(children) => Ok(Index { items: children.into_iter().map(item).collect(), complete: false }),
            None => {
                let msg = match cat.tape(&barcode).map_err(err)? {
                    Some(t) if path.is_empty() && t.imported.is_some() && !t.is_ltfs() => {
                        trf("Tape {barcode} isn't formatted for LTFS. Format it first: Plugins → Format a tape….", &[("barcode", &barcode)])
                    }
                    Some(t) if path.is_empty() && !t.is_ltfs() => {
                        trf("Tape {barcode} is not in the catalog yet. Import it first: Plugins → Import tapes….", &[("barcode", &barcode)])
                    }
                    _ => trf("\"{folder}\" isn't a folder.", &[("folder", &folder)]),
                };
                Err(io::Error::new(io::ErrorKind::NotFound, msg))
            }
        }
    }

    fn extract(&self, file: &Path, items: &[String], out: &Path, progress: &mut Progress) -> io::Result<()> {
        if !self.readable(file) {
            return Err(not_ours());
        }
        let _job = self.job_log("copy from tapes");
        log!("copy from tapes into \"{}\": {}", out.display(), lto_scsi::log::list(items.iter().map(|i| format!("{i:?}"))));
        let a = self.archive();
        let copies = Self::copy_out(&a, items)?;
        let total = copies.iter().map(|c| c.bytes).sum();
        let cancelled = AtomicBool::new(false);
        let done = Cell::new(0);
        let progress = RefCell::new(progress);
        let report = |d, t| (progress.borrow_mut())(d, t);
        // while a tape is fetched, the copy's Cancel is asked through its progress
        let poll = || report(done.get(), total);
        let mut sink =
            ToDisk { out: lto_archive::restore::ToFolder::new(out, lto_archive::restore::Overwrite::Replace)?, done: &done, total, progress: &report, cancelled: &cancelled };
        let r = Self::read_out(&a, &copies, &mut sink, &JobUi::polling(self, &cancelled, &poll));
        report(done.get().max(total), total.max(done.get()));
        self.show_notices();
        match &r {
            Ok(()) => log!("copy from tapes: done, {}", lto_scsi::log::bytes(done.get())),
            Err(e) => log!("copy from tapes: failed: {e}"),
        }
        r.map_err(io_err)
    }

    fn stream(&self, file: &Path, items: &[String], sink: &mut dyn Sink) -> io::Result<()> {
        if !self.readable(file) {
            return Err(not_ours());
        }
        let a = self.archive();
        let copies = Self::copy_out(&a, items)?;
        let cancelled = AtomicBool::new(false);
        let mut s = ToSink { sink, cancelled: &cancelled };
        let r = Self::read_out(&a, &copies, &mut s, &JobUi::new(self, &cancelled));
        self.show_notices();
        r.map_err(io_err)
    }

    fn add(&self, file: &Path, items: &[(PathBuf, String)], progress: &mut Progress) -> io::Result<()> {
        if !is_ours(file) {
            return Err(not_ours());
        }
        let mut by_tape: BTreeMap<String, Vec<(PathBuf, String)>> = BTreeMap::new();
        for (disk, inner) in items {
            let (b, p) = on_tape(inner, n_("Files can be copied only into a tape, not next to the tapes. Open a tape first."))?;
            by_tape.entry(b).or_default().push((disk.clone(), p));
        }
        let _job = self.job_log("copy onto tapes");
        log!("copy onto tapes: {}", lto_scsi::log::list(items.iter().map(|(d, i)| format!("\"{}\" to {i:?}", d.display()))));
        let a = self.archive();
        let cancelled = AtomicBool::new(false);
        let at = Cell::new((0, 0));
        let progress = RefCell::new(progress);
        // while a tape is fetched, the copy's Cancel is asked through its progress
        let poll = || {
            let (d, t) = at.get();
            (progress.borrow_mut())(d, t)
        };
        let ui = JobUi::polling(self, &cancelled, &poll);
        let r = by_tape.into_iter().try_for_each(|(b, list)| {
            a.write(&b, &list, &ui, &mut |d, t| {
                at.set((d, t));
                let go = (progress.borrow_mut())(d, t);
                if !go {
                    cancelled.store(true, Ordering::Relaxed);
                }
                go
            })
        });
        self.show_notices();
        match &r {
            Ok(()) => log!("copy onto tapes: done"),
            Err(e) => log!("copy onto tapes: failed: {e}"),
        }
        r.map_err(io_err)
    }

    fn delete(&self, file: &Path, items: &[String], _progress: &mut Progress) -> io::Result<()> {
        if !is_ours(file) {
            return Err(not_ours());
        }
        let mut by_tape: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for i in items {
            let (b, p) = on_tape(i, n_("Tapes can't be deleted here. To take a tape out of the catalog, use Plugins → Forget a tape…."))?;
            by_tape.entry(b).or_default().push(p);
        }
        let a = self.archive();
        let cancelled = AtomicBool::new(false);
        for (b, list) in by_tape {
            a.delete(&b, &list, &JobUi::new(self, &cancelled)).map_err(io_err)?;
        }
        Ok(())
    }

    fn rename(&self, file: &Path, old: &str, new: &str, _progress: &mut Progress) -> io::Result<()> {
        if !is_ours(file) {
            return Err(not_ours());
        }
        let no_tape = n_("Tapes can't be renamed: a tape's name is its barcode.");
        let (b1, p1) = on_tape(old, no_tape)?;
        let (b2, p2) = on_tape(new, no_tape)?;
        if b1 != b2 {
            return Err(refused(n_("Items can't be moved from one tape to another by renaming; copy them instead.")));
        }
        let cancelled = AtomicBool::new(false);
        self.archive().rename(&b1, &p1, &p2, &JobUi::new(self, &cancelled)).map_err(io_err)
    }

    fn mkdir(&self, file: &Path, inner: &str, _progress: &mut Progress) -> io::Result<()> {
        if !is_ours(file) {
            return Err(not_ours());
        }
        let (b, p) = on_tape(inner, n_("Tapes can't be made as folders. Put a tape into the library and use Plugins → Format a tape…."))?;
        let cancelled = AtomicBool::new(false);
        self.archive().mkdir(&b, &p, &JobUi::new(self, &cancelled)).map_err(io_err)
    }

    /// The empty root is the command running now: what it does, for the
    /// program's status bar.
    fn activity(&self, root: &Path) -> sal_plugin_api::Activity {
        if !root.as_os_str().is_empty() {
            return sal_plugin_api::Activity::default();
        }
        sal_plugin_api::Activity { running: self.cmd.running.load(Ordering::Relaxed), text: self.cmd.step.lock().unwrap().clone() }
    }

    /// Cancel of the running command: it stops at the next point it can
    /// (between tapes, between files; never in the middle of a format).
    fn stop(&self, root: &Path) {
        if root.as_os_str().is_empty() {
            self.cmd.cancel.store(true, Ordering::Relaxed);
            self.say(tr("cancelling…"));
        }
    }

    /// A search's results window or panel closed: they are forgotten.
    fn close(&self, root: &Path) {
        if let Some((_, a, _)) = mount_of(root) {
            self.searches.lock().unwrap().remove(&a);
        }
    }

    /// Opening the catalog and searching it run while a tape job does
    /// ([`ALONGSIDE`]).
    fn alongside(&self) -> Vec<String> {
        ALONGSIDE.iter().map(|&c| c.to_owned()).collect()
    }

    fn commands(&self) -> Vec<Command> {
        let c = |id: &str, label: String| Command { id: id.into(), label };
        vec![
            c("open", tr("Open tape catalog")),
            c("search", tr("Search the catalog…")),
            c("inventory", tr("Inventory the libraries and drives")),
            c("rescan", tr("Rescan the libraries' barcodes")),
            c("import", tr("Import tapes…")),
            c("status", tr("Library status")),
            c("format", tr("Format tapes…")),
            c("backup", tr("Back up or archive…")),
            c("verify", tr("Check tapes…")),
            c("eject", tr("Eject a tape…")),
            c("unload", tr("Unload tapes from drives")),
            c("note", tr("Tape settings…")),
            c("forget", tr("Forget a tape…")),
            c("settings", tr("Library settings…")),
        ]
    }

    /// A right-click on tapes: what is done to a tape (on the clicked or
    /// selected ones).
    fn item_commands(&self) -> Option<Vec<Command>> {
        let c = |id: &str, label: String| Command { id: id.into(), label };
        Some(vec![
            c("search", tr("Search the catalog…")),
            c("import", tr("Import tape…")),
            c("format", tr("Format tape…")),
            c("verify", tr("Check tape…")),
            c("eject", tr("Eject tape…")),
            c("note", tr("Tape settings…")),
            c("forget", tr("Forget tape…")),
        ])
    }

    fn run(&self, command: &str, input: &Values) -> io::Result<Reply> {
        // the program's look, for the windows that ask about tapes later
        if input.contains_key("theme") {
            *self.look.lock().unwrap() = input.clone();
        }
        // long commands say what they do, and can be cancelled; those run
        // alongside them leave that, and the drives' notices, to them
        let alongside = ALONGSIDE.contains(&command);
        let starting = match command {
            _ if alongside => None,
            "inventory" | "status" => Some(tr("reading the libraries' inventories…")),
            "rescan" => Some(tr("scanning the libraries' barcodes again…")),
            "import_do" => Some(tr("importing tapes…")),
            "format_do" => Some(tr("formatting…")),
            "format" | "backup" | "verify" => Some(tr("reading the libraries' inventories…")),
            "backup_do" => Some(tr("backing up…")),
            "verify_do" => Some(tr("checking tapes…")),
            "eject_do" => Some(tr("ejecting the tape…")),
            "unload" => Some(tr("putting the tapes back…")),
            "settings_do" => Some(tr("opening the catalog and the devices…")),
            _ => None,
        };
        let _running = starting.map(|what| self.begin(what));
        // a job logs into a file of its own; the main log says which
        let mut job = job_of(command, input).and_then(|j| self.job_log(j));
        log!("command {command}: {}", logged_input(input));
        let result = match command {
            "open" => Ok(Self::mount()),
            // the dialog chooses Back up or Archive: the job's log is named then
            "backup" => self.cmd_backup_form(input, &mut job),

            "inventory" => self.cmd_inventory(false),
            "rescan" => self.cmd_inventory(true),
            "import" => Ok(self.cmd_import_form(input)),
            "import_do" => self.cmd_import(input),
            "status" => self.cmd_status(),
            "format" => self.cmd_format_form(input),
            "search" => Ok(self.search_form(input)),
            "search_do" => self.cmd_search(input),
            "format_do" => self.cmd_format(input),
            "backup_do" => self.cmd_backup(input),
            "verify" => self.cmd_verify_form(input),
            "verify_do" => self.cmd_verify(input),
            "eject" => Ok(self.one_tape_form(
                input,
                tr("Eject a tape"),
                tr("Eject"),
                "eject_do",
                vec![note(tr("A library moves the tape to its mail slot; a standalone drive ejects it."))],
            )),
            "eject_do" => self.cmd_eject(input),
            "unload" => {
                let a = self.archive();
                a.site().map_err(io_err)?.unload_all().map_err(|e| io::Error::other(e.to_string()))?;
                a.inventory(false).map_err(io_err)?;
                Ok(Reply::Done)
            }
            "note" => Ok(self.tape_settings_form(input)),
            "note_do" => self.cmd_note(input),
            "forget" => Ok(self.one_tape_form(
                input,
                tr("Forget a tape"),
                tr("Forget"),
                "forget_do",
                vec![field("confirm", tr("Type the barcode again"), FieldKind::Text, ""), note(tr("The tape is taken out of the catalog; nothing on it changes."))],
            )),
            "forget_do" => self.cmd_forget(input),
            "settings" => Ok(self.cmd_settings_form()),
            "settings_do" => self.cmd_settings(input),
            other => Err(io::Error::new(io::ErrorKind::Unsupported, format!("unknown command \"{other}\""))),
        };
        // what the drives reported goes with what the command says
        let notices = if alongside { String::new() } else { self.notices_text() };
        let result = match result {
            _ if notices.is_empty() => result,
            Ok(Reply::Message(m)) => Ok(Reply::Message(format!("{m}\n\n{notices}"))),
            Ok(Reply::Done) => Ok(Reply::Message(notices)),
            Ok(other) => {
                self.warn(tr("Tape drives"), notices, String::new(), false);
                Ok(other)
            }
            Err(e) => Err(io::Error::new(e.kind(), format!("{e}\n\n{notices}"))),
        };
        match &result {
            Ok(Reply::Message(m)) => log!("command {command}: done: {m:?}"),
            Ok(_) => log!("command {command}: done"),
            Err(e) => log!("command {command}: failed ({:?}): {e}", e.kind()),
        }
        lto_scsi::log::flush_counts();
        if let Some(j) = job.take() {
            let file = j.path().to_owned();
            drop(j);
            let how = match &result {
                Ok(_) => "done".to_owned(),
                Err(e) => format!("failed: {e}"),
            };
            log!("command {command}: {how}; its log: \"{}\"", file.display());
        }
        result
    }
}

#[cfg(test)]
mod tests;
