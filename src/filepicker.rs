#![allow(dead_code)]
//! Gestionnaire de fichiers intégré : choisir une ou plusieurs pièces jointes.

use eframe::egui::{self, Color32, CornerRadius, Frame, Margin, RichText, Stroke};
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

/// Dossiers que le confinement de l'application autorise à lire.
const ROOTS: [(&str, &str); 5] = [
    ("Téléchargements", "Downloads"),
    ("Documents", "Documents"),
    ("Images", "Pictures"),
    ("Musique", "Music"),
    ("Vidéos", "Videos"),
];

/// Taille de l'aperçu (miniature d'image ou icône de fichier) en pixels logiques.
const THUMB_SIZE: f32 = 56.0;
/// Limite de décodage d'image pour garder l'affichage fluide sur téléphone.
const MAX_THUMB_SRC_BYTES: u64 = 25_000_000;
/// Nombre maximum de threads de décodage en parallèle.
const MAX_WORKER_THREADS: usize = 2;

#[derive(Clone, Copy, PartialEq, Eq)]
enum FileKind {
    Image,
    Pdf,
    Docx,
    Text,
    Other,
}

struct DecodedThumb {
    path: PathBuf,
    size: [usize; 2],
    rgba: Vec<u8>,
}

enum ThumbState {
    Loading,
    Ready(egui::TextureHandle),
    Failed,
}

fn classify_file(path: &Path) -> FileKind {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some("png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "tif" | "tiff" | "ico") => {
            FileKind::Image
        }
        Some("pdf") => FileKind::Pdf,
        Some("doc" | "docx" | "odt" | "rtf") => FileKind::Docx,
        Some("txt" | "md" | "log" | "csv" | "json" | "xml" | "yaml" | "yml" | "ini" | "cfg") => {
            FileKind::Text
        }
        _ => FileKind::Other,
    }
}

pub struct FilePicker {
    /// Dossier affiché ; `None` : la liste des dossiers de départ.
    dir: Option<PathBuf>,
    /// Identifiant de génération du dossier courant pour ignorer les résultats périmés.
    generation: u64,
    /// (chemin, est un dossier, taille)
    entries: Vec<(PathBuf, bool, u64)>,
    error: Option<String>,
    selected: BTreeSet<PathBuf>,
    /// État des miniatures pour le dossier courant.
    thumbs: HashMap<PathBuf, ThumbState>,
    /// File d'attente des images à décoder en arrière-plan : `(génération, chemin, taille, côté_px)`.
    queue: VecDeque<(u64, PathBuf, u64, u32)>,
    active_workers: usize,
    tx: Sender<(u64, Option<DecodedThumb>)>,
    rx: Receiver<(u64, Option<DecodedThumb>)>,
}

impl Default for FilePicker {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            dir: None,
            generation: 0,
            entries: Vec::new(),
            error: None,
            selected: BTreeSet::new(),
            thumbs: HashMap::new(),
            queue: VecDeque::new(),
            active_workers: 0,
            tx,
            rx,
        }
    }
}

fn row(ui: &mut egui::Ui, text: &str) -> bool {
    let button = egui::Button::new(RichText::new(text).size(15.0))
        .wrap_mode(egui::TextWrapMode::Truncate);
    ui.add_sized([ui.available_width(), 44.0], button).clicked()
}

fn human(bytes: u64) -> String {
    if bytes < 1_000_000 {
        format!("{} Ko", bytes.div_ceil(1000))
    } else {
        format!("{:.1} Mo", bytes as f64 / 1e6)
    }
}

/// Décode et redimensionne une image hors du thread UI.
fn decode_thumbnail_worker(path: PathBuf, file_size: u64, side: u32) -> Option<DecodedThumb> {
    if file_size > MAX_THUMB_SRC_BYTES {
        return None;
    }
    let bytes = std::fs::read(&path).ok()?;
    let img = image::load_from_memory(&bytes).ok()?;
    let thumb = img.thumbnail(side, side).to_rgba8();
    let size = [thumb.width() as usize, thumb.height() as usize];
    let rgba = thumb.into_raw();
    Some(DecodedThumb { path, size, rgba })
}

/// Dessine une icône vectorielle lisible selon le type de fichier (PDF, DOCX, TXT, générique).
fn draw_file_icon(ui: &mut egui::Ui, rect: egui::Rect, kind: FileKind) {
    let painter = ui.painter();
    let r = rect.shrink(3.0);
    let (bg, border, label, label_color) = match kind {
        FileKind::Pdf => (
            Color32::from_rgb(148, 34, 40),
            Color32::from_rgb(232, 92, 98),
            "PDF",
            Color32::from_rgb(255, 232, 234),
        ),
        FileKind::Docx => (
            Color32::from_rgb(32, 68, 142),
            Color32::from_rgb(104, 158, 248),
            "DOCX",
            Color32::from_rgb(228, 240, 255),
        ),
        FileKind::Text => (
            Color32::from_rgb(44, 82, 66),
            Color32::from_rgb(112, 192, 152),
            "TXT",
            Color32::from_rgb(226, 250, 236),
        ),
        FileKind::Image => (
            Color32::from_rgb(72, 52, 108),
            Color32::from_rgb(164, 128, 234),
            "IMG",
            Color32::from_rgb(240, 230, 255),
        ),
        FileKind::Other => (
            Color32::from_rgb(52, 58, 74),
            Color32::from_rgb(122, 132, 154),
            "FILE",
            Color32::from_rgb(224, 230, 244),
        ),
    };

    let doc_rect = egui::Rect::from_min_max(
        egui::pos2(r.left() + 4.0, r.top() + 1.0),
        egui::pos2(r.right() - 4.0, r.bottom() - 1.0),
    );
    painter.rect_filled(doc_rect, CornerRadius::same(6), bg);
    painter.rect_stroke(
        doc_rect,
        CornerRadius::same(6),
        Stroke::new(1.5, border),
        egui::StrokeKind::Inside,
    );

    let line_color = Color32::from_rgba_unmultiplied(255, 255, 255, 65);
    let y1 = doc_rect.top() + 10.0;
    let y2 = doc_rect.top() + 16.0;
    painter.line_segment(
        [
            egui::pos2(doc_rect.left() + 7.0, y1),
            egui::pos2(doc_rect.right() - 10.0, y1),
        ],
        Stroke::new(1.5, line_color),
    );
    painter.line_segment(
        [
            egui::pos2(doc_rect.left() + 7.0, y2),
            egui::pos2(doc_rect.right() - 7.0, y2),
        ],
        Stroke::new(1.5, line_color),
    );

    let font_size = if label.len() >= 4 { 10.0 } else { 11.5 };
    painter.text(
        egui::pos2(doc_rect.center().x, doc_rect.bottom() - 11.0),
        egui::Align2::CENTER_CENTER,
        label,
        egui::FontId::proportional(font_size),
        label_color,
    );
}

impl FilePicker {
    fn open_dir(&mut self, dir: Option<PathBuf>) {
        self.entries.clear();
        self.thumbs.clear();
        self.queue.clear();
        self.error = None;
        self.generation = self.generation.wrapping_add(1);
        if let Some(path) = &dir {
            match std::fs::read_dir(path) {
                Ok(list) => {
                    for entry in list.flatten() {
                        if entry.file_name().to_string_lossy().starts_with('.') {
                            continue;
                        }
                        let Ok(meta) = std::fs::metadata(entry.path()) else { continue };
                        self.entries.push((entry.path(), meta.is_dir(), meta.len()));
                    }
                    // Dossiers d'abord, puis par nom.
                    self.entries.sort_by_key(|(p, is_dir, _)| {
                        (!is_dir, p.file_name().map(|n| n.to_string_lossy().to_lowercase()))
                    });
                }
                Err(err) => self.error = Some(format!("Dossier illisible : {err}")),
            }
        }
        self.dir = dir;
    }

    fn enqueue_thumbnail(&mut self, ctx: &egui::Context, path: PathBuf, file_size: u64) {
        if self.thumbs.contains_key(&path) {
            return;
        }
        self.thumbs.insert(path.clone(), ThumbState::Loading);
        let side = ((THUMB_SIZE * ctx.pixels_per_point().max(1.0)).round() as u32).clamp(64, 256);
        self.queue.push_back((self.generation, path, file_size, side));
    }

    fn pump_workers(&mut self, ctx: &egui::Context) {
        while let Ok((gen, decoded)) = self.rx.try_recv() {
            self.active_workers = self.active_workers.saturating_sub(1);
            if gen != self.generation {
                continue;
            }
            if let Some(item) = decoded {
                let color_img =
                    egui::ColorImage::from_rgba_unmultiplied(item.size, &item.rgba);
                let tex_name = format!("fp_thumb_{}_{}", self.generation, item.path.display());
                let handle = ctx.load_texture(tex_name, color_img, egui::TextureOptions::LINEAR);
                self.thumbs.insert(item.path, ThumbState::Ready(handle));
            }
            ctx.request_repaint();
        }

        while self.active_workers < MAX_WORKER_THREADS {
            let Some((gen, path, file_size, side)) = self.queue.pop_front() else {
                break;
            };
            if gen != self.generation {
                continue;
            }
            self.active_workers += 1;
            let tx = self.tx.clone();
            thread::spawn(move || {
                let res = decode_thumbnail_worker(path.clone(), file_size, side);
                if res.is_none() {
                    let _ = tx.send((gen, None));
                    return;
                }
                let _ = tx.send((gen, res));
            });
        }

        if self.active_workers > 0 || !self.queue.is_empty() {
            ctx.request_repaint();
        }
    }

    /// Affiche le sélecteur ; retourne `Some` à la fermeture (liste vide si annulé).
    pub fn show(&mut self, ctx: &egui::Context) -> Option<Vec<PathBuf>> {
        self.pump_workers(ctx);

        let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
        let screen = ctx.content_rect().size();
        let (mut result, mut go, mut toggle) = (None, None, None);
        egui::Modal::new(egui::Id::new("file_picker")).show(ctx, |ui| {
            ui.set_width(screen.x - 40.0);
            ui.heading("Joindre des fichiers");
            if let Some(dir) = &self.dir {
                if row(ui, "⬆ Retour") {
                    let is_root = ROOTS.iter().any(|(_, f)| home.join(f) == *dir);
                    go = Some(if is_root { None } else { dir.parent().map(PathBuf::from) });
                }
                ui.label(dir.strip_prefix(&home).unwrap_or(dir).display().to_string());
            }
            egui::ScrollArea::vertical()
                .max_height(screen.y * 0.55)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    if self.dir.is_none() {
                        for (label, folder) in ROOTS {
                            if row(ui, &format!("📁 {label}")) {
                                go = Some(Some(home.join(folder)));
                            }
                        }
                        return;
                    }
                    let entries_snapshot = self.entries.clone();
                    for (path, is_dir, size) in &entries_snapshot {
                        let name = path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
                        if *is_dir {
                            if row(ui, &format!("📁 {name}")) {
                                go = Some(Some(path.clone()));
                            }
                        } else {
                            let selected = self.selected.contains(path);
                            let kind = classify_file(path);

                            if kind == FileKind::Image {
                                self.enqueue_thumbnail(ctx, path.clone(), *size);
                            }

                            let thumb_tex = match self.thumbs.get(path) {
                                Some(ThumbState::Ready(tex)) => Some(tex),
                                _ => None,
                            };

                            let frame_resp = Frame::new()
                                .fill(if selected {
                                    Color32::from_rgb(38, 56, 92)
                                } else {
                                    Color32::from_rgb(32, 36, 48)
                                })
                                .stroke(Stroke::new(
                                    1.0,
                                    if selected {
                                        Color32::from_rgb(108, 150, 255)
                                    } else {
                                        Color32::from_rgb(52, 58, 74)
                                    },
                                ))
                                .corner_radius(CornerRadius::same(8))
                                .inner_margin(Margin::symmetric(8, 6))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 10.0;
                                        if let Some(tex) = thumb_tex {
                                            let nat = tex.resolution_vec2();
                                            let scale = (THUMB_SIZE / nat.x.max(1.0))
                                                .min(THUMB_SIZE / nat.y.max(1.0));
                                            let draw_size = (nat * scale).max(egui::vec2(12.0, 12.0));
                                            ui.add(egui::Image::from_texture((tex.id(), draw_size)));
                                        } else {
                                            let (icon_rect, _) = ui.allocate_exact_size(
                                                egui::vec2(THUMB_SIZE, THUMB_SIZE),
                                                egui::Sense::hover(),
                                            );
                                            draw_file_icon(ui, icon_rect, kind);
                                        }

                                        let mark = if selected { "☑" } else { "☐" };
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                ui.label(
                                                    RichText::new(mark).size(20.0).color(
                                                        if selected {
                                                            Color32::from_rgb(108, 150, 255)
                                                        } else {
                                                            Color32::from_rgb(156, 164, 182)
                                                        },
                                                    ),
                                                );
                                                ui.with_layout(
                                                    egui::Layout::left_to_right(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        ui.vertical(|ui| {
                                                            ui.add(
                                                                egui::Label::new(
                                                                    RichText::new(name.as_ref())
                                                                        .size(14.5)
                                                                        .color(Color32::from_rgb(
                                                                            234, 237, 244,
                                                                        )),
                                                                )
                                                                .truncate(),
                                                            );
                                                            ui.label(
                                                                RichText::new(human(*size))
                                                                    .size(12.0)
                                                                    .color(Color32::from_rgb(
                                                                        148, 156, 174,
                                                                    )),
                                                            );
                                                        });
                                                    },
                                                );
                                            },
                                        );
                                    });
                                });

                            let hit = ui.interact(
                                frame_resp.response.rect,
                                ui.make_persistent_id(path),
                                egui::Sense::click(),
                            );
                            if hit.clicked() {
                                toggle = Some(path.clone());
                            }
                            ui.add_space(4.0);
                        }
                    }
                    if self.entries.is_empty() {
                        ui.label(self.error.as_deref().unwrap_or("Dossier vide"));
                    }
                });
            ui.separator();
            ui.horizontal(|ui| {
                let size = egui::vec2((screen.x - 50.0) / 2.0, 44.0);
                let add = egui::Button::new(format!("Ajouter ({})", self.selected.len())).min_size(size);
                if ui.add_enabled(!self.selected.is_empty(), add).clicked() {
                    result = Some(std::mem::take(&mut self.selected).into_iter().collect());
                }
                if ui.add(egui::Button::new("Annuler").min_size(size)).clicked() {
                    result = Some(Vec::new());
                }
            });
        });
        if let Some(dir) = go {
            self.open_dir(dir);
        }
        if let Some(path) = toggle {
            if !self.selected.remove(&path) {
                self.selected.insert(path);
            }
        }
        result
    }
}
