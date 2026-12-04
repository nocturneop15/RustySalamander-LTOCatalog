//! The detailed log: one text file, a line per event, for finding out what
//! happened on real hardware afterwards. Off until [`open`] is called.
//!
//! Every SCSI command goes in, with its CDB, status, sense and time, except
//! READ(6) and WRITE(6) of data that went well: those are counted, and a
//! line sums them up when another command comes (or the job ends). The
//! LTFS layer, the catalog and the plugin add what they decide and why.
//!
//! The file is cut at [`MAX_BYTES`]: `name.log` becomes `name.1.log` (and
//! that one `name.2.log`…), [`KEEP`] old files are kept.
//!
//! A job (a backup, a check, a format, a copy…) has a log file of its own
//! ([`start_job`]): while it runs, what its thread logs goes there, and
//! what the rest of the program does goes on into the main file. Threads a
//! job starts join its log ([`current_job`], [`join_job`]).

use std::cell::RefCell;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// A log file is cut when it grows past this.
pub const MAX_BYTES: u64 = 64 * 1024 * 1024;
/// Old log files kept.
pub const KEEP: usize = 4;

struct Sink {
    path: PathBuf,
    file: File,
    size: u64,
}

static ON: AtomicBool = AtomicBool::new(false);
static SINK: Mutex<Option<Sink>> = Mutex::new(None);

impl Sink {
    /// `path`, appended to.
    fn open(path: &Path) -> std::io::Result<Sink> {
        if let Some(d) = path.parent() {
            fs::create_dir_all(d)?;
        }
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        let mut size = file.metadata().map(|m| m.len()).unwrap_or(0);
        if size == 0 {
            size = start_utf8(&mut file);
        }
        Ok(Sink { path: path.to_path_buf(), file, size })
    }

    fn put(&mut self, text: &str) {
        if self.size + text.len() as u64 > MAX_BYTES {
            rotate(self);
        }
        if self.file.write_all(text.as_bytes()).is_ok() {
            self.size += text.len() as u64;
        }
    }
}

thread_local! {
    /// The log of the job this thread works for, if any.
    static JOB: RefCell<Option<Arc<Mutex<Sink>>>> = const { RefCell::new(None) };
}

/// Start writing the log to `path` (appended to). Another file already
/// open is closed first.
pub fn open(path: &Path) -> std::io::Result<()> {
    let sink = Sink::open(path)?;
    *SINK.lock().unwrap_or_else(|e| e.into_inner()) = Some(sink);
    ON.store(true, Ordering::Relaxed);
    Ok(())
}

/// A job's log, open while this lives: what this thread logs goes into
/// its file instead of the main one. Dropped, the thread logs where it did
/// before.
pub struct JobLog {
    path: PathBuf,
    before: Option<Arc<Mutex<Sink>>>,
}

impl JobLog {
    /// The job's file.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for JobLog {
    fn drop(&mut self) {
        // what the job's thread counted is the job's
        flush_counts();
        let before = self.before.take();
        JOB.with(|j| *j.borrow_mut() = before);
    }
}

/// Start a job's log in `path` (a new file, or appended to): see
/// [`JobLog`]. What this thread counted before goes where it belongs first.
pub fn start_job(path: &Path) -> std::io::Result<JobLog> {
    let sink = Arc::new(Mutex::new(Sink::open(path)?));
    flush_counts();
    let before = JOB.with(|j| j.borrow_mut().replace(sink));
    Ok(JobLog { path: path.to_path_buf(), before })
}

/// The log of the job this thread works for, to hand to a thread it starts.
#[derive(Clone)]
pub struct Job(Arc<Mutex<Sink>>);

/// This thread's job log, if it works for a job.
pub fn current_job() -> Option<Job> {
    JOB.with(|j| j.borrow().clone().map(Job))
}

/// A thread started by a job logs into the job's log while this lives.
pub struct Joined(());

impl Drop for Joined {
    fn drop(&mut self) {
        flush_counts();
        JOB.with(|j| *j.borrow_mut() = None);
    }
}

/// Log into `job`'s log on this thread (nothing changes for `None`).
pub fn join_job(job: Option<Job>) -> Joined {
    if let Some(Job(sink)) = job {
        JOB.with(|j| *j.borrow_mut() = Some(sink));
    }
    Joined(())
}

/// A file for a job's log in the folder `dir`: `<name>.log`, or
/// `<name> (2).log`… when that is taken.
pub fn job_file(dir: &Path, name: &str) -> PathBuf {
    let clean: String = name.chars().map(|c| if c.is_control() || "<>:\"/\\|?*".contains(c) { '_' } else { c }).collect();
    let mut path = dir.join(format!("{clean}.log"));
    let mut n = 2;
    while path.exists() && n < 1000 {
        path = dir.join(format!("{clean} ({n}).log"));
        n += 1;
    }
    path
}

/// Delete the oldest log files (`*.log`) in the folder `dir`, so `keep`
/// stay. Those that can't be deleted (open) stay.
pub fn prune(dir: &Path, keep: usize) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    let mut logs: Vec<(SystemTime, PathBuf)> = entries
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x.eq_ignore_ascii_case("log")) && e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| (e.metadata().and_then(|m| m.modified()).unwrap_or(UNIX_EPOCH), e.path()))
        .collect();
    if logs.len() <= keep {
        return;
    }
    logs.sort();
    for (_, p) in &logs[..logs.len() - keep] {
        let _ = fs::remove_file(p);
    }
}

/// Stop writing the log.
pub fn close() {
    flush_counts();
    ON.store(false, Ordering::Relaxed);
    *SINK.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Whether a log is being written (the main one, or this thread's job's).
pub fn enabled() -> bool {
    ON.load(Ordering::Relaxed) || JOB.with(|j| j.borrow().is_some())
}

/// The file being written, if any.
pub fn path() -> Option<PathBuf> {
    SINK.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|s| s.path.clone())
}

/// Write one line (use the [`log!`](crate::log!) macro).
pub fn line(args: fmt::Arguments<'_>) {
    if !enabled() {
        return;
    }
    let text = format!("{} [{}] {args}\r\n", stamp(SystemTime::now()), thread());
    if let Some(job) = JOB.with(|j| j.borrow().clone()) {
        job.lock().unwrap_or_else(|e| e.into_inner()).put(&text);
        return;
    }
    let mut g = SINK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(s) = g.as_mut() {
        s.put(&text);
    }
}

/// Write a line to the detailed log, when one is open.
#[macro_export]
macro_rules! log {
    ($($a:tt)*) => {
        if $crate::log::enabled() {
            $crate::log::line(format_args!($($a)*))
        }
    };
}

fn rotate(s: &mut Sink) {
    let numbered = |n: usize| {
        let stem = s.path.file_stem().map(|x| x.to_string_lossy().into_owned()).unwrap_or_default();
        let ext = s.path.extension().map(|x| format!(".{}", x.to_string_lossy())).unwrap_or_default();
        s.path.with_file_name(format!("{stem}.{n}{ext}"))
    };
    let _ = fs::remove_file(numbered(KEEP));
    for n in (1..KEEP).rev() {
        let _ = fs::rename(numbered(n), numbered(n + 1));
    }
    let _ = s.file.flush();
    let _ = fs::rename(&s.path, numbered(1));
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&s.path) {
        s.size = start_utf8(&mut f);
        s.file = f;
    }
}

/// Start a new log file with the UTF-8 byte order mark: without it, editors
/// that guess (and Windows tools) read the file in the system's code page,
/// and names with diacritics come out garbled (`PĹ™ĂlĂš` for `Příliš`).
/// The bytes written.
fn start_utf8(f: &mut File) -> u64 {
    const BOM: &[u8] = b"\xEF\xBB\xBF";
    if f.write_all(BOM).is_ok() {
        BOM.len() as u64
    } else {
        0
    }
}

fn thread() -> String {
    let t = std::thread::current();
    match t.name() {
        Some(n) => n.to_owned(),
        None => format!("{:?}", t.id()).trim_start_matches("ThreadId(").trim_end_matches(')').to_owned(),
    }
}

/// `2026-11-15 14:03:07.123Z` (UTC).
fn stamp(t: SystemTime) -> String {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = d.as_secs();
    let (days, rest) = (secs / 86_400, secs % 86_400);
    // days since 1970-01-01 to a civil date (Howard Hinnant's algorithm)
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}.{:03}Z", rest / 3600, rest / 60 % 60, rest % 60, d.subsec_millis())
}

/// READ(6) / WRITE(6) records that went well, counted per thread and
/// device until another command.
struct Counts {
    device: String,
    op: &'static str,
    records: u64,
    bytes: u64,
    first: Instant,
    took: Duration,
}

thread_local! {
    static COUNTS: RefCell<Option<Counts>> = const { RefCell::new(None) };
}

/// A data record moved without remark: counted, not written out.
pub(crate) fn count(device: &str, op: &'static str, bytes: usize, took: Duration) {
    COUNTS.with(|c| {
        let mut c = c.borrow_mut();
        if c.as_ref().is_some_and(|x| x.device != device || x.op != op) {
            if let Some(x) = c.take() {
                write_counts(&x);
            }
        }
        let x = c.get_or_insert_with(|| Counts { device: device.to_owned(), op, records: 0, bytes: 0, first: Instant::now(), took: Duration::ZERO });
        x.records += 1;
        x.bytes += bytes as u64;
        x.took += took;
    });
}

/// Write out what this thread counted.
pub fn flush_counts() {
    if let Some(x) = COUNTS.with(|c| c.borrow_mut().take()) {
        write_counts(&x);
    }
}

fn write_counts(x: &Counts) {
    let wall = x.first.elapsed().as_secs_f64();
    let mb_s = if wall > 0.0 { x.bytes as f64 / wall / 1e6 } else { 0.0 };
    line(format_args!(
        "{} {} x{} records, {} bytes, {:.1} s in the commands, {:.1} s in all, {:.1} MB/s",
        x.device,
        x.op,
        x.records,
        x.bytes,
        x.took.as_secs_f64(),
        wall,
        mb_s
    ));
}

/// A number of bytes for the log: exact, and readable when large
/// (`130024472576 bytes (121.1 GiB)`).
pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["KiB", "MiB", "GiB", "TiB", "PiB"];
    if n < 1024 {
        return format!("{n} bytes");
    }
    let mut v = n as f64 / 1024.0;
    let mut unit = 0;
    while v >= 1024.0 && unit + 1 < UNITS.len() {
        v /= 1024.0;
        unit += 1;
    }
    format!("{n} bytes ({v:.1} {})", UNITS[unit])
}

/// A value that may not be known, for the log: it, or `unknown`.
pub fn or_unknown<T: fmt::Display>(v: Option<T>) -> String {
    v.map_or_else(|| "unknown".to_owned(), |v| v.to_string())
}

/// Items for the log: `a, b, c`, or `none`.
pub fn list<T: fmt::Display>(items: impl IntoIterator<Item = T>) -> String {
    let s = items.into_iter().map(|i| i.to_string()).collect::<Vec<_>>().join(", ");
    if s.is_empty() {
        "none".to_owned()
    } else {
        s
    }
}

/// A CDB as hex.
pub(crate) fn hex(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 3);
    for (i, x) in b.iter().enumerate() {
        if i > 0 {
            s.push(' ');
        }
        s.push_str(&format!("{x:02X}"));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamps_are_civil_dates() {
        assert_eq!(stamp(UNIX_EPOCH), "1970-01-01 00:00:00.000Z");
        // 2024-02-29 12:34:56.789 UTC
        assert_eq!(stamp(UNIX_EPOCH + Duration::from_millis(1_709_210_096_789)), "2024-02-29 12:34:56.789Z");
    }

    /// A new log starts with the UTF-8 byte order mark, once; names keep
    /// their diacritics.
    #[test]
    fn a_new_log_says_it_is_utf8() {
        let file = std::env::temp_dir().join(format!("lto-log-bom-{}.log", std::process::id()));
        let _ = fs::remove_file(&file);
        open(&file).unwrap();
        line(format_args!("backup: \"Účetnictví\\Příliš žluťoučký kůň.txt\""));
        close();
        open(&file).unwrap();
        line(format_args!("again"));
        close();
        let bytes = fs::read(&file).unwrap();
        assert!(bytes.starts_with(b"\xEF\xBB\xBF"));
        assert_eq!(bytes.windows(3).filter(|w| *w == b"\xEF\xBB\xBF").count(), 1, "once, not on every open");
        let text = String::from_utf8(bytes[3..].to_vec()).unwrap();
        assert!(text.contains("Účetnictví\\Příliš žluťoučký kůň.txt") && text.contains("again"), "{text}");
        let _ = fs::remove_file(&file);
    }

    /// While a job's log is open, its thread (and a thread that joins it)
    /// logs there, other threads don't, and the thread afterwards doesn't.
    /// Job files don't overwrite each other; the oldest are pruned.
    #[test]
    fn a_job_has_a_log_of_its_own() {
        let dir = std::env::temp_dir().join(format!("lto-log-jobs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        // without the main log (global: other tests run beside this one)
        let first = job_file(&dir, "backup 2026-12-04 10.00.00");
        {
            let job = start_job(&first).unwrap();
            assert!(enabled());
            line(format_args!("in the job"));
            let theirs = current_job();
            std::thread::spawn(move || {
                let _joined = join_job(theirs);
                line(format_args!("read ahead, for the job"));
            })
            .join()
            .unwrap();
            std::thread::spawn(|| assert!(current_job().is_none(), "another thread isn't the job's")).join().unwrap();
            assert_eq!(job.path(), first);
        }
        assert!(current_job().is_none(), "the job is over");
        let text = fs::read_to_string(&first).unwrap();
        assert!(text.contains("in the job") && text.contains("read ahead, for the job"), "{text}");
        let second = job_file(&dir, "backup 2026-12-04 10.00.00");
        assert_eq!(second.file_name().unwrap(), "backup 2026-12-04 10.00.00 (2).log");
        assert_eq!(job_file(&dir, "a:b").file_name().unwrap(), "a_b.log");
        std::thread::sleep(Duration::from_millis(50));
        fs::write(&second, "x").unwrap();
        std::thread::sleep(Duration::from_millis(50));
        fs::write(dir.join("third.log"), "x").unwrap();
        prune(&dir, 2);
        assert!(!first.exists() && second.exists() && dir.join("third.log").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn values_read_as_values() {
        assert_eq!(bytes(512), "512 bytes");
        assert_eq!(bytes(130_024_472_576), "130024472576 bytes (121.1 GiB)");
        assert_eq!(bytes(1_443_999_252_480), "1443999252480 bytes (1.3 TiB)");
        assert_eq!(or_unknown(Some(bytes(2048))), "2048 bytes (2.0 KiB)");
        assert_eq!(or_unknown(None::<u64>), "unknown");
        assert_eq!(list(["LTO001L5", "LTO002L5"]), "LTO001L5, LTO002L5");
        assert_eq!(list(Vec::<String>::new()), "none");
    }
}
