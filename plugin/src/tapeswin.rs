//! The question of a backup whose tapes are full: every tape in the
//! libraries and drives to tick, those that can't be used greyed out with
//! the reason, and one confirmation for all that have to be formatted. The
//! list is read again while the window is open, so tapes put in show up by
//! themselves. The job's thread waits for the answer.

use std::collections::BTreeSet;
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lto_archive::TapesAnswer;
use sal_plugin_api::{tr, trf, Values};
use sal_window::egui::{self, RichText, ViewportCommand};
use sal_window::{Content, Windows};

use crate::backupwin::{list_box, sure_fill, SURE_TEXT, TO_FORMAT_TEXT};
use crate::ERASE;

const WIDTH: f32 = 760.0;
const HEIGHT: f32 = 560.0;
/// How often the libraries and drives are looked at while it is open.
const LOOK_EVERY: Duration = Duration::from_secs(4);

/// A tape in the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub barcode: String,
    pub label: String,
    /// The catalog is sure about it: shown green.
    pub sure: bool,
    /// It can be ticked.
    pub usable: bool,
    /// It has to be formatted: needs the confirmation.
    pub format: bool,
}

/// What the window shows, written by the job's thread.
#[derive(Debug, Clone, Default)]
pub struct Shown {
    pub rows: Vec<Row>,
    /// Said under the list: a library still reading, an error, a drive
    /// with a tape that can't be identified.
    pub notes: Vec<String>,
}

#[derive(Default)]
struct Shared {
    shown: Shown,
    /// The libraries are scanned again, at the person's word.
    scanning: bool,
    /// The job was cancelled elsewhere: the window goes away.
    closed: bool,
}

enum Msg {
    Answer(TapesAnswer),
    Rescan,
}

struct TapesWin {
    title: String,
    text: String,
    /// Tapes chosen before that weren't used, and why.
    refused: Vec<String>,
    shared: Arc<Mutex<Shared>>,
    ticked: BTreeSet<String>,
    confirm: String,
    tx: Sender<Msg>,
    answered: bool,
    dialog_set: bool,
    /// It was on the screen: going away without an answer stops the backup.
    drawn: bool,
}

impl TapesWin {
    fn new(title: String, text: String, refused: Vec<String>, shared: Arc<Mutex<Shared>>, tx: Sender<Msg>) -> TapesWin {
        TapesWin { title, text, refused, shared, ticked: BTreeSet::new(), confirm: String::new(), tx, answered: false, dialog_set: false, drawn: false }
    }

    fn answer(&mut self, a: TapesAnswer) {
        if !self.answered {
            self.answered = true;
            let _ = self.tx.send(Msg::Answer(a));
        }
    }

    /// The ticked tapes that have to be formatted.
    fn to_format<'a>(&self, rows: &'a [Row]) -> Vec<&'a str> {
        rows.iter().filter(|r| r.format && self.ticked.contains(&r.barcode)).map(|r| r.barcode.as_str()).collect()
    }

    /// What Continue answers; `None` while it can't: nothing is ticked, or
    /// a tape to be formatted isn't confirmed.
    fn choice(&self, rows: &[Row]) -> Option<TapesAnswer> {
        let format = !self.to_format(rows).is_empty();
        if self.ticked.is_empty() || (format && !self.confirm.trim().eq_ignore_ascii_case(ERASE)) {
            return None;
        }
        Some(TapesAnswer::Use { tapes: self.ticked.iter().cloned().collect(), format })
    }
}

impl Drop for TapesWin {
    /// Closed by Esc or the close button, or the plugin stopped.
    fn drop(&mut self) {
        if self.drawn {
            self.answer(TapesAnswer::Stop);
        }
    }
}

impl Content for TapesWin {
    fn title(&self) -> String {
        self.title.clone()
    }

    fn show(&mut self, ctx: &egui::Context) -> bool {
        use sal_ui::layout::{GAP, GAP_SMALL};
        self.drawn = true;
        // the list changes on the job's thread
        ctx.request_repaint_after(Duration::from_millis(500));
        let (shown, scanning, closed) = {
            let s = self.shared.lock().unwrap();
            (s.shown.clone(), s.scanning, s.closed)
        };
        if closed {
            self.answered = true;
            return false;
        }
        if !self.dialog_set {
            self.dialog_set = true;
            ctx.send_viewport_cmd(ViewportCommand::Resizable(true));
            ctx.send_viewport_cmd(ViewportCommand::EnableButtons { close: true, minimized: false, maximize: true });
            ctx.send_viewport_cmd(ViewportCommand::MinInnerSize(egui::vec2(560.0, 420.0)));
            ctx.send_viewport_cmd(ViewportCommand::InnerSize(egui::vec2(WIDTH, HEIGHT)));
        }
        // a tape taken out, or found not to be usable, isn't ticked any more
        self.ticked.retain(|b| shown.rows.iter().any(|r| r.usable && r.barcode == *b));
        let mut go = ctx.input(|i| i.key_pressed(egui::Key::Enter));
        let (mut rescan, mut stop) = (false, false);
        let frame = sal_ui::layout::dialog_frame(&ctx.style());
        egui::TopBottomPanel::bottom("buttons").frame(frame).show_separator_line(false).show(ctx, |ui| {
            for n in &shown.notes {
                ui.label(RichText::new(n).weak());
            }
            let format = self.to_format(&shown.rows);
            if !format.is_empty() {
                ui.add_space(GAP_SMALL);
                ui.label(trf(TO_FORMAT_TEXT, &[("tapes", &format.join(", "))]));
                ui.horizontal(|ui| {
                    ui.label(trf("Type {word} to confirm", &[("word", &ERASE)]));
                    ui.add(sal_ui::layout::text_field(&mut self.confirm).desired_width(120.0));
                });
            }
            sal_ui::layout::before_buttons(ui);
            let ready = !scanning && self.choice(&shown.rows).is_some();
            let buttons = [(tr("Continue"), ready), (tr("Rescan the libraries"), !scanning), (tr("Stop the backup"), true)];
            ui.horizontal(|ui| {
                for (i, (label, enabled)) in buttons.iter().enumerate() {
                    let mut b = egui::Button::new(label.as_str());
                    if i == 0 {
                        let (fill, stroke) = sal_ui::layout::default_button_colors(ui.visuals());
                        b = b.fill(fill).stroke(stroke);
                    }
                    if ui.add_enabled(*enabled, b).clicked() {
                        match i {
                            0 => go = true,
                            1 => rescan = true,
                            _ => stop = true,
                        }
                    }
                }
            });
        });
        egui::CentralPanel::default().frame(frame).show(ctx, |ui| {
            ui.label(RichText::new(&self.text).strong());
            for r in &self.refused {
                ui.label(RichText::new(r).color(ui.visuals().error_fg_color));
            }
            ui.add_space(GAP_SMALL);
            ui.label(tr("Tapes put into a magazine, the mail slot or a drive show up here by themselves. If they don't, use Rescan the libraries."));
            ui.add_space(GAP);
            let height = (ui.available_height() - 2.0 * GAP).max(80.0);
            list_box(ui, "tapes", height, |ui| {
                if shown.rows.is_empty() {
                    ui.label(RichText::new(tr("No tape is in a library or drive now.")).weak());
                }
                for r in &shown.rows {
                    let mut on = self.ticked.contains(&r.barcode);
                    let green = r.sure && r.usable;
                    let fill = if green { sure_fill(ui.visuals().dark_mode) } else { egui::Color32::TRANSPARENT };
                    let changed = egui::Frame::none()
                        .fill(fill)
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            let c = ui.add_enabled(r.usable, egui::Checkbox::new(&mut on, r.label.as_str()));
                            let c = if green { c.on_hover_text(tr(SURE_TEXT)) } else { c };
                            c.changed()
                        })
                        .inner;
                    if changed && on {
                        self.ticked.insert(r.barcode.clone());
                    } else if changed {
                        self.ticked.remove(&r.barcode);
                    }
                }
            });
        });
        if rescan {
            self.shared.lock().unwrap().scanning = true;
            let _ = self.tx.send(Msg::Rescan);
        }
        if stop {
            self.answer(TapesAnswer::Stop);
            return false;
        }
        if go && !scanning {
            if let Some(a) = self.choice(&shown.rows) {
                self.answer(a);
                return false;
            }
        }
        true
    }
}

/// What the question asks: its texts, and the tapes at first.
pub struct Question {
    pub title: String,
    pub text: String,
    pub refused: Vec<String>,
    pub first: Shown,
}

/// Show the tapes and wait for the choice, reading them again with `read`
/// (`true`: the libraries scan first) meanwhile; `cancelled`: the job was
/// stopped elsewhere. `None` when the program can't show the plugin's
/// windows.
pub fn ask(windows: &Windows, look: Values, q: Question, read: &dyn Fn(bool) -> Shown, cancelled: &dyn Fn() -> bool) -> Option<TapesAnswer> {
    let (tx, rx) = channel();
    let shared = Arc::new(Mutex::new(Shared { shown: q.first, ..Shared::default() }));
    let theirs = shared.clone();
    let (title, text, refused) = (q.title, q.text, q.refused);
    let make: sal_window::Make = Box::new(move || Box::new(TapesWin::new(title, text, refused, theirs, tx)));
    windows.open(make, look).ok()?;
    let mut looked = Instant::now();
    loop {
        match rx.recv_timeout(Duration::from_millis(300)) {
            Ok(Msg::Answer(a)) => return Some(a),
            Ok(Msg::Rescan) => {
                let shown = read(true);
                let mut s = shared.lock().unwrap();
                s.shown = shown;
                s.scanning = false;
                looked = Instant::now();
            }
            // gone without ever being shown
            Err(RecvTimeoutError::Disconnected) => return None,
            Err(RecvTimeoutError::Timeout) => {}
        }
        if cancelled() {
            shared.lock().unwrap().closed = true;
            return Some(TapesAnswer::Stop);
        }
        if looked.elapsed() >= LOOK_EVERY {
            let shown = read(false);
            shared.lock().unwrap().shown = shown;
            looked = Instant::now();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::Receiver;

    fn row(b: &str, usable: bool, format: bool) -> Row {
        Row { barcode: b.into(), label: b.into(), sure: false, usable, format }
    }

    fn win() -> (TapesWin, Arc<Mutex<Shared>>, Receiver<Msg>) {
        let (tx, rx) = channel();
        let rows = vec![row("EMPTY1L5", true, false), row("BLANK1L5", true, true), row("BLANK2L5", true, true), row("FULL01L5", false, false)];
        let shared = Arc::new(Mutex::new(Shared { shown: Shown { rows, notes: Vec::new() }, ..Shared::default() }));
        (TapesWin::new("Back up to tapes".into(), "full".into(), Vec::new(), shared.clone(), tx), shared, rx)
    }

    /// A frame with Enter pressed: whether the window stays open.
    fn enter(w: &mut TapesWin, ctx: &egui::Context) -> bool {
        let key = egui::Event::Key { key: egui::Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE };
        let input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(WIDTH, HEIGHT))), events: vec![key], ..Default::default() };
        let mut open = true;
        let _ = ctx.run(input, |ctx| open = w.show(ctx));
        open
    }

    fn answer(rx: &Receiver<Msg>) -> Option<TapesAnswer> {
        match rx.try_recv() {
            Ok(Msg::Answer(a)) => Some(a),
            _ => None,
        }
    }

    /// Enter does nothing until a tape is ticked; an empty LTFS tape goes
    /// on at once, blank ones after one confirmation for all.
    #[test]
    fn blank_tapes_need_one_confirmation() {
        let ctx = egui::Context::default();
        sal_ui::layout::apply(&ctx);
        let (mut w, _, rx) = win();
        assert!(enter(&mut w, &ctx), "nothing ticked");
        w.ticked.insert("EMPTY1L5".into());
        assert!(!enter(&mut w, &ctx));
        assert_eq!(answer(&rx), Some(TapesAnswer::Use { tapes: vec!["EMPTY1L5".into()], format: false }));
        let (mut w, _, rx) = win();
        w.ticked.extend(["BLANK1L5".to_string(), "BLANK2L5".to_string()]);
        assert!(enter(&mut w, &ctx), "not confirmed");
        w.confirm = "eras".into();
        assert!(enter(&mut w, &ctx) && answer(&rx).is_none());
        w.confirm = " erase ".into();
        assert!(!enter(&mut w, &ctx));
        assert_eq!(answer(&rx), Some(TapesAnswer::Use { tapes: vec!["BLANK1L5".into(), "BLANK2L5".into()], format: true }));
    }

    /// The list read again: ticks stay on tapes still usable, the others
    /// lose them; a greyed one can't be chosen.
    #[test]
    fn ticks_follow_the_tapes() {
        let ctx = egui::Context::default();
        sal_ui::layout::apply(&ctx);
        let (mut w, shared, rx) = win();
        w.ticked.extend(["EMPTY1L5".to_string(), "BLANK1L5".to_string(), "FULL01L5".to_string()]);
        shared.lock().unwrap().shown.rows = vec![row("EMPTY1L5", true, false), row("FRESH1L5", true, true), row("FULL01L5", false, false)];
        assert!(!enter(&mut w, &ctx), "nothing left to confirm");
        assert_eq!(answer(&rx), Some(TapesAnswer::Use { tapes: vec!["EMPTY1L5".into()], format: false }));
    }

    /// Closing it stops the backup; one never shown answers nothing; a job
    /// cancelled elsewhere closes it.
    #[test]
    fn closing_it_stops_the_backup() {
        let ctx = egui::Context::default();
        let (mut w, _, rx) = win();
        assert!(enter(&mut w, &ctx));
        drop(w);
        assert_eq!(answer(&rx), Some(TapesAnswer::Stop));
        let (w, _, rx) = win();
        drop(w);
        assert!(matches!(rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Disconnected)));
        let (mut w, shared, _rx) = win();
        shared.lock().unwrap().closed = true;
        assert!(!enter(&mut w, &ctx));
    }
}
