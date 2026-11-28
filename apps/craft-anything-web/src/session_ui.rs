//! The phone screens: what the person is being asked, and what the daemon has open.
//!
//! Everything here is drawn from [`Client`]'s last snapshot; nothing reads the computer directly.
//! Buttons send one command and disable until its answer arrives, so a slow link can't double-send.

use crate::client::{Answer, Client, Request, Status, Transport, View};
use crate::theme::{BEST_GUESS, BRAND, BRAND_INK, CARD, CARD_BORDER, SEEN_IT, TEXT_DIM, WARN, badge, card, confidence};
use egui::RichText;
use std::collections::HashMap;
use std::time::Duration;

/// Makes a transport for a daemon address; the browser passes its WebSocket, the probe its own.
pub type Connector = Box<dyn Fn(&str) -> Box<dyn Transport>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Questions,
    Session,
}

pub struct SessionApp {
    url: String,
    url_edit: String,
    client: Option<Client>,
    connect: Connector,
    tab: Tab,
    /// Typed answers, by card id, kept while the person types.
    drafts: HashMap<String, String>,
    /// "Always allow this kind" per approval card.
    always: HashMap<String, bool>,
    go_file: bool,
    /// Whether the first ready frame has chosen a tab: a waiting question opens on Questions.
    landed: bool,
}

impl SessionApp {
    /// `connect` makes a transport for a URL; the browser passes its WebSocket, the probe its own.
    pub fn new(url: impl Into<String>, connect: Connector) -> Self {
        let url = url.into();
        let mut app = SessionApp {
            url_edit: url.clone(),
            url,
            client: None,
            connect,
            tab: Tab::Session,
            drafts: HashMap::new(),
            always: HashMap::new(),
            go_file: false,
            landed: false,
        };
        app.open();
        app
    }

    fn open(&mut self) {
        self.client = Some(Client::new(self.url.clone(), (self.connect)(&self.url)));
    }

    /// Draw the screens; `true` when the person asked for the file viewer.
    pub fn ui(&mut self, ui: &mut egui::Ui) -> bool {
        let now = ui.input(|i| i.time);
        if let Some(client) = &mut self.client {
            client.poll(now);
        }
        // Keep the clock running so the next poll happens even without input.
        ui.ctx().request_repaint_after(Duration::from_millis(400));
        self.go_file = false;

        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                ui.set_max_width(ui.available_width().min(860.0));
                // A phone page: every control is a thumb's size, not a mouse pointer's.
                ui.spacing_mut().interact_size.y = 34.0;
                ui.add_space(18.0);
                if crate::theme::header(ui, "Your session on this computer", "Look at a file") {
                    self.go_file = true;
                }
                self.connection(ui);

                let ready = self.client.as_ref().is_some_and(Client::is_ready);
                // Land on Questions only once the inbox has answered: the first ready frame
                // usually comes before the card list does.
                if ready && !self.landed && self.client.as_ref().is_some_and(|c| c.inbox_data.is_some()) {
                    self.landed = true;
                    if self.pending_count() > 0 {
                        self.tab = Tab::Questions;
                    }
                }
                if ready {
                    ui.add_space(10.0);
                    let pending = self.pending_count();
                    ui.horizontal(|ui| {
                        ui.selectable_value(&mut self.tab, Tab::Questions, format!("Questions ({pending})"));
                        ui.selectable_value(&mut self.tab, Tab::Session, "Session");
                    });
                    ui.add_space(8.0);
                }
                match self.tab {
                    Tab::Questions => self.questions(ui, now),
                    Tab::Session => self.session(ui),
                }
                ui.add_space(24.0);
            });
        });
        self.go_file
    }

    fn pending_count(&self) -> u64 {
        self.client.as_ref().and_then(|c| c.inbox_data.as_ref()).map(|i| i.pending_count).unwrap_or(0)
    }

    /// The connection line, and the address to change when it can't connect.
    fn connection(&mut self, ui: &mut egui::Ui) {
        let status = self.client.as_ref().map(|c| c.status.clone()).unwrap_or(Status::Closed("not connected".into()));
        let (color, label) = match &status {
            Status::Connecting => (WARN, "Connecting…".to_string()),
            Status::Open if self.client.as_ref().is_some_and(Client::is_ready) => (SEEN_IT, "Connected".to_string()),
            Status::Open => (WARN, "Connected, starting…".to_string()),
            Status::Closed(why) => (BEST_GUESS, format!("Not connected — {why}")),
        };
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("●").color(color));
            ui.label(RichText::new(label).color(color).size(13.0));
            if ui.small_button("Reconnect").clicked() {
                self.url = self.url_edit.clone();
                self.open();
            }
        });
        if matches!(status, Status::Connecting | Status::Open) {
            return;
        }
        card(ui, |ui| {
            ui.label("The daemon that runs the engine on this computer must be started first:");
            ui.add(egui::Label::new(RichText::new("craft-anything-cli serve --inbox <project>/inbox").monospace().size(12.0)).wrap());
            ui.add_space(8.0);
            ui.label(RichText::new("Address of the daemon's WebSocket").color(TEXT_DIM).size(12.0));
            ui.horizontal(|ui| {
                let edit = ui.add(egui::TextEdit::singleline(&mut self.url_edit).desired_width(f32::INFINITY));
                if edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    self.url = self.url_edit.clone();
                    self.open();
                }
            });
            if ui.button("Connect").clicked() {
                self.url = self.url_edit.clone();
                self.open();
            }
        });
    }

    fn questions(&mut self, ui: &mut egui::Ui, now: f64) {
        let Some(client) = &self.client else { return };
        if let Some(error) = &client.inbox_error {
            ui.add_space(8.0);
            card(ui, |ui| {
                ui.label(RichText::new("This daemon can't show questions.").color(BEST_GUESS).size(15.0));
                ui.label(RichText::new(error.one_line()).size(13.0));
            });
        }
        if let Some(note) = client.recent_note(now) {
            ui.add_space(8.0);
            ui.label(RichText::new(note).color(SEEN_IT).size(13.0));
        }
        let Some(inbox) = &client.inbox_data else { return };
        if inbox.pending.is_empty() {
            ui.add_space(8.0);
            card(ui, |ui| {
                ui.label(RichText::new("Nothing is waiting for you.").size(16.0));
                ui.add_space(4.0);
                ui.label(RichText::new("Questions and approval requests show up here while work runs on the computer.").color(TEXT_DIM).size(13.0));
            });
        }
        let mut answers: Vec<(Request, Answer)> = Vec::new();
        for request in &inbox.pending {
            ui.add_space(10.0);
            card(ui, |ui| {
                let kind = if request.is_approval() { "Approval" } else { "Question" };
                ui.horizontal_wrapped(|ui| {
                    badge(ui, kind.to_uppercase().as_str(), if request.is_approval() { WARN } else { BRAND_INK });
                    if let Some(action) = &request.action {
                        badge(ui, action.as_str(), TEXT_DIM);
                    }
                });
                ui.label(RichText::new(&request.title).size(17.0).strong());
                if !request.detail.is_empty() {
                    ui.label(RichText::new(&request.detail).color(TEXT_DIM).size(13.0));
                }
                ui.add_space(10.0);
                let busy = client.answering(&request.id);
                if request.is_approval() {
                    let always = self.always.entry(request.id.clone()).or_default();
                    ui.checkbox(always, RichText::new("Always allow this kind of action").size(13.0));
                    ui.add_space(4.0);
                    let half = (ui.available_width() - ui.spacing().item_spacing.x) / 2.0;
                    ui.horizontal(|ui| {
                        if ui.add_enabled(!busy, egui::Button::new(RichText::new("Allow").size(15.0)).min_size(egui::vec2(half, 36.0))).clicked() {
                            answers.push((request.clone(), Answer { allow: Some(true), always: *always, ..Default::default() }));
                        }
                        if ui.add_enabled(!busy, egui::Button::new(RichText::new("Don't allow").size(15.0)).min_size(egui::vec2(half, 36.0))).clicked() {
                            answers.push((request.clone(), Answer { allow: Some(false), always: false, ..Default::default() }));
                        }
                    });
                } else {
                    let width = ui.available_width();
                    for choice in &request.choices {
                        if ui.add_enabled(!busy, egui::Button::new(RichText::new(choice).size(15.0)).min_size(egui::vec2(width, 36.0))).clicked() {
                            answers.push((request.clone(), Answer { choice: Some(choice.clone()), ..Default::default() }));
                        }
                    }
                    if request.allow_text || request.choices.is_empty() {
                        let draft = self.drafts.entry(request.id.clone()).or_default();
                        ui.add(egui::TextEdit::multiline(draft).hint_text("Type an answer…").desired_rows(2).desired_width(f32::INFINITY));
                        if ui
                            .add_enabled(!busy && !draft.trim().is_empty(), egui::Button::new("Send").min_size(egui::vec2(ui.available_width(), 34.0)))
                            .clicked()
                        {
                            answers.push((request.clone(), Answer { text: Some(draft.trim().to_string()), ..Default::default() }));
                            draft.clear();
                        }
                    }
                }
                if busy {
                    ui.label(RichText::new("Sending…").color(TEXT_DIM).size(12.0));
                }
            });
        }
        if !inbox.activity.is_empty() {
            ui.add_space(14.0);
            ui.label(RichText::new("What the build is doing").color(TEXT_DIM).size(13.0));
            for line in inbox.activity.iter().rev().take(4) {
                ui.label(RichText::new(format!("• {}", line.line)).size(13.0));
            }
        }
        if let Some(client) = &mut self.client {
            for (request, answer) in answers {
                client.answer(&request, &answer, now);
            }
        }
    }

    fn session(&mut self, ui: &mut egui::Ui) {
        let mut go_questions = false;
        if let Some(client) = &self.client {
            let waiting = client.inbox_data.as_ref().map(|i| i.pending_count).unwrap_or(0);
            if let Some(view) = &client.view_data {
                show_view(ui, view);
            } else if waiting > 0 {
                card(ui, |ui| {
                    ui.label(RichText::new("A question is waiting for you.").size(16.0));
                    ui.add_space(4.0);
                    ui.label(RichText::new("The engine is paused until it is answered, so this screen can't read the session yet.").color(TEXT_DIM).size(13.0));
                    ui.add_space(8.0);
                    if ui.add(egui::Button::new(RichText::new("Answer it").size(15.0)).min_size(egui::vec2(ui.available_width(), 36.0))).clicked() {
                        go_questions = true;
                    }
                });
            } else if let Some(error) = &client.view_error {
                ui.add_space(8.0);
                card(ui, |ui| {
                    ui.label(RichText::new("Couldn't read the session.").color(BEST_GUESS).size(15.0));
                    ui.label(RichText::new(error.one_line()).size(13.0));
                    ui.add_space(4.0);
                    ui.label(RichText::new("A tool that is running holds the session; this refreshes when it is free.").color(TEXT_DIM).size(12.0));
                });
            } else {
                ui.add_space(8.0);
                ui.label(RichText::new("Reading the session…").color(TEXT_DIM));
            }
        }
        if go_questions {
            self.tab = Tab::Questions;
        }
    }
}

fn show_view(ui: &mut egui::Ui, view: &View) {
    if let Some(project) = &view.project {
        ui.add_space(6.0);
        ui.label(RichText::new(&project.name).size(20.0).strong());
        ui.add(egui::Label::new(RichText::new(&project.path).monospace().size(11.0).color(TEXT_DIM)).wrap());
    }
    ui.add_space(6.0);
    ui.horizontal_wrapped(|ui| {
        let (room, color) = if view.clean_room { ("Clean room", SEEN_IT) } else { ("Deep mode", WARN) };
        badge(ui, room, color);
        badge(ui, &format!("{} evidence", view.evidence_records), TEXT_DIM);
        if view.evidence_not_loaded > 0 {
            badge(ui, &format!("{} on disk", view.evidence_not_loaded), TEXT_DIM);
        }
        badge(ui, &format!("{} open question{}", view.unknowns, if view.unknowns == 1 { "" } else { "s" }), TEXT_DIM);
        badge(ui, &format!("{} finding{}", view.findings.len(), if view.findings.len() == 1 { "" } else { "s" }), TEXT_DIM);
    });

    ui.add_space(10.0);
    if view.targets.is_empty() {
        card(ui, |ui| {
            ui.label(RichText::new("Nothing is open yet.").size(16.0));
            ui.add_space(4.0);
            ui.label(RichText::new("Open a file or app in Craft Anything on the computer; it shows up here.").color(TEXT_DIM).size(13.0));
        });
    } else {
        for target in &view.targets {
            let active = view.active.as_deref() == Some(target.target_id.as_str());
            ui.add_space(6.0);
            egui::Frame::new().fill(CARD).stroke(egui::Stroke::new(1.0, if active { BRAND } else { CARD_BORDER })).corner_radius(10.0).inner_margin(12.0).show(
                ui,
                |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        if active {
                            ui.label(RichText::new("●").color(BRAND_INK));
                        }
                        ui.label(RichText::new(&target.name).strong().size(15.0));
                        if active {
                            badge(ui, "active", BRAND_INK);
                        }
                        badge(ui, &human_bytes(target.bytes), TEXT_DIM);
                        if target.raw {
                            badge(ui, "raw file", TEXT_DIM);
                        }
                    });
                    ui.add(egui::Label::new(RichText::new(&target.description).color(TEXT_DIM).size(12.0)).wrap());
                },
            );
        }
    }

    if !view.findings.is_empty() {
        ui.add_space(14.0);
        ui.label(RichText::new("Findings").color(TEXT_DIM).size(13.0));
        for finding in &view.findings {
            ui.add_space(6.0);
            card(ui, |ui| {
                let (color, label) = confidence(&finding.confidence);
                badge(ui, label, color);
                ui.label(RichText::new(&finding.statement).size(14.0));
            });
        }
    }

    if !view.unknown_list.is_empty() {
        ui.add_space(14.0);
        ui.label(RichText::new("Open questions").color(TEXT_DIM).size(13.0));
        for unknown in view.unknown_list.iter().take(8) {
            ui.add_space(4.0);
            ui.label(RichText::new(format!("• {}", unknown.question)).size(13.0));
            ui.label(RichText::new(format!("  {} · {}", unknown.domain, unknown.status)).color(TEXT_DIM).size(11.0));
        }
    }

    if !view.ledger.is_empty() {
        ui.add_space(14.0);
        ui.label(RichText::new("Latest evidence").color(TEXT_DIM).size(13.0));
        for evidence in view.ledger.iter().take(8) {
            ui.add_space(6.0);
            egui::Frame::new().fill(CARD).corner_radius(8.0).inner_margin(10.0).show(ui, |ui| {
                ui.set_width(ui.available_width());
                let (color, label) = confidence(&evidence.confidence);
                ui.horizontal_wrapped(|ui| {
                    badge(ui, label, color);
                    ui.label(RichText::new(&evidence.operation).monospace().size(12.0).color(TEXT_DIM));
                });
                if !evidence.summary.is_empty() {
                    ui.label(RichText::new(&evidence.summary).size(13.0));
                }
            });
        }
    }
    ui.add_space(10.0);
    ui.label(RichText::new("This page reads the daemon; the engine and your files stay on the computer.").color(TEXT_DIM).size(11.0));
}

fn human_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let n = bytes as f64;
    if n >= GB {
        format!("{:.1} GB", n / GB)
    } else if n >= MB {
        format!("{:.1} MB", n / MB)
    } else if n >= KB {
        format!("{:.1} KB", n / KB)
    } else {
        format!("{bytes} B")
    }
}
