#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod benchmark;
mod image_engine;
mod processor;
mod settings;

use eframe::egui;
use rfd::FileDialog;
use std::env;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::thread;

use processor::{ComicProcessor, ProcessorContext, ProgressReport};
use settings::AppSettings;

use egui::{Color32, RichText, Stroke, vec2};

const ACCENT: Color32 = Color32::from_rgb(99, 222, 189);
const BG_SIDE: Color32 = Color32::from_rgb(24, 31, 43);
const BG_CENTRAL: Color32 = Color32::from_rgb(16, 22, 32);
const CARD_FILL: Color32 = Color32::from_rgb(26, 35, 48);
const CARD_STROKE: Color32 = Color32::from_rgb(51, 65, 83);
const TEXT_MAIN: Color32 = Color32::from_rgb(230, 237, 247);
const TEXT_WEAK: Color32 = Color32::from_rgb(162, 178, 200);
const LOG_ERROR: Color32 = Color32::from_rgb(255, 142, 137);
const LOG_WARN: Color32 = Color32::from_rgb(255, 199, 110);

fn main() -> Result<(), eframe::Error> {
    // Headless benchmark mode: `comic_converter.exe --benchmark <sources...> [options]`
    // Runs without the GUI so it can be scripted and timed cleanly.
    let args: Vec<String> = env::args().collect();
    if args.iter().any(|a| a == "--benchmark") {
        benchmark::BenchmarkRunner::run_cli(&args);
        return Ok(());
    }

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1040.0, 720.0])
            .with_min_inner_size([860.0, 600.0])
            .with_icon(eframe::icon_data::from_png_bytes(include_bytes!(
                "../assets/comic_converter.png"
            ))
            .expect("invalid embedded application icon")),
        ..Default::default()
    };
    eframe::run_native(
        "Comic Converter",
        options,
        Box::new(|cc| {
            apply_style(&cc.egui_ctx);
            Ok(Box::new(ComicConverterApp::new()))
        }),
    )
}

fn apply_style(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Dark);
    let mut style = (*ctx.global_style()).clone();

    style
        .text_styles
        .insert(egui::TextStyle::Heading, egui::FontId::proportional(18.0));
    style
        .text_styles
        .insert(egui::TextStyle::Body, egui::FontId::proportional(14.0));
    style
        .text_styles
        .insert(egui::TextStyle::Button, egui::FontId::proportional(14.0));
    style
        .text_styles
        .insert(egui::TextStyle::Small, egui::FontId::proportional(11.5));
    style
        .text_styles
        .insert(egui::TextStyle::Monospace, egui::FontId::monospace(12.0));

    style.spacing.item_spacing = egui::vec2(10.0, 7.0);
    style.spacing.button_padding = egui::vec2(12.0, 5.0);

    style.visuals = egui::Visuals::dark();
    style.visuals.panel_fill = BG_SIDE;
    style.visuals.window_fill = BG_CENTRAL;
    style.visuals.extreme_bg_color = egui::Color32::from_rgb(0x12, 0x14, 0x18);
    style.visuals.faint_bg_color = egui::Color32::from_rgb(0x1E, 0x22, 0x28);
    style.visuals.widgets.noninteractive.fg_stroke.color = TEXT_MAIN;
    style.visuals.widgets.inactive.fg_stroke.color = TEXT_MAIN;
    style.visuals.widgets.noninteractive.bg_stroke.color = CARD_STROKE;
    style.visuals.weak_text_color = Some(TEXT_WEAK);
    style.visuals.widgets.inactive.bg_fill = BG_CENTRAL;
    style.visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, CARD_STROKE);
    style.visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, ACCENT);
    style.visuals.widgets.active.bg_stroke = Stroke::new(1.0, ACCENT);
    style.visuals.selection.bg_fill = Color32::from_rgb(31, 83, 79);
    style.visuals.selection.stroke = egui::Stroke::new(1.0, ACCENT);
    style.visuals.hyperlink_color = ACCENT;

    let radius = egui::CornerRadius::same(4);
    style.visuals.widgets.noninteractive.corner_radius = radius;
    style.visuals.widgets.inactive.corner_radius = radius;
    style.visuals.widgets.hovered.corner_radius = radius;
    style.visuals.widgets.active.corner_radius = radius;

    style.visuals.widgets.inactive.weak_bg_fill = egui::Color32::from_rgb(0x26, 0x2B, 0x33);
    style.visuals.widgets.hovered.weak_bg_fill = egui::Color32::from_rgb(0x30, 0x37, 0x40);
    style.visuals.widgets.active.bg_fill = Color32::from_rgb(27, 79, 76);

    ctx.set_global_style(style);
}

struct ComicConverterApp {
    settings: AppSettings,
    settings_path: PathBuf,
    log: std::collections::VecDeque<String>,
    failed: bool,
    warned: bool,
    progress: usize,
    is_processing: bool,

    progress_rx: Option<Receiver<ProgressReport>>,
}

impl ComicConverterApp {
    fn new() -> Self {
        let mut base_dir = env::current_exe().unwrap_or_else(|_| PathBuf::from("."));
        base_dir.pop();
        let settings_path = base_dir.join("settings.json");

        let mut settings = AppSettings::load(&settings_path).unwrap_or_default();

        if settings.temp_folder.is_empty() {
            settings.temp_folder = base_dir.join("temp").to_string_lossy().into_owned();
        }
        if settings.threads.is_empty() {
            settings.threads = num_cpus::get().max(1).to_string();
        }

        Self {
            settings,
            settings_path,
            log: Default::default(),
            failed: false,
            warned: false,
            progress: 0,
            is_processing: false,
            progress_rx: None,
        }
    }

    fn save_settings(&self) {
        let _ = self.settings.save(&self.settings_path);
    }

    fn log_msg(&mut self, msg: &str) {
        let time = chrono::Local::now().format("%H:%M:%S");
        self.failed |= msg.starts_with("ERROR:") || msg.starts_with("FATAL ERROR:");
        self.warned |= msg.starts_with("WARNING:");
        for line in msg.lines() {
            if self.log.len() == 4096 {
                self.log.pop_front();
            }
            self.log.push_back(format!("{time}   {line}"));
        }
    }

    fn start_processing(&mut self) {
        self.failed = false;
        self.warned = false;
        self.progress = 0;
        self.log.clear();
        if self.settings.source_items.is_empty()
            || self.settings.temp_folder.trim().is_empty()
            || (self.settings.copy_final && self.settings.final_folder.trim().is_empty())
        {
            self.log_msg("ERROR: Add sources and select the required folders.");
            return;
        }
        let Ok(threads) = self.settings.threads.trim().parse::<usize>() else {
            self.log_msg("ERROR: Enter a valid thread count.");
            return;
        };
        if !(1..=num_cpus::get() * 4).contains(&threads) {
            self.log_msg(&format!(
                "ERROR: Use between 1 and {} threads.",
                num_cpus::get() * 4
            ));
            return;
        }
        let Ok(quality) = self.settings.quality.trim().parse::<f32>() else {
            self.log_msg("ERROR: Enter a WebP quality between 0 and 100.");
            return;
        };
        if let Err(e) = self.settings.save(&self.settings_path) {
            self.log_msg(&format!("WARNING: Could not save settings: {e}"));
        }
        self.is_processing = true;
        let (tx, rx) = mpsc::channel();
        self.progress_rx = Some(rx);

        let s = self.settings.clone();

        let ctx = ProcessorContext {
            source_items: s.source_items,
            temp_folder: s.temp_folder,
            final_folder: s.final_folder,
            fallback_7z: s.fallback_7z,
            threads,
            resize: s.resize,
            quality,
            fast: s.fast,
            delete_source: s.delete_source,
            copy_final: s.copy_final,
            trim_pages: s.trim_pages,
            smart_trim_pages: s.smart_trim_pages,
            trim_min_size: s.trim_min_size.trim().parse::<f64>().unwrap_or(f64::NAN) / 100.0,
            smart_trim_threshold: s
                .smart_trim_threshold
                .trim()
                .parse::<f64>()
                .unwrap_or(f64::NAN)
                / 100.0,
            smart_trim_tolerance: s.smart_trim_tolerance.trim().parse().unwrap_or(f64::NAN),
            zip_mode: s.zip_mode,
            delete_temp: s.delete_temp,
            include_range_in_name: s.include_range_in_name,
        };

        thread::spawn(move || {
            let res = ComicProcessor::process(&ctx, tx.clone());
            if let Err(e) = res {
                let _ = tx.send(ProgressReport {
                    percentage: 100,
                    message: format!("FATAL ERROR: {}", e),
                });
            }
            let _ = tx.send(ProgressReport {
                percentage: 100,
                message: "DONE".to_string(),
            });
        });
    }

    fn poll_progress(&mut self, ctx: &egui::Context) {
        let mut msgs = Vec::new();
        let mut disconnected = false;
        if let Some(rx) = &self.progress_rx {
            loop {
                match rx.try_recv() {
                    Ok(msg) => msgs.push((msg.percentage, msg.message)),
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
            if !msgs.is_empty() {
                ctx.request_repaint();
            }
            // Without this the UI only polls on input events and progress appears frozen.
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }

        let mut done = false;
        for (pct, msg) in msgs {
            if msg == "DONE" {
                done = true;
                continue;
            }
            if !msg.starts_with("FATAL ERROR") {
                self.progress = self.progress.max(pct);
            }
            self.log_msg(&msg);
        }

        if done {
            self.is_processing = false;
            self.progress_rx = None;
        } else if disconnected {
            // Worker dropped the channel without sending DONE (e.g. it panicked).
            self.is_processing = false;
            self.progress_rx = None;
            self.log_msg("ERROR: Processing stopped unexpectedly.");
        }
    }

    fn action_bar(&mut self, ui: &mut egui::Ui) {
        let count = self.settings.source_items.len();
        let (label, color) = if self.is_processing {
            (format!("Converting   {}%", self.progress), ACCENT)
        } else if self.failed {
            ("Conversion failed".into(), LOG_ERROR)
        } else if self.progress == 100 {
            if self.warned {
                ("Finished with warnings".into(), LOG_WARN)
            } else {
                ("Conversion complete".into(), ACCENT)
            }
        } else if count == 0 {
            ("Waiting for files".into(), TEXT_WEAK)
        } else {
            (format!("Ready   ·   {count} queued"), TEXT_MAIN)
        };
        ui.horizontal(|ui| {
            ui.add_sized(
                [185.0, 38.0],
                egui::Label::new(RichText::new(label).color(color)),
            );
            ui.add(
                egui::ProgressBar::new(self.progress as f32 / 100.0)
                    .desired_width(ui.available_width() - 192.0)
                    .desired_height(7.0)
                    .fill(color),
            );
            let title = if self.is_processing {
                "Converting…"
            } else {
                "Start conversion"
            };
            let button = egui::Button::new(RichText::new(title).color(BG_CENTRAL).strong())
                .fill(ACCENT)
                .min_size(vec2(180.0, 38.0));
            if ui
                .add_enabled(!self.is_processing && count > 0, button)
                .clicked()
            {
                self.start_processing();
            }
        });
    }

    fn options_panel(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let (r, _) = ui.allocate_exact_size(vec2(32.0, 32.0), egui::Sense::hover());
            let p = ui.painter();
            p.rect_filled(r, 8, ACCENT);
            for (x, w, dy, h) in [(6., 8., 6., 20.), (16., 10., 6., 8.), (16., 10., 16., 10.)] {
                p.rect_filled(
                    egui::Rect::from_min_size(r.min + vec2(x, dy), vec2(w, h)),
                    1,
                    BG_SIDE,
                );
            }
            ui.label(RichText::new("Comic Converter").strong().size(21.0));
        });
        ui.add_space(6.0);
        ui.separator();
        if self.is_processing {
            ui.disable();
        }
        let s = &mut self.settings;
        egui::ScrollArea::vertical().id_salt("options").auto_shrink(false).show(ui,|ui|{
            section_header(ui,"WebP encoding");
            field_row_tooltip(ui,"Quality  (0–100)",&mut s.quality,"Higher values preserve more detail and increase file size.");
            field_row_tooltip(ui,"Resize  (%)",&mut s.resize,"100% keeps the cropped page at its original resolution.");
            field_row_tooltip(ui,"Worker threads",&mut s.threads,"Number of pages to process in parallel.");
            checkbox_row(ui,&mut s.fast,"Fast encoding","Spend less time compressing. File size and image detail may change.");
            ui.add_space(4.0);
            ui.separator();
            section_header(ui,"Page borders");
            checkbox_row(ui,&mut s.trim_pages,"Trim uniform borders","Crop solid margins around the page.");
            checkbox_row(ui,&mut s.smart_trim_pages,"Smart trim","Ignore small marks such as page numbers in the margin.");
            egui::CollapsingHeader::new("Trim settings").show(ui,|ui|{
                field_row_tooltip(ui,"Keep at least (%)",&mut s.trim_min_size,"Minimum width and height relative to the original page.");
                field_row_tooltip(ui,"Background (%)",&mut s.smart_trim_threshold,"Minimum percentage of matching pixels.");
                field_row_tooltip(ui,"Tolerance (%)",&mut s.smart_trim_tolerance,"Tolerance for background color differences.");
            });
            ui.add_space(4.0);
            ui.separator();
            section_header(ui,"Output format");
            radio_row(ui,&mut s.zip_mode,"single","One combined CBZ","Group all pages in a single comic.");
            radio_row(ui,&mut s.zip_mode,"individual","One CBZ per source","Separate archives and folders.");
            radio_row(ui,&mut s.zip_mode,"none","Folders only","Keep the converted folder structure.");
            ui.add_enabled_ui(s.zip_mode!="individual",|ui|{
                checkbox_row(ui,&mut s.include_range_in_name,"Include volume range","Add detected volume or chapter range to the output name.");
            });
            ui.add_space(4.0);
            ui.separator();
            section_header(ui,"File handling");
            checkbox_row(ui,&mut s.copy_final,"Use output folder","Turn off to save next to the working folder.");
            checkbox_row(ui,&mut s.delete_temp,"Clean up temporary files","Remove only this run's working files.");
            ui.checkbox(&mut s.delete_source,RichText::new("Delete originals if smaller").color(LOG_WARN))
                .on_hover_text("Permanently remove originals only after a successful conversion to a smaller result.");
        });
    }

    fn add_paths(&mut self, paths: impl IntoIterator<Item = PathBuf>) {
        for path in paths {
            let item = path.to_string_lossy().into_owned();
            if !self.settings.source_items.contains(&item) {
                self.settings.source_items.push(item);
            }
        }
        self.reset_status();
    }

    fn reset_status(&mut self) {
        self.failed = false;
        self.warned = false;
        self.progress = 0;
    }

    fn sources_section(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Queue").size(23.0).strong());
            ui.label(
                RichText::new(self.settings.source_items.len().to_string())
                    .color(ACCENT)
                    .size(18.0),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .button(RichText::new("+  Add files").color(ACCENT))
                    .clicked()
                    && let Some(files) = FileDialog::new().pick_files()
                {
                    self.add_paths(files);
                }
                if ui.button("Add folder").clicked()
                    && let Some(folders) = FileDialog::new().pick_folders()
                {
                    self.add_paths(folders);
                }
                if !self.settings.source_items.is_empty() && ui.button("Clear").clicked() {
                    self.settings.source_items.clear();
                    self.reset_status();
                }
            });
        });
        ui.add_space(1.0);
        let height = (ui.available_height() * 0.32).clamp(116.0, 300.0);
        let hovered = ui.input(|i| !i.raw.hovered_files.is_empty());
        let stroke = if hovered { ACCENT } else { CARD_STROKE };
        egui::Frame::new()
            .fill(CARD_FILL)
            .stroke(Stroke::new(1.0, stroke))
            .corner_radius(10)
            .inner_margin(10)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                if self.settings.source_items.is_empty() {
                    let (r, _) = ui.allocate_exact_size(
                        vec2(ui.available_width(), height),
                        egui::Sense::hover(),
                    );
                    let p = ui.painter();
                    let c = r.center() - vec2(0.0, 25.0);
                    let line = Stroke::new(2.0, ACCENT);
                    p.line_segment([c - vec2(0., 14.), c + vec2(0., 3.)], line);
                    p.line(
                        vec![c + vec2(-7., -4.), c + vec2(0., 3.), c + vec2(7., -4.)],
                        line,
                    );
                    p.line(
                        vec![
                            c + vec2(-14., 3.),
                            c + vec2(-14., 10.),
                            c + vec2(14., 10.),
                            c + vec2(14., 3.),
                        ],
                        line,
                    );
                    p.text(
                        r.center() + vec2(0., 8.),
                        egui::Align2::CENTER_CENTER,
                        "Drop comics or folders here",
                        egui::FontId::proportional(17.),
                        TEXT_MAIN,
                    );
                    p.text(
                        r.center() + vec2(0., 32.),
                        egui::Align2::CENTER_CENTER,
                        "CBZ, CBR, ZIP, RAR, 7z or images",
                        egui::FontId::proportional(13.),
                        TEXT_WEAK,
                    );
                } else {
                    let mut remove = None;
                    egui::ScrollArea::vertical()
                        .id_salt("queue")
                        .max_height(height)
                        .auto_shrink(false)
                        .show(ui, |ui| {
                            for (i, item) in self.settings.source_items.iter().enumerate() {
                                let path = std::path::Path::new(item);
                                let name =
                                    path.file_name().and_then(|n| n.to_str()).unwrap_or(item);
                                let kind = path
                                    .extension()
                                    .and_then(|n| n.to_str())
                                    .filter(|n| n.len() <= 5)
                                    .unwrap_or("DIR")
                                    .to_uppercase();
                                ui.horizontal(|ui| {
                                    ui.add_sized(
                                        [45., 28.],
                                        egui::Label::new(
                                            RichText::new(kind).size(12.).color(ACCENT).strong(),
                                        ),
                                    );
                                    left_label(ui, ui.available_width() - 44., 28., name)
                                        .on_hover_text(item);
                                    if ui
                                        .small_button("×")
                                        .on_hover_text("Remove from queue")
                                        .clicked()
                                    {
                                        remove = Some(i);
                                    }
                                });
                            }
                        });
                    if let Some(i) = remove {
                        self.settings.source_items.remove(i);
                        self.reset_status();
                    }
                }
            });
    }

    fn folders_section(&mut self, ui: &mut egui::Ui) {
        section_header(ui, "Locations");
        let s = &mut self.settings;
        if s.copy_final {
            path_row(
                ui,
                "Output",
                &mut s.final_folder,
                "Select an output folder",
                false,
            );
        } else {
            let folder = std::path::Path::new(&s.temp_folder)
                .parent()
                .unwrap_or(std::path::Path::new("."));
            ui.add(
                egui::Label::new(format!(
                    "Output next to working folder   ·   {}",
                    folder.display()
                ))
                .truncate(),
            );
        }
        path_row(
            ui,
            "Working",
            &mut s.temp_folder,
            "Temporary working folder",
            false,
        );
        path_row(
            ui,
            "7-Zip",
            &mut s.fallback_7z,
            "Path to 7z.exe for CBR, RAR and 7z",
            true,
        );
    }

    fn log_section(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            section_header(ui, "Activity");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if !self.log.is_empty() && ui.small_button("Copy log").clicked() {
                    ui.ctx()
                        .copy_text(self.log.iter().cloned().collect::<Vec<_>>().join("\n"));
                }
            });
        });
        egui::Frame::new()
            .fill(Color32::from_rgb(12, 17, 25))
            .stroke(Stroke::new(1.0, CARD_STROKE))
            .corner_radius(8)
            .inner_margin(10)
            .show(ui, |ui| {
                ui.set_min_size(ui.available_size());
                if self.log.is_empty() {
                    ui.label(
                        RichText::new("Conversion details will appear here.").color(TEXT_WEAK),
                    );
                    return;
                }
                ui.spacing_mut().item_spacing.y = 4.;
                egui::ScrollArea::vertical()
                    .id_salt("activity")
                    .auto_shrink(false)
                    .stick_to_bottom(true)
                    .show_rows(
                        ui,
                        ui.text_style_height(&egui::TextStyle::Monospace),
                        self.log.len(),
                        |ui, range| {
                            for i in range {
                                let line = &self.log[i];
                                let color = if line.contains("ERROR:") {
                                    LOG_ERROR
                                } else if line.contains("WARNING:") {
                                    LOG_WARN
                                } else if line.contains("Process completed")
                                    || line.contains("Final converted")
                                {
                                    ACCENT
                                } else {
                                    TEXT_WEAK
                                };
                                ui.add(
                                    egui::Label::new(RichText::new(line).monospace().color(color))
                                        .truncate(),
                                )
                                .on_hover_text(line);
                            }
                        },
                    );
            });
    }
}

impl eframe::App for ComicConverterApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll_progress(&ctx);
        if !self.is_processing {
            let paths = ctx.input(|i| {
                i.raw
                    .dropped_files
                    .iter()
                    .filter_map(|f| f.path.clone())
                    .collect::<Vec<_>>()
            });
            if !paths.is_empty() {
                self.add_paths(paths);
            }
        }
        egui::Panel::bottom("action_bar")
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(BG_SIDE)
                    .inner_margin(egui::Margin::symmetric(20, 13)),
            )
            .show_inside(ui, |ui| self.action_bar(ui));
        egui::Panel::left("options_panel")
            .exact_size(286.0)
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(BG_SIDE)
                    .inner_margin(egui::Margin::same(18)),
            )
            .show_inside(ui, |ui| {
                self.options_panel(ui);
            });
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(BG_CENTRAL)
                    .inner_margin(egui::Margin::same(20)),
            )
            .show_inside(ui, |ui| {
                ui.add_enabled_ui(!self.is_processing, |ui| {
                    self.sources_section(ui);
                    ui.add_space(6.);
                    self.folders_section(ui);
                });
                ui.add_space(6.);
                self.log_section(ui);
            });
    }

    fn on_exit(&mut self) {
        self.save_settings();
    }
}

fn left_label(
    ui: &mut egui::Ui,
    width: f32,
    height: f32,
    label: impl Into<egui::WidgetText>,
) -> egui::Response {
    ui.allocate_ui_with_layout(
        vec2(width, height),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.set_min_width(width);
            ui.add(egui::Label::new(label).truncate())
        },
    )
    .inner
}

fn path_row(ui: &mut egui::Ui, label: &str, value: &mut String, hint: &str, file: bool) {
    ui.horizontal(|ui| {
        left_label(ui, 68., 28., RichText::new(label).color(TEXT_WEAK));
        let width = ui.available_width() - 94.;
        ui.add_sized(
            [width, 29.],
            egui::TextEdit::singleline(value)
                .margin(egui::Margin::symmetric(8, 5))
                .hint_text(hint),
        )
        .on_hover_text(hint);
        if ui
            .add_sized([82., 29.], egui::Button::new("Browse…"))
            .clicked()
        {
            let dialog = FileDialog::new();
            if let Some(path) = if file {
                dialog.pick_file()
            } else {
                dialog.pick_folder()
            } {
                *value = path.to_string_lossy().into_owned();
            }
        }
    });
}

fn section_header(ui: &mut egui::Ui, title: &str) {
    ui.label(
        RichText::new(title.to_uppercase())
            .size(12.)
            .strong()
            .extra_letter_spacing(1.2)
            .color(ACCENT),
    );
}

fn checkbox_row(ui: &mut egui::Ui, checked: &mut bool, text: &str, tooltip: &str) {
    ui.checkbox(checked, text).on_hover_text(tooltip);
}

fn radio_row(ui: &mut egui::Ui, value: &mut String, option: &str, text: &str, tooltip: &str) {
    ui.radio_value(value, option.to_string(), text)
        .on_hover_text(tooltip);
}

fn field_row_tooltip(ui: &mut egui::Ui, label: &str, value: &mut String, tooltip: &str) {
    ui.horizontal(|ui| {
        left_label(ui, ui.available_width() - 92., 24., label).on_hover_text(tooltip);
        ui.add_sized(
            [80., 24.],
            egui::TextEdit::singleline(value).horizontal_align(egui::Align::Center),
        )
        .on_hover_text(tooltip);
    });
}
