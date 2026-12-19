//! Backing up a folder (or items selected in it) onto tapes: everything,
//! or only the files whose Archive attribute is set, into a dated folder
//! on each tape used. Each tape's files can be read back right after they
//! are written and compared with the files on disk; an archive then
//! deletes from disk the files found the same.
//! When a tape is full the backup goes on with the next tape ticked, then
//! with tapes from the pool (the catalog's tapes whose settings let them
//! take the backup: see [`Archive::pool_tape`]), then with tapes the person
//! chooses from those in the libraries and drives ([`Ui::new_tapes`]). When a tape fails (it
//! can't be read or written), the person can go on with another one: what
//! that tape's index doesn't hold is written again there.

use std::collections::{BTreeSet, VecDeque};

use super::*;
use crate::prefetch::Prefetch;

/// What to back up, and what to do afterwards.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BackupOptions {
    /// Only files whose Archive attribute is set (changed since the last
    /// backup that cleared it).
    pub archive_only: bool,
    /// Clear the Archive attribute of each file once it is on a tape (its
    /// index written), so the next archive-only backup leaves it out.
    pub clear_archive: bool,
    /// Where the index written every [`COMMIT_EVERY`] goes. The index at
    /// the end of each tape always goes into both partitions.
    pub interim_index: InterimIndex,
    /// Read each tape's files back right after they are written (once its
    /// index is written), comparing them with the files on disk.
    pub verify: bool,
    /// An archive: at the end, the files on the tapes leave the disk
    /// ([`delete_source`]).
    pub delete: DeleteSource,
    /// Bytes of the next files read from disk ahead of the tape, while it
    /// writes (0: each file is read when it is written).
    pub read_ahead: u64,
    /// The folder on the tapes may already be on a tape: the backup goes
    /// into it, replacing its files of the same names (a name chosen
    /// without the date, for that). Otherwise a tape that already holds it
    /// isn't written: two backups never share a folder by chance.
    pub replace: bool,
    /// Days the data written is kept (0: as the tapes' own settings say):
    /// each tape written keeps at least this retention (a longer one it has
    /// stays), so it isn't erased before it runs out, and is overwritable
    /// by itself afterwards. Set before the first file goes onto the tape,
    /// so a job cut short leaves what it wrote kept too.
    pub retention_days: u32,
    /// The person confirmed that the tapes given which hold no LTFS volume
    /// are formatted, each when its turn comes ([`Archive::unformatted`]).
    /// Otherwise such a tape is refused before anything is done.
    pub format: bool,
}

impl BackupOptions {
    /// What the job is called in the log: `archive` when the files leave
    /// the disk, else `backup`.
    pub fn job(&self) -> &'static str {
        if self.delete == DeleteSource::Keep {
            "backup"
        } else {
            "archive"
        }
    }
}

/// What an archive does with the files on disk once they are on the tapes:
/// those read back the same are deleted (an archive always reads them back:
/// [`BackupOptions::verify`] is turned on for it), and the folders left
/// empty. A file is deleted only while it is the very file that was read
/// back (the same file on the same volume, its size and time unchanged),
/// and only when the tape holds all of it: a file with alternate data
/// streams (which LTFS doesn't keep) stays.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DeleteSource {
    /// Kept: a backup.
    #[default]
    Keep,
    /// Deleted without asking.
    Auto,
    /// Deleted once the person confirms ([`Ui::confirm_delete`]).
    Ask,
}

/// Where a backup writes the index it writes along the way (every
/// [`COMMIT_EVERY`]), so a failure loses at most that much.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum InterimIndex {
    /// At the end of the data only, as LTFS does while a volume is
    /// mounted: a few seconds, the tape doesn't move.
    #[default]
    DataPartition,
    /// Into the index partition too: the tape moves to the index partition
    /// and back each time (a minute or two); other LTFS programs find the
    /// newest index there even without a recovery.
    BothPartitions,
}

impl InterimIndex {
    /// As kept in settings: `data` or `both`.
    pub fn key(self) -> &'static str {
        match self {
            InterimIndex::DataPartition => "data",
            InterimIndex::BothPartitions => "both",
        }
    }

    /// From settings; anything else is the default.
    pub fn from_key(k: &str) -> InterimIndex {
        if k.trim().eq_ignore_ascii_case("both") {
            InterimIndex::BothPartitions
        } else {
            InterimIndex::DataPartition
        }
    }
}

/// What went onto one tape.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TapeDone {
    pub barcode: String,
    pub files: u64,
    pub bytes: u64,
}

/// How a backup went.
#[derive(Debug, Clone, Default)]
pub struct BackupReport {
    /// The folder on the tapes (`Backup 2026-11-14 15.30\Documents`).
    pub set: String,
    /// The tapes written, in order.
    pub tapes: Vec<TapeDone>,
    /// Files larger than a whole tape: left out (their Archive attribute
    /// stays set).
    pub too_big: Vec<PathBuf>,
    /// Files and folders that couldn't be read, with why.
    pub unreadable: Vec<(PathBuf, String)>,
    /// Files whose Archive attribute couldn't be cleared, or were changed
    /// while they were written (theirs is left set).
    pub not_cleared: Vec<PathBuf>,
    /// Stopped by the person; what was written is on the tapes.
    pub cancelled: bool,
    /// Tapes that failed during the backup, with why; the backup went on
    /// with others (or stopped: [`Self::error`]).
    pub failed_tapes: Vec<(String, String)>,
    /// Tapes the person chose that weren't used, and why (those that failed
    /// are in [`Self::failed_tapes`]).
    pub not_used: Vec<(String, WhyNot)>,
    /// Why the backup stopped before everything was written, other than
    /// the person's Cancel; what was written is on the tapes.
    pub error: Option<String>,
    /// Folders found to back up (the folder itself not counted).
    pub total_folders: u64,
    /// Files and bytes found to back up.
    pub total_files: u64,
    pub total_bytes: u64,
    /// The files on the tapes: each in a tape index that was written.
    pub on_tapes: Vec<FileDone>,
    /// The files were read back ([`BackupOptions::verify`]).
    pub checked: bool,
    /// With [`BackupOptions::verify`]: the files read back from the tapes
    /// and found the same as on disk.
    pub verified: Vec<FileDone>,
    /// With [`BackupOptions::verify`]: files written but read back
    /// differently, or not at all, with why.
    pub verify_failed: Vec<(PathBuf, String)>,
    /// The folders on disk that went onto the tapes (not the folder backed
    /// up itself): those left empty go when the files are deleted.
    pub folders: Vec<PathBuf>,
    /// The folders that stay whatever is deleted: the folder backed up, or
    /// the folders the items backed up are in. Nothing outside them goes.
    pub keep_folders: Vec<PathBuf>,
    /// With [`BackupOptions::delete`]: what deleting did.
    pub deleted: Option<DeleteReport>,
}

/// A file on a tape (or read back from it and found the same as on disk),
/// with its size and modification time then: it is deleted only while it
/// still has them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDone {
    pub path: PathBuf,
    pub length: u64,
    pub modified: Option<std::time::SystemTime>,
    /// Which file it was when it was read back (its volume and file
    /// number): it is deleted only while the path leads to that file.
    /// `None`: not read back, never deleted.
    pub id: Option<FileId>,
}

/// A file's identity on disk: (volume serial number, file number).
pub type FileId = (u64, u64);

/// The identity of the open file `f`.
#[cfg(windows)]
pub(crate) fn file_id(f: &fs::File) -> Option<FileId> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION};
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(f.as_raw_handle() as _, &mut info) } == 0 {
        return None;
    }
    Some((info.dwVolumeSerialNumber as u64, (info.nFileIndexHigh as u64) << 32 | info.nFileIndexLow as u64))
}

#[cfg(unix)]
pub(crate) fn file_id(f: &fs::File) -> Option<FileId> {
    use std::os::unix::fs::MetadataExt;
    f.metadata().ok().map(|m| (m.dev(), m.ino()))
}

#[cfg(not(any(windows, unix)))]
pub(crate) fn file_id(_: &fs::File) -> Option<FileId> {
    None
}

/// Why a file to delete was kept.
enum Kept {
    /// Not the file read back any more (another file, size or time).
    Changed,
    /// It can't go: why.
    Failed(String),
}

/// The names of the data streams of the open file other than its main one
/// (`None`: the file system doesn't say, it has none).
#[cfg(windows)]
fn other_streams(f: &fs::File) -> io::Result<Vec<String>> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{ERROR_HANDLE_EOF, ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED};
    use windows_sys::Win32::Storage::FileSystem::{FileStreamInfo, GetFileInformationByHandleEx};
    // FILE_STREAM_INFO entries: next offset (u32), name length (u32), size
    // (i64), allocation size (i64), the name (UTF-16)
    let mut buf = vec![0u64; 8192];
    let ok = unsafe { GetFileInformationByHandleEx(f.as_raw_handle() as _, FileStreamInfo, buf.as_mut_ptr().cast(), (buf.len() * 8) as u32) };
    if ok == 0 {
        let e = io::Error::last_os_error();
        return match e.raw_os_error().map(|c| c as u32) {
            // no stream at all (a folder without named streams)
            Some(ERROR_HANDLE_EOF) => Ok(Vec::new()),
            // a file system that has no named streams (FAT, exFAT): none;
            // one that has them but didn't list them: nobody knows
            Some(ERROR_INVALID_PARAMETER | ERROR_INVALID_FUNCTION | ERROR_NOT_SUPPORTED) if !named_streams_possible(f)? => Ok(Vec::new()),
            _ => Err(e),
        };
    }
    let bytes: &[u8] = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast(), buf.len() * 8) };
    let mut out = Vec::new();
    let mut at = 0usize;
    while at + 24 <= bytes.len() {
        let next = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
        let len = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap()) as usize;
        let end = (at + 24 + len).min(bytes.len());
        let name: Vec<u16> = bytes[at + 24..end].as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
        let name = String::from_utf16_lossy(&name);
        if name != "::$DATA" {
            out.push(name);
        }
        if next == 0 {
            break;
        }
        at += next;
    }
    Ok(out)
}

/// Whether the file system the open file `f` is on can hold named data
/// streams (NTFS, ReFS…).
#[cfg(windows)]
fn named_streams_possible(f: &fs::File) -> io::Result<bool> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationByHandleW;
    const FILE_NAMED_STREAMS: u32 = 0x0004_0000;
    let mut flags = 0u32;
    if unsafe { GetVolumeInformationByHandleW(f.as_raw_handle() as _, std::ptr::null_mut(), 0, std::ptr::null_mut(), std::ptr::null_mut(), &mut flags, std::ptr::null_mut(), 0) }
        == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(flags & FILE_NAMED_STREAMS != 0)
}

/// Remove the empty folder `dir` that went onto the tapes: not a link or
/// a junction, and only without named data streams (a folder can have
/// them on NTFS, and the tape doesn't hold them); when its streams can't be
/// listed, it stays. Removed through the handle it was checked on.
#[cfg(windows)]
fn remove_dir_checked(dir: &Path) -> std::result::Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::MetadataExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FileDispositionInfo, SetFileInformationByHandle, DELETE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
    let h = unsafe {
        CreateFileW(
            wide.as_ptr(),
            DELETE | FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error().to_string());
    }
    let d = unsafe { fs::File::from_raw_handle(h as _) };
    let m = d.metadata().map_err(|e| e.to_string())?;
    if !m.is_dir() || m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err("it isn't a folder any more (a link or a junction)".into());
    }
    match other_streams(&d) {
        Ok(s) if s.is_empty() => {}
        Ok(s) => return Err(format!("it has data streams the tape doesn't hold ({})", s.join(", "))),
        Err(e) => return Err(format!("its data streams can't be listed: {e}")),
    }
    let del = FILE_DISPOSITION_INFO { DeleteFile: 1 };
    // fails when it isn't empty: then it stays
    if unsafe {
        SetFileInformationByHandle(d.as_raw_handle() as _, FileDispositionInfo, (&del as *const FILE_DISPOSITION_INFO).cast(), std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32)
    } == 0
    {
        return Err(io::Error::last_os_error().to_string());
    }
    Ok(())
}

#[cfg(not(windows))]
fn remove_dir_checked(dir: &Path) -> std::result::Result<(), String> {
    if fs::symlink_metadata(dir).map_err(|e| e.to_string())?.file_type().is_symlink() {
        return Err("it is a link".into());
    }
    fs::remove_dir(dir).map_err(|e| e.to_string())
}

/// Delete `v`'s file, only while it is the file read back: opened without
/// following a link, its identity, size and time checked on that handle,
/// and deleted through it (no other file can take its place meanwhile).
#[cfg(windows)]
fn delete_checked(v: &FileDone) -> std::result::Result<(), Kept> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::MetadataExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FileBasicInfo, FileDispositionInfo, SetFileInformationByHandle, DELETE, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_BASIC_INFO, FILE_DISPOSITION_INFO, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_WRITE_ATTRIBUTES, OPEN_EXISTING,
    };
    let Some(want) = v.id else { return Err(Kept::Failed("it wasn't read back from the tape".into())) };
    let wide: Vec<u16> = v.path.as_os_str().encode_wide().chain(Some(0)).collect();
    // no one may write it while it is checked and deleted
    let h = unsafe {
        CreateFileW(
            wide.as_ptr(),
            DELETE | FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        let e = io::Error::last_os_error();
        return Err(if e.kind() == io::ErrorKind::NotFound { Kept::Changed } else { Kept::Failed(e.to_string()) });
    }
    let f = unsafe { fs::File::from_raw_handle(h as _) };
    let m = f.metadata().map_err(|e| Kept::Failed(e.to_string()))?;
    if m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 || !m.is_file() || m.len() != v.length || m.modified().ok() != v.modified || file_id(&f) != Some(want) {
        return Err(Kept::Changed);
    }
    // the tape holds the main stream only: one more, and the file stays
    match other_streams(&f) {
        Ok(s) if s.is_empty() => {}
        Ok(s) => return Err(Kept::Failed(format!("it has alternate data streams the tape doesn't hold ({})", s.join(", ")))),
        Err(e) => return Err(Kept::Failed(format!("its data streams can't be listed: {e}"))),
    }
    // a read-only file goes too: it is on the tapes
    let attrs = m.file_attributes();
    if attrs & FILE_ATTRIBUTE_READONLY != 0 {
        let rest = attrs & !FILE_ATTRIBUTE_READONLY;
        let mut basic: FILE_BASIC_INFO = unsafe { std::mem::zeroed() };
        basic.FileAttributes = if rest == 0 { FILE_ATTRIBUTE_NORMAL } else { rest };
        unsafe { SetFileInformationByHandle(f.as_raw_handle() as _, FileBasicInfo, (&basic as *const FILE_BASIC_INFO).cast(), std::mem::size_of::<FILE_BASIC_INFO>() as u32) };
    }
    let del = FILE_DISPOSITION_INFO { DeleteFile: 1 };
    if unsafe {
        SetFileInformationByHandle(f.as_raw_handle() as _, FileDispositionInfo, (&del as *const FILE_DISPOSITION_INFO).cast(), std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32)
    } == 0
    {
        return Err(Kept::Failed(io::Error::last_os_error().to_string()));
    }
    // gone once the handle is closed
    drop(f);
    Ok(())
}

/// Delete `v`'s file, only while it is the file read back. Unlike Windows,
/// std can't delete through an open file: the file is checked on its open
/// descriptor (identity, size, time), then the path, looked at last and
/// without following a link, must still name that very file (device and
/// inode), and it is removed by path. Only the instant between that look
/// and the removal is open: a file put in its place then is deleted (the
/// tape's copy is unaffected).
#[cfg(not(windows))]
fn delete_checked(v: &FileDone) -> std::result::Result<(), Kept> {
    let Some(want) = v.id else { return Err(Kept::Failed("it wasn't read back from the tape".into())) };
    let f = fs::File::open(&v.path).map_err(|_| Kept::Changed)?;
    let m = f.metadata().map_err(|e| Kept::Failed(e.to_string()))?;
    if !m.is_file() || m.len() != v.length || m.modified().ok() != v.modified || file_id(&f) != Some(want) {
        return Err(Kept::Changed);
    }
    let now = fs::symlink_metadata(&v.path).map_err(|_| Kept::Changed)?;
    if now.file_type().is_symlink() || path_id(&now) != Some(want) {
        return Err(Kept::Changed);
    }
    fs::remove_file(&v.path).map_err(|e| Kept::Failed(e.to_string()))
}

#[cfg(unix)]
fn path_id(m: &fs::Metadata) -> Option<FileId> {
    use std::os::unix::fs::MetadataExt;
    Some((m.dev(), m.ino()))
}

#[cfg(not(any(windows, unix)))]
fn path_id(_: &fs::Metadata) -> Option<FileId> {
    None
}

/// What deleting the files on the tapes from disk did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeleteReport {
    pub files: u64,
    pub bytes: u64,
    pub folders: u64,
    /// Changed since they were checked (size or time): kept.
    pub changed: Vec<PathBuf>,
    /// Couldn't be deleted, with why.
    pub failed: Vec<(PathBuf, String)>,
    /// Stopped (Cancel): how many of the files to delete weren't reached.
    /// They stay, on disk and on the tapes, and no folder was removed.
    pub stopped: Option<u64>,
}

/// Delete from disk the files of a backup that are safe on the tapes
/// ([`BackupReport::deletable`]), for good (an archive frees the disk; the
/// Recycle Bin wouldn't), then the folders that went onto the tapes and
/// are left empty. A file changed since it was written or checked is kept,
/// and so are [`BackupReport::keep_folders`]. `progress(files done, of)`;
/// false stops it.
pub fn delete_source(report: &BackupReport, progress: &mut dyn FnMut(u64, u64) -> bool) -> DeleteReport {
    let files = report.deletable();
    log!("job: delete the {} files of \"{}\" {} from disk", files.len(), report.set, if report.checked { "read back the same from the tapes" } else { "on the tapes" });
    let mut out = DeleteReport::default();
    let total = files.len() as u64;
    // only inside the folders backed up (or the items' folders), never those
    let keep = &report.keep_folders;
    let inside = |d: &Path| !keep.iter().any(|k| k == d) && keep.iter().any(|k| d.starts_with(k));
    // the folders to remove once empty: those on the tapes, and those the
    // files deleted were in
    let mut folders: BTreeSet<PathBuf> = report.folders.iter().filter(|f| inside(f)).cloned().collect();
    for (i, v) in files.iter().enumerate() {
        if !progress(i as u64, total) {
            out.stopped = Some(total - i as u64);
            log!("delete: STOPPED after {} files; {} not reached, and no folder is removed", out.files, total - i as u64);
            break;
        }
        let mut dir = v.path.parent();
        while let Some(d) = dir.filter(|d| inside(d)) {
            folders.insert(d.to_path_buf());
            dir = d.parent();
        }
        match delete_checked(v) {
            Ok(()) => {
                log!("delete: \"{}\"", v.path.display());
                out.files += 1;
                out.bytes += v.length;
            }
            Err(Kept::Changed) => {
                log!("delete: \"{}\" changed since it was written or checked (or is another file now): kept", v.path.display());
                out.changed.push(v.path.clone());
            }
            Err(Kept::Failed(e)) => {
                log!("delete: \"{}\" kept: {e}", v.path.display());
                out.failed.push((v.path.clone(), e));
            }
        }
    }
    // the deepest first; a folder with anything left in it stays. Once
    // stopped, nothing more goes, folders neither
    let mut folders: Vec<PathBuf> = if out.stopped.is_some() { Vec::new() } else { folders.into_iter().collect() };
    folders.sort_by_key(|f| std::cmp::Reverse(f.components().count()));
    for f in folders {
        if !progress(total, total) {
            out.stopped = Some(0);
            log!("delete: STOPPED before the folders left empty were all removed");
            break;
        }
        match remove_dir_checked(&f) {
            Ok(()) => {
                log!("delete: folder \"{}\"", f.display());
                out.folders += 1;
            }
            Err(why) => log!("delete: folder \"{}\" stays: {why}", f.display()),
        }
    }
    log!("delete done: {} files ({}), {} folders; changed {}, failed {}", out.files, lto_scsi::log::bytes(out.bytes), out.folders, out.changed.len(), out.failed.len());
    out
}

impl BackupReport {
    /// Files and bytes written.
    pub fn written(&self) -> (u64, u64) {
        self.tapes.iter().fold((0, 0), |(f, b), t| (f + t.files, b + t.bytes))
    }

    /// Files and bytes found the same on the tapes as on disk.
    pub fn verified_size(&self) -> (u64, u64) {
        (self.verified.len() as u64, self.verified.iter().map(|v| v.length).sum())
    }

    /// The files an archive deletes from disk: those read back the same.
    /// Without the check, none: being in a tape's index doesn't prove the
    /// tape gives them back.
    pub fn deletable(&self) -> &[FileDone] {
        if self.checked {
            &self.verified
        } else {
            &[]
        }
    }

    /// Files and bytes of [`Self::deletable`].
    pub fn deletable_size(&self) -> (u64, u64) {
        let d = self.deletable();
        (d.len() as u64, d.iter().map(|v| v.length).sum())
    }
}

/// Why a tape can't be chosen for a backup whose tapes are full.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WhyNot {
    /// It holds files, and its settings (or its retention) don't let them
    /// be erased.
    HasFiles,
    /// No room for the next file, or this job filled it.
    Full,
    /// The backup's folder is already on it, from another backup.
    SameFolder,
    /// Its settings say it takes no new files.
    NotAppendable,
    WriteProtected,
    /// The catalog holds something against it.
    Damaged,
    /// More than one cartridge carries its barcode.
    Duplicate,
    /// It failed in this job.
    Failed,
    /// It isn't in a library or drive (any more).
    Gone,
    /// It has to be formatted, and the person didn't confirm that.
    NotConfirmed,
}

/// Whether a tape can be chosen for a backup whose tapes are full.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fit {
    /// An LTFS volume the backup is added to; nothing is erased.
    Ready,
    /// Blank, in another format, or never read: formatted once the person
    /// confirmed it, if it holds no files.
    Unformatted,
    No(WhyNot),
}

/// A tape in the libraries and drives, as offered to the person.
#[derive(Debug, Clone)]
pub struct OfferedTape {
    pub tape: Tape,
    /// The catalog is sure about it ([`Archive::sure_of`]).
    pub sure: bool,
    pub fit: Fit,
}

/// The tapes in the libraries and drives now (no cleaning cartridges).
#[derive(Debug, Clone, Default)]
pub struct Offers {
    pub tapes: Vec<OfferedTape>,
    /// A library is still taking in what was put into it: more may come.
    pub busy: bool,
    pub places: Places,
}

/// A backup's tapes are full: what [`Ui::new_tapes`] is asked.
pub struct NewTapes<'a> {
    /// Bytes still to back up.
    pub left: u64,
    /// Tapes chosen before that weren't used, and why.
    pub refused: &'a [(String, WhyNot)],
    /// Look at the libraries and drives; `true` has the libraries scan
    /// every barcode again first (minutes).
    pub look: &'a dyn Fn(bool) -> Result<Offers>,
}

/// The person's answer to [`Ui::new_tapes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TapesAnswer {
    /// Go on with these, in barcode order. `format`: the person confirmed
    /// that the unformatted ones among them are formatted.
    Use { tapes: Vec<String>, format: bool },
    /// Stop the backup.
    Stop,
}

/// How a tape from the pool is used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum PoolUse {
    /// An LTFS volume with room: the backup is added to it.
    Append,
    /// Its files may be erased (overwritable, retention run out): formatted
    /// once the person confirms.
    Reuse,
}

/// How long to write before the index is written, so a failure (power, a
/// crash) loses at most this much of what is on the tape.
pub const COMMIT_EVERY: u64 = 100 * 1024 * 1024 * 1024;

#[cfg(test)]
thread_local! {
    /// Tests write the interim index sooner.
    pub(crate) static TEST_COMMIT_EVERY: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

fn commit_every() -> u64 {
    #[cfg(test)]
    if let Some(n) = TEST_COMMIT_EVERY.with(|c| c.get()) {
        return n;
    }
    COMMIT_EVERY
}

/// The folder on the tapes for a backup of `src` now:
/// `Backup YYYY-MM-DD HH.MM.SS\<folder name>` (a drive's root: its letter).
pub fn backup_set_name(src: &Path) -> String {
    set_name("Backup", src)
}

/// As [`backup_set_name`], for an archive: `Archive YYYY-MM-DD HH.MM.SS\<folder name>`.
pub fn archive_set_name(src: &Path) -> String {
    set_name("Archive", src)
}

fn set_name(kind: &str, src: &Path) -> String {
    set_folder(&format!("{kind} {}", local_stamp()), src)
}

/// `name` with the local date and time: `name YYYY-MM-DD HH.MM.SS`.
pub fn dated(name: &str) -> String {
    format!("{name} {}", local_stamp())
}

/// The folder on the tapes for `src` under the folder `top`:
/// `top\<folder name>` (a drive's root: its letter).
pub fn set_folder(top: &str, src: &Path) -> String {
    let name = src
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .or_else(|| src.to_string_lossy().chars().find(|c| c.is_ascii_alphabetic()).map(|c| c.to_ascii_uppercase().to_string()))
        .unwrap_or_else(|| "backup".into());
    format!("{top}\\{name}")
}

/// The local date and time to the second, `YYYY-MM-DD HH.MM.SS` (dots:
/// `:` can't be in a name): two backups started in the same minute get
/// folders of their own.
#[cfg(windows)]
fn local_stamp() -> String {
    let mut t = unsafe { std::mem::zeroed::<windows_sys::Win32::Foundation::SYSTEMTIME>() };
    unsafe { windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut t) };
    format!("{:04}-{:02}-{:02} {:02}.{:02}.{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

/// Elsewhere: UTC.
#[cfg(not(windows))]
fn local_stamp() -> String {
    let s = Time::now().to_string();
    format!("{} {}", &s[..10], s[11..19].replace(':', "."))
}

/// Whether the file's Archive attribute is set.
#[cfg(windows)]
fn has_archive(m: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    m.file_attributes() & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_ARCHIVE != 0
}

#[cfg(not(windows))]
fn has_archive(_: &fs::Metadata) -> bool {
    true
}

/// Clear the file's Archive attribute.
#[cfg(windows)]
pub fn clear_archive(path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{GetFileAttributesW, SetFileAttributesW, FILE_ATTRIBUTE_ARCHIVE, INVALID_FILE_ATTRIBUTES};
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let a = unsafe { GetFileAttributesW(wide.as_ptr()) };
    if a == INVALID_FILE_ATTRIBUTES {
        return Err(io::Error::last_os_error());
    }
    if a & FILE_ATTRIBUTE_ARCHIVE != 0 && unsafe { SetFileAttributesW(wide.as_ptr(), a & !FILE_ATTRIBUTE_ARCHIVE) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn clear_archive(_: &Path) -> io::Result<()> {
    Ok(())
}

/// Set the file's Archive attribute (tests; a person's "it changed").
#[cfg(windows)]
pub fn set_archive(path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{GetFileAttributesW, SetFileAttributesW, FILE_ATTRIBUTE_ARCHIVE, INVALID_FILE_ATTRIBUTES};
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let a = unsafe { GetFileAttributesW(wide.as_ptr()) };
    if a == INVALID_FILE_ATTRIBUTES || unsafe { SetFileAttributesW(wide.as_ptr(), a | FILE_ATTRIBUTE_ARCHIVE) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn set_archive(_: &Path) -> io::Result<()> {
    Ok(())
}

/// Whether the file's Archive attribute is set (tests, ltocat).
pub fn archive_set(path: &Path) -> io::Result<bool> {
    Ok(has_archive(&fs::metadata(path)?))
}

/// Something to back up: a folder (`size` None) or a file. `rel` is its
/// path under the folder backed up, `\`-separated ("" for the folder itself).
struct Entry {
    disk: PathBuf,
    rel: String,
    size: Option<u64>,
}

/// The items `items` (files, and folders with everything in them, from
/// anywhere), as [`scan`] takes what is in a folder: each under its own
/// name (a drive's root: its letter), made unique (`name (2)`). `roots`:
/// the names given, and the items.
fn scan_items(items: &[PathBuf], archive_only: bool, out: &mut Vec<Entry>, unreadable: &mut Vec<(PathBuf, String)>, roots: &mut BTreeMap<String, PathBuf>) {
    let mut items: Vec<&PathBuf> = items.iter().collect();
    items.sort();
    items.dedup();
    for p in items {
        let disk = p.clone();
        let base = p
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .or_else(|| p.to_string_lossy().chars().find(|c| c.is_ascii_alphabetic()).map(|c| c.to_ascii_uppercase().to_string()))
            .unwrap_or_else(|| "item".into());
        let taken = |n: &str| roots.keys().any(|k| k.eq_ignore_ascii_case(n));
        let mut name = base.clone();
        let mut i = 2;
        while taken(&name) {
            name = format!("{base} ({i})");
            i += 1;
        }
        roots.insert(name.clone(), disk.clone());
        let meta = match fs::symlink_metadata(&disk) {
            Ok(m) => m,
            Err(e) => {
                unreadable.push((disk, e.to_string()));
                continue;
            }
        };
        if meta.is_dir() {
            if !archive_only || has_archive(&meta) {
                out.push(Entry { disk: disk.clone(), rel: name.clone(), size: None });
            }
            scan(&disk, &name, archive_only, out, unreadable);
        } else if meta.is_file() && (!archive_only || has_archive(&meta)) {
            out.push(Entry { disk, rel: name, size: Some(meta.len()) });
        }
    }
}

/// The folders (each, with everything) and files under `dir`, in name
/// order, folders before what is in them. Links are left out; what can't be
/// read is noted and left out.
fn scan(dir: &Path, rel: &str, archive_only: bool, out: &mut Vec<Entry>, unreadable: &mut Vec<(PathBuf, String)>) {
    let mut entries = match fs::read_dir(dir).and_then(|d| d.collect::<io::Result<Vec<_>>>()) {
        Ok(e) => e,
        Err(e) => {
            unreadable.push((dir.to_path_buf(), e.to_string()));
            return;
        }
    };
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let name = e.file_name().to_string_lossy().into_owned();
        let sub = if rel.is_empty() { name } else { format!("{rel}\\{name}") };
        let meta = match fs::symlink_metadata(e.path()) {
            Ok(m) => m,
            Err(err) => {
                unreadable.push((e.path(), err.to_string()));
                continue;
            }
        };
        if meta.is_dir() {
            // with archive-only, a folder is taken when its own attribute
            // is set (an empty one too); the others are made only where a
            // file goes
            if !archive_only || has_archive(&meta) {
                out.push(Entry { disk: e.path(), rel: sub.clone(), size: None });
            }
            scan(&e.path(), &sub, archive_only, out, unreadable);
        } else if meta.is_file() && (!archive_only || has_archive(&meta)) {
            out.push(Entry { disk: e.path(), rel: sub, size: Some(meta.len()) });
        }
    }
}

/// How a tape's part of a backup ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ended {
    /// Everything is written.
    Done,
    /// The tape is full: go on with the next.
    Full,
    /// The person stopped it.
    Cancelled,
}

/// A backup in progress.
struct Run {
    /// The folder backed up whole (its content right in the set folder);
    /// else items, each under its name in `roots`.
    base: Option<PathBuf>,
    roots: BTreeMap<String, PathBuf>,
    /// The folder on disk whose times the set folder gets (the items' one
    /// folder), if any.
    set_disk: Option<PathBuf>,
    opts: BackupOptions,
    plan: Vec<Entry>,
    /// The next entry of `plan` to write.
    next: usize,
    done_files: u64,
    done_bytes: u64,
    /// Bytes sent to tapes (files carried over to the next tape too), and
    /// the time spent sending them: the average speed.
    written: u64,
    writing: std::time::Duration,
    report: BackupReport,
    /// Tapes this backup went onto (they are full, or failed).
    used: Vec<String>,
    /// Tapes the person chose that weren't used, and why: said when tapes
    /// are asked for again.
    refused: Vec<(String, WhyNot)>,
}

/// How far a backup had got when a tape's index was last written: what a
/// tape that fails after it goes back to.
#[derive(Debug, Clone, Copy)]
struct Mark {
    next: usize,
    done_files: u64,
    done_bytes: u64,
    too_big: usize,
    unreadable: usize,
    on_tape: (u64, u64),
}

/// A file or folder written since the tape's last index: (on disk, its
/// modification time when read, a file's length).
type Unsaved = (PathBuf, Option<std::time::SystemTime>, Option<u64>);

/// Bytes a second, once there is something to go by.
pub(crate) fn speed(bytes: u64, took: std::time::Duration) -> Option<u64> {
    let s = took.as_secs_f64();
    (bytes > 0 && s > 0.0).then(|| (bytes as f64 / s) as u64)
}

impl Run {
    /// A tape the person chose isn't used.
    fn refuse(&mut self, barcode: &str, why: WhyNot) {
        log!("{}: {barcode}, chosen, isn't used: {why:?}", self.opts.job());
        self.refused.push((barcode.to_owned(), why));
        let said = self.report.not_used.iter().any(|(b, w)| b.eq_ignore_ascii_case(barcode) && *w == why);
        if why != WhyNot::Failed && !said {
            self.report.not_used.push((barcode.to_owned(), why));
        }
    }

    /// Room a tape needs to be worth loading: the next file's (a tape with
    /// less fills at once).
    fn need(&self) -> u64 {
        self.plan[self.next..].iter().find_map(|e| e.size).unwrap_or(0).max(1)
    }

    /// Whether the backup can be added to `t` as it is: an LTFS volume
    /// whose settings let it take new files, with room for the next file,
    /// and without this backup's folder from another backup.
    fn takes(&self, cat: &Catalog, t: &Tape) -> Result<bool> {
        Ok(t.is_ltfs()
            && t.appendable
            && t.remaining.is_some_and(|r| r >= self.need())
            && (self.opts.replace || self.report.tapes.iter().any(|d| d.barcode.eq_ignore_ascii_case(&t.barcode)) || cat.entry(&t.barcode, &self.report.set)?.is_none()))
    }

    fn mark(&self, on_tape: &TapeDone) -> Mark {
        Mark {
            next: self.next,
            done_files: self.done_files,
            done_bytes: self.done_bytes,
            too_big: self.report.too_big.len(),
            unreadable: self.report.unreadable.len(),
            on_tape: (on_tape.files, on_tape.bytes),
        }
    }

    /// Back to `m`: what was written since isn't in any index on the tape,
    /// so it goes onto the next one.
    fn rewind(&mut self, m: Mark, on_tape: &mut TapeDone) {
        let job = self.opts.job();
        log!("{job}: {} files since the tape's last index go onto the next tape", self.done_files - m.done_files);
        self.next = m.next;
        self.done_files = m.done_files;
        self.done_bytes = m.done_bytes;
        self.report.too_big.truncate(m.too_big);
        self.report.unreadable.truncate(m.unreadable);
        (on_tape.files, on_tape.bytes) = m.on_tape;
    }

    /// The folder `rel` (under the folder backed up) on the tape, made with
    /// the folders above it, each with the times of the folder on disk.
    fn ensure_dir(&self, v: &mut Volume, rel: &str) -> Result<String> {
        let now = Time::now();
        let mut dest = self.report.set.clone();
        let mut disk: Option<PathBuf> = self.base.clone().or_else(|| self.set_disk.clone());
        let make = |v: &mut Volume, dest: &str, disk: Option<&Path>| -> Result<()> {
            if v.index.find(dest).is_none() {
                let t = disk.and_then(|d| fs::metadata(d).ok()).map(|m| times_of(&m, now)).unwrap_or(Times::all(now));
                v.index.make_dirs(dest, now).map_err(Error::Refused)?.times = t;
            }
            Ok(())
        };
        make(v, &dest, disk.as_deref())?;
        for (i, p) in ltfs::index::split(rel).into_iter().enumerate() {
            dest = format!("{dest}\\{p}");
            // an item: where it is on disk; below it, its folders
            disk = if i == 0 && self.base.is_none() { self.roots.get(p).cloned() } else { disk.map(|d| d.join(p)) };
            make(v, &dest, disk.as_deref())?;
        }
        Ok(dest)
    }

    /// Write what is left onto the tape in `v`, until done, full or
    /// cancelled. The index is written at the end, every [`COMMIT_EVERY`],
    /// and before an error is passed on; the files an index made safe get
    /// their Archive attribute cleared then.
    fn onto(&mut self, a: &Archive, v: &mut Volume, ui: &dyn Ui) -> Result<Ended> {
        let job = self.opts.job();
        // a backup only adds its own folder to the tape's newest index: a
        // catalog behind the tape (another program wrote to it, or a job
        // was cut short) is brought up to date, not a reason to stop
        a.may_append(&v.barcode)?;
        if let Err(e) = v.writable() {
            log!("{job}: {} can't be written: {e}", v.barcode);
            return Err(e.into());
        }
        a.sync(v)?;
        let barcode = v.barcode.clone();
        // the folder already there, from another backup: not mixed into it
        // (unless asked); this backup's own, from a tape it came back to, is
        if !self.opts.replace && !self.report.tapes.iter().any(|t| t.barcode == barcode) && v.index.find(&self.report.set).is_some() {
            log!("{job}: {barcode} already holds \"{}\": not written", self.report.set);
            return Err(Error::Refused(format!(
                "tape {barcode} already holds the folder \"{}\" of another backup; its files aren't replaced. Choose another name",
                self.report.set
            )));
        }
        // its files replaced: not while the tape's retention runs
        if self.opts.replace && v.index.find(&self.report.set).is_some() {
            a.may_remove(&barcode)?;
        }
        if self.opts.retention_days > 0 {
            let days = self.opts.retention_days.min(lto_catalog::MAX_RETENTION_DAYS);
            a.catalog.lock().unwrap().keep_at_least(&barcode, days)?;
            log!("{job}: {barcode} keeps its data at least {days} days after it is written");
        }
        let dp = ltfs::volume::part_number(v.label.data_partition) as u8;
        let capacity = v.drive().capacity(dp).ok().and_then(|(_, c)| c);
        let started_empty = v.index.totals().0 == 0;
        let mut on_tape = TapeDone { barcode: barcode.clone(), ..TapeDone::default() };
        // the files written onto this tape, to read back: (path on the tape,
        // on disk, modification time when read)
        let mut to_check: Vec<(String, PathBuf, Option<std::time::SystemTime>)> = Vec::new();
        let mut mark = self.mark(&on_tape);
        // written since the last index: (file, its modification time when read)
        let mut unsaved: Vec<Unsaved> = Vec::new();
        let mut unsaved_bytes = 0u64;
        let mut ended = Ended::Done;
        let mut failed = None;
        // the files ahead (not those too large for a tape), read from disk
        // while the tape writes
        let ahead = |run: &Run| -> Vec<(usize, PathBuf)> {
            run.plan[run.next..].iter().enumerate().filter(|(_, e)| e.size.is_some_and(|s| !capacity.is_some_and(|c| s > c))).map(|(i, e)| (run.next + i, e.disk.clone())).collect()
        };
        let mut prefetch = Prefetch::start(ahead(self), self.opts.read_ahead);
        while self.next < self.plan.len() {
            if ui.cancelled() {
                ended = Ended::Cancelled;
                break;
            }
            let (disk, rel, size) = {
                let e = &self.plan[self.next];
                (e.disk.clone(), e.rel.clone(), e.size)
            };
            let Some(size) = size else {
                if let Err(e) = self.ensure_dir(v, &rel) {
                    failed = Some(e);
                    break;
                }
                // its Archive attribute is cleared with the files', once an
                // index holds it (a drive's root is left alone)
                if disk.parent().is_some() {
                    unsaved.push((disk.clone(), fs::metadata(&disk).and_then(|m| m.modified()).ok(), None));
                }
                self.next += 1;
                continue;
            };
            // larger than a whole tape: it can't go anywhere
            if capacity.is_some_and(|c| size > c) {
                log!("{job}: \"{rel}\" ({}) is larger than the tape ({}): left out", lto_scsi::log::bytes(size), lto_scsi::log::or_unknown(capacity.map(lto_scsi::log::bytes)));
                self.report.too_big.push(disk);
                self.next += 1;
                continue;
            }
            let (dir, name) = parent_and_name(&rel);
            let dest_dir = match self.ensure_dir(v, &dir) {
                Ok(d) => d,
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            };
            ui.step(Step::Backup {
                tape: &barcode,
                files: (self.done_files, self.report.total_files),
                bytes: (self.done_bytes, self.report.total_bytes),
                speed: speed(self.written, self.writing),
            });
            // the file read ahead (never out of step; if so, read again from here)
            let opened = match prefetch.next_file() {
                Some((i, m)) if i == self.next => m,
                other => {
                    log!("{job}: read ahead out of step at file {} (got {:?}): started again", self.next, other.map(|(i, _)| i));
                    prefetch = Prefetch::start(ahead(self), self.opts.read_ahead);
                    match prefetch.next_file() {
                        Some((i, m)) if i == self.next => m,
                        _ => Err(io::Error::other("the file wasn't read")),
                    }
                }
            };
            let meta = match opened {
                Ok(m) => m,
                Err(e) => {
                    log!("{job}: \"{}\" can't be opened: {e}", disk.display());
                    self.report.unreadable.push((disk, e.to_string()));
                    self.next += 1;
                    continue;
                }
            };
            let now = Time::now();
            let mut this_file = 0u64;
            let base = self.done_bytes;
            let (files, total_bytes, written, writing) = ((self.done_files, self.report.total_files), self.report.total_bytes, self.written, self.writing);
            let began = std::time::Instant::now();
            let mut shown = began;
            let mut f = prefetch.reader();
            let mut hashing = crate::digest::Hashing::new(&mut f);
            let r = v.write_data(&mut hashing, &mut |n| {
                this_file += n;
                // a large file: the status moves on every second
                if shown.elapsed() >= std::time::Duration::from_secs(1) {
                    shown = std::time::Instant::now();
                    ui.step(Step::Backup { tape: &barcode, files, bytes: (base + this_file, total_bytes), speed: speed(written + this_file, writing + began.elapsed()) });
                }
                !ui.cancelled()
            });
            self.written += this_file;
            self.writing += began.elapsed();
            match r {
                Ok((extents, length)) => {
                    log!("{job}: \"{rel}\" {length} bytes at {}", extents.first().map(|e| format!("{}:{}", e.partition, e.start_block)).unwrap_or_else(|| "-".into()));
                    let sum = hashing.attribute(length);
                    let file = File {
                        name,
                        length,
                        readonly: meta.permissions().readonly(),
                        open_for_write: false,
                        times: times_of(&meta, now),
                        uid: v.index.next_uid(),
                        xattrs: sum.into_iter().collect(),
                        extents,
                        symlink: None,
                        extra: Vec::new(),
                    };
                    if let Err(e) = v.index.put(&dest_dir, Node::File(file), now) {
                        failed = Some(Error::Refused(e));
                        break;
                    }
                    self.done_files += 1;
                    self.done_bytes = base + length;
                    on_tape.files += 1;
                    on_tape.bytes += length;
                    if self.opts.verify {
                        to_check.push((format!("{dest_dir}\\{}", parent_and_name(&rel).1), disk.clone(), meta.modified().ok()));
                    }
                    unsaved.push((disk, meta.modified().ok(), Some(length)));
                    unsaved_bytes += length;
                    self.next += 1;
                    if unsaved_bytes >= commit_every() {
                        log!("{job}: {} since the last index: an interim index ({})", lto_scsi::log::bytes(unsaved_bytes), self.opts.interim_index.key());
                        ui.step(Step::WritingIndex(&barcode));
                        let written = match self.opts.interim_index {
                            InterimIndex::DataPartition => a.sync_index(v),
                            InterimIndex::BothPartitions => a.commit(v),
                        };
                        if let Err(e) = written {
                            failed = Some(e);
                            break;
                        }
                        self.cleared(&mut unsaved);
                        unsaved_bytes = 0;
                        mark = self.mark(&on_tape);
                    }
                }
                // early warning: the part written isn't in the index; the
                // whole file goes onto the next tape
                Err(ltfs::Error::Full) => {
                    if started_empty && on_tape.files == 0 {
                        // it doesn't fit even on an empty tape
                        self.report.too_big.push(disk);
                        self.next += 1;
                    }
                    ended = Ended::Full;
                    break;
                }
                Err(ltfs::Error::Cancelled) => {
                    ended = Ended::Cancelled;
                    break;
                }
                // the file on disk couldn't be read to the end: left out
                Err(ltfs::Error::Io(e)) => {
                    log!("{job}: \"{}\" couldn't be read to the end: {e}", disk.display());
                    self.report.unreadable.push((disk, e.to_string()));
                    self.next += 1;
                }
                Err(e) => {
                    failed = Some(e.into());
                    break;
                }
            }
        }
        // what was written gets an index, whatever stopped it
        log!("{job}: {barcode} stops ({ended:?}, error: {}): its index", failed.as_ref().map_or_else(|| "none".to_owned(), |e| e.to_string()));
        ui.step(Step::WritingIndex(&barcode));
        let committed = a.commit(v);
        match &committed {
            Ok(()) => self.cleared(&mut unsaved),
            Err(e) => {
                log!("{job}: {barcode}: its index can't be written: {e}");
                self.rewind(mark, &mut on_tape);
            }
        }
        if on_tape.files > 0 {
            match self.report.tapes.iter_mut().find(|t| t.barcode == on_tape.barcode) {
                Some(t) => {
                    t.files += on_tape.files;
                    t.bytes += on_tape.bytes;
                }
                None => self.report.tapes.push(on_tape),
            }
        }
        match (failed, committed) {
            (Some(e), _) => Err(e),
            (None, Err(e)) => Err(e),
            // read back what was written, before the tape goes: once a
            // backup was cancelled, not
            (None, Ok(())) if ended != Ended::Cancelled && !to_check.is_empty() => match self.check(v, &to_check, ui) {
                Ok(()) => Ok(ended),
                Err(Error::Cancelled) => Ok(Ended::Cancelled),
                Err(e) => Err(e),
            },
            (None, Ok(())) => Ok(ended),
        }
    }

    /// Read the files `files` (path on the tape, on disk, modification time
    /// when written) back from the tape in `v`, in the order they are on
    /// it, and compare each with the file on disk: found the same, it is
    /// [`BackupReport::verified`]; else [`BackupReport::verify_failed`].
    /// A drive's or connection's fault stops it.
    fn check(&mut self, v: &mut Volume, files: &[(String, PathBuf, Option<std::time::SystemTime>)], ui: &dyn Ui) -> Result<()> {
        use std::io::Read;
        let barcode = v.barcode.clone();
        // the files are looked for in the index read again from the tape,
        // as a later mount finds them: not in the one in memory
        let fresh = match v.index_on_tape() {
            Ok(ix) if ix.generation == v.index.generation => ix,
            Ok(ix) => {
                let why = format!("the tape's index read again is generation {}, not the one written ({})", ix.generation, v.index.generation);
                log!("check {barcode}: {why}");
                self.report.verify_failed.extend(files.iter().map(|(_, d, _)| (d.clone(), why.clone())));
                return Ok(());
            }
            Err(ltfs::Error::Cancelled) => return Err(Error::Cancelled),
            Err(e) => {
                let why = format!("the tape's index can't be read again: {e}");
                log!("check {barcode}: {why}");
                self.report.verify_failed.extend(files.iter().map(|(_, d, _)| (d.clone(), why.clone())));
                return Ok(());
            }
        };
        let mut on_tape: BTreeMap<String, File> = BTreeMap::new();
        let mut disk_of: BTreeMap<String, (PathBuf, Option<std::time::SystemTime>)> = BTreeMap::new();
        for (path, disk, modified) in files {
            match fresh.find(path) {
                Some(Node::File(f)) => {
                    on_tape.insert(path.clone(), f.clone());
                    disk_of.insert(path.clone(), (disk.clone(), *modified));
                }
                _ => self.report.verify_failed.push((disk.clone(), "not in the tape's index".into())),
            }
        }
        let total_files = on_tape.len() as u64;
        let total_bytes: u64 = on_tape.values().map(|f| f.length).sum();
        log!("check {barcode}: reading back {total_files} files, {}", lto_scsi::log::bytes(total_bytes));
        let (mut done_files, mut done_bytes) = (0u64, 0u64);
        let mut reading = Duration::ZERO;
        for (path, f) in in_tape_order(on_tape) {
            if ui.cancelled() {
                return Err(Error::Cancelled);
            }
            let (disk, modified) = disk_of.remove(&path).expect("listed");
            ui.step(Step::Verifying { tape: &barcode, files: (done_files, total_files), bytes: (done_bytes, total_bytes), speed: speed(done_bytes, reading) });
            let mut differs: Option<String> = None;
            let mut on_disk = fs::File::open(&disk).map(|f| io::BufReader::with_capacity(1 << 20, f));
            if let Err(e) = &on_disk {
                differs = Some(format!("the file on disk can't be opened: {e}"));
            }
            // the file compared: an archive deletes only this one
            let id = on_disk.as_ref().ok().and_then(|d| file_id(d.get_ref()));
            let mut buf = Vec::new();
            let mut read = 0u64;
            let began = Instant::now();
            let mut shown = began;
            let r = match &mut on_disk {
                Err(_) => Ok(()),
                Ok(d) => v.read_file(&f, &mut |b| {
                    read += b.len() as u64;
                    buf.resize(b.len(), 0);
                    match d.read_exact(&mut buf) {
                        Ok(()) if buf == b => {}
                        Ok(()) => {
                            differs = Some(format!("differs from the file on disk at byte {}", read - b.len() as u64));
                            return Ok(false);
                        }
                        Err(e) => {
                            differs = Some(format!("the file on disk can't be read there (at byte {}): {e}", read - b.len() as u64));
                            return Ok(false);
                        }
                    }
                    if shown.elapsed() >= Duration::from_secs(1) {
                        shown = Instant::now();
                        let speed = speed(done_bytes + read, reading + began.elapsed());
                        ui.step(Step::Verifying { tape: &barcode, files: (done_files, total_files), bytes: (done_bytes + read, total_bytes), speed });
                    }
                    Ok(!ui.cancelled())
                }),
            };
            reading += began.elapsed();
            done_bytes += read;
            done_files += 1;
            let why = match r {
                Ok(()) => differs.or_else(|| {
                    // the file on disk longer, or changed since it was written
                    let longer = on_disk.as_mut().ok().is_some_and(|d| d.read(&mut [0u8; 1]).is_ok_and(|n| n > 0));
                    let now = fs::metadata(&disk).ok().and_then(|m| m.modified().ok());
                    if longer {
                        Some("the file on disk is longer".into())
                    } else if now != modified {
                        Some("the file on disk changed since it was written".into())
                    } else {
                        None
                    }
                }),
                Err(_) if differs.is_some() => differs,
                Err(ltfs::Error::Cancelled) => return Err(Error::Cancelled),
                Err(e @ ltfs::Error::Corrupt(_)) => Some(e.to_string()),
                Err(ltfs::Error::Scsi(e)) if e.is_medium() => Some(e.to_string()),
                // the drive or its connection: no use going on
                Err(e) => return Err(e.into()),
            };
            match why {
                None => {
                    log!("check {barcode}: \"{path}\" {read} bytes, the same as on disk");
                    // its Archive attribute is cleared only now, once it is
                    // known to be on the tape
                    if self.opts.clear_archive {
                        let same = fs::metadata(&disk).ok().and_then(|m| m.modified().ok()) == modified;
                        if !same || clear_archive(&disk).is_err() {
                            self.report.not_cleared.push(disk.clone());
                        }
                    }
                    self.report.verified.push(FileDone { path: disk, length: f.length, modified, id });
                }
                Some(why) => {
                    log!("check {barcode}: \"{path}\" FAILED: {why}");
                    self.report.verify_failed.push((disk, why));
                }
            }
        }
        log!(
            "check {barcode}: {} read in {:.1} s: {}/s on average",
            lto_scsi::log::bytes(done_bytes),
            reading.as_secs_f64(),
            lto_scsi::log::or_unknown(speed(done_bytes, reading).map(lto_scsi::log::bytes))
        );
        Ok(())
    }

    /// The files of an index just written: on the tapes, and their Archive
    /// attribute cleared (when asked), unless they changed while they were
    /// written.
    fn cleared(&mut self, files: &mut Vec<Unsaved>) {
        for (path, modified, length) in files.drain(..) {
            if let Some(length) = length {
                self.report.on_tapes.push(FileDone { path: path.clone(), length, modified, id: None });
            }
            // with the check, a file's attribute is cleared once it was read
            // back the same ([`Self::check`]), not before
            if !self.opts.clear_archive || (self.opts.verify && length.is_some()) {
                continue;
            }
            let same = fs::metadata(&path).ok().and_then(|m| m.modified().ok()) == modified;
            if !same || clear_archive(&path).is_err() {
                self.report.not_cleared.push(path);
            }
        }
    }
}

/// Why a backup can't write onto a tape, whatever is on it.
fn closed(site: &Site, t: &Tape) -> Option<WhyNot> {
    if site.duplicated(&t.barcode).is_some() {
        Some(WhyNot::Duplicate)
    } else if !t.condition.is_empty() {
        Some(WhyNot::Damaged)
    } else if t.write_protected {
        Some(WhyNot::WriteProtected)
    } else if !t.appendable {
        Some(WhyNot::NotAppendable)
    } else {
        None
    }
}

impl Archive {
    /// The tapes in the libraries and drives that hold no LTFS volume as
    /// far as the catalog knows (blank, in another format, or never read),
    /// and that a backup can format and use ([`BackupOptions::format`]).
    pub fn unformatted(&self) -> Result<Vec<Tape>> {
        let site = self.site()?;
        let tapes = self.catalog.lock().unwrap().tapes()?;
        Ok(tapes.into_iter().filter(|t| t.in_library() && !t.is_ltfs() && !t.barcode.to_uppercase().starts_with("CLN") && closed(&site, t).is_none()).collect())
    }

    /// Back up the folder `src` into the folder `set` (see
    /// [`backup_set_name`]) on the tapes `tapes` (in barcode order; each an
    /// LTFS volume the catalog knows, or, with [`BackupOptions::format`], a
    /// tape to be formatted), then on tapes from the pool and those chosen
    /// by the person through [`Ui::new_tapes`]. A file goes onto one tape whole; when a tape is full
    /// it goes onto the next. A file larger than a whole tape, or one that
    /// can't be read, is left out and reported.
    pub fn backup(&self, src: &Path, set: &str, tapes: &[String], opts: BackupOptions, ui: &dyn Ui) -> Result<BackupReport> {
        if !fs::metadata(src)?.is_dir() {
            return Err(Error::Refused(format!("\"{}\" isn't a folder", src.display())));
        }
        self.backup_from(Some(src), &[], set, tapes, opts, ui)
    }

    /// As [`Self::backup`], of the items `items` (files, and folders with
    /// everything in them, from any folders): on the tapes each is in the
    /// folder `set` under its name.
    pub fn backup_items(&self, items: &[PathBuf], set: &str, tapes: &[String], opts: BackupOptions, ui: &dyn Ui) -> Result<BackupReport> {
        if items.is_empty() {
            return Err(Error::Refused("nothing to back up".into()));
        }
        self.backup_from(None, items, set, tapes, opts, ui)
    }

    /// [`Self::backup`] of the folder `base`, or [`Self::backup_items`].
    fn backup_from(&self, base: Option<&Path>, items: &[PathBuf], set: &str, tapes: &[String], mut opts: BackupOptions, ui: &dyn Ui) -> Result<BackupReport> {
        let job = opts.job();
        // an archive deletes only what was read back the same
        if opts.delete != DeleteSource::Keep && !opts.verify {
            log!("{job}: files are deleted only once read back from the tapes: the check is on");
            opts.verify = true;
        }
        // the tapes ticked, in barcode order: LTFS volumes, and those to be
        // formatted once their turn comes
        let ticked: BTreeSet<String> = tapes.iter().map(|b| b.trim().to_uppercase()).filter(|b| !b.is_empty()).collect();
        let mut blank: BTreeSet<String> = BTreeSet::new();
        for b in &ticked {
            let t = self.catalog.lock().unwrap().tape(b)?;
            let ltfs = t.as_ref().is_some_and(|t| t.is_ltfs());
            if !ltfs && !opts.format {
                return Err(Error::NotLtfs(b.clone()));
            }
            self.may_append(b)?;
            if !ltfs {
                blank.insert(b.clone());
            }
        }
        if !blank.is_empty() {
            let can = self.unformatted()?;
            if let Some(b) = blank.iter().find(|b| !can.iter().any(|t| t.barcode.eq_ignore_ascii_case(b))) {
                return Err(Error::Refused(format!(
                    "tape {b} can't be formatted for the backup: it is in no library or drive, it is noted as damaged or write-protected, or another cartridge carries its barcode"
                )));
            }
        }
        let mut report = BackupReport { set: set.to_owned(), checked: opts.verify, ..BackupReport::default() };
        let mut plan = Vec::new();
        let mut roots = BTreeMap::new();
        match base {
            Some(src) => {
                plan.push(Entry { disk: src.to_path_buf(), rel: String::new(), size: None });
                scan(src, "", opts.archive_only, &mut plan, &mut report.unreadable);
                report.keep_folders = vec![src.to_path_buf()];
            }
            None => {
                scan_items(items, opts.archive_only, &mut plan, &mut report.unreadable, &mut roots);
                let mut parents: Vec<PathBuf> = items.iter().filter_map(|p| p.parent().map(Path::to_path_buf)).collect();
                parents.sort();
                parents.dedup();
                report.keep_folders = parents;
            }
        }
        // the items' one folder gives the set folder its times
        let set_disk = match (base, report.keep_folders.as_slice()) {
            (None, [one]) => Some(one.clone()),
            _ => None,
        };
        report.folders = plan.iter().filter(|e| e.size.is_none() && !e.rel.is_empty()).map(|e| e.disk.clone()).collect();
        report.total_files = plan.iter().filter(|e| e.size.is_some()).count() as u64;
        report.total_bytes = plan.iter().filter_map(|e| e.size).sum();
        report.total_folders = plan.iter().filter(|e| e.size.is_none() && !e.rel.is_empty()).count() as u64;
        // archive-only and nothing changed: nothing to write (no empty set folder)
        if report.total_files == 0 && report.total_folders == 0 && opts.archive_only {
            return Ok(report);
        }
        // a tape ticked already holding the folder, from another backup:
        // refused before anything is written (checked on the tape again)
        if !opts.replace {
            let cat = self.catalog.lock().unwrap();
            for b in &ticked {
                if cat.entry(b, set)?.is_some() {
                    return Err(Error::Refused(format!("tape {b} already holds the folder \"{set}\" of another backup; its files aren't replaced. Choose another name")));
                }
            }
        }
        log!(
            "job: {job} {} into \"{set}\", tapes ticked: {} (to be formatted: {}); {}, Archive attribute {}, interim index: {}, read ahead: {}, check after writing: {}, delete from disk: {:?}; {} files, {}, {} folders, {} unreadable",
            match base {
                Some(src) => format!("\"{}\"", src.display()),
                None => format!("the items {}", lto_scsi::log::list(roots.values().map(|p| format!("\"{}\"", p.display())))),
            },
            lto_scsi::log::list(ticked.iter()),
            lto_scsi::log::list(blank.iter()),
            if opts.archive_only { "only files with the Archive attribute" } else { "all files" },
            if opts.clear_archive { "cleared" } else { "kept" },
            opts.interim_index.key(),
            lto_scsi::log::bytes(opts.read_ahead),
            opts.verify,
            opts.delete,
            report.total_files,
            lto_scsi::log::bytes(report.total_bytes),
            plan.iter().filter(|e| e.size.is_none()).count(),
            report.unreadable.len()
        );
        let mut run = Run {
            base: base.map(Path::to_path_buf),
            roots,
            set_disk,
            opts,
            plan,
            next: 0,
            done_files: 0,
            done_bytes: 0,
            written: 0,
            writing: std::time::Duration::ZERO,
            report,
            used: Vec::new(),
            refused: Vec::new(),
        };
        // whatever stops it, the backup ends with its report
        match self.onto_tapes(&mut run, &ticked, &blank, ui) {
            Ok(()) => {}
            Err(Error::Cancelled) => run.report.cancelled = true,
            Err(e) => {
                log!("{job}: stopped: {e}");
                run.report.error = Some(e.to_string());
            }
        }
        let (files, bytes) = run.report.written();
        log!(
            "{job}: {} sent to tapes in {:.1} s of writing: {}/s on average",
            lto_scsi::log::bytes(run.written),
            run.writing.as_secs_f64(),
            lto_scsi::log::or_unknown(speed(run.written, run.writing).map(lto_scsi::log::bytes))
        );
        log!(
            "{job} done: {files} files, {} on {}; too big {}, unreadable {}, attribute left {}, cancelled {}, tapes failed: {}, stopped by: {}",
            lto_scsi::log::bytes(bytes),
            lto_scsi::log::list(run.report.tapes.iter().map(|t| &t.barcode)),
            run.report.too_big.len(),
            run.report.unreadable.len(),
            run.report.not_cleared.len(),
            run.report.cancelled,
            lto_scsi::log::list(run.report.failed_tapes.iter().map(|(b, _)| b)),
            run.report.error.as_deref().unwrap_or("nothing")
        );
        if opts.verify {
            log!("{job}: {} files the same on the tapes as on disk, {} not", run.report.verified.len(), run.report.verify_failed.len());
        }
        // an archive: what is safe on the tapes leaves the disk
        // (not once the person cancelled: nothing is deleted then)
        let (n, b) = run.report.deletable_size();
        let deleting = opts.delete != DeleteSource::Keep && n > 0 && !run.report.cancelled;
        let keep = deleting && opts.delete == DeleteSource::Ask && !ui.confirm_delete(n, b, run.report.verify_failed.len() as u64);
        if keep {
            log!("{job}: the person keeps the files on disk");
        }
        if deleting && !keep {
            let total = n;
            let deleted = delete_source(&run.report, &mut |n, _| {
                if n % 100 == 0 {
                    ui.step(Step::Deleting { files: (n, total) });
                }
                !ui.cancelled()
            });
            run.report.deleted = Some(deleted);
        }
        lto_scsi::log::flush_counts();
        Ok(run.report)
    }

    /// Write the backup onto the tapes ticked, in barcode order (those in
    /// `blank` formatted first, each when its turn comes), then onto
    /// tapes from the pool, then onto those the person chooses. A tape that fails
    /// is left: the person is asked whether to go on with another.
    fn onto_tapes(&self, run: &mut Run, ticked: &BTreeSet<String>, blank: &BTreeSet<String>, ui: &dyn Ui) -> Result<()> {
        let job = run.opts.job();
        let mut queue: Vec<String> = ticked.iter().cloned().collect();
        queue.reverse();
        // those the person chose, and whether they confirmed formatting
        let mut chosen: VecDeque<(String, bool)> = VecDeque::new();
        // tapes of this run, and tapes refused for it
        let mut seen: Vec<String> = ticked.iter().cloned().collect();
        while run.next < run.plan.len() {
            if ui.cancelled() {
                return Err(Error::Cancelled);
            }
            // a tape from the pool, or chosen, that isn't in a library (any
            // more) may be skipped when it is asked for
            let (barcode, skippable) = if let Some(b) = queue.pop() {
                let format = blank.contains(&b);
                if format && !self.prepare_chosen(run, &b, true, ui)? {
                    continue;
                }
                (b, format)
            } else if let Some((b, format)) = chosen.pop_front() {
                if !self.prepare_chosen(run, &b, format, ui)? {
                    continue;
                }
                (b, true)
            } else if let Some(b) = self.pool_tape(run, &mut seen, ui)? {
                (b, true)
            } else {
                let Some(list) = self.new_tapes(run, ui)? else { return Err(Error::Cancelled) };
                // the pool doesn't take one the person's choice was refused for
                seen.extend(list.iter().map(|(b, _)| b.clone()));
                chosen.extend(list);
                continue;
            };
            log!("{job}: onto {barcode}, from file {} of {}", run.done_files, run.report.total_files);
            let r = match self.with_volume_or_skip(&barcode, ui, skippable, |v| run.onto(self, v, ui)) {
                Ok(Some(e)) => Ok(e),
                Ok(None) => {
                    log!("{job}: {barcode} wasn't put in: skipped");
                    continue;
                }
                // Cancel when such a tape was asked for stops the backup
                Err(Error::NotInLibrary(b)) if skippable && b.eq_ignore_ascii_case(&barcode) => return Err(Error::Cancelled),
                Err(e) => Err(e),
            };
            run.used.push(barcode.clone());
            log!(
                "{job}: {barcode} ended: {}",
                match &r {
                    Ok(e) => format!("{e:?}"),
                    Err(e) => format!("error: {e}"),
                }
            );
            match r {
                Ok(Ended::Done | Ended::Full) => {}
                Ok(Ended::Cancelled) | Err(Error::Cancelled) => return Err(Error::Cancelled),
                // the library's trouble, not the tape's: no other tape would
                // do better
                Err(e @ Error::NoRoom { .. }) => return Err(e),
                Err(e) => {
                    // a tape that failed: on with another, if the person wants
                    run.report.failed_tapes.push((barcode.clone(), e.to_string()));
                    if run.next >= run.plan.len() {
                        return Err(e);
                    }
                    let left = run.report.total_bytes.saturating_sub(run.done_bytes);
                    let answer = ui.tape_failed(&barcode, &e.to_string(), left);
                    log!("{job}: {barcode} failed; asked whether to go on with another tape: {answer:?}");
                    if answer != Answer::Retry {
                        return Err(e);
                    }
                }
            }
        }
        Ok(())
    }

    /// The next tape from the pool for a backup whose ticked tapes are full:
    /// one of the catalog's tapes not used or refused yet (`seen`), not
    /// damaged, write-protected or a cleaning cartridge, whose settings let
    /// it take the backup (appendable), as it comes first:
    ///
    /// - those in a library or drive before those outside (asked for, and
    ///   may be skipped: [`Self::onto_tapes`]);
    /// - an LTFS volume with room for the next file (and without the
    ///   backup's folder from another backup), added to;
    /// - in a library or drive only: a tape whose files may be erased (it is
    ///   overwritable, its retention has run out), formatted once the person
    ///   confirms ([`Ui::confirm_overwrite`]).
    ///
    /// Blank tapes and tapes never read aren't in it: the person chooses
    /// them ([`Self::new_tapes`]).
    ///
    /// `None`: the pool has no tape left; Cancel at a question stops the
    /// backup. A tape that can't be formatted is noted as failed and the
    /// next one taken.
    fn pool_tape(&self, run: &mut Run, seen: &mut Vec<String>, ui: &dyn Ui) -> Result<Option<String>> {
        let job = run.opts.job();
        let need = run.need();
        let now = Time::now();
        let mut picks: Vec<(bool, PoolUse, Tape)> = Vec::new();
        {
            let cat = self.catalog.lock().unwrap();
            for t in cat.tapes()? {
                let tried = seen.iter().any(|s| s.eq_ignore_ascii_case(&t.barcode));
                if tried || t.barcode.to_uppercase().starts_with("CLN") || !t.condition.is_empty() || t.write_protected || !t.appendable {
                    continue;
                }
                let fits = t.capacity.is_none_or(|c| c >= need);
                let kind = if run.takes(&cat, &t)? {
                    PoolUse::Append
                } else if !t.in_library() {
                    continue;
                } else if t.is_ltfs() && t.files > 0 && fits && t.may_overwrite(now).is_ok() {
                    PoolUse::Reuse
                } else {
                    continue;
                };
                picks.push((!t.in_library(), kind, t));
            }
        }
        picks.sort_by(|a, b| (a.0, a.1, &a.2.barcode).cmp(&(b.0, b.1, &b.2.barcode)));
        log!(
            "{job}: the pool for the next {}: {}",
            lto_scsi::log::bytes(need),
            lto_scsi::log::list(picks.iter().map(|(out, k, t)| format!("{} ({k:?}{})", t.barcode, if *out { ", outside" } else { "" })))
        );
        for (_, kind, t) in picks {
            let b = t.barcode.clone();
            seen.push(b.clone());
            let answer = match kind {
                PoolUse::Append => {
                    log!("{job}: from the pool: {b}, {} files, {} free", t.files, lto_scsi::log::or_unknown(t.remaining.map(lto_scsi::log::bytes)));
                    return Ok(Some(b));
                }
                PoolUse::Reuse => ui.confirm_overwrite(&t),
            };
            log!("{job}: from the pool: {b} ({kind:?}, {} files): asked to format it: {answer:?}", t.files);
            match answer {
                Answer::Retry => {}
                Answer::Skip => continue,
                Answer::Cancel => return Err(Error::Cancelled),
            }
            match self.format_checked(&b, &b, ui, false) {
                Ok(_) => return Ok(Some(b)),
                Err(e @ (Error::Cancelled | Error::NoRoom { .. })) => return Err(e),
                Err(e) => {
                    log!("{job}: from the pool: {b} couldn't be formatted: {e}");
                    run.report.failed_tapes.push((b, e.to_string()));
                }
            }
        }
        Ok(None)
    }

    /// The tapes in the libraries and drives for a backup whose tapes are
    /// full, and whether each can be chosen, as the catalog has them.
    fn offers(&self, run: &Run, site: &Site, busy: bool) -> Result<Offers> {
        let now = Time::now();
        let cat = self.catalog.lock().unwrap();
        let mut tapes = Vec::new();
        for t in cat.tapes()? {
            if !t.in_library() || t.barcode.to_uppercase().starts_with("CLN") {
                continue;
            }
            let is = |b: &String| b.eq_ignore_ascii_case(&t.barcode);
            let no = |why| Fit::No(why);
            let fit = if run.report.failed_tapes.iter().any(|(b, _)| is(b)) {
                no(WhyNot::Failed)
            } else if run.used.iter().any(is) {
                no(WhyNot::Full)
            } else if let Some(why) = closed(site, &t) {
                no(why)
            } else if !t.is_ltfs() {
                Fit::Unformatted
            } else if t.files == 0 {
                Fit::Ready
            } else if t.may_overwrite(now).is_err() {
                no(WhyNot::HasFiles)
            } else if t.remaining.is_none_or(|r| r < run.need()) {
                no(WhyNot::Full)
            } else if run.takes(&cat, &t)? {
                Fit::Ready
            } else {
                no(WhyNot::SameFolder)
            };
            tapes.push(OfferedTape { sure: self.sure_of(&t), fit, tape: t });
        }
        Ok(Offers { tapes, busy, places: site.places() })
    }

    /// [`Self::offers`], the libraries and drives looked at first.
    /// `rescan`: every barcode scanned again (a magazine changed that the
    /// library didn't notice).
    fn look(&self, run: &Run, site: &Site, rescan: bool, ui: &dyn Ui) -> Result<Offers> {
        if rescan {
            log!("{}: the libraries are scanned again, at the person's word", run.opts.job());
            let r = self.rescan(ui);
            ui.step(Step::NewTape);
            r?;
        }
        let busy = match site.refresh(false, &|d| self.identify(d, None)) {
            Ok(()) => site.settling(),
            // its door open, or scanning a magazine just put in
            Err(e) if e.sense().is_some_and(|s| s.key == lto_scsi::sense::key::NOT_READY) => true,
            Err(e) => return Err(e.into()),
        };
        self.record_locations(site)?;
        self.offers(run, site, busy)
    }

    /// Tapes for a backup whose tapes are full, chosen by the person from
    /// all those in the libraries and drives: each with whether it is to be
    /// formatted, in barcode order. Each choice is checked again, whatever
    /// was shown: one that can't be used is left out, and said when tapes
    /// are asked for again. `None`: the person stopped the backup.
    fn new_tapes(&self, run: &mut Run, ui: &dyn Ui) -> Result<Option<Vec<(String, bool)>>> {
        let job = run.opts.job();
        let left = run.report.total_bytes.saturating_sub(run.done_bytes);
        let site = self.site()?;
        loop {
            ui.step(Step::NewTape);
            let refused = std::mem::take(&mut run.refused);
            let look = |rescan: bool| self.look(run, &site, rescan, ui);
            let answer = ui.new_tapes(&NewTapes { left, refused: &refused, look: &look });
            log!("{job}: asked for tapes ({} left to write): {answer:?}", lto_scsi::log::bytes(left));
            let (tapes, format) = match answer {
                TapesAnswer::Use { tapes, format } if !tapes.is_empty() => (tapes, format),
                _ => return Ok(None),
            };
            if ui.cancelled() {
                return Ok(None);
            }
            let wanted: BTreeSet<String> = tapes.iter().map(|b| b.trim().to_uppercase()).collect();
            let offers = self.offers(run, &site, false)?;
            let mut out = Vec::new();
            for b in wanted {
                let fit = offers.tapes.iter().find(|o| o.tape.barcode.eq_ignore_ascii_case(&b)).map_or(Fit::No(WhyNot::Gone), |o| o.fit);
                match fit {
                    Fit::Ready => out.push((b, false)),
                    Fit::Unformatted if format => out.push((b, true)),
                    Fit::Unformatted => run.refuse(&b, WhyNot::NotConfirmed),
                    Fit::No(why) => run.refuse(&b, why),
                }
            }
            if !out.is_empty() {
                return Ok(Some(out));
            }
        }
    }

    /// The turn of a tape the person chose has come: whether the backup goes
    /// onto it. One to be formatted is read first: blank, it is formatted
    /// (the person confirmed it when choosing); an empty LTFS volume is used
    /// as it is; one with files is left alone.
    fn prepare_chosen(&self, run: &mut Run, barcode: &str, format: bool, ui: &dyn Ui) -> Result<bool> {
        let job = run.opts.job();
        if !format {
            // its settings may have been changed since it was chosen
            let open = self.catalog.lock().unwrap().tape(barcode)?.is_some_and(|t| t.appendable);
            if !open {
                run.refuse(barcode, WhyNot::NotAppendable);
            }
            return Ok(open);
        }
        let site = self.site()?;
        let read = match self.acquire(&site, barcode, ui, true, false) {
            Ok(Some(lease)) => {
                drop(lease);
                self.import(barcode, ui)
            }
            Ok(None) => {
                run.refuse(barcode, WhyNot::Gone);
                return Ok(false);
            }
            Err(Error::NotInLibrary(_)) => return Err(Error::Cancelled),
            Err(e) => Err(e),
        };
        let done = match read {
            Ok(Some(ix)) => {
                let files = ix.totals().0;
                log!("{job}: {barcode} holds an LTFS volume with {files} files: {}", if files == 0 { "used as it is" } else { "not erased, not used" });
                if files > 0 {
                    run.refuse(barcode, WhyNot::HasFiles);
                }
                return Ok(files == 0);
            }
            Ok(None) => self.format_checked(barcode, barcode, ui, true).map(|_| ()),
            Err(e) => Err(e),
        };
        match done {
            Ok(()) => Ok(true),
            Err(e @ (Error::Cancelled | Error::NoRoom { .. })) => Err(e),
            Err(e) => {
                log!("{job}: {barcode} can't be used: {e}");
                run.report.failed_tapes.push((barcode.to_owned(), e.to_string()));
                run.refuse(barcode, WhyNot::Failed);
                Ok(false)
            }
        }
    }
}
