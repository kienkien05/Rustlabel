#![windows_subsystem = "windows"]

use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::Duration,
};

use eframe::egui::{self, Color32, Key, Modifiers, Pos2, Rect, Stroke, Vec2, pos2, vec2};
use serde::{Deserialize, Serialize};

const IMAGE_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "bmp", "webp"];
const MAX_THUMBNAILS: usize = 600;
const IMAGE_WORKERS: usize = 6;
const BUILTIN_LABELS: &[&str] = &["0", "1", "2", "3"];

fn default_labels() -> Vec<String> {
    vec!["0".into(), "3".into(), "2".into(), "1".into()]
}

#[derive(Deserialize, Serialize)]
#[serde(default)]
struct SavedBrowserState {
    root: Option<PathBuf>,
    folder: Option<PathBuf>,
    filter: String,
    thumbnail_size: f32,
    labels: Vec<String>,
    jump_label: String,
}

impl Default for SavedBrowserState {
    fn default() -> Self {
        Self {
            root: None,
            folder: None,
            filter: String::new(),
            thumbnail_size: 168.0,
            labels: default_labels(),
            jump_label: "3".into(),
        }
    }
}

struct ImageJob {
    generation: u64,
    path: PathBuf,
}

struct DecodedImage {
    size: [usize; 2],
    rgba: Vec<u8>,
}

struct ImageResult {
    generation: u64,
    path: PathBuf,
    image: Result<DecodedImage, String>,
}

struct UndoAction {
    folder: PathBuf,
    changes: Vec<(PathBuf, PathBuf)>,
}

#[derive(Clone)]
struct FileClipboard {
    paths: Vec<PathBuf>,
    cut: bool,
}

#[derive(Clone, Copy)]
struct GridLayout {
    viewport_rect: Rect,
    content_origin: Pos2,
    tile_width: f32,
    row_height: f32,
    spacing: Vec2,
    columns: usize,
    scroll_y: f32,
}

struct BrowserApp {
    root: Option<PathBuf>,
    folder: Option<PathBuf>,
    folders: HashMap<PathBuf, Vec<PathBuf>>,
    expanded: HashSet<PathBuf>,
    entries: Vec<PathBuf>,
    selected: HashSet<PathBuf>,
    anchor: Option<PathBuf>,
    keyboard_focus: Option<PathBuf>,
    arrow_selection_history: Vec<(PathBuf, PathBuf, i8)>,
    filter: String,
    labels: Vec<String>,
    new_label_input: String,
    jump_label_input: String,
    folder_path_input: String,
    thumbnail_size: f32,
    reset_grid_scroll: bool,
    scroll_to_path: Option<PathBuf>,
    override_grid_scroll_y: Option<f32>,
    last_grid_layout: Option<GridLayout>,
    marquee_start_content: Option<Pos2>,
    marquee_active: bool,
    marquee_toggle: bool,
    marquee_base_selection: HashSet<PathBuf>,
    clipboard: Option<FileClipboard>,
    pending_delete: Option<Vec<PathBuf>>,
    generation: u64,
    shared_generation: Arc<AtomicU64>,
    jobs: Sender<ImageJob>,
    results: Receiver<ImageResult>,
    pending: HashSet<PathBuf>,
    thumbnails: HashMap<PathBuf, egui::TextureHandle>,
    thumbnail_order: VecDeque<PathBuf>,
    undo_stack: Vec<UndoAction>,
    status: String,
}

impl BrowserApp {
    fn new(cc: &eframe::CreationContext<'_>, initial_folder: Option<PathBuf>) -> Self {
        let (job_tx, job_rx) = mpsc::channel::<ImageJob>();
        let (result_tx, result_rx) = mpsc::channel::<ImageResult>();
        let job_rx = Arc::new(Mutex::new(job_rx));
        let shared_generation = Arc::new(AtomicU64::new(0));
        for _ in 0..IMAGE_WORKERS {
            let jobs = Arc::clone(&job_rx);
            let results = result_tx.clone();
            let ctx = cc.egui_ctx.clone();
            let generation = Arc::clone(&shared_generation);
            thread::spawn(move || {
                loop {
                    let job = match jobs.lock() {
                        Ok(receiver) => receiver.recv(),
                        Err(_) => return,
                    };
                    let Ok(job) = job else { return };
                    if job.generation != generation.load(Ordering::Relaxed) {
                        continue;
                    }
                    let image = decode_image(&job.path).map_err(|error| format!("{error:#}"));
                    if results
                        .send(ImageResult {
                            generation: job.generation,
                            path: job.path,
                            image,
                        })
                        .is_err()
                    {
                        return;
                    }
                    ctx.request_repaint();
                }
            });
        }
        drop(result_tx);

        let mut app = Self {
            root: None,
            folder: None,
            folders: HashMap::new(),
            expanded: HashSet::new(),
            entries: Vec::new(),
            selected: HashSet::new(),
            anchor: None,
            keyboard_focus: None,
            arrow_selection_history: Vec::new(),
            filter: String::new(),
            labels: default_labels(),
            new_label_input: String::new(),
            jump_label_input: "3".into(),
            folder_path_input: String::new(),
            thumbnail_size: 168.0,
            reset_grid_scroll: false,
            scroll_to_path: None,
            override_grid_scroll_y: None,
            last_grid_layout: None,
            marquee_start_content: None,
            marquee_active: false,
            marquee_toggle: false,
            marquee_base_selection: HashSet::new(),
            clipboard: None,
            pending_delete: None,
            generation: 0,
            shared_generation,
            jobs: job_tx,
            results: result_rx,
            pending: HashSet::new(),
            thumbnails: HashMap::new(),
            thumbnail_order: VecDeque::new(),
            undo_stack: Vec::new(),
            status: String::new(),
        };
        if let Some(folder) = initial_folder {
            app.open_root(folder);
        } else if let Some(saved) = load_saved_state() {
            app.thumbnail_size = saved.thumbnail_size.clamp(104.0, 220.0);
            if !saved.labels.is_empty() {
                app.labels = saved.labels;
            }
            if !saved.jump_label.trim().is_empty() {
                app.jump_label_input = saved.jump_label;
            }
            let saved_filter = saved.filter;
            app.filter = saved_filter.clone();
            if let Some(root) = saved.root.filter(|path| path.is_dir()) {
                app.root = Some(root.clone());
                app.expanded.insert(root.clone());
                app.ensure_folders(&root);
                let folder = saved
                    .folder
                    .filter(|path| path.is_dir() && path.starts_with(&root))
                    .unwrap_or(root);
                app.folder_path_input = folder.to_string_lossy().into_owned();
                app.open_path_input();
                app.filter = saved_filter;
                app.save_state();
            } else if let Some(folder) = saved.folder.filter(|path| path.is_dir()) {
                app.open_root(folder);
                app.filter = saved_filter;
                app.save_state();
            }
        }
        app
    }

    fn open_root(&mut self, path: PathBuf) {
        match path.canonicalize() {
            Ok(path) if path.is_dir() => {
                self.root = Some(path.clone());
                self.folders.clear();
                self.expanded.clear();
                self.expanded.insert(path.clone());
                self.ensure_folders(&path);
                self.open_folder(path);
            }
            Ok(_) => self.status = "Chọn một thư mục ảnh.".into(),
            Err(error) => self.status = format!("Không mở được thư mục: {error}"),
        }
    }

    fn open_folder(&mut self, path: PathBuf) {
        let entries = match read_images(&path) {
            Ok(entries) => entries,
            Err(error) => {
                self.status = format!("Không đọc được thư mục: {error}");
                return;
            }
        };
        self.generation = self.generation.wrapping_add(1);
        self.shared_generation
            .store(self.generation, Ordering::Relaxed);
        self.folder_path_input = path.to_string_lossy().into_owned();
        self.folder = Some(path);
        self.entries = entries;
        self.reset_grid_scroll = true;
        self.scroll_to_path = None;
        self.override_grid_scroll_y = None;
        self.marquee_start_content = None;
        self.marquee_active = false;
        self.marquee_base_selection.clear();
        self.selected.clear();
        self.anchor = None;
        self.keyboard_focus = None;
        self.arrow_selection_history.clear();
        self.filter.clear();
        self.pending.clear();
        self.status = format!("{} ảnh", self.entries.len());
        self.save_state();
    }

    fn ensure_folders(&mut self, path: &Path) {
        if !self.folders.contains_key(path) {
            self.folders.insert(path.to_path_buf(), read_folders(path));
        }
    }

    fn save_state(&self) {
        let Some(path) = saved_state_path() else {
            return;
        };
        let state = SavedBrowserState {
            root: self.root.clone(),
            folder: self.folder.clone(),
            filter: self.filter.clone(),
            thumbnail_size: self.thumbnail_size,
            labels: self.labels.clone(),
            jump_label: self.jump_label_input.clone(),
        };
        if let (Some(parent), Ok(contents)) = (path.parent(), serde_json::to_vec(&state)) {
            let _ = std::fs::create_dir_all(parent);
            let _ = std::fs::write(path, contents);
        }
    }

    fn request_image(&mut self, path: &Path) {
        if self.thumbnails.contains_key(path) {
            return;
        }
        let key = path.to_path_buf();
        if self.pending.insert(key.clone()) {
            if self
                .jobs
                .send(ImageJob {
                    generation: self.generation,
                    path: path.to_path_buf(),
                })
                .is_err()
            {
                self.pending.remove(&key);
            }
        }
    }

    fn receive_images(&mut self, ctx: &egui::Context) {
        while let Ok(result) = self.results.try_recv() {
            self.pending.remove(&result.path);
            if result.generation != self.generation {
                continue;
            }
            match result.image {
                Ok(image) => {
                    let color = egui::ColorImage::from_rgba_unmultiplied(image.size, &image.rgba);
                    let texture = ctx.load_texture(
                        result.path.to_string_lossy(),
                        color,
                        egui::TextureOptions::LINEAR,
                    );
                    self.thumbnail_order.push_back(result.path.clone());
                    self.thumbnails.insert(result.path, texture);
                    while self.thumbnails.len() > MAX_THUMBNAILS {
                        if let Some(oldest) = self.thumbnail_order.pop_front() {
                            self.thumbnails.remove(&oldest);
                        }
                    }
                }
                Err(error) => {
                    self.status = format!(
                        "{}: {error}",
                        result
                            .path
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                    );
                }
            }
        }
        if !self.pending.is_empty() {
            ctx.request_repaint_after(Duration::from_millis(80));
        }
    }

    fn visible_entries(&self) -> Vec<usize> {
        let query = self.filter.trim().to_lowercase();
        self.entries
            .iter()
            .enumerate()
            .filter_map(|(index, path)| {
                let matches = query.is_empty()
                    || path.file_name().is_some_and(|name| {
                        name.to_string_lossy().to_lowercase().contains(&query)
                    });
                matches.then_some(index)
            })
            .collect()
    }

    fn select(&mut self, path: PathBuf, modifiers: Modifiers) {
        self.keyboard_focus = Some(path.clone());
        self.arrow_selection_history.clear();
        let index = self.entries.iter().position(|entry| entry == &path);
        if modifiers.shift {
            if !modifiers.command && !modifiers.ctrl {
                self.selected.clear();
            }
            if let (Some(anchor), Some(index)) = (
                self.anchor
                    .as_ref()
                    .and_then(|p| self.entries.iter().position(|entry| entry == p)),
                index,
            ) {
                for path in &self.entries[anchor.min(index)..=anchor.max(index)] {
                    self.selected.insert(path.clone());
                }
            }
        } else if modifiers.command || modifiers.ctrl {
            if !self.selected.remove(&path) {
                self.selected.insert(path.clone());
            }
            self.anchor = Some(path.clone());
        } else {
            self.selected.clear();
            self.selected.insert(path.clone());
            self.anchor = Some(path.clone());
        }
    }

    fn selected_in_order(&self) -> Vec<PathBuf> {
        self.entries
            .iter()
            .filter(|path| self.selected.contains(*path))
            .cloned()
            .collect()
    }

    fn current_visible_pos(&self, visible: &[usize]) -> Option<usize> {
        visible
            .iter()
            .position(|index| {
                self.keyboard_focus
                    .as_ref()
                    .is_some_and(|focus| self.entries[*index] == *focus)
            })
            .or_else(|| {
                visible.iter().position(|index| {
                    self.anchor
                        .as_ref()
                        .is_some_and(|anchor| self.entries[*index] == *anchor)
                })
            })
            .or_else(|| {
                visible
                    .iter()
                    .rposition(|index| self.selected.contains(&self.entries[*index]))
            })
    }

    fn navigate_selection(&mut self, direction: i8) {
        let visible = self.visible_entries();
        let Some(current) = self.current_visible_pos(&visible) else {
            return;
        };
        let Some(target_position) = current
            .checked_add_signed(direction as isize)
            .filter(|position| *position < visible.len())
        else {
            return;
        };
        let current_path = self.entries[visible[current]].clone();
        let target = self.entries[visible[target_position]].clone();
        let reverses_last_add =
            self.arrow_selection_history
                .last()
                .is_some_and(|(from, to, last_direction)| {
                    from == &target && to == &current_path && *last_direction == -direction
                });
        let changed_selection = if reverses_last_add {
            self.arrow_selection_history.pop();
            self.selected.remove(&current_path)
        } else if self.selected.insert(target.clone()) {
            self.arrow_selection_history
                .push((current_path, target.clone(), direction));
            true
        } else {
            false
        };
        self.anchor = Some(target.clone());
        self.keyboard_focus = Some(target.clone());
        self.scroll_to_path = Some(target);
        self.status = if reverses_last_add && changed_selection {
            format!("Đã bỏ chọn ảnh khi lùi; còn {} ảnh.", self.selected.len())
        } else if changed_selection {
            format!("Đã chọn ảnh; tổng {} ảnh.", self.selected.len())
        } else {
            format!("Đã chuyển focus; {} ảnh đang chọn.", self.selected.len())
        };
    }

    fn jump_to_label(&mut self, direction: i8) {
        let Some(target_label) = normalize_label_input(&self.jump_label_input) else {
            self.status = "Nhập nhãn cần nhảy (vd: 3, 2, 1).".into();
            return;
        };
        let visible = self.visible_entries();
        if visible.is_empty() {
            return;
        }
        let current = self.current_visible_pos(&visible);
        let Some(next_pos) = find_label_jump_pos(
            &self.entries,
            &visible,
            current,
            direction,
            &target_label,
            &self.labels,
        ) else {
            self.status = if direction < 0 {
                format!("Không còn ảnh -{target_label} ở phía trước.")
            } else {
                format!("Không còn ảnh -{target_label} ở phía sau.")
            };
            return;
        };
        let target = self.entries[visible[next_pos]].clone();
        self.arrow_selection_history.clear();
        self.selected.clear();
        self.selected.insert(target.clone());
        self.anchor = Some(target.clone());
        self.keyboard_focus = Some(target.clone());
        self.scroll_to_path = Some(target);
        self.status = format!(
            "Đã nhảy tới -{target_label} (vị trí {}/{}).",
            next_pos + 1,
            visible.len()
        );
        self.save_state();
    }

    fn add_custom_label(&mut self) {
        let Some(label) = normalize_label_input(&self.new_label_input) else {
            self.status = "Nhãn không hợp lệ (tránh ký tự \\ / : * ? \" < > |).".into();
            return;
        };
        if self.labels.iter().any(|existing| existing == &label) {
            self.status = format!("Nhãn -{label} đã tồn tại.");
            return;
        }
        self.labels.push(label.clone());
        self.new_label_input.clear();
        self.status = format!("Đã thêm nhãn -{label}.");
        self.save_state();
    }

    fn remove_custom_label(&mut self, label: &str) {
        if self.labels.len() <= 1 {
            self.status = "Cần giữ lại ít nhất 1 nhãn.".into();
            return;
        }
        self.labels.retain(|item| item != label);
        self.status = format!("Đã gỡ nhãn -{label} khỏi thanh công cụ.");
        self.save_state();
    }

    fn update_marquee(&mut self, ctx: &egui::Context, visible: &[usize]) -> Option<Rect> {
        let layout = self.last_grid_layout?;
        let any_popup = ctx.memory(|mem| mem.any_popup_open());
        let (pressed, down, released, pointer_pos, modifiers) = ctx.input(|input| {
            (
                input.pointer.primary_pressed(),
                input.pointer.primary_down(),
                input.pointer.primary_released(),
                input
                    .pointer
                    .hover_pos()
                    .or_else(|| input.pointer.interact_pos()),
                input.modifiers,
            )
        });

        if any_popup {
            self.marquee_start_content = None;
            self.marquee_active = false;
            self.marquee_toggle = false;
            self.marquee_base_selection.clear();
            return None;
        }

        if pressed
            && ctx.dragged_id().is_none()
            && pointer_pos.is_some_and(|position| layout.viewport_rect.contains(position))
        {
            let pos = pointer_pos.unwrap();
            let content_pos =
                (pos - layout.content_origin + vec2(0.0, layout.scroll_y)).to_pos2();
            self.marquee_start_content = Some(content_pos);
            self.marquee_active = false;
            self.marquee_toggle = (modifiers.ctrl || modifiers.command) && !modifiers.shift;
            self.arrow_selection_history.clear();
            self.marquee_base_selection = if modifiers.ctrl || modifiers.command || modifiers.shift
            {
                self.selected.clone()
            } else {
                HashSet::new()
            };
        }

        let start_content = self.marquee_start_content?;
        let Some(pointer_pos) = pointer_pos else {
            if released {
                self.marquee_start_content = None;
                self.marquee_active = false;
                self.marquee_toggle = false;
                self.marquee_base_selection.clear();
            }
            return None;
        };

        // Keep viewport scroll fixed while dragging so mouse drag only updates selection.
        let effective_scroll_y = layout.scroll_y;

        let current_content = (pointer_pos - layout.content_origin + vec2(0.0, effective_scroll_y)).to_pos2();
        let content_rect = Rect::from_two_pos(start_content, current_content);
        let moved = content_rect.width() > 5.0 || content_rect.height() > 5.0;

        if moved && (down || released) {
            self.marquee_active = true;
            let hit_vis_indices = marquee_selected_indices(
                content_rect,
                visible.len(),
                layout.columns,
                layout.tile_width,
                layout.row_height,
                layout.spacing,
            );
            self.selected = apply_marquee_hits(
                &self.entries,
                visible,
                &hit_vis_indices,
                &self.marquee_base_selection,
                self.marquee_toggle,
            );
            self.anchor = self
                .entries
                .iter()
                .rev()
                .find(|path| self.selected.contains(*path))
                .cloned();
            self.keyboard_focus = self.anchor.clone();
        }

        let screen_rect = self.marquee_active.then(|| {
            Rect::from_min_max(
                content_rect.min + layout.content_origin.to_vec2()
                    - vec2(0.0, effective_scroll_y),
                content_rect.max + layout.content_origin.to_vec2()
                    - vec2(0.0, effective_scroll_y),
            )
            .intersect(layout.viewport_rect)
        });

        if released {
            self.marquee_start_content = None;
            self.marquee_active = false;
            self.marquee_toggle = false;
            self.marquee_base_selection.clear();
        }
        screen_rect
    }

    fn apply_label(&mut self, label: Option<&str>) {
        let Some(folder) = self.folder.clone() else {
            self.status = "Mở thư mục ảnh trước.".into();
            return;
        };
        let files = self.selected_in_order();
        if files.is_empty() {
            self.status = "Chọn ảnh cần gán nhãn.".into();
            return;
        }

        let mut renamed = HashMap::new();
        let mut changes = Vec::new();
        let mut skipped = 0usize;
        let mut errors = Vec::new();
        for path in files {
            let target = match label {
                Some(label) => labeled_path(&path, label, &self.labels),
                None => unlabeled_path(&path, &self.labels),
            };
            let Some(target) = target else {
                skipped += 1;
                continue;
            };
            if target == path {
                continue;
            }
            if target.exists() {
                skipped += 1;
                continue;
            }
            match std::fs::rename(&path, &target) {
                Ok(()) => {
                    self.thumbnails.remove(&path);
                    renamed.insert(path.clone(), target.clone());
                    changes.push((path, target));
                }
                Err(error) => {
                    if errors.len() < 3 {
                        errors.push(format!(
                            "{}: {error}",
                            path.file_name().unwrap_or_default().to_string_lossy()
                        ));
                    }
                    skipped += 1;
                }
            }
        }

        if !renamed.is_empty() {
            self.undo_stack.push(UndoAction {
                folder: folder.clone(),
                changes,
            });
            self.entries = read_images(&folder).unwrap_or_default();
            self.selected = self
                .selected
                .iter()
                .map(|path| renamed.get(path).cloned().unwrap_or_else(|| path.clone()))
                .collect();
            self.anchor = self
                .anchor
                .as_ref()
                .map(|path| renamed.get(path).cloned().unwrap_or_else(|| path.clone()));
            self.keyboard_focus = self
                .keyboard_focus
                .as_ref()
                .map(|path| renamed.get(path).cloned().unwrap_or_else(|| path.clone()));
            self.arrow_selection_history = self
                .arrow_selection_history
                .iter()
                .map(|(from, to, direction)| {
                    (
                        renamed.get(from).cloned().unwrap_or_else(|| from.clone()),
                        renamed.get(to).cloned().unwrap_or_else(|| to.clone()),
                        *direction,
                    )
                })
                .collect();
        }
        let operation =
            label.map_or_else(|| "xóa nhãn".to_owned(), |label| format!("gán -{label}"));
        self.status = if errors.is_empty() {
            format!(
                "Đã {operation} cho {} ảnh{}.",
                renamed.len(),
                if skipped > 0 {
                    format!("; bỏ qua {skipped}")
                } else {
                    String::new()
                }
            )
        } else {
            format!(
                "Đã đổi {} ảnh; bỏ qua {skipped}. {}",
                renamed.len(),
                errors.join(" | ")
            )
        };
    }

    fn set_clipboard(&mut self, cut: bool) {
        let paths = self.selected_in_order();
        if paths.is_empty() {
            self.status = "Chưa chọn ảnh nào.".into();
            return;
        }
        let count = paths.len();
        self.clipboard = Some(FileClipboard { paths, cut });
        self.status = if cut {
            format!("Đã cắt {count} ảnh (mở thư mục đích rồi Dán / Ctrl+V).")
        } else {
            format!("Đã sao chép {count} ảnh (Dán / Ctrl+V vào thư mục đích).")
        };
    }

    fn paste_clipboard(&mut self) {
        let Some(dst_dir) = self.folder.clone() else {
            self.status = "Mở thư mục đích trước khi dán.".into();
            return;
        };
        let Some(clip) = self.clipboard.clone() else {
            self.status = "Clipboard trống.".into();
            return;
        };
        let (done, skipped, new_paths) = transfer_files(&clip.paths, &dst_dir, clip.cut);
        if clip.cut && !new_paths.is_empty() {
            self.clipboard = None;
        }
        if !new_paths.is_empty() {
            self.entries = read_images(&dst_dir).unwrap_or_default();
            self.selected = new_paths.iter().cloned().collect();
            self.anchor = new_paths.first().cloned();
            self.keyboard_focus = new_paths.first().cloned();
            self.scroll_to_path = new_paths.first().cloned();
        }
        let verb = if clip.cut { "di chuyển" } else { "dán" };
        self.status = if skipped > 0 {
            format!("Đã {verb} {done} ảnh; bỏ qua {skipped} (trùng tên hoặc lỗi).")
        } else {
            format!("Đã {verb} {done} ảnh.")
        };
    }

    fn request_delete_selected(&mut self) {
        let files = self.selected_in_order();
        if files.is_empty() {
            self.status = "Chưa chọn ảnh nào để xóa.".into();
            return;
        }
        self.pending_delete = Some(files);
    }

    fn execute_delete(&mut self, files: Vec<PathBuf>) {
        let Some(folder) = self.folder.clone() else {
            return;
        };
        let fallback_focus = self
            .entries
            .iter()
            .find(|p| !files.contains(p))
            .cloned();
        let mut deleted = 0usize;
        let mut errors = 0usize;
        for path in &files {
            if std::fs::remove_file(path).is_ok() {
                deleted += 1;
                self.thumbnails.remove(path);
                self.pending.remove(path);
                self.selected.remove(path);
            } else {
                errors += 1;
            }
        }
        self.entries = read_images(&folder).unwrap_or_default();
        if self
            .keyboard_focus
            .as_ref()
            .is_some_and(|p| !self.entries.contains(p))
        {
            self.keyboard_focus = fallback_focus.filter(|p| self.entries.contains(p));
        }
        if self
            .anchor
            .as_ref()
            .is_some_and(|p| !self.entries.contains(p))
        {
            self.anchor = self.keyboard_focus.clone();
        }
        self.status = if errors == 0 {
            format!("Đã xóa {deleted} ảnh.")
        } else {
            format!("Đã xóa {deleted} ảnh; lỗi {errors} ảnh.")
        };
    }

    fn undo_last(&mut self) {
        let Some(mut action) = self.undo_stack.pop() else {
            self.status = "Không có thao tác gán nhãn để hoàn tác.".into();
            return;
        };
        let action_folder = action.folder.clone();

        let mut reversed = HashMap::new();
        let mut remaining = Vec::new();
        let mut errors = 0usize;
        for (original, labeled) in action.changes.iter().rev() {
            if !labeled.exists() || original.exists() {
                errors += 1;
                remaining.push((original.clone(), labeled.clone()));
                continue;
            }
            match std::fs::rename(labeled, original) {
                Ok(()) => {
                    self.thumbnails.remove(labeled);
                    self.pending.remove(labeled);
                    reversed.insert(labeled.clone(), original.clone());
                }
                Err(_) => {
                    errors += 1;
                    remaining.push((original.clone(), labeled.clone()));
                }
            }
        }

        let reverted_count = reversed.len();
        if !remaining.is_empty() {
            action.changes = remaining;
            self.undo_stack.push(action);
        }
        if self.folder.as_ref() == Some(&action_folder) {
            if let Ok(entries) = read_images(&action_folder) {
                self.entries = entries;
            }
            self.selected = self
                .selected
                .iter()
                .map(|path| reversed.get(path).cloned().unwrap_or_else(|| path.clone()))
                .collect();
            self.anchor = self
                .anchor
                .as_ref()
                .map(|path| reversed.get(path).cloned().unwrap_or_else(|| path.clone()));
            self.keyboard_focus = self
                .keyboard_focus
                .as_ref()
                .map(|path| reversed.get(path).cloned().unwrap_or_else(|| path.clone()));
            self.arrow_selection_history = self
                .arrow_selection_history
                .iter()
                .map(|(from, to, direction)| {
                    (
                        reversed.get(from).cloned().unwrap_or_else(|| from.clone()),
                        reversed.get(to).cloned().unwrap_or_else(|| to.clone()),
                        *direction,
                    )
                })
                .collect();
        }
        self.status = if errors == 0 {
            format!("Đã hoàn tác nhãn của {reverted_count} ảnh.")
        } else {
            format!(
                "Đã hoàn tác {reverted_count} ảnh; còn {errors} ảnh chưa hoàn tác (có thể tên gốc đang bị chiếm)."
            )
        };
    }

    fn open_path_input(&mut self) {
        let typed_path = self.folder_path_input.trim().to_owned();
        if typed_path.is_empty() {
            self.status = "Nhập đường dẫn thư mục ảnh.".into();
            return;
        }
        let path = match PathBuf::from(typed_path).canonicalize() {
            Ok(path) if path.is_dir() => path,
            Ok(_) => {
                self.status = "Đường dẫn không phải thư mục.".into();
                return;
            }
            Err(error) => {
                self.status = format!("Không mở được đường dẫn: {error}");
                return;
            }
        };

        if self
            .root
            .as_ref()
            .is_none_or(|root| !path.starts_with(root))
        {
            self.root = Some(path.clone());
            self.folders.clear();
            self.expanded.clear();
        }
        let mut current = Some(path.as_path());
        while let Some(folder) = current {
            self.ensure_folders(folder);
            self.expanded.insert(folder.to_path_buf());
            if self.root.as_deref() == Some(folder) {
                break;
            }
            current = folder.parent();
        }
        self.open_folder(path);
    }

    fn draw_folder_node(&mut self, ui: &mut egui::Ui, path: &Path) {
        let Some(root) = self.root.clone() else {
            return;
        };
        let Some(relative) = path.strip_prefix(&root).ok() else {
            return;
        };
        let indent = relative.components().count() as f32 * 12.0;
        let name = if relative.as_os_str().is_empty() {
            root.file_name()
                .unwrap_or(root.as_os_str())
                .to_string_lossy()
                .into_owned()
        } else {
            path.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        };
        let children = self.folders.get(path).cloned();
        ui.horizontal(|ui| {
            ui.add_space(indent);
            let has_children = children.as_ref().is_some_and(|items| !items.is_empty())
                || !self.folders.contains_key(path);
            let expanded = self.expanded.contains(path);
            let toggle = ui
                .add_sized(
                    [18.0, 22.0],
                    egui::Button::new(if expanded { "-" } else { "+" }).frame(false),
                )
                .on_hover_text(if expanded {
                    "Thu gọn thư mục"
                } else {
                    "Mở rộng thư mục"
                });
            if toggle.clicked() && has_children {
                if expanded {
                    self.expanded.remove(path);
                } else {
                    self.ensure_folders(path);
                    self.expanded.insert(path.to_path_buf());
                }
            }
            let selected = self.folder.as_deref() == Some(path);
            if ui.selectable_label(selected, name).clicked() {
                self.ensure_folders(path);
                self.expanded.insert(path.to_path_buf());
                if self.folder.as_deref() != Some(path) {
                    self.open_folder(path.to_path_buf());
                }
            }
        });
        if self.expanded.contains(path) {
            self.ensure_folders(path);
            let children = self.folders.get(path).cloned().unwrap_or_default();
            for child in children {
                self.draw_folder_node(ui, &child);
            }
        }
    }

    fn draw_tile(
        &mut self,
        ui: &mut egui::Ui,
        path: &Path,
        tile_width: f32,
        image_size: Vec2,
        ctx: &egui::Context,
    ) {
        let selected = self.selected.contains(path);
        let focused = self.keyboard_focus.as_deref() == Some(path);
        let label = image_label(path, &self.labels);
        let frame = egui::Frame::new()
            .fill(if selected {
                Color32::from_rgb(40, 58, 78)
            } else {
                Color32::from_rgb(33, 35, 39)
            })
            .stroke(if focused {
                Stroke::new(2.0_f32, Color32::from_rgb(225, 190, 105))
            } else if selected {
                Stroke::new(1.5_f32, Color32::from_rgb(80, 155, 240))
            } else if let Some(ref label) = label {
                Stroke::new(2.0_f32, label_color(label))
            } else {
                Stroke::new(1.0_f32, Color32::from_rgb(58, 61, 66))
            })
            .inner_margin(5.0)
            .corner_radius(egui::CornerRadius::same(4));
        let tile_response = frame.show(ui, |ui| {
            ui.set_width(tile_width - 10.0);
            ui.vertical_centered(|ui| {
                if let Some(ref label) = label {
                    egui::Frame::new()
                        .fill(label_color(label))
                        .inner_margin(egui::Margin::same(3))
                        .corner_radius(egui::CornerRadius::same(4))
                        .show(ui, |ui| {
                            ui.label(
                                egui::RichText::new(format!("-{label}"))
                                    .strong()
                                    .color(Color32::BLACK),
                            );
                        });
                }
                if let Some(texture) = self.thumbnails.get(path) {
                    ui.add(
                        egui::Image::new((texture.id(), image_size)).fit_to_exact_size(image_size),
                    );
                } else {
                    self.request_image(path);
                    let (rect, _) = ui.allocate_exact_size(image_size, egui::Sense::hover());
                    ui.painter()
                        .rect_filled(rect, 2.0, Color32::from_rgb(18, 19, 22));
                    ui.painter().text(
                        rect.center(),
                        egui::Align2::CENTER_CENTER,
                        "…",
                        egui::FontId::proportional(24.0),
                        Color32::GRAY,
                    );
                }
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                let filename = if let Some(ref label) = label {
                    egui::RichText::new(name.as_ref())
                        .strong()
                        .color(label_color(label))
                } else {
                    egui::RichText::new(name.as_ref())
                };
                ui.add_sized(
                    [tile_width - 10.0, 54.0],
                    egui::Label::new(filename).wrap(),
                );
            });
        });
        let tile_hit = ui
            .interact(
                tile_response.response.rect,
                ui.make_persistent_id(("tile", path)),
                egui::Sense::click(),
            )
            .on_hover_text(path.to_string_lossy());
        let dragged_past_threshold = ctx.input(|input| {
            input
                .pointer
                .press_origin()
                .zip(input.pointer.interact_pos())
                .is_some_and(|(origin, pos)| {
                    (pos.x - origin.x).abs() > 5.0 || (pos.y - origin.y).abs() > 5.0
                })
        });
        if tile_hit.clicked() && !self.marquee_active && !dragged_past_threshold {
            let modifiers = ctx.input(|input| input.modifiers);
            self.select(path.to_path_buf(), modifiers);
        }
        if tile_hit.secondary_clicked() && !self.selected.contains(path) {
            self.select(path.to_path_buf(), Modifiers::NONE);
        }
        tile_hit.context_menu(|ui| {
            let count = self.selected.len().max(1);
            if ui.button(format!("✂  Cut ({count})  Ctrl+X")).clicked() {
                self.set_clipboard(true);
                ui.close_menu();
            }
            if ui.button(format!("📄 Copy ({count})  Ctrl+C")).clicked() {
                self.set_clipboard(false);
                ui.close_menu();
            }
            let clip_count = self.clipboard.as_ref().map_or(0, |c| c.paths.len());
            if clip_count > 0
                && ui
                    .button(format!("📋 Dán vào đây ({clip_count})  Ctrl+V"))
                    .clicked()
            {
                self.paste_clipboard();
                ui.close_menu();
            }
            ui.separator();
            if ui
                .button(
                    egui::RichText::new(format!("🗑 Delete ({count})  Del"))
                        .color(Color32::from_rgb(245, 110, 110)),
                )
                .clicked()
            {
                self.request_delete_selected();
                ui.close_menu();
            }
        });
    }
}

impl eframe::App for BrowserApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.receive_images(ctx);
        if self.pending_delete.is_none() && !ctx.wants_keyboard_input() {
            let action = ctx.input_mut(|input| {
                if input.consume_key(Modifiers::COMMAND, Key::ArrowRight) {
                    Some(0)
                } else if input.consume_key(Modifiers::COMMAND, Key::ArrowLeft) {
                    Some(1)
                } else if input.consume_key(Modifiers::COMMAND, Key::Z) {
                    Some(2)
                } else if input.consume_key(Modifiers::ALT, Key::ArrowRight) {
                    Some(3)
                } else if input.consume_key(Modifiers::ALT, Key::ArrowLeft) {
                    Some(4)
                } else if input.consume_key(Modifiers::COMMAND, Key::C) {
                    Some(5)
                } else if input.consume_key(Modifiers::COMMAND, Key::X) {
                    Some(6)
                } else if input.consume_key(Modifiers::COMMAND, Key::V) {
                    Some(7)
                } else if input.consume_key(Modifiers::NONE, Key::Delete) {
                    Some(8)
                } else {
                    None
                }
            });
            match action {
                Some(0) => self.navigate_selection(1),
                Some(1) => self.navigate_selection(-1),
                Some(2) => self.undo_last(),
                Some(3) => self.jump_to_label(1),
                Some(4) => self.jump_to_label(-1),
                Some(5) => self.set_clipboard(false),
                Some(6) => self.set_clipboard(true),
                Some(7) => self.paste_clipboard(),
                Some(8) => self.request_delete_selected(),
                _ => {
                    let hotkey_index = ctx.input_mut(|input| {
                        [
                            Key::Num1,
                            Key::Num2,
                            Key::Num3,
                            Key::Num4,
                            Key::Num5,
                            Key::Num6,
                            Key::Num7,
                            Key::Num8,
                            Key::Num9,
                        ]
                        .into_iter()
                        .enumerate()
                        .find_map(|(index, key)| {
                            input.consume_key(Modifiers::NONE, key).then_some(index)
                        })
                    });
                    if let Some(idx) = hotkey_index {
                        let target = if idx < 4 {
                            let builtin = idx.to_string();
                            self.labels
                                .contains(&builtin)
                                .then_some(builtin)
                                .or_else(|| self.labels.get(idx).cloned())
                        } else {
                            self.labels.get(idx).cloned()
                        };
                        if let Some(lbl) = target {
                            self.apply_label(Some(&lbl));
                        }
                    }
                }
            }
        }

        if let Some(files) = self.pending_delete.clone() {
            let mut open = true;
            egui::Window::new("Xác nhận xóa ảnh")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label(format!("Xóa vĩnh viễn {} ảnh đã chọn khỏi ổ đĩa?", files.len()));
                    if let Some(first) = files.first() {
                        ui.label(
                            egui::RichText::new(
                                first.file_name().unwrap_or_default().to_string_lossy(),
                            )
                            .small(),
                        );
                    }
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui
                            .button(
                                egui::RichText::new("Xóa")
                                    .strong()
                                    .color(Color32::from_rgb(245, 110, 110)),
                            )
                            .clicked()
                        {
                            self.pending_delete = None;
                            self.execute_delete(files);
                        }
                        if ui.button("Hủy").clicked() {
                            self.pending_delete = None;
                        }
                    });
                });
            if !open {
                self.pending_delete = None;
            }
        }

        egui::TopBottomPanel::top("browser-toolbar").show(ctx, |ui| {
            ui.horizontal(|ui| {
                if ui.button("📂  Mở thư mục").clicked()
                    && let Some(path) = rfd::FileDialog::new().pick_folder()
                {
                    self.open_root(path);
                }
                if ui.button("↻  Tải lại").clicked()
                    && let Some(path) = self.folder.clone()
                {
                    self.open_folder(path);
                }
                ui.separator();
                let filter_response = ui.add_sized(
                    [200.0, 24.0],
                    egui::TextEdit::singleline(&mut self.filter).hint_text("Lọc tên ảnh…"),
                );
                if filter_response.changed() {
                    self.arrow_selection_history.clear();
                    let visible_now = self.visible_entries();
                    if self.filter.trim().is_empty() {
                        let target = self
                            .keyboard_focus
                            .as_ref()
                            .filter(|path| self.entries.contains(*path))
                            .cloned()
                            .or_else(|| {
                                self.anchor
                                    .as_ref()
                                    .filter(|path| self.entries.contains(*path))
                                    .cloned()
                            })
                            .or_else(|| {
                                self.entries
                                    .iter()
                                    .find(|path| self.selected.contains(*path))
                                    .cloned()
                            });
                        self.scroll_to_path = target.clone();
                        self.keyboard_focus = target;
                    } else {
                        let focus_visible = self
                            .keyboard_focus
                            .as_ref()
                            .is_some_and(|f| visible_now.iter().any(|&i| self.entries[i] == *f));
                        if !focus_visible {
                            let first_match = visible_now.first().map(|&i| self.entries[i].clone());
                            self.keyboard_focus = first_match.clone();
                            self.anchor = first_match.clone();
                            self.scroll_to_path = first_match;
                        } else if let Some(focus) = self.keyboard_focus.clone() {
                            self.scroll_to_path = Some(focus);
                        }
                    }
                    self.save_state();
                }
                ui.separator();
                ui.label("Nhảy:");
                let jump_resp = ui
                    .add_sized(
                        [48.0, 24.0],
                        egui::TextEdit::singleline(&mut self.jump_label_input)
                            .hint_text("3,2,1"),
                    )
                    .on_hover_text("Nhập nhãn (vd: 3, 2, 1) rồi bấm ◀ hoặc ▶ (Alt+← / Alt+→)");
                if jump_resp.changed() {
                    self.save_state();
                }
                if jump_resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                    self.jump_to_label(1);
                }
                if ui
                    .button("◀")
                    .on_hover_text("Nhảy về ảnh mang nhãn này liền trước (Alt+←)")
                    .clicked()
                {
                    self.jump_to_label(-1);
                }
                if ui
                    .button("▶")
                    .on_hover_text("Nhảy tới ảnh mang nhãn này liền sau (Alt+→)")
                    .clicked()
                {
                    self.jump_to_label(1);
                }
                ui.add_space(4.0);
                ui.label("Size");
                let thumbnail_response = ui.add_sized(
                    [90.0, 20.0],
                    egui::Slider::new(&mut self.thumbnail_size, 104.0..=220.0).show_value(false),
                );
                if thumbnail_response.changed() {
                    self.save_state();
                }
                if self.folder.is_some() {
                    ui.separator();
                    let path_response = ui.add_sized(
                        [340.0, 24.0],
                        egui::TextEdit::singleline(&mut self.folder_path_input)
                            .hint_text("Nhập đường dẫn thư mục rồi nhấn Enter"),
                    );
                    let enter = path_response.lost_focus()
                        && ui.input(|input| input.key_pressed(Key::Enter));
                    let open_clicked = ui.button("Đi").clicked();
                    if enter || open_clicked {
                        self.open_path_input();
                    }
                }
            });
        });

        egui::TopBottomPanel::bottom("browser-status").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label(format!("{} ảnh", self.entries.len()));
                ui.separator();
                ui.label(format!("{} đã chọn", self.selected.len()));
                ui.separator();
                ui.label(&self.status);
            });
        });

        egui::SidePanel::left("label-rail")
            .resizable(false)
            .exact_width(68.0)
            .show(ctx, |ui| {
                ui.add_space(8.0);
                let labels_snapshot = self.labels.clone();
                let mut to_apply: Option<String> = None;
                let mut to_remove: Option<String> = None;
                for label in &labels_snapshot {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 2.0;
                        let color = label_color(label);
                        let btn = egui::Button::new(
                            egui::RichText::new(format!("-{label}")).strong().color(color),
                        );
                        if ui
                            .add_sized([40.0, 28.0], btn)
                            .on_hover_text(format!("Gán -{label} cho ảnh đã chọn"))
                            .clicked()
                        {
                            to_apply = Some(label.clone());
                        }
                        if ui
                            .add_sized([16.0, 28.0], egui::Button::new("×").frame(false))
                            .on_hover_text(format!("Gỡ nút -{label}"))
                            .clicked()
                        {
                            to_remove = Some(label.clone());
                        }
                    });
                    ui.add_space(2.0);
                }
                if let Some(lbl) = to_apply {
                    self.apply_label(Some(&lbl));
                }
                if let Some(lbl) = to_remove {
                    self.remove_custom_label(&lbl);
                }
                ui.separator();
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    let add_resp = ui
                        .add_sized(
                            [38.0, 22.0],
                            egui::TextEdit::singleline(&mut self.new_label_input).hint_text("+"),
                        )
                        .on_hover_text("Thêm nhãn mới (vd: 4, 5, note)");
                    let enter = add_resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    if (ui.add_sized([20.0, 22.0], egui::Button::new("+")).clicked() || enter)
                        && !self.new_label_input.trim().is_empty()
                    {
                        self.add_custom_label();
                    }
                });
                ui.separator();
                ui.vertical_centered(|ui| {
                    if ui
                        .add_enabled(!self.selected.is_empty(), egui::Button::new("Clr"))
                        .on_hover_text("Xóa hậu tố nhãn khỏi ảnh đã chọn")
                        .clicked()
                    {
                        self.apply_label(None);
                    }
                });
            });

        egui::SidePanel::left("folder-tree")
            .resizable(true)
            .default_width(230.0)
            .width_range(170.0..=420.0)
            .show(ctx, |ui| {
                ui.heading("Thư mục");
                ui.separator();
                if let Some(root) = self.root.clone() {
                    egui::ScrollArea::vertical().show(ui, |ui| self.draw_folder_node(ui, &root));
                } else {
                    ui.label("Mở thư mục dataset để bắt đầu.");
                }
            });

        egui::CentralPanel::default().show(ctx, |ui| {
            let grid_rect = ui.max_rect();
            let pointer_over_grid = ctx.input(|input| {
                input
                    .pointer
                    .hover_pos()
                    .is_some_and(|position| grid_rect.contains(position))
            });
            if pointer_over_grid {
                ctx.input_mut(|input| input.smooth_scroll_delta.y *= 2.5);
            }
            let visible = self.visible_entries();
            if visible.is_empty() {
                self.last_grid_layout = None;
                let message = if self.entries.is_empty() {
                    "Thư mục này chưa có ảnh trực tiếp. Mở rộng thư mục bên trái rồi chọn shift1 hoặc shift2."
                } else {
                    "Không có ảnh khớp với bộ lọc tên hiện tại."
                };
                ui.centered_and_justified(|ui| {
                    ui.add(egui::Label::new(message).wrap());
                });
                return;
            }
            ui.spacing_mut().scroll.floating = false;
            ui.spacing_mut().scroll.bar_width = 14.0;
            ui.spacing_mut().scroll.bar_inner_margin = 4.0;
            ui.spacing_mut().scroll.bar_outer_margin = 2.0;
            let scrollbar_reserved = ui.spacing().scroll.bar_width
                + ui.spacing().scroll.bar_inner_margin
                + ui.spacing().scroll.bar_outer_margin;
            let available_width = (ui.available_width() - scrollbar_reserved).max(64.0);
            let thumbnail_size = self.thumbnail_size.min((available_width - 16.0).max(64.0));
            let tile_width = thumbnail_size + 20.0;
            let image_size = vec2(thumbnail_size, thumbnail_size * 0.72);
            let spacing = ui.spacing().item_spacing;
            let columns = ((available_width + spacing.x) / (tile_width + spacing.x))
                .floor()
                .max(1.0) as usize;
            let row_height = image_size.y + 92.0;
            let row_stride = row_height + spacing.y;
            let total_rows = visible.len().div_ceil(columns);
            let reset_scroll = std::mem::take(&mut self.reset_grid_scroll);
            let scroll_to_path = self.scroll_to_path.take();
            let override_scroll_y = self.override_grid_scroll_y.take();
            let mut scroll_area = egui::ScrollArea::vertical()
                .id_salt("thumbnail-grid")
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
                .drag_to_scroll(false);
            if reset_scroll {
                scroll_area = scroll_area.vertical_scroll_offset(0.0);
            } else if let Some(offset_y) = override_scroll_y {
                scroll_area = scroll_area.vertical_scroll_offset(offset_y);
            } else if let Some(target) = scroll_to_path {
                let target_row = self
                    .entries
                    .iter()
                    .position(|path| path == &target)
                    .and_then(|entry_index| {
                        visible.iter().position(|index| *index == entry_index)
                    })
                    .map(|visible_index| visible_index / columns);
                if let Some(row) = target_row {
                    let row_center = row as f32 * row_stride + row_height * 0.5;
                    let viewport_center = ui.available_height() * 0.5;
                    let centered_offset = (row_center - viewport_center).max(0.0);
                    scroll_area = scroll_area.vertical_scroll_offset(centered_offset);
                }
            }
            let content_origin = ui.cursor().min;
            let scroll_out = scroll_area.show_rows(
                ui,
                row_height,
                total_rows,
                |ui, rows| {
                    for row in rows {
                        ui.horizontal(|ui| {
                            for column in 0..columns {
                                let visible_index = row * columns + column;
                                if let Some(&entry_index) = visible.get(visible_index) {
                                    let path = self.entries[entry_index].clone();
                                    self.draw_tile(ui, &path, tile_width, image_size, ctx);
                                }
                            }
                        });
                    }
                },
            );
            draw_scrollbar_label_markers(
                ui,
                grid_rect,
                scroll_out.inner_rect,
                total_rows,
                &self.entries,
                &visible,
                columns,
                &self.labels,
            );
            self.last_grid_layout = Some(GridLayout {
                viewport_rect: scroll_out.inner_rect,
                content_origin,
                tile_width,
                row_height,
                spacing,
                columns,
                scroll_y: scroll_out.state.offset.y,
            });
            if let Some(rect) = self.update_marquee(ctx, &visible) {
                ui.painter().rect_filled(
                    rect,
                    2.0,
                    Color32::from_rgba_unmultiplied(65, 145, 235, 45),
                );
                ui.painter().rect_stroke(
                    rect,
                    2.0,
                    Stroke::new(1.5_f32, Color32::from_rgb(90, 170, 250)),
                    egui::StrokeKind::Inside,
                );
            }
        });
    }
}

fn read_images(folder: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut images = std::fs::read_dir(folder)?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            let is_file = entry.file_type().ok()?.is_file();
            let extension = path.extension()?.to_string_lossy().to_ascii_lowercase();
            (is_file && IMAGE_EXTENSIONS.contains(&extension.as_str())).then_some(path)
        })
        .collect::<Vec<_>>();
    images.sort_by_cached_key(|path| {
        path.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_ascii_lowercase()
    });
    Ok(images)
}

fn read_folders(folder: &Path) -> Vec<PathBuf> {
    let mut paths = std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_type().ok()?.is_dir().then_some(entry.path()))
        .collect::<Vec<_>>();
    paths.sort_by_cached_key(|path| {
        path.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_ascii_lowercase()
    });
    paths
}

fn decode_image(path: &Path) -> anyhow::Result<DecodedImage> {
    let image = image::open(path)?.thumbnail(240, 172);
    let rgba = image.to_rgba8();
    Ok(DecodedImage {
        size: [rgba.width() as usize, rgba.height() as usize],
        rgba: rgba.into_raw(),
    })
}

fn normalize_label_input(raw: &str) -> Option<String> {
    let s = raw.trim().trim_start_matches('-').trim();
    if s.is_empty() || s.len() > 24 {
        return None;
    }
    if s.chars()
        .any(|c| c.is_whitespace() || matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
    {
        return None;
    }
    Some(s.to_string())
}

fn strip_label_suffix<'a>(stem: &'a str, known_labels: &[String]) -> (&'a str, Option<&'a str>) {
    if let Some((base, suffix)) = stem.rsplit_once('-')
        && (BUILTIN_LABELS.contains(&suffix) || known_labels.iter().any(|l| l == suffix))
    {
        return (base, Some(suffix));
    }
    (stem, None)
}

fn labeled_path(path: &Path, label: &str, known_labels: &[String]) -> Option<PathBuf> {
    let clean = normalize_label_input(label)?;
    let stem = path.file_stem()?.to_str()?;
    let (base, _) = strip_label_suffix(stem, known_labels);
    let extension = path.extension()?.to_str()?;
    Some(path.with_file_name(format!("{base}-{clean}.{extension}")))
}

fn unlabeled_path(path: &Path, known_labels: &[String]) -> Option<PathBuf> {
    let stem = path.file_stem()?.to_str()?;
    let (base, existing) = strip_label_suffix(stem, known_labels);
    if existing.is_none() {
        return Some(path.to_path_buf());
    }
    let extension = path.extension()?.to_str()?;
    Some(path.with_file_name(format!("{base}.{extension}")))
}

fn image_label(path: &Path, known_labels: &[String]) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    strip_label_suffix(stem, known_labels)
        .1
        .map(str::to_string)
}

fn label_color(label: &str) -> Color32 {
    match label {
        "0" => Color32::from_rgb(70, 180, 245),
        "1" => Color32::from_rgb(70, 195, 135),
        "2" => Color32::from_rgb(240, 175, 65),
        "3" => Color32::from_rgb(190, 135, 245),
        other => {
            const PALETTE: &[Color32] = &[
                Color32::from_rgb(240, 115, 140),
                Color32::from_rgb(110, 215, 210),
                Color32::from_rgb(225, 210, 90),
                Color32::from_rgb(245, 145, 90),
                Color32::from_rgb(155, 175, 250),
                Color32::from_rgb(165, 225, 115),
            ];
            let hash = other.bytes().fold(0usize, |acc, b| acc.wrapping_add(b as usize));
            PALETTE[hash % PALETTE.len()]
        }
    }
}

fn label_sort_rank(label: &str) -> (u8, &str) {
    match label {
        "3" => (0, label),
        "1" => (1, label),
        "2" => (2, label),
        "0" => (3, label),
        _ => (4, label),
    }
}

fn collect_row_label_markers(
    entries: &[PathBuf],
    visible: &[usize],
    columns: usize,
    known_labels: &[String],
) -> Vec<(usize, Vec<String>)> {
    let cols = columns.max(1);
    let total_rows = visible.len().div_ceil(cols);
    let mut markers = Vec::new();
    for row in 0..total_rows {
        let start = row * cols;
        let end = (start + cols).min(visible.len());
        let mut row_labels: Vec<String> = Vec::new();
        for &entry_idx in &visible[start..end] {
            if let Some(lbl) = image_label(&entries[entry_idx], known_labels) {
                if !row_labels.iter().any(|existing| existing == &lbl) {
                    row_labels.push(lbl);
                }
            }
        }
        if !row_labels.is_empty() {
            row_labels.sort_by(|a, b| label_sort_rank(a).cmp(&label_sort_rank(b)));
            markers.push((row, row_labels));
        }
    }
    markers
}

#[allow(clippy::too_many_arguments)]
fn draw_scrollbar_label_markers(
    ui: &egui::Ui,
    grid_rect: Rect,
    viewport_rect: Rect,
    total_rows: usize,
    entries: &[PathBuf],
    visible: &[usize],
    columns: usize,
    known_labels: &[String],
) {
    if total_rows == 0 || visible.is_empty() {
        return;
    }
    let scroll_style = &ui.spacing().scroll;
    let track_left = if viewport_rect.right() + scroll_style.bar_inner_margin + 4.0 < grid_rect.right() {
        viewport_rect.right() + scroll_style.bar_inner_margin
    } else {
        (grid_rect.right() - scroll_style.bar_outer_margin - scroll_style.bar_width)
            .max(grid_rect.left())
    };
    let track_right = (track_left + scroll_style.bar_width).min(grid_rect.right());
    let track_rect = Rect::from_min_max(
        pos2(track_left, viewport_rect.top()),
        pos2(track_right, viewport_rect.bottom()),
    );
    if track_rect.width() < 2.0 || track_rect.height() < 4.0 {
        return;
    }

    let markers = collect_row_label_markers(entries, visible, columns, known_labels);
    if markers.is_empty() {
        return;
    }

    let painter = ui.painter();
    let tick_half_h = 1.25_f32;
    let total_rows_f = total_rows as f32;
    for (row, labels) in markers {
        let t = (row as f32 + 0.5) / total_rows_f;
        let y = (track_rect.top() + t * track_rect.height())
            .clamp(track_rect.top() + tick_half_h, track_rect.bottom() - tick_half_h);
        let seg_w = track_rect.width() / labels.len() as f32;
        for (idx, lbl) in labels.iter().enumerate() {
            let x0 = track_rect.left() + idx as f32 * seg_w;
            let x1 = if idx + 1 == labels.len() {
                track_rect.right()
            } else {
                x0 + seg_w
            };
            let color = label_color(lbl);
            let tick_rect = Rect::from_min_max(
                pos2(x0, y - tick_half_h),
                pos2(x1, y + tick_half_h),
            );
            painter.rect_filled(tick_rect, 0.5, color);
        }
    }
}

fn find_label_jump_pos(
    entries: &[PathBuf],
    visible: &[usize],
    current: Option<usize>,
    direction: i8,
    target_label: &str,
    known_labels: &[String],
) -> Option<usize> {
    if visible.is_empty() || direction == 0 {
        return None;
    }
    if direction > 0 {
        let start = current.map_or(0, |pos| pos.saturating_add(1));
        (start..visible.len())
            .find(|&pos| image_label(&entries[visible[pos]], known_labels).as_deref() == Some(target_label))
    } else {
        let end = current.unwrap_or(visible.len());
        (0..end)
            .rev()
            .find(|&pos| image_label(&entries[visible[pos]], known_labels).as_deref() == Some(target_label))
    }
}

// ponytail: O(N) visible scan per drag frame; fast to 50k items, switch to row-range slicing if ever larger.
fn marquee_selected_indices(
    content_rect: Rect,
    visible_len: usize,
    columns: usize,
    tile_width: f32,
    row_height: f32,
    spacing: Vec2,
) -> Vec<usize> {
    let mut hits = Vec::new();
    let cols = columns.max(1);
    let col_stride = tile_width + spacing.x;
    let row_stride = row_height + spacing.y;
    for vis_idx in 0..visible_len {
        let row = vis_idx / cols;
        let col = vis_idx % cols;
        let tile = Rect::from_min_size(
            pos2(col as f32 * col_stride, row as f32 * row_stride),
            vec2(tile_width, row_height),
        );
        if content_rect.intersects(tile) {
            hits.push(vis_idx);
        }
    }
    hits
}

/// Computes the marquee selection set from `base` and the hit visible indices.
fn apply_marquee_hits(
    entries: &[PathBuf],
    visible: &[usize],
    hit_vis_indices: &[usize],
    base: &HashSet<PathBuf>,
    toggle: bool,
) -> HashSet<PathBuf> {
    let mut selected = base.clone();
    for &vis_idx in hit_vis_indices {
        let Some(&entry_idx) = visible.get(vis_idx) else {
            continue;
        };
        let path = &entries[entry_idx];
        if toggle && base.contains(path) {
            selected.remove(path);
        } else {
            selected.insert(path.clone());
        }
    }
    selected
}

fn transfer_files(paths: &[PathBuf], dst_dir: &Path, cut: bool) -> (usize, usize, Vec<PathBuf>) {
    let mut done = 0usize;
    let mut skipped = 0usize;
    let mut created = Vec::new();
    for src in paths {
        let Some(name) = src.file_name() else {
            skipped += 1;
            continue;
        };
        let dst = dst_dir.join(name);
        if src == &dst || dst.exists() || !src.is_file() {
            skipped += 1;
            continue;
        }
        let ok = if cut {
            std::fs::rename(src, &dst).is_ok()
                || (std::fs::copy(src, &dst).is_ok() && std::fs::remove_file(src).is_ok())
        } else {
            std::fs::copy(src, &dst).is_ok()
        };
        if ok {
            done += 1;
            created.push(dst);
        } else {
            skipped += 1;
        }
    }
    (done, skipped, created)
}

fn saved_state_path() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .map(|path| path.join("RestaurantLabelBrowser").join("state.json"))
}

fn load_saved_state() -> Option<SavedBrowserState> {
    let contents = std::fs::read(saved_state_path()?).ok()?;
    serde_json::from_slice(&contents).ok()
}

fn main() -> eframe::Result<()> {
    let initial_folder = std::env::args_os().nth(1).map(PathBuf::from);
    eframe::run_native(
        "Restaurant Label Browser",
        eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default()
                .with_inner_size([1660.0, 980.0])
                .with_min_inner_size([1050.0, 650.0]),
            ..Default::default()
        },
        Box::new(move |cc| Ok(Box::new(BrowserApp::new(cc, initial_folder)))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_labels_normalize_and_relabel() {
        let mut labels = default_labels();
        labels.push("4".into());
        labels.push("clean".into());

        assert_eq!(normalize_label_input(" -5 "), Some("5".into()));
        assert_eq!(normalize_label_input("bad/lbl"), None);

        let p = Path::new("site_01_A9_193711-3.jpg");
        assert_eq!(image_label(p, &labels), Some("3".into()));
        assert_eq!(
            labeled_path(p, "clean", &labels),
            Some(PathBuf::from("site_01_A9_193711-clean.jpg"))
        );
        let p2 = Path::new("site_01_A9_193711-clean.jpg");
        assert_eq!(
            unlabeled_path(p2, &labels),
            Some(PathBuf::from("site_01_A9_193711.jpg"))
        );
    }

    #[test]
    fn jump_to_label_finds_prev_and_next() {
        let labels = default_labels();
        let entries = vec![
            PathBuf::from("a_100000-3.jpg"),
            PathBuf::from("a_100005.jpg"),
            PathBuf::from("a_100010-2.jpg"),
            PathBuf::from("a_100015-3.jpg"),
        ];
        let visible = vec![0, 1, 2, 3];
        assert_eq!(
            find_label_jump_pos(&entries, &visible, Some(1), 1, "3", &labels),
            Some(3)
        );
        assert_eq!(
            find_label_jump_pos(&entries, &visible, Some(2), -1, "3", &labels),
            Some(0)
        );
        assert_eq!(
            find_label_jump_pos(&entries, &visible, Some(3), 1, "3", &labels),
            None
        );
    }

    #[test]
    fn marquee_hits_offscreen_rows_in_content_coords() {
        let rect = Rect::from_min_max(pos2(10.0, 50.0), pos2(150.0, 500.0));
        let hits = marquee_selected_indices(rect, 9, 3, 120.0, 200.0, vec2(8.0, 4.0));
        assert_eq!(hits, vec![0, 1, 3, 4, 6, 7]);
    }

    #[test]
    fn marquee_shrink_unselects_and_ctrl_toggles() {
        let entries: Vec<PathBuf> = (0..6)
            .map(|i| PathBuf::from(format!("img_{i}.jpg")))
            .collect();
        let visible = vec![0, 1, 2, 3, 4, 5];

        // Plain drag expanding down then shrinking back up unselects items that left the box.
        let base_empty = HashSet::new();
        let expanded = apply_marquee_hits(&entries, &visible, &[0, 1, 3, 4], &base_empty, false);
        assert_eq!(expanded.len(), 4);
        assert!(expanded.contains(&entries[4]));
        let shrunk = apply_marquee_hits(&entries, &visible, &[0, 1], &base_empty, false);
        assert_eq!(
            shrunk,
            HashSet::from([entries[0].clone(), entries[1].clone()])
        );

        // Ctrl+drag toggles relative to base selection: selected hits unselect, unselected hits select.
        let base = HashSet::from([entries[0].clone(), entries[1].clone(), entries[5].clone()]);
        let toggled = apply_marquee_hits(&entries, &visible, &[1, 3], &base, true);
        assert_eq!(
            toggled,
            HashSet::from([entries[0].clone(), entries[3].clone(), entries[5].clone()])
        );

        // Shift+drag adds newly hit items without unselecting items already in base.
        let additive = apply_marquee_hits(&entries, &visible, &[1, 3], &base, false);
        assert_eq!(
            additive,
            HashSet::from([
                entries[0].clone(),
                entries[1].clone(),
                entries[3].clone(),
                entries[5].clone(),
            ])
        );
    }

    #[test]
    fn scrollbar_row_markers_group_and_dedup_by_row() {
        let labels = default_labels();
        let entries = vec![
            PathBuf::from("a_100000.jpg"),
            PathBuf::from("a_100002-0.jpg"),
            PathBuf::from("a_100004-3.jpg"), // row 0 -> ["3", "0"]
            PathBuf::from("a_100006.jpg"),
            PathBuf::from("a_100008.jpg"),
            PathBuf::from("a_100010.jpg"),   // row 1 -> empty (omitted)
            PathBuf::from("a_100012-2.jpg"),
            PathBuf::from("a_100014-2.jpg"), // row 2 -> ["2"] (deduped)
        ];
        let visible: Vec<usize> = (0..entries.len()).collect();
        let markers = collect_row_label_markers(&entries, &visible, 3, &labels);
        assert_eq!(
            markers,
            vec![
                (0, vec!["3".to_string(), "0".to_string()]),
                (2, vec!["2".to_string()]),
            ]
        );
    }
}
