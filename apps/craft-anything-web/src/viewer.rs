//! The page: a welcome screen, drag and drop (and an Open button), then the answer.

use crate::theme::{BEST_GUESS, BRAND_INK, TEXT_DIM, card, confidence};
use crate::triage::{Look, MAX_BYTES, look};
use craft_anything_evidence::Confidence;
use egui::RichText;
#[allow(clippy::disallowed_types)] // The browser has one thread: nothing can wait here.
use std::sync::{Arc, Mutex, PoisonError};

/// A file handed over from outside a frame (the browser's file picker).
/// A file (name and contents), or a plain message saying why it couldn't be read.
#[allow(clippy::disallowed_types)]
pub type Inbox = Arc<Mutex<Option<Result<(String, Vec<u8>), String>>>>;

pub struct Viewer {
    look: Option<Look>,
    error: Option<String>,
    inbox: Inbox,
    /// Opens the browser's file picker; its result arrives in `inbox`.
    open: Box<dyn Fn()>,
    /// Reads a dropped file (asynchronously in the browser); its contents arrive in `inbox`.
    read_drop: Box<dyn Fn(egui::DroppedFileHandle)>,
}

impl Viewer {
    pub fn new(inbox: Inbox, open: Box<dyn Fn()>, read_drop: Box<dyn Fn(egui::DroppedFileHandle)>) -> Self {
        Viewer { look: None, error: None, inbox, open, read_drop }
    }

    fn take(&mut self, name: String, bytes: &[u8]) {
        if bytes.len() > MAX_BYTES {
            self.error = Some(format!("{name} is larger than {} MB, which is more than the web viewer reads.", MAX_BYTES / (1024 * 1024)));
            return;
        }
        self.error = None;
        self.look = Some(look(&name, bytes));
    }

    /// Draw the page; `true` when the person asked for the session screen.
    pub fn ui(&mut self, ui: &mut egui::Ui) -> bool {
        let ctx = ui.ctx().clone();
        let dropped = ctx.input_mut(|i| std::mem::take(&mut i.raw.dropped_files));
        if let Some(f) = dropped.into_iter().next() {
            (self.read_drop)(f);
        }
        let picked = self.inbox.lock().unwrap_or_else(PoisonError::into_inner).take();
        match picked {
            Some(Ok((name, bytes))) => self.take(name, &bytes),
            Some(Err(e)) => self.error = Some(e),
            None => {}
        }
        let hovering = ctx.input(|i| !i.raw.hovered_files.is_empty());
        let mut go_session = false;

        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                ui.set_max_width(ui.available_width().min(860.0));
                ui.add_space(24.0);
                go_session = crate::theme::header(ui, "Look at a file", "My session");
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Drop a file to see what it is.").size(17.0).color(TEXT_DIM));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button(RichText::new("Open a file…").size(15.0)).clicked() {
                            (self.open)();
                        }
                    });
                });
                ui.add_space(16.0);
                if hovering {
                    card(ui, |ui| {
                        ui.label(RichText::new("Let go to look at it").size(18.0).color(BRAND_INK));
                    });
                } else if let Some(e) = &self.error {
                    card(ui, |ui| {
                        ui.label(RichText::new(e).color(BEST_GUESS));
                    });
                } else if let Some(l) = &self.look {
                    show_look(ui, l);
                } else {
                    card(ui, |ui| {
                        ui.label(
                            "Drop a program, app, library or any file here. Craft Anything tells you what it is, what it runs on and what it was made with.",
                        );
                        ui.add_space(6.0);
                        ui.label(RichText::new("Everything happens in this page: your file is never uploaded.").color(TEXT_DIM));
                    });
                }
                ui.add_space(16.0);
                ui.label(
                    RichText::new(
                        "This is the small web version. The desktop app does much more: disassembly, functions and call graphs, \
                         JavaScript and Electron apps, Android, websites, devices, and an AI that explains what it finds.",
                    )
                    .color(TEXT_DIM),
                );
                ui.hyperlink_to("Get the desktop app", "https://github.com/storytold/craft-anything/releases/latest");
            });
        });
        go_session
    }
}

fn show_look(ui: &mut egui::Ui, l: &Look) {
    card(ui, |ui| {
        ui.label(RichText::new(&l.file_name).size(18.0).strong());
        let (color, label) = confidence(match l.confidence {
            Confidence::Observed => "observed",
            Confidence::Derived => "derived",
            Confidence::Inferred => "inferred",
        });
        ui.label(RichText::new(label).color(color).small());
        ui.add_space(6.0);
        ui.label(RichText::new(&l.summary).size(15.0));
        ui.add_space(10.0);
        egui::Grid::new("facts").num_columns(2).spacing([16.0, 6.0]).striped(true).show(ui, |ui| {
            for (k, v) in &l.facts {
                ui.label(RichText::new(k).color(TEXT_DIM));
                ui.add(egui::Label::new(RichText::new(v).monospace()).wrap());
                ui.end_row();
            }
        });
        if !l.limitations.is_empty() {
            ui.add_space(10.0);
            ui.label(RichText::new("What this can't tell you").color(TEXT_DIM));
            for m in &l.limitations {
                ui.label(format!("• {m}"));
            }
        }
        if !l.details.is_empty() {
            ui.add_space(10.0);
            egui::CollapsingHeader::new("All details (JSON)").show(ui, |ui| {
                ui.add(egui::Label::new(RichText::new(&l.details).monospace().size(12.0)).wrap());
            });
        }
    });
}
