#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use eframe::egui;

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("myssh")
            .with_inner_size([1100.0, 700.0])
            .with_min_inner_size([480.0, 320.0]),
        ..Default::default()
    };
    eframe::run_native("myssh", options, Box::new(|_cc| Ok(Box::new(App::default()))))
}

struct Tab {
    title: String,
}

#[derive(Default)]
struct App {
    tabs: Vec<Tab>,
    active: usize,
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            ui.label(format!("{} session(s)", self.tabs.len()));
        });

        egui::SidePanel::left("sessions").resizable(true).default_width(220.0).show(ctx, |ui| {
            ui.heading("Sessions");
            ui.separator();
            if ui.button("➕ New tab").clicked() {
                self.tabs.push(Tab { title: format!("session {}", self.tabs.len() + 1) });
                self.active = self.tabs.len() - 1;
            }
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            let mut close = None;
            ui.horizontal(|ui| {
                for (i, t) in self.tabs.iter().enumerate() {
                    if ui.selectable_label(i == self.active, &t.title).clicked() {
                        self.active = i;
                    }
                    if ui.small_button("✕").clicked() {
                        close = Some(i);
                    }
                }
            });
            if let Some(i) = close {
                self.tabs.remove(i);
                self.active = self.active.min(self.tabs.len().saturating_sub(1));
            }
            ui.separator();
            if self.tabs.is_empty() {
                ui.centered_and_justified(|ui| ui.label("No open sessions"));
            } else {
                ui.label("terminal goes here (M2)");
            }
        });
    }
}
