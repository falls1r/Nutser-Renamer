#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod engine;

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use eframe::egui;
use egui::{Color32, RichText};

use engine::{EngineMsg, FileMatch, SearchParams};

const ACCENT: Color32 = Color32::from_rgb(190, 45, 65);
const DANGER: Color32 = Color32::from_rgb(205, 70, 70);
const BG: Color32 = Color32::from_rgb(23, 23, 26);
const PANEL: Color32 = Color32::from_rgb(33, 33, 38);
const BORDER: Color32 = Color32::from_rgb(54, 54, 62);
const TEXT_DIM: Color32 = Color32::from_rgb(150, 150, 160);

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Nutser Renamer")
            .with_inner_size([1264.0, 760.0])
            .with_min_inner_size([900.0, 540.0])
            .with_icon(Arc::new(app_icon())),
        ..Default::default()
    };

    eframe::run_native(
        "Nutser Renamer",
        options,
        Box::new(|cc| Ok(Box::new(NutserApp::new(cc)))),
    )
}

fn app_icon() -> egui::IconData {
    let size = 64u32;
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 - (size as f32 - 1.0) / 2.0;
            let dy = y as f32 - (size as f32 - 1.0) / 2.0;
            let distance = (dx * dx + dy * dy).sqrt();
            let index = ((y * size + x) * 4) as usize;
            if distance <= 30.0 {
                rgba[index] = 190;
                rgba[index + 1] = 45;
                rgba[index + 2] = 65;
                rgba[index + 3] = 255;
            }
        }
    }
    egui::IconData {
        rgba,
        width: size,
        height: size,
    }
}

#[cfg(target_os = "windows")]
fn apply_dark_title_bar(cc: &eframe::CreationContext<'_>) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let Ok(handle) = cc.window_handle() else {
        return;
    };
    let RawWindowHandle::Win32(win32) = handle.as_raw() else {
        return;
    };
    let hwnd = win32.hwnd.get();

    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmSetWindowAttribute(
            hwnd: isize,
            attribute: u32,
            value: *const core::ffi::c_void,
            size: u32,
        ) -> i32;
    }

    let enabled: i32 = 1;
    unsafe {
        // DWMWA_USE_IMMERSIVE_DARK_MODE (Windows 10 1903+), then the older id.
        let _ = DwmSetWindowAttribute(hwnd, 20, &enabled as *const i32 as *const _, 4);
        let _ = DwmSetWindowAttribute(hwnd, 19, &enabled as *const i32 as *const _, 4);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StatusKind {
    Info,
    Success,
    Warn,
    Error,
}

struct Worker {
    rx: Receiver<EngineMsg>,
    stop: Arc<AtomicBool>,
}

struct NutserApp {
    folder: Option<PathBuf>,
    search: String,
    replace: String,
    exact_match: bool,
    exact_word: bool,
    backup: bool,

    results: Vec<FileMatch>,
    total_occurrences: usize,
    total_scanned: usize,

    last_params: Option<SearchParams>,
    worker: Option<Worker>,
    status: String,
    status_kind: StatusKind,
    replace_failures: Vec<String>,
    confirm_replace: bool,
}

impl NutserApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        configure_style(&cc.egui_ctx);
        #[cfg(target_os = "windows")]
        apply_dark_title_bar(cc);
        Self {
            folder: None,
            search: String::new(),
            replace: String::new(),
            exact_match: false,
            exact_word: false,
            backup: true,
            results: Vec::new(),
            total_occurrences: 0,
            total_scanned: 0,
            last_params: None,
            worker: None,
            status: "Please select a folder and enter text for search".to_string(),
            status_kind: StatusKind::Info,
            replace_failures: Vec::new(),
            confirm_replace: false,
        }
    }

    fn set_status(&mut self, text: String, kind: StatusKind) {
        self.status = text;
        self.status_kind = kind;
    }

    fn is_busy(&self) -> bool {
        self.worker.is_some()
    }

    fn poll_worker(&mut self, ctx: &egui::Context) {
        let mut messages = Vec::new();
        let mut disconnected = false;

        if let Some(worker) = &self.worker {
            loop {
                match worker.rx.try_recv() {
                    Ok(message) => messages.push(message),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }

        let mut saw_done = false;
        for message in messages {
            if matches!(
                message,
                EngineMsg::SearchDone { .. } | EngineMsg::ReplaceDone { .. }
            ) {
                saw_done = true;
            }
            self.handle_message(message);
        }

        if disconnected {
            if !saw_done {
                self.set_status(
                    "Worker stopped unexpectedly. Try the operation again.".to_string(),
                    StatusKind::Error,
                );
            }
            self.worker = None;
        }

        if self.worker.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    fn handle_message(&mut self, message: EngineMsg) {
        match message {
            EngineMsg::Progress {
                scanned,
                matched_files,
            } => {
                self.total_scanned = scanned;
                self.set_status(
                    format!(
                        "Searching… {scanned} file(s) scanned, {matched_files} with matches"
                    ),
                    StatusKind::Info,
                );
            }
            EngineMsg::Found(file_match) => {
                self.total_occurrences += file_match.occurrences;
                self.results.push(file_match);
            }
            EngineMsg::SearchDone {
                scanned,
                matched_files,
                occurrences,
                elapsed_ms,
                cancelled,
            } => {
                self.total_scanned = scanned;
                self.total_occurrences = occurrences;
                let seconds = elapsed_ms as f64 / 1000.0;
                if cancelled {
                    self.set_status(
                        format!(
                            "Search stopped — {occurrences} match(es) in {matched_files} file(s), scanned {scanned} file(s)."
                        ),
                        StatusKind::Warn,
                    );
                } else if occurrences > 0 {
                    self.set_status(
                        format!(
                            "Found {occurrences} match(es) in {matched_files} file(s) — scanned {scanned} file(s) in {seconds:.2} s."
                        ),
                        StatusKind::Success,
                    );
                } else {
                    self.set_status(
                        format!(
                            "No matches found — scanned {scanned} file(s) in {seconds:.2} s."
                        ),
                        StatusKind::Info,
                    );
                }
            }
            EngineMsg::ReplaceProgress { done, total } => {
                self.set_status(
                    format!("Replacing… {done}/{total} file(s)"),
                    StatusKind::Info,
                );
            }
            EngineMsg::ReplaceDone {
                changed_files,
                occurrences,
                failed,
                elapsed_ms,
                cancelled,
            } => {
                let seconds = elapsed_ms as f64 / 1000.0;
                let mut text = if cancelled {
                    format!(
                        "Replace stopped — {occurrences} occurrence(s) in {changed_files} file(s)."
                    )
                } else {
                    format!(
                        "Replaced {occurrences} occurrence(s) in {changed_files} file(s) in {seconds:.2} s."
                    )
                };
                if !failed.is_empty() {
                    text.push_str(&format!(" {} file(s) failed.", failed.len()));
                }
                self.set_status(
                    text,
                    if failed.is_empty() {
                        StatusKind::Success
                    } else {
                        StatusKind::Warn
                    },
                );
                self.replace_failures = failed;
            }
        }
    }

    fn pick_folder(&mut self) {
        if let Some(folder) = rfd::FileDialog::new()
            .set_title("Select folder")
            .pick_folder()
        {
            self.folder = Some(folder.clone());
            self.results.clear();
            self.total_occurrences = 0;
            self.total_scanned = 0;
            self.last_params = None;
            self.replace_failures.clear();
            self.set_status(
                format!("Folder selected: {}", folder.display()),
                StatusKind::Info,
            );
        }
    }

    fn paste_clipboard(&mut self) {
        let text = match arboard::Clipboard::new().and_then(|mut clipboard| clipboard.get_text()) {
            Ok(text) => text.trim().to_string(),
            Err(error) => {
                self.set_status(format!("Clipboard error: {error}"), StatusKind::Error);
                return;
            }
        };

        if text.is_empty() {
            self.set_status("Clipboard is empty.".to_string(), StatusKind::Warn);
            return;
        }

        let path = PathBuf::from(&text);
        if path.is_dir() {
            self.folder = Some(path.clone());
            self.results.clear();
            self.total_occurrences = 0;
            self.total_scanned = 0;
            self.last_params = None;
            self.set_status(
                format!("Folder selected: {}", path.display()),
                StatusKind::Info,
            );
        } else {
            self.search = text;
            self.set_status(
                "Pasted clipboard text into the search field.".to_string(),
                StatusKind::Info,
            );
        }
    }

    fn start_search(&mut self) {
        if self.worker.is_some() {
            return;
        }
        let Some(folder) = self.folder.clone() else {
            self.set_status("Select a folder first.".to_string(), StatusKind::Warn);
            return;
        };
        let needle = self.search.clone();
        if needle.is_empty() {
            self.set_status("Enter text to search.".to_string(), StatusKind::Warn);
            return;
        }

        self.results.clear();
        self.total_occurrences = 0;
        self.total_scanned = 0;
        self.replace_failures.clear();

        let params = SearchParams {
            folder: folder.clone(),
            needle,
            exact_match: self.exact_match,
            exact_word: self.exact_word,
            replace_with: self.replace.clone(),
            backup: self.backup,
        };
        self.last_params = Some(params.clone());

        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        thread::spawn(move || engine::run_search(params, thread_stop, tx));

        self.worker = Some(Worker { rx, stop });
        self.set_status(
            format!("Searching in {}…", folder.display()),
            StatusKind::Info,
        );
    }

    fn start_replace(&mut self) {
        if self.worker.is_some() || self.results.is_empty() {
            return;
        }
        let Some(base) = self.last_params.clone() else {
            self.set_status("Run a search first.".to_string(), StatusKind::Warn);
            return;
        };

        let files: Vec<PathBuf> = self.results.iter().map(|item| item.path.clone()).collect();
        let params = SearchParams {
            replace_with: self.replace.clone(),
            backup: self.backup,
            ..base
        };

        let total = files.len();
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        thread::spawn(move || engine::run_replace(files, params, thread_stop, tx));

        self.worker = Some(Worker { rx, stop });
        self.replace_failures.clear();
        self.set_status(
            format!("Replacing text in {total} file(s)…"),
            StatusKind::Info,
        );
    }

    fn stop_worker(&mut self) {
        if let Some(worker) = &self.worker {
            worker.stop.store(true, Ordering::Relaxed);
            self.set_status("Stopping…".to_string(), StatusKind::Warn);
        }
    }

    fn clear_results(&mut self) {
        self.results.clear();
        self.total_occurrences = 0;
        self.total_scanned = 0;
        self.replace_failures.clear();
        self.set_status("Result list cleared.".to_string(), StatusKind::Info);
    }

    fn export_txt(&mut self) {
        let Some(path) = rfd::FileDialog::new()
            .set_title("Export results")
            .set_file_name("nutser-results.txt")
            .add_filter("Text file", &["txt"])
            .save_file()
        else {
            return;
        };

        let mut output = String::new();
        output.push_str("Nutser Renamer — search results\n");
        if let Some(params) = &self.last_params {
            output.push_str(&format!("Folder: {}\n", params.folder.display()));
            output.push_str(&format!("Search: {:?}\n", params.needle));
            output.push_str(&format!("Exact match: {}\n", params.exact_match));
            output.push_str(&format!("Exact word: {}\n", params.exact_word));
        }
        output.push_str(&format!(
            "Files with matches: {}\nTotal matches: {}\n",
            self.results.len(),
            self.total_occurrences
        ));

        for file_match in &self.results {
            output.push_str(&format!(
                "\n=== {}  ({} match(es), {}) ===\n",
                file_match.path.display(),
                file_match.occurrences,
                file_match.encoding
            ));
            for line in &file_match.lines {
                output.push_str(&format!("{:>6}: {}\n", line.number, line.text));
            }
            if file_match.hidden_lines > 0 {
                output.push_str(&format!(
                    "        … and {} more match(es) in this file\n",
                    file_match.hidden_lines
                ));
            }
        }

        match fs::write(&path, output) {
            Ok(()) => self.set_status(
                format!("Results exported to {}", path.display()),
                StatusKind::Success,
            ),
            Err(error) => self.set_status(
                format!("Export failed: {error}"),
                StatusKind::Error,
            ),
        }
    }

    fn show_confirm_window(&mut self, ctx: &egui::Context) {
        if !self.confirm_replace {
            return;
        }

        let search_display = if self.search.is_empty() {
            "(empty)".to_string()
        } else {
            self.search.clone()
        };
        let replace_display = if self.replace.is_empty() {
            "(delete matches)".to_string()
        } else {
            self.replace.clone()
        };
        let files = self.results.len();
        let occurrences = self.total_occurrences;
        let backup = self.backup;

        let mut cancel = false;
        let mut confirm = false;

        egui::Window::new("Confirm replace")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .show(ctx, |ui| {
                ui.set_min_width(420.0);
                ui.add_space(4.0);
                ui.label(RichText::new("This will modify files on disk.").strong());
                ui.add_space(6.0);
                ui.label(format!(
                    "Replace {occurrences} occurrence(s) in {files} file(s)?"
                ));
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!("Search:   {search_display}"))
                        .monospace()
                        .color(TEXT_DIM),
                );
                ui.label(
                    RichText::new(format!("Replace:  {replace_display}"))
                        .monospace()
                        .color(TEXT_DIM),
                );
                ui.add_space(6.0);
                if backup {
                    ui.label(
                        RichText::new("Backups: each file gets a .bak copy.")
                            .color(Color32::from_rgb(120, 190, 130)),
                    );
                } else {
                    ui.label(
                        RichText::new("Backups are OFF — this cannot be undone!")
                            .color(DANGER),
                    );
                }
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui
                        .add(egui::Button::new("Cancel").min_size(egui::vec2(90.0, 30.0)))
                        .clicked()
                    {
                        cancel = true;
                    }
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new("Replace").strong().color(Color32::WHITE),
                            )
                            .fill(DANGER)
                            .min_size(egui::vec2(110.0, 30.0)),
                        )
                        .clicked()
                    {
                        confirm = true;
                    }
                });
            });

        if cancel {
            self.confirm_replace = false;
        }
        if confirm {
            self.confirm_replace = false;
            self.start_replace();
        }
    }
}

impl eframe::App for NutserApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_worker(ctx);

        let busy = self.is_busy();
        let mut pick_folder = false;
        let mut paste = false;
        let mut do_search = false;
        let mut do_stop = false;
        let mut do_export = false;
        let mut do_clear = false;
        let mut ask_replace = false;

        egui::TopBottomPanel::top("folder_bar")
            .frame(
                egui::Frame::none()
                    .fill(BG)
                    .inner_margin(egui::Margin::symmetric(14.0, 12.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Select folder").size(15.0));
                    let remaining = ui.available_width();
                    let buttons_width = 210.0;
                    let box_width = (remaining - buttons_width).max(140.0);

                    let (path_text, has_folder) = match &self.folder {
                        Some(folder) => (shorten(&folder.display().to_string(), 95, true), true),
                        None => ("No folder selected".to_string(), false),
                    };

                    egui::Frame::none()
                        .fill(PANEL)
                        .stroke(egui::Stroke::new(1.0_f32, BORDER))
                        .rounding(egui::Rounding::same(6.0))
                        .inner_margin(egui::Margin::symmetric(10.0, 6.0))
                        .show(ui, |ui| {
                            ui.set_min_width(box_width - 22.0);
                            ui.set_max_width(box_width - 22.0);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(path_text)
                                        .monospace()
                                        .size(13.0)
                                        .color(if has_folder {
                                            Color32::from_gray(215)
                                        } else {
                                            TEXT_DIM
                                        }),
                                )
                                .truncate(),
                            );
                        });

                    if ui
                        .add(
                            egui::Button::new("Select folder")
                                .min_size(egui::vec2(108.0, 30.0)),
                        )
                        .clicked()
                    {
                        pick_folder = true;
                    }
                    if ui
                        .add(egui::Button::new("Paste").min_size(egui::vec2(66.0, 30.0)))
                        .on_hover_text("Paste a folder path or search text from the clipboard")
                        .clicked()
                    {
                        paste = true;
                    }
                });
            });

        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(BG)
                    .inner_margin(egui::Margin::symmetric(14.0, 2.0)),
            )
            .show(ctx, |ui| {
                ui.add_space(2.0);

                let gap = 10.0;
                let field_width = ((ui.available_width() - gap) / 2.0).max(120.0);
                ui.horizontal(|ui| {
                    ui.add_sized(
                        [field_width, 34.0],
                        egui::TextEdit::singleline(&mut self.search)
                            .hint_text("Text to search")
                            .desired_width(field_width),
                    );
                    ui.add_space(gap - 8.0);
                    ui.add_sized(
                        [field_width, 34.0],
                        egui::TextEdit::singleline(&mut self.replace)
                            .hint_text("Replace with (optional)")
                            .desired_width(field_width),
                    );
                });

                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    ui.checkbox(&mut self.exact_match, "Exact match")
                        .on_hover_text("Case-sensitive search");
                    ui.add_space(8.0);
                    ui.checkbox(&mut self.exact_word, "Exact word")
                        .on_hover_text("Only match whole words");
                    ui.add_space(16.0);
                    ui.checkbox(&mut self.backup, "Create .bak backups")
                        .on_hover_text("Copy each file to <name>.bak before changing it");
                });

                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let can_search = !busy && self.folder.is_some() && !self.search.is_empty();
                    if ui
                        .add_enabled(
                            can_search,
                            egui::Button::new(
                                RichText::new("Search").strong().color(Color32::WHITE),
                            )
                            .fill(ACCENT)
                            .min_size(egui::vec2(84.0, 30.0)),
                        )
                        .clicked()
                    {
                        do_search = true;
                    }

                    if ui
                        .add_enabled(
                            busy,
                            egui::Button::new("Stop").min_size(egui::vec2(70.0, 30.0)),
                        )
                        .clicked()
                    {
                        do_stop = true;
                    }

                    let has_results = !self.results.is_empty();
                    if ui
                        .add_enabled(
                            !busy && has_results,
                            egui::Button::new("Export TXT").min_size(egui::vec2(100.0, 30.0)),
                        )
                        .clicked()
                    {
                        do_export = true;
                    }

                    if ui
                        .add_enabled(
                            !busy && has_results,
                            egui::Button::new("Clear list").min_size(egui::vec2(92.0, 30.0)),
                        )
                        .clicked()
                    {
                        do_clear = true;
                    }

                    ui.add_space(8.0);
                    if ui
                        .add_enabled(
                            !busy && has_results,
                            egui::Button::new(
                                RichText::new("Replace found").strong().color(Color32::WHITE),
                            )
                            .fill(Color32::from_rgb(125, 42, 52))
                            .min_size(egui::vec2(122.0, 30.0)),
                        )
                        .on_hover_text(
                            "Replace all matches in the files listed below. Empty replace text deletes matches.",
                        )
                        .clicked()
                    {
                        ask_replace = true;
                    }

                    if busy {
                        ui.spinner();
                    }
                });

                ui.add_space(4.0);
                let (status_color, status_bg) = match self.status_kind {
                    StatusKind::Info => (
                        Color32::from_rgb(175, 175, 190),
                        Color32::from_rgb(30, 30, 35),
                    ),
                    StatusKind::Success => (
                        Color32::from_rgb(120, 195, 135),
                        Color32::from_rgb(26, 38, 30),
                    ),
                    StatusKind::Warn => (
                        Color32::from_rgb(225, 180, 90),
                        Color32::from_rgb(40, 35, 24),
                    ),
                    StatusKind::Error => (
                        Color32::from_rgb(235, 110, 110),
                        Color32::from_rgb(44, 26, 28),
                    ),
                };
                egui::Frame::none()
                    .fill(status_bg)
                    .stroke(egui::Stroke::new(1.0_f32, status_color.gamma_multiply(0.45)))
                    .rounding(egui::Rounding::same(6.0))
                    .inner_margin(egui::Margin::symmetric(10.0, 7.0))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width() - 20.0);
                        ui.horizontal(|ui| {
                            if busy {
                                ui.spinner();
                            }
                            ui.label(RichText::new(&self.status).color(status_color));
                        });
                    });

                if !self.replace_failures.is_empty() {
                    egui::CollapsingHeader::new(
                        RichText::new(format!(
                            "{} file(s) failed during replace",
                            self.replace_failures.len()
                        ))
                        .color(DANGER),
                    )
                    .show(ui, |ui| {
                        for failure in self.replace_failures.iter().take(50) {
                            ui.label(RichText::new(failure).monospace().size(12.0));
                        }
                    });
                }

                ui.add_space(4.0);
                ui.vertical_centered(|ui| {
                    ui.label(
                        RichText::new(
                            "Made by falls1r and Nutser Studio   ·   All rights reserved © 2027",
                        )
                        .size(12.5)
                        .color(TEXT_DIM),
                    );
                });
                ui.add_space(4.0);

                ui.horizontal(|ui| {
                    ui.label(RichText::new("Results").size(14.0).strong());
                    ui.label(
                        RichText::new(format!(
                            "{} file(s) · {} match(es) · {} file(s) scanned",
                            self.results.len(),
                            self.total_occurrences,
                            self.total_scanned
                        ))
                        .size(12.5)
                        .color(TEXT_DIM),
                    );
                });
                ui.separator();

                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if self.results.is_empty() {
                            ui.add_space(24.0);
                            ui.vertical_centered(|ui| {
                                ui.label(
                                    RichText::new(if busy {
                                        "Searching…"
                                    } else {
                                        "No results yet. Pick a folder, enter text and press Search."
                                    })
                                    .color(TEXT_DIM),
                                );
                            });
                            return;
                        }

                        for file_match in &self.results {
                            show_file_match(ui, file_match);
                        }
                        ui.add_space(12.0);
                    });
            });

        if pick_folder {
            self.pick_folder();
        }
        if paste {
            self.paste_clipboard();
        }
        if do_search {
            self.start_search();
        }
        if do_stop {
            self.stop_worker();
        }
        if do_export {
            self.export_txt();
        }
        if do_clear {
            self.clear_results();
        }
        if ask_replace {
            self.confirm_replace = true;
        }

        self.show_confirm_window(ctx);
    }
}

fn show_file_match(ui: &mut egui::Ui, file_match: &FileMatch) {
    let header = format!(
        "{}   —   {} match(es)",
        file_match.path.display(),
        file_match.occurrences
    );

    egui::CollapsingHeader::new(RichText::new(header).strong())
        .default_open(true)
        .show(ui, |ui| {
            ui.label(
                RichText::new(format!("Encoding: {}", file_match.encoding))
                    .size(11.5)
                    .color(TEXT_DIM),
            );
            ui.add_space(2.0);

            for line in &file_match.lines {
                ui.horizontal(|ui| {
                    ui.add_sized(
                        [46.0, 16.0],
                        egui::Label::new(
                            RichText::new(format!("{}", line.number))
                                .monospace()
                                .size(12.0)
                                .color(TEXT_DIM),
                        ),
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new(&line.text).monospace().size(12.5),
                        )
                        .truncate(),
                    );
                });
            }

            if file_match.hidden_lines > 0 {
                ui.label(
                    RichText::new(format!(
                        "… and {} more match(es) in this file (not shown)",
                        file_match.hidden_lines
                    ))
                    .size(11.5)
                    .color(TEXT_DIM),
                );
            }
        });
}

fn shorten(text: &str, max_chars: usize, from_end: bool) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_string();
    }

    if from_end {
        let mut shortened = String::from("…");
        shortened.extend(text.chars().skip(total - max_chars));
        shortened
    } else {
        let mut shortened: String = text.chars().take(max_chars).collect();
        shortened.push('…');
        shortened
    }
}

fn configure_style(ctx: &egui::Context) {
    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = egui::vec2(8.0, 8.0);
    style.spacing.button_padding = egui::vec2(12.0, 6.0);
    style.spacing.interact_size.y = 28.0;
    style.visuals = build_visuals();
    ctx.set_style(style);
}

fn build_visuals() -> egui::Visuals {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BG;
    visuals.window_fill = PANEL;
    visuals.extreme_bg_color = Color32::from_rgb(18, 18, 21);
    visuals.faint_bg_color = Color32::from_rgb(35, 35, 41);
    visuals.selection.bg_fill = ACCENT;
    visuals.selection.stroke = egui::Stroke::new(1.0_f32, Color32::WHITE);
    visuals.hyperlink_color = ACCENT;
    visuals.window_stroke = egui::Stroke::new(1.0_f32, BORDER);

    visuals.widgets.inactive.weak_bg_fill = Color32::from_rgb(45, 45, 53);
    visuals.widgets.inactive.bg_fill = Color32::from_rgb(40, 40, 47);
    visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0_f32, BORDER);
    visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(58, 58, 68);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(55, 55, 64);
    visuals.widgets.hovered.bg_stroke =
        egui::Stroke::new(1.0_f32, Color32::from_rgb(90, 90, 105));
    visuals.widgets.active.weak_bg_fill = Color32::from_rgb(72, 72, 84);
    visuals.widgets.active.bg_fill = Color32::from_rgb(70, 70, 82);
    visuals.widgets.active.bg_stroke = egui::Stroke::new(1.0_f32, ACCENT);

    visuals
}
