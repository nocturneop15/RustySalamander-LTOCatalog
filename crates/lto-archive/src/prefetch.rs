//! Reading ahead: a thread reads the next files of a backup from disk into
//! a queue of records while the tape writes the one before, so a slow disk
//! (a network share, many small files) doesn't stop the tape between
//! records. The queue holds up to the buffer chosen in the settings; with
//! none, each file is read when it is written, as before. While it runs,
//! the log says every [`STATUS_EVERY`] how full the buffer is and which
//! side waited for the other.
//!
//! A tape drive must not run dry: when its own buffer empties it stops,
//! winds back and starts again (shoe-shining), seconds lost each time and
//! wear on the tape and the heads. A drive streams at any speed in its range
//! (speed matching) when the data comes steadily, so when the disk is slower
//! than the tape, the records are handed to the tape at about the disk's
//! speed ([`pace`]) rather than as fast as it takes them, which emptied the
//! queue every few seconds. A large file is read by several threads at once
//! ([`read_parallel`]), and several small files are opened and read at
//! once ([`read_all`]): one request at a time, each waiting for the answer
//! to the one before, can't keep up with the tape from a network share or
//! a disk that seeks. When the queue runs empty all the same (a disk
//! too slow to pace for), the tape gets nothing more until the queue is
//! half full again ([`REFILL_MAX`] at most), so it writes in long runs.

use std::fs;
use std::io::{self, Read};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lto_scsi::log;

/// The records read ahead: LTFS' block size, as the tape writes them.
pub const CHUNK: usize = ltfs::label::BLOCK_SIZE as usize;

/// How often the buffer's state goes into the log while files are written.
pub const STATUS_EVERY: Duration = Duration::from_secs(5);

/// The slowest the tape is paced to, in bytes a second: about the slowest
/// speed LTO-5 and LTO-6 drives stream at. A disk slower than this isn't
/// paced for; the tape then writes whenever the queue is half full.
const MIN_PACE: f64 = 40.0 * 1024.0 * 1024.0;

/// At most this long the tape waits for a queue that ran empty to fill to
/// half, so a very slow disk still gets its data written (and Cancel
/// answered).
const REFILL_MAX: Duration = Duration::from_secs(10);

/// The disk's speed is measured over about this long: long enough that a
/// run of small files doesn't swing the pace (each change of speed can cost
/// the drive a stop).
const RATE_OVER: Duration = Duration::from_secs(10);

/// A disk measured faster than this counts as this fast (a disk that waited
/// for room nearly all the time reads in next to no time).
const MAX_RATE: f64 = 4096.0 * 1024.0 * 1024.0;

/// How much the pace leans on how full the queue is: from 0.8 times the
/// disk's speed with it empty to 1.2 times with it full.
const PACE_GAIN: f64 = 0.4;

/// A file larger than this is read by [`READERS`] threads at once, a
/// segment each: one request at a time can't keep up with the tape from a
/// network share (each waits for the answer to the one before).
const SEGMENT: usize = 8 * CHUNK;
const READERS: usize = 4;
/// The readers run at most this many segments ahead of the queue.
const WINDOW: u64 = 2 * READERS as u64;

/// Small files are opened and read by this many threads at once, at most
/// this many files ahead of the queue (fewer with a small buffer).
const OPENERS: usize = 8;
const FILES_AHEAD: usize = 32;

/// With the queue fuller than this, the disk is evidently ahead (it waits
/// for room): nothing is held back, whatever the disk was measured at (a
/// run of small files a while ago still weighs in the measure).
const FULL: f64 = 0.95;

/// Ahead of its pace the tape may get at most this much at once.
const SLACK: Duration = Duration::from_millis(100);

/// The speed to hand records to the tape at, in bytes a second, for a disk
/// reading `rate` bytes a second and a queue `fill` full (0 to 1); `None`:
/// as fast as the tape takes them. Steady at the disk's speed with the
/// queue half full, a little faster as it fills, a little slower as it
/// empties ([`PACE_GAIN`]), so the speed the drive sees changes slowly. A
/// disk faster than the tape keeps the queue full: the pace is then above
/// what the tape takes, and holds nothing back. Not paced for a disk slower
/// than [`MIN_PACE`], nor with the queue fuller than [`FULL`].
fn pace(rate: f64, fill: f64) -> Option<f64> {
    if rate < MIN_PACE || fill > FULL {
        return None;
    }
    Some((rate * (1.0 + PACE_GAIN * (fill - 0.5))).max(MIN_PACE))
}

/// What the reading thread and the writer share: bytes in the queue, read
/// from disk in all, and the time the reading thread waited for room (the
/// queue full: the tape is the slower side).
struct Stats {
    queued: AtomicU64,
    /// Messages in the queue: many small files fill its slots before its
    /// bytes.
    messages: AtomicU64,
    read: AtomicU64,
    disk_waited_ns: AtomicU64,
    /// Since when (nanoseconds after `base`, plus 1) the reading thread is
    /// waiting for room now; 0: it isn't.
    waiting_since: AtomicU64,
    base: Instant,
    /// The reading thread is done: nothing more comes.
    finished: AtomicBool,
}

impl Default for Stats {
    fn default() -> Stats {
        Stats {
            queued: AtomicU64::new(0),
            messages: AtomicU64::new(0),
            read: AtomicU64::new(0),
            disk_waited_ns: AtomicU64::new(0),
            waiting_since: AtomicU64::new(0),
            base: Instant::now(),
            finished: AtomicBool::new(false),
        }
    }
}

impl Stats {
    /// The time the reading thread waited for room, up to now (a wait
    /// going on counted too).
    fn disk_waited(&self) -> Duration {
        let mut ns = self.disk_waited_ns.load(Ordering::Relaxed);
        let since = self.waiting_since.load(Ordering::Relaxed);
        if since != 0 {
            ns += (self.base.elapsed().as_nanos() as u64).saturating_sub(since - 1);
        }
        Duration::from_nanos(ns)
    }
}

/// The queue's writer side: the records read ahead, and the counts for the
/// log.
struct Queue {
    rx: Receiver<Msg>,
    done: bool,
    stats: Arc<Stats>,
    /// The buffer's size, in bytes, and in messages.
    capacity: u64,
    slots: u64,
    /// Bytes handed to the tape, and the time the tape waited for the disk
    /// (the queue empty).
    taken: u64,
    tape_waited: Duration,
    started: Instant,
    /// The last status: when, and the counts then (read, taken, the
    /// waits), for the rates since.
    last: Instant,
    last_counts: (u64, u64, Duration, Duration),
    /// The disk's speed while it reads (bytes a second, `None` until
    /// measured): the bytes read and the time spent reading (not waiting
    /// for room), each averaged over [`RATE_OVER`]; and when, at how many
    /// bytes read and how long waited, it was last measured.
    rate: Option<f64>,
    reading: (f64, f64),
    measured: (Instant, u64, Duration),
    /// The pace: the speed the tape is held to (`None`: not held) and when
    /// the records handed to it so far are due; the time it was held back
    /// in all, and since the last status.
    pace: Option<f64>,
    due: Option<Instant>,
    held: Duration,
    last_held: Duration,
    /// The queue ran empty: since when it is waited for to fill, and how
    /// many times in all and since the last status.
    refilling: Option<Instant>,
    dry: u64,
    last_dry: u64,
}

impl Queue {
    /// The next message; `None` once the reading thread is gone. While it
    /// waits (the tape waiting for the disk), the status still goes into
    /// the log. Once the queue ran empty, it waits for it to be half full
    /// again.
    fn recv(&mut self) -> Option<Msg> {
        if self.done {
            return None;
        }
        loop {
            if self.last.elapsed() >= STATUS_EVERY {
                self.status();
            }
            if let Some(since) = self.refilling {
                if self.fill() >= 0.5 || self.stats.finished.load(Ordering::Acquire) || since.elapsed() >= REFILL_MAX {
                    self.refilling = None;
                } else {
                    let began = Instant::now();
                    std::thread::sleep(Duration::from_millis(10));
                    self.tape_waited += began.elapsed();
                    continue;
                }
            }
            match self.rx.try_recv() {
                Ok(m) => {
                    self.stats.messages.fetch_sub(1, Ordering::Relaxed);
                    if let Msg::Data(d) = &m {
                        self.stats.queued.fetch_sub(d.len() as u64, Ordering::Relaxed);
                    }
                    return Some(m);
                }
                Err(TryRecvError::Empty) => {
                    // ran dry (not counted at the start, before anything came)
                    if self.taken > 0 && !self.stats.finished.load(Ordering::Acquire) {
                        self.dry += 1;
                    }
                    self.refilling = Some(Instant::now());
                    self.due = None;
                }
                Err(TryRecvError::Disconnected) => {
                    self.done = true;
                    return None;
                }
            }
        }
    }

    /// How full the queue is, 0 to 1: of its bytes or of its slots,
    /// whichever is fuller.
    fn fill(&self) -> f64 {
        let bytes = self.stats.queued.load(Ordering::Relaxed) as f64 / self.capacity.max(1) as f64;
        let slots = self.stats.messages.load(Ordering::Relaxed) as f64 / self.slots.max(1) as f64;
        bytes.max(slots).min(1.0)
    }

    /// Before `n` bytes go to the tape: held back to the pace, if any (see
    /// [`pace`]).
    fn pace(&mut self, n: usize) {
        let now = Instant::now();
        let (then, read_then, waited_then) = self.measured;
        let dt = now.duration_since(then).as_secs_f64();
        if dt >= 0.5 {
            // what the disk reads while it reads: the time it waited for
            // room left out, or a disk held back by a slow tape would pace
            // the tape to itself, and the drive would never speed up again
            // (bytes and busy time averaged each, so stretches it mostly
            // waited count for little)
            let read = self.stats.read.load(Ordering::Relaxed);
            let waited = self.disk_waited();
            let busy = (dt - waited.saturating_sub(waited_then).as_secs_f64()).max(0.0);
            let k = 1.0 - (-dt / RATE_OVER.as_secs_f64()).exp();
            let (bytes, secs) = self.reading;
            self.reading = (bytes + k * ((read - read_then) as f64 - bytes), secs + k * (busy - secs));
            self.rate = Some((self.reading.0 / self.reading.1.max(1e-6)).min(MAX_RATE));
            self.measured = (now, read, waited);
        }
        // measured over a second at least before it counts
        let rate = self.rate.filter(|_| self.started.elapsed() >= Duration::from_secs(1));
        self.pace = rate.and_then(|r| pace(r, self.fill()));
        let Some(speed) = self.pace else {
            self.due = None;
            return;
        };
        let earliest = now.checked_sub(SLACK).unwrap_or(now);
        let due = self.due.filter(|d| *d > earliest).unwrap_or(earliest) + Duration::from_secs_f64(n as f64 / speed);
        self.due = Some(due);
        if due > now {
            std::thread::sleep(due - now);
            self.held += now.elapsed();
        }
    }

    fn disk_waited(&self) -> Duration {
        self.stats.disk_waited()
    }

    /// The buffer's state into the log: how full, and since the last time
    /// what was read and written and who waited.
    fn status(&mut self) {
        let queued = self.stats.queued.load(Ordering::Relaxed);
        let read = self.stats.read.load(Ordering::Relaxed);
        let disk_waited = self.disk_waited();
        let (r0, t0, tw0, dw0) = self.last_counts;
        let secs = self.last.elapsed().as_secs_f64().max(0.001);
        let rate = |b: u64| mib(b as f64 / secs);
        log!(
            "read ahead: {} of {} queued ({}%); last {:.0} s: disk read {} ({}/s), tape took {} ({}/s); the tape waited for the disk {:.1} s, the disk for the tape {:.1} s; {}, held back {:.1} s; ran empty {} times",
            mib(queued as f64),
            mib(self.capacity as f64),
            queued * 100 / self.capacity.max(1),
            secs,
            mib((read - r0) as f64),
            rate(read - r0),
            mib((self.taken - t0) as f64),
            rate(self.taken - t0),
            (self.tape_waited - tw0).as_secs_f64(),
            disk_waited.saturating_sub(dw0).as_secs_f64(),
            match self.pace {
                Some(p) => format!("paced to {}/s (the disk reads {}/s)", mib(p), mib(self.rate.unwrap_or(0.0))),
                None => "not paced".into(),
            },
            (self.held - self.last_held).as_secs_f64(),
            self.dry - self.last_dry,
        );
        self.last_held = self.held;
        self.last_dry = self.dry;
        self.last = Instant::now();
        self.last_counts = (read, self.taken, self.tape_waited, disk_waited);
    }
}

impl Drop for Queue {
    /// The whole run, once it ends.
    fn drop(&mut self) {
        let secs = self.started.elapsed().as_secs_f64();
        log!(
            "read ahead done: {} read, {} written in {:.1} s; the tape waited for the disk {:.1} s, the disk for the tape {:.1} s; held back to pace {:.1} s; ran empty {} times",
            mib(self.stats.read.load(Ordering::Relaxed) as f64),
            mib(self.taken as f64),
            secs,
            self.tape_waited.as_secs_f64(),
            self.disk_waited().as_secs_f64(),
            self.held.as_secs_f64(),
            self.dry,
        );
    }
}

/// Bytes in MiB, for the log.
fn mib(b: f64) -> String {
    format!("{:.1} MiB", b / (1024.0 * 1024.0))
}

/// What the reading thread sends, in order: a file opened (or why not),
/// its data, its end (or why it couldn't be read to the end).
enum Msg {
    Open(usize, io::Result<fs::Metadata>),
    Data(Vec<u8>),
    End(io::Result<()>),
}

/// The files to read ahead, and how they are read.
pub struct Prefetch {
    how: How,
}

enum How {
    /// Read when written: the files left, and the one open.
    Direct { files: std::vec::IntoIter<(usize, PathBuf)>, open: Option<fs::File> },
    /// Read ahead by a thread (which stops when this is dropped).
    Ahead(Box<Queue>),
}

impl Prefetch {
    /// Read the files `files` (their place in the backup, their path), in
    /// this order, holding up to `buffer` bytes read ahead (0: none).
    pub fn start(files: Vec<(usize, PathBuf)>, buffer: u64) -> Prefetch {
        if buffer == 0 || files.is_empty() {
            return Prefetch { how: How::Direct { files: files.into_iter(), open: None } };
        }
        let slots = ((buffer / CHUNK as u64) as usize).max(1);
        let (tx, rx) = sync_channel(slots);
        let stats = Arc::new(Stats::default());
        let theirs = stats.clone();
        // its lines go into the job's log, with the backup's
        let job = lto_scsi::log::current_job();
        let spawned = std::thread::Builder::new().name("read ahead".into()).spawn(move || {
            let _joined = lto_scsi::log::join_job(job);
            // the writer knows when it's done, also when this panics
            struct Finished(Arc<Stats>);
            impl Drop for Finished {
                fn drop(&mut self) {
                    self.0.finished.store(true, Ordering::Release);
                }
            }
            let finished = Finished(theirs);
            read_all(files, buffer, &tx, &finished.0)
        });
        let now = Instant::now();
        let queue = Queue {
            rx,
            done: false,
            stats,
            capacity: (slots * CHUNK) as u64,
            slots: slots as u64,
            taken: 0,
            tape_waited: Duration::ZERO,
            started: now,
            last: now,
            last_counts: Default::default(),
            rate: None,
            reading: (0.0, 0.0),
            measured: (now, 0, Duration::ZERO),
            pace: None,
            due: None,
            held: Duration::ZERO,
            last_held: Duration::ZERO,
            refilling: None,
            dry: 0,
            last_dry: 0,
        };
        let mut queue = Box::new(queue);
        if let Err(e) = spawned {
            // no thread: an empty queue, each file then fails to open and
            // the backup notes it; can't happen in practice
            log!("write: no thread to read ahead: {e}");
            queue.done = true;
        }
        Prefetch { how: How::Ahead(queue) }
    }

    /// The next file: its place in the backup and its metadata (or why it
    /// can't be opened). Its data comes from [`Self::reader`]. Data of the
    /// file before not read to its end is skipped. `None`: no files left.
    pub fn next_file(&mut self) -> Option<(usize, io::Result<fs::Metadata>)> {
        match &mut self.how {
            How::Direct { files, open } => {
                let (i, path) = files.next()?;
                *open = None;
                Some((
                    i,
                    fs::File::open(&path).and_then(|f| {
                        let m = f.metadata()?;
                        *open = Some(f);
                        Ok(m)
                    }),
                ))
            }
            How::Ahead(q) => loop {
                match q.recv()? {
                    Msg::Open(i, m) => return Some((i, m)),
                    _ => continue,
                }
            },
        }
    }

    /// The data of the file [`Self::next_file`] gave, to its end.
    pub fn reader(&mut self) -> FileData<'_> {
        FileData { p: self, chunk: Vec::new(), pos: 0, ended: false }
    }
}

/// How a file is left by the threads that open files ahead: why it can't
/// be opened; small, read whole (and why not to its end, if it couldn't
/// be); large, opened, for [`read_parallel`].
enum Opened {
    Failed(io::Error),
    Small(fs::Metadata, Vec<u8>, Option<io::Error>),
    Large(fs::Metadata, fs::File),
}

/// Opens `path`; a small file is read whole.
fn open_one(path: &std::path::Path) -> Opened {
    let (mut f, m) = match fs::File::open(path).and_then(|f| f.metadata().map(|m| (f, m))) {
        Ok(x) => x,
        Err(e) => return Opened::Failed(e),
    };
    if m.len() > SEGMENT as u64 {
        return Opened::Large(m, f);
    }
    let mut data = Vec::with_capacity(m.len() as usize);
    let failed = f.read_to_end(&mut data).err();
    Opened::Small(m, data, failed)
}

/// The reading thread: the files into the queue in order. [`OPENERS`]
/// threads open them (and read the small ones) up to [`FILES_AHEAD`] files
/// ahead, as many requests at once: one small file after the other waits
/// for each open and read in turn, a few MiB/s from a network share or a
/// disk that seeks. Large files are read by [`read_parallel`]. Until the
/// queue's other end is gone. `buffer`: the queue's size; the files read
/// ahead of it hold at most about a quarter of it more.
fn read_all(files: Vec<(usize, PathBuf)>, buffer: u64, tx: &SyncSender<Msg>, stats: &Stats) {
    use std::collections::BTreeMap;
    use std::sync::atomic::AtomicUsize;
    use std::sync::{Condvar, Mutex};
    struct Shared {
        done: BTreeMap<usize, Opened>,
        next_out: usize,
        stop: bool,
    }
    let ahead = ((buffer / 4 / SEGMENT as u64) as usize).clamp(2, FILES_AHEAD);
    let shared = Mutex::new(Shared { done: BTreeMap::new(), next_out: 0, stop: false });
    let changed = Condvar::new();
    let claim = AtomicUsize::new(0);
    let files = &files;
    std::thread::scope(|scope| {
        let mut openers = 0;
        for _ in 0..OPENERS.min(ahead).min(files.len()) {
            let (shared, changed, claim) = (&shared, &changed, &claim);
            let spawned = std::thread::Builder::new().name("read ahead file".into()).spawn_scoped(scope, move || loop {
                let n = claim.fetch_add(1, Ordering::Relaxed);
                if n >= files.len() {
                    return;
                }
                {
                    let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
                    while !g.stop && n >= g.next_out + ahead {
                        g = changed.wait(g).unwrap_or_else(|e| e.into_inner());
                    }
                    if g.stop {
                        return;
                    }
                }
                let o = open_one(&files[n].1);
                shared.lock().unwrap_or_else(|e| e.into_inner()).done.insert(n, o);
                changed.notify_all();
            });
            if spawned.is_err() {
                break;
            }
            openers += 1;
        }
        for (n, (i, path)) in files.iter().enumerate() {
            let o = if openers == 0 {
                open_one(path)
            } else {
                let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if let Some(o) = g.done.remove(&n) {
                        break o;
                    }
                    g = changed.wait(g).unwrap_or_else(|e| e.into_inner());
                }
            };
            if !send_file(*i, path, o, tx, stats) {
                break;
            }
            shared.lock().unwrap_or_else(|e| e.into_inner()).next_out = n + 1;
            changed.notify_all();
        }
        shared.lock().unwrap_or_else(|e| e.into_inner()).stop = true;
        changed.notify_all();
    });
}

/// One file into the queue: opened (or why not), its data, its end;
/// `false`: the writer is gone.
fn send_file(i: usize, path: &std::path::Path, o: Opened, tx: &SyncSender<Msg>, stats: &Stats) -> bool {
    match o {
        Opened::Failed(e) => send(tx, stats, Msg::Open(i, Err(e))),
        Opened::Large(m, f) => send(tx, stats, Msg::Open(i, Ok(m))) && read_parallel(path, f, tx, stats),
        Opened::Small(m, data, failed) => {
            send(tx, stats, Msg::Open(i, Ok(m))) && data.chunks(CHUNK).all(|rec| send_data(tx, stats, rec.to_vec())) && send(tx, stats, Msg::End(failed.map_or(Ok(()), Err)))
        }
    }
}

/// A record's data into the queue, counted before it goes (the writer
/// takes it off when it gets it), and the time waited for room; `false`:
/// the writer is gone.
fn send_data(tx: &SyncSender<Msg>, stats: &Stats, buf: Vec<u8>) -> bool {
    let n = buf.len() as u64;
    stats.queued.fetch_add(n, Ordering::Relaxed);
    stats.read.fetch_add(n, Ordering::Relaxed);
    let began = stats.base.elapsed().as_nanos() as u64;
    stats.waiting_since.store(began + 1, Ordering::Relaxed);
    let sent = send(tx, stats, Msg::Data(buf));
    let waited = (stats.base.elapsed().as_nanos() as u64).saturating_sub(began);
    stats.disk_waited_ns.fetch_add(waited, Ordering::Relaxed);
    stats.waiting_since.store(0, Ordering::Relaxed);
    sent
}

/// One segment of a file at `offset`: [`SEGMENT`] bytes, fewer at its end.
fn read_segment(f: &fs::File, offset: u64) -> io::Result<Vec<u8>> {
    #[cfg(unix)]
    use std::os::unix::fs::FileExt;
    #[cfg(windows)]
    use std::os::windows::fs::FileExt;
    let mut buf = vec![0u8; SEGMENT];
    let mut n = 0;
    while n < SEGMENT {
        #[cfg(windows)]
        let got = f.seek_read(&mut buf[n..], offset + n as u64);
        #[cfg(unix)]
        let got = f.read_at(&mut buf[n..], offset + n as u64);
        match got {
            Ok(0) => break,
            Ok(got) => n += got,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    buf.truncate(n);
    Ok(buf)
}

/// A large file's data into the queue, in order, read by [`READERS`]
/// threads at once, each with a handle of its own (Windows does one request
/// at a time on a handle), at most [`WINDOW`] segments ahead; then its end
/// (or why it couldn't be read to it). `first`: the handle it was opened
/// with. `false`: the writer is gone.
fn read_parallel(path: &std::path::Path, first: fs::File, tx: &SyncSender<Msg>, stats: &Stats) -> bool {
    use std::collections::BTreeMap;
    use std::sync::{Condvar, Mutex};
    // the segments read and not yet queued, and the next to queue
    struct Shared {
        done: BTreeMap<u64, io::Result<Vec<u8>>>,
        next_out: u64,
        stop: bool,
    }
    let shared = Mutex::new(Shared { done: BTreeMap::new(), next_out: 0, stop: false });
    let changed = Condvar::new();
    let claim = AtomicU64::new(0);
    // the first segment past the end: after a short read or an error
    let end = AtomicU64::new(u64::MAX);
    let mut first = Some(first);
    std::thread::scope(|scope| {
        let mut readers = 0;
        for _ in 0..READERS {
            let handle = first.take().map(Ok).unwrap_or_else(|| fs::File::open(path));
            let (shared, changed, claim, end) = (&shared, &changed, &claim, &end);
            // a reader that can't open the file leaves it to the others
            let Ok(f) = handle else { continue };
            let spawned = std::thread::Builder::new().name("read ahead segment".into()).spawn_scoped(scope, move || loop {
                let i = claim.fetch_add(1, Ordering::Relaxed);
                {
                    let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
                    while !g.stop && i >= g.next_out + WINDOW && i < end.load(Ordering::Acquire) {
                        g = changed.wait(g).unwrap_or_else(|e| e.into_inner());
                    }
                    if g.stop || i >= end.load(Ordering::Acquire) {
                        return;
                    }
                }
                let r = read_segment(&f, i * SEGMENT as u64);
                if !matches!(&r, Ok(b) if b.len() == SEGMENT) {
                    end.fetch_min(i + 1, Ordering::AcqRel);
                }
                shared.lock().unwrap_or_else(|e| e.into_inner()).done.insert(i, r);
                changed.notify_all();
            });
            if spawned.is_err() {
                break;
            }
            readers += 1;
        }
        if readers == 0 {
            return send(tx, stats, Msg::End(Err(io::Error::other("no thread to read the file"))));
        }
        // in order into the queue
        let mut i = 0u64;
        let writer_there = loop {
            let r = {
                let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if let Some(r) = g.done.remove(&i) {
                        break Some(r);
                    }
                    if i >= end.load(Ordering::Acquire) {
                        break None;
                    }
                    g = changed.wait(g).unwrap_or_else(|e| e.into_inner());
                }
            };
            let Some(r) = r else {
                break send(tx, stats, Msg::End(Ok(())));
            };
            match r {
                Err(e) => break send(tx, stats, Msg::End(Err(e))),
                Ok(buf) => {
                    let short = buf.len() < SEGMENT;
                    if !buf.chunks(CHUNK).all(|rec| send_data(tx, stats, rec.to_vec())) {
                        break false;
                    }
                    if short {
                        break send(tx, stats, Msg::End(Ok(())));
                    }
                }
            }
            i += 1;
            shared.lock().unwrap_or_else(|e| e.into_inner()).next_out = i;
            changed.notify_all();
        };
        shared.lock().unwrap_or_else(|e| e.into_inner()).stop = true;
        changed.notify_all();
        writer_there
    })
}

/// A message into the queue, counted before it goes (the writer takes it
/// off when it gets it); `false`: the writer is gone.
fn send(tx: &SyncSender<Msg>, stats: &Stats, m: Msg) -> bool {
    stats.messages.fetch_add(1, Ordering::Relaxed);
    tx.send(m).is_ok()
}

/// One file's data, from the queue (or the disk).
pub struct FileData<'a> {
    p: &'a mut Prefetch,
    chunk: Vec<u8>,
    pos: usize,
    ended: bool,
}

impl Read for FileData<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let How::Direct { open, .. } = &mut self.p.how {
            return match open {
                Some(f) => f.read(buf),
                None => Ok(0),
            };
        }
        loop {
            if self.pos < self.chunk.len() {
                let n = buf.len().min(self.chunk.len() - self.pos);
                buf[..n].copy_from_slice(&self.chunk[self.pos..self.pos + n]);
                self.pos += n;
                return Ok(n);
            }
            if self.ended {
                return Ok(0);
            }
            let How::Ahead(q) = &mut self.p.how else { unreachable!() };
            match q.recv() {
                Some(Msg::Data(d)) => {
                    q.pace(d.len());
                    q.taken += d.len() as u64;
                    self.chunk = d;
                    self.pos = 0;
                }
                Some(Msg::End(r)) => {
                    self.ended = true;
                    r?;
                }
                Some(Msg::Open(..)) => return Err(io::Error::other("read ahead: a file's data is missing")),
                None => return Err(io::Error::other("read ahead: the reading stopped")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pace keeps the queue about half full: the disk's speed at half,
    /// a little faster fuller, a little slower emptier; nothing held back
    /// for a disk too slow to pace for.
    #[test]
    fn pace_follows_the_disk() {
        let mb = 1024.0 * 1024.0;
        assert_eq!(pace(78.0 * mb, 0.5), Some(78.0 * mb));
        assert!(pace(78.0 * mb, 0.7).unwrap() > 78.0 * mb);
        assert!(pace(78.0 * mb, 0.3).unwrap() < 78.0 * mb);
        // gently: 0.8 to 1.2 times the disk's speed
        assert!((pace(78.0 * mb, 0.0).unwrap() - 0.8 * 78.0 * mb).abs() < 1.0);
        assert!((pace(78.0 * mb, 0.9).unwrap() - 1.16 * 78.0 * mb).abs() < 1.0);
        // full: the disk is ahead, nothing held back
        assert_eq!(pace(78.0 * mb, 1.0), None);
        assert_eq!(pace(45.0 * mb, 0.0), Some(MIN_PACE));
        assert_eq!(pace(20.0 * mb, 0.5), None);
    }

    /// A slow tape behind a fast disk: the disk waits for room nearly all
    /// the time, yet it is measured as fast as it reads, so the pace stays
    /// above what the tape takes and never holds it back (measured by what
    /// came through, it would pace the tape down to its own speed for good).
    #[test]
    fn a_slow_tape_is_not_paced_to_itself() {
        let dir = std::env::temp_dir().join(format!("lto-prefetch-slow-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("big");
        fs::write(&file, vec![7u8; 64 << 20]).unwrap();
        let mut p = Prefetch::start(vec![(0, file)], 4 << 20);
        assert!(p.next_file().unwrap().1.is_ok());
        let mut r = p.reader();
        let mut buf = vec![0u8; CHUNK];
        let began = Instant::now();
        let mut took = 0u64;
        // the tape: 512 KB every 20 ms, ~25 MiB/s
        while began.elapsed() < Duration::from_millis(2500) {
            r.read_exact(&mut buf).unwrap();
            took += CHUNK as u64;
            std::thread::sleep(Duration::from_millis(20));
        }
        let tape = took as f64 / began.elapsed().as_secs_f64();
        drop(r);
        let How::Ahead(q) = &p.how else { panic!("read ahead") };
        let rate = q.rate.expect("measured");
        assert!(rate > 3.0 * tape, "disk measured at {:.0} MiB/s, the tape took {:.0} MiB/s", rate / 1048576.0, tape / 1048576.0);
        assert!(q.held < Duration::from_millis(200), "held back {:?}", q.held);
        drop(p);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Many small files, opened by several threads at once, come back in
    /// order and whole, with large ones among them.
    #[test]
    fn many_small_files_keep_their_order() {
        let dir = std::env::temp_dir().join(format!("lto-prefetch-many-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut files = Vec::new();
        for i in 0..300usize {
            let n = if i % 50 == 7 { SEGMENT + 3 } else { (i * 977) % (CHUNK + 100) };
            let p = dir.join(format!("f{i}"));
            fs::write(&p, (0..n).map(|j| (j + i) as u8).collect::<Vec<_>>()).unwrap();
            files.push((i, p));
        }
        for buffer in [CHUNK as u64, 8 << 20, 1 << 30] {
            let mut p = Prefetch::start(files.clone(), buffer);
            let mut next = 0;
            while let Some((i, m)) = p.next_file() {
                assert_eq!(i, next, "buffer {buffer}");
                assert!(m.is_ok());
                let mut data = Vec::new();
                p.reader().read_to_end(&mut data).unwrap();
                assert_eq!(data, fs::read(&files[i].1).unwrap(), "buffer {buffer}, file {i}");
                next += 1;
            }
            assert_eq!(next, files.len());
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// Files read ahead come back whole and in order, with a file that
    /// can't be opened in between and a file left unread skipped; with no
    /// buffer, the same.
    #[test]
    fn files_come_back_whole_and_in_order() {
        let dir = std::env::temp_dir().join(format!("lto-prefetch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // the last two read by several threads: a segment's multiple, and not
        let sizes = [0usize, 10, CHUNK, CHUNK * 2 + 7, 3, SEGMENT * 2, SEGMENT * 3 + CHUNK + 7];
        let mut files = Vec::new();
        for (i, n) in sizes.iter().enumerate() {
            let p = dir.join(format!("f{i}"));
            fs::write(&p, (0..*n).map(|j| (j * 31 + i) as u8).collect::<Vec<_>>()).unwrap();
            files.push((i * 2, p));
        }
        files.insert(2, (99, dir.join("missing")));
        for buffer in [0u64, CHUNK as u64, 64 << 20] {
            let mut p = Prefetch::start(files.clone(), buffer);
            let mut seen = Vec::new();
            while let Some((i, m)) = p.next_file() {
                if i == 99 {
                    assert!(m.is_err());
                    seen.push(i);
                    continue;
                }
                assert!(m.is_ok());
                // the third file (CHUNK long) is left unread: skipped
                if i == 4 {
                    seen.push(i);
                    continue;
                }
                let mut data = Vec::new();
                p.reader().read_to_end(&mut data).unwrap();
                assert_eq!(data, fs::read(dir.join(format!("f{}", i / 2))).unwrap(), "buffer {buffer}, file {i}");
                seen.push(i);
            }
            assert_eq!(seen, [0, 2, 99, 4, 6, 8, 10, 12], "buffer {buffer}");
            // the counts: all read, all handed out but the file skipped,
            // nothing left queued; the status line can be written
            if let How::Ahead(q) = &mut p.how {
                let all: u64 = sizes.iter().map(|n| *n as u64).sum();
                assert_eq!(q.stats.read.load(Ordering::Relaxed), all);
                assert_eq!(q.taken, all - CHUNK as u64);
                assert_eq!(q.stats.queued.load(Ordering::Relaxed), 0);
                q.status();
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
