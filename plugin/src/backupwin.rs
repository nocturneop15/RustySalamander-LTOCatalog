//! The Back up or archive dialog, in a window the program draws: what to
//! do, the options, deleting (an archive), the files and folders, the tapes.
//! The command's thread waits for the choice, then runs the job (its steps
//! and Cancel in the status bar).

use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};

use lto_archive::{BackupOptions, DeleteSource, InterimIndex};
use sal_plugin_api::{n_, tr, trf, Values};
use sal_window::egui::{self, RichText, ViewportCommand};
use sal_window::{Content, Windows};

/// What a job's retention does (the dialog and the form say it).
pub(crate) const RETENTION_TEXT: &str =
    n_("Each tape written keeps its data at least this long (a longer retention it has stays): it isn't erased until then, and becomes overwritable by itself afterwards.");

/// The window's width, in points.
pub const WIDTH: f32 = 640.0;
/// The lists of files and folders, and of tapes, scroll past this height.
const LIST_HEIGHT: f32 = 120.0;
/// Room for the date's tick box beside the name.
const NAME_ROW_CHECK: f32 = 230.0;

/// The folder on the tapes when no name is given (as before names could
/// be chosen; not translated: it is a folder on the tapes).
pub fn default_name(archive: bool) -> &'static str {
    if archive {
        "Archive"
    } else {
        "Backup"
    }
}

/// The name typed for the folder on the tapes, checked: `\` makes folders
/// in it; empty: [`default_name`]. Why not, for people.
pub fn folder_name(name: &str, archive: bool) -> Result<String, String> {
    let trimmed = name.trim().trim_matches(['\\', '/']);
    let name = if trimmed.is_empty() { default_name(archive) } else { trimmed };
    let parts: Vec<&str> = name.split(['\\', '/']).map(str::trim).collect();
    let bad = |p: &&str| p.is_empty() || *p == "." || *p == ".." || p.ends_with('.') || p.chars().any(|c| c.is_control() || "<>:\"|?*".contains(c));
    if parts.iter().any(bad) {
        let shown: String = name.chars().filter(|c| !c.is_control()).take(100).collect();
        return Err(trf("\"{name}\" can't be a folder name on a tape: no empty parts, no < > : \" | ? * and no dot at the end.", &[("name", &shown)]));
    }
    Ok(parts.join("\\"))
}

/// The folder on the tapes for `items` under the folder `top`: a folder
/// alone, or items of one folder, under that folder's name; items from
/// several folders right in it.
pub fn target(top: &str, items: &[PathBuf]) -> String {
    let parents: std::collections::BTreeSet<&Path> = items.iter().filter_map(|p| p.parent()).collect();
    match items {
        [one] if one.is_dir() => lto_archive::set_folder(top, one),
        _ if parents.len() == 1 => lto_archive::set_folder(top, parents.first().expect("one")),
        _ => top.to_owned(),
    }
}

/// The retention typed (days the data written is kept), checked: a whole
/// number, 0 to [`lto_catalog::MAX_RETENTION_DAYS`]; empty is 0. Why not,
/// for people.
pub fn retention_days(text: &str) -> Result<u32, String> {
    let days = text.trim();
    if days.is_empty() {
        return Ok(0);
    }
    match days.parse::<u32>() {
        Ok(d) if d <= lto_catalog::MAX_RETENTION_DAYS => Ok(d),
        _ => {
            let shown: String = days.chars().filter(|c| !c.is_control()).take(20).collect();
            Err(trf("\"{days}\" isn't a retention: a whole number of days, 0 to {max}.", &[("days", &shown), ("max", &lto_catalog::MAX_RETENTION_DAYS)]))
        }
    }
}

/// How an archive deletes the files from disk once they are on the tapes.
/// Either way only those read back the same go: an archive always checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteMode {
    /// Without asking, once they were read back the same.
    AutoChecked,
    /// After the person confirms, once everything is written and checked.
    Ask,
}

impl DeleteMode {
    /// As the form's fallback keeps it.
    pub fn key(self) -> &'static str {
        match self {
            DeleteMode::AutoChecked => "checked",
            DeleteMode::Ask => "ask",
        }
    }

    /// From the form's fallback (`auto`, of earlier versions, deleted
    /// without the check: now once checked); anything else asks.
    pub fn from_key(k: &str) -> DeleteMode {
        match k {
            "auto" | "checked" => DeleteMode::AutoChecked,
            _ => DeleteMode::Ask,
        }
    }
}

/// A tape offered in the dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TapeChoice {
    pub barcode: String,
    pub label: String,
    pub ticked: bool,
    /// The catalog is sure about it (`Archive::sure_of`): shown green.
    pub sure: bool,
}

/// The tint behind a tape the catalog is sure about: the green of the
/// panels (only stronger, on the dialog's plainer background).
pub(crate) fn sure_fill(dark: bool) -> egui::Color32 {
    egui::Color32::from_rgba_unmultiplied(60, 180, 90, if dark { 40 } else { 48 })
}

/// What a green tape means.
pub(crate) const SURE_TEXT: &str =
    n_("Green: the libraries' barcodes were rescanned, and when the tape was last loaded it held just what the catalog has for it; it hasn't left the library since.");

/// What the dialog was given: the files and folders (those selected in the
/// panel, or its folder), and the tapes.
#[derive(Debug, Clone, Default)]
pub struct Setup {
    pub items: Vec<PathBuf>,
    pub tapes: Vec<TapeChoice>,
    /// Why no tape is listed (none in a library, or the error reading them).
    pub tapes_note: Option<String>,
}

/// What the person chose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    pub archive: bool,
    pub archive_only: bool,
    pub clear: bool,
    pub verify: bool,
    pub delete: DeleteMode,
    /// The folder on the tapes, as typed (empty: [`default_name`]).
    pub name: String,
    /// The date and time appended to it.
    pub dated: bool,
    /// Days the data written is kept on each tape (0: as the tapes'
    /// settings say).
    pub retention_days: u32,
    pub items: Vec<PathBuf>,
    pub tapes: Vec<String>,
}

impl Choice {
    /// The job's options. An archive turns the check on.
    pub fn options(&self, interim_index: InterimIndex, read_ahead: u64) -> BackupOptions {
        let delete = match (self.archive, self.delete) {
            (false, _) => DeleteSource::Keep,
            (true, DeleteMode::Ask) => DeleteSource::Ask,
            (true, _) => DeleteSource::Auto,
        };
        let verify = self.verify || self.archive;
        // a name without the date is meant to be backed up into again
        BackupOptions {
            archive_only: self.archive_only,
            clear_archive: self.clear,
            interim_index,
            verify,
            delete,
            read_ahead,
            replace: !self.dated,
            retention_days: self.retention_days,
        }
    }
}

/// The dialog.
struct BackupWin {
    title: String,
    archive: bool,
    archive_only: bool,
    clear: bool,
    verify: bool,
    delete: DeleteMode,
    /// The folder on the tapes; it follows Back up / Archive until edited.
    name: String,
    name_edited: bool,
    dated: bool,
    /// The retention, as typed (days).
    retention: String,
    items: Vec<(PathBuf, bool, bool)>,
    tapes: Vec<TapeChoice>,
    tapes_note: Option<String>,
    /// Why Start can't start yet.
    error: Option<String>,
    /// The Browse dialog is open (on a thread of its own): what was chosen.
    browsing: Option<Receiver<Option<PathBuf>>>,
    tx: Option<Sender<Option<Choice>>>,
    dialog_set: bool,
    /// It was on the screen: going away without an answer is Cancel. One
    /// the program couldn't show answers nothing, and the form is used.
    shown: bool,
}

impl BackupWin {
    fn new(title: String, setup: Setup, tx: Sender<Option<Choice>>) -> BackupWin {
        BackupWin {
            title,
            archive: false,
            archive_only: false,
            clear: true,
            verify: false,
            delete: DeleteMode::Ask,
            name: default_name(false).into(),
            name_edited: false,
            dated: true,
            retention: "0".into(),
            items: setup.items.into_iter().map(|p| (p.clone(), true, p.is_dir())).collect(),
            tapes: setup.tapes,
            tapes_note: setup.tapes_note,
            error: None,
            browsing: None,
            tx: Some(tx),
            dialog_set: false,
            shown: false,
        }
    }

    fn answer(&mut self, c: Option<Choice>) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(c);
        }
    }

    /// What was chosen, or why it can't start.
    fn choice(&self) -> Result<Choice, String> {
        let items: Vec<PathBuf> = self.items.iter().filter(|(_, on, _)| *on).map(|(p, _, _)| p.clone()).collect();
        if items.is_empty() {
            return Err(tr("Tick at least one file or folder, or add one with Browse…"));
        }
        folder_name(&self.name, self.archive)?;
        let retention_days = retention_days(&self.retention)?;
        Ok(Choice {
            archive: self.archive,
            archive_only: self.archive_only,
            clear: self.clear,
            verify: self.verify || self.archive,
            delete: self.delete,
            name: self.name.clone(),
            dated: self.dated,
            retention_days,
            items,
            tapes: self.tapes.iter().filter(|t| t.ticked).map(|t| t.barcode.clone()).collect(),
        })
    }

    /// A path chosen with Browse: added ticked, or ticked when listed.
    fn add(&mut self, p: PathBuf) {
        match self.items.iter_mut().find(|(q, _, _)| q.as_os_str().eq_ignore_ascii_case(p.as_os_str())) {
            Some(it) => it.1 = true,
            None => {
                let dir = p.is_dir();
                self.items.push((p, true, dir));
            }
        }
        self.error = None;
    }
}

impl Drop for BackupWin {
    /// Closed by Esc or the close button, or the plugin stopped: nothing.
    /// Never shown (the program couldn't open it): no answer at all.
    fn drop(&mut self) {
        if self.shown {
            self.answer(None);
        }
    }
}

/// A section's title over its group box.
fn section(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui)) {
    ui.add_space(sal_ui::layout::GAP);
    ui.label(RichText::new(title).strong());
    ui.add_space(sal_ui::layout::GAP_SMALL);
    sal_ui::layout::group_frame(ui.style()).show(ui, |ui| {
        ui.set_width(ui.available_width());
        add(ui);
    });
}

impl Content for BackupWin {
    fn title(&self) -> String {
        self.title.clone()
    }

    fn show(&mut self, ctx: &egui::Context) -> bool {
        use sal_ui::layout::{GAP_SMALL, MARGIN};
        self.shown = true;
        if let Some(rx) = &self.browsing {
            if let Ok(chosen) = rx.try_recv() {
                self.browsing = None;
                if let Some(p) = chosen {
                    self.add(p);
                }
            }
        }
        let busy = self.browsing.is_some();
        if !self.dialog_set {
            self.dialog_set = true;
            ctx.send_viewport_cmd(ViewportCommand::Resizable(false));
            ctx.send_viewport_cmd(ViewportCommand::EnableButtons { close: true, minimized: false, maximize: false });
        }
        let mut start = !busy && ctx.input(|i| i.key_pressed(egui::Key::Enter));
        let mut cancel = false;
        let mut browse = false;
        // never taller than the screen: room for the title bar, the buttons
        // and the taskbar
        let cap = ctx.input(|i| i.viewport().monitor_size).map(|m| (m.y - 240.0).max(300.0)).unwrap_or(f32::INFINITY);
        // the name follows Back up / Archive until it is edited
        if !self.name_edited {
            self.name = default_name(self.archive).into();
        }
        let preview = match folder_name(&self.name, self.archive) {
            Ok(top) => {
                let top = if self.dated { lto_archive::dated(&top) } else { top };
                let ticked: Vec<PathBuf> = self.items.iter().filter(|(_, on, _)| *on).map(|(p, _, _)| p.clone()).collect();
                trf("On the tapes: {folder}", &[("folder", &target(&top, &ticked))])
            }
            Err(e) => e,
        };
        let height = egui::CentralPanel::default().frame(sal_ui::layout::dialog_frame(&ctx.style())).show(ctx, |ui| {
            let room = egui::Rect::from_min_size(ui.cursor().min, egui::vec2(ui.available_width(), 100_000.0));
            ui.allocate_new_ui(egui::UiBuilder::new().max_rect(room), |ui| {
                // taller than the screen (a large font): the sections scroll,
                // the buttons stay
                egui::ScrollArea::vertical().id_salt("form").max_height(cap).auto_shrink([false, true]).show(ui, |ui| ui.add_enabled_ui(!busy, |ui| {
                    sal_ui::layout::controls(ui);
                    section(ui, &tr("Do"), |ui| {
                        ui.radio_value(&mut self.archive, false, tr("Back up: the files stay on disk"));
                        ui.radio_value(&mut self.archive, true, tr("Archive: the files will be deleted from their original location once they are on the tapes"));
                    });
                    section(ui, &tr("Name"), |ui| {
                        // the name and the date on one row
                        ui.horizontal(|ui| {
                            let room = (ui.available_width() - NAME_ROW_CHECK).max(120.0);
                            let field = ui.add(sal_ui::layout::text_field(&mut self.name).desired_width(room)).on_hover_text(tr("The folder on the tapes (\\ makes folders in it)"));
                            if field.changed() {
                                self.name_edited = true;
                                self.error = None;
                            }
                            ui.checkbox(&mut self.dated, tr("Append the date and time"));
                        });
                        ui.label(RichText::new(&preview).weak());
                    });
                    section(ui, &tr("Options"), |ui| {
                        ui.horizontal(|ui| {
                            ui.radio_value(&mut self.archive_only, false, tr("All files"));
                            ui.radio_value(&mut self.archive_only, true, tr("Only files with the Archive attribute"));
                        });
                        ui.checkbox(&mut self.clear, tr("Clear the Archive attribute of the files backed up"));
                        // an archive deletes only what was read back the same:
                        // the check is on, and stays on
                        let forced = self.archive;
                        if forced {
                            self.verify = true;
                        }
                        ui.add_enabled(!forced, egui::Checkbox::new(&mut self.verify, tr("Check the data right after it is written: each tape's files are read back and compared with the files on disk")));
                        ui.add_space(GAP_SMALL);
                        ui.horizontal(|ui| {
                            ui.label(tr("Keep the data on the tapes for"));
                            if ui.add(sal_ui::layout::text_field(&mut self.retention).desired_width(60.0)).on_hover_text(tr(RETENTION_TEXT)).changed() {
                                self.error = None;
                            }
                            ui.label(tr("days (0: as each tape's settings say)")).on_hover_text(tr(RETENTION_TEXT));
                        });
                    });
                    section(ui, &tr("Delete"), |ui| {
                        ui.add_enabled_ui(self.archive, |ui| {
                            ui.radio_value(&mut self.delete, DeleteMode::AutoChecked, tr("Delete without asking, once the data is checked"));
                            ui.radio_value(&mut self.delete, DeleteMode::Ask, tr("Ask before deleting, once everything is written and checked"));
                            ui.add_space(GAP_SMALL);
                            ui.label(RichText::new(tr("Deleted for good, not moved to the Recycle Bin, and so are the folders left empty. A file that wasn't read back the same, or changed meanwhile, stays.")).weak());
                        });
                    });
                    section(ui, &tr("Files and folders"), |ui| {
                        if self.items.is_empty() {
                            ui.label(RichText::new(tr("Nothing yet: add files or folders with Browse…")).weak());
                        } else {
                            egui::ScrollArea::vertical().id_salt("items").max_height(LIST_HEIGHT).auto_shrink([false, true]).show(ui, |ui| {
                                for (p, on, dir) in &mut self.items {
                                    let shown = if *dir { format!("{}\\", p.display().to_string().trim_end_matches('\\')) } else { p.display().to_string() };
                                    if ui.checkbox(on, shown).changed() {
                                        self.error = None;
                                    }
                                }
                            });
                        }
                        ui.add_space(GAP_SMALL);
                        if ui.button(tr("Browse…")).clicked() {
                            browse = true;
                        }
                    });
                    section(ui, &tr("Tapes"), |ui| {
                        ui.label(tr("Tapes to use, filled in barcode order:"));
                        if let Some(n) = &self.tapes_note {
                            ui.label(RichText::new(n).weak());
                        }
                        if !self.tapes.is_empty() {
                            egui::ScrollArea::vertical().id_salt("tapes").max_height(LIST_HEIGHT).auto_shrink([false, true]).show(ui, |ui| {
                                for t in &mut self.tapes {
                                    if t.sure {
                                        egui::Frame::none().fill(sure_fill(ui.visuals().dark_mode)).show(ui, |ui| {
                                            ui.set_width(ui.available_width());
                                            ui.checkbox(&mut t.ticked, t.label.as_str()).on_hover_text(tr(SURE_TEXT));
                                        });
                                    } else {
                                        ui.checkbox(&mut t.ticked, t.label.as_str());
                                    }
                                }
                            });
                        }
                    });
                    ui.add_space(GAP_SMALL);
                    ui.label(RichText::new(tr(crate::POOL_TEXT)).weak());
                }));
                if let Some(e) = &self.error {
                    ui.add_space(GAP_SMALL);
                    ui.label(RichText::new(e).color(ui.visuals().error_fg_color));
                }
                sal_ui::layout::before_buttons(ui);
                ui.add_enabled_ui(!busy, |ui| match sal_ui::layout::buttons(ui, &[(&tr("Start"), ""), (&tr("Cancel"), "")], Some(0)) {
                    Some(0) => start = true,
                    Some(_) => cancel = true,
                    None => {}
                });
            })
            .response
            .rect
            .height()
        });
        let want = egui::vec2(WIDTH, (height.inner + 2.0 * MARGIN).ceil());
        let have = ctx.input(|i| i.viewport().inner_rect).map(|r| r.size());
        if !have.is_some_and(|h| (h.y - want.y).abs() <= 2.0 && (h.x - want.x).abs() <= 2.0) {
            ctx.send_viewport_cmd(ViewportCommand::InnerSize(want));
        }
        if browse {
            let (tx, rx) = channel();
            let (title, ctx) = (self.title.clone(), ctx.clone());
            // the Browse dialog waits for the person: not on the program's thread
            let spawned = std::thread::Builder::new().name("browse".into()).spawn(move || {
                let _ = tx.send(pick_item(&title, &tr("Add a file or folder")));
                ctx.request_repaint();
            });
            if spawned.is_ok() {
                self.browsing = Some(rx);
            }
        }
        if busy {
            ctx.request_repaint_after(std::time::Duration::from_millis(200));
        }
        if cancel {
            self.answer(None);
            return false;
        }
        if start {
            match self.choice() {
                Ok(c) => {
                    self.answer(Some(c));
                    return false;
                }
                Err(e) => self.error = Some(e),
            }
        }
        true
    }
}

/// The shell's Browse dialog, which picks a file or a folder, owned by the
/// window titled `owner`. Never in tests.
#[cfg(windows)]
fn pick_item(owner: &str, title: &str) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED};
    use windows_sys::Win32::UI::Shell::{SHBrowseForFolderW, SHGetPathFromIDListW, BIF_BROWSEINCLUDEFILES, BIF_NEWDIALOGSTYLE, BIF_NONEWFOLDERBUTTON, BROWSEINFOW};
    use windows_sys::Win32::UI::WindowsAndMessaging::FindWindowW;
    if cfg!(test) {
        return None;
    }
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let (owner, title) = (wide(owner), wide(title));
    let mut name = vec![0u16; 260];
    let mut path = vec![0u16; 32768];
    // SAFETY: the dialog reads the strings and writes into the buffers, all
    // alive until it returns; the item list it returns is freed here
    unsafe {
        let com = CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
        let mut bi: BROWSEINFOW = std::mem::zeroed();
        bi.hwndOwner = FindWindowW(std::ptr::null(), owner.as_ptr());
        bi.pszDisplayName = name.as_mut_ptr();
        bi.lpszTitle = title.as_ptr();
        bi.ulFlags = BIF_BROWSEINCLUDEFILES | BIF_NEWDIALOGSTYLE | BIF_NONEWFOLDERBUTTON;
        let pidl = SHBrowseForFolderW(&bi);
        let mut out = None;
        if !pidl.is_null() {
            if SHGetPathFromIDListW(pidl, path.as_mut_ptr()) != 0 {
                let n = path.iter().position(|&c| c == 0).unwrap_or(0);
                out = Some(PathBuf::from(std::ffi::OsString::from_wide(&path[..n])));
            }
            CoTaskMemFree(pidl as *const _);
        }
        if com >= 0 {
            CoUninitialize();
        }
        out.filter(|p| !p.as_os_str().is_empty())
    }
}

#[cfg(not(windows))]
fn pick_item(_: &str, _: &str) -> Option<PathBuf> {
    None
}

/// Show the dialog, modal, and wait for the choice: `Some(None)` when it
/// was cancelled; `None` when the program can't show the plugin's windows.
pub fn ask(windows: &Windows, look: Values, setup: Setup) -> Option<Option<Choice>> {
    let (tx, rx) = channel();
    let title = tr("Back up or archive");
    let make: sal_window::Make = Box::new(move || Box::new(BackupWin::new(title, setup, tx)));
    windows.open_modal(make, look).ok()?;
    // no answer at all (not even Cancel): the program couldn't show the
    // window after all, so the form is shown instead
    rx.recv().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win(items: Vec<PathBuf>) -> (BackupWin, Receiver<Option<Choice>>) {
        let (tx, rx) = channel();
        let tape = |b: &str, label: &str, ticked: bool, sure: bool| TapeChoice { barcode: b.into(), label: label.into(), ticked, sure };
        let setup = Setup { items, tapes: vec![tape("LTO001L5", "LTO001L5 (free 1.4 TB)", true, true), tape("LTO002L5", "LTO002L5", false, false)], tapes_note: None };
        (BackupWin::new("Back up or archive".into(), setup, tx), rx)
    }

    fn frame(w: &mut BackupWin, ctx: &egui::Context, events: Vec<egui::Event>) -> (bool, egui::FullOutput) {
        let input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(WIDTH, 900.0))), events, ..Default::default() };
        let mut open = true;
        let out = ctx.run(input, |ctx| open = w.show(ctx));
        (open, out)
    }

    /// An archive always checks, however it deletes; a backup keeps the
    /// files whatever the delete choice says.
    #[test]
    fn the_options_follow_the_choice() {
        let c = Choice {
            archive: true,
            archive_only: false,
            clear: true,
            verify: false,
            delete: DeleteMode::AutoChecked,
            name: String::new(),
            dated: true,
            retention_days: 0,
            items: vec![],
            tapes: vec![],
        };
        let o = c.options(InterimIndex::DataPartition, 0);
        assert!(o.verify && o.delete == DeleteSource::Auto && o.retention_days == 0);
        assert_eq!(Choice { retention_days: 365, ..c.clone() }.options(InterimIndex::DataPartition, 0).retention_days, 365);
        let o = Choice { delete: DeleteMode::Ask, ..c.clone() }.options(InterimIndex::DataPartition, 0);
        assert!(o.verify && o.delete == DeleteSource::Ask);
        assert_eq!(DeleteMode::from_key("auto"), DeleteMode::AutoChecked, "deleting unchecked is gone");
        let o = Choice { archive: false, ..c }.options(InterimIndex::DataPartition, 0);
        assert!(!o.verify && o.delete == DeleteSource::Keep);
    }

    /// The dialog is fixed and fits its content; Enter starts with what is
    /// ticked; with nothing ticked it says so and stays open.
    #[test]
    fn enter_starts_with_what_is_ticked() {
        let ctx = egui::Context::default();
        sal_ui::layout::apply(&ctx);
        let (mut w, rx) = win(vec![PathBuf::from("C:\\data\\a.txt"), PathBuf::from("C:\\data\\b.txt")]);
        let (open, out) = frame(&mut w, &ctx, vec![]);
        assert!(open);
        let cmds = &out.viewport_output[&egui::ViewportId::ROOT].commands;
        assert!(cmds.contains(&ViewportCommand::Resizable(false)));
        let size = cmds.iter().find_map(|c| if let ViewportCommand::InnerSize(s) = c { Some(*s) } else { None }).expect("sized to the content");
        assert!(size.y > 300.0 && size.y < 900.0, "{size:?}");
        let enter = || vec![egui::Event::Key { key: egui::Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE }];
        // nothing ticked: refused, still open
        for it in &mut w.items {
            it.1 = false;
        }
        let (open, _) = frame(&mut w, &ctx, enter());
        assert!(open && w.error.is_some());
        w.items[1].1 = true;
        w.archive = true;
        w.delete = DeleteMode::AutoChecked;
        let (open, _) = frame(&mut w, &ctx, enter());
        assert!(!open);
        let c = rx.recv().unwrap().expect("started");
        assert_eq!(c.items, [PathBuf::from("C:\\data\\b.txt")]);
        assert_eq!(c.tapes, ["LTO001L5"]);
        assert!(c.archive && c.verify, "deleting once checked checks: {c:?}");
        assert_eq!((c.name.as_str(), c.dated), ("Archive", true), "the name followed Archive");
        assert_eq!(c.retention_days, 0);
    }

    /// The retention typed: days, empty is none, nonsense refused (and
    /// Start with it says why and stays open).
    #[test]
    fn the_retention_is_checked() {
        assert_eq!(retention_days(" 30 "), Ok(30));
        assert_eq!(retention_days(""), Ok(0));
        for bad in ["-1", "x", "1.5", "36501"] {
            assert!(retention_days(bad).is_err(), "{bad}");
        }
        let ctx = egui::Context::default();
        let (mut w, rx) = win(vec![PathBuf::from("C:\\data\\a.txt")]);
        let enter = || vec![egui::Event::Key { key: egui::Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE }];
        w.retention = "lots".into();
        let (open, _) = frame(&mut w, &ctx, enter());
        assert!(open && w.error.as_deref().is_some_and(|e| e.contains("lots")));
        w.retention = "90".into();
        let (open, _) = frame(&mut w, &ctx, enter());
        assert!(!open);
        assert_eq!(rx.recv().unwrap().expect("started").retention_days, 90);
    }

    /// Names for the folder on the tapes: empty is Backup or Archive, `\\`
    /// makes folders, what Windows forbids is refused; where items go.
    #[test]
    fn names_of_the_folder_on_the_tapes() {
        assert_eq!(folder_name("  ", false).unwrap(), "Backup");
        assert_eq!(folder_name("", true).unwrap(), "Archive");
        assert_eq!(folder_name(" Projekty \\ 2026 \\", false).unwrap(), "Projekty\\2026");
        for bad in ["a:b", "x\\\\y", "..", "end.", "q?"] {
            assert!(folder_name(bad, false).is_err(), "{bad}");
        }
        let dir = std::env::temp_dir();
        assert_eq!(target("T", &[dir.join("a.txt"), dir.join("b.txt")]), format!("T\\{}", dir.file_name().unwrap().to_string_lossy()));
        assert_eq!(target("T", &[PathBuf::from("C:\\x\\a"), PathBuf::from("D:\\y\\b")]), "T");
    }

    /// On a small screen the sections scroll and the window fits, with
    /// its buttons.
    #[test]
    fn it_fits_a_small_screen() {
        let ctx = egui::Context::default();
        sal_ui::layout::apply(&ctx);
        let many: Vec<PathBuf> = (0..40).map(|i| PathBuf::from(format!("C:\\data\\f{i}.txt"))).collect();
        let (mut w, _rx) = win(many);
        let mut input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(WIDTH, 600.0))), ..Default::default() };
        input.viewports.insert(egui::ViewportId::ROOT, egui::ViewportInfo { monitor_size: Some(egui::vec2(1366.0, 768.0)), ..Default::default() });
        let out = ctx.run(input, |ctx| assert!(w.show(ctx)));
        let cmds = &out.viewport_output[&egui::ViewportId::ROOT].commands;
        let size = cmds.iter().find_map(|c| if let ViewportCommand::InnerSize(s) = c { Some(*s) } else { None }).expect("sized");
        assert!(size.y <= 768.0 - 80.0, "{size:?}");
    }

    /// Closing it is Cancel; one the program never showed answers
    /// nothing (the form is used instead).
    #[test]
    fn closing_it_cancels() {
        let ctx = egui::Context::default();
        let (mut w, rx) = win(vec![]);
        frame(&mut w, &ctx, vec![]);
        drop(w);
        assert_eq!(rx.recv().unwrap(), None);
        let (w, rx) = win(vec![]);
        drop(w);
        assert!(rx.recv().is_err(), "never shown: no answer");
    }
}
