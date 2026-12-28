use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};

use amulator_manager_core::{
    detect_adb_path, run_doctor, start_device, stop_device, validate_device_with_image,
    CreateDeviceRequest, DeviceConfig, DeviceManager, DeviceProfile, DeviceStatus, DoctorReport,
    ImageConfig, ImageRegistry, ManagerPaths, ManagerSettings, ProfileCatalog,
};
use eframe::egui;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Devices,
    Images,
    Settings,
    Doctor,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WizardStep {
    Profile,
    Image,
    Hardware,
    Review,
}

struct WizardState {
    open: bool,
    step: WizardStep,
    profile_id: String,
    image_id: String,
    ram: String,
    cpus: u8,
    disk_mb: u64,
    gpu_mode: String,
    name: String,
    extra_cmdline: String,
    error: Option<String>,
}

struct EditModal {
    device: DeviceConfig,
    error: Option<String>,
}

struct CloneModal {
    src_id: String,
    src_name: String,
    new_name: String,
    error: Option<String>,
}

struct WorkerProgress {
    label: String,
    done: u64,
    total: u64,
    paused: Option<Arc<AtomicBool>>,
    cancel: Arc<AtomicBool>,
}

enum WorkerEvent {
    Progress {
        label: String,
        done: u64,
        total: u64,
    },
    ImageDone(Result<String, String>),
    DoctorDone(DoctorReport),
}

struct DemoCapture {
    dir: PathBuf,
    step: usize,
    frames_waited: u8,
    requested: bool,
}

struct ManagerApp {
    paths: ManagerPaths,
    settings: ManagerSettings,
    catalog: ProfileCatalog,
    images: Vec<ImageConfig>,
    devices: Vec<DeviceConfig>,
    doctor: Option<DoctorReport>,
    page: Page,
    banner_error: Option<String>,
    banner_info: Option<String>,
    wizard: WizardState,
    edit_modal: Option<EditModal>,
    clone_modal: Option<CloneModal>,
    log_device_id: Option<String>,
    log_text: String,
    last_refresh: Instant,
    worker_rx: Option<Receiver<WorkerEvent>>,
    worker_prog: Option<WorkerProgress>,
    demo: Option<DemoCapture>,
}

impl ManagerApp {
    fn new(cc: &eframe::CreationContext<'_>, demo_dir: Option<PathBuf>) -> Self {
        let paths = if let Some(root) = std::env::var_os("AMULATOR_HOME") {
            ManagerPaths::with_root(root)
        } else {
            ManagerPaths::default_macos()
        };
        let _ = paths.ensure_base_dirs();
        let settings = ManagerSettings::load_or_default(&paths);
        let catalog = ProfileCatalog::load_or_seed(&paths).unwrap_or(ProfileCatalog {
            profiles: Vec::new(),
        });
        let images = ImageRegistry::list(&paths).unwrap_or_default();
        let devices = DeviceManager::list(&paths).unwrap_or_default();

        let default_profile = catalog
            .profiles
            .first()
            .map(|p| p.id.clone())
            .unwrap_or_else(|| "generic-phone".into());
        let default_image = images
            .first()
            .map(|i| i.id.clone())
            .unwrap_or_else(|| "android9".into());

        let doctor = run_doctor(&paths);
        let critical_fail = doctor
            .checks
            .iter()
            .any(|c| !c.ok && !c.name.contains("adb"));

        let app = Self {
            paths,
            settings: settings.clone(),
            catalog,
            images,
            devices,
            doctor: Some(doctor),
            page: if critical_fail && demo_dir.is_none() {
                Page::Doctor
            } else {
                Page::Devices
            },
            banner_error: None,
            banner_info: None,
            wizard: WizardState {
                open: false,
                step: WizardStep::Profile,
                profile_id: default_profile,
                image_id: default_image,
                ram: settings.default_ram,
                cpus: settings.default_cpus,
                disk_mb: 4096,
                gpu_mode: settings.default_gpu,
                name: "My Android".into(),
                extra_cmdline: String::new(),
                error: None,
            },
            edit_modal: None,
            clone_modal: None,
            log_device_id: None,
            log_text: String::new(),
            last_refresh: Instant::now(),
            worker_rx: None,
            worker_prog: None,
            demo: demo_dir.map(|dir| DemoCapture {
                dir,
                step: 0,
                frames_waited: 0,
                requested: false,
            }),
        };
        app.apply_theme(&cc.egui_ctx);
        app
    }

    fn apply_theme(&self, ctx: &egui::Context) {
        match self.settings.theme.as_str() {
            "light" => ctx.set_visuals(egui::Visuals::light()),
            "dark" => ctx.set_visuals(egui::Visuals::dark()),
            _ => {}
        }
    }

    fn reload_data(&mut self) {
        if let Ok(imgs) = ImageRegistry::list(&self.paths) {
            self.images = imgs;
        }
        if let Ok(devs) = DeviceManager::list(&self.paths) {
            self.devices = devs;
        }
        if let Some(ref id) = self.log_device_id {
            if let Ok(p) = DeviceManager::log_file_path(&self.paths, id) {
                if let Ok(txt) = std::fs::read_to_string(p) {
                    let lines: Vec<&str> = txt.lines().collect();
                    let start = lines.len().saturating_sub(200);
                    self.log_text = lines[start..].join("\n");
                }
            }
        }
    }

    fn start_download_image(&mut self, id: String) {
        if self.worker_prog.is_some() {
            return;
        }
        let paused = Arc::new(AtomicBool::new(false));
        let paused_c = paused.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_c = cancel.clone();
        let paths = self.paths.clone();
        let (tx, rx) = mpsc::channel();
        self.worker_rx = Some(rx);
        self.worker_prog = Some(WorkerProgress {
            label: format!("Downloading {id}..."),
            done: 0,
            total: 0,
            paused: Some(paused),
            cancel,
        });
        std::thread::spawn(move || {
            let res = ImageRegistry::download_known(
                &paths,
                &id,
                &paused_c,
                &cancel_c,
                |stage, done, total| {
                    let _ = tx.send(WorkerEvent::Progress {
                        label: stage.to_string(),
                        done,
                        total,
                    });
                },
            );
            let _ = tx.send(WorkerEvent::ImageDone(
                res.map(|i| format!("{} is ready.", i.name))
                    .map_err(|e| format!("{e:#}")),
            ));
        });
    }

    fn start_import_path(&mut self, src: PathBuf) {
        if self.worker_prog.is_some() {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_c = cancel.clone();
        let paths = self.paths.clone();
        let (tx, rx) = mpsc::channel();
        self.worker_rx = Some(rx);
        self.worker_prog = Some(WorkerProgress {
            label: format!("Importing {}...", src.display()),
            done: 0,
            total: 0,
            paused: None,
            cancel,
        });
        std::thread::spawn(move || {
            let res = ImageRegistry::import_from_path(
                &paths,
                &src,
                None,
                &cancel_c,
                |stage, done, total| {
                    let _ = tx.send(WorkerEvent::Progress {
                        label: stage.to_string(),
                        done,
                        total,
                    });
                },
            );
            let _ = tx.send(WorkerEvent::ImageDone(
                res.map(|i| {
                    format!(
                        "Imported '{}' (SHA-256: {}...)",
                        i.name,
                        &i.sha256[..12.min(i.sha256.len())]
                    )
                })
                .map_err(|e| e.to_string()),
            ));
        });
    }

    fn start_doctor_scan(&mut self) {
        if self.worker_prog.is_some() {
            return;
        }
        let paths = self.paths.clone();
        let (tx, rx) = mpsc::channel();
        self.worker_rx = Some(rx);
        self.worker_prog = Some(WorkerProgress {
            label: "Running host checks...".into(),
            done: 0,
            total: 0,
            paused: None,
            cancel: Arc::new(AtomicBool::new(false)),
        });
        std::thread::spawn(move || {
            let rep = run_doctor(&paths);
            let _ = tx.send(WorkerEvent::DoctorDone(rep));
        });
    }

    fn poll_worker(&mut self) {
        let Some(rx) = self.worker_rx.take() else {
            return;
        };
        let mut finished = false;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                WorkerEvent::Progress { label, done, total } => {
                    if let Some(ref mut p) = self.worker_prog {
                        p.label = label;
                        p.done = done;
                        p.total = total;
                    }
                }
                WorkerEvent::ImageDone(res) => {
                    finished = true;
                    match res {
                        Ok(msg) => {
                            self.banner_info = Some(msg);
                            self.banner_error = None;
                        }
                        Err(e) => {
                            self.banner_error = Some(e);
                        }
                    }
                    self.reload_data();
                }
                WorkerEvent::DoctorDone(rep) => {
                    finished = true;
                    self.doctor = Some(rep);
                }
            }
        }
        if finished {
            self.worker_prog = None;
        } else {
            self.worker_rx = Some(rx);
        }
    }

    fn selected_profile(&self) -> Option<&DeviceProfile> {
        self.catalog.find(&self.wizard.profile_id)
    }

    fn selected_image(&self) -> Option<&ImageConfig> {
        self.images.iter().find(|i| i.id == self.wizard.image_id)
    }

    fn open_wizard(&mut self) {
        self.wizard.open = true;
        self.wizard.step = WizardStep::Profile;
        self.wizard.error = None;
        if let Some(p) = self.selected_profile().cloned() {
            self.wizard.ram = p.default_ram.clone();
            self.wizard.cpus = p.default_cpus;
            self.wizard.name = p.model.clone();
        }
    }

    fn step_demo_capture(&mut self, ctx: &egui::Context) {
        let Some(ref mut demo) = self.demo else {
            return;
        };
        // Check if screenshot arrived in ctx.input
        let mut saved_img: Option<Arc<egui::ColorImage>> = None;
        ctx.input(|i| {
            for ev in &i.raw.events {
                if let egui::Event::Screenshot { image, .. } = ev {
                    saved_img = Some(image.clone());
                }
            }
        });
        if let Some(img) = saved_img {
            let names = [
                "devices.png",
                "wizard.png",
                "images.png",
                "settings.png",
                "doctor.png",
                "logs.png",
            ];
            if let Some(fname) = names.get(demo.step) {
                let _ = std::fs::create_dir_all(&demo.dir);
                let path = demo.dir.join(fname);
                let rgba: Vec<u8> = img.pixels.iter().flat_map(|c| c.to_array()).collect();
                let _ = image::save_buffer(
                    &path,
                    &rgba,
                    img.width() as u32,
                    img.height() as u32,
                    image::ColorType::Rgba8,
                );
            }
            demo.step += 1;
            demo.frames_waited = 0;
            demo.requested = false;
        }

        match demo.step {
            0 => {
                self.page = Page::Devices;
                self.wizard.open = false;
                self.log_device_id = None;
            }
            1 => {
                self.page = Page::Devices;
                self.wizard.open = true;
                self.wizard.step = WizardStep::Hardware;
            }
            2 => {
                self.wizard.open = false;
                self.page = Page::Images;
            }
            3 => {
                self.page = Page::Settings;
            }
            4 => {
                self.page = Page::Doctor;
            }
            5 => {
                self.page = Page::Devices;
                self.log_device_id = self.devices.first().map(|d| d.id.clone());
                if self.log_text.is_empty() {
                    self.log_text = "[gpu] active mode: virgl (ANGLE Metal)\n[vmm] 4 vCPUs started\n[adb] forwarding tcp:5555 -> :5555".into();
                }
            }
            _ => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                return;
            }
        }

        demo.frames_waited += 1;
        if demo.frames_waited >= 3 && !demo.requested {
            demo.requested = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
        }
        ctx.request_repaint();
    }
}

impl eframe::App for ManagerApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_worker();
        if self.last_refresh.elapsed() >= Duration::from_secs(1) {
            self.reload_data();
            self.last_refresh = Instant::now();
        }
        if self.worker_prog.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        self.step_demo_capture(ctx);

        egui::TopBottomPanel::top("topbar").show(ctx, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.heading("Amulator");
                ui.separator();
                if ui
                    .selectable_label(self.page == Page::Devices, "Devices")
                    .clicked()
                {
                    self.page = Page::Devices;
                }
                if ui
                    .selectable_label(self.page == Page::Images, "Images")
                    .clicked()
                {
                    self.page = Page::Images;
                }
                if ui
                    .selectable_label(self.page == Page::Settings, "Settings")
                    .clicked()
                {
                    self.page = Page::Settings;
                }
                if ui
                    .selectable_label(self.page == Page::Doctor, "Doctor")
                    .clicked()
                {
                    self.page = Page::Doctor;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("+ New Device").clicked() {
                        self.open_wizard();
                    }
                    let theme_lbl = match self.settings.theme.as_str() {
                        "light" => "Light",
                        "dark" => "Dark",
                        _ => "Auto",
                    };
                    if ui.button(format!("Theme: {theme_lbl}")).clicked() {
                        self.settings.theme = match self.settings.theme.as_str() {
                            "system" => "dark",
                            "dark" => "light",
                            _ => "system",
                        }
                        .to_string();
                        self.apply_theme(ctx);
                        let _ = self.settings.save(&self.paths);
                    }
                });
            });
            ui.add_space(4.0);
        });

        if let Some(ref prog) = self.worker_prog {
            let paused_opt = prog.paused.clone();
            let cancel_flag = prog.cancel.clone();
            let is_paused = paused_opt
                .as_ref()
                .is_some_and(|p| p.load(Ordering::Acquire));
            let label = prog.label.clone();
            let done = prog.done;
            let total = prog.total;
            egui::TopBottomPanel::top("progress_bar").show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(&label);
                    if total > 0 {
                        let frac = (done as f32 / total as f32).clamp(0.0, 1.0);
                        ui.add(egui::ProgressBar::new(frac).show_percentage());
                    } else if !is_paused {
                        ui.spinner();
                    }
                    if let Some(paused_flag) = paused_opt {
                        let btn = if is_paused { "Resume" } else { "Pause" };
                        if ui.button(btn).clicked() {
                            paused_flag.store(!is_paused, Ordering::Release);
                        }
                    }
                    if ui.button("Cancel").clicked() {
                        cancel_flag.store(true, Ordering::Release);
                    }
                });
            });
        }

        if let Some(ref err) = self.banner_error.clone() {
            egui::TopBottomPanel::top("err_banner").show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.colored_label(egui::Color32::from_rgb(239, 68, 68), err);
                    if ui.button("Dismiss").clicked() {
                        self.banner_error = None;
                    }
                });
            });
        } else if let Some(ref info) = self.banner_info.clone() {
            egui::TopBottomPanel::top("info_banner").show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.colored_label(egui::Color32::from_rgb(16, 185, 129), info);
                    if ui.button("Dismiss").clicked() {
                        self.banner_info = None;
                    }
                });
            });
        }

        if let Some(log_id) = self.log_device_id.clone() {
            egui::TopBottomPanel::bottom("log_panel")
                .resizable(true)
                .default_height(180.0)
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.strong(format!("Log: {log_id}"));
                        if ui.button("Refresh").clicked() {
                            self.reload_data();
                        }
                        if ui.button("Close").clicked() {
                            self.log_device_id = None;
                        }
                    });
                    ui.separator();
                    egui::ScrollArea::vertical()
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            ui.monospace(&self.log_text);
                        });
                });
        }

        egui::CentralPanel::default().show(ctx, |ui| match self.page {
            Page::Devices => self.ui_devices(ui),
            Page::Images => self.ui_images(ui),
            Page::Settings => self.ui_settings(ui, ctx),
            Page::Doctor => self.ui_doctor(ui),
        });

        self.ui_wizard(ctx);
        self.ui_edit_modal(ctx);
        self.ui_clone_modal(ctx);
    }
}

impl ManagerApp {
    fn ui_devices(&mut self, ui: &mut egui::Ui) {
        if self.devices.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(60.0);
                    ui.heading("No Android Devices");
                    ui.label("Create a device to pick a phone/tablet profile, Android image, RAM, and storage.");
                    ui.add_space(10.0);
                    if ui.button("+ New Device").clicked() {
                        self.open_wizard();
                    }
                });
            });
            return;
        }

        egui::ScrollArea::vertical().show(ui, |ui| {
            let devs = self.devices.clone();
            ui.horizontal_wrapped(|ui| {
                for dev in devs {
                    let status = DeviceManager::status(&self.paths, &dev.id);
                    let snaps =
                        DeviceManager::list_snapshots(&self.paths, &dev.id).unwrap_or_default();
                    let img_ready = self
                        .images
                        .iter()
                        .find(|i| i.id == dev.image_id)
                        .is_some_and(|i| ImageRegistry::is_ready(&self.paths, i));

                    egui::Frame::group(ui.style())
                        .inner_margin(14.0)
                        .show(ui, |ui| {
                            ui.set_min_width(290.0);
                            ui.set_max_width(320.0);
                            ui.horizontal(|ui| {
                                ui.strong(&dev.name);
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| match status {
                                        DeviceStatus::Stopped => {
                                            ui.label(if img_ready {
                                                "Stopped"
                                            } else {
                                                "Image missing"
                                            });
                                        }
                                        DeviceStatus::Booting { pid } => {
                                            ui.colored_label(
                                                egui::Color32::from_rgb(245, 158, 11),
                                                format!("Booting ({pid})"),
                                            );
                                        }
                                        DeviceStatus::Running { pid } => {
                                            ui.colored_label(
                                                egui::Color32::from_rgb(16, 185, 129),
                                                format!("Running ({pid})"),
                                            );
                                        }
                                    },
                                );
                            });
                            ui.label(format!(
                                "Profile: {}  |  Image: {}",
                                dev.profile_id, dev.image_id
                            ));
                            ui.label(format!(
                                "{} @ {}dpi · {} RAM · {} vCPU · {}",
                                dev.resolution, dev.dpi, dev.ram, dev.cpus, dev.gpu_mode
                            ));
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                if matches!(status, DeviceStatus::Stopped) {
                                    if ui
                                        .add_enabled(img_ready, egui::Button::new("Start"))
                                        .clicked()
                                    {
                                        match start_device(&self.paths, &dev.id, false, None) {
                                            Ok(_) => {
                                                self.log_device_id = Some(dev.id.clone());
                                                self.reload_data();
                                            }
                                            Err(e) => self.banner_error = Some(e.to_string()),
                                        }
                                    }
                                    if let Some(first_snap) = snaps.first() {
                                        if ui
                                            .add_enabled(
                                                img_ready,
                                                egui::Button::new("Quick Start"),
                                            )
                                            .clicked()
                                        {
                                            if let Err(e) = start_device(
                                                &self.paths,
                                                &dev.id,
                                                false,
                                                Some(first_snap),
                                            ) {
                                                self.banner_error = Some(e.to_string());
                                            } else {
                                                self.reload_data();
                                            }
                                        }
                                    }
                                } else if ui.button("Stop").clicked() {
                                    if let Err(e) = stop_device(&self.paths, &dev.id) {
                                        self.banner_error = Some(e.to_string());
                                    }
                                    self.reload_data();
                                }

                                ui.menu_button("More", |ui| {
                                    if ui.button("Edit").clicked() {
                                        self.edit_modal = Some(EditModal {
                                            device: dev.clone(),
                                            error: None,
                                        });
                                        ui.close_menu();
                                    }
                                    if ui
                                        .add_enabled(
                                            matches!(status, DeviceStatus::Stopped),
                                            egui::Button::new("Clone"),
                                        )
                                        .clicked()
                                    {
                                        self.clone_modal = Some(CloneModal {
                                            src_id: dev.id.clone(),
                                            src_name: dev.name.clone(),
                                            new_name: format!("{} Copy", dev.name),
                                            error: None,
                                        });
                                        ui.close_menu();
                                    }
                                    if ui.button("Open Data Folder").clicked() {
                                        if let Ok(dir) = self.paths.device_dir(&dev.id) {
                                            let _ =
                                                std::process::Command::new("open").arg(dir).spawn();
                                        }
                                        ui.close_menu();
                                    }
                                    if ui.button("Show Log").clicked() {
                                        self.log_device_id = Some(dev.id.clone());
                                        self.reload_data();
                                        ui.close_menu();
                                    }
                                    if ui
                                        .add_enabled(
                                            matches!(status, DeviceStatus::Stopped),
                                            egui::Button::new("Delete"),
                                        )
                                        .clicked()
                                    {
                                        if let Err(e) = DeviceManager::delete(&self.paths, &dev.id)
                                        {
                                            self.banner_error = Some(e.to_string());
                                        }
                                        self.reload_data();
                                        ui.close_menu();
                                    }
                                });
                            });
                        });
                }
            });
        });
    }

    fn ui_images(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("Android Images");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled(
                        self.worker_prog.is_none(),
                        egui::Button::new("Import ISO..."),
                    )
                    .clicked()
                {
                    if let Some(path) = rfd::FileDialog::new()
                        .add_filter("Android x86_64 ISO", &["iso"])
                        .pick_file()
                    {
                        self.start_import_path(path);
                    }
                }
                if ui
                    .add_enabled(
                        self.worker_prog.is_none(),
                        egui::Button::new("Import Folder..."),
                    )
                    .clicked()
                {
                    if let Some(path) = rfd::FileDialog::new().pick_folder() {
                        self.start_import_path(path);
                    }
                }
            });
        });
        ui.separator();

        egui::ScrollArea::vertical().show(ui, |ui| {
            let imgs = self.images.clone();
            for mut img in imgs {
                let ready = ImageRegistry::is_ready(&self.paths, &img);
                egui::Frame::group(ui.style())
                    .inner_margin(12.0)
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.strong(&img.name);
                            ui.label(format!("Android {}", img.android_version));
                            if img.experimental {
                                ui.colored_label(
                                    egui::Color32::from_rgb(245, 158, 11),
                                    "experimental",
                                );
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ready {
                                        ui.colored_label(
                                            egui::Color32::from_rgb(16, 185, 129),
                                            "Ready",
                                        );
                                    } else {
                                        ui.label("Not Downloaded");
                                    }
                                },
                            );
                        });
                        if !img.warning.is_empty() {
                            ui.label(&img.warning);
                        }
                        let mb = img.size_bytes / (1024 * 1024);
                        ui.label(format!(
                            "Arch: {} · Min RAM: {} · GPU: {} · Size: {} MiB",
                            img.arch,
                            img.min_ram,
                            img.gpu_modes.join(", "),
                            mb
                        ));
                        if !img.sha256.is_empty() {
                            ui.monospace(format!("SHA-256: {}", img.sha256));
                        }
                        if img.experimental && img.id != "bliss" {
                            ui.horizontal(|ui| {
                                ui.label("Cmdline:");
                                if ui.text_edit_singleline(&mut img.extra_cmdline).changed() {
                                    let _ = img.save(&self.paths);
                                    self.reload_data();
                                }
                            });
                        }
                        ui.horizontal(|ui| {
                            if !ready
                                && !img.source_url.is_empty()
                                && ui
                                    .add_enabled(
                                        self.worker_prog.is_none(),
                                        egui::Button::new("Download & Verify"),
                                    )
                                    .clicked()
                            {
                                self.start_download_image(img.id.clone());
                            }
                            if ui.button("Delete").clicked() {
                                if let Err(e) = ImageRegistry::delete(&self.paths, &img.id) {
                                    self.banner_error = Some(e.to_string());
                                }
                                self.reload_data();
                            }
                        });
                    });
                ui.add_space(6.0);
            }
        });
    }

    fn ui_settings(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.heading("Manager Settings");
        ui.separator();
        egui::Grid::new("settings_grid")
            .num_columns(2)
            .spacing([12.0, 10.0])
            .show(ui, |ui| {
                ui.label("Storage Root:");
                ui.text_edit_singleline(&mut self.settings.storage_root);
                ui.end_row();

                ui.label("ADB Path:");
                ui.horizontal(|ui| {
                    ui.text_edit_singleline(&mut self.settings.adb_path);
                    if ui.button("Detect").clicked() {
                        self.settings.adb_path = detect_adb_path().unwrap_or_default();
                    }
                });
                ui.end_row();

                ui.label("Default GPU:");
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut self.settings.default_gpu, "virgl".into(), "VirGL 3D");
                    ui.selectable_value(
                        &mut self.settings.default_gpu,
                        "software".into(),
                        "Software 2D",
                    );
                });
                ui.end_row();

                ui.label("Default vCPUs:");
                ui.horizontal(|ui| {
                    for c in [2u8, 4, 6, 8] {
                        ui.selectable_value(&mut self.settings.default_cpus, c, format!("{c}"));
                    }
                });
                ui.end_row();

                ui.label("Default RAM:");
                ui.horizontal(|ui| {
                    for r in ["2G", "4G", "6G", "8G"] {
                        ui.selectable_value(&mut self.settings.default_ram, r.into(), r);
                    }
                });
                ui.end_row();

                ui.label("Theme:");
                ui.horizontal(|ui| {
                    for (val, lbl) in [("system", "System"), ("light", "Light"), ("dark", "Dark")] {
                        if ui
                            .selectable_value(&mut self.settings.theme, val.into(), lbl)
                            .changed()
                        {
                            self.apply_theme(ctx);
                        }
                    }
                });
                ui.end_row();
            });
        ui.add_space(12.0);
        if ui.button("Save Settings").clicked() {
            match self.settings.save(&self.paths) {
                Ok(_) => self.banner_info = Some("Settings saved.".into()),
                Err(e) => self.banner_error = Some(e.to_string()),
            }
        }
    }

    fn ui_doctor(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("Host Doctor");
            if ui
                .add_enabled(self.worker_prog.is_none(), egui::Button::new("Re-check"))
                .clicked()
            {
                self.start_doctor_scan();
            }
        });
        ui.separator();
        if let Some(ref rep) = self.doctor {
            for chk in &rep.checks {
                egui::Frame::group(ui.style())
                    .inner_margin(10.0)
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            if chk.ok {
                                ui.colored_label(egui::Color32::from_rgb(16, 185, 129), "PASS");
                            } else {
                                ui.colored_label(egui::Color32::from_rgb(239, 68, 68), "FAIL");
                            }
                            ui.strong(&chk.name);
                            ui.label(&chk.detail);
                        });
                        if !chk.ok {
                            ui.monospace(format!("Fix: {}", chk.fix_hint));
                        }
                    });
                ui.add_space(4.0);
            }
        }
    }

    fn ui_wizard(&mut self, ctx: &egui::Context) {
        if !self.wizard.open {
            return;
        }
        let mut open = true;
        egui::Window::new("New Device Wizard")
            .open(&mut open)
            .resizable(false)
            .default_width(520.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    for (step, lbl) in [
                        (WizardStep::Profile, "1. Profile"),
                        (WizardStep::Image, "2. Image"),
                        (WizardStep::Hardware, "3. Hardware"),
                        (WizardStep::Review, "4. Create"),
                    ] {
                        let _ = ui.selectable_label(self.wizard.step == step, lbl);
                    }
                });
                ui.separator();

                match self.wizard.step {
                    WizardStep::Profile => {
                        ui.label("Select a device identity & screen profile (changes reported properties and resolution, not virtual hardware):");
                        egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
                            for p in &self.catalog.profiles {
                                let sel = self.wizard.profile_id == p.id;
                                if ui
                                    .selectable_label(
                                        sel,
                                        format!(
                                            "{} ({}) — {} @ {}dpi ({} RAM, {} vCPU)",
                                            p.model, p.brand, p.resolution, p.dpi, p.default_ram, p.default_cpus
                                        ),
                                    )
                                    .clicked()
                                {
                                    self.wizard.profile_id = p.id.clone();
                                    self.wizard.ram = p.default_ram.clone();
                                    self.wizard.cpus = p.default_cpus;
                                    self.wizard.name = p.model.clone();
                                }
                            }
                        });
                    }
                    WizardStep::Image => {
                        ui.horizontal(|ui| {
                            ui.label("Select an x86_64 Android image:");
                            if ui.button("Import ISO...").clicked() {
                                if let Some(path) = rfd::FileDialog::new()
                                    .add_filter("Android x86_64 ISO", &["iso"])
                                    .pick_file()
                                {
                                    self.start_import_path(path);
                                }
                            }
                        });
                        for img in &self.images {
                            let ready = ImageRegistry::is_ready(&self.paths, img);
                            let tag = if ready { "Ready" } else { "Not downloaded" };
                            if ui
                                .selectable_label(
                                    self.wizard.image_id == img.id,
                                    format!("{} (Android {}, {tag})", img.name, img.android_version),
                                )
                                .clicked()
                            {
                                self.wizard.image_id = img.id.clone();
                                if img.id == "bliss" && self.wizard.disk_mb < 8192 {
                                    self.wizard.disk_mb = 8192;
                                }
                            }
                        }
                    }
                    WizardStep::Hardware => {
                        if let Some(img) = self.selected_image().cloned() {
                            if !img.warning.is_empty() {
                                ui.colored_label(egui::Color32::from_rgb(245, 158, 11), &img.warning);
                            }
                            ui.horizontal(|ui| {
                                ui.label("RAM:");
                                for r in ["2G", "4G", "6G", "8G"] {
                                    ui.selectable_value(&mut self.wizard.ram, r.into(), r);
                                }
                            });
                            ui.horizontal(|ui| {
                                ui.label("vCPUs:");
                                for c in [2u8, 4, 6, 8] {
                                    ui.selectable_value(&mut self.wizard.cpus, c, format!("{c}"));
                                }
                            });
                            ui.horizontal(|ui| {
                                ui.label("Disk:");
                                for (mb, lbl) in [(4096u64, "4 GB"), (8192, "8 GB"), (16384, "16 GB"), (32768, "32 GB")] {
                                    ui.selectable_value(&mut self.wizard.disk_mb, mb, lbl);
                                }
                            });
                            ui.horizontal(|ui| {
                                ui.label("GPU:");
                                ui.selectable_value(&mut self.wizard.gpu_mode, "virgl".into(), "VirGL 3D");
                                ui.selectable_value(&mut self.wizard.gpu_mode, "software".into(), "Software 2D");
                            });
                            ui.horizontal(|ui| {
                                ui.label("Extra Cmdline:");
                                ui.text_edit_singleline(&mut self.wizard.extra_cmdline);
                            });

                            let check = DeviceConfig {
                                id: "check".into(),
                                name: "check".into(),
                                profile_id: self.wizard.profile_id.clone(),
                                image_id: img.id.clone(),
                                resolution: "1080x1920".into(),
                                dpi: 420,
                                ram: self.wizard.ram.clone(),
                                cpus: self.wizard.cpus,
                                gpu_mode: self.wizard.gpu_mode.clone(),
                                data_disk_size_mb: self.wizard.disk_mb,
                                extra_cmdline: self.wizard.extra_cmdline.clone(),
                                port_forwards: vec![],
                                created_at: 0,
                            };
                            if let Err(e) = validate_device_with_image(&check, &img) {
                                self.wizard.error = Some(e.to_string());
                            } else {
                                self.wizard.error = None;
                            }
                        }
                    }
                    WizardStep::Review => {
                        ui.horizontal(|ui| {
                            ui.label("Device Name:");
                            ui.text_edit_singleline(&mut self.wizard.name);
                        });
                        ui.label(format!(
                            "Profile: {} | Image: {} | RAM: {} | CPUs: {} | Disk: {} MiB | GPU: {}",
                            self.wizard.profile_id,
                            self.wizard.image_id,
                            self.wizard.ram,
                            self.wizard.cpus,
                            self.wizard.disk_mb,
                            self.wizard.gpu_mode
                        ));
                    }
                }

                if let Some(ref err) = self.wizard.error {
                    ui.colored_label(egui::Color32::from_rgb(239, 68, 68), err);
                }

                ui.separator();
                ui.horizontal(|ui| {
                    if self.wizard.step != WizardStep::Profile && ui.button("Back").clicked() {
                        self.wizard.step = match self.wizard.step {
                            WizardStep::Image => WizardStep::Profile,
                            WizardStep::Hardware => WizardStep::Image,
                            WizardStep::Review => WizardStep::Hardware,
                            WizardStep::Profile => WizardStep::Profile,
                        };
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        match self.wizard.step {
                            WizardStep::Review => {
                                if ui.button("Create Device").clicked() {
                                    if let Some(prof) = self.selected_profile().cloned() {
                                        let req = CreateDeviceRequest {
                                            name: self.wizard.name.clone(),
                                            profile_id: prof.id.clone(),
                                            image_id: self.wizard.image_id.clone(),
                                            resolution: None,
                                            dpi: None,
                                            ram: Some(self.wizard.ram.clone()),
                                            cpus: Some(self.wizard.cpus),
                                            gpu_mode: self.wizard.gpu_mode.clone(),
                                            data_disk_size_mb: self.wizard.disk_mb,
                                            extra_cmdline: self.wizard.extra_cmdline.clone(),
                                            port_forwards: Vec::new(),
                                        };
                                        match DeviceManager::create(&self.paths, &prof, req) {
                                            Ok(dev) => {
                                                self.wizard.open = false;
                                                self.banner_info = Some(format!("Created device '{}'", dev.name));
                                                self.reload_data();
                                            }
                                            Err(e) => self.wizard.error = Some(e.to_string()),
                                        }
                                    }
                                }
                            }
                            _ => {
                                let blocked = self.wizard.step == WizardStep::Hardware && self.wizard.error.is_some();
                                if ui.add_enabled(!blocked, egui::Button::new("Next")).clicked() {
                                    self.wizard.step = match self.wizard.step {
                                        WizardStep::Profile => WizardStep::Image,
                                        WizardStep::Image => WizardStep::Hardware,
                                        WizardStep::Hardware => WizardStep::Review,
                                        WizardStep::Review => WizardStep::Review,
                                    };
                                }
                            }
                        }
                    });
                });
            });
        if !open {
            self.wizard.open = false;
        }
    }

    fn ui_edit_modal(&mut self, ctx: &egui::Context) {
        let Some(mut modal) = self.edit_modal.take() else {
            return;
        };
        let mut keep = true;
        let mut close_modal = false;
        egui::Window::new("Edit Device")
            .open(&mut keep)
            .resizable(false)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Name:");
                    ui.text_edit_singleline(&mut modal.device.name);
                });
                ui.horizontal(|ui| {
                    ui.label("Resolution:");
                    ui.text_edit_singleline(&mut modal.device.resolution);
                });
                ui.horizontal(|ui| {
                    ui.label("RAM:");
                    for r in ["2G", "4G", "6G", "8G"] {
                        ui.selectable_value(&mut modal.device.ram, r.into(), r);
                    }
                });
                ui.horizontal(|ui| {
                    ui.label("vCPUs:");
                    for c in [2u8, 4, 6, 8] {
                        ui.selectable_value(&mut modal.device.cpus, c, format!("{c}"));
                    }
                });
                ui.horizontal(|ui| {
                    ui.label("GPU:");
                    ui.selectable_value(&mut modal.device.gpu_mode, "virgl".into(), "VirGL 3D");
                    ui.selectable_value(
                        &mut modal.device.gpu_mode,
                        "software".into(),
                        "Software 2D",
                    );
                });
                ui.horizontal(|ui| {
                    ui.label("Extra Cmdline:");
                    ui.text_edit_singleline(&mut modal.device.extra_cmdline);
                });
                if let Some(ref err) = modal.error {
                    ui.colored_label(egui::Color32::from_rgb(239, 68, 68), err);
                }
                if ui.button("Save").clicked() {
                    let img = self.images.iter().find(|i| i.id == modal.device.image_id);
                    if let Some(i) = img {
                        if let Err(e) = validate_device_with_image(&modal.device, i) {
                            modal.error = Some(e.to_string());
                            return;
                        }
                    }
                    match modal.device.save(&self.paths) {
                        Ok(_) => {
                            self.reload_data();
                            close_modal = true;
                        }
                        Err(e) => modal.error = Some(e.to_string()),
                    }
                }
            });
        if keep && !close_modal {
            self.edit_modal = Some(modal);
        }
    }

    fn ui_clone_modal(&mut self, ctx: &egui::Context) {
        let Some(mut modal) = self.clone_modal.take() else {
            return;
        };
        let mut keep = true;
        egui::Window::new(format!("Clone '{}'", modal.src_name))
            .open(&mut keep)
            .resizable(false)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label("New Name:");
                    ui.text_edit_singleline(&mut modal.new_name);
                });
                if let Some(ref err) = modal.error {
                    ui.colored_label(egui::Color32::from_rgb(239, 68, 68), err);
                }
                if ui.button("Clone").clicked() {
                    match DeviceManager::clone_device(&self.paths, &modal.src_id, &modal.new_name) {
                        Ok(_) => self.reload_data(),
                        Err(e) => modal.error = Some(e.to_string()),
                    }
                }
            });
        if keep && self.clone_modal.is_none() {
            self.clone_modal = Some(modal);
        }
    }
}

fn main() -> eframe::Result<()> {
    let mut demo_dir: Option<PathBuf> = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if a == "--demo-screenshots" {
            demo_dir = args.next().map(PathBuf::from);
        }
    }
    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../assets/app_icon.png"))
        .expect("embedded app_icon.png should be valid");
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([960.0, 660.0])
            .with_min_inner_size([680.0, 480.0])
            .with_icon(icon),
        ..Default::default()
    };
    eframe::run_native(
        "Amulator Manager",
        opts,
        Box::new(move |cc| Ok(Box::new(ManagerApp::new(cc, demo_dir)))),
    )
}
