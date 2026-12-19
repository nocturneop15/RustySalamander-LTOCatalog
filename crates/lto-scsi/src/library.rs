//! A tape library: the changer and its drives together. A job asks for a
//! tape by barcode ([`Library::acquire`]); the library finds a drive that
//! already holds it, or a free one (unloading the tape used least recently
//! back to its slot) and loads it. Each drive serves one job at a time;
//! with two drives, two tapes are used at once.

use std::io;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::changer::{Changer, Inventory, Kind};
use crate::tape::TapeDrive;
use crate::{Error, Inquiry, Transport};

/// Opens the devices: changers and tape drives (see [`crate::site::Site`]).
pub trait Devices: Send + Sync {
    /// Every changer that can be found; none is fine (standalone drives).
    fn open_changers(&self) -> io::Result<Vec<Box<dyn Transport>>>;
    /// Every tape drive that can be found (the libraries' and standalone ones).
    fn open_drives(&self) -> io::Result<Vec<Box<dyn Transport>>>;
}

/// Why a tape couldn't be loaded.
#[derive(Debug)]
pub enum LoadError {
    /// No slot, drive or mail slot of the library holds the tape.
    NotInLibrary(String),
    /// The caller gave up waiting.
    Cancelled,
    /// A drive has to be emptied, but every slot and the mail slot are full
    /// (or the robot can't reach the mail slot): the tape `tape` stays in
    /// the drive `drive`.
    NoRoom { tape: String, drive: String },
    /// The library failed.
    Scsi(Error),
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LoadError::NotInLibrary(b) => write!(f, "tape {b} is not in the library"),
            LoadError::Cancelled => write!(f, "cancelled"),
            LoadError::NoRoom { tape, drive } => write!(f, "{}", no_room_text(tape, drive)),
            LoadError::Scsi(e) => write!(f, "{e}"),
        }
    }
}

/// What [`LoadError::NoRoom`] says.
pub fn no_room_text(tape: &str, drive: &str) -> String {
    format!("tape {tape} in drive {drive} can't be put away: every slot of the library is full, and its mail slot is full or its door is open. Take a tape out of the mail slot (or a magazine), then start again")
}

impl From<Error> for LoadError {
    fn from(e: Error) -> LoadError {
        LoadError::Scsi(e)
    }
}

/// A drive and what it holds.
pub struct DriveState {
    pub drive: TapeDrive,
    pub(crate) last_used: Instant,
}

impl DriveState {
    pub(crate) fn new(drive: TapeDrive) -> DriveState {
        DriveState { drive, last_used: Instant::now() - Duration::from_secs(3600) }
    }
}

/// One drive of the library.
pub struct DriveCell {
    /// Its element address in the changer.
    pub element: u16,
    /// Its serial number.
    pub serial: String,
    /// Its device (`\\.\Tape0`).
    pub name: String,
    /// The barcode of the tape in it, readable without waiting for the drive.
    tape: Mutex<Option<String>>,
    state: Mutex<DriveState>,
}

impl DriveCell {
    /// The barcode of the tape in it.
    pub fn tape(&self) -> Option<String> {
        self.tape.lock().unwrap().clone()
    }
}

struct ChangerState {
    changer: Changer,
    inv: Inventory,
    /// Whether the last rescan had the library scan (`None`: no rescan).
    scanned: Option<bool>,
}

/// A tape loaded in a drive, for one job. Dropping it frees the drive; the
/// tape stays loaded for the next job that wants it.
pub struct Lease<'a> {
    pub barcode: String,
    pub drive_name: String,
    pub(crate) guard: MutexGuard<'a, DriveState>,
    /// A standalone drive: its eject button is locked while the lease lasts.
    pub(crate) standalone: bool,
}

impl Lease<'_> {
    pub fn drive(&mut self) -> &mut TapeDrive {
        &mut self.guard.drive
    }

    /// A standalone drive (its tape was identified from the cartridge); else
    /// a library's, whose tape is the one the library says it put there.
    pub fn standalone(&self) -> bool {
        self.standalone
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        self.guard.last_used = Instant::now();
        if self.standalone {
            let _ = self.guard.drive.prevent_removal(false);
        }
    }
}

/// A changer with its drives.
pub struct Library {
    changer: Mutex<ChangerState>,
    pub drives: Vec<DriveCell>,
    /// The changer's identification, for messages.
    pub identity: Inquiry,
    /// The changer's device, for messages.
    pub changer_name: String,
    /// Things noticed while opening (a drive whose serial number didn't
    /// match), for the status line.
    pub notes: Vec<String>,
    /// How people know it: its product, numbered when there are several.
    pub name: String,
}

/// How long a tape may take to become ready after it is put into a drive.
/// How long Eject waits for the robot to be able to reach the mail slot.
pub const MAIL_WAIT: Duration = Duration::from_secs(180);
pub(crate) const LOAD_LIMIT: Duration = Duration::from_secs(5 * 60);

impl Library {
    /// Open the first changer with every drive that can be found (a
    /// single library; [`crate::site::Site`] handles several, and
    /// standalone drives).
    pub fn open(devices: &dyn Devices) -> Result<Library, Error> {
        let changer = devices.open_changers()?.into_iter().next().ok_or_else(|| Error::Protocol("no tape library (medium changer) was found".into()))?;
        let mut notes = Vec::new();
        let mut found = crate::site::drives_with_serials(devices.open_drives()?, &mut notes);
        let mut lib = Library::with_drives(changer, &mut found, true)?;
        lib.notes.splice(0..0, notes);
        if lib.drives.is_empty() {
            return Err(Error::Protocol("none of the library's drives was found as a tape device".into()));
        }
        Ok(lib)
    }

    /// Open a changer and take its drives out of `found` (serial number,
    /// drive), matched to the changer's drive elements by serial number; by
    /// order only when `by_order` and that leaves no doubt. A library whose
    /// drives aren't found is still opened (its mail slot works), without
    /// drives.
    pub fn with_drives(changer: Box<dyn Transport>, found: &mut Vec<(String, TapeDrive)>, by_order: bool) -> Result<Library, Error> {
        let mut changer = Changer::new(changer);
        let identity = changer.inquiry()?;
        let changer_name = changer.describe();
        // only a medium changer gets changer commands (MOVE MEDIUM…)
        if identity.device_type != crate::TYPE_CHANGER {
            return Err(Error::Protocol(format!("{changer_name} is not a medium changer (device type {:#04x}, {} {})", identity.device_type, identity.vendor, identity.product)));
        }
        let inv = changer.inventory()?;
        let mut notes = Vec::new();
        let mut drives = Vec::new();
        let mut unmatched: Vec<&crate::changer::Element> = Vec::new();
        for el in &inv.drives {
            let at = el.device_id.as_deref().and_then(|id| found.iter().position(|(s, _)| !s.is_empty() && id.trim_end().ends_with(s.as_str())));
            match at {
                Some(i) => {
                    let (serial, drive) = found.remove(i);
                    drives.push(cell(el.address, serial, drive, el.barcode.clone().filter(|_| el.full)));
                }
                None => unmatched.push(el),
            }
        }
        // a drive the changer identifies, but no device matches, isn't
        // connected to this computer (or is seen under another serial
        // number): it isn't used. Matching it to a device by order would make
        // a job for its tape go to another drive's tape.
        let (named, anonymous): (Vec<_>, Vec<_>) = unmatched.into_iter().partition(|el| el.device_id.as_deref().is_some_and(|id| !id.trim().is_empty()));
        for el in named {
            notes.push(format!(
                "drive element {:#06x} is the drive {}, which isn't among this computer's tape devices; it isn't used",
                el.address,
                el.device_id.as_deref().unwrap_or("").trim()
            ));
        }
        // a changer that doesn't identify its drives: match by order, when
        // that leaves no doubt (no drive identified, as many devices as drives)
        if !anonymous.is_empty() {
            if by_order && drives.is_empty() && anonymous.len() == found.len() {
                notes.push("the changer doesn't identify its drives; they are matched in order".into());
                for (el, (serial, drive)) in anonymous.into_iter().zip(found.drain(..)) {
                    drives.push(cell(el.address, serial, drive, el.barcode.clone().filter(|_| el.full)));
                }
            } else {
                for el in anonymous {
                    notes.push(format!("drive element {:#06x} has no tape device", el.address));
                }
            }
        }
        if drives.is_empty() {
            notes.push(format!("none of the drives of the library at {changer_name} was found as a tape device"));
        }
        drives.sort_by_key(|d| d.element);
        let name = identity.product.trim().to_owned();
        Ok(Library { changer: Mutex::new(ChangerState { changer, inv, scanned: None }), drives, identity, changer_name, notes, name })
    }

    /// Whether one of its drives holds the tape.
    pub fn holds(&self, barcode: &str) -> bool {
        self.drives.iter().any(|d| d.tape().is_some_and(|t| t.eq_ignore_ascii_case(barcode)))
    }

    /// The changer's inventory as last read or updated.
    pub fn inventory(&self) -> Inventory {
        self.changer.lock().unwrap().inv.clone()
    }

    /// Read the inventory from the changer again (after the mail slot or a
    /// magazine was used); `rescan` also has it scan every barcode (slow).
    pub fn refresh(&self, rescan: bool) -> Result<Inventory, Error> {
        let mut c = self.changer.lock().unwrap();
        if rescan {
            c.scanned = Some(c.changer.rescan()?);
        }
        c.inv = c.changer.inventory()?;
        for d in &self.drives {
            let el = c.inv.drives.iter().find(|e| e.address == d.element);
            *d.tape.lock().unwrap() = el.filter(|e| e.full).and_then(|e| e.barcode.clone());
        }
        Ok(c.inv.clone())
    }

    /// The last rescan was answered at once, from the barcodes the library
    /// last read, without scanning ([`Changer::rescan`]).
    pub fn rescan_unscanned(&self) -> bool {
        self.changer.lock().unwrap().scanned == Some(false)
    }

    /// Whether the library is still taking in what was put into its mail
    /// slot (as last read): a mail slot holds a tape whose barcode it hasn't
    /// read yet, or one the robot can't reach yet (the door just closed).
    pub fn settling(&self) -> bool {
        self.changer.lock().unwrap().inv.mail_slots.iter().any(|e| e.full && (e.barcode.is_none() || !e.accessible))
    }

    /// Whether the tape is in the library where the robot can reach it.
    pub fn reachable(&self, barcode: &str) -> bool {
        self.changer.lock().unwrap().inv.find(barcode).is_some_and(|e| e.accessible)
    }

    /// Whether the tape is in the library (slot, drive or mail slot).
    pub fn has(&self, barcode: &str) -> bool {
        self.changer.lock().unwrap().inv.find(barcode).is_some()
    }

    /// Load the tape `barcode` into a drive and hand it over. Waits while
    /// every drive is busy, asking `cancelled` now and then.
    pub fn acquire(&self, barcode: &str, cancelled: &dyn Fn() -> bool) -> Result<Lease<'_>, LoadError> {
        let mut stale = 0;
        loop {
            if cancelled() {
                return Err(LoadError::Cancelled);
            }
            // a drive that holds it already: wait for it
            if let Some(cell) = self.drives.iter().find(|d| d.tape().is_some_and(|t| t.eq_ignore_ascii_case(barcode))) {
                if let Ok(mut g) = cell.state.try_lock() {
                    g.drive.wait_ready(LOAD_LIMIT)?;
                    return Ok(Lease { barcode: barcode.to_owned(), drive_name: cell.name.clone(), guard: g, standalone: false });
                }
                std::thread::sleep(Duration::from_millis(300));
                continue;
            }
            let Some(from) = self.changer.lock().unwrap().inv.find(barcode).map(|e| e.address) else {
                return Err(LoadError::NotInLibrary(barcode.to_owned()));
            };
            if self.drives.is_empty() {
                return Err(LoadError::Scsi(Error::Protocol(format!("tape {barcode} is in the library at {}, but none of its drives was found", self.changer_name))));
            }
            // a free drive: an empty one, else the one used least recently
            let mut free: Vec<(&DriveCell, MutexGuard<'_, DriveState>)> = self.drives.iter().filter_map(|d| d.state.try_lock().ok().map(|g| (d, g))).collect();
            free.sort_by_key(|(d, g)| (d.tape().is_some(), g.last_used));
            let Some((cell, mut g)) = free.into_iter().next() else {
                std::thread::sleep(Duration::from_millis(300));
                continue;
            };
            if cell.tape().is_some() {
                self.unload_locked(cell, &mut g)?;
            }
            {
                let mut c = self.changer.lock().unwrap();
                let transport = c.inv.transports[0].address;
                let r = c.changer.move_medium(transport, from, cell.element);
                if let Err(e) = r {
                    // what is where now? (tapes taken out or put in by hand)
                    if let Ok(inv) = c.changer.inventory() {
                        c.inv = inv;
                    }
                    let moved_by_hand = e.sense().is_some_and(|s| s.asc == 0x3B && matches!(s.ascq, 0x0D | 0x0E));
                    if moved_by_hand && stale < 2 {
                        stale += 1;
                        drop(c);
                        drop(g);
                        continue;
                    }
                    return Err(e.into());
                }
                c.inv.moved(from, cell.element);
            }
            *cell.tape.lock().unwrap() = Some(barcode.to_owned());
            // drives in libraries load a tape put into them by themselves; LOAD is harmless if so
            let _ = g.drive.load();
            g.drive.wait_ready(LOAD_LIMIT)?;
            return Ok(Lease { barcode: barcode.to_owned(), drive_name: cell.name.clone(), guard: g, standalone: false });
        }
    }

    /// Unload the tape of a drive held by the caller and put it away: into
    /// the slot it came from if that is free, else the first free slot, else
    /// a free mail slot (the slots are all full once a magazine was changed
    /// while a tape was in a drive). Where it goes is found first: with no
    /// room the tape stays loaded.
    fn unload_locked(&self, cell: &DriveCell, g: &mut DriveState) -> Result<(), LoadError> {
        let room = |inv: &Inventory| {
            let home = inv.at(cell.element).and_then(|e| e.source).filter(|&s| inv.at(s).is_some_and(|e| e.kind == Kind::Slot && !e.full));
            let mail = || inv.mail_slots.iter().find(|e| !e.full && e.accessible).map(|e| e.address);
            home.or_else(|| inv.free_slot()).or_else(mail)
        };
        let mut c = self.changer.lock().unwrap();
        let mut to = room(&c.inv);
        if to.is_none() {
            // a slot may have been emptied since it was last looked at
            c.inv = c.changer.inventory()?;
            if c.inv.at(cell.element).is_some_and(|e| !e.full) {
                *cell.tape.lock().unwrap() = None;
                return Ok(());
            }
            to = room(&c.inv);
        }
        let tape = cell.tape().unwrap_or_default();
        let Some(to) = to else {
            crate::log!("{}: tape {tape} in {} can't be put away: no free slot or mail slot", self.changer_name, cell.name);
            return Err(LoadError::NoRoom { tape, drive: cell.name.clone() });
        };
        if c.inv.at(to).is_some_and(|e| e.kind == Kind::MailSlot) {
            crate::log!("{}: no slot is free: tape {tape} goes from {} into the mail slot", self.changer_name, cell.name);
        }
        g.drive.unload()?;
        let transport = c.inv.transports[0].address;
        c.changer.move_medium(transport, cell.element, to)?;
        c.inv.moved(cell.element, to);
        *cell.tape.lock().unwrap() = None;
        Ok(())
    }

    /// Put every tape in the drives back into the slots (waits for jobs);
    /// with every slot full, into the mail slot.
    pub fn unload_all(&self) -> Result<(), LoadError> {
        for cell in &self.drives {
            let mut g = cell.state.lock().unwrap();
            if cell.tape().is_some() {
                self.unload_locked(cell, &mut g)?;
            }
        }
        Ok(())
    }

    /// Move the tape to the mail slot, so it can be taken out. While the
    /// robot can't reach the mail slot (its door open, or the library still
    /// taking in what was done there), wait for it, at most [`MAIL_WAIT`],
    /// asking `cancelled` now and then.
    pub fn export(&self, barcode: &str, cancelled: &dyn Fn() -> bool) -> Result<(), LoadError> {
        // out of a drive first
        if let Some(cell) = self.drives.iter().find(|d| d.tape().is_some_and(|t| t.eq_ignore_ascii_case(barcode))) {
            let mut g = cell.state.lock().unwrap();
            self.unload_locked(cell, &mut g)?;
        }
        let start = Instant::now();
        loop {
            {
                let mut c = self.changer.lock().unwrap();
                let from = c.inv.find(barcode).map(|e| (e.address, e.kind)).ok_or_else(|| LoadError::NotInLibrary(barcode.to_owned()))?;
                if from.1 == Kind::MailSlot {
                    return Ok(());
                }
                if let Some(to) = c.inv.mail_slots.iter().find(|e| !e.full && e.accessible).map(|e| e.address) {
                    let transport = c.inv.transports[0].address;
                    c.changer.move_medium(transport, from.0, to)?;
                    c.inv.moved(from.0, to);
                    return Ok(());
                }
                let unreachable = c.inv.mail_slots.iter().any(|e| !e.accessible);
                if !unreachable || start.elapsed() >= MAIL_WAIT {
                    let why = if unreachable {
                        "the robot can't reach the mail slot: close its door, and wait until the library has read it"
                    } else {
                        "the mail slot is full: take the tape out of it first"
                    };
                    return Err(LoadError::Scsi(Error::Protocol(why.into())));
                }
            }
            let pause = Instant::now();
            while pause.elapsed() < Duration::from_secs(3) {
                if cancelled() {
                    return Err(LoadError::Cancelled);
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            self.refresh(false)?;
        }
    }

    /// Move a tape from the mail slot into a free storage slot.
    pub fn import(&self, barcode: &str) -> Result<u16, LoadError> {
        let mut c = self.changer.lock().unwrap();
        let from = c.inv.find(barcode).filter(|e| e.kind == Kind::MailSlot).map(|e| e.address).ok_or_else(|| LoadError::NotInLibrary(barcode.to_owned()))?;
        let to = c.inv.free_slot().ok_or_else(|| LoadError::Scsi(Error::Protocol("the library has no free slot".into())))?;
        let transport = c.inv.transports[0].address;
        c.changer.move_medium(transport, from, to)?;
        c.inv.moved(from, to);
        Ok(to)
    }
}

fn cell(element: u16, serial: String, drive: TapeDrive, tape: Option<String>) -> DriveCell {
    DriveCell { element, name: drive.describe(), serial, tape: Mutex::new(tape), state: Mutex::new(DriveState::new(drive)) }
}
