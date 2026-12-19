//! `ltocat`: the tape library and its catalog from the command line. Made
//! for checking a library before the plugin uses it, and for work without
//! the program. Run it as administrator (SCSI pass-through needs it).

use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use ltfs::Time;
use lto_archive::{Answer, Archive, Fit, OnTape, ReadSink, TapesAnswer, Ui, WhyNot};
use lto_catalog::place::{self, Settings};
use lto_catalog::{Catalog, Tape};
use lto_scsi::library::Devices;
use lto_scsi::site::{Ejected, Holds, Places};

const HELP: &str = "ltocat - LTO tape library with an offline LTFS catalog

usage: ltocat [options] <command> [arguments]

checking the hardware (nothing is moved or written):
  devices                    tape drives and changers Windows shows
  selftest                   open the libraries, match drives, read the inventories

libraries and drives (drives no library claims are standalone: tapes go in by hand):
  inventory [--rescan]       where every tape is (--rescan: scan barcodes again, slow)
  load <barcode>             get a tape into a drive (a library's robot, or asks for it)
  unload                     tapes in library drives back to their slots, standalone drives eject
  eject <barcode>            a library's tape to its mail slot, a standalone drive's out
  insert <barcode>           move a tape from a library's mail slot into a free slot

tapes and the catalog:
  tapes                      the tapes in the catalog
  label <barcode>            the tape's LTFS label (loads it)
  import <barcode>|all       read tapes' indexes into the catalog (all: every tape in the library)
  index <barcode> [<file>]   the tape's newest index, saved as XML to <file>
  ls <barcode>[\\path]        a folder, from the catalog
  search <text>              files whose name contains <text>, on all tapes
  note <barcode> <text>      a note about a tape (where it is kept)
  tape <barcode>... [--appendable yes|no] [--overwritable yes|no] [--retention <days>]
                             a tape's settings (without options: shown). Appendable: new files
                             may be written onto it until it is full (no: nothing on it changes
                             any more). Overwritable: its files may be erased (format, or reused
                             by a backup after asking). Retention: days its data is kept after
                             the tape was last written (0: none): until then it isn't erased,
                             whatever overwritable says; once it runs out, the tape is
                             overwritable by itself. A new tape is appendable, not
                             overwritable, without retention
  forget <barcode>           take a tape out of the catalog

files:
  get <barcode>\\<path> <folder>      copy from tape to a folder
  put <file or folder> <barcode>\\<path>   copy onto a tape (into the folder <path>)
  mkdir <barcode>\\<path>
  mv <barcode>\\<path> <new path>
  rm <barcode>\\<path>
  format <barcode> [--name <volume name>]  ERASES the tape, makes it an empty LTFS volume
  verify <barcode>...        read every file of the tapes, to find what can't be read
                             (nothing is written; a tape read without a fault is no longer
                             noted as damaged)
  backup <folder> [<barcode>...] [--archive-only] [--keep-archive] [--index data|both] [--retention <days>]
                             back up a folder into \"Backup <date> <time>\\<folder>\" on the tapes
                             (in barcode order; when they are full, appendable tapes of the
                             catalog with room, a tape outside the library asked for; then blank
                             or overwritable ones, or past their retention, erased after asking;
                             then new ones asked for); --retention <days>: each tape written
                             keeps its data at least that long (a longer retention it has
                             stays), then is overwritable by itself; --archive-only: only
                             files with the Archive attribute; --keep-archive: don't clear it;
                             --index: the index written every 100 GB goes to the end of the data
                             only (data), or into the index partition too (both); default: as in
                             the plugin's Library settings, else data; --check: read each tape's
                             files back right after they are written, comparing them with the disk;
                             --read-ahead <MB>: read from disk ahead of the tape (0: off; default:
                             as in the plugin's Library settings, else 256); --name <name>: the
                             folder on the tapes instead of Backup / Archive; --no-date: without
                             the date and time
  archive <folder> [<barcode>...] [--archive-only] [--keep-archive] [--index data|both] [--retention <days>] [--keep-source]
                             as backup --check, into \"Archive <date> <time>\\<folder>\", then
                             DELETES from disk the files found the same on the tapes (after you
                             confirm; --yes: without asking), and the folders left empty;
                             --keep-source: only check them

exit status: 0 done, everything as asked (an 'only Archive' backup with nothing changed
  too); 1 failed (an error stopped it before or while it ran); 2 a wrong command line; 3 not
  complete: cancelled (also at its question, before it began), files left out, files that
  can't be read or aren't what was written, tapes that failed, files kept that were to be
  deleted, tapes not imported or checked whole

options:
  --program <folder> the RustySalamander folder (with rustysalamander.exe): use the plugin's
                     catalog and library settings, wherever the program keeps them (its folder,
                     or %APPDATA% in multi-user mode). Default: the program ltocat is
                     installed in (plugins\\ltocatalog, or next to rustysalamander.exe).
  --catalog <file>   this catalog instead
  --log <file>       write the detailed log there (default: ltocat.log in the plugin's data
                     folder, unless the log is turned off in the plugin's Library settings);
                     a job (backup, archive, verify, format, import, get, put) logs into a
                     file of its own in the folder logs next to it
  --changer <list>   changers, comma-separated: \\\\.\\Changer0 or scsi:<port>:<bus>:<target>:<lun>
                     (default: every one found)
  --drives <list>    tape drives, comma-separated: \\\\.\\Tape0,\\\\.\\Tape1 (default: all)
  --sim <file>       simulated devices instead of the hardware: the first library in <file>,
                     the rest next to it
  --sim-libraries <n>  simulated libraries (1)
  --sim-drives <n>   simulated standalone drives (0)
  --yes              don't ask before loading or unloading tapes, writing files onto a tape
                     (put), removing them from a tape's index (rm), or deleting an archive's
                     files from disk; erasing or formatting a tape, and taking a cartridge for
                     a tape by a guess, always ask for its barcode to be typed

simulation only:
  sim-move <barcode> drive<N>|mail<N>|shelf   move a tape by hand (a new one if it's nowhere)
  sim-damage <barcode> a|b [<record>]         damage a tape: that record of the partition, or
                                              the start of the partition's last index
";

struct Opts {
    /// The catalog: --catalog, or the plugin's (--program); none when
    /// neither is known.
    catalog: Option<PathBuf>,
    changers: Vec<String>,
    drives: Vec<String>,
    sim: Option<PathBuf>,
    sim_libraries: usize,
    sim_drives: usize,
    yes: bool,
    rescan: bool,
    appendable: Option<bool>,
    overwritable: Option<bool>,
    retention: Option<u32>,
    name: String,
    archive_only: bool,
    keep_archive: bool,
    check: bool,
    keep_source: bool,
    no_date: bool,
    overwrite: bool,
    interim_index: Option<lto_archive::InterimIndex>,
    read_ahead_mb: Option<u64>,
    log: Option<PathBuf>,
    args: Vec<String>,
}

/// `yes` or `no` (also on/off, true/false, 1/0).
fn yes_no(what: &str, v: &str) -> Result<bool, String> {
    match v.to_ascii_lowercase().as_str() {
        "yes" | "y" | "on" | "true" | "1" => Ok(true),
        "no" | "n" | "off" | "false" | "0" => Ok(false),
        _ => Err(format!("{what} is yes or no, not {v}")),
    }
}

/// What a tape's settings say, when they aren't a new tape's (appendable,
/// not overwritable, no retention): empty then.
fn settings_text(t: &Tape) -> String {
    let mut out = Vec::new();
    if !t.appendable {
        out.push("not appendable".to_owned());
    }
    if t.overwritable {
        out.push("overwritable".to_owned());
    }
    if t.retention_days > 0 {
        let until = match t.retained_until() {
            Some(u) if u.secs > Time::now().secs => format!(": kept until {}", &u.format()[..10]),
            Some(_) => ": run out, so overwritable".to_owned(),
            None => String::new(),
        };
        out.push(format!("retention {} days{until}", t.retention_days));
    }
    out.join(", ")
}

/// A comma- or semicolon-separated list.
fn list(s: &str) -> Vec<String> {
    s.split([',', ';']).map(|d| d.trim().to_owned()).filter(|d| !d.is_empty()).collect()
}

fn parse() -> Result<Opts, String> {
    let mut o = Opts {
        catalog: None,
        changers: Vec::new(),
        drives: Vec::new(),
        sim: None,
        sim_libraries: 1,
        sim_drives: 0,
        yes: false,
        rescan: false,
        appendable: None,
        overwritable: None,
        retention: None,
        name: String::new(),
        archive_only: false,
        keep_archive: false,
        check: false,
        keep_source: false,
        no_date: false,
        overwrite: false,
        interim_index: None,
        read_ahead_mb: None,
        log: None,
        args: Vec::new(),
    };
    let mut program: Option<PathBuf> = None;
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        let mut val = |what: &str| it.next().ok_or_else(|| format!("{what} needs a value"));
        match a.as_str() {
            "--catalog" => o.catalog = Some(place::check_catalog_path(&val("--catalog")?).map_err(|e| format!("--catalog: {e}"))?),
            "--program" => program = Some(PathBuf::from(val("--program")?)),
            "--changer" => o.changers = list(&val("--changer")?),
            "--drives" => o.drives = list(&val("--drives")?),
            "--sim" => o.sim = Some(PathBuf::from(val("--sim")?)),
            "--sim-libraries" => o.sim_libraries = val("--sim-libraries")?.parse().map_err(|_| "--sim-libraries needs a number")?,
            "--sim-drives" => o.sim_drives = val("--sim-drives")?.parse().map_err(|_| "--sim-drives needs a number")?,
            "--name" => o.name = val("--name")?,
            "--yes" | "-y" => o.yes = true,
            "--rescan" => o.rescan = true,
            "--appendable" => o.appendable = Some(yes_no("--appendable", &val("--appendable")?)?),
            "--overwritable" => o.overwritable = Some(yes_no("--overwritable", &val("--overwritable")?)?),
            "--retention" => {
                let d: u32 = val("--retention")?.parse().map_err(|_| "--retention needs a number of days")?;
                if d > lto_catalog::MAX_RETENTION_DAYS {
                    return Err(format!("--retention is at most {} days", lto_catalog::MAX_RETENTION_DAYS));
                }
                o.retention = Some(d);
            }
            "--archive-only" => o.archive_only = true,
            "--keep-archive" => o.keep_archive = true,
            "--check" => o.check = true,
            "--keep-source" => o.keep_source = true,
            "--no-date" => o.no_date = true,
            "--overwrite" => o.overwrite = true,
            "--log" => o.log = Some(PathBuf::from(val("--log")?)),
            "--read-ahead" => {
                let n: u64 = val("--read-ahead")?.parse().map_err(|_| "--read-ahead needs a number of MB")?;
                if n > place::MAX_READ_AHEAD_MB {
                    return Err(format!("--read-ahead is at most {} MB", place::MAX_READ_AHEAD_MB));
                }
                o.read_ahead_mb = Some(n);
            }
            "--index" => {
                o.interim_index = Some(match val("--index")?.to_ascii_lowercase().as_str() {
                    "data" => lto_archive::InterimIndex::DataPartition,
                    "both" => lto_archive::InterimIndex::BothPartitions,
                    v => return Err(format!("--index is data or both, not {v}")),
                })
            }
            "-h" | "--help" | "help" => {
                print!("{HELP}");
                std::process::exit(0);
            }
            _ if a.starts_with("--") => return Err(format!("unknown option {a}")),
            _ => o.args.push(a),
        }
    }
    if o.args.is_empty() {
        print!("{HELP}");
        std::process::exit(0);
    }
    // the plugin's catalog and library settings, from RustySalamander's folder
    let own = std::env::current_exe().ok().and_then(|e| e.parent().and_then(place::program_of_ltocat));
    if let Some(dir) = program.or(own) {
        if !place::is_program_dir(&dir) {
            return Err(format!("{} has no {}", dir.display(), place::PROGRAM_EXE));
        }
        let data = place::data_dir_of_program(&dir);
        let s = Settings::load(&place::settings_file(&data));
        o.catalog.get_or_insert_with(|| s.catalog_path(&data));
        if o.changers.is_empty() {
            o.changers = list(&s.changer);
        }
        if o.drives.is_empty() {
            o.drives = list(&s.drives);
        }
        o.interim_index.get_or_insert(lto_archive::InterimIndex::from_key(&s.backup_index));
        o.read_ahead_mb.get_or_insert(s.read_ahead_mb());
        if s.log_on() && o.log.is_none() {
            o.log = Some(place::ltocat_log_file(&data));
        }
    }
    Ok(o)
}

impl Opts {
    /// The catalog file (its folder made if new), or why there is none.
    fn catalog(&self) -> Result<&Path, String> {
        let file = self.catalog.as_deref().ok_or_else(|| "which catalog? Give --program <RustySalamander folder> or --catalog <file>".to_owned())?;
        if let Some(dir) = file.parent() {
            fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        Ok(file)
    }
}

fn sim(o: &Opts) -> io::Result<Option<lto_sim::SimSite>> {
    o.sim.as_ref().map(|f| lto_sim::SimSite::persistent(f, o.sim_libraries, o.sim_drives)).transpose()
}

fn devices(o: &Opts) -> io::Result<Box<dyn Devices>> {
    if let Some(site) = sim(o)? {
        return Ok(Box::new(site));
    }
    #[cfg(windows)]
    {
        Ok(Box::new(lto_scsi::windows::WindowsDevices { changers: o.changers.clone(), drives: o.drives.clone() }))
    }
    #[cfg(not(windows))]
    {
        Err(io::Error::other("only Windows has the hardware support; use --sim"))
    }
}

/// The catalog; says when it was upgraded.
fn catalog(o: &Opts) -> Result<Catalog, String> {
    let file = o.catalog()?;
    let cat = Catalog::open(file).map_err(|e| format!("the catalog {}: {e}", file.display()))?;
    if let Some(u) = cat.upgraded() {
        lto_scsi::log!("the catalog was upgraded from schema {} to {}; a copy from before: {}", u.from, u.to, u.copy);
        // not on stdout: scripts read that
        eprintln!("The catalog was upgraded from schema {} to {}. A copy from before: {}", u.from, u.to, file.with_file_name(&u.copy).display());
    }
    Ok(cat)
}

fn archive(o: &Opts) -> Result<Archive, String> {
    let cat = catalog(o)?;
    let a = Archive::new(devices(o).map_err(|e| e.to_string())?, cat, &ltfs::creator());
    a.set_read_ahead(o.read_ahead_mb.unwrap_or(place::DEFAULT_READ_AHEAD_MB) << 20);
    Ok(a)
}

fn ask(question: &str) -> String {
    print!("{question} ");
    let _ = io::stdout().flush();
    let mut s = String::new();
    // no more input (a closed or redirected stdin): the answer is "q", never
    // an endless Retry
    match io::stdin().lock().read_line(&mut s) {
        Ok(0) | Err(_) => {
            println!();
            "q".into()
        }
        Ok(_) => s.trim().to_owned(),
    }
}

fn confirm(o: &Opts, what: &str) -> bool {
    o.yes || ask(&format!("{what} Continue? [y/N]")).eq_ignore_ascii_case("y")
}

/// Have ERASE typed before the tapes `tapes` are formatted for a backup.
fn confirm_erase(tapes: &str) -> bool {
    ask(&format!("To be formatted when their turn comes, which ERASES what is on them (one found to hold LTFS files is left alone): {tapes}. Type ERASE to confirm:"))
        .eq_ignore_ascii_case("ERASE")
}

struct Console;

/// What a standalone drive holds, for people.
fn holds(h: &Holds) -> String {
    match h {
        Holds::Empty => "nothing".into(),
        Holds::Tape(b) => b.clone(),
        Holds::Unknown => "a tape that can't be identified".into(),
    }
}

/// Why a tape can't be used for a backup whose tapes are full.
fn why_not(w: WhyNot) -> &'static str {
    match w {
        WhyNot::HasFiles => "it holds files that may not be erased",
        WhyNot::Full => "it is full",
        WhyNot::SameFolder => "it already holds this backup's folder, from another backup",
        WhyNot::NotAppendable => "it is set not to take new files (not appendable)",
        WhyNot::WriteProtected => "it is write-protected",
        WhyNot::Damaged => "it is damaged",
        WhyNot::Duplicate => "more than one cartridge carries its barcode",
        WhyNot::Failed => "it failed in this backup",
        WhyNot::Gone => "it is in no library or drive",
        WhyNot::NotConfirmed => "formatting it wasn't confirmed",
    }
}

impl Ui for Console {
    fn step(&self, step: lto_archive::Step) {
        use lto_archive::Step as S;
        let text = match step {
            S::Devices => "looking for tape libraries and drives".to_owned(),
            S::Loading(b) => format!("{b}: getting it into a drive"),
            S::Settling(b) => format!("{b}: waiting for the library to read its mail slot"),
            S::Mounting(b, d) => format!("{b} is in {d}: reading its LTFS volume"),
            S::Formatting(b) => format!("{b}: formatting (a few minutes)"),
            S::Reading(b, p) => format!("{b}: reading {p}"),
            S::Writing(b, p) => format!("{b}: writing {p}"),
            S::WritingIndex(b) => format!("{b}: writing its index"),
            S::Rescanning => "scanning the libraries' barcodes again".to_owned(),
            S::Backup { tape, files, bytes, speed } => format!(
                "{tape}: backing up, {} of {} files, {} of {}{}",
                files.0,
                files.1,
                size(bytes.0),
                size(bytes.1),
                speed.map(|s| format!(", average {}/s", size(s))).unwrap_or_default()
            ),
            S::NewTape => "waiting for you to choose new tapes".to_owned(),
            S::Deleting { files } => format!("deleting the files found the same on the tapes, {} of {}", files.0, files.1),
            S::Verifying { tape, files, bytes, speed } => format!(
                "{tape}: checking, {} of {} files, {} of {}{}",
                files.0,
                files.1,
                size(bytes.0),
                size(bytes.1),
                speed.map(|s| format!(", average {}/s", size(s))).unwrap_or_default()
            ),
        };
        eprintln!("... {text}");
    }
    fn missing_tape(&self, barcode: &str, tape: Option<&Tape>, skip: bool, places: &Places) -> Answer {
        let note = tape.map(|t| t.note.as_str()).filter(|n| !n.is_empty()).map(|n| format!(" ({n})")).unwrap_or_default();
        if let Some((d, h)) = &places.ejected {
            println!("{d} ejected {} to make room.", holds(h));
        }
        for (d, h) in places.drives.iter().filter(|(_, h)| *h != Holds::Empty) {
            println!("{d} holds {}.", holds(h));
        }
        let mut wher = Vec::new();
        if !places.libraries.is_empty() {
            wher.push(format!("into the mail slot of {}", places.libraries.join(" or ")));
        }
        if !places.drives.is_empty() {
            wher.push(format!("into drive {}", places.drives.iter().map(|(d, _)| d.as_str()).collect::<Vec<_>>().join(" or ")));
        }
        let a = ask(&format!(
            "Tape {barcode}{note} is in no library or drive. Put it {}, then press Enter{} (q to cancel):",
            wher.join(", or "),
            if skip { ", s to skip it" } else { "" }
        ));
        match a.to_lowercase().as_str() {
            "q" => Answer::Cancel,
            "s" if skip => Answer::Skip,
            _ => Answer::Retry,
        }
    }
    fn new_tapes(&self, question: &lto_archive::NewTapes) -> TapesAnswer {
        for (b, w) in question.refused {
            println!("Tape {b} wasn't used: {}.", why_not(*w));
        }
        let mut rescan = false;
        loop {
            let offers = match (question.look)(rescan) {
                Ok(o) => o,
                Err(lto_archive::Error::Cancelled) => return TapesAnswer::Stop,
                Err(e) => {
                    println!("The libraries and drives can't be read: {e}");
                    lto_archive::Offers::default()
                }
            };
            println!("The tapes are full; {} is still to back up. Tapes in the libraries and drives:", size(question.left));
            for o in &offers.tapes {
                let fit = match o.fit {
                    Fit::Ready => format!("can be used, {} free", o.tape.remaining.map(size).unwrap_or_else(|| "?".into())),
                    Fit::Unformatted => "not formatted, or never read: would be formatted".into(),
                    Fit::No(w) => format!("can't be used: {}", why_not(w)),
                };
                println!("  {}  {}  {fit}", o.tape.barcode, o.tape.location);
            }
            if offers.busy {
                println!("  (a library is still reading its tapes: more may show up)");
            }
            let a = ask("Barcodes of the tapes to go on with; Enter to look again (after putting tapes in), r to have the libraries scan again, q to stop:");
            rescan = a.eq_ignore_ascii_case("r");
            if a.eq_ignore_ascii_case("q") {
                return TapesAnswer::Stop;
            }
            let tapes: Vec<String> = a.split([' ', ',', ';']).filter(|b| !b.is_empty()).map(str::to_uppercase).collect();
            if rescan || tapes.is_empty() {
                continue;
            }
            let fit = |b: &String| offers.tapes.iter().find(|o| o.tape.barcode.eq_ignore_ascii_case(b)).map_or(Fit::No(WhyNot::Gone), |o| o.fit);
            if let Some((b, w)) = tapes.iter().find_map(|b| if let Fit::No(w) = fit(b) { Some((b, w)) } else { None }) {
                println!("Tape {b} can't be used: {}.", why_not(w));
                continue;
            }
            let blank: Vec<&str> = tapes.iter().filter(|b| fit(b) == Fit::Unformatted).map(String::as_str).collect();
            let format = !blank.is_empty();
            if format && !confirm_erase(&blank.join(", ")) {
                println!("Not confirmed.");
                continue;
            }
            return TapesAnswer::Use { tapes, format };
        }
    }
    fn index_damaged(&self, w: &lto_archive::IndexWarning) {
        println!("WARNING: part of tape {} can't be read:", w.barcode);
        for d in &w.damage {
            println!("  the {} in partition {}: {}", if d.label { "label" } else { "index" }, d.partition, d.error);
        }
        println!(
            "  Its index is read from the other copy, in partition {} (generation {}, written {}); the tape is used read-only.",
            w.partition,
            w.generation,
            w.written.format()
        );
        if let Some(g) = w.catalog_generation {
            println!("  The catalog lists generation {g}: files written after generation {} can't be read from the tape.", w.generation);
        }
        println!("  Copy its files onto another tape and stop using it (ltocat verify finds the files that can't be read).");
    }
    fn tape_failed(&self, barcode: &str, error: &str, left: u64) -> Answer {
        println!("Tape {barcode} failed: {error}");
        let a = ask(&format!("{} is still to back up. Go on with another tape? [Y/n]", size(left)));
        if a.eq_ignore_ascii_case("n") || a.eq_ignore_ascii_case("q") {
            Answer::Cancel
        } else {
            Answer::Retry
        }
    }
    fn confirm_overwrite(&self, t: &Tape) -> Answer {
        println!("The tapes are full. Tape {} holds {} files ({}), and its settings let it be overwritten.", t.barcode, t.files, size(t.bytes));
        let a = ask("Type its barcode to ERASE it and use it for this backup, s for another tape, q to stop:");
        if a.eq_ignore_ascii_case(&t.barcode) {
            Answer::Retry
        } else if a.eq_ignore_ascii_case("q") {
            Answer::Cancel
        } else {
            Answer::Skip
        }
    }
    fn confirm_start_over(&self, t: &Tape, found: &OnTape) -> bool {
        match found {
            OnTape::Nothing => println!("Tape {} isn't formatted for LTFS, but the catalog still lists {} files ({}) on it.", t.barcode, t.files, size(t.bytes)),
            OnTape::Volume { uuid, belongs_to: Some(o) } => {
                println!("The cartridge loaded as {} says it is {}, but it holds the volume {uuid}, which the catalog has under tape {o}.", t.barcode, t.barcode)
            }
            OnTape::Volume { uuid, belongs_to: None } => {
                println!("Tape {} holds the volume {uuid}, but the catalog has another one for it ({} files, {}).", t.barcode, t.files, size(t.bytes))
            }
        }
        println!("If the tape was erased or formatted again (by something else, or by a version of this plugin before 0.3.5), the catalog's listing and settings of it (and of the other tape) can be cleared, and the volume on it read in.");
        let yes = ask(&format!("Type {} to clear them, anything else to keep them:", t.barcode)).eq_ignore_ascii_case(&t.barcode);
        lto_scsi::log!("asked whether to clear the listing of {}: {}", t.barcode, if yes { "clear" } else { "keep" });
        yes
    }
    fn confirm_identity(&self, barcode: &str, drive: &str, serial: &str) -> bool {
        println!("The cartridge in drive {drive} holds no barcode in its memory; its LTFS label's serial {serial} only begins the barcode {barcode}.");
        ask(&format!("Type {barcode} if it is that tape (the barcode is then written into its memory), anything else to leave it:")).eq_ignore_ascii_case(barcode)
    }
    fn confirm_format_unidentified(&self, barcode: &str, drive: &str, why: &str) -> bool {
        println!("The cartridge in drive {drive} can't be shown to be tape {barcode}: {why}.");
        ask(&format!("Type {barcode} again to format the cartridge in {drive} as {barcode} (ERASES it), anything else to leave it:")).eq_ignore_ascii_case(barcode)
    }
}

/// What the drives reported during the job (TapeAlert).
fn print_notices(a: &Archive) {
    for n in a.take_notices() {
        if let Some(al) = lto_scsi::tapealert::describe(n.flag) {
            println!("{} (tape {}) reported TapeAlert {}: {}", n.drive, n.barcode, n.flag, al.text);
        }
    }
}

fn size(b: u64) -> String {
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

/// Writes files read from tape under a folder ([`lto_archive::restore`]):
/// each file whole or not at all, never through a link or a junction.
struct ToFolder {
    out: lto_archive::restore::ToFolder,
    done: u64,
    started: Instant,
}

impl ReadSink for ToFolder {
    fn dir(&mut self, path: &str, _: Time) -> io::Result<()> {
        self.out.make_dir(path).map(|_| ())
    }
    fn begin(&mut self, path: &str, len: u64, modified: Time) -> io::Result<bool> {
        println!("  {path} ({})", size(len));
        self.out.begin_file(path, len, modified)?;
        Ok(true)
    }
    fn write(&mut self, data: &[u8]) -> io::Result<bool> {
        self.out.write_data(data)?;
        self.done += data.len() as u64;
        Ok(true)
    }
    fn end(&mut self) -> io::Result<()> {
        self.out.finish().map(|_| ())
    }
}

fn need(o: &Opts, n: usize, usage: &str) -> Result<(), String> {
    if o.args.len() < n + 1 {
        return Err(format!("usage: ltocat {usage}"));
    }
    Ok(())
}

fn print_tapes(tapes: &[Tape]) {
    println!("{:<10} {:<12} {:>8} {:>10} {:>10} {:>5}  {}", "barcode", "where", "files", "data", "free", "gen", "name / note");
    for t in tapes {
        let free = t.remaining.map(size).unwrap_or_default();
        let wh = if t.location.is_empty() { "outside".to_string() } else { t.location.clone() };
        let kind = if t.is_ltfs() {
            t.name.clone()
        } else if t.imported.is_some() {
            "(no LTFS)".into()
        } else {
            "(not imported)".into()
        };
        let note = if t.note.is_empty() { String::new() } else { format!(" / {}", t.note) };
        println!("{:<10} {:<12} {:>8} {:>10} {:>10} {:>5}  {kind}{note}", t.barcode, wh, t.files, size(t.bytes), free, t.generation);
        let settings = settings_text(t);
        if !settings.is_empty() {
            println!("           {settings}");
        }
        if !t.condition.is_empty() {
            let when = t.condition_time.map(|c| format!(" (noted {})", &c.format()[..10])).unwrap_or_default();
            println!("           DAMAGED{when}: {}", t.condition.iter().map(|c| c.text()).collect::<Vec<_>>().join("; "));
        }
    }
}

/// Exit statuses, for scripts.
const EXIT_FAILED: i32 = 1;
const EXIT_USAGE: i32 = 2;
const EXIT_INCOMPLETE: i32 = 3;

/// Why the job that ran isn't complete (cancelled, files left out or not
/// what was written, tapes that failed…): exit status 3.
static INCOMPLETE: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn incomplete(why: impl Into<String>) {
    INCOMPLETE.lock().unwrap().push(why.into());
}

/// What made a backup or archive incomplete, if anything.
fn backup_incomplete(r: &lto_archive::BackupReport) -> Vec<String> {
    let mut why = Vec::new();
    let mut note = |n: usize, what: &str| {
        if n > 0 {
            why.push(format!("{n} {what}"));
        }
    };
    note(r.cancelled as usize, "cancelled");
    note(r.error.is_some() as usize, "stopped by an error");
    note(r.failed_tapes.len(), "tapes failed");
    note(r.too_big.len(), "files left out, larger than a tape");
    note(r.unreadable.len(), "files or folders that couldn't be read");
    note(r.verify_failed.len(), "files not read back the same");
    if let Some(d) = &r.deleted {
        note(d.changed.len() + d.failed.len(), "files that were to be deleted were kept");
        if d.stopped.is_some() {
            why.push("deleting was stopped".into());
        }
    }
    why
}

fn run(o: &Opts) -> Result<(), String> {
    let e = |e: lto_archive::Error| e.to_string();
    let cmd = o.args[0].as_str();
    match cmd {
        "devices" => {
            #[cfg(windows)]
            {
                let names = if o.drives.is_empty() { lto_scsi::windows::tape_names() } else { o.drives.clone() };
                if names.is_empty() {
                    println!("no tape drives (\\\\.\\Tape0 …): is the drive driver installed, and is this an administrator prompt?");
                }
                for n in names {
                    match lto_scsi::windows::DeviceTransport::open(&n) {
                        Ok(t) => {
                            let addr = t.address().map(|a| format!("scsi:{}:{}:{}:{}", a.port, a.path, a.target, a.lun)).unwrap_or_else(|e| format!("({e})"));
                            let mut d = lto_scsi::tape::TapeDrive::new(Box::new(t));
                            let id = d.inquiry().map(|i| format!("{} {} {}", i.vendor, i.product, i.revision)).unwrap_or_else(|e| format!("INQUIRY failed: {e}"));
                            let serial = d.serial_number().unwrap_or_else(|e| format!("({e})"));
                            println!("drive   {n:<14} {addr:<14} {id}  serial {serial}");
                        }
                        Err(e) => println!("drive   {n}: {e}"),
                    }
                }
                let wd = lto_scsi::windows::WindowsDevices { changers: o.changers.clone(), drives: o.drives.clone() };
                let (found, tried) = if o.changers.is_empty() { wd.find_changers() } else { (o.changers.clone(), Vec::new()) };
                for t in tried {
                    println!("        tried {t}");
                }
                for c in &found {
                    match lto_scsi::windows::open_any(c) {
                        Ok(t) => {
                            let mut ch = lto_scsi::changer::Changer::new(t);
                            let id = ch.inquiry().map(|i| format!("{} {} {}", i.vendor, i.product, i.revision)).unwrap_or_else(|e| format!("INQUIRY failed: {e}"));
                            let serial = ch.serial_number().unwrap_or_else(|e| format!("({e})"));
                            println!("changer {c:<14} {id}  serial {serial}");
                        }
                        Err(e) => println!("changer {c}: {e}"),
                    }
                }
                if found.is_empty() {
                    println!("no changer found: the drives are used as standalone drives (give a changer with --changer)");
                }
            }
            Ok(())
        }
        "selftest" => {
            let a = archive(o)?;
            let site = a.inventory(false).map_err(e)?;
            for lib in &site.libraries {
                println!("changer {}: {} {} {} at {}", lib.name, lib.identity.vendor, lib.identity.product, lib.identity.revision, lib.changer_name);
                // the library's drives by element, as the changer names them,
                // and the tape device each one is used through (if any)
                let inv = lib.inventory();
                for el in &inv.drives {
                    let says = el.device_id.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("(not identified)");
                    match lib.drives.iter().find(|d| d.element == el.address) {
                        Some(d) => {
                            println!("  drive {:#06x} ({says}): used at {} serial {}, holds {}", el.address, d.name, d.serial.trim(), d.tape().unwrap_or_else(|| "nothing".into()))
                        }
                        None => println!("  drive {:#06x} ({says}): not used, no tape device on this computer", el.address),
                    }
                }
                let full = inv.slots.iter().filter(|s| s.full).count();
                println!("  slots: {} ({} with a tape), mail slots: {}, drives: {}", inv.slots.len(), full, inv.mail_slots.len(), inv.drives.len());
                let no_label = inv.all().filter(|e| e.full && e.barcode.is_none()).count();
                if no_label > 0 {
                    println!("  warning: {no_label} tapes have no readable barcode");
                }
            }
            for d in &site.standalone {
                println!("standalone drive {} serial {}, holds {}", d.name, d.serial, holds(&d.holds()));
            }
            for n in site.all_notes() {
                println!("note: {n}");
            }
            println!("ok: {} libraries and {} drives can be used.", site.libraries.len(), site.drive_count());
            Ok(())
        }
        "inventory" => {
            let a = archive(o)?;
            let site = a.inventory(o.rescan).map_err(e)?;
            for lib in &site.libraries {
                println!("{} ({}):", lib.name, lib.changer_name);
                let inv = lib.inventory();
                for el in inv.all().filter(|e| e.kind != lto_scsi::changer::Kind::Transport) {
                    let what = if el.full { el.barcode.clone().unwrap_or_else(|| "(no barcode)".into()) } else { "-".into() };
                    println!("  {:<12} {:#06x}  {what}{}", inv.place(el.address), el.address, if el.exception { "  (exception)" } else { "" });
                }
            }
            for d in &site.standalone {
                println!("standalone {:<14} {}", d.name, holds(&d.holds()));
            }
            Ok(())
        }
        "load" => {
            need(o, 1, "load <barcode>")?;
            if !confirm(o, &format!("The robot will load {} into a drive.", o.args[1])) {
                return Ok(());
            }
            let a = archive(o)?;
            let drive = a.load(&o.args[1].to_uppercase(), &Console).map_err(e)?;
            println!("{} is in {drive}", o.args[1].to_uppercase());
            Ok(())
        }
        "unload" => {
            if !confirm(o, "The robots will put every tape in the drives back into the slots, and standalone drives eject theirs.") {
                return Ok(());
            }
            let a = archive(o)?;
            a.site().map_err(e)?.unload_all().map_err(|e| e.to_string())?;
            a.inventory(false).map_err(e)?;
            Ok(())
        }
        "eject" | "insert" => {
            need(o, 1, &format!("{cmd} <barcode>"))?;
            let a = archive(o)?;
            let site = a.inventory(false).map_err(e)?;
            let b = o.args[1].to_uppercase();
            if cmd == "eject" {
                match site.eject(&b, &|| false).map_err(|e| e.to_string())? {
                    Ejected::MailSlot(lib) => println!("{b} is in the mail slot of {lib}."),
                    Ejected::Drive(d) => println!("{b} came out of {d}."),
                }
            } else {
                let (lib, slot) = site.import(&b).map_err(|e| e.to_string())?;
                println!("{b} is in {lib}, element {slot:#06x}.");
            }
            a.inventory(false).map_err(e)?;
            Ok(())
        }
        "tapes" => {
            let c = catalog(o)?;
            print_tapes(&c.tapes().map_err(|e| e.to_string())?);
            Ok(())
        }
        "label" => {
            need(o, 1, "label <barcode>")?;
            let a = archive(o)?;
            match a.label(&o.args[1].to_uppercase(), &Console).map_err(e)? {
                Some(lb) => println!("{}", lb.to_xml()),
                None => println!("{} holds no LTFS volume.", o.args[1]),
            }
            Ok(())
        }
        "import" => {
            need(o, 1, "import <barcode>|all")?;
            let a = archive(o)?;
            let barcodes: Vec<String> = if o.args[1] == "all" {
                let site = a.inventory(false).map_err(e)?;
                site.locations().into_iter().map(|(b, _)| b).filter(|b| !b.to_uppercase().starts_with("CLN")).collect()
            } else {
                o.args[1..].to_vec()
            };
            for b in barcodes {
                match a.import(&b, &Console) {
                    Ok(Some(ix)) => {
                        let (n, s) = ix.totals();
                        println!("{b}: generation {}, {n} files, {}", ix.generation, size(s));
                    }
                    Ok(None) => println!("{b}: no LTFS volume"),
                    Err(err) => {
                        println!("{b}: {err}");
                        incomplete(format!("{b} wasn't imported"));
                    }
                }
            }
            print_notices(&a);
            Ok(())
        }
        "index" => {
            need(o, 1, "index <barcode> [<file>]")?;
            let a = archive(o)?;
            let ix = a.import(&o.args[1], &Console).map_err(e)?.ok_or("the tape holds no LTFS volume")?;
            let (n, s) = ix.totals();
            println!(
                "{}: {} ({}), generation {}, written {} by {}, {n} files, {}",
                o.args[1],
                ix.root.name,
                ix.volume_uuid,
                ix.generation,
                ix.update_time.format(),
                ix.creator,
                size(s)
            );
            if let Some(f) = o.args.get(2) {
                fs::write(f, ix.to_xml()).map_err(|e| format!("{f}: {e}"))?;
                println!("saved to {f}");
            }
            Ok(())
        }
        "ls" => {
            need(o, 1, "ls <barcode>[\\path]")?;
            let c = catalog(o)?;
            let (b, p) = lto_archive::split_tape(&o.args[1]);
            let mut list = c.children(&b, &p).map_err(|e| e.to_string())?.ok_or("no such folder in the catalog")?;
            list.sort_by(|x, y| y.dir.cmp(&x.dir).then(x.name.to_lowercase().cmp(&y.name.to_lowercase())));
            for en in list {
                let t = en.modified.format();
                println!("{:<19} {:>12}  {}{}", &t[..19].replace('T', " "), if en.dir { "<DIR>".into() } else { size(en.size) }, en.name, if en.dir { "\\" } else { "" });
            }
            Ok(())
        }
        "search" => {
            need(o, 1, "search <text>")?;
            let c = catalog(o)?;
            for (b, p, s) in c.search(&o.args[1], 1000).map_err(|e| e.to_string())? {
                println!("{b}\\{p}  ({})", size(s));
            }
            Ok(())
        }
        "note" => {
            need(o, 2, "note <barcode> <text>")?;
            let c = catalog(o)?;
            c.set_note(&o.args[1], &o.args[2..].join(" ")).map_err(|e| e.to_string())
        }
        "tape" => {
            need(o, 1, "tape <barcode>... [--appendable yes|no] [--overwritable yes|no] [--retention <days>]")?;
            let c = catalog(o)?;
            for b in &o.args[1..] {
                let b = b.to_uppercase();
                if b.is_empty() || b.len() > 16 || !b.chars().all(|c| c.is_ascii_alphanumeric()) {
                    return Err(format!("{b} isn't a barcode (letters A-Z and digits, at most 16)"));
                }
                let t = c.tape(&b).map_err(|e| e.to_string())?.unwrap_or_else(|| Tape { barcode: b.clone(), ..Tape::default() });
                let old = t.policy();
                let new = lto_catalog::Policy {
                    appendable: o.appendable.unwrap_or(old.appendable),
                    overwritable: o.overwritable.unwrap_or(old.overwritable),
                    retention_days: o.retention.unwrap_or(old.retention_days),
                };
                if new != old {
                    c.set_policy(&b, new).map_err(|e| e.to_string())?;
                }
                let t = c.tape(&b).map_err(|e| e.to_string())?.unwrap_or(t);
                let protection = match t.may_overwrite(Time::now()) {
                    Ok(()) if t.files == 0 => "nothing on it to keep".to_owned(),
                    Ok(()) => "its files may be erased".to_owned(),
                    Err(lto_catalog::Protection::NotOverwritable) => "its files aren't erased (not overwritable)".to_owned(),
                    Err(lto_catalog::Protection::Retained(u)) => format!("its files are kept until {}", &u.format()[..10]),
                };
                println!(
                    "{b}: appendable {}, overwritable {}, retention {} days; {protection}",
                    if t.appendable { "yes" } else { "no" },
                    if t.overwritable { "yes" } else { "no" },
                    t.retention_days
                );
            }
            Ok(())
        }
        "forget" => {
            need(o, 1, "forget <barcode>")?;
            let c = catalog(o)?;
            c.forget(&o.args[1]).map_err(|e| e.to_string())
        }
        "get" => {
            need(o, 2, "get <barcode>\\<path> <folder>")?;
            let a = archive(o)?;
            let overwrite = if o.overwrite { lto_archive::restore::Overwrite::Replace } else { lto_archive::restore::Overwrite::Never };
            let out = lto_archive::restore::ToFolder::new(Path::new(&o.args[2]), overwrite).map_err(|e| e.to_string())?;
            let mut sink = ToFolder { out, done: 0, started: Instant::now() };
            let r = a.read(&[o.args[1].clone()], &mut sink, &Console);
            print_notices(&a);
            r.map_err(e)?;
            let secs = sink.started.elapsed().as_secs_f64().max(0.001);
            println!("{} in {secs:.0} s ({}/s)", size(sink.done), size((sink.done as f64 / secs) as u64));
            Ok(())
        }
        "put" => {
            need(o, 2, "put <file or folder> <barcode>\\<path>")?;
            let src = PathBuf::from(&o.args[1]);
            let (b, dest) = lto_archive::split_tape(&o.args[2]);
            let name = src.file_name().ok_or("no file name")?.to_string_lossy().into_owned();
            let target = if dest.is_empty() { name } else { format!("{dest}\\{name}") };
            if !confirm(o, &format!("{} will be written to tape {b} as {target}.", src.display())) {
                return Ok(());
            }
            let a = archive(o)?;
            let started = Instant::now();
            let mut last = Instant::now();
            a.write(&b, &[(src, target)], &Console, &mut |d, t| {
                if last.elapsed().as_secs() >= 2 || d == t {
                    last = Instant::now();
                    print!("\r  {} of {}   ", size(d), size(t));
                    let _ = io::stdout().flush();
                }
                true
            })
            .map_err(e)?;
            println!("\ndone in {:.0} s", started.elapsed().as_secs_f64());
            Ok(())
        }
        "mkdir" | "rm" => {
            need(o, 1, &format!("{cmd} <barcode>\\<path>"))?;
            let (b, p) = lto_archive::split_tape(&o.args[1]);
            let a = archive(o)?;
            if cmd == "mkdir" {
                a.mkdir(&b, &p, &Console).map_err(e)
            } else {
                if !confirm(o, &format!("{p} will be removed from the index of {b} (the space isn't freed).")) {
                    return Ok(());
                }
                a.delete(&b, &[p], &Console).map_err(e)
            }
        }
        "mv" => {
            need(o, 2, "mv <barcode>\\<path> <new path>")?;
            let (b, p) = lto_archive::split_tape(&o.args[1]);
            archive(o)?.rename(&b, &p, &o.args[2], &Console).map_err(e)
        }
        "format" => {
            need(o, 1, "format <barcode> [--name <volume name>]")?;
            let b = &o.args[1];
            println!("Formatting ERASES everything on tape {b}.");
            if ask(&format!("Type the barcode ({b}) to go on:")) != *b {
                println!("Nothing was done.");
                return Ok(());
            }
            let a = archive(o)?;
            let ix = a.format(b, &o.name, &Console).map_err(e)?;
            println!("{b} is an empty LTFS volume {}.", ix.volume_uuid);
            Ok(())
        }
        "backup" | "archive" => {
            let archiving = cmd == "archive";
            if archiving {
                need(o, 1, "archive <folder> [<barcode>...] [--archive-only] [--keep-archive] [--index data|both] [--retention <days>] [--keep-source]")?;
            } else {
                need(o, 1, "backup <folder> [<barcode>...] [--archive-only] [--keep-archive] [--index data|both] [--retention <days>] [--check]")?;
            }
            let src = PathBuf::from(&o.args[1]);
            let tapes: Vec<String> = o.args[2..].iter().map(|b| b.to_uppercase()).collect();
            // the folder on the tapes: --name (else Backup or Archive), dated unless --no-date
            let top = if o.name.trim().is_empty() { (if archiving { "Archive" } else { "Backup" }).to_owned() } else { o.name.trim().to_owned() };
            let top = if o.no_date { top } else { lto_archive::dated(&top) };
            let set = lto_archive::set_folder(&top, &src);
            let delete = archiving && !o.keep_source;
            if delete && !confirm(o, &format!("The files of {} found the same on the tapes will be DELETED from disk.", src.display())) {
                println!("Nothing was done.");
                incomplete("the archive wasn't started: not confirmed");
                return Ok(());
            }
            let a = archive(o)?;
            // unformatted tapes among those given: always asked, also with --yes
            let is_ltfs = |b: &String| a.catalog.lock().unwrap().tape(b).map(|t| t.is_some_and(|t| t.is_ltfs()));
            let mut format = false;
            let mut blank = Vec::new();
            for b in &tapes {
                if !is_ltfs(b).map_err(|e| e.to_string())? {
                    blank.push(b.clone());
                }
            }
            if !blank.is_empty() {
                a.inventory(false).map_err(e)?;
                let can = a.unformatted().map_err(e)?;
                // one that can't be formatted: the job says why it is refused
                let all = blank.iter().all(|b| can.iter().any(|t| t.barcode.eq_ignore_ascii_case(b)));
                if all && !confirm_erase(&blank.join(", ")) {
                    println!("Nothing was done.");
                    incomplete("the backup wasn't started: formatting wasn't confirmed");
                    return Ok(());
                }
                format = true;
            }
            let opts = lto_archive::BackupOptions {
                archive_only: o.archive_only,
                clear_archive: !o.keep_archive,
                interim_index: o.interim_index.unwrap_or_default(),
                verify: archiving || o.check,
                read_ahead: o.read_ahead_mb.unwrap_or(place::DEFAULT_READ_AHEAD_MB) << 20,
                // asked above, before the job
                delete: if delete { lto_archive::DeleteSource::Auto } else { lto_archive::DeleteSource::Keep },
                // a name without the date is meant to be backed up into again
                replace: o.no_date,
                retention_days: o.retention.unwrap_or(0),
                format,
            };
            let r = a.backup(&src, &set, &tapes, opts, &Console);
            print_notices(&a);
            let r = r.map_err(e)?;
            // nothing at all to write (as the job decides: no file and no
            // folder with the Archive attribute), and everything could be
            // looked at: done, there was nothing to do. What couldn't be
            // read may have changed: the report below says so (status 3)
            if r.total_files == 0 && r.total_folders == 0 && opts.archive_only && r.unreadable.is_empty() {
                println!("Nothing to back up: no file or folder in {} has the Archive attribute set.", src.display());
                return Ok(());
            }
            let (files, bytes) = r.written();
            if let Some(err) = &r.error {
                println!("The backup stopped: {err}");
            }
            println!("{}{files} of {} files ({}) backed up into \"{set}\".", if r.cancelled { "Cancelled. " } else { "" }, r.total_files, size(bytes));
            for (b, why) in &r.failed_tapes {
                println!("tape failed, noted as damaged: {b}: {why}");
            }
            for (b, w) in &r.not_used {
                println!("tape not used: {b}: {}", why_not(*w));
            }
            for t in &r.tapes {
                println!("  {}: {} files, {}", t.barcode, t.files, size(t.bytes));
            }
            for p in &r.too_big {
                println!("left out, larger than a tape: {}", p.display());
            }
            for (p, why) in &r.unreadable {
                println!("couldn't be read: {}: {why}", p.display());
            }
            for p in &r.not_cleared {
                println!("Archive attribute left set: {}", p.display());
            }
            if opts.verify {
                let (n, b) = r.verified_size();
                println!("The same on the tapes as on disk: {n} files ({}); not: {}", size(b), r.verify_failed.len());
                for (p, why) in &r.verify_failed {
                    println!("check FAILED: {}: {why}", p.display());
                }
            }
            if let Some(d) = &r.deleted {
                println!("Deleted from disk: {} files ({}), {} folders.", d.files, size(d.bytes), d.folders);
                for p in &d.changed {
                    println!("kept, changed since it was checked: {}", p.display());
                }
                for (p, why) in &d.failed {
                    println!("couldn't be deleted: {}: {why}", p.display());
                }
                if let Some(left) = d.stopped {
                    println!("Deleting was stopped: {left} more files stay on disk (on the tapes too); the folders left empty weren't all removed.");
                }
            }
            for why in backup_incomplete(&r) {
                incomplete(why);
            }
            Ok(())
        }
        "verify" => {
            need(o, 1, "verify <barcode>...")?;
            let a = archive(o)?;
            let reports = a.verify(&o.args[1..], &Console);
            print_notices(&a);
            let reports = reports.map_err(e)?;
            // anything wrong makes the exit status say so, for scripts
            let wrong = reports.iter().filter(|r| r.skipped || r.error.is_some() || r.damaged_index || !r.bad.is_empty() || !r.checksum_bad.is_empty()).count();
            for r in reports {
                if r.skipped {
                    println!("{}: skipped", r.barcode);
                    continue;
                }
                println!("{}: {} of {} files read ({}), {} can't be read", r.barcode, r.files, r.total_files, size(r.bytes), r.bad.len());
                for (p, why) in &r.bad {
                    println!("  can't be read: {p}: {why}");
                }
                println!("  checksums: {} the same as written, {} DIFFERENT, {} files without one (only shown readable)", r.checksum_ok, r.checksum_bad.len(), r.no_checksum);
                for (p, why) in &r.checksum_bad {
                    println!("  NOT what was written: {p}: {why}");
                }
                if let Some(err) = &r.error {
                    println!("  the check stopped: {err}");
                }
                if r.damaged_index {
                    println!("  one copy of its index can't be read");
                }
            }
            if wrong > 0 {
                incomplete(format!("{wrong} of the tapes weren't checked whole, or have files that can't be read or aren't what was written"));
            }
            Ok(())
        }
        "sim-damage" => {
            need(o, 2, "sim-damage <barcode> a|b [<record>]")?;
            let site = sim(o).map_err(|e| e.to_string())?.ok_or("sim-damage works on simulated devices only (--sim <file>)")?;
            let part = match o.args[2].as_str() {
                "a" => 0,
                "b" => 1,
                other => return Err(format!("partition a or b, not {other}")),
            };
            let record = o.args.get(3).map(|r| r.parse::<usize>().map_err(|_| format!("{r} isn't a record number"))).transpose()?;
            let at = site.damage(&o.args[1], part, record)?;
            println!("{} is damaged at record {at} of partition {}.", o.args[1].to_uppercase(), o.args[2]);
            Ok(())
        }
        "sim-move" => {
            need(o, 2, "sim-move <barcode> drive<N>|mail<N>|shelf")?;
            let site = sim(o).map_err(|e| e.to_string())?.ok_or("sim-move works on simulated devices only (--sim <file>)")?;
            site.hand(&o.args[1], &o.args[2])?;
            println!("{} is in {}.", o.args[1].to_uppercase(), o.args[2]);
            Ok(())
        }
        other => Err(format!("unknown command {other}; ltocat --help lists them")),
    }
}

/// A job's own log (a backup, an archive, a check, a format, an import, a
/// copy), `logs\ltocat <command> <date> <time>.log` next to the main log
/// `main`, while it lives; the main log says where. Other commands log into
/// the main log.
fn job_log(main: &Path, command: &str, command_line: &str) -> Option<lto_scsi::log::JobLog> {
    if !matches!(command, "backup" | "archive" | "verify" | "format" | "import" | "get" | "put") {
        return None;
    }
    let dir = place::job_logs(main);
    let file = lto_scsi::log::job_file(&dir, &lto_archive::dated(&format!("ltocat {command}")));
    lto_scsi::log!("{command}: logged in \"{}\"", file.display());
    match lto_scsi::log::start_job(&file) {
        Ok(j) => {
            lto_scsi::log!("{command_line}");
            lto_scsi::log!("{command}: its own log; the rest is in \"{}\"", main.display());
            lto_scsi::log::prune(&dir, place::JOB_LOGS_KEPT);
            Some(j)
        }
        Err(e) => {
            lto_scsi::log!("{command}: its log can't be written ({e}): it goes on here");
            None
        }
    }
}

fn main() {
    let o = match parse() {
        Ok(o) => o,
        Err(m) => {
            eprintln!("ltocat: {m}");
            std::process::exit(EXIT_USAGE);
        }
    };
    let command_line = format!(
        "ltocat {}: {}",
        env!("CARGO_PKG_VERSION"),
        std::env::args().skip(1).map(|a| if a.is_empty() || a.contains(' ') { format!("\"{a}\"") } else { a }).collect::<Vec<_>>().join(" ")
    );
    let mut job = None;
    if let Some(file) = &o.log {
        match lto_scsi::log::open(file) {
            Ok(()) => {
                lto_scsi::log!("{command_line}");
                job = o.args.first().and_then(|c| job_log(file, c, &command_line));
            }
            Err(e) => eprintln!("ltocat: the log {} can't be written: {e}", file.display()),
        }
    }
    let r = run(&o);
    lto_scsi::log::flush_counts();
    let why = std::mem::take(&mut *INCOMPLETE.lock().unwrap()).join("; ");
    let outcome = match &r {
        Err(m) => format!("ltocat failed: {m}"),
        Ok(()) if !why.is_empty() => format!("ltocat done, NOT complete: {why}"),
        Ok(()) => "ltocat done".to_owned(),
    };
    // in the job's log, then in the main one with where the job's is
    lto_scsi::log!("{outcome}");
    if let Some(j) = job.take() {
        let file = j.path().to_owned();
        drop(j);
        lto_scsi::log!("{outcome}; its log: \"{}\"", file.display());
    }
    if let Err(m) = r {
        eprintln!("ltocat: {m}");
        std::process::exit(EXIT_FAILED);
    }
    if !why.is_empty() {
        eprintln!("ltocat: not complete: {why}");
        std::process::exit(EXIT_INCOMPLETE);
    }
}
