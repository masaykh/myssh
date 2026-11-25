//! "Browse…" dialog for IAP profiles: pick a project and a VM instead of typing project/zone/name.

use eframe::egui::{self, Color32, RichText};
use iap::gce::InstanceInfo;
use std::future::Future;
use std::sync::mpsc::Receiver;

enum Fetch<T> {
    Loading(Receiver<Result<T, String>>),
    Done(Result<T, String>),
}

impl<T> Fetch<T> {
    fn poll(&mut self) {
        if let Fetch::Loading(rx) = self {
            match rx.try_recv() {
                Ok(r) => *self = Fetch::Done(r),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => *self = Fetch::Done(Err("request failed".into())),
                Err(_) => {}
            }
        }
    }
}

fn spawn<T, F>(rt: &tokio::runtime::Handle, ctx: &egui::Context, f: F) -> Fetch<T>
where
    T: Send + 'static,
    F: Future<Output = anyhow::Result<T>> + Send + 'static,
{
    let (tx, rx) = std::sync::mpsc::channel();
    let ctx = ctx.clone();
    rt.spawn(async move {
        let _ = tx.send(f.await.map_err(|e| format!("{e:#}")));
        ctx.request_repaint();
    });
    Fetch::Loading(rx)
}

pub struct Picker {
    account: Option<String>,
    project: String,
    projects: Fetch<Vec<(String, String)>>,
    instances: Option<Fetch<Vec<InstanceInfo>>>,
    filter: String,
}

/// (project, zone, instance)
pub type Pick = (String, String, String);

impl Picker {
    pub fn new(rt: &tokio::runtime::Handle, ctx: &egui::Context, account: &str, project: &str) -> Self {
        let account = Some(account.trim().to_string()).filter(|a| !a.is_empty());
        let acc = account.clone();
        let projects = spawn(rt, ctx, async move {
            let t = iap::TokenProvider::new(acc, None)?;
            iap::gce::Gce::new(&t).list_projects().await
        });
        let mut p = Self { account, project: String::new(), projects, instances: None, filter: String::new() };
        let project = if project.trim().is_empty() { iap::read_gcloud_config().project.unwrap_or_default() } else { project.trim().to_string() };
        if !project.is_empty() {
            p.load(rt, ctx, project);
        }
        p
    }

    fn load(&mut self, rt: &tokio::runtime::Handle, ctx: &egui::Context, project: String) {
        self.project = project.clone();
        let acc = self.account.clone();
        self.instances = Some(spawn(rt, ctx, async move {
            let t = iap::TokenProvider::new(acc, None)?;
            iap::gce::Gce::new(&t).list_instances(&project).await
        }));
    }

    /// `Some(None)` = closed, `Some(Some(pick))` = chosen.
    pub fn ui(&mut self, ctx: &egui::Context, rt: &tokio::runtime::Handle) -> Option<Option<Pick>> {
        self.projects.poll();
        if let Some(f) = &mut self.instances {
            f.poll();
        }
        let mut result = None;
        let mut open = true;
        let mut switch_to = None;
        egui::Window::new("Choose a VM")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_size([560.0, 420.0])
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Project");
                    let label = if self.project.is_empty() { "choose…".to_string() } else { self.project.clone() };
                    egui::ComboBox::from_id_salt("picker-project").width(300.0).selected_text(label).show_ui(ui, |ui| match &self.projects {
                        Fetch::Loading(_) => {
                            ui.spinner();
                        }
                        Fetch::Done(Err(e)) => {
                            ui.colored_label(Color32::LIGHT_RED, e);
                        }
                        Fetch::Done(Ok(list)) => {
                            for (id, name) in list {
                                if ui.selectable_label(*id == self.project, format!("{id}   {name}")).clicked() {
                                    switch_to = Some(id.clone());
                                }
                            }
                        }
                    });
                    if ui.button("⟳").on_hover_text("Reload instances").clicked() && !self.project.is_empty() {
                        switch_to = Some(self.project.clone());
                    }
                });
                ui.add(egui::TextEdit::singleline(&mut self.filter).hint_text("🔍 filter by name, zone or IP").desired_width(f32::INFINITY));
                ui.separator();
                match &self.instances {
                    None => {
                        ui.weak("Choose a project.");
                    }
                    Some(Fetch::Loading(_)) => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.weak("Listing instances…");
                        });
                    }
                    Some(Fetch::Done(Err(e))) => {
                        ui.colored_label(Color32::LIGHT_RED, e);
                    }
                    Some(Fetch::Done(Ok(list))) => {
                        let f = self.filter.to_lowercase();
                        let shown: Vec<&InstanceInfo> = list
                            .iter()
                            .filter(|i| f.is_empty() || format!("{} {} {}", i.name, i.zone, i.internal_ip).to_lowercase().contains(&f))
                            .collect();
                        if shown.is_empty() {
                            ui.weak("No instances.");
                        }
                        egui::ScrollArea::vertical().auto_shrink([false, true]).show(ui, |ui| {
                            egui::Grid::new("instances").striped(true).num_columns(5).spacing([12.0, 4.0]).show(ui, |ui| {
                                for i in shown {
                                    let running = i.status == "RUNNING";
                                    let r = ui.selectable_label(false, RichText::new(&i.name).strong());
                                    if r.clicked() {
                                        result = Some(Some((self.project.clone(), i.zone.clone(), i.name.clone())));
                                    }
                                    ui.label(&i.zone);
                                    ui.colored_label(if running { Color32::from_rgb(0x6a, 0xc0, 0x6a) } else { Color32::GRAY }, &i.status);
                                    ui.weak(&i.internal_ip);
                                    ui.weak(&i.machine_type);
                                    ui.end_row();
                                }
                            });
                        });
                    }
                }
            });
        if let Some(p) = switch_to {
            self.load(rt, ctx, p);
        }
        if !open {
            result = Some(None);
        }
        result
    }
}
