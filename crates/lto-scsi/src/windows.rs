//! Windows' SCSI pass-through: commands straight to a tape drive
//! (`\\.\Tape0`), a changer with a driver (`\\.\Changer0`), or a changer
//! without one, addressed through its host adapter (`\\.\Scsi2:` with path,
//! target and LUN). Needs administrator rights.
//!
//! The changers and drives a [`Site`](crate::site::Site) uses belong to one
//! process at a time ([`WindowsDevices`] claims them): the plugin and
//! `ltocat` (or two copies of the program) never move tapes or the drives'
//! position under each other's feet. Windows itself doesn't stop another
//! process opening a tape device; the claim is a named object every
//! program of this project respects.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::io;
use std::mem::{offset_of, size_of, zeroed};
use std::sync::{Arc, Mutex, Weak};

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING};
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::System::IO::DeviceIoControl;

use crate::library::Devices;
use crate::{Data, Reply, Transport};

const IOCTL_SCSI_PASS_THROUGH: u32 = 0x0004_D004;
const IOCTL_SCSI_PASS_THROUGH_DIRECT: u32 = 0x0004_D014;
const IOCTL_SCSI_GET_ADDRESS: u32 = 0x0004_1018;
const SCSI_IOCTL_DATA_OUT: u8 = 0;
const SCSI_IOCTL_DATA_IN: u8 = 1;
const SCSI_IOCTL_DATA_UNSPECIFIED: u8 = 2;
const SENSE_LEN: usize = 64;
/// The most data a buffered pass-through (to an adapter) carries.
const BUFFERED_MAX: usize = 64 * 1024;

#[repr(C)]
struct ScsiPassThroughDirect {
    length: u16,
    scsi_status: u8,
    path_id: u8,
    target_id: u8,
    lun: u8,
    cdb_length: u8,
    sense_info_length: u8,
    data_in: u8,
    data_transfer_length: u32,
    timeout_value: u32,
    data_buffer: *mut c_void,
    sense_info_offset: u32,
    cdb: [u8; 16],
}

#[repr(C)]
struct DirectWithSense {
    spt: ScsiPassThroughDirect,
    filler: u32,
    sense: [u8; SENSE_LEN],
}

#[repr(C)]
struct ScsiPassThrough {
    length: u16,
    scsi_status: u8,
    path_id: u8,
    target_id: u8,
    lun: u8,
    cdb_length: u8,
    sense_info_length: u8,
    data_in: u8,
    data_transfer_length: u32,
    timeout_value: u32,
    data_buffer_offset: usize,
    sense_info_offset: u32,
    cdb: [u8; 16],
}

#[repr(C)]
struct BufferedWithSense {
    spt: ScsiPassThrough,
    filler: u32,
    sense: [u8; SENSE_LEN],
    data: [u8; BUFFERED_MAX],
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct ScsiAddress {
    length: u32,
    port_number: u8,
    path_id: u8,
    target_id: u8,
    lun: u8,
}

/// Where a device sits: adapter (port), bus (path), target, LUN.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Address {
    pub port: u8,
    pub path: u8,
    pub target: u8,
    pub lun: u8,
}

/// An open device handle.
struct Handle(HANDLE);

unsafe impl Send for Handle {}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

fn open(path: &str) -> io::Result<Handle> {
    let wide: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
    let h = unsafe {
        CreateFileW(wide.as_ptr(), GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE, std::ptr::null(), OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, std::ptr::null_mut())
    };
    if h == INVALID_HANDLE_VALUE {
        let e = io::Error::last_os_error();
        return Err(io::Error::new(e.kind(), format!("{path}: {e}")));
    }
    Ok(Handle(h))
}

fn ioctl(h: &Handle, code: u32, buf: *mut c_void, len: usize) -> io::Result<()> {
    let mut ret = 0u32;
    let ok = unsafe { DeviceIoControl(h.0, code, buf, len as u32, buf, len as u32, &mut ret, std::ptr::null_mut()) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// A buffer aligned for any adapter's DMA.
struct Aligned {
    ptr: *mut u8,
    layout: std::alloc::Layout,
}

// owned memory, used by one thread at a time
unsafe impl Send for Aligned {}

impl Aligned {
    fn new(len: usize) -> Aligned {
        let layout = std::alloc::Layout::from_size_align(len.max(1), 4096).unwrap();
        let ptr = unsafe { std::alloc::alloc_zeroed(layout) };
        if ptr.is_null() {
            std::alloc::handle_alloc_error(layout);
        }
        Aligned { ptr, layout }
    }
    fn slice(&mut self, len: usize) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr, len) }
    }
}

impl Drop for Aligned {
    fn drop(&mut self) {
        unsafe { std::alloc::dealloc(self.ptr, self.layout) };
    }
}

fn finish(status: u8, sense: &[u8], sense_len: u8, transferred: usize) -> Reply {
    let sense = if status != crate::GOOD { crate::Sense::parse(&sense[..(sense_len as usize).min(sense.len())]) } else { None };
    Reply { status, sense, transferred }
}

/// A device opened by its own name (`\\.\Tape0`, `\\.\Changer0`).
pub struct DeviceTransport {
    h: Handle,
    name: String,
    buf: Option<Aligned>,
}

impl DeviceTransport {
    pub fn open(path: &str) -> io::Result<DeviceTransport> {
        Ok(DeviceTransport { h: open(path)?, name: path.to_owned(), buf: None })
    }

    /// Where the device sits on its adapter.
    pub fn address(&self) -> io::Result<Address> {
        address_of(&self.h)
    }
}

fn address_of(h: &Handle) -> io::Result<Address> {
    let mut a = ScsiAddress { length: size_of::<ScsiAddress>() as u32, ..Default::default() };
    ioctl(h, IOCTL_SCSI_GET_ADDRESS, &mut a as *mut _ as *mut c_void, size_of::<ScsiAddress>())?;
    Ok(Address { port: a.port_number, path: a.path_id, target: a.target_id, lun: a.lun })
}

impl Transport for DeviceTransport {
    fn exec(&mut self, cdb: &[u8], data: Data<'_>, timeout_s: u32) -> io::Result<Reply> {
        let len = match &data {
            Data::None => 0,
            Data::In(b) => b.len(),
            Data::Out(b) => b.len(),
        };
        // one aligned buffer, kept for the next command of the same size or smaller
        if self.buf.as_ref().is_none_or(|b| b.layout.size() < len) {
            self.buf = Some(Aligned::new(len));
        }
        let buf = self.buf.as_mut().unwrap();
        if let Data::Out(b) = &data {
            buf.slice(len).copy_from_slice(b);
        }
        let mut s: DirectWithSense = unsafe { zeroed() };
        s.spt.length = size_of::<ScsiPassThroughDirect>() as u16;
        s.spt.cdb_length = cdb.len() as u8;
        s.spt.cdb[..cdb.len()].copy_from_slice(cdb);
        s.spt.sense_info_length = SENSE_LEN as u8;
        s.spt.sense_info_offset = offset_of!(DirectWithSense, sense) as u32;
        s.spt.data_in = match &data {
            Data::None => SCSI_IOCTL_DATA_UNSPECIFIED,
            Data::In(_) => SCSI_IOCTL_DATA_IN,
            Data::Out(_) => SCSI_IOCTL_DATA_OUT,
        };
        s.spt.data_transfer_length = len as u32;
        s.spt.data_buffer = if len > 0 { buf.ptr as *mut c_void } else { std::ptr::null_mut() };
        s.spt.timeout_value = timeout_s;
        ioctl(&self.h, IOCTL_SCSI_PASS_THROUGH_DIRECT, &mut s as *mut _ as *mut c_void, size_of::<DirectWithSense>())
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", self.name)))?;
        let got = (s.spt.data_transfer_length as usize).min(len);
        if let Data::In(b) = data {
            b[..got].copy_from_slice(&buf.slice(len)[..got]);
        }
        Ok(finish(s.spt.scsi_status, &s.sense, s.spt.sense_info_length, got))
    }

    fn describe(&self) -> String {
        self.name.clone()
    }
}

/// A logical unit reached through its host adapter (`\\.\Scsi2:`), for a
/// changer that has no driver of its own.
pub struct AdapterTransport {
    h: Handle,
    at: Address,
}

impl AdapterTransport {
    pub fn open(at: Address) -> io::Result<AdapterTransport> {
        Ok(AdapterTransport { h: open(&format!("\\\\.\\Scsi{}:", at.port))?, at })
    }
}

impl Transport for AdapterTransport {
    fn exec(&mut self, cdb: &[u8], data: Data<'_>, timeout_s: u32) -> io::Result<Reply> {
        let len = match &data {
            Data::None => 0,
            Data::In(b) => b.len(),
            Data::Out(b) => b.len(),
        };
        if len > BUFFERED_MAX {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "too much data for a command through the adapter"));
        }
        let mut s: Box<BufferedWithSense> = unsafe { Box::new(zeroed()) };
        s.spt.length = size_of::<ScsiPassThrough>() as u16;
        s.spt.path_id = self.at.path;
        s.spt.target_id = self.at.target;
        s.spt.lun = self.at.lun;
        s.spt.cdb_length = cdb.len() as u8;
        s.spt.cdb[..cdb.len()].copy_from_slice(cdb);
        s.spt.sense_info_length = SENSE_LEN as u8;
        s.spt.sense_info_offset = offset_of!(BufferedWithSense, sense) as u32;
        s.spt.data_buffer_offset = offset_of!(BufferedWithSense, data);
        s.spt.data_in = match &data {
            Data::None => SCSI_IOCTL_DATA_UNSPECIFIED,
            Data::In(_) => SCSI_IOCTL_DATA_IN,
            Data::Out(_) => SCSI_IOCTL_DATA_OUT,
        };
        s.spt.data_transfer_length = len as u32;
        s.spt.timeout_value = timeout_s;
        if let Data::Out(b) = &data {
            s.data[..len].copy_from_slice(b);
        }
        let size = offset_of!(BufferedWithSense, data) + len;
        ioctl(&self.h, IOCTL_SCSI_PASS_THROUGH, &mut *s as *mut _ as *mut c_void, size).map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", self.describe())))?;
        let got = (s.spt.data_transfer_length as usize).min(len);
        if let Data::In(b) = data {
            b[..got].copy_from_slice(&s.data[..got]);
        }
        Ok(finish(s.spt.scsi_status, &s.sense, s.spt.sense_info_length, got))
    }

    fn describe(&self) -> String {
        format!("scsi:{}:{}:{}:{}", self.at.port, self.at.path, self.at.target, self.at.lun)
    }
}

/// A device held by this process: a named object (`Global\RustySalamander
/// LTO Catalog <device>`) that exists while it is held. Another process
/// finding it there leaves the device alone.
struct Claim(HANDLE);

unsafe impl Send for Claim {}
unsafe impl Sync for Claim {}

impl Drop for Claim {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

/// The devices this process holds, by key: opened again within the
/// process (a second job, a new look for devices), they are the same claim.
static HELD: Mutex<BTreeMap<String, Weak<Claim>>> = Mutex::new(BTreeMap::new());

/// Hold the device `key` for this process; an error when another process
/// holds it.
fn claim(key: &str) -> io::Result<Arc<Claim>> {
    let mut held = HELD.lock().unwrap();
    if let Some(c) = held.get(key).and_then(Weak::upgrade) {
        return Ok(c);
    }
    // Global: seen from every session and user. Nothing else: a claim
    // that can't be made there (the object belongs to a process of another
    // user, or this one may not make global objects) is a device that can't
    // be used, never a claim of this session only that others don't see
    let name: Vec<u16> = claim_name(key).encode_utf16().chain(Some(0)).collect();
    let h = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    if h.is_null() {
        let e = io::Error::last_os_error();
        let busy = e.kind() == io::ErrorKind::PermissionDenied;
        return Err(io::Error::new(
            if busy { io::ErrorKind::ResourceBusy } else { e.kind() },
            format!("it can't be claimed for this program ({e}): it may be in use by LTO Catalog run by another user, or this program doesn't run as administrator"),
        ));
    }
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe { CloseHandle(h) };
        return Err(io::Error::new(
            io::ErrorKind::ResourceBusy,
            "it is in use by another program of LTO Catalog (the plugin in another RustySalamander window, or ltocat): one program at a time drives a library and its drives. Close the other one (or its connection to the library), then try again",
        ));
    }
    let c = Arc::new(Claim(h));
    held.retain(|_, w| w.strong_count() > 0);
    held.insert(key.to_owned(), Arc::downgrade(&c));
    Ok(c)
}

/// The name of the object that claims the device `key`.
fn claim_name(key: &str) -> String {
    let safe: String = key.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '_' }).collect();
    format!("Global\\RustySalamander.LTOCatalog.{safe}")
}

/// A device held for this process while the transport lives.
struct Owned {
    t: Box<dyn Transport>,
    _claim: Arc<Claim>,
}

impl Transport for Owned {
    fn exec(&mut self, cdb: &[u8], data: Data<'_>, timeout_s: u32) -> io::Result<Reply> {
        self.t.exec(cdb, data, timeout_s)
    }
    fn describe(&self) -> String {
        self.t.describe()
    }
}

/// `t` (a changer or a drive, `kind`) held for this process: known by its
/// serial number (however it was reached), else by its name.
fn owned(kind: &str, mut t: Box<dyn Transport>) -> io::Result<Box<dyn Transport>> {
    let name = t.describe();
    let key = match crate::serial_number(&mut *t) {
        Ok(s) if !s.trim().is_empty() => format!("{kind}-{}", s.trim()),
        _ => format!("{kind}-{name}"),
    };
    let c = claim(&key).map_err(|e| io::Error::new(e.kind(), format!("{name}: {e}")))?;
    Ok(Box::new(Owned { t, _claim: c }))
}

/// Parse `scsi:<port>:<path>:<target>:<lun>`.
pub fn parse_address(s: &str) -> Option<Address> {
    let rest = s.strip_prefix("scsi:")?;
    let n: Vec<u8> = rest.split(':').map(|p| p.trim().parse().ok()).collect::<Option<_>>()?;
    match n[..] {
        [port, path, target, lun] => Some(Address { port, path, target, lun }),
        _ => None,
    }
}

/// Open a device by a name the user can give: `\\.\Tape0`, `\\.\Changer0`
/// or `scsi:2:0:3:1`.
pub fn open_any(name: &str) -> io::Result<Box<dyn Transport>> {
    match parse_address(name) {
        Some(at) => Ok(Box::new(AdapterTransport::open(at)?)),
        None => Ok(Box::new(DeviceTransport::open(name)?)),
    }
}

/// The library's devices as Windows sees them, found by themselves unless
/// named.
#[derive(Debug, Clone, Default)]
pub struct WindowsDevices {
    /// The changers (`\\.\Changer0` or `scsi:2:0:3:1`); empty: every one
    /// found.
    pub changers: Vec<String>,
    /// The tape drives (`\\.\Tape0`…); empty: every one there is.
    pub drives: Vec<String>,
}

/// Tape devices that exist: `\\.\Tape0` … `\\.\Tape31`.
pub fn tape_names() -> Vec<String> {
    (0..32).map(|i| format!("\\\\.\\Tape{i}")).filter(|n| DeviceTransport::open(n).is_ok()).collect()
}

fn is_changer(t: &mut dyn Transport) -> bool {
    crate::inquiry(t).is_ok_and(|i| i.device_type == crate::TYPE_CHANGER)
}

impl WindowsDevices {
    /// Look for every changer: by their driver's names, then next to the
    /// tape drives on their adapters (the TS3100's changer is LUN 1 of the
    /// first drive's target). A changer found both ways counts once (by its
    /// serial number). Every place tried, and what it was, for `ltocat devices`.
    pub fn find_changers(&self) -> (Vec<String>, Vec<String>) {
        let mut tried = Vec::new();
        let mut out: Vec<String> = Vec::new();
        let mut serials: Vec<String> = Vec::new();
        let mut keep = |name: String, t: &mut dyn Transport, out: &mut Vec<String>| {
            let serial = crate::serial_number(t).unwrap_or_default();
            if serial.is_empty() || !serials.contains(&serial) {
                serials.push(serial);
                out.push(name);
            }
        };
        for i in 0..16 {
            let n = format!("\\\\.\\Changer{i}");
            if let Ok(mut t) = DeviceTransport::open(&n) {
                if is_changer(&mut t) {
                    keep(n, &mut t, &mut out);
                    continue;
                }
                tried.push(format!("{n}: not a changer"));
            }
        }
        let tapes = if self.drives.is_empty() { tape_names() } else { self.drives.clone() };
        let mut seen = Vec::new();
        for n in tapes {
            let Ok(t) = DeviceTransport::open(&n) else { continue };
            let a = match t.address() {
                Ok(a) => a,
                Err(e) => {
                    tried.push(format!("{n}: no SCSI address ({e})"));
                    continue;
                }
            };
            drop(t);
            for lun in 0..8u8 {
                let at = Address { lun, ..a };
                if at == a || seen.contains(&at) {
                    continue;
                }
                seen.push(at);
                match AdapterTransport::open(at) {
                    Ok(mut t) => {
                        if is_changer(&mut t) {
                            let n = t.describe();
                            keep(n, &mut t, &mut out);
                        }
                    }
                    Err(e) => {
                        tried.push(format!("scsi:{}: {e}", at.port));
                        break;
                    }
                }
            }
        }
        (out, tried)
    }
}

impl Devices for WindowsDevices {
    /// The changers named, else every one found (none is fine: standalone
    /// drives only).
    fn open_changers(&self) -> io::Result<Vec<Box<dyn Transport>>> {
        if !self.changers.is_empty() {
            return self.changers.iter().map(|c| owned("changer", open_any(c)?)).collect();
        }
        // one held by another process: an error, not a library gone missing
        self.find_changers().0.iter().filter_map(|n| open_any(n).ok()).map(|t| owned("changer", t)).collect()
    }

    fn open_drives(&self) -> io::Result<Vec<Box<dyn Transport>>> {
        let names = if self.drives.is_empty() { tape_names() } else { self.drives.clone() };
        let mut out: Vec<Box<dyn Transport>> = Vec::new();
        for n in names {
            match DeviceTransport::open(&n) {
                Ok(t) => out.push(owned("drive", Box::new(t))?),
                Err(e) if !self.drives.is_empty() => return Err(e),
                Err(_) => {}
            }
        }
        if out.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no tape drive was found (\\\\.\\Tape0 …); is the tape driver installed, and does the program run as administrator?",
            ));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts_match_windows() {
        // sizes from the Windows SDK, x64
        assert_eq!(size_of::<ScsiPassThroughDirect>(), 56);
        assert_eq!(size_of::<ScsiPassThrough>(), 56);
        assert_eq!(offset_of!(ScsiPassThroughDirect, data_buffer), 24);
        assert_eq!(offset_of!(ScsiPassThroughDirect, cdb), 36);
        assert_eq!(size_of::<ScsiAddress>(), 8);
    }

    /// A device held by this process is held once more within it, and
    /// freed when the last holder goes; a named object another process made
    /// keeps it from being claimed.
    #[test]
    fn claims_are_per_process() {
        let key = format!("test-{}", std::process::id());
        let a = claim(&key).unwrap();
        let b = claim(&key).unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        drop((a, b));
        assert!(HELD.lock().unwrap().get(&key).and_then(Weak::upgrade).is_none());
        // another process's: made here by hand, as it would be
        let other = format!("test-other-{}", std::process::id());
        let name: Vec<u16> = claim_name(&other).encode_utf16().chain(Some(0)).collect();
        let h = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        assert!(!h.is_null());
        let e = claim(&other).err().expect("held elsewhere");
        assert_eq!(e.kind(), io::ErrorKind::ResourceBusy);
        unsafe { CloseHandle(h) };
        assert!(claim(&other).is_ok(), "free once the other lets go");
    }

    #[test]
    fn addresses() {
        assert_eq!(parse_address("scsi:2:0:3:1"), Some(Address { port: 2, path: 0, target: 3, lun: 1 }));
        assert_eq!(parse_address("\\\\.\\Changer0"), None);
    }
}
