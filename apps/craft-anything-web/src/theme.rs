//! The page's palette and the few pieces both screens share.
//!
//! A few tokens copied from the desktop app's Studio theme (crates/ui-egui/src/theme.rs), so the
//! phone page looks like the same app without carrying the desktop UI crate.

use egui::{Color32, RichText};

pub const CANVAS: Color32 = Color32::from_rgb(0x0e, 0x0e, 0x0f);
pub const CARD: Color32 = Color32::from_rgb(0x1a, 0x1a, 0x1c);
pub const CARD_BORDER: Color32 = Color32::from_rgb(0x2a, 0x2a, 0x2e);
pub const TEXT: Color32 = Color32::from_rgb(0xec, 0xec, 0xf0);
pub const TEXT_DIM: Color32 = Color32::from_rgb(0xa9, 0xa9, 0xb2);
/// The app colour (getartcraft.com's deep accent), as in the desktop app.
pub const BRAND: Color32 = Color32::from_rgb(0x16, 0x59, 0xc4);
/// The app colour as text on the dark background (getartcraft.com's light accent).
pub const BRAND_INK: Color32 = Color32::from_rgb(0x74, 0xaa, 0xff);
pub const SEEN_IT: Color32 = Color32::from_rgb(0x3f, 0xb2, 0x7f);
pub const WORKED_OUT: Color32 = Color32::from_rgb(0x5b, 0x8d, 0xef);
pub const BEST_GUESS: Color32 = Color32::from_rgb(0xe0, 0xa2, 0x3a);
pub const WARN: Color32 = Color32::from_rgb(0xe0, 0xa2, 0x3a);

pub fn setup(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = CANVAS;
    visuals.window_fill = CARD;
    visuals.override_text_color = Some(TEXT);
    visuals.selection.bg_fill = BRAND;
    visuals.hyperlink_color = BRAND_INK;
    // The desktop app's Studio theme is dark; don't follow the system's light preference.
    ctx.set_theme(egui::ThemePreference::Dark);
    ctx.set_visuals_of(egui::Theme::Dark, visuals);
}

pub fn card(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new().fill(CARD).stroke(egui::Stroke::new(1.0, CARD_BORDER)).corner_radius(12.0).inner_margin(18.0).show(ui, |ui| {
        ui.set_width(ui.available_width());
        add(ui);
    });
}

/// A heading line with the app name and room for a page switch on the right.
pub fn header(ui: &mut egui::Ui, subtitle: &str, switch: &str) -> bool {
    let mut clicked = false;
    ui.horizontal(|ui| {
        ui.label(RichText::new("Craft Anything").size(26.0).strong());
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.button(RichText::new(switch).size(15.0)).clicked() {
                clicked = true;
            }
        });
    });
    ui.label(RichText::new(subtitle).size(17.0).color(TEXT_DIM));
    clicked
}

/// How much of a record was seen, worked out or guessed, as the desktop app says it.
pub fn confidence(confidence: &str) -> (Color32, &'static str) {
    match confidence {
        "observed" => (SEEN_IT, "Seen it"),
        "derived" => (WORKED_OUT, "Worked it out"),
        "inferred" => (BEST_GUESS, "Best guess"),
        _ => (TEXT_DIM, "Reported"),
    }
}

pub fn badge(ui: &mut egui::Ui, text: &str, color: Color32) {
    ui.label(RichText::new(text).size(12.0).color(color));
}
