//! The plugin on a simulated library, called as the program calls it.

use std::sync::atomic::AtomicUsize;

use lto_sim::{Config, SimLibrary};
use sal_plugin_api::mount_root;

use super::*;

/// Held by the tests that set `LTOCATALOG_SIM`, which the process shares.
static SIM_ENV: Mutex<()> = Mutex::new(());

/// Held by the tests that save the Library settings (which open or close
/// the process's log) and the one that reads that log.
static MAIN_LOG: Mutex<()> = Mutex::new(());

fn main_log() -> std::sync::MutexGuard<'static, ()> {
    MAIN_LOG.lock().unwrap_or_else(|e| e.into_inner())
}

fn plugin(asker: Option<Asker>) -> (SimLibrary, LtoCatalog, PathBuf) {
    let sim = SimLibrary::new(&Config::default());
    let archive = Archive::new(Box::new(sim.clone()), Catalog::in_memory().unwrap(), "test");
    archive.set_read_ahead(Settings::default().read_ahead_mb() << 20);
    static N: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!("ltocatalog-plugin-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    fs::create_dir_all(&dir).unwrap();
    let mut p = LtoCatalog::with(dir.clone(), Settings::default(), archive, asker);
    // the tapes formatted are new ones, put in by the person
    p.format_answer = Some(true);
    (sim, p, dir)
}

fn root() -> PathBuf {
    mount_root(SCHEME, AUTHORITY)
}

fn names(ix: &Index) -> Vec<String> {
    let mut n: Vec<String> = ix.items.iter().map(|i| i.path.clone()).collect();
    n.sort();
    n
}

#[test]
fn browse_copy_in_and_out() {
    let (_sim, p, dir) = plugin(None);
    let r = root();
    assert!(matches!(p.run("open", &Values::new()).unwrap(), Reply::Mount(_)));
    // the library's tapes appear after an inventory, not yet imported
    assert!(matches!(p.run("inventory", &Values::new()).unwrap(), Reply::Message(m) if m.contains("LTO001L5")));
    assert_eq!(names(&p.list(&r, "").unwrap()), ["By job", "By tape"]);
    assert_eq!(p.list(&r, "By tape").unwrap().items.len(), 6);
    let e = p.list(&r, "LTO001L5").unwrap_err();
    assert!(e.to_string().contains("not in the catalog"), "{e}");

    // format through the form: a wrong confirmation does nothing
    let mut v = Values::new();
    v.insert("barcode".into(), "lto001l5".into());
    v.insert("name".into(), "Archiv".into());
    v.insert("confirm".into(), "LTO002L5".into());
    assert!(matches!(p.run("format_do", &v).unwrap(), Reply::Message(m) if m.contains("Nothing was done")));
    v.insert("confirm".into(), "LTO001L5".into());
    p.run("format_do", &v).unwrap();
    assert!(p.list(&r, "LTO001L5").unwrap().items.is_empty());

    // copy in: a folder with an awkward name, and a file
    let src = dir.join("src");
    fs::create_dir_all(src.join("fotky")).unwrap();
    fs::write(src.join("fotky\\léto 🦎.jpg"), vec![5u8; 600_000]).unwrap();
    fs::write(src.join("a.txt"), b"alpha").unwrap();
    let mut last = (0, 0);
    p.add(&r, &[(src.join("fotky"), "LTO001L5\\fotky".into()), (src.join("a.txt"), "LTO001L5\\a.txt".into())], &mut |d, t| {
        last = (d, t);
        true
    })
    .unwrap();
    assert_eq!(last, (600_005, 600_005));
    assert_eq!(names(&p.list(&r, "LTO001L5").unwrap()), ["LTO001L5\\a.txt", "LTO001L5\\fotky"]);
    let photos = p.list(&r, "LTO001L5\\fotky").unwrap();
    assert_eq!(photos.items[0].size, 600_000);
    // a file next to the tapes is refused
    assert!(p.add(&r, &[(src.join("a.txt"), "a.txt".into())], &mut |_, _| true).is_err());

    // copy out, with progress
    let out = dir.join("out");
    fs::create_dir_all(&out).unwrap();
    let mut last = (0, 0);
    p.extract(&r, &["LTO001L5\\fotky".into(), "LTO001L5\\a.txt".into()], &out, &mut |d, t| {
        last = (d, t);
        true
    })
    .unwrap();
    assert_eq!(fs::read(out.join("LTO001L5\\fotky\\léto 🦎.jpg")).unwrap(), vec![5u8; 600_000]);
    assert_eq!(fs::read(out.join("LTO001L5\\a.txt")).unwrap(), b"alpha");
    assert_eq!(last, (600_005, 600_005));
    // cancelled
    let e = p.extract(&r, &["LTO001L5\\fotky".into()], &dir.join("out2"), &mut |_, _| false).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::Interrupted);

    // dragged out: the program's sink gets the files
    struct Got(Vec<(String, u64, usize)>);
    impl Sink for Got {
        fn begin(&mut self, inner: &str, size: u64) -> bool {
            self.0.push((inner.into(), size, 0));
            true
        }
        fn write(&mut self, data: &[u8]) -> bool {
            self.0.last_mut().unwrap().2 += data.len();
            true
        }
    }
    let mut got = Got(Vec::new());
    p.stream(&r, &["LTO001L5".into()], &mut got).unwrap();
    got.0.sort();
    assert_eq!(got.0, vec![("LTO001L5\\a.txt".to_string(), 5, 5), ("LTO001L5\\fotky\\léto 🦎.jpg".to_string(), 600_000, 600_000)]);

    // folders, renames, deletes
    p.mkdir(&r, "LTO001L5\\new", &mut |_, _| true).unwrap();
    p.rename(&r, "LTO001L5\\a.txt", "LTO001L5\\new\\b.txt", &mut |_, _| true).unwrap();
    assert_eq!(names(&p.list(&r, "LTO001L5\\new").unwrap()), ["LTO001L5\\new\\b.txt"]);
    p.delete(&r, &["LTO001L5\\fotky".into()], &mut |_, _| true).unwrap();
    assert_eq!(names(&p.list(&r, "LTO001L5").unwrap()), ["LTO001L5\\new"]);
    assert!(p.mkdir(&r, "NEWTAPE", &mut |_, _| true).is_err());
    assert!(p.delete(&r, &["LTO001L5".into()], &mut |_, _| true).is_err());
    assert!(p.rename(&r, "LTO001L5\\new", "LTO002L5\\new", &mut |_, _| true).is_err());
    assert!(p.status().contains("1 tapes"));
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn names_windows_forbids() {
    let (_sim, p, dir) = plugin(None);
    let r = root();
    let mut v = Values::new();
    v.insert("barcode".into(), "LTO002L5".into());
    v.insert("confirm".into(), "LTO002L5".into());
    p.run("format_do", &v).unwrap();
    // another program wrote a name with a colon and a question mark
    {
        let a = p.archive();
        let site = a.site().unwrap();
        let mut l = site.acquire("LTO002L5", &|_| None, &|| false).unwrap();
        let mut vol = ltfs::Volume::mount(l.drive(), "LTO002L5", "other").unwrap();
        vol.index.make_dirs("12:00 why?", Time::now()).unwrap();
        vol.commit().unwrap();
        let ix = vol.index.clone();
        drop(vol);
        a.catalog.lock().unwrap().import("LTO002L5", &ix, None, None, false).unwrap();
    }
    let items = p.list(&r, "LTO002L5").unwrap().items;
    let shown = &items[0].path;
    assert!(!shown.contains(':') && !shown.contains('?'), "{shown}");
    // and it can be used by that name
    p.mkdir(&r, &format!("{shown}\\inside"), &mut |_, _| true).unwrap();
    assert_eq!(p.list(&r, shown).unwrap().items.len(), 1);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_missing_tape_is_asked_for() {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let a2 = asked.clone();
    let (sim, p, dir) = plugin(Some(Box::new(move |b: &str, skip, _: &Places| {
        a2.lock().unwrap().push((b.to_owned(), skip));
        Answer::Cancel
    })));
    let r = root();
    let mut v = Values::new();
    v.insert("barcode".into(), "LTO003L5".into());
    v.insert("confirm".into(), "LTO003L5".into());
    p.run("format_do", &v).unwrap();
    p.mkdir(&r, "LTO003L5\\d", &mut |_, _| true).unwrap();
    p.run("unload", &Values::new()).unwrap();
    sim.remove("LTO003L5").unwrap();
    // still browsable without the tape
    assert_eq!(p.list(&r, "LTO003L5").unwrap().items.len(), 1);
    let e = p.extract(&r, &["LTO003L5\\d".into()], &dir, &mut |_, _| true).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::Interrupted);
    assert_eq!(*asked.lock().unwrap(), vec![("LTO003L5".to_string(), true)]);
    let e = p.mkdir(&r, "LTO003L5\\e", &mut |_, _| true).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::Interrupted);
    assert_eq!(asked.lock().unwrap()[1], ("LTO003L5".to_string(), false));
    let Reply::Message(m) = p.run("status", &Values::new()).unwrap() else { panic!() };
    assert!(m.contains("LTO003L5") && m.contains("in no library or drive"), "{m}");
    fs::remove_dir_all(&dir).unwrap();
}

/// Started through the C interface, as the program starts it, with the
/// simulated library and a catalog of its own.
#[test]
fn starts_through_the_program() {
    use sal_plugin_api::abi::{Bytes, HostApi, Str, StrOut, WindowFns, VERSION};
    use std::ffi::c_void;
    unsafe extern "C" fn translate(_: *mut c_void, msg: Str, out: *const StrOut) {
        (*out).send(msg.get());
    }
    unsafe extern "C" fn open_window(_: *mut c_void, _: *mut c_void, _: *const WindowFns, _: Bytes) -> bool {
        false
    }
    unsafe extern "C" fn repaint(_: *mut c_void, _: u64) {}
    static HOST: HostApi = HostApi { version: VERSION, ctx: std::ptr::null_mut(), translate, open_window, repaint };
    let dir = std::env::temp_dir().join(format!("ltocatalog-start-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    Settings { catalog: dir.join("cat.sqlite").display().to_string(), log: "off".into(), ..Settings::default() }.save(&dir.join("settings")).unwrap();
    let _log = main_log();
    let _env = SIM_ENV.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: the tests that read the variable hold SIM_ENV
    unsafe { std::env::set_var("LTOCATALOG_SIM", dir.join("sim.bin")) };
    let desc = unsafe { &*rustysalamander_plugin() };
    let p = unsafe { sal_plugin_api::host::start(desc, &HOST, &dir) }.unwrap();
    assert_eq!(p.id(), "ltocatalog");
    assert_eq!(p.commands().len(), 14);
    p.run("inventory", &Values::new()).unwrap();
    assert_eq!(p.list(&root(), "By tape").unwrap().items.len(), 6);
    assert!(dir.join("cat.sqlite").exists() && dir.join("sim.bin").exists());
    drop(p);
    unsafe { std::env::remove_var("LTOCATALOG_SIM") };
    let _ = fs::remove_dir_all(&dir);
}

/// Every text the code translates is in `lang/en.toml`, and nothing else;
/// `cs.toml` translates every one of them.
#[test]
fn language_files_match_the_code() {
    // each source up to its tests
    let code: Vec<&str> = [include_str!("lib.rs"), include_str!("ask.rs"), include_str!("report.rs"), include_str!("backupwin.rs"), include_str!("tapeswin.rs")]
        .iter()
        .map(|f| f.split("#[cfg(test)]").next().unwrap())
        .collect();
    let code = code.join("\n");
    // a text rustfmt put on the line after its call: as on the same line
    let mut joined = String::with_capacity(code.len());
    let mut chars = code.chars().peekable();
    while let Some(c) = chars.next() {
        joined.push(c);
        if c == '(' {
            let mut space = String::new();
            while let Some(w) = chars.next_if(|w| w.is_whitespace()) {
                space.push(w);
            }
            if chars.peek() != Some(&'"') {
                joined.push_str(&space);
            }
        }
    }
    let code = joined.as_str();
    let mut used = std::collections::BTreeSet::new();
    for marker in ["tr(\"", "trf(\"", "n_(\""] {
        let mut rest = code;
        while let Some(at) = rest.find(marker) {
            let s = &rest[at + marker.len()..];
            let mut out = String::new();
            let mut chars = s.chars();
            while let Some(c) = chars.next() {
                match c {
                    '\\' => match chars.next() {
                        Some('n') => out.push('\n'),
                        Some(o) => out.push(o),
                        None => {}
                    },
                    '"' => break,
                    c => out.push(c),
                }
            }
            // a marker inside another identifier (`ptr("`) isn't one
            let before = rest[..at].chars().last();
            if !before.is_some_and(|c| c.is_alphanumeric() || c == '_') {
                used.insert(out);
            }
            // past the first character (which can be wider than a byte: …)
            rest = &s[s.chars().next().map_or(0, char::len_utf8)..];
        }
    }
    let keys = |text: &str| -> std::collections::BTreeSet<String> {
        let strings = text.split("[strings]").nth(1).unwrap_or("");
        strings
            .lines()
            .filter(|l| l.starts_with('"'))
            .map(|l| {
                let mut out = String::new();
                let mut chars = l[1..].chars();
                while let Some(c) = chars.next() {
                    match c {
                        '\\' => match chars.next() {
                            Some('n') => out.push('\n'),
                            Some(o) => out.push(o),
                            None => {}
                        },
                        '"' => break,
                        c => out.push(c),
                    }
                }
                out
            })
            .collect()
    };
    let en = keys(include_str!("../lang/en.toml"));
    let cs = keys(include_str!("../lang/cs.toml"));
    let missing: Vec<_> = used.difference(&en).collect();
    let unused: Vec<_> = en.difference(&used).collect();
    assert!(missing.is_empty() && unused.is_empty(), "missing in en.toml: {missing:#?}\nnot used: {unused:#?}");
    let untranslated: Vec<_> = en.difference(&cs).collect();
    assert!(untranslated.is_empty(), "missing in cs.toml: {untranslated:#?}");
}

/// The question for a missing tape names the places it can go, and what
/// the standalone drives hold.
#[test]
fn the_question_says_where_to_put_the_tape() {
    let one_lib = Places { libraries: vec!["3573-TL".into()], ..Places::default() };
    assert!(ask_text("X", &one_lib).0.contains("mail slot"));
    let one_drive = Places { drives: vec![(r"\\.\Tape2".into(), Holds::Tape("Y".into()))], ..Places::default() };
    let (t, d) = ask_text("X", &one_drive);
    assert!(t.contains(r"Insert it into drive \\.\Tape2"), "{t}");
    assert_eq!(d, vec![r"Drive \\.\Tape2 holds tape Y.".to_string()]);
    let both = Places { libraries: vec!["A 1".into(), "A 2".into()], drives: vec![("d".into(), Holds::Unknown)], ejected: Some(("d".into(), Holds::Tape("Z".into()))) };
    let (t, d) = ask_text("X", &both);
    assert!(t.contains("A 1, A 2") && t.contains("drive d"), "{t}");
    assert!(d[0].contains("Z was ejected") && d[1].contains("can't be identified"), "{d:?}");
}

/// Only a standalone drive: the status says so, a new tape in it is
/// formatted through the form and ejected by Eject.
#[test]
fn standalone_drive_in_the_plugin() {
    let drive = SimLibrary::new(&Config::standalone(11));
    let archive = Archive::new(Box::new(drive.clone()), Catalog::in_memory().unwrap(), "test");
    let dir = std::env::temp_dir().join(format!("ltocatalog-plugin-sd-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let mut p = LtoCatalog::with(dir.clone(), Settings::default(), archive, None);
    p.format_answer = Some(true);
    drive.insert_drive(0, lto_sim::Cart::new("SD0001L5", Config::default().capacity)).unwrap();
    let mut v = Values::new();
    v.insert("barcode".into(), "SD0001L5".into());
    v.insert("confirm".into(), "SD0001L5".into());
    p.run("format_do", &v).unwrap();
    let Reply::Message(m) = p.run("status", &Values::new()).unwrap() else { panic!() };
    assert!(m.contains("Standalone drive sim11:tape0") && m.contains("SD0001L5") && m.contains("No tape library was found"), "{m}");
    let Reply::Message(m) = p.run("eject_do", &v).unwrap() else { panic!() };
    assert!(m.contains("came out of drive sim11:tape0"), "{m}");
    assert!(drive.take_drive(0).is_some());
    let Reply::Message(m) = p.run("inventory", &Values::new()).unwrap() else { panic!() };
    assert!(m.contains(": 0."), "{m}");
    fs::remove_dir_all(&dir).unwrap();
}

/// Hostile text in every form of the plugin: a message (or the error the
/// program shows), never a panic; a barcode that can't be one, a volume
/// name with control characters and a catalog that is a device are refused.
#[test]
fn hostile_input_in_every_form() {
    let _log = main_log();
    // Save opens the devices again, as LTOCATALOG_SIM says
    let _env = SIM_ENV.lock().unwrap_or_else(|e| e.into_inner());
    let (_sim, p, dir) = plugin(None);
    // SAFETY: the tests that read the variable hold SIM_ENV
    unsafe { std::env::set_var("LTOCATALOG_SIM", dir.join("sim.bin")) };
    let v = |pairs: &[(&str, &str)]| -> Values { pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect() };
    for s in sal_core::hostile::inputs() {
        let s = s.as_str();
        for (cmd, values) in [
            ("format_do", v(&[("barcode", s), ("confirm", s), ("name", "x")])),
            ("format_do", v(&[("barcode", "LTO001L5"), ("confirm", "LTO002L5"), ("name", s)])),
            ("eject_do", v(&[("barcode", s)])),
            ("note_do", v(&[("barcode", s), ("note", "x")])),
            ("note_do", v(&[("barcode", "LTO006L5"), ("note", s)])),
            ("forget_do", v(&[("barcode", s), ("confirm", "X")])),
            ("import_do", v(&[("which", "list"), ("barcodes", s)])),
            ("settings_do", v(&[("changer", ""), ("drives", ""), ("catalog", s)])),
            ("note", v(&[("selected", s)])),
            ("eject", v(&[("selected", s)])),
            ("format", v(&[("selected", s)])),
            // LTO001L5 isn't formatted here: refused before a real folder named by `s` would be read
            ("backup_do", v(&[("folder", s), ("what", s), ("clear", s), ("tape:LTO001L5", "1")])),
            ("backup", v(&[("selected", s), ("other", s)])),
        ] {
            let _ = p.run(cmd, &values);
        }
        let bad = s.trim().to_uppercase();
        if !bad.is_empty() && !barcode_ok(&bad) {
            let e = p.run("eject_do", &v(&[("barcode", s)])).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{s:?}");
            assert!(e.to_string().contains("isn't a barcode"), "{e}");
        }
    }
    // a device is never the catalog
    for device in [r"\\.\PhysicalDrive0", r"\\.\C:", "NUL", r"C:\x\con.sqlite"] {
        let e = p.run("settings_do", &v(&[("catalog", device)])).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{device}: {e}");
    }
    // a volume name with a line break would make the index invalid XML
    let e = p.run("format_do", &v(&[("barcode", "LTO005L5"), ("confirm", "LTO005L5"), ("name", "a\nb")])).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
    // the catalog is still whole and usable
    assert!(matches!(p.run("inventory", &Values::new()).unwrap(), Reply::Message(_)));
    drop(p);
    unsafe { std::env::remove_var("LTOCATALOG_SIM") };
    let _ = fs::remove_dir_all(&dir);
}

/// A long command says what it does (the program's status bar asks with
/// the empty root) and Cancel stops it between tapes.
#[test]
fn a_command_reports_its_steps_and_cancels() {
    static RELEASE: AtomicBool = AtomicBool::new(false);
    let (_sim, p, dir) = plugin(Some(Box::new(|_: &str, _, _: &Places| {
        // the missing tape's question waits until the test has looked
        while !RELEASE.load(Ordering::Relaxed) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        Answer::Skip
    })));
    let p = Arc::new(p);
    assert!(!p.activity(Path::new("")).running, "nothing runs yet");
    let p2 = p.clone();
    let job = std::thread::spawn(move || {
        let v: Values = [("which".to_string(), "list".to_string()), ("barcodes".to_string(), "MISS01L5 LTO001L5 LTO002L5".to_string())].into();
        p2.run("import_do", &v)
    });
    let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let seen = loop {
        let a = p.activity(Path::new(""));
        // "tape 1 of 3" comes first, then the step on it
        if a.running && a.text.contains("MISS01L5") && a.text.contains("getting it into a drive") {
            break a.text;
        }
        assert!(std::time::Instant::now() < until, "no step shown: {a:?}");
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    assert!(seen.contains("getting it into a drive"), "{seen}");
    // meanwhile the catalog opens and is searched; the job's step and its
    // Cancel stay the job's
    assert_eq!(p.alongside(), ["open", "search", "search_do"]);
    assert!(matches!(p.run("open", &Values::new()).unwrap(), Reply::Mount(_)));
    assert!(!p.list(&root(), "By tape").unwrap().items.is_empty(), "the tapes are listed");
    assert!(matches!(p.run("search", &Values::new()).unwrap(), Reply::Form(f) if f.command == "search_do"));
    assert!(matches!(p.run("search_do", &vals(&[("text", "nowhere")])).unwrap(), Reply::Message(_)));
    let a = p.activity(Path::new(""));
    assert!(a.running && a.text == seen, "{a:?}");
    p.stop(Path::new(""));
    assert!(p.activity(Path::new("")).text.contains("cancelling"));
    RELEASE.store(true, Ordering::Relaxed);
    let Reply::Message(m) = job.join().unwrap().unwrap() else { panic!("no message") };
    assert!(m.contains("Cancelled: 2 tapes weren't imported."), "{m}");
    assert!(!p.activity(Path::new("")).running, "done");
    drop(p);
    let _ = fs::remove_dir_all(&dir);
}

/// Values from pairs.
fn vals(pairs: &[(&str, &str)]) -> Values {
    pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

/// The catalog is searched by a part of a name or a mask; the results open
/// in the program's results window, and a file found is copied out of them.
#[test]
fn search_the_catalog_and_copy_from_the_results() {
    let (_sim, p, dir) = plugin(None);
    let r = root();
    p.run("format_do", &vals(&[("barcode", "LTO001L5"), ("confirm", "LTO001L5")])).unwrap();
    let src = dir.join("src");
    fs::create_dir_all(src.join("filmy")).unwrap();
    fs::write(src.join("filmy").join("Arabesky 1080p.mkv"), vec![3u8; 300_000]).unwrap();
    fs::write(src.join("filmy").join("arabesky.srt"), b"titulky").unwrap();
    p.add(&r, &[(src.join("filmy"), "LTO001L5\\filmy".into())], &mut |_, _| true).unwrap();

    // the form, and a mistake: nothing typed
    assert!(matches!(p.run("search", &Values::new()).unwrap(), Reply::Form(f) if f.command == "search_do"));
    assert_eq!(p.run("search_do", &vals(&[("text", "  ")])).unwrap_err().kind(), io::ErrorKind::InvalidInput);
    assert!(matches!(p.run("search_do", &vals(&[("text", "nowhere")])).unwrap(), Reply::Message(m) if m.contains("Nothing in the catalog")));

    // by a part of the name, any case
    let Reply::Results(res) = p.run("search_do", &vals(&[("text", "ARABESK")])).unwrap() else { panic!("no results") };
    assert!(res.title.contains("2 found"), "{}", res.title);
    let found = res.mount.root();
    let ix = p.list(&found, "").unwrap();
    assert!(ix.complete);
    let mut paths: Vec<&str> = ix.items.iter().map(|i| i.path.as_str()).collect();
    paths.sort();
    assert_eq!(paths, ["LTO001L5\\filmy\\Arabesky 1080p.mkv", "LTO001L5\\filmy\\arabesky.srt"]);
    // results can only be read
    assert!(!p.can_write(&found));
    // a file found, copied out (the library loads its tape)
    let out = dir.join("out");
    fs::create_dir_all(&out).unwrap();
    p.extract(&found, &["LTO001L5\\filmy\\arabesky.srt".into()], &out, &mut |_, _| true).unwrap();
    assert_eq!(fs::read(out.join("LTO001L5").join("filmy").join("arabesky.srt")).unwrap(), b"titulky");

    // by a mask, on one tape
    let Reply::Results(res) = p.run("search_do", &vals(&[("text", "*.mkv"), ("match", "mask"), ("tape", "lto001l5")])).unwrap() else { panic!() };
    assert_eq!(p.list(&res.mount.root(), "").unwrap().items.len(), 1);
    // closed: forgotten
    p.close(&res.mount.root());
    assert!(p.list(&res.mount.root(), "").is_err());
    drop(p);
    let _ = fs::remove_dir_all(&dir);
}

/// Inventory reads what the libraries last read; Rescan has them scan
/// every slot and waits while they are busy scanning before reading the
/// inventory. INITIALIZE ELEMENT STATUS WITH RANGE goes first (SMC's 37h,
/// then IBM's E7h), as a TS3100 answers plain INITIALIZE ELEMENT STATUS
/// (07h) from what it last read; one the library doesn't know, or answered
/// at once (the simulator always does), is followed by the next.
#[test]
fn rescan_has_the_library_scan_its_slots() {
    use lto_scsi::sense::{key, Sense};
    let (sim, p, _dir) = plugin(None);
    let Reply::Message(m) = p.run("inventory", &Values::new()).unwrap() else { panic!() };
    assert_eq!(sim.count(0x07) + sim.count(0x37) + sim.count(0xE7), 0, "Inventory doesn't scan");
    assert!(m.contains("Rescan"), "{m}");
    // the library answers at once, then is becoming ready while it scans
    let ready_before = sim.count(0x00);
    sim.state.lock().unwrap().fail_next = Some((0x00, Sense::new(key::NOT_READY, 0x04, 0x01)));
    let Reply::Message(m) = p.run("rescan", &Values::new()).unwrap() else { panic!() };
    assert_eq!(sim.count(0x37), 1, "Rescan has the library scan, every element");
    assert_eq!(sim.count(0xE7), 1, "an IBM library's own command, after an answer at once");
    assert_eq!(sim.count(0x07), 1, "the plain one last");
    assert!(sim.count(0x00) >= ready_before + 2, "waited for the scan");
    assert!(m.contains("Tapes in the libraries and drives") && !m.contains("As the libraries last read"), "{m}");
    // answered at once every way: the person is told the library didn't scan
    assert!(m.contains("without scanning its slots"), "{m}");
    // a library that knows only the plain command: it still rescans
    sim.state.lock().unwrap().fail_next = Some((0x37, Sense::new(key::ILLEGAL_REQUEST, 0x20, 0x00)));
    p.run("rescan", &Values::new()).unwrap();
    assert_eq!((sim.count(0x37), sim.count(0xE7), sim.count(0x07)), (2, 2, 2));
}

/// Several tapes formatted in one job: the form lists the tapes in the
/// library (those selected ticked); ERASE confirms.
#[test]
fn format_several_tapes_at_once() {
    let (_sim, p, dir) = plugin(None);
    let r = root();
    p.run("inventory", &Values::new()).unwrap();
    // LTO002L5 selected in the panel: ticked in the form
    let selected = sal_plugin_api::ui::encode(&[sal_plugin_api::ui::path_value(&r.join("LTO002L5"))]);
    let Reply::Form(f) = p.run("format", &vals(&[("selected", &selected)])).unwrap() else { panic!("no form") };
    let ticks: Vec<(&str, &str)> = f.fields.iter().filter(|f| f.id.starts_with("tape:")).map(|f| (f.id.as_str(), f.value.as_str())).collect();
    assert_eq!(ticks.len(), 6, "every tape in the library: {ticks:?}");
    assert_eq!(ticks.iter().filter(|(_, v)| !v.is_empty()).map(|(id, _)| *id).collect::<Vec<_>>(), ["tape:LTO002L5"]);
    assert!(f.fields.iter().any(|f| f.label.contains("LTO003L5") && f.label.contains("slot")), "where each tape is");

    // not confirmed: nothing happens
    let two = [("tape:LTO002L5", "1"), ("tape:LTO003L5", "1"), ("confirm", "LTO002L5")];
    assert!(matches!(p.run("format_do", &vals(&two)).unwrap(), Reply::Message(m) if m.contains("Nothing was done")));
    // ERASE: both formatted in one job
    let two = [("tape:LTO002L5", "1"), ("tape:LTO003L5", "1"), ("confirm", "erase"), ("name", "zálohy")];
    let Reply::Message(m) = p.run("format_do", &vals(&two)).unwrap() else { panic!() };
    assert_eq!(m.lines().count(), 2, "{m}");
    assert!(m.contains("LTO002L5: an empty LTFS volume") && m.contains("LTO003L5: an empty LTFS volume"), "{m}");
    assert!(p.list(&r, "LTO002L5").unwrap().items.is_empty() && p.list(&r, "LTO003L5").unwrap().items.is_empty());
    // the name given, on each
    assert_eq!(p.archive().catalog.lock().unwrap().tape("LTO003L5").unwrap().unwrap().name, "zálohy");
    // no name: each tape's barcode
    p.run("format_do", &vals(&[("tape:LTO004L5", "1"), ("confirm", "ERASE")])).unwrap();
    assert_eq!(p.archive().catalog.lock().unwrap().tape("LTO004L5").unwrap().unwrap().name, "LTO004L5");
    // the context menu on tapes: what is done to a tape, all run by the plugin
    let items: Vec<String> = p.item_commands().unwrap().into_iter().map(|c| c.id).collect();
    assert_eq!(items, ["search", "import", "format", "verify", "eject", "note", "forget"]);
    assert!(items.iter().all(|id| p.commands().iter().any(|c| &c.id == id)));
    // a barcode that can't be one, ticked by a crafted form
    assert_eq!(p.run("format_do", &vals(&[("tape:A\\B", "1"), ("confirm", "ERASE")])).unwrap_err().kind(), io::ErrorKind::InvalidInput);
    drop(p);
    let _ = fs::remove_dir_all(&dir);
}

/// The program's update check finds the plugin's releases: tags
/// `ltocatalog-v<version>` in this repository, the changelog at its root
/// (package.ps1 and the release make `ltocatalog-<version>-api<n>.zip`).
#[test]
fn updates_are_published_where_the_releases_are() {
    let u = <LtoCatalog as Plugin>::UPDATES;
    assert_eq!(u.repo, "nocturneop15/RustySalamander-LTOCatalog");
    assert_eq!(u.tag, format!("{}-v", <LtoCatalog as Plugin>::ID));
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let log = fs::read_to_string(root.join(u.changelog)).unwrap();
    assert!(log.contains(&format!("\n## {} ", <LtoCatalog as Plugin>::VERSION)), "the changelog has this version");
}

/// The program's Cancel of a copy stops it while the plugin still waits
/// for a tape (here: for the library to take in its mail slot, which it
/// never does): the copy's progress is asked meanwhile.
#[test]
fn a_copy_waiting_for_a_tape_can_be_cancelled() {
    let sim_slot: Arc<Mutex<Option<SimLibrary>>> = Arc::new(Mutex::new(None));
    let s2 = sim_slot.clone();
    let (sim, p, dir) = plugin(Some(Box::new(move |_: &str, _, _: &Places| {
        // put in, its door "just closed": the robot can't reach it
        let sim = s2.lock().unwrap().clone().unwrap();
        let cart = lto_sim::Cart::new("LTO003L5", Config::default().capacity);
        let mut st = sim.state.lock().unwrap();
        st.mail[0] = Some(cart);
        st.mail_accessible = false;
        Answer::Retry
    })));
    *sim_slot.lock().unwrap() = Some(sim.clone());
    let r = root();
    let mut v = Values::new();
    v.insert("barcode".into(), "LTO003L5".into());
    v.insert("confirm".into(), "LTO003L5".into());
    p.run("format_do", &v).unwrap();
    p.mkdir(&r, "LTO003L5\\d", &mut |_, _| true).unwrap();
    p.run("unload", &Values::new()).unwrap();
    sim.remove("LTO003L5").unwrap();
    // the person presses Cancel in the copy's window two seconds in
    let start = Instant::now();
    let e = p.extract(&r, &["LTO003L5\\d".into()], &dir.join("out"), &mut |_, _| start.elapsed() < Duration::from_secs(2)).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::Interrupted, "{e}");
    assert!(start.elapsed() < Duration::from_secs(10), "stopped soon: {:?}", start.elapsed());
    let _ = fs::remove_dir_all(&dir);
}

/// Back up a folder: the form offers the other panel's folder and the LTFS
/// tapes with their notes; the backup lands in a dated folder on the tape
/// ticked, and the report says so.
#[test]
fn a_folder_is_backed_up_through_the_form() {
    let (_sim, p, dir) = plugin(None);
    p.run("inventory", &Values::new()).unwrap();
    p.run("format_do", &vals(&[("tape:LTO001L5", "1"), ("tape:LTO002L5", "1"), ("confirm", "ERASE")])).unwrap();
    p.run("note_do", &vals(&[("barcode", "LTO002L5"), ("note", "shelf 3")])).unwrap();
    let src = dir.join("dokumenty");
    fs::create_dir_all(src.join("sub")).unwrap();
    fs::write(src.join("a.txt"), b"alpha").unwrap();
    fs::write(src.join("sub\\b.txt"), b"beta").unwrap();
    let other = sal_plugin_api::ui::path_value(&src);
    let Reply::Form(f) = p.run("backup", &vals(&[("other", &other)])).unwrap() else { panic!("no form") };
    assert_eq!(f.command, "backup_do");
    let pick = f.fields.iter().find(|f| f.id == "pick:0").unwrap();
    assert_eq!((pick.label.as_str(), pick.value.as_str()), (src.display().to_string().as_str(), "1"), "the other panel's folder");
    let tapes: Vec<&str> = f.fields.iter().filter(|f| f.id.starts_with("tape:")).map(|f| f.label.as_str()).collect();
    assert!(tapes.iter().all(|l| l.contains("to be formatted") != (l.contains("LTO001L5") || l.contains("LTO002L5"))), "{tapes:?}");
    assert!(tapes.len() > 2 && f.fields.iter().any(|f| f.id == "confirm"), "the unformatted ones too: {tapes:?}");
    assert!(tapes.iter().any(|l| l.contains("LTO002L5") && l.contains("Note: shelf 3") && l.contains("free")), "{tapes:?}");
    // nothing typed: refused
    assert_eq!(p.run("backup_do", &vals(&[("tape:LTO002L5", "1")])).unwrap_err().kind(), io::ErrorKind::InvalidInput);
    let folder = src.display().to_string();
    let Reply::Message(m) = p.run("backup_do", &vals(&[("folder", &folder), ("what", "all"), ("clear", "1"), ("tape:LTO002L5", "1")])).unwrap() else { panic!() };
    assert!(m.contains("2 files") && m.contains("LTO002L5: 2 files"), "{m}");
    let set = p.archive().catalog.lock().unwrap().files_under("LTO002L5", "").unwrap();
    let names: Vec<&str> = set.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names.len(), 2, "{names:?}");
    assert!(names.iter().all(|n| n.starts_with("Backup ") && n.contains("\\dokumenty\\")), "{names:?}");
    // an unformatted tape: only once ERASE is typed
    let blank = [("folder", folder.as_str()), ("what", "all"), ("tape:LTO003L5", "1")];
    let Reply::Message(m) = p.run("backup_do", &vals(&blank)).unwrap() else { panic!() };
    assert!(m.contains("The backup didn't start:") && m.contains("type ERASE"), "{m}");
    assert!(!p.archive().catalog.lock().unwrap().tape("LTO003L5").unwrap().unwrap().is_ltfs());
    let Reply::Message(m) = p.run("backup_do", &vals(&[blank[0], blank[1], blank[2], ("confirm", "erase")])).unwrap() else { panic!() };
    assert!(m.contains("LTO003L5: 2 files"), "{m}");
    // archive-only, attributes cleared: nothing left
    let Reply::Message(m) = p.run("backup_do", &vals(&[("folder", &folder), ("what", "archive"), ("clear", "1"), ("tape:LTO002L5", "1")])).unwrap() else { panic!() };
    assert!(m.contains("Nothing to back up"), "{m}");
    let _ = fs::remove_dir_all(&dir);
}

/// Archive the items selected in the panel: the form lists them ticked;
/// an unticked one stays; the rest is written, read back and deleted
/// without asking; ticking none is refused.
#[test]
fn the_items_selected_are_archived_through_the_form() {
    let (_sim, p, dir) = plugin(None);
    p.run("inventory", &Values::new()).unwrap();
    p.run("format_do", &vals(&[("tape:LTO001L5", "1"), ("confirm", "ERASE")])).unwrap();
    let src = dir.join("projekty");
    fs::create_dir_all(src.join("hotovo")).unwrap();
    fs::write(src.join("hotovo\\a.txt"), b"alpha").unwrap();
    fs::write(src.join("b.txt"), b"beta").unwrap();
    fs::write(src.join("c.txt"), b"gamma").unwrap();
    let pv = |p: &Path| sal_plugin_api::ui::path_value(p);
    let selected = sal_plugin_api::ui::encode(&[pv(&src.join("hotovo")), pv(&src.join("b.txt")), pv(&src.join("c.txt"))]);
    let Reply::Form(f) = p.run("backup", &vals(&[("panel", &pv(&src)), ("selected", &selected)])).unwrap() else { panic!("no form") };
    let get = |id: &str| f.fields.iter().find(|f| f.id == id).unwrap_or_else(|| panic!("{id}")).clone();
    assert_eq!(get("folder").value, "", "Browse… adds one");
    let picks: Vec<(String, String)> = f.fields.iter().filter(|f| f.id.starts_with("pick:")).map(|f| (f.label.clone(), f.value.clone())).collect();
    let want: Vec<(String, String)> = ["hotovo", "b.txt", "c.txt"].iter().map(|n| (src.join(n).display().to_string(), "1".to_string())).collect();
    assert_eq!(picks, want, "the active panel's selection");
    let mut v: Vec<(String, String)> = f.fields.iter().map(|f| (f.id.clone(), f.value.clone())).collect();
    let set = |v: &mut Vec<(String, String)>, k: &str, val: &str| {
        v.retain(|(id, _)| id != k);
        v.push((k.into(), val.into()));
    };
    set(&mut v, "mode", "archive");
    set(&mut v, "delete", "checked");
    set(&mut v, "tape:LTO001L5", "1");
    // none ticked: refused
    let mut none = v.clone();
    for i in 0..3 {
        set(&mut none, &format!("pick:{i}"), "");
    }
    fn refs(v: &[(String, String)]) -> Vec<(&str, &str)> {
        v.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect()
    }
    assert_eq!(p.run("backup_do", &vals(&refs(&none))).unwrap_err().kind(), io::ErrorKind::InvalidInput);
    // c.txt left out
    set(&mut v, "pick:2", "");
    let Reply::Message(m) = p.run("backup_do", &vals(&refs(&v))).unwrap() else { panic!() };
    assert!(m.contains("the same as on disk: 2 files") && m.contains("Deleted from disk: 2 files"), "{m}");
    let on_tape = p.archive().catalog.lock().unwrap().files_under("LTO001L5", "").unwrap();
    let names: Vec<&str> = on_tape.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names.len(), 2, "{names:?}");
    assert!(names.iter().all(|n| n.starts_with("Archive ") && n.contains("\\projekty\\")), "{names:?}");
    assert!(!src.join("hotovo").exists() && !src.join("b.txt").exists(), "archived: gone");
    assert!(src.join("c.txt").exists(), "unticked: kept");
    let _ = fs::remove_dir_all(&dir);
}

/// Library settings choose where a backup writes its interim index: the
/// data partition by default, both partitions when chosen; kept in the
/// settings file.
#[test]
fn the_interim_index_is_a_library_setting() {
    let _log = main_log();
    let (_sim, p, dir) = plugin(None);
    // Save opens the devices again: a simulated library of its own
    let _env = SIM_ENV.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: the tests that read the variable hold SIM_ENV
    unsafe { std::env::set_var("LTOCATALOG_SIM", dir.join("sim.bin")) };
    let shown = |p: &LtoCatalog| {
        let Reply::Form(f) = p.run("settings", &Values::new()).unwrap() else { panic!("no form") };
        f.fields.iter().find(|f| f.id == "backup_index").unwrap().value.clone()
    };
    assert_eq!(shown(&p), "data");
    let cat = dir.join("cat.sqlite").display().to_string();
    p.run("settings_do", &vals(&[("changer", ""), ("drives", ""), ("catalog", &cat), ("backup_index", "both")])).unwrap();
    assert_eq!(shown(&p), "both");
    assert_eq!(Settings::load(&dir.join("settings")).backup_index, "both");
    // anything else is the default
    p.run("settings_do", &vals(&[("changer", ""), ("drives", ""), ("catalog", &cat), ("backup_index", "nonsense")])).unwrap();
    assert_eq!(Settings::load(&dir.join("settings")).backup_index, "data");
    // the read-ahead buffer: 256 MB unless set; a number up to the most
    let read_ahead = |p: &LtoCatalog| {
        let Reply::Form(f) = p.run("settings", &Values::new()).unwrap() else { panic!("no form") };
        f.fields.iter().find(|f| f.id == "read_ahead").unwrap().value.clone()
    };
    assert_eq!(read_ahead(&p), "256");
    p.run("settings_do", &vals(&[("changer", ""), ("drives", ""), ("catalog", &cat), ("read_ahead", " 1024 ")])).unwrap();
    assert_eq!(read_ahead(&p), "1024");
    assert_eq!(Settings::load(&dir.join("settings")).read_ahead_mb(), 1024);
    for bad in ["-1", "lots", "9000"] {
        let e = p.run("settings_do", &vals(&[("changer", ""), ("drives", ""), ("catalog", &cat), ("read_ahead", bad)])).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{bad}");
    }
    p.run("settings_do", &vals(&[("changer", ""), ("drives", ""), ("catalog", &cat), ("read_ahead", "0")])).unwrap();
    assert_eq!(read_ahead(&p), "0");
    drop(p);
    unsafe { std::env::remove_var("LTOCATALOG_SIM") };
    let _ = fs::remove_dir_all(&dir);
}

/// A damaged tape: the warning is shown before the job goes on, the tape
/// is marked in the lists, a check says which files can't be read, the
/// drives' reports come with the command's message, and a backup onto it
/// ends with its report.
#[test]
fn a_damaged_tape_is_warned_about_checked_and_reported() {
    let (sim, p, dir) = plugin(None);
    p.run("inventory", &Values::new()).unwrap();
    p.run("format_do", &vals(&[("tape:LTO001L5", "1"), ("confirm", "ERASE")])).unwrap();
    let src = dir.join("data");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.bin"), vec![1u8; 600_000]).unwrap();
    fs::write(src.join("b.bin"), vec![2u8; 600_000]).unwrap();
    p.add(&root(), &[(src.clone(), r"LTO001L5\data".into())], &mut |_, _| true).unwrap();
    // the data partition's index, and a block of a.bin
    sim.damage_last_index("LTO001L5", 1).unwrap();
    let ix = p.archive().import("LTO001L5", &lto_archive::NoUi).unwrap().unwrap();
    let Some(ltfs::Node::File(a)) = ix.find(r"data\a.bin").cloned() else { panic!("a.bin") };
    sim.damage("LTO001L5", 1, a.extents[0].start_block as usize);
    p.archive().take_notices();
    p.warned.lock().unwrap().clear();

    // the form lists the tape as damaged; the check reads past a.bin
    let Reply::Form(f) = p.run("verify", &vals(&[("selected", &sal_plugin_api::ui::encode(&["LTO001L5"]))])).unwrap() else { panic!("no form") };
    assert_eq!(f.command, "verify_do");
    let label = &f.fields.iter().find(|f| f.id == "tape:LTO001L5").unwrap().label;
    assert!(label.contains("Damaged: its index in partition b can't be read"), "{label}");
    let Reply::Message(m) = p.run("verify_do", &vals(&[("tape:LTO001L5", "1")])).unwrap() else { panic!() };
    assert!(m.contains("1 of 2 files can't be read") && m.contains(r"data\a.bin"), "{m}");
    assert!(m.contains("one copy of its index can't be read"), "{m}");
    assert!(m.contains("The tape drives reported:") && m.contains("read failure"), "{m}");
    let warned = p.warned.lock().unwrap().clone();
    assert_eq!(warned.len(), 1, "{warned:?}");
    assert!(warned[0].contains("Part of tape LTO001L5 can't be read") && warned[0].contains("partition a"), "{warned:?}");

    // a backup onto it: refused (read-only), and its report says so
    let Reply::Message(m) = p.run("backup_do", &vals(&[("folder", &src.display().to_string()), ("what", "all"), ("tape:LTO001L5", "1")])).unwrap() else { panic!() };
    assert!(m.contains("The backup stopped:") && m.contains("LTO001L5"), "{m}");
    // one that can't start says why, as a message too
    let Reply::Message(m) = p.run("backup_do", &vals(&[("folder", &src.display().to_string()), ("what", "all"), ("tape:LTO005L5", "1")])).unwrap() else { panic!() };
    assert!(m.contains("The backup didn't start:"), "{m}");
    let _ = fs::remove_dir_all(&dir);
}

/// Tape settings: the form shows the tape's, saving keeps them (a form
/// without them changes only the note), a bad retention is refused, and
/// the tape lists and the refusals say what they are.
#[test]
fn tape_settings_are_kept_and_shown() {
    let (_sim, p, _dir) = plugin(None);
    p.run("inventory", &Values::new()).unwrap();
    p.run("format_do", &vals(&[("tape:LTO001L5", "1"), ("tape:LTO002L5", "1"), ("confirm", "ERASE")])).unwrap();
    let tape = |b: &str| p.archive().catalog.lock().unwrap().tape(b).unwrap().unwrap();
    // the form: a new tape is appendable, not overwritable, no retention
    let selected = sal_plugin_api::ui::encode(&[sal_plugin_api::ui::path_value(&root().join("LTO001L5"))]);
    let Reply::Form(f) = p.run("note", &vals(&[("selected", &selected)])).unwrap() else { panic!("no form") };
    let value = |id: &str| f.fields.iter().find(|x| x.id == id).map(|x| x.value.clone()).unwrap();
    assert_eq!((value("barcode"), value("appendable"), value("overwritable"), value("retention")), ("LTO001L5".into(), "1".into(), String::new(), "0".into()));

    p.run("note_do", &vals(&[("barcode", "LTO001L5"), ("note", "vault"), ("appendable", ""), ("overwritable", "1"), ("retention", "30")])).unwrap();
    let t = tape("LTO001L5");
    assert_eq!((t.note.as_str(), t.appendable, t.overwritable, t.retention_days), ("vault", false, true, 30));
    // an older form, with the note only: the settings stay
    p.run("note_do", &vals(&[("barcode", "LTO001L5"), ("note", "shelf")])).unwrap();
    assert_eq!(tape("LTO001L5").policy(), Policy { appendable: false, overwritable: true, retention_days: 30 });
    for bad in ["-1", "ten", "99999999"] {
        assert_eq!(p.run("note_do", &vals(&[("barcode", "LTO001L5"), ("retention", bad)])).unwrap_err().kind(), io::ErrorKind::InvalidInput, "{bad}");
    }

    // not appendable: a copy onto it is refused, and it isn't offered for a backup
    let e = p.run("backup_do", &vals(&[("tape:LTO001L5", "1"), ("source_items", &sal_plugin_api::ui::encode(&[_dir.display().to_string()])), ("pick:0", "1")])).unwrap();
    assert!(matches!(&e, Reply::Message(m) if m.contains("not to take new files")), "{e:?}");
    let Reply::Message(status) = p.run("status", &Values::new()).unwrap() else { panic!() };
    assert!(status.lines().any(|l| l.starts_with("LTO001L5") && l.contains("not appendable")), "{status}");
    // LTO002L5 holds a file and isn't overwritable: Format says how to allow it
    let f = _dir.join("one.txt");
    fs::write(&f, b"x").unwrap();
    p.archive().write("LTO002L5", &[(f, "one.txt".into())], &lto_archive::NoUi, &mut |_, _| true).unwrap();
    let e = p.run("format_do", &vals(&[("barcode", "LTO002L5"), ("confirm", "LTO002L5")])).unwrap_err();
    assert!(e.to_string().contains("Overwritable"), "{e}");
    assert_eq!(tape("LTO002L5").files, 1);
}

/// A job (here a format, then a backup through the form) logs into a file
/// of its own in `logs`; the main log keeps what isn't a job and says where
/// each job's log is.
#[test]
fn every_job_has_its_own_log() {
    let _log = main_log();
    let (_sim, p, dir) = plugin(None);
    let main = place::log_file(&dir);
    lto_scsi::log::open(&main).unwrap();
    p.run("inventory", &Values::new()).unwrap();
    p.run("format_do", &vals(&[("tape:LTO001L5", "1"), ("confirm", "ERASE")])).unwrap();
    let src = dir.join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.txt"), b"job").unwrap();
    p.run("backup_do", &vals(&[("tape:LTO001L5", "1"), ("source_items", &sal_plugin_api::ui::encode(&[src.display().to_string()])), ("pick:0", "1")])).unwrap();
    lto_scsi::log::close();
    let logs: Vec<PathBuf> = fs::read_dir(place::job_logs(&main)).unwrap().map(|e| e.unwrap().path()).collect();
    let named = |job: &str| logs.iter().find(|f| f.file_name().unwrap().to_string_lossy().starts_with(&format!("{job} "))).unwrap_or_else(|| panic!("no {job} log in {logs:?}"));
    let (format, backup) = (fs::read_to_string(named("format")).unwrap(), fs::read_to_string(named("backup")).unwrap());
    assert!(format.contains("LTO Catalog") && format.contains("command format_do: confirm=") && format.contains("command format_do: done"), "{format}");
    assert!(backup.contains("backup done: 1 files") && !backup.contains("format_do"), "{backup}");
    // the main log is the process's: other tests write into it too
    let text: String = fs::read_to_string(&main).unwrap().lines().filter(|l| l.contains("[tests::every_job_has_its_own_log]")).map(|l| format!("{l}\n")).collect();
    assert!(text.contains("command inventory"), "{text}");
    assert!(text.contains("format: logged in") && text.contains("command format_do: done; its log"), "{text}");
    assert!(!text.contains("command format_do: confirm=") && !text.contains("backup done:"), "the jobs' lines are in their logs:\n{text}");
}

/// The catalog by tape and by job: a job on two tapes is one folder tree;
/// copied out of it, each file comes from its tape, under the job's own
/// path, and a tape that isn't there is asked for (and may be skipped);
/// nothing is changed there. A tape's files are the same by either path.
#[test]
fn the_catalog_is_browsed_by_tape_and_by_job() {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let a2 = asked.clone();
    let (sim, p, dir) = plugin(Some(Box::new(move |b: &str, skip, _: &Places| {
        a2.lock().unwrap().push((b.to_owned(), skip));
        Answer::Skip
    })));
    let r = root();
    let go = &mut |_: u64, _: u64| true;
    for b in ["LTO001L5", "LTO002L5"] {
        p.archive().format(b, b, &JobUi::new(&p, &AtomicBool::new(false))).unwrap();
    }
    let file = |name: &str, data: &str| {
        let f = dir.join(name);
        fs::write(&f, data).unwrap();
        f
    };
    let (one, two, loose) = (file("one.txt", "first tape"), file("two.txt", "second tape"), file("loose.txt", "x"));
    // copied in through the view of tapes
    p.add(&r, &[(one, r"By tape\LTO001L5\Backup 1\docs\one.txt".into()), (loose, r"By tape\LTO001L5\loose.txt".into())], go).unwrap();
    p.add(&r, &[(two, r"LTO002L5\Backup 1\docs\two.txt".into())], go).unwrap();
    assert_eq!(names(&p.list(&r, r"By tape\LTO001L5").unwrap()), [r"By tape\LTO001L5\Backup 1", r"By tape\LTO001L5\loose.txt"]);
    assert_eq!(names(&p.list(&r, "LTO001L5").unwrap()), [r"LTO001L5\Backup 1", r"LTO001L5\loose.txt"], "a path from before the views");
    p.archive().rescan(&lto_archive::NoUi).unwrap();
    assert_eq!(p.marks(&r, "By tape").len(), 2, "the tapes are green there");
    assert!(p.marks(&r, "").is_empty() && p.marks(&r, "By job").is_empty());

    assert_eq!(names(&p.list(&r, "By job").unwrap()), [r"By job\Backup 1"]);
    assert_eq!(names(&p.list(&r, r"By job\Backup 1\docs").unwrap()), [r"By job\Backup 1\docs\one.txt", r"By job\Backup 1\docs\two.txt"]);
    assert_eq!(p.list(&r, r"By job\Nothing").unwrap_err().kind(), io::ErrorKind::NotFound);

    let out = dir.join("out");
    fs::create_dir_all(&out).unwrap();
    let mut last = (0, 0);
    p.extract(&r, &[r"By job\Backup 1".into()], &out, &mut |d, t| {
        last = (d, t);
        true
    })
    .unwrap();
    let docs = out.join("By job").join("Backup 1").join("docs");
    assert_eq!((fs::read(docs.join("one.txt")).unwrap(), fs::read(docs.join("two.txt")).unwrap()), (b"first tape".to_vec(), b"second tape".to_vec()));
    assert_eq!(last, (21, 21));
    p.extract(&r, &[r"By tape\LTO001L5\loose.txt".into()], &out, go).unwrap();
    assert!(out.join("By tape").join("LTO001L5").join("loose.txt").is_file());
    struct Names(Vec<String>);
    impl Sink for Names {
        fn begin(&mut self, inner: &str, _: u64) -> bool {
            self.0.push(inner.into());
            true
        }
        fn write(&mut self, _: &[u8]) -> bool {
            true
        }
    }
    let mut got = Names(Vec::new());
    p.stream(&r, &[r"By job\Backup 1\docs\two.txt".into()], &mut got).unwrap();
    assert_eq!(got.0, [r"By job\Backup 1\docs\two.txt"]);

    // one of its tapes isn't there: asked for; skipped, the rest is copied
    assert!(asked.lock().unwrap().is_empty());
    p.run("unload", &Values::new()).unwrap();
    sim.remove("LTO002L5").unwrap();
    p.archive().inventory(false).unwrap();
    let out = dir.join("out2");
    fs::create_dir_all(&out).unwrap();
    let e = p.extract(&r, &[r"By job\Backup 1".into()], &out, go).unwrap_err();
    assert!(e.to_string().contains("LTO002L5"), "{e}");
    assert_eq!(*asked.lock().unwrap(), [("LTO002L5".to_string(), true)]);
    let docs = out.join("By job").join("Backup 1").join("docs");
    assert!(docs.join("one.txt").is_file() && !docs.join("two.txt").exists());

    // nothing is changed through a job, nor next to the tapes and views
    let f = dir.join("one.txt");
    for inner in [r"By job\Backup 1\new", r"By job\new", "By tape", r"By tape\NEW", "new"] {
        assert!(p.add(&r, &[(f.clone(), inner.into())], go).is_err(), "{inner}");
        assert!(p.mkdir(&r, inner, go).is_err(), "{inner}");
    }
    let e = p.delete(&r, &[r"By job\Backup 1".into()], go).unwrap_err();
    assert!(e.to_string().contains("By tape"), "{e}");
    assert!(p.rename(&r, r"By job\Backup 1", r"By job\Backup 2", go).is_err());
    p.rename(&r, r"By tape\LTO001L5\loose.txt", r"By tape\LTO001L5\tight.txt", go).unwrap();

    // the commands on tapes: the tape selected by tape, none by job
    let chosen = |inner: &str| chosen_tapes(&[("selected".to_string(), sal_plugin_api::ui::encode(&[sal_plugin_api::ui::path_value(&r.join(inner))]))].into());
    assert_eq!(chosen(r"By tape\LTO001L5"), ["LTO001L5"]);
    assert_eq!(chosen("LTO001L5"), ["LTO001L5"]);
    assert!(chosen("By tape").is_empty() && chosen(r"By job\Backup 1").is_empty());
    fs::remove_dir_all(&dir).unwrap();
}

/// An older catalog is copied and upgraded when the plugin opens it, and
/// Status names the copy; one of a newer plugin is refused, with the
/// settings as they were.
#[test]
fn the_catalog_is_upgraded_after_a_copy() {
    let _log = main_log();
    // opening an archive opens the devices, as LTOCATALOG_SIM says
    let _env = SIM_ENV.lock().unwrap_or_else(|e| e.into_inner());
    let (_sim, p, dir) = plugin(None);
    // SAFETY: the tests that read the variable hold SIM_ENV
    unsafe { std::env::set_var("LTOCATALOG_SIM", dir.join("sim.bin")) };
    let old = dir.join("old.sqlite");
    drop(Catalog::open(&old).unwrap());
    let schema = |file: &Path, v: &str| {
        rusqlite::Connection::open(file).unwrap().execute("UPDATE meta SET value = ?1 WHERE key = 'schema'", [v]).unwrap();
    };
    schema(&old, "1");
    let with = |file: &Path| Settings { catalog: file.display().to_string(), ..Settings::default() };
    let a = open_archive(&dir, &with(&old)).unwrap();
    let up = a.catalog.lock().unwrap().upgraded().unwrap().clone();
    assert!(dir.join(&up.copy).is_file());
    *p.archive.lock().unwrap() = Arc::new(a);
    *p.settings.lock().unwrap() = with(&old);
    let Reply::Message(m) = p.run("status", &Values::new()).unwrap() else { panic!() };
    assert!(m.contains("from schema 1 to 2") && m.contains(&dir.join(&up.copy).display().to_string()), "{m}");

    let newer = dir.join("newer.sqlite");
    drop(Catalog::open(&newer).unwrap());
    schema(&newer, "99");
    let e = open_archive(&dir, &with(&newer)).err().unwrap();
    assert!(e.contains("newer version of this plugin") && e.contains("99"), "{e}");
    let mut input = Values::new();
    input.insert("catalog".into(), newer.display().to_string());
    let e = p.run("settings_do", &input).err().unwrap();
    assert!(e.to_string().contains("newer version of this plugin"), "{e}");
    assert_eq!(p.settings.lock().unwrap().catalog, old.display().to_string());
    unsafe { std::env::remove_var("LTOCATALOG_SIM") };
    drop(p);
    fs::remove_dir_all(&dir).unwrap();
}
