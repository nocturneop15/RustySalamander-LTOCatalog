//! Jobs on the simulated library.

use std::sync::Mutex;

use lto_sim::{Config, SimLibrary};

use lto_scsi::site::{Holds, Places};

use super::*;

fn archive() -> (SimLibrary, Archive) {
    let sim = SimLibrary::new(&Config::default());
    let a = Archive::new(Box::new(sim.clone()), Catalog::in_memory().unwrap(), "test");
    (sim, a)
}

/// Collects what is read.
#[derive(Default)]
struct Got {
    dirs: Vec<String>,
    files: Vec<(String, Vec<u8>)>,
    skip: Vec<String>,
}

impl ReadSink for Got {
    fn dir(&mut self, path: &str, _: Time) -> io::Result<()> {
        self.dirs.push(path.into());
        Ok(())
    }
    fn begin(&mut self, path: &str, _: u64, _: Time) -> io::Result<bool> {
        if self.skip.iter().any(|s| s == path) {
            return Ok(false);
        }
        self.files.push((path.into(), Vec::new()));
        Ok(true)
    }
    fn write(&mut self, data: &[u8]) -> io::Result<bool> {
        self.files.last_mut().unwrap().1.extend_from_slice(data);
        Ok(true)
    }
    fn end(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// What a person does when asked: one per question, in order.
type Act = Box<dyn FnOnce() + Send>;

/// Answers questions about missing tapes from a list, recording them and
/// where the tape could be put.
struct Answers {
    answers: Mutex<Vec<Answer>>,
    asked: Mutex<Vec<String>>,
    places: Mutex<Vec<Places>>,
    /// Put this tape into the mail slot when asked.
    insert: Mutex<Option<(SimLibrary, lto_sim::Cart)>>,
    /// What the person does when asked (before answering).
    acts: Mutex<Vec<Act>>,
}

impl Answers {
    fn new(a: &[Answer]) -> Answers {
        Answers {
            answers: Mutex::new(a.iter().rev().copied().collect()),
            asked: Mutex::new(Vec::new()),
            places: Mutex::new(Vec::new()),
            insert: Mutex::new(None),
            acts: Mutex::new(Vec::new()),
        }
    }

    fn then(self, act: impl FnOnce() + Send + 'static) -> Answers {
        self.acts.lock().unwrap().insert(0, Box::new(act));
        self
    }
}

impl Ui for Answers {
    fn missing_tape(&self, barcode: &str, _: Option<&Tape>, _: bool, places: &Places) -> Answer {
        self.asked.lock().unwrap().push(barcode.into());
        self.places.lock().unwrap().push(places.clone());
        if let Some((sim, cart)) = self.insert.lock().unwrap().take() {
            sim.insert(cart).unwrap();
        }
        if let Some(act) = self.acts.lock().unwrap().pop() {
            act();
        }
        self.answers.lock().unwrap().pop().unwrap_or(Answer::Cancel)
    }
}

fn tree(dir: &Path) {
    fs::create_dir_all(dir.join("sub\\empty")).unwrap();
    fs::write(dir.join("a.txt"), b"alpha").unwrap();
    fs::write(dir.join("sub\\b.bin"), vec![9u8; 700_000]).unwrap();
}

#[test]
fn write_read_across_tapes() {
    let (_sim, a) = archive();
    let t = std::env::temp_dir().join(format!("lto-archive-{}", std::process::id()));
    let src = t.join("src");
    tree(&src);
    a.format("LTO001L5", "one", &NewTape).unwrap();
    a.format("LTO002L5", "two", &NewTape).unwrap();
    let mut last = (0, 0);
    a.write("LTO001L5", &[(src.clone(), "backup".into())], &NoUi, &mut |d, t| {
        last = (d, t);
        true
    })
    .unwrap();
    assert_eq!(last, (700_005, 700_005));
    a.write("LTO002L5", &[(src.join("a.txt"), "x\\a.txt".into())], &NoUi, &mut |_, _| true).unwrap();

    // the catalog knows, without a tape
    {
        let c = a.catalog.lock().unwrap();
        let t1 = c.tape("LTO001L5").unwrap().unwrap();
        assert_eq!((t1.files, t1.bytes, t1.generation, t1.name.as_str()), (2, 700_005, 2, "one"));
        assert!(t1.remaining.is_some());
        assert!(c.children("LTO001L5", "backup\\sub\\empty").unwrap().unwrap().is_empty());
    }

    let mut got = Got::default();
    a.read(&["LTO002L5\\x".into(), "LTO001L5\\backup".into()], &mut got, &NoUi).unwrap();
    let names: Vec<&str> = got.files.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names.len(), 3);
    assert!(names.contains(&"LTO001L5\\backup\\a.txt") && names.contains(&"LTO001L5\\backup\\sub\\b.bin") && names.contains(&"LTO002L5\\x\\a.txt"));
    assert!(got.dirs.contains(&"LTO001L5\\backup\\sub\\empty".to_string()));
    let b = &got.files.iter().find(|(n, _)| n.ends_with("b.bin")).unwrap().1;
    assert_eq!(b, &vec![9u8; 700_000]);

    // a file not wanted is passed over; a path that isn't there is reported
    let mut got = Got { skip: vec!["LTO001L5\\backup\\sub\\b.bin".into()], ..Got::default() };
    let e = a.read(&["LTO001L5\\backup".into(), "LTO001L5\\nope".into()], &mut got, &NoUi).unwrap_err();
    assert!(matches!(e, Error::Missing(ref m) if m == &vec!["LTO001L5\\nope".to_string()]));
    assert_eq!(got.files.len(), 1);

    // rename, mkdir, delete
    a.rename("LTO001L5", "backup\\a.txt", "backup\\renamed.txt", &NoUi).unwrap();
    a.mkdir("LTO001L5", "new\\deep", &NoUi).unwrap();
    a.delete("LTO001L5", &["backup\\sub".into()], &NoUi).unwrap();
    let c = a.catalog.lock().unwrap();
    assert!(c.entry("LTO001L5", "backup\\renamed.txt").unwrap().is_some());
    assert!(c.entry("LTO001L5", "backup\\sub").unwrap().is_none());
    assert!(c.is_dir("LTO001L5", "new\\deep").unwrap());
    assert_eq!(c.tape("LTO001L5").unwrap().unwrap().generation, 5);
    drop(c);
    assert!(matches!(a.mkdir("LTO001L5", "", &NoUi), Err(Error::Refused(_))));
    fs::remove_dir_all(&t).unwrap();
}

#[test]
fn missing_tapes_are_asked_for() {
    let (sim, a) = archive();
    a.format("LTO003L5", "", &NewTape).unwrap();
    a.format("LTO004L5", "", &NewTape).unwrap();
    let t = std::env::temp_dir().join(format!("lto-archive-m-{}", std::process::id()));
    fs::create_dir_all(&t).unwrap();
    fs::write(t.join("f.txt"), b"f").unwrap();
    a.write("LTO003L5", &[(t.join("f.txt"), "f.txt".into())], &NoUi, &mut |_, _| true).unwrap();
    a.write("LTO004L5", &[(t.join("f.txt"), "g.txt".into())], &NoUi, &mut |_, _| true).unwrap();
    a.site().unwrap().unload_all().unwrap();
    // both tapes taken out of the library
    let c3 = sim.remove("LTO003L5").unwrap();
    sim.remove("LTO004L5").unwrap();

    // asked for 3: inserted, retried, read; asked for 4: skipped
    let ui = Answers::new(&[Answer::Retry, Answer::Skip]);
    *ui.insert.lock().unwrap() = Some((sim.clone(), c3));
    let mut got = Got::default();
    let e = a.read(&["LTO003L5\\f.txt".into(), "LTO004L5\\g.txt".into()], &mut got, &ui).unwrap_err();
    assert!(matches!(e, Error::Skipped(ref s) if s == &vec!["LTO004L5".to_string()]), "{e:?}");
    assert_eq!(*ui.asked.lock().unwrap(), vec!["LTO003L5".to_string(), "LTO004L5".to_string()]);
    assert_eq!(got.files, vec![("LTO003L5\\f.txt".to_string(), b"f".to_vec())]);
    // the catalog knows where 3 is now
    assert!(a.catalog.lock().unwrap().tape("LTO003L5").unwrap().unwrap().in_library());
    assert!(!a.catalog.lock().unwrap().tape("LTO004L5").unwrap().unwrap().in_library());
    // writing to a missing tape: cancelled
    let e = a.write("LTO004L5", &[(t.join("f.txt"), "h.txt".into())], &Answers::new(&[Answer::Cancel]), &mut |_, _| true).unwrap_err();
    assert!(matches!(e, Error::NotInLibrary(_)));
    fs::remove_dir_all(&t).unwrap();
}

#[test]
fn a_stale_catalog_refuses_changes() {
    let (_sim, a) = archive();
    a.format("LTO005L5", "", &NewTape).unwrap();
    // another program changed the tape since: the catalog holds generation 1, the tape 2
    {
        let site = a.site().unwrap();
        let mut l = site.acquire("LTO005L5", &|_| None, &|| false).unwrap();
        let mut v = Volume::mount(l.drive(), "LTO005L5", "other").unwrap();
        v.index.make_dirs("from elsewhere", Time::now()).unwrap();
        v.commit().unwrap();
    }
    let e = a.mkdir("LTO005L5", "mine", &NoUi).unwrap_err();
    assert!(matches!(e, Error::StaleCatalog(_)));
    let c = a.catalog.lock().unwrap();
    assert!(c.is_dir("LTO005L5", "from elsewhere").unwrap(), "updated from the tape");
    assert!(!c.is_dir("LTO005L5", "mine").unwrap());
    drop(c);
    // now it is current: the change is made
    a.mkdir("LTO005L5", "mine", &NoUi).unwrap();
    // import of a tape without LTFS
    assert!(a.import("LTO006L5", &NoUi).unwrap().is_none());
    assert!(!a.catalog.lock().unwrap().tape("LTO006L5").unwrap().unwrap().is_ltfs());
}

#[test]
fn not_enough_space() {
    let mut cfg = Config::default();
    cfg.capacity = 64 * 1024 * 1024;
    let sim = SimLibrary::new(&cfg);
    let a = Archive::new(Box::new(sim), Catalog::in_memory().unwrap(), "test");
    a.format("LTO001L5", "", &NewTape).unwrap();
    let t = std::env::temp_dir().join(format!("lto-archive-s-{}", std::process::id()));
    fs::create_dir_all(&t).unwrap();
    fs::write(t.join("big.bin"), vec![1u8; 70 * 1024 * 1024]).unwrap();
    let e = a.write("LTO001L5", &[(t.join("big.bin"), "big.bin".into())], &NoUi, &mut |_, _| true).unwrap_err();
    assert!(matches!(e, Error::NoSpace(..)), "{e}");
    fs::remove_dir_all(&t).unwrap();
}

// ---- standalone drives and several libraries ----

/// A file to copy onto tapes, in its own folder.
fn one_file(tag: &str) -> PathBuf {
    let t = std::env::temp_dir().join(format!("lto-archive-{tag}-{}", std::process::id()));
    fs::create_dir_all(&t).unwrap();
    fs::write(t.join("f.txt"), b"standalone").unwrap();
    t
}

/// No library, one standalone drive: a new tape is formatted in it, used,
/// taken out; asked for again, it is put back by hand.
#[test]
fn standalone_drive_without_a_library() {
    let drive = SimLibrary::new(&lto_sim::Config::standalone(11));
    let a = Archive::new(Box::new(drive.clone()), Catalog::in_memory().unwrap(), "test");
    let site = a.site().unwrap();
    assert!(site.libraries.is_empty());
    assert_eq!(site.standalone.len(), 1);
    let name = site.standalone[0].name.clone();
    drop(site);

    // nothing in the drive: asked for it, and where to put it
    let ui = Answers::new(&[Answer::Cancel]);
    let e = a.format("NEW001L5", "", &ui).unwrap_err();
    assert!(matches!(e, Error::NotInLibrary(_)), "{e}");
    let places = ui.places.lock().unwrap()[0].clone();
    assert!(places.libraries.is_empty());
    assert_eq!(places.drives, vec![(name.clone(), Holds::Empty)]);
    assert_eq!(places.ejected, None, "an empty drive needs no room made");

    // a brand-new tape (no barcode in its memory, no LTFS) is taken by Format
    drive.insert_drive(0, lto_sim::Cart::new("NEW001L5", lto_sim::Config::default().capacity)).unwrap();
    a.format("NEW001L5", "neu", &NewTape).unwrap();
    let t = one_file("sd");
    a.write("NEW001L5", &[(t.join("f.txt"), "f.txt".into())], &NoUi, &mut |_, _| true).unwrap();
    assert_eq!(a.catalog.lock().unwrap().tape("NEW001L5").unwrap().unwrap().location, format!("drive {name}"));

    // while a job has the drive, its eject button is locked
    {
        let site = a.site().unwrap();
        let lease = site.acquire("NEW001L5", &|_| None, &|| false).unwrap();
        assert!(drive.drive_locked(0));
        assert!(drive.take_drive(0).is_none(), "can't be taken out during a job");
        drop(lease);
        assert!(!drive.drive_locked(0));
    }

    // taken out: reading asks for it; it is put back and read
    let cart = drive.take_drive(0).unwrap();
    let d2 = drive.clone();
    let ui = Answers::new(&[Answer::Retry]).then(move || d2.insert_drive(0, cart).unwrap());
    let mut got = Got::default();
    a.read(&["NEW001L5\\f.txt".into()], &mut got, &ui).unwrap();
    assert_eq!(got.files, vec![("NEW001L5\\f.txt".to_string(), b"standalone".to_vec())]);
    assert_eq!(*ui.asked.lock().unwrap(), vec!["NEW001L5".to_string()]);
    fs::remove_dir_all(&t).unwrap();
}

/// The wrong tape is in the only standalone drive: it is ejected to make
/// room, the person swaps the tapes, and the job goes on.
#[test]
fn the_wrong_tape_is_ejected_to_make_room() {
    let drive = SimLibrary::new(&lto_sim::Config::standalone(11));
    let a = Archive::new(Box::new(drive.clone()), Catalog::in_memory().unwrap(), "test");
    for b in ["AAA001L5", "BBB001L5"] {
        drive.insert_drive(0, lto_sim::Cart::new(b, lto_sim::Config::default().capacity)).unwrap();
        a.format(b, "", &NewTape).unwrap();
        a.mkdir(b, "d", &NoUi).unwrap();
        a.site().unwrap().eject(b, &|| false).unwrap();
        *SHELF.lock().unwrap() = Some(drive.take_drive(0).unwrap());
        if b == "AAA001L5" {
            KEPT.lock().unwrap().replace(SHELF.lock().unwrap().take().unwrap());
        }
    }
    drive.insert_drive(0, KEPT.lock().unwrap().take().unwrap()).unwrap();
    // A is in the drive, B is wanted
    let d2 = drive.clone();
    let ui = Answers::new(&[Answer::Retry]).then(move || {
        let a_out = d2.take_drive(0).expect("A was ejected and can be taken");
        assert_eq!(a_out.barcode, "AAA001L5");
        d2.insert_drive(0, SHELF.lock().unwrap().take().unwrap()).unwrap();
    });
    a.mkdir("BBB001L5", "e", &ui).unwrap();
    let places = ui.places.lock().unwrap()[0].clone();
    let name = a.site().unwrap().standalone[0].name.clone();
    assert_eq!(places.ejected, Some((name.clone(), Holds::Tape("AAA001L5".into()))));
    assert_eq!(places.drives, vec![(name, Holds::Empty)]);
    assert!(a.catalog.lock().unwrap().is_dir("BBB001L5", "e").unwrap());
}

static SHELF: Mutex<Option<lto_sim::Cart>> = Mutex::new(None);
static KEPT: Mutex<Option<lto_sim::Cart>> = Mutex::new(None);

/// A tape in a standalone drive without a barcode in its memory is known
/// by its LTFS volume: its UUID in the catalog, or its volume serial.
#[test]
fn tapes_without_a_barcode_are_known_by_their_volume() {
    let drive = SimLibrary::new(&lto_sim::Config::standalone(11));
    let a = Archive::new(Box::new(drive.clone()), Catalog::in_memory().unwrap(), "test");
    let strip = |d: &SimLibrary, b: &str| d.with_cart(b, |c| c.attrs.retain(|(_, id), _| *id != lto_scsi::tape::attr::BARCODE)).unwrap();
    let swap = |d: &SimLibrary, cart: lto_sim::Cart| {
        let _ = d.take_drive(0);
        d.insert_drive(0, cart).unwrap();
    };

    // seen before: found by the UUID of its volume
    drive.insert_drive(0, lto_sim::Cart::new("UUI001L5", lto_sim::Config::default().capacity)).unwrap();
    a.format("UUI001L5", "", &NewTape).unwrap();
    strip(&drive, "UUI001L5");
    a.reopen_if_idle();
    a.inventory(false).unwrap();
    assert_eq!(a.site().unwrap().standalone[0].holds(), Holds::Tape("UUI001L5".into()));

    // formatted elsewhere, never seen: named by its volume serial
    let other = lto_sim::SimLibrary::new(&lto_sim::Config::standalone(12));
    let cart = {
        other.insert_drive(0, lto_sim::Cart::new("OTH001L5", lto_sim::Config::default().capacity)).unwrap();
        let mut d = lto_scsi::tape::TapeDrive::new(other.drive(0));
        ltfs::format(&mut d, "OTH001L5", "", "other").unwrap();
        strip(&other, "OTH001L5");
        other.take_drive(0).unwrap()
    };
    swap(&drive, cart.clone());
    a.reopen_if_idle();
    a.inventory(false).unwrap();
    assert_eq!(a.site().unwrap().standalone[0].holds(), Holds::Tape("OTH001".into()), "the VOL1 serial");

    // ... unless the catalog knows tapes not yet imported whose barcodes
    // start so: two of them can't be told apart
    a.catalog.lock().unwrap().set_locations(&[("OTH001L5".into(), "shelf".into()), ("OTH001L6".into(), "shelf".into())]).unwrap();
    a.reopen_if_idle();
    a.inventory(false).unwrap();
    assert_eq!(a.site().unwrap().standalone[0].holds(), Holds::Unknown, "two tapes start with its serial");
    // one is a guess: the drive holds it, but a job uses it only once the
    // person says it is that tape
    a.catalog.lock().unwrap().forget("OTH001L6").unwrap();
    a.reopen_if_idle();
    a.inventory(false).unwrap();
    assert_eq!(a.site().unwrap().standalone[0].holds(), Holds::Tape("OTH001L5".into()));
    let e = a.import("OTH001L5", &NoUi).unwrap_err();
    assert!(matches!(e, Error::Refused(_)) && e.to_string().contains("OTH001"), "{e}");
    struct ItIs(Mutex<Vec<(String, String)>>);
    impl Ui for ItIs {
        fn missing_tape(&self, _: &str, _: Option<&Tape>, _: bool, _: &Places) -> Answer {
            Answer::Cancel
        }
        fn confirm_identity(&self, barcode: &str, _: &str, serial: &str) -> bool {
            self.0.lock().unwrap().push((barcode.into(), serial.into()));
            true
        }
    }
    let ui = ItIs(Mutex::new(Vec::new()));
    assert!(a.import("OTH001L5", &ui).unwrap().is_some());
    assert_eq!(*ui.0.lock().unwrap(), vec![("OTH001L5".to_string(), "OTH001".to_string())]);
    // said once: the barcode is in its memory now
    let memory = drive.cart("OTH001L5").unwrap().attrs.get(&(0, lto_scsi::tape::attr::BARCODE)).map(|(_, v)| String::from_utf8_lossy(v).trim().to_owned());
    assert_eq!(memory.as_deref(), Some("OTH001L5"));
    a.reopen_if_idle();
    a.mkdir("OTH001L5", "d", &NoUi).unwrap();

    // a blank tape without a barcode can't be told: only Format takes it
    swap(&drive, lto_sim::Cart::new("", lto_sim::Config::default().capacity));
    a.reopen_if_idle();
    a.inventory(false).unwrap();
    assert_eq!(a.site().unwrap().standalone[0].holds(), Holds::Unknown);
    let e = a.import("UUI001L5", &NoUi).unwrap_err();
    assert!(matches!(e, Error::NotInLibrary(_)), "{e}");
}

/// Two libraries and a standalone drive: each library loads its own
/// tapes, a tape moved by hand to the standalone drive is used there, the
/// question names every place, and a barcode in both libraries is noted.
#[test]
fn two_libraries_and_a_standalone_drive() {
    let dir = std::env::temp_dir().join(format!("lto-archive-site-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let sim = lto_sim::SimSite::persistent(&dir.join("sim-library.bin"), 2, 1).unwrap();
    let a = Archive::new(Box::new(sim.clone()), Catalog::in_memory().unwrap(), "test");
    let site = a.site().unwrap();
    assert_eq!(site.libraries.len(), 2);
    assert!(site.libraries.iter().all(|l| l.drives.len() == 2), "each library found its own drives");
    assert_eq!(site.standalone.len(), 1);
    assert_eq!(site.drive_count(), 5);
    let (lib1, lib2, sd) = (site.libraries[0].name.clone(), site.libraries[1].name.clone(), site.standalone[0].name.clone());
    assert_ne!(lib1, lib2);
    drop(site);

    // a tape of each library, by its own robot
    let t = one_file("site");
    for b in ["LTO001L5", "LT2001L5"] {
        a.format(b, "", &NewTape).unwrap();
        a.write(b, &[(t.join("f.txt"), "f.txt".into())], &NoUi, &mut |_, _| true).unwrap();
    }
    let loc = |b: &str| a.catalog.lock().unwrap().tape(b).unwrap().unwrap().location;
    assert!(loc("LT2001L5").starts_with(&format!("{lib2}: ")), "{}", loc("LT2001L5"));

    // moved by hand into the standalone drive: read from there
    a.site().unwrap().unload_all().unwrap();
    sim.hand("LTO001L5", "drive1").unwrap();
    a.inventory(false).unwrap();
    assert_eq!(loc("LTO001L5"), format!("drive {sd}"));
    let mut got = Got::default();
    a.read(&["LTO001L5\\f.txt".into(), "LT2001L5\\f.txt".into()], &mut got, &NoUi).unwrap();
    assert_eq!(got.files.len(), 2);

    // on the shelf: the question names both mail slots and the drive
    a.site().unwrap().unload_all().unwrap();
    sim.hand("LT2001L5", "shelf").unwrap();
    let ui = Answers::new(&[Answer::Cancel]);
    let _ = a.mkdir("LT2001L5", "x", &ui);
    let places = ui.places.lock().unwrap()[0].clone();
    assert_eq!(places.libraries, vec![lib1.clone(), lib2.clone()]);
    assert_eq!(places.drives.len(), 1);
    // ... put into the first library this time
    let s2 = sim.clone();
    let ui = Answers::new(&[Answer::Retry]).then(move || s2.hand("LT2001L5", "mail1").unwrap());
    a.mkdir("LT2001L5", "x", &ui).unwrap();
    assert!(loc("LT2001L5").starts_with(&format!("{lib1}: ")), "{}", loc("LT2001L5"));

    // the same barcode in both libraries: noted, and neither is used
    sim.parts[1].insert(lto_sim::Cart::new("LTO002L5", lto_sim::Config::default().capacity)).unwrap();
    a.reopen_if_idle();
    let notes = a.inventory(false).unwrap().all_notes();
    assert!(notes.iter().any(|n| n.contains("LTO002L5") && n.contains(&lib1) && n.contains(&lib2)), "{notes:?}");
    let e = a.mkdir("LTO002L5", "x", &NoUi).unwrap_err();
    assert!(matches!(e, Error::Refused(_)) && e.to_string().contains("more than one cartridge"), "{e}");
    fs::remove_dir_all(&t).unwrap();
    drop(a);
    let _ = fs::remove_dir_all(&dir);
}

/// A library's drive that holds another tape than the program thinks
/// (tapes moved at the library's panel, or drives matched to the wrong tape
/// devices): the cartridge says so, and nothing is done to it; the
/// inventory is read again, and then the right tape is used.
#[test]
fn the_wrong_tape_in_a_drive_is_left_alone() {
    let (sim, a) = archive();
    a.format("LTO001L5", "one", &NewTape).unwrap();
    a.format("LTO002L5", "two", &NewTape).unwrap();
    let d1 = (0..2).find(|&i| sim.drive_tape(i).as_deref() == Some("LTO001L5")).expect("in a drive");
    let d2 = 1 - d1;
    assert_eq!(sim.drive_tape(d2).as_deref(), Some("LTO002L5"));
    // swapped behind the program's back
    let (c1, c2) = (sim.take_drive(d1).unwrap(), sim.take_drive(d2).unwrap());
    sim.insert_drive(d1, c2).unwrap();
    sim.insert_drive(d2, c1).unwrap();
    // formatting "LTO001L5" would hit LTO002L5: refused
    let e = a.format("LTO001L5", "again", &NewTape).unwrap_err();
    assert!(matches!(&e, Error::WrongTape { wanted, found, .. } if wanted == "LTO001L5" && found.starts_with("LTO002L5")), "{e}");
    // LTO002L5 is untouched
    a.import("LTO002L5", &NoUi).unwrap();
    assert_eq!(a.catalog.lock().unwrap().tape("LTO002L5").unwrap().unwrap().name, "two");
    // the inventory was read again: now the right tape is formatted
    a.format("LTO001L5", "again", &NewTape).unwrap();
    assert_eq!(a.catalog.lock().unwrap().tape("LTO001L5").unwrap().unwrap().name, "again");
    a.import("LTO002L5", &NoUi).unwrap();
    assert_eq!(a.catalog.lock().unwrap().tape("LTO002L5").unwrap().unwrap().name, "two");
}

/// What a cartridge says it is, against the barcode asked for.
#[test]
fn a_cartridge_is_the_tape_it_says() {
    assert!(Said::Barcode("300AFGL5".into()).is("300afgl5"));
    assert!(Said::Barcode("300AFG".into()).is("300AFGL5"), "cut to six characters");
    assert!(!Said::Barcode("301AFGL5".into()).is("300AFGL5"));
    assert!(!Said::Barcode("300AF".into()).is("300AFGL5"), "too short to tell");
    assert!(Said::Serial("300AFG".into()).is("300AFGL5"));
    assert!(!Said::Serial("301AFG".into()).is("300AFGL5"));
}

/// The library's devices as a computer sees them: `drives` are which of
/// the simulated drives appear as tape devices, in that order (one twice:
/// a SAS drive's two ports).
struct Seen {
    sim: SimLibrary,
    drives: Vec<usize>,
}

impl lto_scsi::library::Devices for Seen {
    fn open_changers(&self) -> io::Result<Vec<Box<dyn lto_scsi::Transport>>> {
        Ok(vec![self.sim.changer()])
    }
    fn open_drives(&self) -> io::Result<Vec<Box<dyn lto_scsi::Transport>>> {
        Ok(self.drives.iter().map(|&i| self.sim.drive(i)).collect())
    }
}

/// The TS3100 case: library drive 2 seen twice (both devices say the same
/// serial number), drive 1 not at all. Drive 2 is used once, drive 1 not:
/// before, drive 1 got the second device by order, so a job for the tape
/// in drive 1 was done to the tape in drive 2.
#[test]
fn a_drive_seen_twice_is_one_drive() {
    let sim = SimLibrary::new(&Config::default());
    let site = lto_scsi::site::Site::open(&Seen { sim: sim.clone(), drives: vec![1, 1] }).unwrap();
    let lib = &site.libraries[0];
    assert_eq!(lib.drives.len(), 1, "{:?}", site.all_notes());
    let inv = lib.inventory();
    assert_eq!(lib.drives[0].element, inv.drives[1].address, "the device is library drive 2");
    let notes = site.all_notes().join("\n");
    assert!(notes.contains("seen a second time"), "{notes}");
    assert!(notes.contains("isn't among this computer's tape devices"), "{notes}");
    assert!(!notes.contains("matched in order"), "{notes}");
    drop(site);
    // jobs go to drive 2, and to the tape asked for
    let a = Archive::new(Box::new(Seen { sim: sim.clone(), drives: vec![1, 1] }), Catalog::in_memory().unwrap(), "test");
    a.format("LTO001L5", "one", &NewTape).unwrap();
    assert_eq!(sim.drive_tape(1).as_deref(), Some("LTO001L5"));
    assert_eq!(sim.drive_tape(0), None, "drive 1 isn't used");
    a.format("LTO002L5", "two", &NewTape).unwrap();
    assert_eq!(sim.drive_tape(1).as_deref(), Some("LTO002L5"));
    a.import("LTO001L5", &NoUi).unwrap();
    assert_eq!(a.catalog.lock().unwrap().tape("LTO001L5").unwrap().unwrap().name, "one");
}

/// Retry pressed before the library has taken in what was put into its
/// mail slot (the door just closed, the robot can't reach it yet): the job
/// waits for the library and then loads the tape, without asking again.
#[test]
fn retry_before_the_library_has_read_its_mail_slot() {
    let (sim, a) = archive();
    a.format("LTO001L5", "one", &NewTape).unwrap();
    a.site().unwrap().eject("LTO001L5", &|| false).unwrap();
    let cart = sim.take().expect("in the mail slot");
    let s2 = sim.clone();
    let ui = Answers::new(&[Answer::Retry]).then(move || {
        {
            let mut st = s2.state.lock().unwrap();
            st.mail[0] = Some(cart);
            st.mail_accessible = false;
        }
        let s3 = s2.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(4));
            s3.state.lock().unwrap().mail_accessible = true;
        });
    });
    let started = std::time::Instant::now();
    assert!(a.label("LTO001L5", &ui).unwrap().is_some(), "the tape was loaded and read");
    assert_eq!(*ui.asked.lock().unwrap(), ["LTO001L5"], "asked once, not again after Retry");
    assert!(started.elapsed() >= std::time::Duration::from_secs(4), "it waited for the library");
}

/// A tape taken out of the mail slot just before an Eject: the library
/// answers the inventory with UNIT ATTENTION 28/01 (its contents changed).
/// That is news, not an error: the command is sent again. And while the
/// robot can't reach the mail slot (the library still taking it in), Eject
/// waits for it.
#[test]
fn a_unit_attention_or_a_busy_mail_slot_does_not_stop_eject() {
    use lto_scsi::sense::{key, Sense};
    let (sim, a) = archive();
    a.format("LTO001L5", "one", &NewTape).unwrap();
    a.format("LTO002L5", "two", &NewTape).unwrap();
    let site = a.site().unwrap();
    site.eject("LTO001L5", &|| false).unwrap();
    // taken out of the mail slot: the next inventory meets the news
    sim.take().unwrap();
    sim.state.lock().unwrap().fail_next = Some((0xB8, Sense::new(key::UNIT_ATTENTION, 0x28, 0x01)));
    site.refresh(false, &|_| None).unwrap();
    // the door just closed: the robot reaches the mail slot two seconds later
    sim.state.lock().unwrap().mail_accessible = false;
    let s2 = sim.clone();
    let t = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(2));
        s2.state.lock().unwrap().mail_accessible = true;
    });
    site.refresh(false, &|_| None).unwrap();
    site.eject("LTO002L5", &|| false).unwrap();
    t.join().unwrap();
    assert_eq!(sim.take().map(|c| c.barcode).as_deref(), Some("LTO002L5"));
    // and a wait can be cancelled
    sim.state.lock().unwrap().mail_accessible = false;
    site.refresh(false, &|_| None).unwrap();
    assert!(matches!(site.eject("LTO003L5", &|| true), Err(lto_scsi::library::LoadError::Cancelled)));
}

/// Retry pressed, and the tape shows up in the mail slot a few seconds
/// later (the library reports it only once it has read it): it is looked
/// for for up to RETRY_WAIT before the question comes again.
#[test]
fn after_retry_the_tape_is_looked_for_a_while() {
    let (sim, a) = archive();
    a.format("LTO001L5", "one", &NewTape).unwrap();
    a.site().unwrap().eject("LTO001L5", &|| false).unwrap();
    let cart = sim.take().expect("in the mail slot");
    let s2 = sim.clone();
    let ui = Answers::new(&[Answer::Retry]).then(move || {
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(4));
            s2.insert(cart).unwrap();
        });
    });
    let started = std::time::Instant::now();
    assert!(a.label("LTO001L5", &ui).unwrap().is_some(), "the tape was loaded and read");
    assert_eq!(*ui.asked.lock().unwrap(), ["LTO001L5"], "asked once");
    assert!(started.elapsed() < RETRY_WAIT, "taken as soon as it showed up");
}

// ------------------------------------------------------------- backups

/// A library whose tapes hold about 10 MB of data each, with LTO001L5 and LTO002L5
/// formatted.
fn small_library() -> (SimLibrary, Archive) {
    let sim = SimLibrary::new(&Config { capacity: 24 * 1024 * 1024, ..Config::default() });
    let a = Archive::new(Box::new(sim.clone()), Catalog::in_memory().unwrap(), "test");
    a.format("LTO001L5", "one", &NewTape).unwrap();
    a.format("LTO002L5", "two", &NewTape).unwrap();
    (sim, a)
}

/// A folder of `n` files of `size` bytes in `sub`, each different, and an
/// empty folder.
fn backup_source(name: &str, n: usize, size: usize) -> PathBuf {
    let src = std::env::temp_dir().join(format!("lto-backup-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&src);
    fs::create_dir_all(src.join("sub")).unwrap();
    fs::create_dir_all(src.join("empty")).unwrap();
    for i in 0..n {
        let data: Vec<u8> = (0..size).map(|j| (j * 7 + i * 13) as u8).collect();
        fs::write(src.join("sub").join(format!("f{i:02}.bin")), data).unwrap();
    }
    src
}

/// Every file of a backup set on the tapes: (path under the set, tape).
fn backed_up(a: &Archive, tapes: &[&str], set: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for t in tapes {
        for (p, _) in a.catalog.lock().unwrap().files_under(t, set).unwrap() {
            out.push((p[set.len() + 1..].to_owned(), t.to_string()));
        }
    }
    out.sort();
    out
}

/// The offers for tapes, once the libraries say `barcode` is there.
fn offers_with(ask: &NewTapes, barcode: &str) -> Offers {
    for _ in 0..100 {
        let o = (ask.look)(false).unwrap();
        if o.tapes.iter().any(|t| t.tape.barcode == barcode) {
            return o;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("{barcode} never showed up");
}

/// How `barcode` is offered.
fn fit(o: &Offers, barcode: &str) -> Fit {
    o.tapes.iter().find(|t| t.tape.barcode == barcode).unwrap_or_else(|| panic!("{barcode} isn't listed")).fit
}

fn choose(tapes: &[&str], format: bool) -> TapesAnswer {
    TapesAnswer::Use { tapes: tapes.iter().map(|b| b.to_string()).collect(), format }
}

/// Answers a backup's questions: new tapes are put into the mail slot from
/// `carts` and chosen, formatting confirmed; Cancel once `cancel_after`
/// files are done.
struct BackupUi {
    sim: SimLibrary,
    carts: Mutex<Vec<lto_sim::Cart>>,
    chosen: Mutex<Vec<String>>,
    cancel_after: Option<u64>,
    cancelled: std::sync::atomic::AtomicBool,
}

impl BackupUi {
    fn new(sim: &SimLibrary, carts: Vec<lto_sim::Cart>) -> BackupUi {
        BackupUi {
            sim: sim.clone(),
            carts: Mutex::new(carts.into_iter().rev().collect()),
            chosen: Mutex::new(Vec::new()),
            cancel_after: None,
            cancelled: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

impl Ui for BackupUi {
    fn step(&self, step: Step) {
        if let (Step::Backup { files, .. }, Some(n)) = (step, self.cancel_after) {
            if files.0 >= n {
                self.cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }
    }
    fn cancelled(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::Relaxed)
    }
    fn missing_tape(&self, _: &str, _: Option<&Tape>, _: bool, _: &Places) -> Answer {
        Answer::Cancel
    }
    fn new_tapes(&self, ask: &NewTapes) -> TapesAnswer {
        let Some(c) = self.carts.lock().unwrap().pop() else { return TapesAnswer::Stop };
        let b = c.barcode.clone();
        assert!(self.sim.insert(c).is_ok(), "the mail slot is free");
        assert_eq!(fit(&offers_with(ask, &b), &b), Fit::Unformatted);
        self.chosen.lock().unwrap().push(b.clone());
        choose(&[&b], true)
    }
}

/// 12 files of 2 MB onto tapes of about 10 MB of data: the two ticked tapes, then new
/// ones asked for, formatted after the question. Every file is whole on
/// exactly one tape (one cut by the end of a tape goes onto the next),
/// under the same set folder, and reads back; the Archive attributes are
/// cleared.
#[test]
fn a_backup_spans_tapes_and_asks_for_new_ones() {
    let (sim, a) = small_library();
    let src = backup_source("span", 12, 2 * 1024 * 1024);
    let cap = 24 * 1024 * 1024;
    let ui = BackupUi::new(&sim, vec![lto_sim::Cart::new("NEW001L5", cap), lto_sim::Cart::new("NEW002L5", cap)]);
    let set = "Backup T\\span";
    // read ahead (4 MB): a tape full in the middle of a file starts it again
    let opts = BackupOptions { archive_only: false, clear_archive: true, read_ahead: 4 << 20, ..Default::default() };
    let r = a.backup(&src, set, &["LTO002L5".into(), "lto001l5".into()], opts, &ui).unwrap();
    assert!(!r.cancelled && r.too_big.is_empty() && r.unreadable.is_empty(), "{r:?}");
    assert_eq!(r.written(), (12, 12 * 2 * 1024 * 1024));
    let order: Vec<&str> = r.tapes.iter().map(|t| t.barcode.as_str()).collect();
    assert_eq!(&order[..2], ["LTO001L5", "LTO002L5"], "ticked tapes in barcode order first");
    assert!(order.len() >= 3, "{order:?}");
    assert_eq!(*ui.chosen.lock().unwrap(), ["NEW001L5"]);
    let got = backed_up(&a, &order, set);
    let names: Vec<&str> = got.iter().map(|(p, _)| p.as_str()).collect();
    let want: Vec<String> = (0..12).map(|i| format!("sub\\f{i:02}.bin")).collect();
    assert_eq!(names, want, "each file once");
    // the empty folder is on the first tape
    assert!(a.catalog.lock().unwrap().entry("LTO001L5", &format!("{set}\\empty")).unwrap().is_some());
    // one from the last tape reads back whole
    let (last_name, last_tape) = got.iter().find(|(_, t)| t == order.last().unwrap()).unwrap().clone();
    let mut g = Got::default();
    a.read(&[format!("{last_tape}\\{set}\\{last_name}")], &mut g, &NoUi).unwrap();
    assert_eq!(g.files[0].1, fs::read(src.join(&last_name)).unwrap());
    for i in 0..12 {
        assert!(!archive_set(&src.join(format!("sub\\f{i:02}.bin"))).unwrap(), "cleared");
    }
    let _ = fs::remove_dir_all(&src);
}

/// Archive-only takes the files with the attribute set; clearing it is a
/// choice; a run with nothing changed writes nothing.
#[test]
fn an_archive_only_backup_takes_what_changed() {
    let (_sim, a) = small_library();
    let src = backup_source("arch", 3, 1000);
    for i in 0..3 {
        clear_archive(&src.join(format!("sub\\f{i:02}.bin"))).unwrap();
    }
    let b = src.join("sub\\f01.bin");
    set_archive(&b).unwrap();
    let only = |clear| BackupOptions { archive_only: true, clear_archive: clear, ..Default::default() };
    // differential: the attribute stays
    let r = a.backup(&src, "Backup 1\\arch", &["LTO001L5".into()], only(false), &NoUi).unwrap();
    assert_eq!(r.written().0, 1);
    assert_eq!(backed_up(&a, &["LTO001L5"], "Backup 1\\arch"), [("sub\\f01.bin".to_string(), "LTO001L5".to_string())]);
    assert!(archive_set(&b).unwrap());
    // incremental: cleared
    let r = a.backup(&src, "Backup 2\\arch", &["LTO001L5".into()], only(true), &NoUi).unwrap();
    assert_eq!(r.written().0, 1);
    assert!(!archive_set(&b).unwrap());
    // nothing changed: nothing written, no empty set folder
    let r = a.backup(&src, "Backup 3\\arch", &["LTO001L5".into()], only(true), &NoUi).unwrap();
    assert_eq!((r.total_files, r.tapes.len()), (0, 0));
    assert!(a.catalog.lock().unwrap().entry("LTO001L5", "Backup 3").unwrap().is_none());
    let _ = fs::remove_dir_all(&src);
}

/// A file larger than a whole tape is left out and reported, its
/// attribute left set; the rest is backed up.
#[test]
fn a_file_larger_than_a_tape_is_left_out() {
    let (_sim, a) = small_library();
    let src = backup_source("big", 1, 1000);
    let big = src.join("big.bin");
    fs::write(&big, vec![1u8; 30 * 1024 * 1024]).unwrap();
    let r = a.backup(&src, "Backup B\\big", &["LTO001L5".into()], BackupOptions { archive_only: false, clear_archive: true, ..Default::default() }, &NoUi).unwrap();
    assert_eq!(r.too_big, [big.clone()]);
    assert_eq!(r.written().0, 1);
    assert!(archive_set(&big).unwrap(), "left set");
    let _ = fs::remove_dir_all(&src);
}

/// Cancel in the middle: the index of what was written is on the tape, and
/// only those files have their attribute cleared.
#[test]
fn a_cancelled_backup_keeps_what_it_wrote() {
    let (sim, a) = small_library();
    let src = backup_source("cancel", 6, 100_000);
    let mut ui = BackupUi::new(&sim, Vec::new());
    ui.cancel_after = Some(2);
    let r = a.backup(&src, "Backup C\\cancel", &["LTO001L5".into()], BackupOptions { archive_only: false, clear_archive: true, ..Default::default() }, &ui).unwrap();
    assert!(r.cancelled);
    assert_eq!(r.written().0, 2);
    assert_eq!(backed_up(&a, &["LTO001L5"], "Backup C\\cancel").len(), 2);
    let set: Vec<bool> = (0..6).map(|i| archive_set(&src.join(format!("sub\\f{i:02}.bin"))).unwrap()).collect();
    assert_eq!(set, [false, false, true, true, true, true]);
    let _ = fs::remove_dir_all(&src);
}

/// The index written along the way: at the end of the data only, the tape
/// doesn't go to the index partition each time (fewer LOCATEs); either way
/// everything is on the tape and reads back, and the index at the end of
/// the tape is in both partitions.
#[test]
fn a_backup_writes_its_interim_index_where_chosen() {
    const LOCATE16: u8 = 0x92;
    backup::TEST_COMMIT_EVERY.with(|c| c.set(Some(1024 * 1024)));
    let src = backup_source("interim", 6, 1024 * 1024);
    let mut locates = Vec::new();
    for interim_index in [InterimIndex::DataPartition, InterimIndex::BothPartitions] {
        let (sim, a) = small_library();
        let before = sim.count(LOCATE16);
        let r = a
            .backup(&src, "Backup I\\interim", &["LTO001L5".into()], BackupOptions { archive_only: false, clear_archive: false, interim_index, ..Default::default() }, &NoUi)
            .unwrap();
        assert_eq!(r.written().0, 6, "{r:?}");
        locates.push(sim.count(LOCATE16) - before);
        // the catalog's index is the tape's, and the files read back
        let mut g = Got::default();
        a.read(&["LTO001L5\\Backup I\\interim\\sub\\f05.bin".to_string()], &mut g, &NoUi).unwrap();
        assert_eq!(g.files[0].1, fs::read(src.join("sub\\f05.bin")).unwrap());
        // a fresh catalog, reading the tape, finds the same index
        // generation
        let generation = a.catalog.lock().unwrap().tape("LTO001L5").unwrap().unwrap().generation;
        let fresh = Archive::new(Box::new(sim.clone()), Catalog::in_memory().unwrap(), "test");
        fresh.import("LTO001L5", &NoUi).unwrap();
        assert_eq!(fresh.catalog.lock().unwrap().tape("LTO001L5").unwrap().unwrap().generation, generation);
    }
    backup::TEST_COMMIT_EVERY.with(|c| c.set(None));
    assert!(locates[0] + 5 <= locates[1], "data partition only: fewer moves {locates:?}");
    let _ = fs::remove_dir_all(&src);
}

/// A ticked tape that was written to after the catalog last saw it (here
/// through another catalog): the backup brings the catalog up to date and
/// goes on, instead of stopping; what was written before stays.
#[test]
fn a_backup_onto_a_tape_the_catalog_is_behind() {
    let (sim, a) = small_library();
    let other = Archive::new(Box::new(sim.clone()), Catalog::in_memory().unwrap(), "test");
    other.import("LTO001L5", &NoUi).unwrap();
    let t = std::env::temp_dir().join(format!("lto-backup-{}-elsewhere.txt", std::process::id()));
    fs::write(&t, b"written elsewhere").unwrap();
    other.write("LTO001L5", &[(t.clone(), "elsewhere.txt".into())], &NoUi, &mut |_, _| true).unwrap();
    let src = backup_source("behind", 2, 1000);
    let r = a.backup(&src, "Backup S\\behind", &["LTO001L5".into()], BackupOptions::default(), &NoUi).unwrap();
    assert_eq!(r.written().0, 2, "{r:?}");
    assert!(a.catalog.lock().unwrap().entry("LTO001L5", "elsewhere.txt").unwrap().is_some(), "the catalog caught up");
    assert_eq!(backed_up(&a, &["LTO001L5"], "Backup S\\behind").len(), 2);
    let mut g = Got::default();
    a.read(&["LTO001L5\\elsewhere.txt".to_string()], &mut g, &NoUi).unwrap();
    assert_eq!(g.files[0].1, b"written elsewhere");
    let _ = (fs::remove_dir_all(&src), fs::remove_file(&t));
}

/// The log is one for the process: the tests that write one take turns.
static LOG: Mutex<()> = Mutex::new(());

/// The detailed log of a backup: the SCSI commands (data records summed
/// up), what mount found in each partition, the catalog compared with the
/// tape, each file with its block, and each index written.
#[test]
fn a_backup_is_in_the_detailed_log() {
    let _log = LOG.lock().unwrap_or_else(|e| e.into_inner());
    let (_sim, a) = small_library();
    let src = backup_source("logged", 3, 1000);
    let file = std::env::temp_dir().join(format!("lto-backup-{}-detail.log", std::process::id()));
    let _ = fs::remove_file(&file);
    lto_scsi::log::open(&file).unwrap();
    let r = a.backup(&src, "Backup L\\logged", &["LTO001L5".into()], BackupOptions::default(), &NoUi);
    lto_scsi::log::close();
    assert_eq!(r.unwrap().written().0, 3);
    let text = fs::read_to_string(&file).unwrap();
    for want in [
        "job: backup",
        "acquire LTO001L5: in ",
        "the cartridge says LTO001L5",
        "LOCATE [92 ",
        "ltfs last index of partition a: blocks ",
        "ltfs last index of partition b: blocks ",
        "ltfs mount LTO001L5: volume ",
        "catalog LTO001L5: holds volume ",
        ": the same",
        "backup: \"sub\\f00.bin\" 1000 bytes at b:",
        "WRITE x",
        "ltfs index LTO001L5: generation 2 into the data partition at block ",
        "ltfs commit LTO001L5: generation 2 into the index partition",
        "catalog LTO001L5: recorded volume ",
        "backup done: 3 files",
    ] {
        assert!(text.contains(want), "{want:?} isn't in the log:\n{text}");
    }
    // values, not program internals
    for internal in ["Some(", "None", "Ok(", "Err(", "Time {", "\\\\"] {
        assert!(!text.contains(internal), "{internal:?} is in the log:\n{text}");
    }
    let _ = (fs::remove_dir_all(&src), fs::remove_file(&file));
}

/// The TS3100 as it is used: one drive, three tapes formatted by the
/// plugin and ticked, a backup filling all three, with an interim index
/// now and then (every 100 GB on real tapes), written either way.
#[test]
fn a_backup_fills_three_ticked_tapes_in_one_drive() {
    let _log = LOG.lock().unwrap_or_else(|e| e.into_inner());
    let file = std::env::temp_dir().join(format!("lto-backup-{}-three.log", std::process::id()));
    let _ = fs::remove_file(&file);
    lto_scsi::log::open(&file).unwrap();
    for interim_index in [InterimIndex::BothPartitions, InterimIndex::DataPartition] {
        for drives in [1, 2] {
            let cap = 24 * 1024 * 1024;
            let sim = SimLibrary::new(&Config { capacity: cap, drives, ..Config::default() });
            let a = Archive::new(Box::new(sim.clone()), Catalog::in_memory().unwrap(), "test");
            for b in ["LTO001L5", "LTO002L5", "LTO003L5"] {
                a.format(b, b, &NewTape).unwrap();
            }
            backup::TEST_COMMIT_EVERY.with(|c| c.set(Some(3 * 1024 * 1024)));
            let src = backup_source(&format!("three-{drives}-{interim_index:?}"), 13, 2 * 1024 * 1024);
            let r = a.backup(&src, "Backup 3\\three", &["LTO001L5".into(), "LTO002L5".into(), "LTO003L5".into()], BackupOptions { interim_index, ..Default::default() }, &NoUi);
            backup::TEST_COMMIT_EVERY.with(|c| c.set(None));
            let r = r.unwrap_or_else(|e| panic!("{drives} drives, {interim_index:?}: {e}"));
            let order: Vec<&str> = r.tapes.iter().map(|t| t.barcode.as_str()).collect();
            assert_eq!(order, ["LTO001L5", "LTO002L5", "LTO003L5"], "{drives} drives, {interim_index:?}: {r:?}");
            let _ = fs::remove_dir_all(&src);
        }
    }
    lto_scsi::log::close();
    let text = fs::read_to_string(&file).unwrap();
    let mine: Vec<&str> = text.lines().filter(|l| l.contains("three_ticked") && l.contains("OUT OF DATE")).collect();
    assert!(mine.is_empty(), "{}", mine.join("\n"));
}

/// A cartridge in the drive that holds another tape's volume than the one
/// asked for (the catalog has another volume for that barcode): nothing is
/// written, the catalog isn't overwritten with the wrong tape's index, and
/// the error names the tape the volume belongs to.
#[test]
fn another_volume_in_the_drive_is_never_written_or_recorded() {
    let (sim, a) = small_library();
    let before = a.catalog.lock().unwrap().tape("LTO002L5").unwrap().unwrap();
    // LTO002L5's cartridge now holds what LTO001L5 holds (labels and
    // memory say LTO002L5, as a mixed-up drive would show)
    let one = sim.cart("LTO001L5").unwrap();
    sim.with_cart("LTO002L5", |c| c.parts = one.parts.clone()).unwrap();
    let src = backup_source("other", 2, 1000);
    // the backup ends with its report, which says why it stopped
    let r = a.backup(&src, "Backup O\\other", &["LTO002L5".into()], BackupOptions::default(), &NoUi).unwrap();
    let e = r.error.expect("stopped");
    assert!(e.contains("LTO002L5") && e.contains("(the volume in the drive is tape LTO001L5's)"), "{e}");
    assert_eq!(r.failed_tapes.len(), 1);
    assert!(r.tapes.is_empty());
    let after = a.catalog.lock().unwrap().tape("LTO002L5").unwrap().unwrap();
    assert_eq!((after.uuid, after.generation), (before.uuid, before.generation), "the catalog kept LTO002L5's own volume");
    assert_eq!(sim.cart("LTO002L5").unwrap().parts, one.parts, "nothing written");
    let _ = fs::remove_dir_all(&src);
}

/// Folders have an Archive attribute too: a backup clears it on the
/// folders it put on the tape; archive-only takes a folder whose attribute
/// is set even when nothing in it changed (an empty one too), and leaves
/// out the folders whose attribute is clear and that hold nothing changed.
#[test]
fn folders_have_their_archive_attribute_cleared_too() {
    let (_sim, a) = small_library();
    let src = backup_source("folders", 2, 1000);
    fs::create_dir_all(src.join("quiet")).unwrap();
    let dirs = [src.join("sub"), src.join("empty"), src.join("quiet")];
    for d in &dirs {
        set_archive(d).unwrap();
    }
    let all = BackupOptions { clear_archive: true, ..Default::default() };
    a.backup(&src, "Backup F1\\folders", &["LTO001L5".into()], all, &NoUi).unwrap();
    for d in &dirs {
        assert!(!archive_set(d).unwrap(), "{} cleared", d.display());
    }
    // a new empty folder, and one whose attribute is set again
    fs::create_dir_all(src.join("new")).unwrap();
    set_archive(&src.join("new")).unwrap();
    set_archive(&src.join("empty")).unwrap();
    let only = BackupOptions { archive_only: true, clear_archive: true, ..Default::default() };
    let r = a.backup(&src, "Backup F2\\folders", &["LTO001L5".into()], only, &NoUi).unwrap();
    assert_eq!((r.total_files, r.total_folders), (0, 2), "{r:?}");
    let c = a.catalog.lock().unwrap();
    assert!(c.entry("LTO001L5", "Backup F2\\folders\\new").unwrap().is_some());
    assert!(c.entry("LTO001L5", "Backup F2\\folders\\empty").unwrap().is_some());
    assert!(c.entry("LTO001L5", "Backup F2\\folders\\quiet").unwrap().is_none(), "unchanged: left out");
    drop(c);
    assert!(!archive_set(&src.join("new")).unwrap() && !archive_set(&src.join("empty")).unwrap());
    // nothing changed now
    let r = a.backup(&src, "Backup F3\\folders", &["LTO001L5".into()], only, &NoUi).unwrap();
    assert_eq!((r.total_files, r.total_folders, r.tapes.len()), (0, 0, 0));
    let _ = fs::remove_dir_all(&src);
}

/// The backup's step says the average speed once data has been written,
/// and not before.
#[test]
fn a_backup_step_has_its_average_speed() {
    struct Speeds(Mutex<Vec<Option<u64>>>);
    impl Ui for Speeds {
        fn step(&self, step: Step) {
            if let Step::Backup { speed, .. } = step {
                self.0.lock().unwrap().push(speed);
            }
        }
        fn missing_tape(&self, _: &str, _: Option<&Tape>, _: bool, _: &Places) -> Answer {
            Answer::Cancel
        }
    }
    let (_sim, a) = small_library();
    let src = backup_source("speed", 3, 100_000);
    let ui = Speeds(Mutex::new(Vec::new()));
    a.backup(&src, "Backup S\\speed", &["LTO001L5".into()], BackupOptions::default(), &ui).unwrap();
    let seen = ui.0.into_inner().unwrap();
    assert_eq!(seen.first(), Some(&None), "{seen:?}");
    assert!(seen.len() >= 3 && seen[1..].iter().all(|s| s.is_some_and(|b| b > 0)), "{seen:?}");
    let _ = fs::remove_dir_all(&src);
}

/// Records what a job says about damage, and answers whether a backup
/// goes on with another tape.
#[derive(Default)]
struct DamageUi {
    warnings: Mutex<Vec<IndexWarning>>,
    failed: Mutex<Vec<(String, String)>>,
    go_on: bool,
}

impl Ui for DamageUi {
    fn missing_tape(&self, _: &str, _: Option<&Tape>, _: bool, _: &Places) -> Answer {
        Answer::Cancel
    }
    fn index_damaged(&self, w: &IndexWarning) {
        self.warnings.lock().unwrap().push(w.clone());
    }
    fn tape_failed(&self, barcode: &str, error: &str, _: u64) -> Answer {
        self.failed.lock().unwrap().push((barcode.into(), error.into()));
        if self.go_on {
            Answer::Retry
        } else {
            Answer::Cancel
        }
    }
}

fn condition(a: &Archive, barcode: &str) -> Vec<lto_catalog::Condition> {
    a.catalog.lock().unwrap().tape(barcode).unwrap().unwrap().condition
}

/// The data partition's index can't be read: the job says so, reads with
/// the index partition's, refuses changes, and the catalog notes the tape;
/// a catalog newer than that index isn't set back.
#[test]
fn a_damaged_index_is_said_and_the_other_used() {
    use lto_catalog::Condition as C;
    let (sim, a) = small_library();
    let src = backup_source("dmg-index", 3, 100_000);
    a.write("LTO001L5", &[(src.clone(), "x".into())], &NoUi, &mut |_, _| true).unwrap();
    sim.damage_last_index("LTO001L5", 1).unwrap();
    let ui = DamageUi::default();
    let mut g = Got::default();
    a.read(&[r"LTO001L5\x".into()], &mut g, &ui).unwrap();
    assert_eq!(g.files.len(), 3, "read with the other index");
    {
        let w = ui.warnings.lock().unwrap();
        assert_eq!(w.len(), 1);
        assert_eq!((w[0].damage[0].partition, w[0].damage[0].label, w[0].partition), ('b', false, 'a'));
        assert_eq!(w[0].catalog_generation, None, "both copies were the same generation");
    }
    let cond = condition(&a, "LTO001L5");
    assert!(cond.contains(&C::Index('b')) && cond.contains(&C::Alert(4)), "{cond:?}");
    assert!(a.take_notices().iter().any(|n| n.flag == 4 && n.barcode == "LTO001L5"));
    assert!(a.take_notices().is_empty(), "taken once");
    assert!(matches!(a.mkdir("LTO001L5", "new", &ui), Err(Error::Ltfs(ltfs::Error::ReadOnly(_)))));
    let _ = fs::remove_dir_all(&src);
}

/// A check reads every file, goes on past one that can't be read, notes
/// the tape; a check without a fault clears what was noted.
#[test]
fn a_check_finds_the_files_that_cannot_be_read() {
    use lto_catalog::Condition as C;
    let (sim, a) = small_library();
    let src = backup_source("verify", 4, 600_000);
    a.write("LTO001L5", &[(src.clone(), "v".into())], &NoUi, &mut |_, _| true).unwrap();
    let r = a.verify(&["LTO001L5".into()], &NoUi).unwrap();
    assert_eq!((r[0].files, r[0].total_files, r[0].bad.len(), r[0].bytes), (4, 4, 0, 2_400_000));
    assert!(condition(&a, "LTO001L5").is_empty());
    // the second file's first block is damaged
    let ix = a.import("LTO001L5", &NoUi).unwrap().unwrap();
    let Some(Node::File(f)) = ix.find(r"v\sub\f01.bin").cloned() else { panic!("f01") };
    sim.damage("LTO001L5", 1, f.extents[0].start_block as usize);
    let steps = Mutex::new(0u32);
    struct Count<'a>(&'a Mutex<u32>);
    impl Ui for Count<'_> {
        fn step(&self, s: Step) {
            if let Step::Verifying { speed, .. } = s {
                *self.0.lock().unwrap() += 1;
                // with the average speed once data was read
                if speed.is_some() {
                    *self.0.lock().unwrap() += 1000;
                }
            }
        }
        fn missing_tape(&self, _: &str, _: Option<&Tape>, _: bool, _: &Places) -> Answer {
            Answer::Cancel
        }
    }
    let r = a.verify(&["LTO001L5".into()], &Count(&steps)).unwrap();
    assert_eq!((r[0].files, r[0].bad.len()), (3, 1), "{r:?}");
    assert!(r[0].bad[0].0.ends_with("f01.bin"), "{:?}", r[0].bad);
    let steps = *steps.lock().unwrap();
    assert!(steps % 1000 >= 4 && steps >= 1000, "{steps}");
    let cond = condition(&a, "LTO001L5");
    assert!(cond.contains(&C::Read) && cond.contains(&C::Unreadable(1)) && cond.contains(&C::Alert(5)), "{cond:?}");
    // the place is good again (another drive read it): cleared
    sim.with_cart("LTO001L5", |c| c.damaged.clear());
    let r = a.verify(&["LTO001L5".into()], &NoUi).unwrap();
    assert!(r[0].bad.is_empty());
    assert!(condition(&a, "LTO001L5").is_empty());
    // a tape not put in is skipped
    let r = a.verify(&["NOPE01L5".into()], &DamageUi::default());
    assert!(matches!(r, Err(Error::NotInLibrary(_))) || r.unwrap()[0].skipped);
    let _ = fs::remove_dir_all(&src);
}

/// A tape that can't be written: the person goes on with the next one,
/// and what its index doesn't hold is written there; or stops, and the
/// report says why.
#[test]
fn a_backup_goes_on_after_a_tape_fails() {
    use lto_catalog::Condition as C;
    let (sim, a) = small_library();
    let src = backup_source("failover", 4, 1024 * 1024);
    // LTO001L5 fails in its second file (two 512 KiB blocks a file), and
    // its index can't be written there either
    let end = sim.cart("LTO001L5").unwrap().parts[1].len();
    sim.damage("LTO001L5", 1, end + 3);
    let ui = DamageUi { go_on: true, ..DamageUi::default() };
    let set = r"Backup T\failover";
    let r = a.backup(&src, set, &["LTO001L5".into(), "LTO002L5".into()], BackupOptions { archive_only: false, clear_archive: true, ..Default::default() }, &ui).unwrap();
    assert_eq!(r.error, None, "{r:?}");
    assert_eq!(r.failed_tapes.len(), 1);
    assert_eq!(r.failed_tapes[0].0, "LTO001L5");
    assert_eq!(ui.failed.lock().unwrap().len(), 1);
    assert_eq!(r.written(), (4, 4 * 1024 * 1024), "{r:?}");
    let got = backed_up(&a, &["LTO001L5", "LTO002L5"], set);
    assert_eq!(got.len(), 4);
    assert!(got.iter().all(|(_, t)| t == "LTO002L5"), "the first tape's index never held them: {got:?}");
    assert!(condition(&a, "LTO001L5").contains(&C::Write));
    for i in 0..4 {
        assert!(!archive_set(&src.join(format!(r"sub\f{i:02}.bin"))).unwrap());
    }
    // stopping instead: the report says why
    let src2 = backup_source("failover-stop", 2, 1024 * 1024);
    let r =
        a.backup(&src2, r"Backup T\stop", &["LTO001L5".into()], BackupOptions { archive_only: false, clear_archive: true, ..Default::default() }, &DamageUi::default()).unwrap();
    assert!(r.error.is_some() && !r.cancelled, "{r:?}");
    assert_eq!(r.failed_tapes.len(), 1);
    let _ = (fs::remove_dir_all(&src), fs::remove_dir_all(&src2));
}

/// The drive asks to be cleaned: the job's notices say so; nothing goes
/// against the tape.
#[test]
fn a_drive_asking_for_cleaning_is_said() {
    let (sim, a) = small_library();
    sim.raise_alert(0, lto_sim::alert::CLEAN_NOW);
    sim.raise_alert(1, lto_sim::alert::CLEAN_NOW);
    a.import("LTO001L5", &NoUi).unwrap();
    let n = a.take_notices();
    assert_eq!(n.iter().map(|n| n.flag).collect::<Vec<_>>(), [20], "{n:?}");
    assert!(condition(&a, "LTO001L5").is_empty(), "cleaning is the drive's");
}

/// Answers an archive's question about deleting, and changes a file on
/// disk once its tape is being read back (`spoil`).
struct ArchiveUi {
    delete: bool,
    asked: Mutex<Vec<(u64, u64, u64)>>,
    spoil: Option<PathBuf>,
}

impl Ui for ArchiveUi {
    fn step(&self, s: Step) {
        if let (Step::Verifying { .. }, Some(p)) = (s, &self.spoil) {
            if fs::read(p).is_ok_and(|d| d[0] != 0xFF) {
                let mut d = fs::read(p).unwrap();
                d[0] = 0xFF;
                fs::write(p, d).unwrap();
            }
        }
    }
    fn missing_tape(&self, _: &str, _: Option<&Tape>, _: bool, _: &Places) -> Answer {
        Answer::Cancel
    }
    fn confirm_delete(&self, files: u64, bytes: u64, not_same: u64) -> bool {
        self.asked.lock().unwrap().push((files, bytes, not_same));
        self.delete
    }
}

/// Items selected in a folder are archived: each is read back from the
/// tape and compared with the disk, then (after the question) deleted with
/// the folders left empty; what wasn't selected stays.
#[test]
fn an_archive_checks_and_deletes_the_items_selected() {
    let (_sim, a) = small_library();
    let src = backup_source("archive-items", 4, 3000);
    fs::write(src.join("top.txt"), b"top").unwrap();
    fs::write(src.join("other.txt"), b"not selected").unwrap();
    let opts = BackupOptions { verify: true, delete: DeleteSource::Ask, ..Default::default() };
    let ui = ArchiveUi { delete: true, asked: Mutex::new(Vec::new()), spoil: None };
    let set = "Archive A\\items";
    let r = a.backup_items(&[src.join("top.txt"), src.join("sub")], set, &["LTO001L5".into()], opts, &ui).unwrap();
    assert!(r.error.is_none() && r.verify_failed.is_empty(), "{r:?}");
    assert_eq!(r.verified_size(), (5, 4 * 3000 + 3));
    assert_eq!(*ui.asked.lock().unwrap(), [(5, 12003, 0)]);
    let names: Vec<String> = backed_up(&a, &["LTO001L5"], set).into_iter().map(|(p, _)| p).collect();
    assert_eq!(names, ["sub\\f00.bin", "sub\\f01.bin", "sub\\f02.bin", "sub\\f03.bin", "top.txt"]);
    let d = r.deleted.as_ref().unwrap();
    assert_eq!((d.files, d.bytes, d.folders), (5, 12003, 1), "{d:?}");
    assert!(!src.join("sub").exists() && !src.join("top.txt").exists());
    assert!(src.join("other.txt").exists() && src.join("empty").is_dir(), "not selected: kept");
    // nothing: refused
    assert!(a.backup_items(&[], set, &["LTO001L5".into()], opts, &ui).is_err());
    let _ = fs::remove_dir_all(&src);
}

/// Items from different folders: each under its own name in the set, two
/// of the same name made different; deleted without asking. An archive
/// asked for without the check is checked anyway (only what was read back
/// the same is deleted); the folders the items were in stay.
#[test]
fn items_from_anywhere_are_archived_and_always_checked() {
    let (_sim, a) = small_library();
    let one = backup_source("anywhere-1", 2, 1000);
    let two = backup_source("anywhere-2", 1, 500);
    let opts = BackupOptions { verify: false, delete: DeleteSource::Auto, ..Default::default() };
    let ui = ArchiveUi { delete: false, asked: Mutex::new(Vec::new()), spoil: None };
    let set = "Archive D\\anywhere";
    let r = a.backup_items(&[one.join("sub"), two.join("sub"), two.join("empty")], set, &["LTO001L5".into()], opts, &ui).unwrap();
    assert!(r.error.is_none() && r.checked && r.verified.len() == 3 && r.verify_failed.is_empty(), "{r:?}");
    assert_eq!((opts.job(), BackupOptions::default().job()), ("archive", "backup"));
    assert!(ui.asked.lock().unwrap().is_empty(), "not asked");
    let names: Vec<String> = backed_up(&a, &["LTO001L5"], set).into_iter().map(|(p, _)| p).collect();
    assert_eq!(names, ["sub (2)\\f00.bin", "sub\\f00.bin", "sub\\f01.bin"]);
    assert!(a.catalog.lock().unwrap().entry("LTO001L5", &format!("{set}\\empty")).unwrap().is_some());
    let d = r.deleted.as_ref().unwrap();
    assert_eq!((d.files, d.bytes), (3, 2500), "{d:?}");
    assert!(!one.join("sub").exists() && !two.join("sub").exists() && !two.join("empty").exists());
    assert!(one.join("empty").is_dir() && one.is_dir() && two.is_dir(), "not taken: kept");
    let _ = fs::remove_dir_all(&one);
    let _ = fs::remove_dir_all(&two);
}

/// A backup checked after writing finds a file that isn't the same on the
/// tape as on disk; an archive whose question is answered No deletes
/// nothing.
#[test]
fn a_check_finds_a_file_that_differs_and_no_keeps_everything() {
    let (_sim, a) = small_library();
    let src = backup_source("archive-differs", 3, 3000);
    let spoiled = src.join("sub\\f01.bin");
    let opts = BackupOptions { verify: true, delete: DeleteSource::Ask, ..Default::default() };
    let ui = ArchiveUi { delete: false, asked: Mutex::new(Vec::new()), spoil: Some(spoiled.clone()) };
    let r = a.backup(&src, "Archive B\\differs", &["LTO001L5".into()], opts, &ui).unwrap();
    assert_eq!(r.verified.len(), 2, "{r:?}");
    assert_eq!(r.verify_failed.len(), 1);
    assert_eq!(r.verify_failed[0].0, spoiled);
    assert_eq!(*ui.asked.lock().unwrap(), [(2, 6000, 1)]);
    assert!(r.deleted.is_none());
    assert!((0..3).all(|i| src.join(format!("sub\\f{i:02}.bin")).exists()), "kept");
    // a backup without the check reads nothing back
    let plain = a.backup(&src, "Backup C\\plain", &["LTO001L5".into()], BackupOptions::default(), &NoUi).unwrap();
    assert!(plain.verified.is_empty() && plain.verify_failed.is_empty() && plain.deleted.is_none());
    let _ = fs::remove_dir_all(&src);
}

/// A copy onto a tape with read ahead: every file reads back whole, also
/// files larger than the buffer, an empty one and one of exactly a record.
#[test]
fn a_copy_reads_ahead_and_every_file_comes_back_whole() {
    let (_sim, a) = small_library();
    let src = backup_source("copy-ahead", 4, 700_000);
    fs::write(src.join("sub\\zero.bin"), b"").unwrap();
    fs::write(src.join("sub\\record.bin"), vec![9u8; prefetch::CHUNK]).unwrap();
    a.set_read_ahead(1 << 20);
    a.write("LTO001L5", &[(src.join("sub"), "copied".into())], &NoUi, &mut |_, _| true).unwrap();
    let mut g = Got::default();
    a.read(&["LTO001L5\\copied".into()], &mut g, &NoUi).unwrap();
    let mut names: Vec<&str> = g.files.iter().map(|(n, _)| n.rsplit('\\').next().unwrap()).collect();
    names.sort();
    assert_eq!(names, ["f00.bin", "f01.bin", "f02.bin", "f03.bin", "record.bin", "zero.bin"]);
    for (n, data) in &g.files {
        let name = n.rsplit('\\').next().unwrap();
        assert_eq!(*data, fs::read(src.join("sub").join(name)).unwrap(), "{name}");
    }
    let _ = fs::remove_dir_all(&src);
}

/// An archive keeps a file that has data the tape doesn't hold (an
/// alternate data stream), and one replaced by another file of the same
/// size and time after it was read back.
#[cfg(windows)]
#[test]
fn an_archive_keeps_files_with_streams_and_files_replaced() {
    let (_sim, a) = small_library();
    let src = backup_source("archive-streams", 3, 2000);
    let streamed = src.join(r"sub\f00.bin");
    fs::write(format!("{}:Zone.Identifier", streamed.display()), b"[ZoneTransfer]").unwrap();
    // f01 is swapped for another file of the same size and time once the
    // archive asks about deleting (after it was read back)
    let swapped = src.join(r"sub\f01.bin");
    struct SwapUi(PathBuf);
    impl Ui for SwapUi {
        fn missing_tape(&self, _: &str, _: Option<&Tape>, _: bool, _: &Places) -> Answer {
            Answer::Cancel
        }
        fn confirm_delete(&self, _: u64, _: u64, _: u64) -> bool {
            let m = fs::metadata(&self.0).unwrap();
            let data = fs::read(&self.0).unwrap();
            fs::remove_file(&self.0).unwrap();
            fs::write(&self.0, &data).unwrap();
            fs::File::options().write(true).open(&self.0).unwrap().set_modified(m.modified().unwrap()).unwrap();
            true
        }
    }
    let opts = BackupOptions { verify: true, delete: DeleteSource::Ask, ..Default::default() };
    let r = a.backup(&src, r"Archive S\streams", &["LTO001L5".into()], opts, &SwapUi(swapped.clone())).unwrap();
    assert_eq!(r.verified.len(), 3, "{r:?}");
    let d = r.deleted.as_ref().unwrap();
    assert_eq!(d.files, 1, "{d:?}");
    assert!(streamed.exists() && d.failed.iter().any(|(p, why)| *p == streamed && why.contains("Zone.Identifier")), "{d:?}");
    assert!(swapped.exists() && d.changed == [swapped.clone()], "{d:?}");
    assert!(!src.join(r"sub\f02.bin").exists());
    let _ = fs::remove_dir_all(&src);
}

/// The tape gives an older generation of its volume than the catalog
/// recorded (its newest index gone from both partitions): the tape is
/// taken as damaged, read-only; the catalog keeps its newer listing and
/// nothing is written.
#[test]
fn a_tape_rolled_back_behind_the_catalog_is_damaged() {
    let (sim, a) = small_library();
    let src = backup_source("rolled-back", 2, 1000);
    a.write("LTO001L5", &[(src.join(r"sub\f00.bin"), "first.bin".into())], &NoUi, &mut |_, _| true).unwrap();
    let before = sim.cart("LTO001L5").unwrap().parts.clone();
    a.write("LTO001L5", &[(src.join(r"sub\f01.bin"), "second.bin".into())], &NoUi, &mut |_, _| true).unwrap();
    let newest = a.catalog.lock().unwrap().tape("LTO001L5").unwrap().unwrap().generation;
    sim.with_cart("LTO001L5", |c| c.parts = before).unwrap();
    let r = a.write("LTO001L5", &[(src.join(r"sub\f01.bin"), "third.bin".into())], &NoUi, &mut |_, _| true);
    assert!(matches!(r, Err(Error::Ltfs(ltfs::Error::ReadOnly(_)))), "{r:?}");
    let t = a.catalog.lock().unwrap().tape("LTO001L5").unwrap().unwrap();
    assert_eq!(t.generation, newest, "the catalog isn't set back");
    assert!(a.catalog.lock().unwrap().entry("LTO001L5", "second.bin").unwrap().is_some());
    assert!(t.condition.iter().any(|c| matches!(c, lto_catalog::Condition::Index(_))), "{:?}", t.condition);
    let _ = fs::remove_dir_all(&src);
}

/// Says yes when Format can't show the cartridge to be the tape (a new,
/// blank tape), as a person who put it in would.
struct NewTape;

impl Ui for NewTape {
    fn missing_tape(&self, _: &str, _: Option<&Tape>, _: bool, _: &Places) -> Answer {
        Answer::Cancel
    }
    fn confirm_format_unidentified(&self, _: &str, _: &str, _: &str) -> bool {
        true
    }
}

/// Format formats only a cartridge shown to be the tape: a known tape
/// holding its own volume without asking; a blank one only once the
/// person confirms (the drive named); never one holding another tape's
/// volume, or another volume than the catalog's.
#[test]
fn format_needs_the_tape_shown_or_confirmed() {
    #[derive(Default)]
    struct Asked(Mutex<Vec<(String, String, String)>>, bool);
    impl Ui for Asked {
        fn missing_tape(&self, _: &str, _: Option<&Tape>, _: bool, _: &Places) -> Answer {
            Answer::Cancel
        }
        fn confirm_format_unidentified(&self, barcode: &str, drive: &str, why: &str) -> bool {
            self.0.lock().unwrap().push((barcode.into(), drive.into(), why.into()));
            self.1
        }
    }
    let sim = SimLibrary::new(&Config::default());
    let a = Archive::new(Box::new(sim.clone()), Catalog::in_memory().unwrap(), "test");
    // blank: asked; No leaves it alone
    let no = Asked::default();
    let e = a.format("LTO001L5", "one", &no).unwrap_err();
    assert!(matches!(e, Error::Refused(_)), "{e}");
    let asked = no.0.lock().unwrap().clone();
    assert_eq!(asked.len(), 1);
    assert!(asked[0].2.contains("blank") && !asked[0].1.is_empty(), "{asked:?}");
    assert!(a.catalog.lock().unwrap().tape("LTO001L5").unwrap().is_none_or(|t| !t.is_ltfs()));
    // Yes formats it
    let yes = Asked { 1: true, ..Asked::default() };
    let first = a.format("LTO001L5", "one", &yes).unwrap().volume_uuid;
    // formatted again: its own volume (and its barcode in its memory): not asked
    let quiet = Asked::default();
    let second = a.format("LTO001L5", "again", &quiet).unwrap().volume_uuid;
    assert!(quiet.0.lock().unwrap().is_empty());
    assert_ne!(first, second);
    // the catalog has another volume for it than the tape holds: refused
    let on_tape = a.import("LTO001L5", &NoUi).unwrap().unwrap();
    let other = ltfs::Index { volume_uuid: "11111111-2222-3333-4444-555555555555".into(), generation: 9, ..on_tape.clone() };
    a.catalog.lock().unwrap().import("LTO001L5", &other, None, None, false).unwrap();
    let e = a.format("LTO001L5", "x", &yes).unwrap_err();
    assert!(matches!(e, Error::OtherVolume { .. }), "{e}");
    // another tape's volume: refused, whatever the person would say
    {
        let mut cat = a.catalog.lock().unwrap();
        cat.forget("LTO001L5").unwrap();
        cat.import("LTO009L5", &on_tape, None, None, false).unwrap();
    }
    let e = a.format("LTO001L5", "x", &yes).unwrap_err();
    assert!(matches!(&e, Error::OtherVolume { belongs_to: Some(b), .. } if b == "LTO009L5"), "{e}");
}

/// A second backup into a folder a tape already holds is refused before
/// anything is written, unless replacing was asked for (a name without the
/// date); the name has the seconds, so two backups a minute apart differ.
#[test]
fn a_backup_never_replaces_another_by_chance() {
    let (_sim, a) = small_library();
    let src = backup_source("same-name", 2, 1000);
    let set = r"Backup X\same";
    a.backup(&src, set, &["LTO001L5".into()], BackupOptions::default(), &NoUi).unwrap();
    let e = a.backup(&src, set, &["LTO001L5".into()], BackupOptions::default(), &NoUi).unwrap_err();
    assert!(matches!(&e, Error::Refused(m) if m.contains("already holds")), "{e}");
    let r = a.backup(&src, set, &["LTO001L5".into()], BackupOptions { replace: true, ..Default::default() }, &NoUi).unwrap();
    assert!(r.error.is_none() && r.written().0 == 2, "{r:?}");
    let stamp = dated("Backup");
    assert_eq!(stamp.len(), "Backup 2026-11-25 10.30.21".len(), "{stamp}");
    let _ = fs::remove_dir_all(&src);
}

/// Each file written keeps its SHA-256 on the tape; Check tapes compares
/// it, and tells a file whose data came back different (read without an
/// error) from one that can't be read.
#[test]
fn check_tapes_compares_the_checksums() {
    let (sim, a) = small_library();
    let src = backup_source("checksums", 3, 5000);
    a.write("LTO001L5", &[(src.join("sub"), "sub".into())], &NoUi, &mut |_, _| true).unwrap();
    let r = &a.verify(&["LTO001L5".into()], &NoUi).unwrap()[0];
    assert_eq!((r.files, r.checksum_ok, r.no_checksum), (3, 3, 0), "{r:?}");
    assert!(r.bad.is_empty() && r.checksum_bad.is_empty());
    // a byte of f01 changes on the tape; the drive reads it without fault
    let block = {
        let mut start = None;
        a.with_volume("LTO001L5", &NoUi, |v| {
            if let Some(Node::File(f)) = v.index.find(r"sub\f01.bin") {
                start = Some(f.extents[0].start_block as usize);
            }
            Ok(())
        })
        .unwrap();
        start.unwrap()
    };
    sim.with_cart("LTO001L5", |c| {
        if let lto_sim::Rec::Data(d) = &mut c.parts[1][block] {
            d[10] ^= 0xFF;
        }
    })
    .unwrap();
    let r = &a.verify(&["LTO001L5".into()], &NoUi).unwrap()[0];
    assert!(r.bad.is_empty(), "read without an error: {r:?}");
    assert_eq!(r.checksum_bad.len(), 1, "{r:?}");
    assert!(r.checksum_bad[0].0.ends_with("f01.bin"));
    assert_eq!(r.checksum_ok, 2);
    // noted against the tape: it isn't taken from a backup's pool
    let t = a.catalog.lock().unwrap().tape("LTO001L5").unwrap().unwrap();
    assert_eq!(t.condition, [lto_catalog::Condition::Mismatch(1)]);
    let _ = fs::remove_dir_all(&src);
}

/// The review's retention cases: Format reads the tape before erasing it
/// (an older catalog listing it empty doesn't let a retained tape be
/// formatted); files of a retained tape can't be deleted or replaced, and
/// with them gone the retention would still hold.
#[test]
fn retention_holds_against_a_stale_catalog_and_deleting() {
    use lto_catalog::{Policy, Protection};
    let (_sim, a) = small_library();
    let empty = a.catalog.lock().unwrap().tape("LTO001L5").unwrap().unwrap();
    let formatted = a.import("LTO001L5", &NoUi).unwrap().unwrap();
    let src = backup_source("retained-stale", 3, 1024);
    a.backup(&src, r"Backup R\one", &["LTO001L5".into()], BackupOptions { retention_days: 30, ..Default::default() }, &NoUi).unwrap();
    let retained = Policy { overwritable: true, retention_days: 30, ..Policy::default() };
    a.catalog.lock().unwrap().set_policy("LTO001L5", retained).unwrap();
    // deleting or replacing the retained files: refused
    let e = a.delete("LTO001L5", &[r"Backup R\one".into()], &NoUi).unwrap_err();
    assert!(matches!(e, Error::Protected { why: Protection::Retained(_), .. }), "{e}");
    let e = a.write("LTO001L5", &[(src.join(r"sub\f00.bin"), r"Backup R\one\sub\f00.bin".into())], &NoUi, &mut |_, _| true).unwrap_err();
    assert!(matches!(e, Error::Protected { why: Protection::Retained(_), .. }), "{e}");
    // a new file beside them: written
    a.write("LTO001L5", &[(src.join(r"sub\f00.bin"), "new.bin".into())], &NoUi, &mut |_, _| true).unwrap();
    // an older copy of the catalog: the volume empty, as just formatted
    {
        let mut cat = a.catalog.lock().unwrap();
        *cat = Catalog::in_memory().unwrap();
        cat.import("LTO001L5", &formatted, empty.capacity, empty.remaining, false).unwrap();
        cat.set_policy("LTO001L5", retained).unwrap();
        assert_eq!(cat.tape("LTO001L5").unwrap().unwrap().may_overwrite(Time::now()), Ok(()), "it looks erasable");
    }
    let e = a.format("LTO001L5", "again", &NewTape).unwrap_err();
    assert!(matches!(e, Error::Protected { why: Protection::Retained(_), .. }), "{e}");
    let t = a.catalog.lock().unwrap().tape("LTO001L5").unwrap().unwrap();
    assert!(t.files > 3 && t.uuid == formatted.volume_uuid, "read in from the tape: {t:?}");
    let _ = fs::remove_dir_all(&src);
}

/// A volume the catalog has under another barcode, on a tape the catalog
/// has no volume for: declining to move it refuses the tape (nothing is
/// recorded under a second barcode), on every path that loads it.
#[test]
fn a_declined_move_never_records_a_volume_twice() {
    struct No;
    impl Ui for No {
        fn missing_tape(&self, _: &str, _: Option<&Tape>, _: bool, _: &Places) -> Answer {
            Answer::Cancel
        }
        fn confirm_start_over(&self, _: &Tape, _: &OnTape) -> bool {
            false
        }
    }
    let (_sim, a) = small_library();
    let ix = a.import("LTO001L5", &NoUi).unwrap().unwrap();
    {
        let mut cat = a.catalog.lock().unwrap();
        cat.start_over("LTO001L5", None).unwrap();
        cat.import("LTO003L5", &ix, None, None, false).unwrap();
    }
    let uuid = |b: &str| a.catalog.lock().unwrap().tape(b).unwrap().unwrap().uuid;
    for ui in [&No as &dyn Ui, &NoUi] {
        let e = a.mkdir("LTO001L5", "x", ui).unwrap_err();
        assert!(matches!(&e, Error::OtherVolume { belongs_to: Some(b), .. } if b == "LTO003L5"), "{e}");
        let r = &a.verify(&["LTO001L5".into()], ui).unwrap()[0];
        assert!(r.error.is_some(), "{r:?}");
        let e = a.import("LTO001L5", ui).unwrap_err();
        assert!(matches!(&e, Error::OtherVolume { .. }), "{e}");
        assert_eq!((uuid("LTO001L5"), uuid("LTO003L5")), (String::new(), ix.volume_uuid.clone()));
    }
}

/// Partition a's label overwritten (no LTFS label there any more), or
/// unreadable: import uses partition b's and keeps the tape's listing, and
/// Format still recognises the volume from it.
#[test]
fn a_damaged_label_in_partition_a_keeps_the_listing() {
    let (sim, a) = small_library();
    let src = backup_source("label-a", 1, 1000);
    a.write("LTO001L5", &[(src.join(r"sub\f00.bin"), "kept.bin".into())], &NoUi, &mut |_, _| true).unwrap();
    let uuid = a.catalog.lock().unwrap().tape("LTO001L5").unwrap().unwrap().uuid;
    sim.with_cart("LTO001L5", |c| c.parts[0][2] = lto_sim::Rec::Data(b"not a label at all".to_vec())).unwrap();
    a.import("LTO001L5", &NoUi).unwrap().expect("still LTFS");
    let t = a.catalog.lock().unwrap().tape("LTO001L5").unwrap().unwrap();
    assert!(t.is_ltfs() && t.uuid == uuid, "{t:?}");
    assert!(a.catalog.lock().unwrap().entry("LTO001L5", "kept.bin").unwrap().is_some());
    assert!(t.condition.iter().any(|c| matches!(c, lto_catalog::Condition::Index('a'))), "{:?}", t.condition);
    // Format knows it by partition b's label: its own volume, not asked
    a.catalog.lock().unwrap().set_policy("LTO001L5", lto_catalog::Policy { overwritable: true, ..Default::default() }).unwrap();
    let quiet = AskedFormat::default();
    a.format("LTO001L5", "again", &quiet).unwrap();
    assert!(quiet.0.lock().unwrap().is_empty());
    // unreadable instead: the same
    a.write("LTO001L5", &[(src.join(r"sub\f00.bin"), "kept.bin".into())], &NoUi, &mut |_, _| true).unwrap();
    sim.damage("LTO001L5", 0, 2);
    a.import("LTO001L5", &NoUi).unwrap().expect("still LTFS");
    assert!(a.catalog.lock().unwrap().entry("LTO001L5", "kept.bin").unwrap().is_some());
    let _ = fs::remove_dir_all(&src);
}

/// Records Format's questions about cartridges it can't identify; says no.
#[derive(Default)]
struct AskedFormat(Mutex<Vec<String>>);

impl Ui for AskedFormat {
    fn missing_tape(&self, _: &str, _: Option<&Tape>, _: bool, _: &Places) -> Answer {
        Answer::Cancel
    }
    fn confirm_format_unidentified(&self, barcode: &str, _: &str, _: &str) -> bool {
        self.0.lock().unwrap().push(barcode.into());
        false
    }
}

/// A folder left empty by an archive goes, unless it has a named data
/// stream of its own (NTFS folders can): the tape doesn't hold that.
#[cfg(windows)]
#[test]
fn an_archive_keeps_a_folder_with_a_stream() {
    let (_sim, a) = small_library();
    let src = backup_source("folder-stream", 1, 500);
    fs::create_dir_all(src.join("plain")).unwrap();
    fs::write(src.join(r"plain\p.bin"), b"plain").unwrap();
    fs::write(format!("{}:note", src.join("sub").display()), b"only on disk").unwrap();
    let opts = BackupOptions { verify: true, delete: DeleteSource::Auto, ..Default::default() };
    let r = a.backup(&src, r"Archive F\streams", &["LTO001L5".into()], opts, &NoUi).unwrap();
    let d = r.deleted.as_ref().unwrap();
    assert_eq!(d.files, 2, "{d:?}");
    assert!(!src.join("plain").exists(), "an empty folder without streams goes");
    assert!(src.join("sub").is_dir(), "its stream isn't on the tape");
    assert_eq!(fs::read(format!("{}:note", src.join("sub").display())).unwrap(), b"only on disk");
    let _ = fs::remove_dir_all(&src);
}

/// With the check, a file's Archive attribute is cleared only once it was
/// read back the same: one the tape can't give back keeps it, so the next
/// "only Archive" backup takes it again.
#[cfg(windows)]
#[test]
fn the_archive_attribute_waits_for_the_check() {
    let (sim, a) = small_library();
    let src = backup_source("attr-check", 2, 3000);
    // where f01 lands on a freshly formatted tape: the same on both
    let opts = BackupOptions { clear_archive: true, verify: true, ..Default::default() };
    for i in 0..2 {
        set_archive(&src.join(format!(r"sub\f{i:02}.bin"))).unwrap();
    }
    a.backup(&src, r"Backup P\probe", &["LTO002L5".into()], BackupOptions { clear_archive: false, ..Default::default() }, &NoUi).unwrap();
    let mut block = None;
    a.with_volume("LTO002L5", &NoUi, |v| {
        if let Some(Node::File(f)) = v.index.find(r"Backup P\probe\sub\f01.bin") {
            block = Some(f.extents[0].start_block as usize);
        }
        Ok(())
    })
    .unwrap();
    // damaged once written, as read back starts
    struct DamageOnCheck(SimLibrary, usize);
    impl Ui for DamageOnCheck {
        fn step(&self, s: Step) {
            if matches!(s, Step::Verifying { .. }) {
                self.0.damage("LTO001L5", 1, self.1);
            }
        }
        fn missing_tape(&self, _: &str, _: Option<&Tape>, _: bool, _: &Places) -> Answer {
            Answer::Cancel
        }
    }
    let r = a.backup(&src, r"Backup P\probe", &["LTO001L5".into()], opts, &DamageOnCheck(sim.clone(), block.unwrap())).unwrap();
    assert_eq!(r.verified.len(), 1, "{r:?}");
    assert_eq!(r.verify_failed.len(), 1, "{r:?}");
    assert!(!archive_set(&src.join(r"sub\f00.bin")).unwrap(), "read back the same: cleared");
    assert!(archive_set(&src.join(r"sub\f01.bin")).unwrap(), "not read back: still set");
    let _ = fs::remove_dir_all(&src);
}

/// A copy out of a tape checks each file against its SHA-256 before the
/// file is finished: data that came back different (read without an error)
/// never replaces the file on disk.
#[test]
fn a_restore_never_finishes_a_file_that_differs() {
    let (sim, a) = small_library();
    let src = backup_source("restore-sum", 1, 5000);
    a.write("LTO001L5", &[(src.join(r"sub\f00.bin"), "f.bin".into())], &NoUi, &mut |_, _| true).unwrap();
    let mut block = None;
    a.with_volume("LTO001L5", &NoUi, |v| {
        if let Some(Node::File(f)) = v.index.find("f.bin") {
            block = Some(f.extents[0].start_block as usize);
        }
        Ok(())
    })
    .unwrap();
    let out = std::env::temp_dir().join(format!("lto-restore-sum-{}", std::process::id()));
    let _ = fs::remove_dir_all(&out);
    fs::create_dir_all(out.join("LTO001L5")).unwrap();
    fs::write(out.join(r"LTO001L5\f.bin"), b"good copy").unwrap();
    sim.with_cart("LTO001L5", |c| {
        if let lto_sim::Rec::Data(d) = &mut c.parts[1][block.unwrap()] {
            d[0] ^= 0xFF;
        }
    })
    .unwrap();
    let mut sink = restore::ToFolder::new(&out, restore::Overwrite::Replace).unwrap();
    let e = a.read(&[r"LTO001L5\f.bin".into()], &mut sink, &NoUi).unwrap_err();
    drop(sink);
    assert!(matches!(e, Error::Checksum(_)), "{e}");
    assert_eq!(fs::read(out.join(r"LTO001L5\f.bin")).unwrap(), b"good copy");
    assert_eq!(fs::read_dir(out.join("LTO001L5")).unwrap().count(), 1, "no partial file left");
    let _ = fs::remove_dir_all(&out);
    let _ = fs::remove_dir_all(&src);
}

/// Import never gives a barcode another volume than the catalog has for
/// it (nor throws its listing away for a cartridge without LTFS): the
/// listing stays until the tape is forgotten, on purpose.
#[test]
fn import_keeps_the_identity_until_the_tape_is_forgotten() {
    let (_sim, a) = small_library();
    let on_tape = a.import("LTO001L5", &NoUi).unwrap().unwrap();
    let recorded = ltfs::Index { volume_uuid: "11111111-2222-3333-4444-555555555555".into(), ..on_tape.clone() };
    a.catalog.lock().unwrap().import("LTO001L5", &recorded, None, None, false).unwrap();
    let e = a.import("LTO001L5", &NoUi).unwrap_err();
    assert!(matches!(e, Error::OtherVolume { belongs_to: None, .. }), "{e}");
    assert_eq!(a.catalog.lock().unwrap().tape("LTO001L5").unwrap().unwrap().uuid, recorded.volume_uuid, "kept");
    // another tape's volume: refused too
    a.catalog.lock().unwrap().forget("LTO001L5").unwrap();
    a.catalog.lock().unwrap().import("LTO002L5", &on_tape, None, None, false).unwrap();
    let e = a.import("LTO001L5", &NoUi).unwrap_err();
    assert!(matches!(&e, Error::OtherVolume { belongs_to: Some(b), .. } if b == "LTO002L5"), "{e}");
    // forgotten on purpose: imported
    a.catalog.lock().unwrap().forget("LTO002L5").unwrap();
    a.import("LTO001L5", &NoUi).unwrap().unwrap();
    assert_eq!(a.catalog.lock().unwrap().tape("LTO001L5").unwrap().unwrap().uuid, on_tape.volume_uuid);
    // a blank cartridge where the catalog has a volume: its listing stays
    let blank = ltfs::Index { volume_uuid: "99999999-2222-3333-4444-555555555555".into(), ..on_tape };
    a.catalog.lock().unwrap().import("LTO003L5", &blank, None, None, false).unwrap();
    let e = a.import("LTO003L5", &NoUi).unwrap_err();
    assert!(matches!(&e, Error::Refused(m) if m.contains("Forget")), "{e}");
    assert!(a.catalog.lock().unwrap().tape("LTO003L5").unwrap().unwrap().is_ltfs());
}

/// Deleting stopped (Cancel) deletes nothing more: no more files, and no
/// folder, not even one left empty; the report says how many weren't
/// reached.
#[test]
fn deleting_stops_at_cancel() {
    let (_sim, a) = small_library();
    let src = backup_source("delete-stop", 3, 700);
    let r = a.backup(&src, r"Backup D\stop", &["LTO001L5".into()], BackupOptions { verify: true, ..Default::default() }, &NoUi).unwrap();
    assert_eq!(r.verified.len(), 3, "{r:?}");
    let d = delete_source(&r, &mut |done, _| done < 1);
    assert_eq!((d.files, d.folders, d.stopped), (1, 0, Some(2)), "{d:?}");
    assert!(src.join("empty").is_dir(), "no folder removed once stopped");
    assert_eq!(fs::read_dir(src.join("sub")).unwrap().count(), 2);
    let _ = fs::remove_dir_all(&src);
}

/// Answers a backup's questions about the pool: a missing tape is put into
/// the mail slot from `shelf` (or skipped), tapes with files are erased or
/// not as `overwrite` says; records what was asked.
struct PoolUi {
    sim: SimLibrary,
    shelf: Mutex<Vec<lto_sim::Cart>>,
    skip_missing: bool,
    overwrite: Answer,
    missing: Mutex<Vec<(String, bool)>>,
    overwritten: Mutex<Vec<String>>,
    new_tapes: Mutex<u32>,
}

impl PoolUi {
    fn new(sim: &SimLibrary) -> PoolUi {
        PoolUi {
            sim: sim.clone(),
            shelf: Mutex::new(Vec::new()),
            skip_missing: false,
            overwrite: Answer::Retry,
            missing: Mutex::new(Vec::new()),
            overwritten: Mutex::new(Vec::new()),
            new_tapes: Mutex::new(0),
        }
    }
}

impl Ui for PoolUi {
    fn missing_tape(&self, barcode: &str, _: Option<&Tape>, skip: bool, _: &Places) -> Answer {
        self.missing.lock().unwrap().push((barcode.to_owned(), skip));
        if self.skip_missing {
            return Answer::Skip;
        }
        let mut shelf = self.shelf.lock().unwrap();
        match shelf.iter().position(|c| c.barcode == barcode) {
            Some(i) => {
                self.sim.insert(shelf.remove(i)).unwrap();
                Answer::Retry
            }
            None => Answer::Cancel,
        }
    }
    fn new_tapes(&self, _: &NewTapes) -> TapesAnswer {
        *self.new_tapes.lock().unwrap() += 1;
        TapesAnswer::Stop
    }
    fn confirm_overwrite(&self, tape: &Tape) -> Answer {
        self.overwritten.lock().unwrap().push(tape.barcode.clone());
        self.overwrite
    }
}

/// Take `barcode` out of the library (onto the shelf): unloaded first.
fn to_shelf(sim: &SimLibrary, a: &Archive, barcode: &str) -> lto_sim::Cart {
    a.site().unwrap().unload_all().unwrap();
    let c = sim.remove(barcode).unwrap();
    a.inventory(false).unwrap();
    c
}

/// The ticked tape full, the backup goes on with the pool: an appendable
/// tape in the library without asking, then one outside it, asked for
/// (Skip possible) and put in. A tape set not to take new files isn't
/// taken.
#[test]
fn a_full_backup_takes_tapes_from_the_pool_and_asks_for_missing_ones() {
    let (sim, a) = small_library();
    for b in ["LTO003L5", "LTO004L5"] {
        a.format(b, b, &NewTape).unwrap();
    }
    a.catalog.lock().unwrap().set_policy("LTO002L5", lto_catalog::Policy { appendable: false, ..Default::default() }).unwrap();
    let shelved = to_shelf(&sim, &a, "LTO004L5");
    let ui = PoolUi::new(&sim);
    ui.shelf.lock().unwrap().push(shelved);
    let src = backup_source("pool", 12, 2 * 1024 * 1024);
    let set = r"Backup P\pool";
    let r = a.backup(&src, set, &["LTO001L5".into()], BackupOptions { verify: true, ..Default::default() }, &ui).unwrap();
    assert!(!r.cancelled && r.error.is_none() && r.verify_failed.is_empty(), "{r:?}");
    assert_eq!(r.written(), (12, 12 * 2 * 1024 * 1024));
    let order: Vec<&str> = r.tapes.iter().map(|t| t.barcode.as_str()).collect();
    assert_eq!(order, ["LTO001L5", "LTO003L5", "LTO004L5"], "the ticked tape, the pool's in the library, then the one asked for");
    assert_eq!(*ui.missing.lock().unwrap(), [("LTO004L5".to_string(), true)], "asked for, with Skip");
    assert_eq!(*ui.new_tapes.lock().unwrap(), 0);
    assert_eq!(backed_up(&a, &order, set).len(), 12);
    assert_eq!(a.catalog.lock().unwrap().tape("LTO002L5").unwrap().unwrap().files, 0, "not appendable: not written");
    let _ = fs::remove_dir_all(&src);
}

/// A pool tape outside the library that is skipped is passed over: the
/// backup asks for a new tape next, and stops when there is none.
#[test]
fn a_pool_tape_skipped_is_passed_over() {
    let (sim, a) = small_library();
    let _shelved = to_shelf(&sim, &a, "LTO002L5");
    let ui = PoolUi { skip_missing: true, ..PoolUi::new(&sim) };
    let src = backup_source("pool-skip", 8, 2 * 1024 * 1024);
    let r = a.backup(&src, r"Backup S\skip", &["LTO001L5".into()], BackupOptions::default(), &ui).unwrap();
    assert!(r.cancelled, "{r:?}");
    assert_eq!(r.tapes.iter().map(|t| t.barcode.as_str()).collect::<Vec<_>>(), ["LTO001L5"]);
    assert_eq!(*ui.missing.lock().unwrap(), [("LTO002L5".to_string(), true)]);
    assert_eq!(*ui.new_tapes.lock().unwrap(), 1, "then a new tape is asked for");
    let _ = fs::remove_dir_all(&src);
}

/// A tape that isn't appendable takes nothing: copies, folders, renames,
/// deletes and backups are refused before the tape is loaded.
#[test]
fn a_tape_not_appendable_is_never_written() {
    let (_sim, a) = small_library();
    let t = one_file("closed");
    a.write("LTO001L5", &[(t.clone(), "a.txt".into())], &NoUi, &mut |_, _| true).unwrap();
    a.catalog.lock().unwrap().set_policy("LTO001L5", lto_catalog::Policy { appendable: false, ..Default::default() }).unwrap();
    let closed = |r: Result<()>| assert!(matches!(r, Err(Error::NotAppendable(ref b)) if b == "LTO001L5"), "{r:?}");
    closed(a.write("LTO001L5", &[(t.clone(), "b.txt".into())], &NoUi, &mut |_, _| true));
    closed(a.mkdir("LTO001L5", "new", &NoUi));
    closed(a.rename("LTO001L5", "a.txt", "c.txt", &NoUi));
    closed(a.delete("LTO001L5", &["a.txt".into()], &NoUi));
    let src = backup_source("closed", 1, 1000);
    closed(a.backup(&src, r"Backup N\closed", &["LTO001L5".into()], BackupOptions::default(), &NoUi).map(|_| ()));
    let tape = a.catalog.lock().unwrap().tape("LTO001L5").unwrap().unwrap();
    assert_eq!(tape.files, 1);
    // appendable again: written
    a.catalog.lock().unwrap().set_policy("LTO001L5", lto_catalog::Policy::default()).unwrap();
    a.mkdir("LTO001L5", "new", &NoUi).unwrap();
    let _ = (fs::remove_dir_all(&src), fs::remove_dir_all(&t));
}

/// A tape with files is formatted only once it is overwritable and its
/// retention has run out; an empty one always.
#[test]
fn retention_keeps_a_tape_from_being_overwritten() {
    use lto_catalog::{Policy, Protection};
    let (_sim, a) = small_library();
    let t = one_file("retained");
    a.write("LTO001L5", &[(t.clone(), "a.txt".into())], &NoUi, &mut |_, _| true).unwrap();
    let r = a.format("LTO001L5", "again", &NewTape);
    assert!(matches!(r, Err(Error::Protected { why: Protection::NotOverwritable, .. })), "{r:?}");
    a.catalog.lock().unwrap().set_policy("LTO001L5", Policy { overwritable: true, retention_days: 30, ..Policy::default() }).unwrap();
    let r = a.format("LTO001L5", "again", &NewTape);
    assert!(matches!(r, Err(Error::Protected { why: Protection::Retained(_), .. })), "{r:?}");
    assert!(r.unwrap_err().to_string().contains("retention"));
    assert_eq!(a.catalog.lock().unwrap().tape("LTO001L5").unwrap().unwrap().files, 1, "untouched");
    // the retention changed in its settings: formatted, the settings kept
    a.catalog.lock().unwrap().set_policy("LTO001L5", Policy { overwritable: true, retention_days: 0, ..Policy::default() }).unwrap();
    a.format("LTO001L5", "again", &NewTape).unwrap();
    let tape = a.catalog.lock().unwrap().tape("LTO001L5").unwrap().unwrap();
    assert_eq!((tape.files, tape.overwritable), (0, true));
    // an empty tape: nothing to keep
    a.format("LTO002L5", "two again", &NewTape).unwrap();
    let _ = fs::remove_dir_all(&t);
}

/// A backup's retention goes onto each tape it writes (a longer one a tape
/// has stays; a tape it doesn't write keeps its own), and keeps it from
/// being erased, overwritable or not.
#[test]
fn retention_of_a_backup_goes_onto_the_tapes_it_writes() {
    use lto_catalog::{Policy, Protection};
    let (_sim, a) = small_library();
    a.catalog.lock().unwrap().set_policy("LTO002L5", Policy { retention_days: 90, ..Policy::default() }).unwrap();
    let src = backup_source("retained-job", 3, 1024);
    let opts = BackupOptions { retention_days: 30, ..Default::default() };
    for (b, set) in [("LTO001L5", r"Backup J\one"), ("LTO002L5", r"Backup J\two")] {
        let r = a.backup(&src, set, &[b.into()], opts, &NoUi).unwrap();
        assert!(!r.cancelled && r.error.is_none() && r.tapes.len() == 1, "{r:?}");
    }
    let days = |b: &str| a.catalog.lock().unwrap().tape(b).unwrap().unwrap().retention_days;
    assert_eq!((days("LTO001L5"), days("LTO002L5"), days("LTO003L5")), (30, 90, 0));
    a.catalog.lock().unwrap().set_policy("LTO001L5", Policy { overwritable: true, retention_days: 30, ..Policy::default() }).unwrap();
    let r = a.format("LTO001L5", "again", &NewTape);
    assert!(matches!(r, Err(Error::Protected { why: Protection::Retained(_), .. })), "{r:?}");
    let _ = fs::remove_dir_all(&src);
}

/// A tape the catalog has a volume for, erased behind its back (by a
/// library's test): when it is imported or used, the person is asked; no
/// keeps the listing and refuses, yes clears it and its settings, as for a
/// tape imported for the first time (where it is and its note stay).
#[test]
fn an_erased_tape_starts_over_once_the_person_says_so() {
    use lto_catalog::Policy;
    struct StartOver(bool, Mutex<Vec<(String, u64)>>);
    impl Ui for StartOver {
        fn missing_tape(&self, _: &str, _: Option<&Tape>, _: bool, _: &Places) -> Answer {
            Answer::Cancel
        }
        fn confirm_start_over(&self, t: &Tape, found: &OnTape) -> bool {
            assert_eq!(*found, OnTape::Nothing);
            self.1.lock().unwrap().push((t.barcode.clone(), t.files));
            self.0
        }
    }
    let (sim, a) = small_library();
    let src = backup_source("erased", 3, 1024);
    a.backup(&src, r"Backup E\one", &["LTO001L5".into()], BackupOptions { retention_days: 30, ..Default::default() }, &NoUi).unwrap();
    a.catalog.lock().unwrap().set_policy("LTO001L5", Policy { overwritable: true, retention_days: 30, ..Policy::default() }).unwrap();
    a.catalog.lock().unwrap().set_note("LTO001L5", "the blue one").unwrap();
    let before = a.catalog.lock().unwrap().tape("LTO001L5").unwrap().unwrap();
    assert!(before.is_ltfs() && before.files > 0);
    sim.with_cart("LTO001L5", |c| {
        let cap = c.caps.iter().sum();
        *c = lto_sim::Cart::new("LTO001L5", cap);
    })
    .unwrap();
    // not asked (NoUi), or no: kept, refused
    for no in [&StartOver(false, Mutex::default()) as &dyn Ui, &NoUi] {
        let e = a.import("LTO001L5", no).unwrap_err();
        assert!(matches!(e, Error::Refused(_)), "{e}");
        let e = a.mkdir("LTO001L5", "new", no).unwrap_err();
        assert!(matches!(e, Error::Refused(_)), "{e}");
        // kept, but no longer taken as sure
        // (`seen` is when it was looked at, to the second)
        let now = a.catalog.lock().unwrap().tape("LTO001L5").unwrap().unwrap();
        assert_eq!(now, Tape { confirmed: None, seen: now.seen, ..before.clone() });
    }
    // yes, when used: cleared; the tape still isn't LTFS
    let yes = StartOver(true, Mutex::default());
    let e = a.mkdir("LTO001L5", "new", &yes).unwrap_err();
    assert!(matches!(e, Error::NotLtfs(_)), "{e}");
    assert_eq!(*yes.1.lock().unwrap(), [("LTO001L5".to_owned(), before.files)]);
    let t = a.catalog.lock().unwrap().tape("LTO001L5").unwrap().unwrap();
    assert!(!t.is_ltfs() && t.files == 0 && t.bytes == 0 && t.updated.is_none() && t.imported.is_some(), "{t:?}");
    assert!(t.appendable && !t.overwritable && t.retention_days == 0, "settings as a new tape's: {t:?}");
    assert_eq!((t.note.as_str(), t.location.as_str()), ("the blue one", before.location.as_str()));
    assert!(!a.catalog.lock().unwrap().is_dir("LTO001L5", "").unwrap());
    // imported again: nothing to ask, a tape without LTFS
    assert!(a.import("LTO001L5", &NoUi).unwrap().is_none());
    // and Format takes it like any blank tape
    a.format("LTO001L5", "fresh", &NewTape).unwrap();
    let _ = fs::remove_dir_all(&src);
}

/// The catalog is sure about a tape once the libraries were rescanned and
/// a load showed the cartridge to hold what the catalog has (or a format
/// wrote it); never about one the catalog was found wrong about, or one
/// that left the library (it may come back changed).
#[test]
fn the_catalog_is_sure_only_of_tapes_checked_and_rescanned() {
    let (sim, a) = small_library();
    let tape = |b: &str| a.catalog.lock().unwrap().tape(b).unwrap().unwrap();
    // formatted: checked, but no rescan yet
    assert!(tape("LTO001L5").confirmed.is_some() && !a.sure_of(&tape("LTO001L5")));
    a.inventory(true).unwrap();
    assert!(a.rescanned());
    assert!(a.sure_of(&tape("LTO001L5")) && a.sure_of(&tape("LTO002L5")));
    // in the library, never loaded: not sure
    a.inventory(false).unwrap();
    assert!(!a.sure_of(&tape("LTO003L5")));
    // loaded, and found blank as the catalog has it: sure
    assert!(a.import("LTO003L5", &NoUi).unwrap().is_none());
    assert!(a.sure_of(&tape("LTO003L5")));
    // the catalog found wrong (another volume on it): not sure
    let wrong = ltfs::Index::new("11111111-2222-3333-4444-555555555555", "test", "x");
    a.catalog.lock().unwrap().import("LTO001L5", &wrong, None, None, false).unwrap();
    assert!(a.import("LTO001L5", &NoUi).is_err());
    assert!(!a.sure_of(&tape("LTO001L5")));
    // out of the library: not sure, even back in it
    let cart = sim.take_anywhere("LTO002L5").unwrap();
    a.inventory(false).unwrap();
    assert!(tape("LTO002L5").confirmed.is_none());
    sim.put_slot(cart).unwrap();
    a.inventory(true).unwrap();
    assert!(tape("LTO002L5").in_library() && !a.sure_of(&tape("LTO002L5")));
    // loaded again and the same: sure again
    a.import("LTO002L5", &NoUi).unwrap().unwrap();
    assert!(a.sure_of(&tape("LTO002L5")));
}

/// Format fails closed. The settings written on the tape with its last
/// index count: an older copy of the catalog that has the tape
/// overwritable, without a retention, can't format a tape written since
/// with a 30-day retention; settings changed in the catalog after that
/// write can. A tape of the catalog's whose index can't be read isn't
/// formatted (nothing is erased); taken out of the catalog, it is, once
/// the person confirms.
#[test]
fn format_fails_closed() {
    use lto_catalog::{Policy, Protection};
    let (sim, a) = small_library();
    let formatted = a.import("LTO001L5", &NoUi).unwrap().unwrap();
    let empty = a.catalog.lock().unwrap().tape("LTO001L5").unwrap().unwrap();
    let past = Time { secs: Time::now().secs - 86_400, nanos: 0 };
    let loose = Policy { overwritable: true, retention_days: 0, ..Policy::default() };
    let src = backup_source("fails-closed", 2, 1024);
    a.backup(&src, r"Backup C\one", &["LTO001L5".into()], BackupOptions { retention_days: 30, ..Default::default() }, &NoUi).unwrap();
    let real = std::mem::replace(&mut *a.catalog.lock().unwrap(), Catalog::in_memory().unwrap());
    // the older copy: empty, overwritable, set before the backup
    {
        let mut cat = a.catalog.lock().unwrap();
        cat.import("LTO001L5", &formatted, empty.capacity, empty.remaining, false).unwrap();
        cat.set_policy_at("LTO001L5", loose, past).unwrap();
    }
    let formats = sim.count(0x04);
    let e = a.format("LTO001L5", "again", &NewTape).unwrap_err();
    assert!(matches!(e, Error::Protected { why: Protection::Retained(_), .. }), "{e}");
    assert_eq!(sim.count(0x04), formats, "nothing erased");
    // the catalog's settings changed after the write: they decide
    *a.catalog.lock().unwrap() = real;
    a.catalog.lock().unwrap().set_policy_at("LTO001L5", loose, Time { secs: Time::now().secs + 60, nanos: 0 }).unwrap();
    a.format("LTO001L5", "again", &NewTape).unwrap();

    // both indexes unreadable: refused, nothing erased
    // (a forgotten tape is still protected by what its index says: made
    // overwritable before it was written)
    a.catalog.lock().unwrap().set_policy("LTO002L5", loose).unwrap();
    a.write("LTO002L5", &[(src.join(r"sub\f00.bin"), "kept.bin".into())], &NoUi, &mut |_, _| true).unwrap();
    for p in [0, 1] {
        sim.damage_last_index("LTO002L5", p).unwrap();
    }
    let formats = sim.count(0x04);
    let e = a.format("LTO002L5", "x", &NewTape).unwrap_err();
    assert!(matches!(&e, Error::Refused(m) if m.contains("Forget")), "{e}");
    assert_eq!(sim.count(0x04), formats, "nothing erased");
    // taken out of the catalog: formatted once the person confirms
    a.catalog.lock().unwrap().forget("LTO002L5").unwrap();
    // (the simulated damage would fail the format's own writes there)
    sim.with_cart("LTO002L5", |c| c.damaged.clear()).unwrap();
    a.format("LTO002L5", "fresh", &NewTape).unwrap();
    // a tape written as not overwritable, forgotten: its index still says so
    a.format("LTO003L5", "three", &NewTape).unwrap();
    a.write("LTO003L5", &[(src.join(r"sub\f00.bin"), "kept.bin".into())], &NoUi, &mut |_, _| true).unwrap();
    a.catalog.lock().unwrap().forget("LTO003L5").unwrap();
    let e = a.format("LTO003L5", "x", &NewTape).unwrap_err();
    assert!(matches!(e, Error::Protected { why: Protection::NotOverwritable, .. }), "{e}");
    let _ = fs::remove_dir_all(&src);
}

/// Two tapes whose volumes the catalog has the wrong way round (formatted
/// in the wrong drive before 0.3.5): loading one, the person is asked; no
/// refuses, as before; yes clears both barcodes' listings and records the
/// volume on the tape under its own barcode. The other one, loaded, then
/// records its own.
#[test]
fn swapped_volumes_are_put_right_once_the_person_says_so() {
    struct Swap(bool, Mutex<Vec<(String, OnTape)>>);
    impl Ui for Swap {
        fn missing_tape(&self, _: &str, _: Option<&Tape>, _: bool, _: &Places) -> Answer {
            Answer::Cancel
        }
        fn confirm_start_over(&self, t: &Tape, found: &OnTape) -> bool {
            self.1.lock().unwrap().push((t.barcode.clone(), found.clone()));
            self.0
        }
    }
    let (_sim, a) = small_library();
    let uuid = |b: &str| a.catalog.lock().unwrap().tape(b).unwrap().unwrap().uuid;
    let (ix1, ix2) = (a.import("LTO001L5", &NoUi).unwrap().unwrap(), a.import("LTO002L5", &NoUi).unwrap().unwrap());
    let (one, two) = (ix1.volume_uuid.clone(), ix2.volume_uuid.clone());
    // the catalog has them the wrong way round
    {
        let mut cat = a.catalog.lock().unwrap();
        let tmp = ltfs::Index { volume_uuid: "11111111-2222-3333-4444-555555555555".into(), ..ix1.clone() };
        cat.import("LTO001L5", &tmp, None, None, false).unwrap();
        cat.import("LTO002L5", &ix1, None, None, false).unwrap();
        cat.import("LTO001L5", &ix2, None, None, false).unwrap();
    }
    for no in [&Swap(false, Mutex::default()) as &dyn Ui, &NoUi] {
        let e = a.import("LTO001L5", no).unwrap_err();
        assert!(matches!(&e, Error::OtherVolume { belongs_to: Some(b), .. } if b == "LTO002L5"), "{e}");
        assert_eq!((uuid("LTO001L5"), uuid("LTO002L5")), (two.clone(), one.clone()));
    }
    let yes = Swap(true, Mutex::default());
    a.import("LTO001L5", &yes).unwrap().unwrap();
    assert_eq!(*yes.1.lock().unwrap(), [("LTO001L5".to_owned(), OnTape::Volume { uuid: one.clone(), belongs_to: Some("LTO002L5".into()) })]);
    assert_eq!((uuid("LTO001L5"), uuid("LTO002L5")), (one.clone(), String::new()));
    // LTO002L5: nothing to ask, its own volume is read in
    let quiet = Swap(false, Mutex::default());
    a.import("LTO002L5", &quiet).unwrap().unwrap();
    assert!(quiet.1.lock().unwrap().is_empty());
    assert_eq!(uuid("LTO002L5"), two);
}

/// A full tape of the pool that is overwritable and past its retention is
/// erased and reused, once the person says so; not asked, or kept, it
/// isn't. One still retained isn't offered.
#[test]
fn the_pool_reuses_an_overwritable_tape_after_asking() {
    use lto_catalog::Policy;
    let (sim, a) = small_library();
    // LTO002L5 filled by an earlier backup (LTO001L5 kept out of it)
    a.catalog.lock().unwrap().set_policy("LTO001L5", Policy { appendable: false, ..Policy::default() }).unwrap();
    let old = backup_source("reuse-old", 12, 2 * 1024 * 1024);
    let r = a.backup(&old, r"Backup O\old", &["LTO002L5".into()], BackupOptions::default(), &NoUi).unwrap();
    assert!(r.cancelled && r.tapes.len() == 1, "only LTO002L5, filled: {r:?}");
    let full = a.catalog.lock().unwrap().tape("LTO002L5").unwrap().unwrap();
    assert!(full.files > 0 && full.remaining.unwrap() < 2 * 1024 * 1024, "{full:?}");
    a.catalog.lock().unwrap().set_policy("LTO001L5", Policy::default()).unwrap();
    let src = backup_source("reuse", 7, 2 * 1024 * 1024);

    // not overwritable, or retained: not offered
    for policy in [Policy::default(), Policy { overwritable: true, retention_days: 30, ..Policy::default() }] {
        a.catalog.lock().unwrap().set_policy("LTO002L5", policy).unwrap();
        let ui = PoolUi::new(&sim);
        let r = a.backup(&src, &format!(r"Backup K{}\reuse", policy.retention_days), &["LTO001L5".into()], BackupOptions::default(), &ui).unwrap();
        assert!(r.cancelled && ui.overwritten.lock().unwrap().is_empty(), "{policy:?}: {r:?}");
        assert_eq!(a.catalog.lock().unwrap().tape("LTO002L5").unwrap().unwrap().files, full.files);
        // LTO001L5 starts empty again
        a.catalog.lock().unwrap().set_policy("LTO001L5", Policy { overwritable: true, ..Policy::default() }).unwrap();
        a.format("LTO001L5", "one", &NewTape).unwrap();
    }
    // overwritable, no retention: asked; kept
    a.catalog.lock().unwrap().set_policy("LTO002L5", Policy { overwritable: true, ..Policy::default() }).unwrap();
    let ui = PoolUi { overwrite: Answer::Skip, ..PoolUi::new(&sim) };
    let r = a.backup(&src, r"Backup K\reuse", &["LTO001L5".into()], BackupOptions::default(), &ui).unwrap();
    assert!(r.cancelled);
    assert_eq!(*ui.overwritten.lock().unwrap(), ["LTO002L5"]);
    assert_eq!(a.catalog.lock().unwrap().tape("LTO002L5").unwrap().unwrap().files, full.files, "kept");
    a.format("LTO001L5", "one", &NewTape).unwrap();
    // asked, and erased: the backup goes on there
    let ui = PoolUi::new(&sim);
    let set = r"Backup E\reuse";
    let r = a.backup(&src, set, &["LTO001L5".into()], BackupOptions::default(), &ui).unwrap();
    assert!(!r.cancelled && r.error.is_none(), "{r:?}");
    assert_eq!(r.tapes.iter().map(|t| t.barcode.as_str()).collect::<Vec<_>>(), ["LTO001L5", "LTO002L5"]);
    assert_eq!(*ui.overwritten.lock().unwrap(), ["LTO002L5"]);
    assert!(a.catalog.lock().unwrap().entry("LTO002L5", r"Backup O").unwrap().is_none(), "the old backup is gone");
    assert_eq!(backed_up(&a, &["LTO001L5", "LTO002L5"], set).len(), 7);
    let _ = (fs::remove_dir_all(&src), fs::remove_dir_all(&old));
}

/// Chooses tapes as `choose` says at each question (numbered from 0), and
/// keeps the steps reported.
struct ChooseUi<F: Fn(usize, &NewTapes) -> TapesAnswer> {
    choose: F,
    asked: std::sync::atomic::AtomicUsize,
    steps: Mutex<Vec<String>>,
}

impl<F: Fn(usize, &NewTapes) -> TapesAnswer> ChooseUi<F> {
    fn new(choose: F) -> Self {
        ChooseUi { choose, asked: Default::default(), steps: Default::default() }
    }
}

impl<F: Fn(usize, &NewTapes) -> TapesAnswer> Ui for ChooseUi<F> {
    fn step(&self, step: Step) {
        self.steps.lock().unwrap().push(format!("{step:?}"));
    }
    fn missing_tape(&self, _: &str, _: Option<&Tape>, skip: bool, _: &Places) -> Answer {
        if skip {
            Answer::Skip
        } else {
            Answer::Cancel
        }
    }
    fn new_tapes(&self, ask: &NewTapes) -> TapesAnswer {
        let n = self.asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        assert!(n < 10, "asked without end");
        assert_eq!(self.steps.lock().unwrap().last().map(String::as_str), Some("NewTape"), "the waiting is said before the question");
        (self.choose)(n, ask)
    }
}

/// LTO002L5 takes nothing: once LTO001L5 is full, tapes are asked for.
fn only_one_open(a: &Archive) {
    a.catalog.lock().unwrap().set_policy("LTO002L5", lto_catalog::Policy { appendable: false, ..Default::default() }).unwrap();
}

/// The whole magazine swapped for fresh tapes while the question is open:
/// they show up by themselves, two are chosen with one confirmation, each
/// is formatted when its turn comes, and one not needed isn't touched.
#[test]
fn a_fresh_magazine_is_offered_while_the_question_is_open() {
    let (sim, a) = small_library();
    only_one_open(&a);
    let cap = 24 * 1024 * 1024;
    let ui = ChooseUi::new(|n, ask| {
        assert_eq!(n, 0, "asked once");
        let before = (ask.look)(false).unwrap();
        assert_eq!(fit(&before, "LTO003L5"), Fit::Unformatted, "never read, offered without a rescan");
        for b in ["LTO001L5", "LTO002L5", "LTO003L5", "LTO004L5", "LTO005L5", "LTO006L5"] {
            let _ = sim.remove(b);
        }
        for b in ["FRS001L5", "FRS002L5", "FRS003L5"] {
            sim.put_slot(lto_sim::Cart::new(b, cap)).unwrap();
        }
        let o = offers_with(ask, "FRS003L5");
        assert!(!o.tapes.iter().any(|t| t.tape.barcode == "LTO003L5"), "the old magazine is gone");
        choose(&["frs003l5", "FRS001L5", "FRS002L5"], true)
    });
    let src = backup_source("magazine", 12, 2 * 1024 * 1024);
    let set = r"Backup F\magazine";
    let r = a.backup(&src, set, &["LTO001L5".into()], BackupOptions::default(), &ui).unwrap();
    assert!(!r.cancelled && r.error.is_none(), "{r:?}");
    let order: Vec<&str> = r.tapes.iter().map(|t| t.barcode.as_str()).collect();
    assert_eq!(order, ["LTO001L5", "FRS001L5", "FRS002L5"], "{r:?}");
    assert_eq!(backed_up(&a, &order, set).len(), 12);
    let cat = a.catalog.lock().unwrap();
    assert!(!cat.tape("FRS003L5").unwrap().unwrap().is_ltfs(), "not needed: not formatted");
    assert!(sim.cart("FRS003L5").unwrap().parts.iter().all(|p| p.is_empty()), "not written");
    drop(cat);
    let _ = fs::remove_dir_all(&src);
}

/// Each tape that can't be chosen is listed with the reason, and a choice
/// of it all the same is refused and said at the next question; so is an
/// unformatted one whose formatting wasn't confirmed, and one that isn't
/// there.
#[test]
fn tapes_that_cannot_be_used_are_refused_even_when_chosen() {
    use lto_catalog::{Condition, Policy};
    let sim = SimLibrary::new(&Config { capacity: 24 * 1024 * 1024, ..Config::default() });
    let a = Archive::new(Box::new(sim.clone()), Catalog::in_memory().unwrap(), "test");
    for b in ["LTO001L5", "LTO002L5", "LTO003L5", "LTO004L5", "LTO005L5"] {
        a.format(b, b, &NewTape).unwrap();
    }
    let t = one_file("refused");
    for b in ["OLD001L5", "DUP001L5", "DUP001L5", "BLK001L5", "CLN001L5"] {
        sim.put_slot(lto_sim::Cart::new(b, 24 * 1024 * 1024)).unwrap();
    }
    a.inventory(false).unwrap();
    let set = r"Backup R\refuse";
    {
        // LTO003L5: files that may not be erased, and the backup's folder;
        // OLD001L5: the same, overwritable but still retained
        a.write("LTO003L5", &[(t.clone(), r"Backup R\refuse".into())], &NoUi, &mut |_, _| true).unwrap();
        a.format("OLD001L5", "old", &NewTape).unwrap();
        a.write("OLD001L5", &[(t.clone(), r"Backup R\refuse".into())], &NoUi, &mut |_, _| true).unwrap();
        let cat = a.catalog.lock().unwrap();
        cat.set_policy("OLD001L5", Policy { overwritable: true, retention_days: 30, ..Policy::default() }).unwrap();
        cat.set_policy("LTO002L5", Policy { appendable: false, ..Policy::default() }).unwrap();
        cat.add_condition("LTO004L5", &[Condition::Read]).unwrap();
    }
    sim.with_cart("LTO005L5", |c| c.attrs.insert((0, lto_scsi::tape::attr::MEDIUM_TYPE), (0, vec![0x80]))).unwrap();
    a.import("LTO005L5", &NoUi).unwrap();
    let want = [
        ("DUP001L5", WhyNot::Duplicate),
        ("LTO001L5", WhyNot::Full),
        ("LTO002L5", WhyNot::NotAppendable),
        ("LTO003L5", WhyNot::HasFiles),
        ("LTO004L5", WhyNot::Damaged),
        ("LTO005L5", WhyNot::WriteProtected),
        ("OLD001L5", WhyNot::HasFiles),
    ];
    let ui = ChooseUi::new(|n, ask| match n {
        0 => {
            assert!(ask.refused.is_empty());
            let o = (ask.look)(false).unwrap();
            for (b, why) in want {
                assert_eq!(fit(&o, b), Fit::No(why), "{b}");
            }
            assert_eq!(fit(&o, "BLK001L5"), Fit::Unformatted);
            assert!(!o.tapes.iter().any(|t| t.tape.barcode.starts_with("CLN")), "no cleaning cartridge");
            let mut all: Vec<&str> = want.iter().map(|(b, _)| *b).collect();
            all.extend(["BLK001L5", "NOWHERE1"]);
            choose(&all, false)
        }
        _ => {
            let mut expect: Vec<(String, WhyNot)> = want.iter().map(|(b, w)| (b.to_string(), *w)).collect();
            expect.extend([("BLK001L5".into(), WhyNot::NotConfirmed), ("NOWHERE1".into(), WhyNot::Gone)]);
            expect.sort_by(|a, b| a.0.cmp(&b.0));
            assert_eq!(ask.refused, expect);
            TapesAnswer::Stop
        }
    });
    let src = backup_source("refuse", 6, 2 * 1024 * 1024);
    let r = a.backup(&src, set, &["LTO001L5".into()], BackupOptions::default(), &ui).unwrap();
    assert!(r.cancelled, "{r:?}");
    assert_eq!(r.tapes.iter().map(|t| t.barcode.as_str()).collect::<Vec<_>>(), ["LTO001L5"]);
    assert_eq!(ui.asked.load(std::sync::atomic::Ordering::Relaxed), 2);
    assert!(sim.cart("BLK001L5").unwrap().parts.iter().all(|p| p.is_empty()), "nothing formatted unconfirmed");
    let _ = (fs::remove_dir_all(&src), fs::remove_dir_all(&t));
}

/// Tapes the catalog never read, chosen and confirmed: an empty LTFS one
/// is used as it is; one with files isn't erased nor written, and the next
/// question says so. An overwritable one with room is added to, its files
/// kept.
#[test]
fn an_unknown_tape_with_files_is_never_erased() {
    let (sim, a) = small_library();
    only_one_open(&a);
    let t = one_file("unknown");
    let other = Archive::new(Box::new(sim.clone()), Catalog::in_memory().unwrap(), "test");
    for b in ["LTO003L5", "LTO004L5"] {
        other.format(b, b, &NewTape).unwrap();
    }
    other.write("LTO003L5", &[(t.clone(), "precious".into())], &NoUi, &mut |_, _| true).unwrap();
    other.site().unwrap().unload_all().unwrap();
    drop(other);
    // tapes were moved by another program
    a.inventory(false).unwrap();
    let before = sim.cart("LTO004L5").unwrap().parts;
    let ui = ChooseUi::new(|n, ask| match n {
        0 => {
            let o = (ask.look)(false).unwrap();
            assert_eq!((fit(&o, "LTO003L5"), fit(&o, "LTO004L5")), (Fit::Unformatted, Fit::Unformatted));
            choose(&["LTO003L5", "LTO004L5"], true)
        }
        _ => {
            assert_eq!(ask.refused, [("LTO003L5".to_string(), WhyNot::HasFiles)]);
            let o = (ask.look)(false).unwrap();
            assert_eq!(fit(&o, "LTO003L5"), Fit::No(WhyNot::HasFiles), "known now");
            TapesAnswer::Stop
        }
    });
    let src = backup_source("unknown", 12, 2 * 1024 * 1024);
    let r = a.backup(&src, r"Backup U\unknown", &["LTO001L5".into()], BackupOptions::default(), &ui).unwrap();
    assert!(r.cancelled, "{r:?}");
    assert_eq!(r.tapes.iter().map(|t| t.barcode.as_str()).collect::<Vec<_>>(), ["LTO001L5", "LTO004L5"]);
    let now = sim.cart("LTO004L5").unwrap().parts;
    assert_eq!(now[0][0..2], before[0][0..2], "its label is the one it had: not formatted again");
    let mut g = Got::default();
    a.read(&[r"LTO003L5\precious\f.txt".to_string()], &mut g, &NoUi).unwrap();
    assert_eq!(g.files.len(), 1, "still there");
    assert_eq!(a.catalog.lock().unwrap().tape("LTO003L5").unwrap().unwrap().files, 1, "nothing added");
    let _ = (fs::remove_dir_all(&src), fs::remove_dir_all(&t));
}

/// A tape chosen and taken out before its turn is asked for, and may be
/// skipped; the rescan of the question has the libraries scan.
#[test]
fn a_chosen_tape_taken_out_is_skipped() {
    let (sim, a) = small_library();
    only_one_open(&a);
    let ui = ChooseUi::new(|n, ask| match n {
        0 => {
            let scans = sim.count(0x37);
            let o = (ask.look)(true).unwrap();
            assert!(sim.count(0x37) > scans, "scanned");
            assert_eq!(fit(&o, "LTO003L5"), Fit::Unformatted);
            sim.remove("LTO003L5").unwrap();
            choose(&["LTO003L5"], true)
        }
        _ => {
            assert_eq!(ask.refused, [("LTO003L5".to_string(), WhyNot::Gone)]);
            TapesAnswer::Stop
        }
    });
    let src = backup_source("taken-out", 8, 2 * 1024 * 1024);
    let r = a.backup(&src, r"Backup G\out", &["LTO001L5".into()], BackupOptions::default(), &ui).unwrap();
    assert!(r.cancelled && r.failed_tapes.is_empty(), "{r:?}");
    assert_eq!(ui.asked.load(std::sync::atomic::Ordering::Relaxed), 2);
    let _ = fs::remove_dir_all(&src);
}

/// A WORM tape (its memory's MEDIUM TYPE says 80h) is never written:
/// Format refuses it, and a volume on it is only read, refused before a
/// record is written; the catalog lists it as write-protected.
#[test]
fn worm_tapes_are_refused_before_writing() {
    let (sim, a) = archive();
    let worm = |b: &str| sim.with_cart(b, |c| c.attrs.insert((0, lto_scsi::tape::attr::MEDIUM_TYPE), (0, vec![0x80]))).unwrap();
    // formatted while it was still taken as rewritable, then found WORM
    a.format("LTO001L5", "", &NewTape).unwrap();
    worm("LTO001L5");
    worm("LTO002L5");
    a.reopen_if_idle();
    let writes = sim.count(0x0A);
    let e = a.format("LTO002L5", "", &NewTape).unwrap_err();
    assert!(e.to_string().contains("WORM"), "{e}");
    let e = a.mkdir("LTO001L5", "d", &NoUi).unwrap_err();
    assert!(e.to_string().contains("WORM"), "{e}");
    assert_eq!(sim.count(0x0A), writes, "nothing was written");
    a.import("LTO001L5", &NoUi).unwrap();
    assert!(a.catalog.lock().unwrap().tape("LTO001L5").unwrap().unwrap().write_protected);
}

/// Two cartridges with one barcode in a library's slots: noted, and
/// neither is loaded; once one is taken out, the other is used.
#[test]
fn a_barcode_on_two_cartridges_is_not_used() {
    let (sim, a) = archive();
    a.format("LTO001L5", "", &NewTape).unwrap();
    a.site().unwrap().unload_all().unwrap();
    sim.put_slot(lto_sim::Cart::new("LTO001L5", lto_sim::Config::default().capacity)).unwrap();
    a.reopen_if_idle();
    let site = a.inventory(false).unwrap();
    assert_eq!(site.duplicated("lto001l5").map(|p| p.len()), Some(2));
    assert!(site.all_notes().iter().any(|n| n.contains("LTO001L5")), "{:?}", site.all_notes());
    drop(site);
    let loads = sim.count(0xA5);
    let e = a.mkdir("LTO001L5", "d", &NoUi).unwrap_err();
    assert!(matches!(e, Error::Refused(_)) && e.to_string().contains("more than one cartridge"), "{e}");
    assert_eq!(sim.count(0xA5), loads, "nothing was moved");
    // the blank one taken out
    let blank = sim.take_anywhere("LTO001L5").unwrap();
    let kept = if blank.parts.iter().all(|p| p.is_empty()) { None } else { Some(blank) };
    if let Some(c) = kept {
        // took the formatted one: swap
        sim.take_anywhere("LTO001L5").unwrap();
        sim.put_slot(c).unwrap();
    }
    a.reopen_if_idle();
    a.mkdir("LTO001L5", "d", &NoUi).unwrap();
}

/// What a Ui answers unless it says otherwise: nothing is erased, deleted,
/// forgotten or guessed unasked. A change of a default fails here.
#[test]
fn ui_defaults_fail_closed() {
    struct Bare;
    impl Ui for Bare {
        fn missing_tape(&self, _: &str, _: Option<&Tape>, _: bool, _: &Places) -> Answer {
            Answer::Cancel
        }
    }
    let t = Tape { barcode: "LTO001L5".into(), files: 3, ..Tape::default() };
    let found = OnTape::Volume { uuid: "u".into(), belongs_to: None };
    for ui in [&Bare as &dyn Ui, &NoUi] {
        assert!(!ui.cancelled());
        assert_eq!(ui.missing_tape("LTO001L5", Some(&t), true, &Places::default()), Answer::Cancel);
        assert_eq!(ui.new_tapes(&NewTapes { left: 1, refused: &[], look: &|_| Ok(Offers::default()) }), TapesAnswer::Stop);
        assert_eq!(ui.confirm_overwrite(&t), Answer::Skip);
        assert!(!ui.confirm_format_unidentified("LTO001L5", "Tape0", "blank"));
        assert!(!ui.confirm_start_over(&t, &found));
        assert!(!ui.confirm_delete(1, 1, 0));
        assert!(!ui.confirm_identity("LTO001L5", "Tape0", "LTO001"));
        assert_eq!(ui.tape_failed("LTO001L5", "error", 1), Answer::Cancel);
    }
}

/// Unformatted tapes ticked when the backup starts: refused unless the
/// person confirmed formatting them; then each is formatted when its turn
/// comes, one that holds files is left alone and said, and one not needed
/// isn't touched.
#[test]
fn unformatted_tapes_can_be_ticked_at_the_start() {
    let (sim, a) = small_library();
    only_one_open(&a);
    let t = one_file("start-unknown");
    let other = Archive::new(Box::new(sim.clone()), Catalog::in_memory().unwrap(), "test");
    other.format("LTO003L5", "theirs", &NewTape).unwrap();
    other.write("LTO003L5", &[(t.clone(), "precious".into())], &NoUi, &mut |_, _| true).unwrap();
    other.site().unwrap().unload_all().unwrap();
    drop(other);
    a.inventory(false).unwrap();
    let can: Vec<String> = a.unformatted().unwrap().into_iter().map(|t| t.barcode).collect();
    assert!(["LTO003L5", "LTO004L5", "LTO005L5"].iter().all(|b| can.iter().any(|c| c == b)), "{can:?}");
    assert!(!can.iter().any(|b| b == "LTO001L5" || b.starts_with("CLN")), "{can:?}");

    let src = backup_source("start", 8, 2 * 1024 * 1024);
    let ticked: Vec<String> = ["LTO005L5", "LTO004L5", "LTO003L5", "LTO001L5"].map(String::from).to_vec();
    let untouched = sim.cart("LTO004L5").unwrap().parts;
    let e = a.backup(&src, r"Backup S\no", &ticked, BackupOptions::default(), &NoUi).unwrap_err();
    assert!(matches!(e, Error::NotLtfs(_)), "{e}");
    assert!(sim.cart("LTO004L5").unwrap().parts == untouched);
    assert_eq!(a.catalog.lock().unwrap().tape("LTO001L5").unwrap().unwrap().files, 0, "nothing written");

    let spare = sim.cart("LTO005L5").unwrap().parts;
    let format = BackupOptions { format: true, ..Default::default() };
    let r = a.backup(&src, r"Backup S\start", &ticked, format, &NoUi).unwrap();
    assert!(!r.cancelled && r.error.is_none(), "{r:?}");
    assert_eq!(r.tapes.iter().map(|t| t.barcode.as_str()).collect::<Vec<_>>(), ["LTO001L5", "LTO004L5"]);
    assert_eq!(r.not_used, [("LTO003L5".to_string(), WhyNot::HasFiles)]);
    assert_eq!(backed_up(&a, &["LTO001L5", "LTO004L5"], r"Backup S\start").len(), 8);
    assert!(sim.cart("LTO005L5").unwrap().parts == spare, "not needed: not touched");
    let mut g = Got::default();
    a.read(&[r"LTO003L5\precious\f.txt".to_string()], &mut g, &NoUi).unwrap();
    assert_eq!(g.files.len(), 1, "still there");

    // confirmed, but it can't be written, or isn't there: refused at once
    a.catalog.lock().unwrap().add_condition("LTO005L5", &[lto_catalog::Condition::Alert(4)]).unwrap();
    for b in ["LTO005L5", "NONE01L5"] {
        let e = a.backup(&src, r"Backup S\bad", &[b.to_string()], format, &NoUi).unwrap_err();
        assert!(matches!(e, Error::Refused(_)), "{b}: {e}");
    }
    let _ = (fs::remove_dir_all(&src), fs::remove_dir_all(&t));
}

/// A magazine changed for blank tapes while old tapes were in the drives,
/// so every slot is full: the backup puts the old tape into the mail slot
/// and goes on over all the blank ones. With the mail slot full too it
/// stops and says so; the tapes ticked aren't taken for failed.
#[test]
fn a_full_magazine_of_blank_tapes_is_used() {
    for mail_full in [false, true] {
        let blank = ["NEW001L5", "NEW002L5", "NEW003L5"];
        let sim = SimLibrary::new(&Config { slots: 3, tapes: vec!["OLD001L5".into(), "OLD002L5".into()], capacity: 24 * 1024 * 1024, ..Config::default() });
        let a = Archive::new(Box::new(sim.clone()), Catalog::in_memory().unwrap(), "test");
        for b in ["OLD001L5", "OLD002L5"] {
            a.format(b, b, &NewTape).unwrap();
            a.catalog.lock().unwrap().set_policy(b, lto_catalog::Policy { appendable: false, ..Default::default() }).unwrap();
        }
        for b in blank {
            assert!(sim.put_slot(lto_sim::Cart::new(b, 24 * 1024 * 1024)).is_ok());
        }
        if mail_full {
            assert!(sim.insert(lto_sim::Cart::new("MAIL01L5", 24 * 1024 * 1024)).is_ok());
        }
        a.inventory(false).unwrap();
        let src = backup_source("full-magazine", 12, 2 * 1024 * 1024);
        let ticked = blank.map(String::from);
        let r = a.backup(&src, r"Backup M\magazine", &ticked, BackupOptions { format: true, ..Default::default() }, &NoUi).unwrap();
        assert!(r.failed_tapes.is_empty() && r.not_used.is_empty(), "{r:?}");
        if mail_full {
            assert!(r.error.as_deref().is_some_and(|e| e.contains("OLD001L5") && e.contains("mail slot")), "{r:?}");
            assert!(r.tapes.is_empty());
        } else {
            assert!(!r.cancelled && r.error.is_none(), "{r:?}");
            assert_eq!(r.tapes.iter().map(|t| t.barcode.as_str()).collect::<Vec<_>>(), blank);
            assert_eq!(backed_up(&a, &blank, r"Backup M\magazine").len(), 12);
            assert_eq!(a.catalog.lock().unwrap().tape("OLD001L5").unwrap().unwrap().location, "mail slot");
        }
        let _ = fs::remove_dir_all(&src);
    }
}
