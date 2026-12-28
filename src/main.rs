mod accounts_store;
mod i18n;
mod imap_client;
mod pdfview;
mod smtp_client;
mod url_opener;
mod vkeyboard;

use accounts_store::{config_path, load_config, save_config, SavedConfig};
use eframe::egui::{self, Color32, CornerRadius, Frame, Margin, RichText, Stroke};
use i18n::{tr, Lang, LangPref};
use imap_client::{
    delete_inbox_message, fetch_inbox_messages, AccountConfig, DeleteOutcome, StoredEmail,
    SyncResult,
};
use proton_rust::{
    build_html_view, build_reply_draft, collect_image_srcs, decode_data_uri_image,
    extract_message_content, format_mail_date_long, format_mail_date_short, inspect_email,
    message_blocks, Align, Block, MailAttachment, ParsedEmail, Span,
};
use smtp_client::{
    check_attachment_budget, guess_mime, send_mail, OutgoingAttachment, OutgoingMail,
};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const PTR_THRESHOLD: f32 = 75.0;
const PTR_MAX_PULL: f32 = 130.0;
const SCROLL_CLICK_SLOP_PX: f32 = 8.0;
const MAX_FLICK_VELOCITY_Y: f32 = 3500.0;
const SCROLL_STOP_TAP_VELOCITY_Y: f32 = 15.0;
const SCROLL_MIN_VELOCITY_Y: f32 = 2.0;

#[derive(Default)]
struct MomentumScroll {
    offset_y: f32,
    last_offset_y: f32,
    velocity_y: f32,
    drag_dist: f32,
    suppress_click: bool,
    touch_id: Option<egui::TouchId>,
    last_touch_y: Option<f32>,
    pointer_dragging: bool,
}

struct ScrollFrame {
    dt: f32,
    pull_dy: f32,
    down_scroll: f32,
    pointer_down: bool,
    pointer_released: bool,
    using_touch: bool,
    touch_ended: bool,
    touch_cancelled: bool,
    fresh_press: bool,
    any_active_press: bool,
    frame_move_abs: f32,
    target_offset_y: f32,
    applying_inertia: bool,
}

impl MomentumScroll {
    fn blocks_click(&self) -> bool {
        self.suppress_click || self.drag_dist > SCROLL_CLICK_SLOP_PX
    }

    fn has_active_touch(&self) -> bool {
        self.touch_id.is_some()
    }

    fn stop(&mut self) {
        self.velocity_y = 0.0;
    }

    fn reset_gesture(&mut self) {
        self.velocity_y = 0.0;
        self.drag_dist = 0.0;
        self.suppress_click = false;
        self.touch_id = None;
        self.last_touch_y = None;
        self.pointer_dragging = false;
    }

    fn reset_all(&mut self) {
        self.offset_y = 0.0;
        self.last_offset_y = 0.0;
        self.reset_gesture();
    }

    fn push_velocity(&mut self, inst_vel: f32) {
        let clamped = inst_vel.clamp(-MAX_FLICK_VELOCITY_Y, MAX_FLICK_VELOCITY_Y);
        if self.velocity_y.abs() < 1.0 {
            self.velocity_y = clamped;
        } else {
            self.velocity_y = self.velocity_y * 0.45 + clamped * 0.55;
        }
    }

    fn begin_frame(
        &mut self,
        ctx: &egui::Context,
        viewport: egui::Rect,
        block_inertia: bool,
    ) -> ScrollFrame {
        let dt = ctx.input(|i| i.predicted_dt).clamp(0.004, 0.1);
        let mut active_touch_id = self.touch_id;
        let mut last_touch_y = self.last_touch_y;
        let was_pointer_dragging = self.pointer_dragging;

        let (
            pull_dy,
            down_scroll,
            pointer_down,
            pointer_released,
            using_touch,
            touch_started,
            touch_ended,
            touch_cancelled,
            pointer_pressed_in_view,
            frame_move_abs,
            frame_dy_signed,
        ) = ctx.input(|i| {
            let mut pull = 0.0f32;
            let mut down = 0.0f32;
            let mut move_abs = 0.0f32;
            let mut dy_signed = 0.0f32;
            let mut saw_touch_event = false;
            let mut started = false;
            let mut ended = false;
            let mut cancelled = false;

            for ev in &i.events {
                if let egui::Event::Touch { id, phase, pos, .. } = ev {
                    saw_touch_event = true;
                    match phase {
                        egui::TouchPhase::Start => {
                            if active_touch_id.is_none() && viewport.contains(*pos) {
                                active_touch_id = Some(*id);
                                last_touch_y = Some(pos.y);
                                started = true;
                            }
                        }
                        egui::TouchPhase::Move => {
                            if active_touch_id == Some(*id) {
                                if let Some(prev_y) = last_touch_y {
                                    let dy = pos.y - prev_y;
                                    move_abs += dy.abs();
                                    dy_signed += dy;
                                    if dy > 0.0 {
                                        pull += dy;
                                    } else if dy < 0.0 {
                                        down += -dy;
                                    }
                                }
                                last_touch_y = Some(pos.y);
                            } else if active_touch_id.is_none() && viewport.contains(*pos) {
                                active_touch_id = Some(*id);
                                last_touch_y = Some(pos.y);
                                started = true;
                            }
                        }
                        egui::TouchPhase::End => {
                            if active_touch_id == Some(*id) {
                                active_touch_id = None;
                                last_touch_y = None;
                                ended = true;
                            }
                        }
                        egui::TouchPhase::Cancel => {
                            if active_touch_id == Some(*id) {
                                active_touch_id = None;
                                last_touch_y = None;
                                cancelled = true;
                            }
                        }
                    }
                }
            }

            let is_touch = saw_touch_event || active_touch_id.is_some() || ended || cancelled;
            let pressed_in_view = i.pointer.any_pressed()
                && i.pointer
                    .interact_pos()
                    .is_some_and(|p| viewport.contains(p));
            if !is_touch && was_pointer_dragging && i.pointer.any_down() && !i.pointer.any_pressed()
            {
                let pd = i.pointer.delta().y;
                move_abs += pd.abs();
                dy_signed += pd;
                if pd > 0.0 {
                    pull = pd;
                } else if pd < 0.0 {
                    down = -pd;
                }
            }

            (
                pull,
                down,
                i.pointer.any_down(),
                i.pointer.any_released(),
                is_touch,
                started,
                ended,
                cancelled,
                pressed_in_view,
                move_abs,
                dy_signed,
            )
        });

        self.touch_id = active_touch_id;
        self.last_touch_y = last_touch_y;

        if touch_started {
            self.pointer_dragging = false;
        } else if !using_touch {
            if pointer_pressed_in_view {
                self.pointer_dragging = true;
            } else if !pointer_down {
                self.pointer_dragging = false;
            }
        }

        let fresh_press = touch_started || (!using_touch && pointer_pressed_in_view);
        let any_active_press = if using_touch {
            active_touch_id.is_some()
        } else {
            self.pointer_dragging && pointer_down
        };
        let any_release_now =
            touch_ended || touch_cancelled || (was_pointer_dragging && pointer_released);
        if pointer_released && !pointer_down {
            self.pointer_dragging = false;
        }

        if fresh_press {
            let was_scrolling = self.velocity_y.abs() > SCROLL_STOP_TAP_VELOCITY_Y;
            self.velocity_y = 0.0;
            self.drag_dist = 0.0;
            // Un appui pendant l'inertie stoppe le défilement sans déclencher de clic.
            self.suppress_click = was_scrolling;
        }

        if touch_cancelled {
            self.reset_gesture();
        } else if any_active_press || touch_ended {
            self.drag_dist += frame_move_abs;
            if self.drag_dist > SCROLL_CLICK_SLOP_PX {
                self.suppress_click = true;
            }
            if frame_move_abs > 0.5 {
                // frame_dy_signed > 0 => le doigt descend => le contenu monte => offset diminue
                self.push_velocity(-frame_dy_signed / dt);
            } else if !fresh_press {
                self.velocity_y *= (-6.0 * dt).exp();
                if self.velocity_y.abs() < SCROLL_MIN_VELOCITY_Y {
                    self.velocity_y = 0.0;
                }
            }
        } else if !any_release_now && self.velocity_y.abs() <= SCROLL_MIN_VELOCITY_Y {
            self.drag_dist = 0.0;
            self.suppress_click = false;
        }

        if any_release_now && !any_active_press && self.drag_dist <= SCROLL_CLICK_SLOP_PX {
            self.velocity_y = 0.0;
        }

        let mut target_offset_y = self.offset_y;
        let mut applying_inertia = false;
        if !any_active_press && !block_inertia && self.velocity_y.abs() > SCROLL_MIN_VELOCITY_Y {
            applying_inertia = true;
            target_offset_y = (self.offset_y + self.velocity_y * dt).max(0.0);
            let friction = (0.04_f32).powf(dt);
            self.velocity_y *= friction;
            if self.velocity_y.abs() <= SCROLL_MIN_VELOCITY_Y {
                self.velocity_y = 0.0;
                if !any_release_now {
                    self.suppress_click = false;
                }
            }
            ctx.request_repaint();
        }

        ScrollFrame {
            dt,
            pull_dy,
            down_scroll,
            pointer_down,
            pointer_released,
            using_touch,
            touch_ended,
            touch_cancelled,
            fresh_press,
            any_active_press,
            frame_move_abs,
            target_offset_y,
            applying_inertia,
        }
    }

    fn apply_to(&self, scroll_area: egui::ScrollArea, frame: &ScrollFrame) -> egui::ScrollArea {
        if frame.applying_inertia {
            scroll_area.vertical_scroll_offset(frame.target_offset_y)
        } else {
            scroll_area
        }
    }

    fn finish_frame(&mut self, frame: &ScrollFrame, current_offset: f32) {
        let prev_offset = self.last_offset_y;
        let offset_delta = current_offset - prev_offset;
        self.last_offset_y = current_offset;
        self.offset_y = current_offset;

        if frame.any_active_press
            && !frame.fresh_press
            && offset_delta.abs() > 0.5
            && frame.frame_move_abs <= 0.5
        {
            self.push_velocity(offset_delta / frame.dt);
        }

        let hit_top = current_offset <= 0.5 && self.velocity_y < 0.0;
        let hit_bottom = frame.applying_inertia
            && self.velocity_y > 0.0
            && current_offset + 0.5 < frame.target_offset_y
            && (current_offset - prev_offset).abs() < 0.1;
        if hit_top || hit_bottom {
            self.velocity_y = 0.0;
            if !frame.any_active_press {
                self.suppress_click = false;
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Page {
    /// Liste des messages de la boîte active (page d'ouverture).
    Inbox,
    /// Lecture d'un message (remplace la liste, bouton « Retour »).
    Message,
    /// Rédaction d'une réponse.
    Compose,
    /// Visionneuse de PDF (rendu en mémoire).
    PdfViewer,
    /// Visionneuse d'image (pièce jointe ou image d'un mail).
    ImageViewer,
    Inspector,
    Accounts,
}

const PHONE_TARGET_WIDTH: f32 = 400.0;

fn auto_zoom_for(phys_w: f32, phys_h: f32, native_ppp: f32, lomiri: bool) -> f32 {
    let native = native_ppp.max(0.5);
    let min_ratio = if lomiri { 1.5 } else { 1.9 };
    let portrait_phone = phys_h > phys_w * min_ratio && (700.0..=1700.0).contains(&phys_w);
    if !portrait_phone {
        return 1.0;
    }
    let zoom = (phys_w / PHONE_TARGET_WIDTH) / native;
    if zoom >= 1.15 {
        zoom.clamp(1.0, 4.0)
    } else {
        1.0
    }
}



fn default_vk_mode(desktop_env: Option<&str>) -> VkMode {
    match desktop_env {
        Some(d) if d.to_ascii_lowercase().contains("phosh") => VkMode::Never,
        _ => VkMode::Auto,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VkMode {
    Auto,
    Always,
    Never,
}

mod pal {
    use eframe::egui::Color32;
    pub const BG: Color32 = Color32::from_rgb(15, 17, 22);
    pub const SURFACE: Color32 = Color32::from_rgb(22, 25, 33);
    pub const SURFACE_HI: Color32 = Color32::from_rgb(31, 35, 46);
    pub const HAIRLINE: Color32 = Color32::from_rgb(34, 38, 49);
    pub const TEXT: Color32 = Color32::from_rgb(234, 237, 244);
    pub const TEXT_DIM: Color32 = Color32::from_rgb(142, 150, 168);
    pub const TEXT_FAINT: Color32 = Color32::from_rgb(98, 106, 124);
    pub const ACCENT: Color32 = Color32::from_rgb(108, 150, 255);
    pub const ACCENT_BG: Color32 = Color32::from_rgb(52, 96, 214);
    pub const DANGER: Color32 = Color32::from_rgb(236, 118, 118);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProviderPreset {
    Gmail,
    Gmx,
    LaPosteNet,
}

impl ProviderPreset {
    fn label(self) -> &'static str {
        match self {
            Self::Gmail => "Gmail",
            Self::Gmx => "GMX",
            Self::LaPosteNet => "LaPoste.net",
        }
    }

    fn all() -> [Self; 3] {
        [Self::Gmail, Self::Gmx, Self::LaPosteNet]
    }
}

impl AccountConfig {
    fn from_preset(preset: ProviderPreset) -> Self {
        match preset {
            ProviderPreset::Gmail => Self {
                provider_name: "Gmail".to_string(),
                email: String::new(),
                username: String::new(),
                password: String::new(),
                imap_host: "imap.gmail.com".to_string(),
                imap_port: "993".to_string(),
                imap_security: "SSL/TLS".to_string(),
                smtp_host: "smtp.gmail.com".to_string(),
                smtp_port: "465".to_string(),
                smtp_security: "SSL/TLS".to_string(),
            },
            ProviderPreset::Gmx => Self {
                provider_name: "GMX".to_string(),
                email: String::new(),
                username: String::new(),
                password: String::new(),
                imap_host: "imap.gmx.com".to_string(),
                imap_port: "993".to_string(),
                imap_security: "SSL/TLS".to_string(),
                smtp_host: "mail.gmx.com".to_string(),
                smtp_port: "587".to_string(),
                smtp_security: "STARTTLS".to_string(),
            },
            ProviderPreset::LaPosteNet => Self {
                provider_name: "LaPoste.net".to_string(),
                email: String::new(),
                username: String::new(),
                password: String::new(),
                imap_host: "imap.laposte.net".to_string(),
                imap_port: "993".to_string(),
                imap_security: "SSL/TLS".to_string(),
                smtp_host: "smtp.laposte.net".to_string(),
                smtp_port: "587".to_string(),
                smtp_security: "SSL/TLS".to_string(),
            },
        }
    }
}

fn is_proton_entry(acc: &AccountConfig) -> bool {
    let provider = acc.provider_name.to_ascii_lowercase();
    let host = acc.imap_host.trim();
    provider.contains("proton") || host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost")
}

#[allow(dead_code)]
struct LoadedTexture {
    label: String,
    info: String,
    handle: egui::TextureHandle,
}

type RemoteImgMsg = (String, Result<([usize; 2], Vec<u8>), String>);

const MAX_KNOWN_KEYS_PER_ACCOUNT: usize = 500;
const MAX_CONCURRENT_REMOTE_IMAGES: usize = 6;
const MAX_FAILED_REMOTE_URLS: usize = 512;
const MAX_PENDING_REMOTE_URLS: usize = 128;

enum SyncEvent {
    Progress(String),
    SingleDone(Result<SyncResult, String>),
    AllDone {
        items: Vec<(String, StoredEmail)>,
        warnings: Vec<String>,
        succeeded_accounts: Vec<String>,
    },
}

struct BgCheckMsg {
    email: String,
    result: Result<Vec<(String, String)>, String>,
}

fn panic_payload_message(payload: Box<dyn std::any::Any + Send>) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "cause inconnue".to_string())
}

fn mail_digest(mail: &StoredEmail) -> (String, String) {
    let msg_id = match mail.uid {
        Some(u) => format!("uid:{u}"),
        None => format!("seq:{}", mail.uid_or_seq),
    };
    let subj = if mail.parsed.subject.trim().is_empty() {
        "(Sans objet)".to_string()
    } else {
        mail.parsed.subject.clone()
    };
    (msg_id, subj)
}

fn extract_mail_digests(emails: &[StoredEmail]) -> Vec<(String, String)> {
    emails.iter().map(mail_digest).collect()
}

fn prune_known_mail_keys_for_account(
    known_mail_keys: &mut HashSet<String>,
    account_email: &str,
    max_keys: usize,
) -> bool {
    let acc_key = account_email.trim().to_ascii_lowercase();
    let prefix = format!("{acc_key}:");
    let mut uid_keys: Vec<(u32, String)> = Vec::new();
    let mut seq_keys: Vec<(u32, String)> = Vec::new();
    for k in known_mail_keys.iter() {
        if let Some(rest) = k.strip_prefix(&prefix) {
            if let Some(uid_str) = rest.strip_prefix("uid:") {
                if let Ok(uid) = uid_str.parse::<u32>() {
                    uid_keys.push((uid, k.clone()));
                    continue;
                }
            }
            let seq = rest
                .strip_prefix("seq:")
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(0);
            seq_keys.push((seq, k.clone()));
        }
    }
    if uid_keys.len() + seq_keys.len() <= max_keys {
        return false;
    }

    uid_keys.sort_unstable_by_key(|(uid, _)| std::cmp::Reverse(*uid));
    let keep_uid = max_keys.min(uid_keys.len());
    let mut removed = false;
    for (_, k) in uid_keys.into_iter().skip(keep_uid) {
        removed |= known_mail_keys.remove(&k);
    }

    let keep_seq = max_keys.saturating_sub(keep_uid);
    if seq_keys.len() > keep_seq {
        seq_keys.sort_unstable_by_key(|(seq, _)| std::cmp::Reverse(*seq));
        for (_, k) in seq_keys.into_iter().skip(keep_seq) {
            removed |= known_mail_keys.remove(&k);
        }
    }
    removed
}

fn register_known_mails(
    seen_accounts: &mut HashSet<String>,
    known_mail_keys: &mut HashSet<String>,
    account_email: &str,
    digests: &[(String, String)],
) -> Vec<String> {
    let acc_key = account_email.trim().to_ascii_lowercase();
    let had_seen_account = !seen_accounts.insert(acc_key.clone());
    let last_id = digests.last().map(|(id, _)| id.as_str()).unwrap_or("<none>");

    let mut new_subjects = Vec::new();
    let mut inserted_keys = Vec::new();
    for (msg_id, subj) in digests {
        let full_key = format!("{acc_key}:{msg_id}");
        if known_mail_keys.insert(full_key.clone()) {
            inserted_keys.push(full_key);
            if had_seen_account {
                new_subjects.push(subj.clone());
            }
        }
    }
    let debug_verbose = std::env::var_os("UTMAIL_DEBUG_MAIL_KEYS").is_some();
    if debug_verbose {
        let sample_items: Vec<(&str, &str)> = digests
            .iter()
            .take(5)
            .map(|(id, subj)| (id.as_str(), subj.as_str()))
            .collect();
        eprintln!(
            "[MAIL_KEYS] compte={acc_key} had_seen_account={had_seen_account} digests={} known_total={} insérées={} notif_count={} first5={:?} last={last_id} new_keys={:?}",
            digests.len(),
            known_mail_keys.len(),
            inserted_keys.len(),
            new_subjects.len(),
            sample_items,
            inserted_keys,
        );
    } else {
        eprintln!(
            "[MAIL_KEYS] compte={acc_key} had_seen_account={had_seen_account} digests={} known_total={} insérées={} notif_count={} last={last_id}",
            digests.len(),
            known_mail_keys.len(),
            inserted_keys.len(),
            new_subjects.len(),
        );
    }
    new_subjects
}

fn write_private_atomic(
    path: &Path,
    content: &str,
    restrict_parent_dir: bool,
) -> Result<(), String> {
    #[cfg(not(unix))]
    let _ = restrict_parent_dir;

    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Création dossier {} : {e}", parent.display()))?;
            #[cfg(unix)]
            if restrict_parent_dir {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
            }
        }
    }

    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(".tmp");
    let tmp_path = path.with_file_name(tmp_name);

    let write_res: std::io::Result<()> = (|| {
        #[cfg(unix)]
        let mut file = {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let f = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp_path)?;
            let _ = f.set_permissions(fs::Permissions::from_mode(0o600));
            f
        };
        #[cfg(not(unix))]
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp_path)?;

        use std::io::Write;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("Écriture {} : {err}", tmp_path.display()));
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("Remplacement {} : {err}", path.display()));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn dbus_escape_path_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() {
            out.push(b as char);
        } else {
            out.push('_');
            out.push_str(&format!("{b:02x}"));
        }
    }
    out
}

fn parse_ubuntu_touch_app_id(app_id: &str) -> Option<(String, String)> {
    let mut parts = app_id.trim().split('_');
    let pkg = parts.next()?.trim();
    let hook = parts.next()?.trim();
    if pkg.is_empty() || hook.is_empty() {
        return None;
    }
    Some((pkg.to_string(), hook.to_string()))
}

fn sanitize_notif_text(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_control() && c != '\n' && c != '\r' && c != '\t' {
                ' '
            } else {
                c
            }
        })
        .collect()
}

fn seen_mails_path() -> PathBuf {
    config_path().with_file_name("seen_mails.json")
}

fn ui_prefs_path() -> PathBuf {
    config_path().with_file_name("ui_prefs.json")
}

fn load_lang_pref_from(path: &Path) -> LangPref {
    let Ok(raw) = fs::read_to_string(path) else {
        return LangPref::Auto;
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return LangPref::Auto;
    };
    v.get("language")
        .and_then(|x| x.as_str())
        .map(LangPref::from_code)
        .unwrap_or(LangPref::Auto)
}

fn save_lang_pref_to(path: &Path, pref: LangPref) -> Result<(), String> {
    let body = serde_json::json!({ "language": pref.as_code() }).to_string();
    write_private_atomic(path, &body, true)
}

fn load_seen_mails_from(path: &Path) -> (HashSet<String>, HashSet<String>) {
    let mut seen_accounts = HashSet::new();
    let mut known_mail_keys = HashSet::new();
    let Ok(raw) = fs::read_to_string(path) else {
        return (seen_accounts, known_mail_keys);
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
        eprintln!("[SEEN_MAILS][ERREUR] JSON invalide dans {}", path.display());
        return (seen_accounts, known_mail_keys);
    };
    if let Some(arr) = v.get("seen_accounts").and_then(|x| x.as_array()) {
        for s in arr.iter().filter_map(|x| x.as_str()) {
            let norm = s.trim().to_ascii_lowercase();
            if !norm.is_empty() {
                seen_accounts.insert(norm);
            }
        }
    }
    if let Some(arr) = v.get("known_mail_keys").and_then(|x| x.as_array()) {
        for s in arr.iter().filter_map(|x| x.as_str()) {
            let norm = s.trim();
            if !norm.is_empty() {
                known_mail_keys.insert(norm.to_string());
            }
        }
    }
    (seen_accounts, known_mail_keys)
}

fn save_seen_mails_to(
    path: &Path,
    seen_accounts: &HashSet<String>,
    known_mail_keys: &HashSet<String>,
) -> Result<(), String> {
    let mut seen_vec: Vec<&str> = seen_accounts.iter().map(String::as_str).collect();
    seen_vec.sort_unstable();
    let mut keys_vec: Vec<&str> = known_mail_keys.iter().map(String::as_str).collect();
    keys_vec.sort_unstable();
    let content = serde_json::json!({
        "seen_accounts": seen_vec,
        "known_mail_keys": keys_vec,
    })
    .to_string();
    write_private_atomic(path, &content, true)
}

fn remove_deleted_mail_entries(
    inbox: &mut Vec<Arc<StoredEmail>>,
    mail_account_map: &mut HashMap<usize, String>,
    uid: u32,
    account_email: &str,
    fallback_account: Option<&str>,
) -> usize {
    let old_inbox = std::mem::take(inbox);
    let old_map = std::mem::take(mail_account_map);
    let mut removed = 0usize;

    for (old_idx, mail) in old_inbox.into_iter().enumerate() {
        let owner = old_map
            .get(&old_idx)
            .map(String::as_str)
            .or(fallback_account);
        let is_target = mail.uid == Some(uid)
            && owner.is_some_and(|o| o.eq_ignore_ascii_case(account_email));
        if is_target {
            removed += 1;
        } else {
            let new_idx = inbox.len();
            if let Some(o) = owner {
                mail_account_map.insert(new_idx, o.to_string());
            }
            inbox.push(mail);
        }
    }
    removed
}

fn send_postal_notification_dbus(title: &str, detail: &str) -> bool {
    let Ok(app_id_env) = std::env::var("APP_ID") else {
        eprintln!("[NOTIF][POSTAL] APP_ID absent de l'environnement");
        return false;
    };
    let Some((pkg, hook)) = parse_ubuntu_touch_app_id(&app_id_env) else {
        eprintln!("[NOTIF][ERREUR] APP_ID invalide pour Postal : {app_id_env:?}");
        return false;
    };

    // Sans version d'abord (format documenté et prouvé sur les appareils UT).
    let app_ids = [
        format!("{pkg}_{hook}"),
        app_id_env.clone(),
    ];
    let escaped_pkg = dbus_escape_path_segment(&pkg);
    let action = format!("appid://{pkg}/{hook}/current-user-version");
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // Payload minimal + champs validés par lomiri-push-service / docs UBports.
    let payload = serde_json::json!({
        "message": "new-mail",
        "notification": {
            "tag": format!("mail-{ts}"),
            "card": {
                "summary": sanitize_notif_text(title),
                "body": sanitize_notif_text(detail),
                "popup": true,
                "persist": true,
                "timestamp": ts,
                "actions": [action],
            },
            "sound": true,
            "vibrate": true,
        }
    })
    .to_string();

    eprintln!(
        "[NOTIF][POSTAL] payload={} (si l'app est au 1er plan, Lomiri ignore popup/persist)",
        payload
    );

    if let Ok(conn) = zbus::blocking::Connection::session() {
        for (dest, prefix) in [
            ("com.lomiri.Postal", "/com/lomiri/Postal"),
            ("com.ubuntu.Postal", "/com/ubuntu/Postal"),
        ] {
            let path = format!("{prefix}/{escaped_pkg}");
            for app_id in &app_ids {
                eprintln!(
                    "[NOTIF][POSTAL] appel dest={dest} path={path} app_id={app_id:?}"
                );
                match conn.call_method(
                    Some(dest),
                    path.as_str(),
                    Some(dest),
                    "Post",
                    &(app_id.as_str(), payload.as_str()),
                ) {
                    Ok(_) => {
                        eprintln!("[NOTIF] {dest} ok (D-Bus direct, app_id={app_id})");
                        return true;
                    }
                    Err(err) => {
                        eprintln!("[NOTIF][ERREUR] {dest} D-Bus ({app_id}): {err}");
                    }
                }
            }
        }
    } else {
        eprintln!("[NOTIF][ERREUR] connexion D-Bus session impossible");
    }

    for dest in ["com.lomiri.Postal", "com.ubuntu.Postal"] {
        let path = if dest.starts_with("com.lomiri") {
            format!("/com/lomiri/Postal/{escaped_pkg}")
        } else {
            format!("/com/ubuntu/Postal/{escaped_pkg}")
        };
        for app_id in &app_ids {
            let method = format!("{dest}.Post");
            eprintln!(
                "[NOTIF][POSTAL] gdbus dest={dest} path={path} app_id={app_id:?}"
            );
            let out = std::process::Command::new("gdbus")
                .args([
                    "call",
                    "--session",
                    "--dest",
                    dest,
                    "--object-path",
                    &path,
                    "--method",
                    &method,
                    app_id,
                    &payload,
                ])
                .output();
            match out {
                Ok(o) if o.status.success() => {
                    eprintln!(
                        "[NOTIF] {dest} ok (gdbus) stdout={}",
                        String::from_utf8_lossy(&o.stdout).trim()
                    );
                    return true;
                }
                Ok(o) => {
                    eprintln!(
                        "[NOTIF][ERREUR] gdbus {dest}: status={} stderr={} stdout={}",
                        o.status,
                        String::from_utf8_lossy(&o.stderr).trim(),
                        String::from_utf8_lossy(&o.stdout).trim()
                    );
                }
                Err(err) => {
                    eprintln!("[NOTIF][ERREUR] gdbus non lancé : {err}");
                }
            }
        }
    }
    false
}


fn card() -> Frame {
    Frame::new()
        .fill(pal::SURFACE)
        .stroke(Stroke::new(1.0, pal::HAIRLINE))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::same(14))
}

fn sender_domain(email: &str) -> Option<String> {
    let email = email.trim().to_ascii_lowercase();
    let domain = email.split('@').nth(1)?.trim();
    if domain.is_empty() || domain == "localhost" || !domain.contains('.') {
        return None;
    }
    // strip common tracking / mail prefixes for better favicon hits
    let domain = domain
        .strip_prefix("mail.")
        .or_else(|| domain.strip_prefix("email."))
        .or_else(|| domain.strip_prefix("e."))
        .or_else(|| domain.strip_prefix("newsletter."))
        .or_else(|| domain.strip_prefix("news."))
        .or_else(|| domain.strip_prefix("info."))
        .or_else(|| domain.strip_prefix("smtp."))
        .unwrap_or(domain);
    Some(domain.to_string())
}

fn email_from_header(from: &str) -> Option<String> {
    let from = from.trim();
    if let Some(start) = from.find('<') {
        let inner = from[start + 1..].trim_end_matches('>').trim();
        if inner.contains('@') {
            return Some(inner.to_string());
        }
    }
    if from.contains('@') && !from.contains(' ') {
        return Some(from.to_string());
    }
    None
}

/// Domaine à utiliser pour le logo (from_email, sinon header From, sinon nom d'affichage).
fn logo_domain_for(from_email: &str, from_header: &str) -> Option<String> {
    if let Some(d) = sender_domain(from_email) {
        // Domaines d'ESP / tracking → préférer le nom de marque si possible
        if is_esp_or_tracking_domain(&d) {
            if let Some(brand) = brand_domain_from_display(from_header) {
                return Some(brand);
            }
        }
        return Some(d);
    }
    if let Some(d) = email_from_header(from_header)
        .as_ref()
        .and_then(|e| sender_domain(e))
    {
        if is_esp_or_tracking_domain(&d) {
            if let Some(brand) = brand_domain_from_display(from_header) {
                return Some(brand);
            }
        }
        return Some(d);
    }
    brand_domain_from_display(from_header)
}

fn is_esp_or_tracking_domain(domain: &str) -> bool {
    const ESP: &[&str] = &[
        "sendgrid.net",
        "sendgrid.com",
        "mailchimp.com",
        "mandrillapp.com",
        "amazonaws.com",
        "amazonses.com",
        "mailgun.org",
        "mailgun.com",
        "postmarkapp.com",
        "sparkpostmail.com",
        "exacttarget.com",
        "salesforce.com",
        "constantcontact.com",
        "cmail19.com",
        "cmail20.com",
        "createsend.com",
        "rsgsv.net",
        "mcsv.net",
        "gmx.net",
        "gmx.com",
        "laposte.net",
        "gmail.com",
        "googlemail.com",
        "outlook.com",
        "hotmail.com",
        "yahoo.com",
        "yahoo.fr",
        "orange.fr",
        "free.fr",
        "sfr.fr",
    ];
    let d = domain.to_ascii_lowercase();
    ESP.iter().any(|e| d == *e || d.ends_with(&format!(".{e}")))
}

/// "Shopmium <...>" ou "Shopmium" → Some("shopmium.com")
fn brand_domain_from_display(from_header: &str) -> Option<String> {
    let name = from_header
        .split('<')
        .next()
        .unwrap_or(from_header)
        .trim()
        .trim_matches('"')
        .trim();
    if name.is_empty() {
        return None;
    }
    // Un seul « mot » marque (lettres/chiffres), ex. Shopmium, Volotea, YouTube
    let cleaned: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase();
    if cleaned.len() < 3 || cleaned.len() > 30 {
        return None;
    }
    // Éviter les prénoms trop génériques mono-lettre déjà filtrés ; blacklist légère
    const SKIP: &[&str] = &["mail", "noreply", "no", "reply", "info", "contact", "admin"];
    if SKIP.contains(&cleaned.as_str()) {
        return None;
    }
    Some(format!("{cleaned}.com"))
}

/// URLs candidates pour le logo (première qui charge gagne).
fn sender_logo_urls(from_email: &str, from_header: &str) -> Vec<String> {
    let Some(domain) = logo_domain_for(from_email, from_header) else {
        return Vec::new();
    };
    vec![
        // DuckDuckGo : souvent de meilleurs icônes de site
        format!("https://icons.duckduckgo.com/ip3/{domain}.ico"),
        // Google favicons
        format!("https://www.google.com/s2/favicons?domain={domain}&sz=128"),
        // Clearbit logos (quand dispo)
        format!("https://logo.clearbit.com/{domain}"),
    ]
}

fn avatar(
    ui: &mut egui::Ui,
    name: &str,
    size: f32,
    logo: Option<&egui::TextureHandle>,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::click());
    if let Some(tex) = logo {
        // Cercle découpé : fond + image centrée
        ui.painter().circle_filled(
            rect.center(),
            size / 2.0,
            Color32::from_rgba_unmultiplied(255, 255, 255, 18),
        );
        let pad = size * 0.12;
        let img_rect = egui::Rect::from_center_size(
            rect.center(),
            egui::vec2(size - pad * 2.0, size - pad * 2.0),
        );
        ui.painter().image(
            tex.id(),
            img_rect,
            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
            Color32::WHITE,
        );
        return response;
    }
    let initial = name
        .chars()
        .find(|c| c.is_alphanumeric())
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "?".to_string());
    let hash = name
        .bytes()
        .fold(5381u32, |h, b| h.wrapping_mul(33) ^ u32::from(b));
    const PALETTE: [(u8, u8, u8); 7] = [
        (94, 129, 244),
        (52, 168, 132),
        (222, 129, 64),
        (171, 99, 214),
        (220, 90, 120),
        (60, 160, 200),
        (170, 160, 60),
    ];
    let (r, g, b) = PALETTE[(hash as usize) % PALETTE.len()];
    let lighten = |v: u8| ((u16::from(v) + 255) / 2) as u8;
    ui.painter().circle_filled(
        rect.center(),
        size / 2.0,
        Color32::from_rgba_unmultiplied(r, g, b, 44),
    );
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        initial,
        egui::FontId::proportional(size * 0.42),
        Color32::from_rgb(lighten(r), lighten(g), lighten(b)),
    );
    response
}

/// Avatar en mode sélection (coche).
fn avatar_checked(ui: &mut egui::Ui, size: f32) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::click());
    ui.painter().circle_filled(rect.center(), size / 2.0, pal::ACCENT);
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        "✓",
        egui::FontId::proportional(size * 0.48),
        Color32::WHITE,
    );
    response
}

fn decode_image_to_rgba(bytes: &[u8]) -> Result<([usize; 2], Vec<u8>), String> {
    let mut img = image::load_from_memory(bytes)
        .map_err(|e| format!("Décodage image impossible : {e}"))?;
    const MAX_SIDE: u32 = 4096;
    if img.width() > MAX_SIDE || img.height() > MAX_SIDE {
        img = img.thumbnail(MAX_SIDE, MAX_SIDE);
    }
    let resolution = [img.width() as usize, img.height() as usize];
    let rgba = img.to_rgba8();
    let pixels = rgba.as_flat_samples().as_slice().to_vec();
    Ok((resolution, pixels))
}

fn human_size(bytes: usize) -> String {
    const KB: f64 = 1024.0;
    let b = bytes as f64;
    if b < KB {
        format!("{bytes} o")
    } else if b < KB * KB {
        format!("{:.1} Ko", b / KB)
    } else {
        format!("{:.1} Mo", b / (KB * KB))
    }
}

fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let cleaned = cleaned.trim().trim_start_matches('.').trim().to_string();
    let cleaned: String = cleaned.chars().take(150).collect();
    if cleaned.is_empty() {
        "piece_jointe".to_string()
    } else {
        cleaned
    }
}

fn unique_path(dir: &Path, filename: &str) -> PathBuf {
    let first = dir.join(filename);
    if !first.exists() {
        return first;
    }
    let p = Path::new(filename);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("fichier");
    let ext = p.extension().and_then(|s| s.to_str());
    for i in 1..10_000 {
        let candidate = match ext {
            Some(e) => format!("{stem} ({i}).{e}"),
            None => format!("{stem} ({i})"),
        };
        let path = dir.join(candidate);
        if !path.exists() {
            return path;
        }
    }
    first
}

fn sender_name(from: &str) -> String {
    let from = from.trim();
    if let Some(pos) = from.find('<') {
        let name = from[..pos].trim().trim_matches('"').trim();
        if !name.is_empty() {
            return name.to_string();
        }
        let inner = from[pos + 1..].trim_end_matches('>').trim();
        if !inner.is_empty() {
            return inner.to_string();
        }
    }
    from.to_string()
}



fn attachment_dirs(is_image: bool) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = Vec::new();
    if let Some(d) = std::env::var_os("MAIL_RUST_SAVE_DIR") {
        v.push(PathBuf::from(d));
    }
    if let Some(d) = dirs::download_dir() {
        v.push(d);
    }
    if is_image {
        v.extend(dirs::picture_dir());
        v.extend(dirs::document_dir());
    } else {
        v.extend(dirs::document_dir());
        v.extend(dirs::picture_dir());
    }
    if let Ok(app_id) = std::env::var("APP_ID") {
        let package = app_id.split('_').next().unwrap_or("").trim().to_string();
        if !package.is_empty() {
            if let Some(base) = dirs::data_dir() {
                v.push(base.join(&package).join("Téléchargements"));
            }
        }
    }
    if let Some(base) = dirs::data_dir() {
        v.push(base.join("proton_rust").join("Téléchargements"));
    }
    if let Some(h) = dirs::home_dir() {
        v.push(h);
    }
    v.push(std::env::temp_dir());

    let mut unique: Vec<PathBuf> = Vec::new();
    for d in v {
        if !unique.contains(&d) {
            unique.push(d);
        }
    }
    unique
}

fn write_attachment_in(
    candidates: &[PathBuf],
    filename: &str,
    bytes: &[u8],
) -> Result<PathBuf, String> {
    let name = sanitize_filename(filename);
    let mut failures: Vec<String> = Vec::new();
    for dir in candidates {
        if let Err(e) = fs::create_dir_all(dir) {
            failures.push(format!("{} : {e}", dir.display()));
            continue;
        }
        let path = unique_path(dir, &name);
        match fs::write(&path, bytes) {
            Ok(()) => return Ok(path),
            Err(e) => failures.push(format!("{} : {e}", path.display())),
        }
    }
    Err(format!(
        "Impossible d'enregistrer « {name} ». Essais : {}",
        failures.join(" | ")
    ))
}

fn wants_fullscreen(lomiri: bool, forced: Option<&str>) -> bool {
    match forced.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("1" | "true" | "oui") => true,
        Some("0" | "false" | "non") => false,
        _ => lomiri,
    }
}

fn preview_of(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut prev_space = true;
    for c in text.chars() {
        if out.chars().count() >= max_chars {
            break;
        }
        if c.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(c);
            prev_space = false;
        }
    }
    out.trim().to_string()
}

fn blocks_text_len(blocks: &[Block]) -> usize {
    let mut len = 0usize;
    for block in blocks {
        match block {
            Block::Paragraph { spans, .. } => {
                for span in spans {
                    if let Span::Text { text, .. } = span {
                        len += text.chars().filter(|c| !c.is_whitespace()).count();
                    }
                }
            }
            Block::Columns(cols) => {
                for col in cols {
                    len += blocks_text_len(&col.blocks);
                }
            }
            Block::Rule => {}
        }
    }
    len
}

fn blocks_has_image(blocks: &[Block]) -> bool {
    for block in blocks {
        match block {
            Block::Paragraph { spans, .. } => {
                if spans.iter().any(|s| matches!(s, Span::Image { .. })) {
                    return true;
                }
            }
            Block::Columns(cols) => {
                if cols.iter().any(|c| blocks_has_image(&c.blocks)) {
                    return true;
                }
            }
            Block::Rule => {}
        }
    }
    false
}

fn is_single_link_paragraph(spans: &[Span]) -> bool {
    let mut link_seen: Option<&str> = None;
    let mut has_text = false;
    for span in spans {
        if let Span::Text { text, link, .. } = span {
            if text.trim().is_empty() {
                continue;
            }
            has_text = true;
            match link.as_deref() {
                Some(url) => match link_seen {
                    None => link_seen = Some(url),
                    Some(prev) if prev == url => {}
                    Some(_) => return false,
                },
                None => return false,
            }
        }
    }
    has_text && link_seen.is_some()
}

fn card_link_paragraph_count(blocks: &[Block]) -> Option<usize> {
    let mut count = 0usize;
    for block in blocks {
        match block {
            Block::Paragraph { spans, bullet, .. } => {
                if *bullet {
                    return None;
                }
                let has_text = spans
                    .iter()
                    .any(|s| matches!(s, Span::Text { text, .. } if !text.trim().is_empty()));
                if !has_text {
                    continue;
                }
                if !is_single_link_paragraph(spans) {
                    return None;
                }
                count += 1;
            }
            Block::Columns(inner) if inner.len() == 1 => {
                count += card_link_paragraph_count(&inner[0].blocks)?;
            }
            Block::Columns(_) | Block::Rule => return None,
        }
    }
    Some(count)
}

fn should_stack_columns(
    n: usize,
    usable: f32,
    col_text_lens: &[usize],
    col_has_imgs: &[bool],
) -> bool {
    if n <= 1 {
        return false;
    }
    let avg_w = usable / (n as f32);
    if avg_w < 56.0 {
        return true;
    }
    let all_image_only = col_text_lens
        .iter()
        .zip(col_has_imgs.iter())
        .all(|(&len, &has_img)| len == 0 && has_img);
    if all_image_only {
        return false;
    }
    let max_text = col_text_lens.iter().copied().max().unwrap_or(0);
    let total_text: usize = col_text_lens.iter().sum();
    if (max_text >= 20 || total_text >= 35) && avg_w < 220.0 {
        return true;
    }
    if n == 2 && col_text_lens.len() == 2 && col_has_imgs.len() == 2 && avg_w < 220.0 {
        let one_img_only = (col_text_lens[0] == 0 && col_has_imgs[0] && col_text_lens[1] > 0)
            || (col_text_lens[1] == 0 && col_has_imgs[1] && col_text_lens[0] > 0);
        if one_img_only {
            return true;
        }
    }
    false
}

fn is_plain_card_link(total_text: &str, heading: u8, any_bold: bool) -> bool {
    let trimmed = total_text.trim();
    let lower = trimmed.to_lowercase();
    let is_raw_url = lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("www.")
        || lower.starts_with("mailto:");
    let is_action = lower.contains("désinscri")
        || lower.contains("désabonn")
        || lower.contains("unsubscribe")
        || lower.contains("cliquez ici")
        || lower.contains("click here");
    !is_raw_url && !is_action && (heading > 0 || any_bold || trimmed.chars().count() >= 25)
}

fn truncate_chars(s: &str, max_chars: usize) -> (&str, bool) {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => (&s[..idx], true),
        None => (s, false),
    }
}

struct ImageViewState {
    name: String,
    texture: egui::TextureHandle,
    bytes: Option<Arc<Vec<u8>>>,
    mime_type: String,
    zoom: f32,
}

struct PdfJobResult {
    generation: u64,
    page: usize,
    pixel_width: u32,
    result: Result<pdfview::RenderedPage, String>,
}

struct PdfViewState {
    name: String,
    bytes: Arc<Vec<u8>>,
    sizes: Vec<(f32, f32)>,
    truncated: bool,
    textures: Vec<Option<(egui::TextureHandle, u32)>>,
    pending: Vec<Option<u32>>,
    errors: Vec<Option<String>>,
    zoom: f32,
    generation: u64,
}

#[derive(Default, Clone)]
struct ComposeDraft {
    to: String,
    subject: String,
    body: String,
    in_reply_to: Option<String>,
    references: Option<String>,
    attachments: Vec<OutgoingAttachment>,
}

struct DeleteMsg {
    uid: u32,
    account: String,
    result: Result<DeleteOutcome, String>,
}

struct BulkDeleteMsg {
    results: Vec<(u32, String, Result<DeleteOutcome, String>)>,
}

#[derive(Clone, Copy)]
enum Icon {
    Back,
    Trash,
    Reply,
    Compose,
    More,
}

fn icon_button(ui: &mut egui::Ui, icon: Icon, enabled: bool) -> egui::Response {
    let size = egui::vec2(44.0, 44.0);
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(size, sense);

    if ui.is_rect_visible(rect) {
        let c = rect.center();
        let painter = ui.painter();

        if enabled && resp.is_pointer_button_down_on() {
            painter.circle_filled(c, 20.0, Color32::from_white_alpha(30));
        } else if enabled && resp.hovered() {
            painter.circle_filled(c, 20.0, Color32::from_white_alpha(14));
        }

        let color = if !enabled {
            Color32::from_rgb(72, 78, 94)
        } else if matches!(icon, Icon::Trash) {
            pal::DANGER
        } else {
            Color32::from_rgb(206, 212, 226)
        };
        let stroke = Stroke::new(1.7, color);
        let thin = Stroke::new(1.4, color);
        let pt = |x: f32, y: f32| egui::pos2(c.x + x, c.y + y);

        match icon {
            Icon::Back => {
                painter.line_segment([pt(-8.0, 0.0), pt(9.0, 0.0)], stroke);
                painter.add(egui::Shape::line(
                    vec![pt(-2.0, -6.5), pt(-8.5, 0.0), pt(-2.0, 6.5)],
                    stroke,
                ));
            }
            Icon::Trash => {
                painter.line_segment([pt(-9.0, -5.5), pt(9.0, -5.5)], stroke);
                painter.add(egui::Shape::line(
                    vec![
                        pt(-3.6, -5.5),
                        pt(-3.6, -8.0),
                        pt(-2.6, -9.2),
                        pt(2.6, -9.2),
                        pt(3.6, -8.0),
                        pt(3.6, -5.5),
                    ],
                    stroke,
                ));
                painter.add(egui::Shape::line(
                    vec![
                        pt(-6.6, -2.6),
                        pt(-5.9, 7.6),
                        pt(-5.2, 9.2),
                        pt(-3.8, 9.9),
                        pt(3.8, 9.9),
                        pt(5.2, 9.2),
                        pt(5.9, 7.6),
                        pt(6.6, -2.6),
                    ],
                    stroke,
                ));
                painter.line_segment([pt(-2.4, 0.2), pt(-2.4, 6.6)], thin);
                painter.line_segment([pt(2.4, 0.2), pt(2.4, 6.6)], thin);
            }
            Icon::Reply => {
                painter.add(egui::Shape::line(
                    vec![pt(-2.5, -7.0), pt(-9.5, -0.5), pt(-2.5, 6.0)],
                    stroke,
                ));
                let mut shaft = vec![pt(-9.0, -0.5), pt(1.0, -0.5)];
                let (s0, c0, e0) = ((1.0f32, -0.5f32), (9.5f32, -0.5f32), (9.5f32, 8.5f32));
                for i in 1..=8 {
                    let t = i as f32 / 8.0;
                    let u = 1.0 - t;
                    shaft.push(pt(
                        u * u * s0.0 + 2.0 * u * t * c0.0 + t * t * e0.0,
                        u * u * s0.1 + 2.0 * u * t * c0.1 + t * t * e0.1,
                    ));
                }
                painter.add(egui::Shape::line(shaft, stroke));
            }
            Icon::Compose => {
                painter.add(egui::Shape::line(
                    vec![
                        pt(-1.5, -8.5),
                        pt(-7.0, -8.5),
                        pt(-9.0, -6.5),
                        pt(-9.0, 7.0),
                        pt(-7.0, 9.0),
                        pt(6.5, 9.0),
                        pt(8.5, 7.0),
                        pt(8.5, 1.5),
                    ],
                    thin,
                ));
                painter.add(egui::Shape::closed_line(
                    vec![pt(-1.5, 3.5), pt(7.5, -5.5), pt(10.0, -3.0), pt(1.0, 6.0)],
                    stroke,
                ));
                painter.line_segment([pt(-1.5, 3.5), pt(-2.5, 6.8)], thin);
                painter.line_segment([pt(-2.5, 6.8), pt(1.0, 6.0)], thin);
            }
            Icon::More => {
                for dx in [-6.5f32, 0.0, 6.5] {
                    painter.circle_filled(pt(dx, 0.0), 1.9, color);
                }
            }
        }
    }
    resp
}

struct AttachmentEntry {
    att: MailAttachment,
    texture: Option<LoadedTexture>,
    preview_note: Option<String>,
    inline_used: bool,
}

#[derive(Default)]
struct OpenedMessage {
    attachments: Vec<AttachmentEntry>,
    blocks: Vec<Block>,
    cid_index: HashMap<String, usize>,
    data_textures: HashMap<String, LoadedTexture>,
    remote_urls: Vec<String>,
}

fn load_texture_from_bytes(
    ctx: &egui::Context,
    name: String,
    label: &str,
    mime: &str,
    bytes: &[u8],
) -> Result<LoadedTexture, String> {
    let (res, rgba) = decode_image_to_rgba(bytes)?;
    let color_img = egui::ColorImage::from_rgba_unmultiplied(res, &rgba);
    let handle = ctx.load_texture(name, color_img, egui::TextureOptions::LINEAR);
    Ok(LoadedTexture {
        label: label.to_string(),
        info: format!("{mime} · {}x{} px", res[0], res[1]),
        handle,
    })
}

impl OpenedMessage {
    fn build(ctx: &egui::Context, prefix: &str, raw: &[u8], lang: Lang) -> Self {
        let content = extract_message_content(raw);
        let blocks = message_blocks(raw);

        let srcs: Vec<String> = collect_image_srcs(&blocks);
        let referenced: HashSet<String> = srcs.iter().map(|s| s.to_ascii_lowercase()).collect();

        let mut attachments = Vec::new();
        let mut cid_index = HashMap::new();
        for (idx, att) in content.attachments.into_iter().enumerate() {
            let (texture, preview_note) = if att.mime_type.starts_with("image/") {
                match load_texture_from_bytes(
                    ctx,
                    format!("{prefix}_att_{idx}"),
                    &att.filename,
                    &att.mime_type,
                    &att.bytes,
                ) {
                    Ok(t) => (Some(t), None),
                    Err(err) => (
                        None,
                        Some(match lang {
                            Lang::Fr => format!("Aperçu indisponible ({err})"),
                            Lang::En => format!("Preview unavailable ({err})"),
                        }),
                    ),
                }
            } else {
                (None, None)
            };

            let mut inline_used = false;
            if let Some(cid) = &att.content_id {
                let key = format!("cid:{}", cid.to_ascii_lowercase());
                if referenced.contains(&key) {
                    inline_used = true;
                }
                cid_index.insert(key, idx);
            }
            attachments.push(AttachmentEntry {
                att,
                texture,
                preview_note,
                inline_used,
            });
        }

        let mut data_textures = HashMap::new();
        let mut remote_urls: Vec<String> = Vec::new();
        for (i, src) in srcs.iter().enumerate() {
            let lower = src.to_ascii_lowercase();
            if lower.starts_with("data:image/") {
                if data_textures.contains_key(src) {
                    continue;
                }
                if let Some(bytes) = decode_data_uri_image(src) {
                    if let Ok(t) = load_texture_from_bytes(
                        ctx,
                        format!("{prefix}_data_{i}"),
                        tr(lang, "image intégrée", "embedded image"),
                        "image",
                        &bytes,
                    ) {
                        data_textures.insert(src.clone(), t);
                    }
                }
            } else if (lower.starts_with("http://") || lower.starts_with("https://"))
                && remote_urls.len() < 40
                && !remote_urls.contains(src)
            {
                remote_urls.push(src.clone());
            }
        }

        Self {
            attachments,
            blocks,
            cid_index,
            data_textures,
            remote_urls,
        }
    }
}

struct MailInspectorApp {
    page: Page,
    inbox: Vec<Arc<StoredEmail>>,
    inbox_account: Option<String>,
    all_accounts_mode: bool,
    mail_account_map: HashMap<usize, String>,
    selected_mail: usize,
    /// Mode multi-sélection (appui long sur l'avatar).
    multi_select: bool,
    /// Indices de la liste inbox actuellement cochés.
    selected_indices: HashSet<usize>,
    /// Suivi d'un appui maintenu sur une ligne (idx, instant, position départ).
    avatar_hold: Option<(usize, Instant, egui::Pos2)>,
    /// Empêche le relâchement d'un appui long d'ouvrir ou de décocher immédiatement la ligne.
    avatar_hold_consumed: bool,
    confirm_delete: bool,
    confirm_bulk_delete: bool,
    is_deleting: bool,
    delete_rx: Option<Receiver<DeleteMsg>>,
    bulk_delete_rx: Option<Receiver<BulkDeleteMsg>>,
    compose: ComposeDraft,
    compose_return: Page,
    pdf: Option<PdfViewState>,
    pdf_return: Page,
    image_view: Option<ImageViewState>,
    image_return: Page,
    pdf_generation: u64,
    pdf_tx: Sender<PdfJobResult>,
    pdf_rx: Receiver<PdfJobResult>,
    status_shown: String,
    status_changed: Instant,
    status_expires_at: Option<Instant>,
    url_open_tx: Sender<Result<String, String>>,
    url_open_rx: Receiver<Result<String, String>>,
    link_hold: Option<(egui::Id, Instant, egui::Pos2)>,
    link_hold_consumed: bool,
    compose_is_reply: bool,
    attach_path_input: String,
    compose_error: Option<String>,
    is_sending: bool,
    send_rx: Option<Receiver<Result<(), String>>>,
    show_raw_in_inbox: bool,
    sync_rx: Option<Receiver<(u64, SyncEvent)>>,
    sync_generation: u64,
    is_syncing: bool,
    last_sync_error: Option<String>,
    last_sync_warning: Option<String>,

    inbox_images_dirty: bool,
    inbox_view: OpenedMessage,

    inspector_raw_bytes: Vec<u8>,
    inspector_images_dirty: bool,
    inspector_view: OpenedMessage,

    lang_pref: LangPref,
    lang: Lang,
    auto_load_remote_images: bool,
    ui_scale_user: f32,
    poll_interval_secs: u64,
    last_auto_check: Instant,
    known_mail_keys: HashSet<String>,
    seen_accounts: HashSet<String>,
    bg_check_rx: Option<Receiver<BgCheckMsg>>,
    is_bg_checking: bool,
    auto_zoom: f32,
    vk_mode: VkMode,
    vk_layer: vkeyboard::Layer,
    vk_visible: bool,
    vk_target: Option<egui::Id>,
    vk_pending: Vec<egui::Event>,
    vk_focus_hold: u8,
    vk_hide_countdown: u8,
    vk_rect: egui::Rect,
    touch_seen: bool,
    remote_tx: Sender<RemoteImgMsg>,
    remote_rx: Receiver<RemoteImgMsg>,
    remote_textures: HashMap<String, LoadedTexture>,
    pending_remote_urls: Vec<String>,
    loading_remote_urls: HashSet<String>,
    failed_remote_urls: HashMap<String, String>,

    ptr_pull_distance: f32,
    ptr_armed: bool,
    ptr_dragging: bool,
    inbox_scroll: MomentumScroll,
    message_scroll: MomentumScroll,

    raw_input: String,
    parsed: ParsedEmail,
    accounts: Vec<AccountConfig>,
    selected_account: usize,
    draft: AccountConfig,
    show_password: bool,
    status: String,
    is_error: bool,
}

impl Default for MailInspectorApp {
    fn default() -> Self {
        let sample = "From: Alice <alice@example.com>\r\n\
To: Bob <bob@example.com>\r\n\
Date: Wed, 16 Dec 2026 22:00:00 +0100\r\n\
Subject: =?UTF-8?B?VGVzdCDwn5iE?= =?UTF-8?Q?caf=C3=A9_ok?=\r\n\r\n\
Bonjour Bob,\nTest d'interface graphique en Rust sur Linux.\n"
            .to_string();

        let sample_bytes = sample.as_bytes().to_vec();
        let parsed = inspect_email(&sample_bytes);

        let _ = fs::remove_dir_all(std::env::temp_dir().join("proton_rust_view"));

        let lang_pref = load_lang_pref_from(&ui_prefs_path());
        let lang = lang_pref.resolve();
        let mut accounts: Vec<AccountConfig> = Vec::new();
        let mut selected_account = 0usize;
        let mut auto_load_remote_images = true;
        let mut ui_scale_user = 1.0f32;
        let mut poll_interval_secs = 300u64;
        let poll_cfg_path = config_path().with_file_name("auto_check.json");
        if let Ok(raw_cfg) = fs::read_to_string(&poll_cfg_path) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw_cfg) {
                if let Some(secs) = v.get("poll_interval_secs").and_then(|x| x.as_u64()) {
                    poll_interval_secs = secs;
                }
            }
        }
        let mut status = tr(
            lang,
            "Ajoute un compte dans l'onglet Comptes",
            "Add an account in the Accounts tab",
        )
        .to_string();
        let mut is_error = false;

        match load_config() {
            Ok(Some(saved)) => {
                auto_load_remote_images = saved.auto_load_remote_images;
                if saved.ui_scale.is_finite() && saved.ui_scale > 0.0 {
                    ui_scale_user = saved.ui_scale.clamp(0.5, 3.0);
                }
                let before = saved.accounts.len();
                accounts = saved
                    .accounts
                    .into_iter()
                    .filter(|a| !is_proton_entry(a))
                    .collect();
                let removed = before - accounts.len();

                if let Some(sel_email) = saved.selected_email {
                    if let Some(idx) = accounts
                        .iter()
                        .position(|a| a.email.eq_ignore_ascii_case(&sel_email))
                    {
                        selected_account = idx;
                    }
                }

                if removed > 0 {
                    let cleaned = SavedConfig {
                        selected_email: accounts.get(selected_account).map(|a| a.email.clone()),
                        auto_load_remote_images,
                        ui_scale: ui_scale_user,
                        accounts: accounts.clone(),
                    };
                    let _ = save_config(&cleaned);
                    eprintln!("[CONFIG] {removed} compte(s) Proton supprimé(s) de accounts.json.");
                }

                if accounts.is_empty() {
                    status = if removed > 0 {
                        tr(
                            lang,
                            "Compte Proton retiré — configure Gmail, GMX ou LaPoste.net",
                            "Proton account removed — set up Gmail, GMX or LaPoste.net",
                        )
                        .to_string()
                    } else {
                        tr(
                            lang,
                            "Ajoute un compte dans l'onglet Comptes",
                            "Add an account in the Accounts tab",
                        )
                        .to_string()
                    };
                } else {
                    status = i18n::accounts_loaded(lang, accounts.len());
                }
            }
            Ok(None) => {}
            Err(err) => {
                eprintln!("[CONFIG][ERREUR] {err}");
                status = err;
                is_error = true;
            }
        }

        let draft = accounts
            .get(selected_account)
            .cloned()
            .unwrap_or_else(|| AccountConfig::from_preset(ProviderPreset::Gmail));

        let (remote_tx, remote_rx) = mpsc::channel();
        let (pdf_tx, pdf_rx) = mpsc::channel::<PdfJobResult>();
        let (url_open_tx, url_open_rx) = mpsc::channel::<Result<String, String>>();
        let (seen_accounts, known_mail_keys) = load_seen_mails_from(&seen_mails_path());
        let accounts_empty = accounts.is_empty();

        Self {
            page: if accounts_empty {
                Page::Accounts
            } else {
                Page::Inbox
            },
            inbox: Vec::new(),
            inbox_account: None,
            all_accounts_mode: false,
            mail_account_map: HashMap::new(),
            multi_select: false,
            selected_indices: HashSet::new(),
            avatar_hold: None,
            avatar_hold_consumed: false,
            confirm_delete: false,
            confirm_bulk_delete: false,
            is_deleting: false,
            delete_rx: None,
            bulk_delete_rx: None,
            compose: ComposeDraft::default(),
            compose_return: Page::Inbox,
            pdf: None,
            pdf_return: Page::Message,
            image_view: None,
            image_return: Page::Message,
            pdf_generation: 0,
            pdf_tx,
            pdf_rx,
            status_shown: String::new(),
            status_changed: Instant::now(),
            status_expires_at: None,
            url_open_tx,
            url_open_rx,
            link_hold: None,
            link_hold_consumed: false,
            compose_is_reply: false,
            attach_path_input: String::new(),
            compose_error: None,
            is_sending: false,
            send_rx: None,
            selected_mail: 0,
            show_raw_in_inbox: false,
            sync_rx: None,
            sync_generation: 0,
            is_syncing: false,
            last_sync_error: None,
            last_sync_warning: None,
            inbox_images_dirty: true,
            inbox_view: OpenedMessage::default(),
            inspector_raw_bytes: sample_bytes,
            inspector_images_dirty: true,
            inspector_view: OpenedMessage::default(),
            lang_pref,
            lang,
            auto_load_remote_images,
            ui_scale_user,
            poll_interval_secs,
            last_auto_check: Instant::now(),
            known_mail_keys,
            seen_accounts,
            bg_check_rx: None,
            is_bg_checking: false,
            auto_zoom: 1.0,
            vk_mode: default_vk_mode(
                std::env::var("XDG_CURRENT_DESKTOP")
                    .ok()
                    .or_else(|| std::env::var("XDG_SESSION_DESKTOP").ok())
                    .as_deref(),
            ),
            vk_layer: vkeyboard::Layer::Lower,
            vk_visible: false,
            vk_target: None,
            vk_pending: Vec::new(),
            vk_focus_hold: 0,
            vk_hide_countdown: 0,
            vk_rect: egui::Rect::NOTHING,
            touch_seen: false,
            remote_tx,
            remote_rx,
            remote_textures: HashMap::new(),
            pending_remote_urls: Vec::new(),
            loading_remote_urls: HashSet::new(),
            failed_remote_urls: HashMap::new(),
            ptr_pull_distance: 0.0,
            ptr_armed: false,
            ptr_dragging: false,
            inbox_scroll: MomentumScroll::default(),
            message_scroll: MomentumScroll::default(),
            raw_input: sample,
            parsed,
            accounts,
            selected_account,
            draft,
            show_password: false,
            status,
            is_error,
        }
    }
}

impl MailInspectorApp {
    fn update_zoom(&mut self, ctx: &egui::Context) {
        let native = ctx
            .input(|i| i.viewport().native_pixels_per_point)
            .unwrap_or_else(|| ctx.pixels_per_point());
        let size = ctx.content_rect().size();
        let ppp = ctx.pixels_per_point();
        let (pw, ph) = (size.x * ppp, size.y * ppp);
        let lomiri = std::env::var_os("GRID_UNIT_PX").is_some();

        let mut auto = auto_zoom_for(pw, ph, native, lomiri);
        if let Some(z) = std::env::var("MAIL_RUST_ZOOM")
            .ok()
            .and_then(|v| v.parse::<f32>().ok())
            .filter(|z| z.is_finite() && *z > 0.2 && *z < 8.0)
        {
            auto = z;
        }
        if (auto - self.auto_zoom).abs() > 0.01 {
            self.auto_zoom = auto;
        }
        let target = (self.auto_zoom * self.ui_scale_user).clamp(0.5, 6.0);
        if (ctx.zoom_factor() - target).abs() > 0.001 {
            ctx.set_zoom_factor(target);
        }
    }

    fn vk_enabled(&self) -> bool {
        match self.vk_mode {
            VkMode::Always => true,
            VkMode::Never => false,
            VkMode::Auto => self.touch_seen || self.auto_zoom > 1.01,
        }
    }

    fn vk_begin_frame(&mut self, ctx: &egui::Context) {
        if ctx.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Touch { .. }))) {
            self.touch_seen = true;
        }

        if !self.vk_pending.is_empty() {
            let events = std::mem::take(&mut self.vk_pending);
            ctx.input_mut(|i| i.events.extend(events));
        }
        if self.vk_focus_hold > 0 {
            if let Some(id) = self.vk_target {
                ctx.memory_mut(|m| m.request_focus(id));
            }
            self.vk_focus_hold -= 1;
            ctx.request_repaint();
        }

        if !self.vk_enabled() {
            self.vk_visible = false;
            return;
        }

        if ctx.egui_wants_keyboard_input() {
            self.vk_visible = true;
            self.vk_hide_countdown = 0;
            self.vk_target = ctx.memory(|m| m.focused());
        } else if self.vk_visible && self.vk_focus_hold == 0 {
            let pressed = ctx.input(|i| {
                if i.pointer.any_pressed() {
                    i.pointer.interact_pos()
                } else {
                    None
                }
            });
            if let Some(p) = pressed {
                if !self.vk_rect.contains(p) {
                    self.vk_hide_countdown = 4;
                }
            }
            if self.vk_hide_countdown > 0 {
                self.vk_hide_countdown -= 1;
                if self.vk_hide_countdown == 0 {
                    self.vk_visible = false;
                }
                ctx.request_repaint();
            }
        }
    }

    fn vk_handle(&mut self, ctx: &egui::Context, action: vkeyboard::KeyAction) {
        if action == vkeyboard::KeyAction::Hide {
            self.vk_visible = false;
            if let Some(id) = self.vk_target.take() {
                ctx.memory_mut(|m| m.surrender_focus(id));
            }
            return;
        }
                if action == vkeyboard::KeyAction::Paste {
            if let Some(id) = self.vk_target {
                ctx.memory_mut(|m| m.request_focus(id));
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaste);
            self.vk_focus_hold = 3;
            ctx.request_repaint();
            return;
        }


        self.vk_pending.extend(vkeyboard::events_for(&action));
        self.vk_layer = vkeyboard::next_layer(self.vk_layer, &action);
        self.vk_focus_hold = 3;
        ctx.request_repaint();
    }

    fn apply_theme(&self, ctx: &egui::Context) {
        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = pal::BG;
        visuals.window_fill = pal::SURFACE;
        visuals.window_stroke = Stroke::new(1.0, pal::HAIRLINE);
        visuals.extreme_bg_color = Color32::from_rgb(11, 13, 18);
        visuals.faint_bg_color = pal::SURFACE;
        visuals.override_text_color = None;

        let r = CornerRadius::same(8);
        visuals.widgets.noninteractive.bg_fill = pal::SURFACE;
        visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, pal::HAIRLINE);
        visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, pal::TEXT);

        visuals.widgets.inactive.bg_fill = pal::SURFACE_HI;
        visuals.widgets.inactive.weak_bg_fill = pal::SURFACE_HI;
        visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, pal::HAIRLINE);
        visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, pal::TEXT);
        visuals.widgets.inactive.corner_radius = r;

        visuals.widgets.hovered.bg_fill = Color32::from_rgb(40, 45, 59);
        visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(40, 45, 59);
        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, Color32::from_rgb(58, 64, 82));
        visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, pal::TEXT);
        visuals.widgets.hovered.corner_radius = r;

        visuals.widgets.active.bg_fill = pal::ACCENT_BG;
        visuals.widgets.active.weak_bg_fill = pal::ACCENT_BG;
        visuals.widgets.active.bg_stroke = Stroke::NONE;
        visuals.widgets.active.corner_radius = r;

        visuals.selection.bg_fill = Color32::from_rgba_unmultiplied(52, 96, 214, 110);
        visuals.selection.stroke = Stroke::new(1.0, pal::ACCENT);
        ctx.set_visuals(visuals);
        ctx.all_styles_mut(|style| {
            style.spacing.button_padding = egui::vec2(14.0, 8.0);
            style.spacing.interact_size.y = 36.0;
            style.spacing.item_spacing = egui::vec2(8.0, 6.0);
        });
    }

    fn persist_config(&mut self) -> bool {
        let selected_email = self.accounts.get(self.selected_account).map(|a| a.email.clone());
        let cfg = SavedConfig {
            selected_email,
            auto_load_remote_images: self.auto_load_remote_images,
            ui_scale: self.ui_scale_user,
            accounts: self.accounts.clone(),
        };
        match save_config(&cfg) {
            Ok(_) => true,
            Err(err) => {
                eprintln!("[CONFIG][ERREUR] {err}");
                self.status = err;
                self.is_error = true;
                false
            }
        }
    }

    fn export_accounts_config(&mut self) {
        let mut dialog = rfd::FileDialog::new()
            .set_file_name("utmail_comptes.json")
            .add_filter("JSON", &["json"]);
        if let Some(dir) = dirs::download_dir().or_else(dirs::document_dir) {
            dialog = dialog.set_directory(dir);
        }
        let Some(path) = dialog.save_file() else {
            return;
        };

        let cfg = SavedConfig {
            selected_email: self
                .accounts
                .get(self.selected_account)
                .map(|a| a.email.clone()),
            auto_load_remote_images: self.auto_load_remote_images,
            ui_scale: self.ui_scale_user,
            accounts: self.accounts.clone(),
        };
        match serde_json::to_string_pretty(&cfg) {
            Ok(json) => match write_private_atomic(&path, &json, false) {
                Ok(()) => {
                    self.status = i18n::config_exported(self.lang, &path.display().to_string());
                    self.is_error = false;
                }
                Err(err) => {
                    self.status = i18n::export_write_failed(self.lang, &err);
                    self.is_error = true;
                }
            },
            Err(err) => {
                self.status = i18n::json_serialize_failed(self.lang, &err.to_string());
                self.is_error = true;
            }
        }
    }

    fn import_accounts_config(&mut self) {
        let mut dialog = rfd::FileDialog::new().add_filter("JSON", &["json"]);
        if let Some(dir) = dirs::download_dir().or_else(dirs::document_dir) {
            dialog = dialog.set_directory(dir);
        }
        let Some(path) = dialog.pick_file() else {
            return;
        };

        let raw = match fs::read_to_string(&path) {
            Ok(s) => s,
            Err(err) => {
                self.status = i18n::read_failed(self.lang, &path.display().to_string(), &err.to_string());
                self.is_error = true;
                return;
            }
        };

        let imported: SavedConfig = match serde_json::from_str(&raw) {
            Ok(c) => c,
            Err(err) => {
                self.status = i18n::invalid_json(self.lang, &err.to_string());
                self.is_error = true;
                return;
            }
        };

        let filtered: Vec<AccountConfig> = imported
            .accounts
            .into_iter()
            .filter(|a| !is_proton_entry(a) && !a.email.trim().is_empty())
            .collect();

        if filtered.is_empty() {
            self.status = tr(
                self.lang,
                "Aucun compte valide trouvé dans le fichier importé.",
                "No valid account found in the imported file.",
            )
            .to_string();
            self.is_error = true;
            return;
        }

        for acc in filtered {
            if let Some(pos) = self
                .accounts
                .iter()
                .position(|existing| existing.email.eq_ignore_ascii_case(&acc.email))
            {
                self.accounts[pos] = acc;
            } else {
                self.accounts.push(acc);
            }
        }

        if let Some(sel) = imported.selected_email {
            if let Some(idx) = self
                .accounts
                .iter()
                .position(|a| a.email.eq_ignore_ascii_case(&sel))
            {
                self.selected_account = idx;
            }
        }
        self.selected_account = self
            .selected_account
            .min(self.accounts.len().saturating_sub(1));
        self.draft = self.accounts[self.selected_account].clone();
        self.auto_load_remote_images = imported.auto_load_remote_images;
        if imported.ui_scale.is_finite() && imported.ui_scale > 0.0 {
            self.ui_scale_user = imported.ui_scale.clamp(0.5, 3.0);
        }

        if self.persist_config() {
            self.status = i18n::accounts_imported(
                self.lang,
                self.accounts.len(),
                &path.display().to_string(),
            );
            self.is_error = false;
        }
    }

    fn save_poll_interval(&mut self) {
        let path = config_path().with_file_name("auto_check.json");
        let body = serde_json::json!({ "poll_interval_secs": self.poll_interval_secs });
        if let Err(err) = write_private_atomic(&path, &body.to_string(), true) {
            eprintln!("[AUTO_CHECK][ERREUR] {err}");
        }
    }

    fn set_lang_pref(&mut self, pref: LangPref) {
        self.lang_pref = pref;
        self.lang = pref.resolve();
        if let Err(err) = save_lang_pref_to(&ui_prefs_path(), pref) {
            eprintln!("[UI_PREFS][ERREUR] {err}");
        }
        self.set_timed_status(
            i18n::lang_changed(self.lang).to_string(),
            Duration::from_secs(3),
        );
    }

    fn save_seen_mails(&self) {
        let path = seen_mails_path();
        if let Err(err) = save_seen_mails_to(&path, &self.seen_accounts, &self.known_mail_keys) {
            eprintln!("[SEEN_MAILS][ERREUR] {err}");
        }
    }

    fn notify_new_mails(&mut self, subjects: &[String]) {
        if subjects.is_empty() {
            eprintln!("[NOTIF] ignorée : liste de sujets vide");
            return;
        }
        eprintln!(
            "[NOTIF] appel notify_new_mails avec {} sujet(s) : {:?}",
            subjects.len(),
            subjects
        );
        let title = i18n::new_mails_title(self.lang, subjects.len());
        let detail = if subjects.len() == 1 {
            subjects[0].clone()
        } else {
            subjects.join(" • ")
        };

        // Postal (topbar Lomiri) + Freedesktop (bulle) en parallèle.
        // Note : si UTmail est au *premier plan*, Lomiri ignore volontairement
        // les notifications Postal (« notification skipped because app is focused »).
        thread::spawn(move || {
            let postal_ok = send_postal_notification_dbus(&title, &detail);
            if !postal_ok {
                eprintln!("[NOTIF] Postal n'a pas abouti — tentative Freedesktop");
            }

            let Ok(conn) = zbus::blocking::Connection::session() else {
                eprintln!("[NOTIF][ERREUR] connexion D-Bus session impossible (freedesktop)");
                return;
            };
            let actions: Vec<&str> = Vec::new();
            let mut hints: std::collections::HashMap<&str, zbus::zvariant::Value<'_>> =
                std::collections::HashMap::new();
            // Urgence normale ; certaines builds Lomiri honorent mieux avec hints.
            hints.insert("urgency", zbus::zvariant::Value::U8(1));
            hints.insert("desktop-entry", zbus::zvariant::Value::Str("UTmail".into()));

            match conn.call_method(
                Some("org.freedesktop.Notifications"),
                "/org/freedesktop/Notifications",
                Some("org.freedesktop.Notifications"),
                "Notify",
                &(
                    "UTmail",
                    0u32,
                    "",
                    title.as_str(),
                    detail.as_str(),
                    actions,
                    hints,
                    8000i32,
                ),
            ) {
                Ok(_) => eprintln!("[NOTIF] freedesktop ok (D-Bus direct)"),
                Err(err) => eprintln!("[NOTIF][ERREUR] freedesktop D-Bus : {err}"),
            }
        });
    }

    fn queue_remote_image(&mut self, url: &str) {
        if self.remote_textures.contains_key(url)
            || self.loading_remote_urls.contains(url)
            || self.failed_remote_urls.contains_key(url)
            || self.pending_remote_urls.iter().any(|u| u == url)
        {
            return;
        }
        if self.pending_remote_urls.len() >= MAX_PENDING_REMOTE_URLS {
            return;
        }
        self.pending_remote_urls.push(url.to_string());
        self.pump_remote_image_queue();
    }

    fn pump_remote_image_queue(&mut self) {
        while self.loading_remote_urls.len() < MAX_CONCURRENT_REMOTE_IMAGES
            && !self.pending_remote_urls.is_empty()
        {
            let url_owned = self.pending_remote_urls.remove(0);
            if self.remote_textures.contains_key(&url_owned)
                || self.loading_remote_urls.contains(&url_owned)
                || self.failed_remote_urls.contains_key(&url_owned)
            {
                continue;
            }
            self.loading_remote_urls.insert(url_owned.clone());
            let tx = self.remote_tx.clone();
            let lang = self.lang;

            thread::spawn(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let bytes = proton_rust::download_remote_image(&url_owned)?;
                    decode_image_to_rgba(&bytes)
                }))
                .unwrap_or_else(|payload| {
                    Err(i18n::image_decode_panicked(
                        lang,
                        &panic_payload_message(payload),
                    ))
                });
                let _ = tx.send((url_owned, outcome));
            });
        }
    }

    fn poll_remote_images(&mut self, ctx: &egui::Context) {
        let mut received_any = false;
        while let Ok((url, result)) = self.remote_rx.try_recv() {
            received_any = true;
            self.loading_remote_urls.remove(&url);
            match result {
                Ok((res, rgba)) => {
                    let color_img = egui::ColorImage::from_rgba_unmultiplied(res, &rgba);
                    let handle = ctx.load_texture(
                        format!("remote_{url}"),
                        color_img,
                        egui::TextureOptions::LINEAR,
                    );
                    let label = url
                        .rsplit('/')
                        .next()
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| tr(self.lang, "Image distante", "Remote image"))
                        .to_string();
                    self.remote_textures.insert(
                        url.clone(),
                        LoadedTexture {
                            label,
                            info: i18n::image_info_remote(self.lang, res[0], res[1]),
                            handle,
                        },
                    );
                }
                Err(err) => {
                    eprintln!("[IMG][ERREUR] {url} -> {err}");
                    if self.failed_remote_urls.len() >= MAX_FAILED_REMOTE_URLS {
                        if let Some(oldest_key) = self.failed_remote_urls.keys().next().cloned() {
                            self.failed_remote_urls.remove(&oldest_key);
                        }
                    }
                    self.failed_remote_urls.insert(url, err);
                }
            }
        }
        self.pump_remote_image_queue();
        if received_any || !self.loading_remote_urls.is_empty() || !self.pending_remote_urls.is_empty() {
            ctx.request_repaint();
        }
    }

    fn ensure_images_loaded(&mut self, ctx: &egui::Context) {
        if self.inbox_images_dirty {
            self.inbox_images_dirty = false;
            if let Some(mail) = self.inbox.get(self.selected_mail) {
                self.inbox_view = OpenedMessage::build(ctx, "inbox", &mail.raw_bytes, self.lang);
                if self.auto_load_remote_images {
                    let to_load = self.inbox_view.remote_urls.clone();
                    for url in to_load {
                        self.queue_remote_image(&url);
                    }
                }
            } else {
                self.inbox_view = OpenedMessage::default();
            }
        }

        if self.inspector_images_dirty {
            self.inspector_images_dirty = false;
            self.inspector_view = OpenedMessage::build(ctx, "insp", &self.inspector_raw_bytes, self.lang);
            if self.auto_load_remote_images {
                let to_load = self.inspector_view.remote_urls.clone();
                for url in to_load {
                    self.queue_remote_image(&url);
                }
            }
        }
    }

    fn cancel_imap_sync(&mut self) {
        self.sync_generation = self.sync_generation.wrapping_add(1);
        self.is_syncing = false;
        self.sync_rx = None;
    }

    fn start_imap_sync(&mut self) {
        if self.all_accounts_mode {
            self.sync_all_accounts();
            return;
        }
        let Some(account) = self.accounts.get(self.selected_account).cloned() else {
            let msg = tr(
                self.lang,
                "Aucun compte configuré. Ajoute Gmail, GMX ou LaPoste.net dans « Comptes ».",
                "No account configured. Add Gmail, GMX or LaPoste.net in Accounts.",
            )
            .to_string();
            self.last_sync_error = Some(msg.clone());
            self.status = msg;
            self.is_error = true;
            return;
        };
        if self.is_syncing
            && self
                .inbox_account
                .as_deref()
                .is_some_and(|a| a.eq_ignore_ascii_case(&account.email))
        {
            return;
        }

        self.cancel_imap_sync();
        if self.inbox_account.as_deref() != Some(account.email.as_str()) {
            self.inbox.clear();
            self.mail_account_map.clear();
            self.selected_mail = 0;
            self.inbox_images_dirty = true;
            self.clear_multi_select();
        }
        self.inbox_account = Some(account.email.clone());

        self.last_sync_error = None;
        self.last_sync_warning = None;
        let generation = self.sync_generation;
        let (tx, rx) = mpsc::channel();
        self.sync_rx = Some(rx);
        self.is_syncing = true;
        self.is_error = false;
        self.status = i18n::connecting_imap(self.lang, &account.imap_host, &account.imap_port);
        let lang = self.lang;

        thread::spawn(move || {
            let progress_tx = tx.clone();
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                fetch_inbox_messages(&account, 25, &|step| {
                    let _ = progress_tx.send((generation, SyncEvent::Progress(step)));
                })
            }));
            let result = match outcome {
                Ok(r) => r,
                Err(payload) => Err(i18n::sync_thread_panicked(
                    lang,
                    &panic_payload_message(payload),
                )),
            };
            let _ = tx.send((generation, SyncEvent::SingleDone(result)));
        });
    }

    fn sync_all_accounts(&mut self) {
        if self.accounts.is_empty() {
            return;
        }
        if self.is_syncing && self.all_accounts_mode {
            return;
        }
        self.cancel_imap_sync();
        self.all_accounts_mode = true;
        self.inbox_account = None;
        self.last_sync_error = None;
        self.last_sync_warning = None;

        let targets = self.accounts.clone();
        let total = targets.len();
        let generation = self.sync_generation;
        let (tx, rx) = mpsc::channel();
        self.sync_rx = Some(rx);
        self.is_syncing = true;
        self.is_error = false;
        let lang = self.lang;
        self.status = i18n::syncing_all(lang, total);

        thread::spawn(move || {
            let mut merged: Vec<(String, StoredEmail)> = Vec::new();
            let mut warnings: Vec<String> = Vec::new();
            let mut succeeded_accounts: Vec<String> = Vec::new();

            for (i, acc) in targets.into_iter().enumerate() {
                let _ = tx.send((
                    generation,
                    SyncEvent::Progress(i18n::syncing_account_n(lang, i + 1, total, &acc.email)),
                ));
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    fetch_inbox_messages(&acc, 15, &|_| {})
                }));
                match outcome {
                    Ok(Ok(res)) => {
                        succeeded_accounts.push(acc.email.clone());
                        warnings.extend(res.warnings);
                        for mut m in res.emails {
                            let tag = format!("[{}]", acc.email);
                            let raw_subj = if m.parsed.subject.trim().is_empty() {
                                tr(lang, "(Sans objet)", "(No subject)")
                            } else {
                                m.parsed.subject.as_str()
                            };
                            if !raw_subj.starts_with(&tag) {
                                let tagged = format!("{tag} {raw_subj}");
                                m.parsed.subject = tagged;
                            }
                            merged.push((acc.email.clone(), m));
                        }
                    }
                    Ok(Err(e)) => warnings.push(format!("{} : {e}", acc.email)),
                    Err(payload) => warnings.push(i18n::account_crash(
                        lang,
                        &acc.email,
                        &panic_payload_message(payload),
                    )),
                }
            }

            merged.sort_by(|(_, a), (_, b)| {
                match (a.parsed.date_ts, b.parsed.date_ts) {
                    (Some(ta), Some(tb)) => tb.cmp(&ta),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => b.parsed.date.cmp(&a.parsed.date),
                }
            });

            let _ = tx.send((
                generation,
                SyncEvent::AllDone {
                    items: merged,
                    warnings,
                    succeeded_accounts,
                },
            ));
        });
    }

    fn finish_sync(&mut self, result: Result<SyncResult, String>) {
        self.is_syncing = false;
        self.sync_rx = None;
        match result {
            Ok(res) => {
                let count = res.emails.len();
                self.clear_multi_select();
                self.mail_account_map.clear();

                let display_email = self
                    .inbox_account
                    .clone()
                    .unwrap_or_else(|| "default".to_string());
                for idx in 0..count {
                    self.mail_account_map.insert(idx, display_email.clone());
                }
                let digests = extract_mail_digests(&res.emails);
                let ids_only: Vec<&str> = digests.iter().map(|(id, _)| id.as_str()).collect();
                eprintln!(
                    "[SYNC_DONE] compte={display_email} emails={} ids={:?}",
                    res.emails.len(),
                    ids_only,
                );
                let seen_before = self.seen_accounts.len();
                let keys_before = self.known_mail_keys.len();
                let new_subjects = register_known_mails(
                    &mut self.seen_accounts,
                    &mut self.known_mail_keys,
                    &display_email,
                    &digests,
                );
                let pruned = prune_known_mail_keys_for_account(
                    &mut self.known_mail_keys,
                    &display_email,
                    MAX_KNOWN_KEYS_PER_ACCOUNT,
                );
                if pruned
                    || self.seen_accounts.len() != seen_before
                    || self.known_mail_keys.len() != keys_before
                {
                    self.save_seen_mails();
                }
                let notify_subjects: Vec<String> = if self.accounts.len() > 1 {
                    new_subjects
                        .into_iter()
                        .map(|s| format!("[{display_email}] {s}"))
                        .collect()
                } else {
                    new_subjects
                };

                self.inbox = res.emails.into_iter().map(Arc::new).collect();
                self.selected_mail = 0;
                self.inbox_images_dirty = true;
                self.last_sync_error = None;
                self.last_sync_warning = if res.warnings.is_empty() {
                    None
                } else {
                    Some(res.warnings.join("\n"))
                };
                self.is_error = false;
                self.status = i18n::fetched_count(self.lang, count);
                self.notify_new_mails(&notify_subjects);
            }
            Err(err) => {
                eprintln!("[IMAP][ERREUR] {err}");
                self.last_sync_error = Some(err.clone());
                self.is_error = true;
                self.status = err;
            }
        }
    }

    fn finish_all_sync(
        &mut self,
        items: Vec<(String, StoredEmail)>,
        warnings: Vec<String>,
        succeeded_accounts: Vec<String>,
    ) {
        self.is_syncing = false;
        self.sync_rx = None;
        let count = items.len();
        self.clear_multi_select();
        self.mail_account_map.clear();

        let mut acc_digests: HashMap<String, Vec<(String, String)>> = HashMap::new();
        for acc_email in succeeded_accounts {
            acc_digests.entry(acc_email).or_default();
        }

        let mut new_inbox: Vec<Arc<StoredEmail>> = Vec::with_capacity(count);
        for (idx, (owner, m)) in items.into_iter().enumerate() {
            self.mail_account_map.insert(idx, owner.clone());
            acc_digests.entry(owner).or_default().push(mail_digest(&m));
            new_inbox.push(Arc::new(m));
        }

        let seen_before = self.seen_accounts.len();
        let keys_before = self.known_mail_keys.len();
        let mut pruned = false;
        let mut notify_subjects = Vec::new();
        for (acc_email, digests) in acc_digests {
            let new_subjs = register_known_mails(
                &mut self.seen_accounts,
                &mut self.known_mail_keys,
                &acc_email,
                &digests,
            );
            pruned |= prune_known_mail_keys_for_account(
                &mut self.known_mail_keys,
                &acc_email,
                MAX_KNOWN_KEYS_PER_ACCOUNT,
            );
            notify_subjects.extend(new_subjs);
        }
        if pruned
            || self.seen_accounts.len() != seen_before
            || self.known_mail_keys.len() != keys_before
        {
            self.save_seen_mails();
        }

        self.inbox = new_inbox;
        self.selected_mail = 0;
        self.inbox_images_dirty = true;
        self.last_sync_error = None;
        self.last_sync_warning = if warnings.is_empty() {
            None
        } else {
            Some(warnings.join("\n"))
        };
        self.is_error = false;
        self.status = i18n::merged_count(self.lang, count);
        self.notify_new_mails(&notify_subjects);
    }

    fn poll_imap_sync(&mut self, ctx: &egui::Context) {
        if !self.is_syncing {
            return;
        }
        ctx.request_repaint();

        loop {
            let polled = match &self.sync_rx {
                Some(rx) => rx.try_recv(),
                None => return,
            };
            match polled {
                Ok((generation, _)) if generation != self.sync_generation => continue,
                Ok((_, SyncEvent::Progress(step))) => self.status = step,
                Ok((_, SyncEvent::SingleDone(result))) => {
                    self.finish_sync(result);
                    return;
                }
                Ok((_, SyncEvent::AllDone {
                    items,
                    warnings,
                    succeeded_accounts,
                })) => {
                    self.finish_all_sync(items, warnings, succeeded_accounts);
                    return;
                }
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {
                    self.finish_sync(Err(tr(
                        self.lang,
                        "La synchronisation s'est interrompue de façon inattendue (voir la console).",
                        "Sync stopped unexpectedly (see console).",
                    )
                    .to_string()));
                    return;
                }
            }
        }
    }

    fn start_bg_check(&mut self, skip_active: bool) {
        if self.is_bg_checking || (skip_active && self.all_accounts_mode && self.is_syncing) {
            return;
        }
        let skip_email = if skip_active && !self.all_accounts_mode {
            self.inbox_account
                .clone()
                .or_else(|| self.accounts.get(self.selected_account).map(|a| a.email.clone()))
        } else {
            None
        };
        let targets: Vec<AccountConfig> = self
            .accounts
            .iter()
            .filter(|acc| match &skip_email {
                Some(skip) => !acc.email.eq_ignore_ascii_case(skip),
                None => true,
            })
            .cloned()
            .collect();
        if targets.is_empty() {
            return;
        }

        let (tx, rx) = mpsc::channel();
        self.bg_check_rx = Some(rx);
        self.is_bg_checking = true;
        let lang = self.lang;

        thread::spawn(move || {
            for account in targets {
                let email = account.email.clone();
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    fetch_inbox_messages(&account, 25, &|_| {})
                }));
                let result = match outcome {
                    Ok(Ok(res)) => Ok(extract_mail_digests(&res.emails)),
                    Ok(Err(err)) => Err(err),
                    Err(payload) => Err(i18n::bg_thread_panicked(
                        lang,
                        &panic_payload_message(payload),
                    )),
                };
                if tx
                    .send(BgCheckMsg {
                        email: email.clone(),
                        result,
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
    }

    fn poll_bg_check(&mut self, ctx: &egui::Context) {
        if !self.is_bg_checking {
            return;
        }
        let mut finished = false;
        let mut pending_msgs = Vec::new();
        if let Some(rx) = &self.bg_check_rx {
            loop {
                match rx.try_recv() {
                    Ok(msg) => pending_msgs.push(msg),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        finished = true;
                        break;
                    }
                }
            }
        } else {
            self.is_bg_checking = false;
            return;
        }

        let mut seen_dirty = false;
        for msg in pending_msgs {
            let still_exists = self
                .accounts
                .iter()
                .any(|a| a.email.eq_ignore_ascii_case(&msg.email));
            if !still_exists {
                continue;
            }
            match msg.result {
                Ok(digests) => {
                    let seen_before = self.seen_accounts.len();
                    let keys_before = self.known_mail_keys.len();
                    let new_subjects = register_known_mails(
                        &mut self.seen_accounts,
                        &mut self.known_mail_keys,
                        &msg.email,
                        &digests,
                    );
                    let pruned = prune_known_mail_keys_for_account(
                        &mut self.known_mail_keys,
                        &msg.email,
                        MAX_KNOWN_KEYS_PER_ACCOUNT,
                    );
                    if pruned
                        || self.seen_accounts.len() != seen_before
                        || self.known_mail_keys.len() != keys_before
                    {
                        seen_dirty = true;
                    }
                    if !new_subjects.is_empty() {
                        let notify_subjects: Vec<String> = if self.accounts.len() > 1 {
                            new_subjects
                                .into_iter()
                                .map(|s| format!("[{}] {s}", msg.email))
                                .collect()
                        } else {
                            new_subjects
                        };
                        self.notify_new_mails(&notify_subjects);
                    }
                }
                Err(err) => {
                    eprintln!("[BG_CHECK][ERREUR] {} : {err}", msg.email);
                }
            }
        }
        if seen_dirty {
            self.save_seen_mails();
        }

        if finished {
            self.is_bg_checking = false;
            self.bg_check_rx = None;
        } else {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
    }

    fn open_single_eml_in_inspector(&mut self) {
        if let Some(path) = rfd::FileDialog::new()
            .add_filter("Email", &["eml", "txt"])
            .pick_file()
        {
            match fs::read(&path) {
                Ok(bytes) => {
                    self.raw_input = String::from_utf8_lossy(&bytes).into_owned();
                    self.inspector_raw_bytes = bytes;
                    self.parsed = inspect_email(&self.inspector_raw_bytes);
                    self.inspector_images_dirty = true;
                    self.status = i18n::loaded_path(self.lang, &path.display().to_string());
                    self.is_error = false;
                }
                Err(err) => {
                    self.status = i18n::error_fmt(self.lang, &err.to_string());
                    self.is_error = true;
                }
            }
        }
    }

    fn analyze_current(&mut self) {
        self.inspector_raw_bytes = self.raw_input.as_bytes().to_vec();
        self.parsed = inspect_email(&self.inspector_raw_bytes);
        self.inspector_images_dirty = true;
        self.status = tr(self.lang, "Message analysé", "Message analyzed").to_string();
        self.is_error = false;
    }

    fn apply_preset(&mut self, preset: ProviderPreset) {
        let current_email = self.draft.email.trim().to_string();
        let current_pass = self.draft.password.clone();
        let mut next = AccountConfig::from_preset(preset);
        if !current_email.is_empty() && !current_email.starts_with("utilisateur@") {
            next.email = current_email.clone();
            next.username = current_email;
        }
        next.password = current_pass;
        self.draft = next;
        self.status = i18n::preset_applied(self.lang, preset.label());
        self.is_error = false;
    }

    fn save_draft_account(&mut self) {
        let trimmed_email = self.draft.email.trim().to_string();
        if trimmed_email.is_empty() {
            self.status = tr(self.lang, "Adresse e-mail requise", "Email address required").to_string();
            self.is_error = true;
            return;
        }
        self.draft.email = trimmed_email.clone();

        let typed_user = self.draft.username.trim();
        if typed_user.is_empty()
            || typed_user.starts_with("utilisateur@")
            || !typed_user.contains('@')
        {
            self.draft.username = trimmed_email.clone();
        } else {
            self.draft.username = self.draft.username.trim().to_string();
        }
        self.draft.imap_host = self.draft.imap_host.trim().to_string();
        self.draft.imap_port = self.draft.imap_port.trim().to_string();
        self.draft.smtp_host = self.draft.smtp_host.trim().to_string();
        self.draft.smtp_port = self.draft.smtp_port.trim().to_string();

        if let Some(idx) = self
            .accounts
            .iter()
            .position(|a| a.email.eq_ignore_ascii_case(&trimmed_email))
        {
            self.accounts[idx] = self.draft.clone();
            self.selected_account = idx;
        } else {
            self.accounts.push(self.draft.clone());
            self.selected_account = self.accounts.len() - 1;
        }

        if self.persist_config() {
            self.status = i18n::account_saved(self.lang, &trimmed_email);
            self.is_error = false;
        }
    }

    fn delete_selected_account(&mut self) {
        if self.accounts.is_empty() {
            return;
        }
        let removed = self.accounts.remove(self.selected_account);
        let removed_key = removed.email.trim().to_ascii_lowercase();
        let seen_removed = self.seen_accounts.remove(&removed_key);
        let keys_before = self.known_mail_keys.len();
        let prefix = format!("{removed_key}:");
        self.known_mail_keys.retain(|k| !k.starts_with(&prefix));
        if seen_removed || self.known_mail_keys.len() != keys_before {
            self.save_seen_mails();
        }
        let removing_visible = self.all_accounts_mode
            || self
                .inbox_account
                .as_deref()
                .is_some_and(|a| a.eq_ignore_ascii_case(&removed.email));
        if removing_visible {
            self.cancel_imap_sync();
            self.clear_multi_select();
            self.inbox.clear();
            self.mail_account_map.clear();
            self.inbox_account = None;
            self.selected_mail = 0;
            self.inbox_images_dirty = true;
            self.inbox_scroll.reset_all();
            self.message_scroll.reset_all();
        }
        if self.accounts.len() <= 1 {
            self.all_accounts_mode = false;
        }
        if self.selected_account >= self.accounts.len() && !self.accounts.is_empty() {
            self.selected_account = self.accounts.len() - 1;
        } else if self.accounts.is_empty() {
            self.selected_account = 0;
        }
        self.draft = self
            .accounts
            .get(self.selected_account)
            .cloned()
            .unwrap_or_else(|| AccountConfig::from_preset(ProviderPreset::Gmail));

        if self.persist_config() {
            self.status = i18n::account_deleted(self.lang, &removed.email);
            self.is_error = false;
        }
    }

    fn active_click_blocked(&self) -> bool {
        self.page == Page::Message && self.message_scroll.blocks_click()
    }

    fn save_attachment(&mut self, att: &MailAttachment) {
        if self.active_click_blocked() {
            return;
        }
        match write_attachment_in(
            &attachment_dirs(att.mime_type.starts_with("image/")),
            &att.filename,
            &att.bytes,
        ) {
            Ok(path) => {
                self.status = i18n::saved_path(self.lang, &path.display().to_string());
                self.is_error = false;
            }
            Err(err) => {
                self.status = err;
                self.is_error = true;
            }
        }
    }

    fn save_all_attachments(&mut self, entries: &[&AttachmentEntry]) {
        if self.active_click_blocked() {
            return;
        }
        let mut preferred: Option<PathBuf> = None;
        let mut saved = 0usize;
        let mut failures: Vec<String> = Vec::new();
        let mut used_dir: Option<PathBuf> = None;
        for entry in entries {
            let mut dirs_list = attachment_dirs(entry.att.mime_type.starts_with("image/"));
            if let Some(p) = &preferred {
                dirs_list.retain(|d| d != p);
                dirs_list.insert(0, p.clone());
            }
            match write_attachment_in(&dirs_list, &entry.att.filename, &entry.att.bytes) {
                Ok(path) => {
                    saved += 1;
                    if let Some(parent) = path.parent() {
                        preferred = Some(parent.to_path_buf());
                        used_dir = Some(parent.to_path_buf());
                    }
                }
                Err(err) => failures.push(err),
            }
        }
        if failures.is_empty() {
            let place = used_dir.map(|d| d.display().to_string()).unwrap_or_default();
            self.status = i18n::saved_many_ok(self.lang, saved, &place);
            self.is_error = false;
        } else {
            self.status = i18n::saved_many_err(
                self.lang,
                saved,
                failures.len(),
                &failures.join(" | "),
            );
            self.is_error = true;
        }
    }

    fn set_timed_status(&mut self, msg: String, duration: Duration) {
        self.status = msg.clone();
        self.status_shown = msg;
        self.status_changed = Instant::now();
        self.status_expires_at = Some(self.status_changed + duration);
        self.is_error = false;
    }

    fn set_error_status(&mut self, msg: String) {
        self.status = msg.clone();
        self.status_shown = msg;
        self.status_changed = Instant::now();
        self.status_expires_at = None;
        self.is_error = true;
    }

    fn clear_status(&mut self) {
        self.status.clear();
        self.status_shown.clear();
        self.status_expires_at = None;
        self.is_error = false;
    }

    fn copy_link(&mut self, ctx: &egui::Context, url: &str) {
        let cleaned = url_opener::clean_url_for_display(url);
        ctx.copy_text(cleaned);
        self.set_timed_status(
            tr(self.lang, "Lien copié dans le presse-papiers", "Link copied to clipboard").to_string(),
            Duration::from_secs(2),
        );
    }

    fn handle_link_interaction(
        &mut self,
        ui: &egui::Ui,
        resp: &egui::Response,
        url: &str,
    ) -> bool {
        if resp.secondary_clicked() {
            if !self.active_click_blocked() {
                self.copy_link(ui.ctx(), url);
            }
            return false;
        }

        let block_click = self.active_click_blocked();
        let press_pos = resp.interact_pointer_pos();
        if !self.link_hold_consumed && resp.is_pointer_button_down_on() && !block_click {
            match self.link_hold {
                Some((id, t, start_pos)) if id == resp.id => {
                    let moved = press_pos
                        .map(|p| (p - start_pos).length())
                        .unwrap_or(0.0);
                    if moved >= 12.0 {
                        self.link_hold = None;
                    } else if t.elapsed() >= Duration::from_millis(500) {
                        self.link_hold = None;
                        self.link_hold_consumed = true;
                        self.copy_link(ui.ctx(), url);
                        ui.ctx().request_repaint();
                        return false;
                    } else {
                        ui.ctx().request_repaint_after(Duration::from_millis(50));
                    }
                }
                _ => {
                    if let Some(pos) = press_pos {
                        self.link_hold = Some((resp.id, Instant::now(), pos));
                        ui.ctx().request_repaint_after(Duration::from_millis(50));
                    }
                }
            }
        } else if matches!(self.link_hold, Some((id, _, _)) if id == resp.id) {
            self.link_hold = None;
        }

        if resp.clicked() && !self.link_hold_consumed && !block_click {
            self.link_hold = None;
            return true;
        }

        false
    }

    fn open_mailto(&mut self, data: url_opener::MailtoData) {
        let mut extra_headers = Vec::new();
        if !data.cc.is_empty() {
            extra_headers.push(i18n::cc_prefix(self.lang, &data.cc.join(", ")));
        }
        if !data.bcc.is_empty() {
            extra_headers.push(i18n::bcc_prefix(self.lang, &data.bcc.join(", ")));
        }
        let has_extra = !extra_headers.is_empty();
        let mut body = data.body.unwrap_or_default();
        if has_extra {
            let prefix = extra_headers.join("\n");
            body = if body.is_empty() {
                prefix
            } else {
                format!("{prefix}\n\n{body}")
            };
        }

        self.compose = ComposeDraft {
            to: data.to.join(", "),
            subject: data.subject.unwrap_or_default(),
            body,
            in_reply_to: None,
            references: None,
            attachments: Vec::new(),
        };
        self.compose_error = None;
        self.attach_path_input.clear();
        self.compose_return = self.page;
        self.compose_is_reply = false;
        self.page = Page::Compose;

        if has_extra {
            self.set_timed_status(
                tr(
                    self.lang,
                    "Cc/Cci non gérés nativement : ajoutés au début du message",
                    "Cc/Bcc not supported natively: added at top of message",
                )
                .to_string(),
                Duration::from_secs(5),
            );
        }
    }

    fn open_link(&mut self, ctx: &egui::Context, url: &str) {
        if self.active_click_blocked() {
            return;
        }
        let target = match url_opener::parse_link(url) {
            Ok(t) => t,
            Err(err) => {
                self.set_error_status(i18n::cannot_open_link(self.lang, &err));
                return;
            }
        };

        match target {
            url_opener::LinkTarget::Mailto(data) => {
                self.open_mailto(data);
            }
            url_opener::LinkTarget::Http(_) | url_opener::LinkTarget::Tel(_) => {
                let tx = self.url_open_tx.clone();
                let ctx = ctx.clone();
                let lang = self.lang;
                let msg_ok = match target {
                    url_opener::LinkTarget::Tel(_) => tr(
                        lang,
                        "Numéro transmis au téléphone",
                        "Number sent to phone app",
                    ),
                    _ => tr(
                        lang,
                        "Lien ouvert dans le navigateur",
                        "Link opened in browser",
                    ),
                };
                thread::spawn(move || {
                    let res = url_opener::open_target(&target)
                        .map(|()| msg_ok.to_string())
                        .map_err(|err| i18n::cannot_open_link(lang, &err));
                    let _ = tx.send(res);
                    ctx.request_repaint();
                });
            }
        }
    }

    fn open_html_in_browser(&mut self, ctx: &egui::Context, raw: &[u8]) {
        let Some(html) = build_html_view(raw, self.auto_load_remote_images) else {
            self.set_error_status(
                tr(
                    self.lang,
                    "Impossible de construire l'affichage HTML de ce message.",
                    "Cannot build HTML view for this message.",
                )
                .to_string(),
            );
            return;
        };
        let tx = self.url_open_tx.clone();
        let ctx = ctx.clone();
        let lang = self.lang;
        thread::spawn(move || {
            let res = url_opener::open_html_via_loopback(&html)
                .map(|()| {
                    tr(
                        lang,
                        "Message ouvert dans le navigateur",
                        "Message opened in browser",
                    )
                    .to_string()
                })
                .map_err(|err| i18n::cannot_open_browser(lang, &err));
            let _ = tx.send(res);
            ctx.request_repaint();
        });
    }

    fn poll_url_open(&mut self, ctx: &egui::Context) {
        while let Ok(result) = self.url_open_rx.try_recv() {
            match result {
                Ok(msg) => self.set_timed_status(msg, Duration::from_secs(3)),
                Err(err) => self.set_error_status(err),
            }
        }
        if let Some(deadline) = self.status_expires_at {
            let now = Instant::now();
            if now >= deadline {
                self.clear_status();
            } else {
                ctx.request_repaint_after(deadline - now);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_inline_image(
        &mut self,
        ui: &mut egui::Ui,
        view: &OpenedMessage,
        src: &str,
        alt: &str,
        width_hint: Option<f32>,
        link: Option<&str>,
        max_w: f32,
    ) {
        let lower = src.to_ascii_lowercase();
        let found: Option<(egui::TextureHandle, egui::Vec2)> = if lower.starts_with("cid:") {
            view.cid_index
                .get(&lower)
                .and_then(|i| view.attachments.get(*i))
                .and_then(|e| e.texture.as_ref())
                .map(|t| (t.handle.clone(), t.handle.resolution_vec2()))
        } else if lower.starts_with("data:") {
            view.data_textures
                .get(src)
                .map(|t| (t.handle.clone(), t.handle.resolution_vec2()))
        } else {
            self.remote_textures
                .get(src)
                .map(|t| (t.handle.clone(), t.handle.resolution_vec2()))
        };

        if let Some((handle, natural)) = found {
            let target_w = width_hint.unwrap_or(natural.x).min(max_w).max(8.0);
            let display = natural * (target_w / natural.x.max(1.0));
            let resp = ui.add(
                egui::Image::from_texture((handle.id(), display)).sense(egui::Sense::click()),
            );
            if let Some(url) = link {
                if self.handle_link_interaction(ui, &resp, url) {
                    self.open_link(ui.ctx(), url);
                }
            } else if resp.clicked() {
                let name = if alt.is_empty() {
                    "Image".to_string()
                } else {
                    alt.to_string()
                };
                self.open_image(name, handle, None, "image".to_string());
            }
            return;
        }

        let text = if self.loading_remote_urls.contains(src) {
            tr(self.lang, "[chargement de l'image…]", "[loading image…]").to_string()
        } else if self.failed_remote_urls.contains_key(src) {
            tr(self.lang, "[image indisponible]", "[image unavailable]").to_string()
        } else if !alt.is_empty() {
            format!("[{alt}]")
        } else {
            "[image]".to_string()
        };
        ui.label(
            RichText::new(text)
                .size(12.5)
                .italics()
                .color(pal::TEXT_DIM),
        );
    }

    fn render_body(&mut self, ui: &mut egui::Ui, view: &OpenedMessage, fallback_text: &str) {
        let text_color = pal::TEXT;

        if view.blocks.is_empty() {
            let content = if fallback_text.trim().is_empty() {
                tr(self.lang, "(Message sans texte)", "(Empty message)")
            } else {
                fallback_text
            };
            ui.add(egui::Label::new(
                RichText::new(content).size(15.0).color(text_color),
            ));
            return;
        }

        let pending = view
            .remote_urls
            .iter()
            .filter(|u| {
                !self.remote_textures.contains_key(*u)
                    && !self.loading_remote_urls.contains(*u)
                    && !self.failed_remote_urls.contains_key(*u)
            })
            .count();
        if pending > 0 {
            Frame::new()
                .fill(Color32::from_rgb(34, 41, 56))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::same(10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        RichText::new(i18n::remote_images_pending(self.lang, pending))
                            .size(13.0)
                            .color(Color32::from_rgb(196, 206, 224)),
                    );
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(tr(
                                    self.lang,
                                    "Afficher les images",
                                    "Show images",
                                ))
                                .size(14.0),
                            )
                            .min_size(egui::vec2(ui.available_width(), 40.0)),
                        )
                        .clicked()
                        && !self.active_click_blocked()
                    {
                        for url in &view.remote_urls {
                            self.queue_remote_image(url);
                        }
                    }
                });
            ui.add_space(8.0);
        }

        let max_w = ui.available_width();
        ui.spacing_mut().item_spacing.y = 2.0;
        self.render_blocks(ui, view, &view.blocks, max_w);
    }

    fn render_blocks(
        &mut self,
        ui: &mut egui::Ui,
        view: &OpenedMessage,
        blocks: &[Block],
        max_w: f32,
    ) {
        self.render_blocks_aligned(ui, view, blocks, max_w, false);
    }

    fn render_blocks_aligned(
        &mut self,
        ui: &mut egui::Ui,
        view: &OpenedMessage,
        blocks: &[Block],
        max_w: f32,
        force_center: bool,
    ) {
        for block in blocks {
            match block {
                Block::Rule => {
                    ui.add_space(4.0);
                    ui.separator();
                    ui.add_space(4.0);
                }
                Block::Paragraph {
                    spans,
                    heading,
                    bullet,
                    align,
                } => {
                    self.render_paragraph(
                        ui,
                        view,
                        spans,
                        *heading,
                        *bullet,
                        *align,
                        max_w,
                        force_center,
                    );
                    ui.add_space(if *heading > 0 { 8.0 } else { 5.0 });
                }
                Block::Columns(cols) => {
                    let n = cols.len();
                    let spacing = 8.0;
                    let usable = (max_w - spacing * (n as f32 - 1.0)).max(1.0);
                    let col_text_lens: Vec<usize> =
                        cols.iter().map(|c| blocks_text_len(&c.blocks)).collect();
                    let col_has_imgs: Vec<bool> =
                        cols.iter().map(|c| blocks_has_image(&c.blocks)).collect();
                    if should_stack_columns(n, usable, &col_text_lens, &col_has_imgs) {
                        let is_img_and_card_link = n == 2
                            && ((col_text_lens[0] == 0
                                && col_has_imgs[0]
                                && matches!(card_link_paragraph_count(&cols[1].blocks), Some(1..=5)))
                                || (col_text_lens[1] == 0
                                    && col_has_imgs[1]
                                    && matches!(
                                        card_link_paragraph_count(&cols[0].blocks),
                                        Some(1..=5)
                                    )));
                        let child_center = force_center || is_img_and_card_link;
                        for col in cols {
                            self.render_blocks_aligned(ui, view, &col.blocks, max_w, child_center);
                        }
                        continue;
                    }
                    let total: f32 = cols.iter().map(|c| c.weight.max(1.0)).sum();
                    let mut widths: Vec<f32> = cols
                        .iter()
                        .map(|c| (usable * c.weight.max(1.0) / total).max(40.0))
                        .collect();
                    let sum: f32 = widths.iter().sum();
                    if sum > usable {
                        let k = usable / sum;
                        for w in &mut widths {
                            *w *= k;
                        }
                    }
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = spacing;
                        for (col, w) in cols.iter().zip(widths.iter()) {
                            ui.vertical(|ui| {
                                ui.set_width(*w);
                                ui.spacing_mut().item_spacing.y = 2.0;
                                self.render_blocks_aligned(ui, view, &col.blocks, *w, false);
                            });
                        }
                    });
                    ui.add_space(5.0);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_paragraph(
        &mut self,
        ui: &mut egui::Ui,
        view: &OpenedMessage,
        spans: &[Span],
        heading: u8,
        bullet: bool,
        align: Align,
        max_w: f32,
        force_center: bool,
    ) {
        let text_color = pal::TEXT;
        let link_color = Color32::from_rgb(110, 160, 255);
        let size = match heading {
            1 => 22.0,
            2 => 19.0,
            3 => 17.0,
            _ => 15.0,
        };
        let effective_align = if !bullet && align == Align::Left && force_center {
            Align::Center
        } else {
            align
        };
        let only_images = spans.iter().any(|s| matches!(s, Span::Image { .. }))
            && spans.iter().all(|s| match s {
                Span::Image { .. } => true,
                Span::Text { text, .. } => text.trim().is_empty(),
            });
        let no_images = spans.iter().all(|s| !matches!(s, Span::Image { .. }));

        if effective_align != Align::Left && only_images {
            let layout_align = if effective_align == Align::Center {
                egui::Align::Center
            } else {
                egui::Align::Max
            };
            ui.with_layout(egui::Layout::top_down(layout_align), |ui| {
                for span in spans {
                    if let Span::Image {
                        src,
                        alt,
                        width,
                        link,
                    } = span
                    {
                        self.render_inline_image(ui, view, src, alt, *width, link.as_deref(), max_w);
                    }
                }
            });
            return;
        }

        let mut unique_link: Option<&str> = None;
        let mut has_unlinked_text = false;
        let mut has_multiple_links = false;
        let mut total_text = String::new();
        let mut any_bold = false;
        for span in spans {
            if let Span::Text {
                text, bold, link, ..
            } = span
            {
                if text.trim().is_empty() {
                    continue;
                }
                total_text.push_str(text);
                if *bold {
                    any_bold = true;
                }
                match link.as_deref() {
                    Some(url) => match unique_link {
                        None => unique_link = Some(url),
                        Some(prev) if prev == url => {}
                        Some(_) => has_multiple_links = true,
                    },
                    None => has_unlinked_text = true,
                }
            }
        }
        let whole_paragraph_is_one_link =
            unique_link.is_some() && !has_unlinked_text && !has_multiple_links;
        let plain_card_link =
            whole_paragraph_is_one_link && is_plain_card_link(&total_text, heading, any_bold);

        if effective_align != Align::Left
            && no_images
            && !has_multiple_links
            && !(unique_link.is_some() && has_unlinked_text)
        {
            let link: Option<String> = unique_link.map(|u| u.to_string());
            let halign = if effective_align == Align::Center {
                egui::Align::Center
            } else {
                egui::Align::Max
            };
            let mut job = egui::text::LayoutJob::default();
            job.wrap.max_width = max_w;
            job.halign = halign;
            for span in spans {
                if let Span::Text {
                    text, bold, italic, ..
                } = span
                {
                    let show_as_link = link.is_some() && !plain_card_link;
                    let color = if show_as_link {
                        link_color
                    } else if *bold || heading > 0 {
                        Color32::WHITE
                    } else {
                        text_color
                    };
                    job.append(
                        text,
                        0.0,
                        egui::TextFormat {
                            font_id: egui::FontId::proportional(size),
                            color,
                            italics: *italic,
                            underline: if show_as_link {
                                Stroke::new(1.0, link_color)
                            } else {
                                Stroke::NONE
                            },
                            ..Default::default()
                        },
                    );
                }
            }
            let mut label = egui::Label::new(job).halign(halign);
            if link.is_some() {
                label = label.sense(egui::Sense::click());
            }
            let resp = ui
                .with_layout(egui::Layout::top_down(halign), |ui| ui.add(label))
                .inner;
            if let Some(url) = link.as_deref() {
                if self.handle_link_interaction(ui, &resp, url) {
                    self.open_link(ui.ctx(), url);
                }
            }
            return;
        }

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            if bullet {
                ui.label(RichText::new("•  ").size(size).color(text_color));
            }
            for span in spans {
                match span {
                    Span::Text {
                        text,
                        bold,
                        italic,
                        link,
                    } => {
                        let mut rt = RichText::new(text.as_str()).size(size);
                        if *bold {
                            rt = rt.strong();
                        }
                        if *italic {
                            rt = rt.italics();
                        }
                        if let Some(url) = link {
                            let resp = if plain_card_link {
                                let color = if *bold || heading > 0 {
                                    Color32::WHITE
                                } else {
                                    text_color
                                };
                                ui.add(
                                    egui::Label::new(rt.color(color)).sense(egui::Sense::click()),
                                )
                            } else {
                                rt = rt.color(link_color).underline();
                                ui.add(egui::Label::new(rt).sense(egui::Sense::click()))
                            };
                            if self.handle_link_interaction(ui, &resp, url) {
                                self.open_link(ui.ctx(), url);
                            }
                        } else {
                            let color = if *bold || heading > 0 {
                                Color32::WHITE
                            } else {
                                text_color
                            };
                            ui.add(egui::Label::new(rt.color(color)));
                        }
                    }
                    Span::Image {
                        src,
                        alt,
                        width,
                        link,
                    } => {
                        self.render_inline_image(ui, view, src, alt, *width, link.as_deref(), max_w);
                    }
                }
            }
        });
    }

    fn render_attachments(&mut self, ui: &mut egui::Ui, view: &OpenedMessage) {
        let visible: Vec<&AttachmentEntry> =
            view.attachments.iter().filter(|e| !e.inline_used).collect();
        if visible.is_empty() {
            return;
        }

        ui.add_space(12.0);
        ui.separator();
        ui.add_space(8.0);

        ui.label(
            RichText::new(i18n::attachments_header(self.lang, visible.len()))
                .size(12.0)
                .strong()
                .color(pal::TEXT_DIM),
        );
        ui.add_space(6.0);

        if visible.len() > 1
            && ui
                .add(
                    egui::Button::new(RichText::new(tr(self.lang, "Tout enregistrer", "Save all")).size(14.0))
                        .min_size(egui::vec2(ui.available_width(), 40.0)),
                )
                .clicked()
        {
            self.save_all_attachments(&visible);
        }
        ui.add_space(6.0);

        for entry in visible {
            Frame::new()
                .fill(pal::SURFACE)
                .stroke(Stroke::new(1.0, pal::HAIRLINE))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::same(10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.add(egui::Label::new(
                        RichText::new(&entry.att.filename)
                            .strong()
                            .size(14.0)
                            .color(Color32::from_rgb(226, 232, 245)),
                    ));
                    ui.label(
                        RichText::new(format!(
                            "{} · {}",
                            entry.att.mime_type,
                            human_size(entry.att.bytes.len())
                        ))
                        .size(12.0)
                        .color(pal::TEXT_DIM),
                    );

                    if let Some(tex) = &entry.texture {
                        ui.add_space(6.0);
                        let tex_size = tex.handle.resolution_vec2();
                        let max_w = ui.available_width().max(80.0);
                        let scale = if tex_size.x > max_w {
                            max_w / tex_size.x
                        } else {
                            1.0
                        };
                        ui.add(egui::Image::from_texture((
                            tex.handle.id(),
                            tex_size * scale,
                        )));
                    }
                    if let Some(note) = &entry.preview_note {
                        ui.label(
                            RichText::new(note)
                                .size(12.0)
                                .color(Color32::from_rgb(250, 204, 21)),
                        );
                    }

                    ui.add_space(6.0);
                    let is_pdf = entry.att.mime_type == "application/pdf"
                        || entry.att.filename.to_ascii_lowercase().ends_with(".pdf");
                    let can_view = is_pdf || entry.texture.is_some();
                    ui.horizontal(|ui| {
                        let full = ui.available_width();
                        let w = if can_view { (full - 8.0) / 2.0 } else { full };
                        if can_view
                            && ui
                                .add(
                                    egui::Button::new(
                                        RichText::new(tr(self.lang, "Afficher", "View")).size(14.0).strong(),
                                    )
                                    .fill(pal::ACCENT_BG)
                                    .stroke(Stroke::NONE)
                                    .min_size(egui::vec2(w, 40.0)),
                                )
                                .clicked()
                        {
                            if is_pdf {
                                self.open_pdf(entry.att.filename.clone(), entry.att.bytes.clone());
                            } else if let Some(tex) = &entry.texture {
                                self.open_image(
                                    entry.att.filename.clone(),
                                    tex.handle.clone(),
                                    Some(Arc::new(entry.att.bytes.clone())),
                                    entry.att.mime_type.clone(),
                                );
                            }
                        }
                        if ui
                            .add(
                                egui::Button::new(RichText::new(tr(self.lang, "Enregistrer", "Save")).size(14.0))
                                    .min_size(egui::vec2(w, 40.0)),
                            )
                            .clicked()
                        {
                            self.save_attachment(&entry.att);
                        }
                    });
                });
            ui.add_space(8.0);
        }
    }

    fn current_account(&self) -> Option<AccountConfig> {
        if let Some(mapped_email) = self.mail_account_map.get(&self.selected_mail) {
            if let Some(acc) = self
                .accounts
                .iter()
                .find(|a| a.email.eq_ignore_ascii_case(mapped_email))
            {
                return Some(acc.clone());
            }
        }
        if let Some(email) = &self.inbox_account {
            if let Some(acc) = self.accounts.iter().find(|a| &a.email == email) {
                return Some(acc.clone());
            }
        }
        self.accounts.get(self.selected_account).cloned()
    }

    fn start_delete(&mut self) {
        self.confirm_delete = false;
        if self.is_deleting {
            return;
        }
        let Some(mail) = self.inbox.get(self.selected_mail).cloned() else {
            return;
        };
        let Some(uid) = mail.uid else {
            self.status = tr(
                self.lang,
                "Ce message ne vient pas d'un serveur : suppression impossible.",
                "This message is not from a server: cannot delete.",
            )
            .to_string();
            self.is_error = true;
            return;
        };
        let Some(account) = self.current_account() else {
            self.status =
                tr(self.lang, "Aucun compte configuré.", "No account configured.").to_string();
            self.is_error = true;
            return;
        };

        let (tx, rx) = mpsc::channel();
        self.delete_rx = Some(rx);
        self.is_deleting = true;
        self.is_error = false;
        self.status = tr(self.lang, "Suppression en cours...", "Deleting...").to_string();

        let validity = mail.uid_validity;
        let email = account.email.clone();
        let lang = self.lang;
        thread::spawn(move || {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                delete_inbox_message(&account, uid, validity)
            }));
            let result = outcome.unwrap_or_else(|_| {
                Err(tr(
                    lang,
                    "La suppression a planté (voir la console).",
                    "Delete crashed (see console).",
                )
                .to_string())
            });
            let _ = tx.send(DeleteMsg {
                uid,
                account: email,
                result,
            });
        });
    }

    fn finish_delete(&mut self, msg: DeleteMsg) {
        self.is_deleting = false;
        self.delete_rx = None;
        match msg.result {
            Ok(outcome) => {
                let same_account = self
                    .inbox_account
                    .as_deref()
                    .is_some_and(|a| a.eq_ignore_ascii_case(&msg.account));
                if self.all_accounts_mode || same_account {
                    remove_deleted_mail_entries(
                        &mut self.inbox,
                        &mut self.mail_account_map,
                        msg.uid,
                        &msg.account,
                        self.inbox_account.as_deref(),
                    );
                }
                self.selected_mail = 0;
                self.message_scroll.reset_all();
                self.inbox_images_dirty = true;
                if self.page == Page::Message {
                    self.page = Page::Inbox;
                }
                self.is_error = false;
                self.status = match outcome {
                    DeleteOutcome::MovedToTrash(folder) => {
                        i18n::moved_to_trash(self.lang, &folder)
                    }
                    DeleteOutcome::DeletedPermanently => tr(
                        self.lang,
                        "Message supprimé définitivement (aucune corbeille trouvée)",
                        "Message permanently deleted (no Trash folder found)",
                    )
                    .to_string(),
                };
            }
            Err(err) => {
                eprintln!("[IMAP][ERREUR] Suppression : {err}");
                self.status = err;
                self.is_error = true;
            }
        }
    }

    fn clear_multi_select(&mut self) {
        self.multi_select = false;
        self.selected_indices.clear();
        self.avatar_hold = None;
        self.confirm_bulk_delete = false;
    }

    fn toggle_mail_selection(&mut self, idx: usize) {
        if self.selected_indices.contains(&idx) {
            self.selected_indices.remove(&idx);
            if self.selected_indices.is_empty() {
                self.multi_select = false;
            }
        } else {
            self.selected_indices.insert(idx);
            self.multi_select = true;
        }
    }

    fn enter_multi_select(&mut self, idx: usize) {
        self.multi_select = true;
        self.selected_indices.insert(idx);
        self.avatar_hold = None;
        self.avatar_hold_consumed = true;
    }

    fn start_bulk_delete(&mut self) {
        self.confirm_bulk_delete = false;
        if self.is_deleting || self.selected_indices.is_empty() {
            return;
        }
        let mut jobs: Vec<(u32, Option<u32>, AccountConfig)> = Vec::new();
        let mut ordered: Vec<usize> = self.selected_indices.iter().copied().collect();
        ordered.sort_unstable();
        for idx in ordered {
            let Some(mail) = self.inbox.get(idx) else { continue };
            let Some(uid) = mail.uid else { continue };
            let account = if let Some(email) = self.mail_account_map.get(&idx) {
                self.accounts
                    .iter()
                    .find(|a| a.email.eq_ignore_ascii_case(email))
                    .cloned()
            } else {
                self.current_account()
            };
            let Some(account) = account else { continue };
            jobs.push((uid, mail.uid_validity, account));
        }
        if jobs.is_empty() {
            self.status = tr(
                self.lang,
                "Aucun message supprimable dans la sélection.",
                "No deletable messages in selection.",
            )
            .to_string();
            self.is_error = true;
            self.clear_multi_select();
            return;
        }

        let (tx, rx) = mpsc::channel();
        self.bulk_delete_rx = Some(rx);
        self.is_deleting = true;
        self.is_error = false;
        let lang = self.lang;
        self.status = i18n::deleting_count(lang, jobs.len());

        thread::spawn(move || {
            let mut results = Vec::with_capacity(jobs.len());
            for (uid, validity, account) in jobs {
                let email = account.email.clone();
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    delete_inbox_message(&account, uid, validity)
                }));
                let result = outcome.unwrap_or_else(|_| {
                    Err(tr(
                        lang,
                        "La suppression a planté (voir la console).",
                        "Delete crashed (see console).",
                    )
                    .to_string())
                });
                results.push((uid, email, result));
            }
            let _ = tx.send(BulkDeleteMsg { results });
        });
    }

    fn finish_bulk_delete(&mut self, msg: BulkDeleteMsg) {
        self.is_deleting = false;
        self.bulk_delete_rx = None;
        let mut ok = 0usize;
        let mut err_msg: Option<String> = None;
        for (uid, account, result) in msg.results {
            match result {
                Ok(_) => {
                    ok += 1;
                    let same_account = self
                        .inbox_account
                        .as_deref()
                        .is_some_and(|a| a.eq_ignore_ascii_case(&account));
                    if self.all_accounts_mode || same_account {
                        remove_deleted_mail_entries(
                            &mut self.inbox,
                            &mut self.mail_account_map,
                            uid,
                            &account,
                            self.inbox_account.as_deref(),
                        );
                    }
                }
                Err(e) => {
                    if err_msg.is_none() {
                        err_msg = Some(e);
                    }
                }
            }
        }
        self.selected_mail = 0;
        self.inbox_images_dirty = true;
        self.clear_multi_select();
        if let Some(e) = err_msg {
            self.is_error = true;
            self.status = if ok > 0 {
                i18n::bulk_delete_partial(self.lang, ok, &e)
            } else {
                i18n::bulk_delete_failed(self.lang, &e)
            };
        } else {
            self.is_error = false;
            self.status = i18n::bulk_delete_ok(self.lang, ok);
        }
    }


    fn start_reply(&mut self) {
        let Some(mail) = self.inbox.get(self.selected_mail).cloned() else {
            return;
        };
        let draft = build_reply_draft(&mail.parsed);
        self.compose = ComposeDraft {
            to: draft.to,
            subject: draft.subject,
            body: draft.body,
            in_reply_to: draft.in_reply_to,
            references: draft.references,
            attachments: Vec::new(),
        };
        self.compose_error = None;
        self.compose_return = Page::Message;
        self.compose_is_reply = true;
        self.page = Page::Compose;
    }

    fn start_new_message(&mut self) {
        self.compose = ComposeDraft::default();
        self.compose_error = None;
        self.attach_path_input.clear();
        self.compose_return = Page::Inbox;
        self.compose_is_reply = false;
        self.page = Page::Compose;
    }

    fn add_attachment_bytes(&mut self, filename: String, bytes: Vec<u8>) {
        let total: usize = self.compose.attachments.iter().map(|a| a.bytes.len()).sum();
        if let Err(err) = check_attachment_budget(total, bytes.len()) {
            self.compose_error = Some(err);
            return;
        }
        let name = sanitize_filename(&filename);
        let mime_type = guess_mime(&name).to_string();
        self.compose.attachments.push(OutgoingAttachment {
            filename: name,
            mime_type,
            bytes,
        });
        self.compose_error = None;
    }

    fn add_attachment_from_path(&mut self, path: &Path) {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_else(|| tr(self.lang, "fichier", "file"))
            .to_string();
        let meta = match fs::metadata(path) {
            Ok(m) => m,
            Err(err) => {
                self.compose_error = Some(i18n::cannot_read_path(
                    self.lang,
                    &path.display().to_string(),
                    &err.to_string(),
                ));
                return;
            }
        };
        if !meta.is_file() {
            self.compose_error = Some(i18n::not_a_file(self.lang, &path.display().to_string()));
            return;
        }
        let total: usize = self.compose.attachments.iter().map(|a| a.bytes.len()).sum();
        if let Err(err) = check_attachment_budget(total, meta.len() as usize) {
            self.compose_error = Some(err);
            return;
        }
        match fs::read(path) {
            Ok(bytes) => self.add_attachment_bytes(name, bytes),
            Err(err) => {
                self.compose_error = Some(i18n::cannot_read_path(
                    self.lang,
                    &path.display().to_string(),
                    &err.to_string(),
                ));
            }
        }
    }

    fn pick_attachments(&mut self) {
        let mut dialog = rfd::FileDialog::new();
        if let Some(dir) = dirs::download_dir() {
            dialog = dialog.set_directory(dir);
        }
        if let Some(paths) = dialog.pick_files() {
            for p in paths {
                self.add_attachment_from_path(&p);
            }
        }
    }

    fn add_attachment_from_typed_path(&mut self) {
        let raw = self
            .attach_path_input
            .trim()
            .trim_matches(['"', '\''])
            .to_string();
        if raw.is_empty() {
            return;
        }
        let path = if let Some(rest) = raw.strip_prefix("~/") {
            dirs::home_dir()
                .map(|h| h.join(rest))
                .unwrap_or_else(|| PathBuf::from(&raw))
        } else {
            PathBuf::from(&raw)
        };
        let before = self.compose.attachments.len();
        self.add_attachment_from_path(&path);
        if self.compose.attachments.len() > before {
            self.attach_path_input.clear();
        }
    }

    fn start_send(&mut self) {
        if self.is_sending {
            return;
        }
        let to = self.compose.to.trim().to_string();
        if !to.contains('@') {
            self.compose_error = Some(
                tr(
                    self.lang,
                    "Destinataire invalide : renseigne une adresse e-mail.",
                    "Invalid recipient: enter an email address.",
                )
                .to_string(),
            );
            return;
        }
        let Some(account) = self.current_account() else {
            self.compose_error = Some(
                tr(
                    self.lang,
                    "Aucun compte configuré pour envoyer.",
                    "No account configured to send.",
                )
                .to_string(),
            );
            return;
        };

        let mail = OutgoingMail {
            to,
            subject: self.compose.subject.clone(),
            body: self.compose.body.clone(),
            in_reply_to: self.compose.in_reply_to.clone(),
            references: self.compose.references.clone(),
            attachments: self.compose.attachments.clone(),
        };

        let (tx, rx) = mpsc::channel();
        self.send_rx = Some(rx);
        self.is_sending = true;
        self.compose_error = None;
        self.is_error = false;
        let lang = self.lang;
        self.status = tr(lang, "Envoi en cours...", "Sending...").to_string();

        thread::spawn(move || {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                send_mail(&account, &mail)
            }));
            let result = outcome.unwrap_or_else(|_| {
                Err(tr(
                    lang,
                    "L'envoi a planté (voir la console).",
                    "Send crashed (see console).",
                )
                .to_string())
            });
            let _ = tx.send(result);
        });
    }

    fn open_pdf(&mut self, name: String, bytes: Vec<u8>) {
        if self.active_click_blocked() {
            return;
        }
        match pdfview::inspect(&bytes) {
            Ok(info) => {
                self.pdf_generation += 1;
                let n = info.page_sizes.len();
                self.pdf = Some(PdfViewState {
                    name,
                    bytes: Arc::new(bytes),
                    sizes: info.page_sizes,
                    truncated: info.truncated,
                    textures: (0..n).map(|_| None).collect(),
                    pending: vec![None; n],
                    errors: vec![None; n],
                    zoom: 1.0,
                    generation: self.pdf_generation,
                });
                self.pdf_return = self.page;
                self.page = Page::PdfViewer;
                self.status.clear();
            }
            Err(err) => {
                self.status = i18n::cannot_display_pdf(self.lang, &name, &err);
                self.is_error = true;
            }
        }
    }

    fn open_image(
        &mut self,
        name: String,
        texture: egui::TextureHandle,
        bytes: Option<Arc<Vec<u8>>>,
        mime_type: String,
    ) {
        if self.active_click_blocked() {
            return;
        }
        self.image_view = Some(ImageViewState {
            name,
            texture,
            bytes,
            mime_type,
            zoom: 1.0,
        });
        self.image_return = self.page;
        self.page = Page::ImageViewer;
    }

    fn close_image(&mut self) {
        self.image_view = None;
        self.page = self.image_return;
    }

    fn render_image_viewer(&mut self, ui: &mut egui::Ui) {
        let view_w = ui.available_width();
        let view_h = ui.available_height();
        let zoom_delta = ui.input(|i| i.zoom_delta());

        let Some(st) = self.image_view.as_mut() else {
            self.page = self.image_return;
            return;
        };
        if (zoom_delta - 1.0).abs() > 0.001 {
            st.zoom = (st.zoom * zoom_delta).clamp(1.0, 6.0);
        }

        let natural = st.texture.resolution_vec2();
        let fit = (view_w / natural.x.max(1.0)).min(view_h / natural.y.max(1.0));
        let size = natural * fit * st.zoom;
        let texture_id = st.texture.id();

        egui::ScrollArea::both()
            .id_salt("image_viewer_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let pad_x = ((view_w - size.x) / 2.0).max(0.0);
                let pad_y = ((view_h - size.y) / 2.0).max(0.0);
                ui.add_space(pad_y);
                ui.horizontal(|ui| {
                    ui.add_space(pad_x);
                    ui.add(egui::Image::from_texture((texture_id, size)));
                });
                ui.add_space(pad_y);
            });
    }

    fn close_pdf(&mut self) {
        self.pdf = None;
        self.page = self.pdf_return;
    }

    fn poll_pdf(&mut self, ctx: &egui::Context) {
        while let Ok(job) = self.pdf_rx.try_recv() {
            let Some(st) = self.pdf.as_mut() else {
                continue;
            };
            if job.generation != st.generation || job.page >= st.textures.len() {
                continue;
            }
            st.pending[job.page] = None;
            match job.result {
                Ok(img) => {
                    let color = egui::ColorImage::from_rgba_premultiplied(
                        [img.width, img.height],
                        &img.rgba,
                    );
                    let tex = ctx.load_texture(
                        format!("pdf{}_{}_{}", job.generation, job.page, job.pixel_width),
                        color,
                        egui::TextureOptions::LINEAR,
                    );
                    st.textures[job.page] = Some((tex, job.pixel_width));
                    st.errors[job.page] = None;
                }
                Err(err) => st.errors[job.page] = Some(err),
            }
            ctx.request_repaint();
        }
    }

    fn request_pdf_page(&mut self, page: usize, pixel_width: u32) {
        let Some(st) = self.pdf.as_mut() else {
            return;
        };
        if st.pending[page].is_some() {
            return;
        }
        st.pending[page] = Some(pixel_width);
        let bytes = Arc::clone(&st.bytes);
        let tx = self.pdf_tx.clone();
        let generation = st.generation;
        thread::spawn(move || {
            let result = pdfview::render_page(&bytes, page, pixel_width);
            let _ = tx.send(PdfJobResult {
                generation,
                page,
                pixel_width,
                result,
            });
        });
    }

    fn render_pdf_viewer(&mut self, ui: &mut egui::Ui) {
        let ppp = ui.ctx().pixels_per_point();
        let view_w = ui.available_width();

        let zoom_delta = ui.input(|i| i.zoom_delta());
        if let Some(st) = self.pdf.as_mut() {
            if (zoom_delta - 1.0).abs() > 0.001 {
                st.zoom = (st.zoom * zoom_delta).clamp(1.0, 4.0);
            }
        } else {
            self.page = self.pdf_return;
            return;
        }

        let mut to_request: Vec<(usize, u32)> = Vec::new();

        if let Some(st) = self.pdf.as_mut() {
            let zoom = st.zoom;
            let page_w = (view_w - 2.0) * zoom;

            egui::ScrollArea::both()
                .id_salt(("pdf_scroll", st.generation))
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 10.0;
                    if st.truncated {
                        ui.label(
                            RichText::new(i18n::pdf_truncated(self.lang, pdfview::MAX_PAGES))
                            .size(12.0)
                            .color(pal::TEXT_DIM),
                        );
                    }

                    let loaded = st.textures.iter().filter(|t| t.is_some()).count();
                    for i in 0..st.sizes.len() {
                        let (w_pt, h_pt) = st.sizes[i];
                        let page_h = page_w * h_pt / w_pt.max(1.0);
                        let (rect, _) = ui.allocate_exact_size(
                            egui::vec2(page_w, page_h),
                            egui::Sense::hover(),
                        );
                        let visible = ui.is_rect_visible(rect);

                        if !visible && loaded > 4 {
                            st.textures[i] = None;
                        }

                        ui.painter().rect_filled(rect, 2.0, Color32::WHITE);

                        if !visible {
                            continue;
                        }

                        let wanted_px = ((page_w * ppp).round() as u32)
                            .clamp(400, pdfview::MAX_PIXEL_WIDTH);
                        match &st.textures[i] {
                            Some((tex, px)) => {
                                ui.painter().image(
                                    tex.id(),
                                    rect,
                                    egui::Rect::from_min_max(
                                        egui::pos2(0.0, 0.0),
                                        egui::pos2(1.0, 1.0),
                                    ),
                                    Color32::WHITE,
                                );
                                if (*px as f32) < wanted_px as f32 * 0.75
                                    && st.pending[i].is_none()
                                    && st.errors[i].is_none()
                                {
                                    to_request.push((i, wanted_px));
                                }
                            }
                            None => {
                                if let Some(err) = &st.errors[i] {
                                    ui.painter().text(
                                        rect.center(),
                                        egui::Align2::CENTER_CENTER,
                                        err,
                                        egui::FontId::proportional(13.0),
                                        Color32::from_rgb(160, 60, 60),
                                    );
                                } else {
                                    ui.painter().text(
                                        rect.center(),
                                        egui::Align2::CENTER_CENTER,
                                        tr(self.lang, "Chargement de la page...", "Loading page..."),
                                        egui::FontId::proportional(13.0),
                                        Color32::from_rgb(120, 120, 120),
                                    );
                                    if st.pending[i].is_none() {
                                        to_request.push((i, wanted_px));
                                    }
                                }
                            }
                        }
                    }
                    ui.add_space(16.0);
                });
        }

        for (page, px) in to_request {
            self.request_pdf_page(page, px);
        }
    }

    fn poll_background_ops(&mut self, ctx: &egui::Context) {
        self.poll_pdf(ctx);
        self.poll_url_open(ctx);
        if let Some(rx) = &self.delete_rx {
            match rx.try_recv() {
                Ok(msg) => self.finish_delete(msg),
                Err(TryRecvError::Empty) => ctx.request_repaint(),
                Err(TryRecvError::Disconnected) => {
                    self.is_deleting = false;
                    self.delete_rx = None;
                    self.status = tr(
                        self.lang,
                        "La suppression s'est interrompue de façon inattendue.",
                        "Delete stopped unexpectedly.",
                    )
                    .to_string();
                    self.is_error = true;
                }
            }
        }
        if let Some(rx) = &self.bulk_delete_rx {
            match rx.try_recv() {
                Ok(msg) => self.finish_bulk_delete(msg),
                Err(TryRecvError::Empty) => ctx.request_repaint(),
                Err(TryRecvError::Disconnected) => {
                    self.is_deleting = false;
                    self.bulk_delete_rx = None;
                    self.status = tr(self.lang, "Suppression multiple interrompue.", "Bulk delete interrupted.").to_string();
                    self.is_error = true;
                }
            }
        }

        if let Some(rx) = &self.send_rx {
            match rx.try_recv() {
                Ok(Ok(())) => {
                    self.is_sending = false;
                    self.send_rx = None;
                    self.compose_error = None;
                    self.is_error = false;
                    self.status = tr(self.lang, "Message envoyé", "Message sent").to_string();
                    self.compose = ComposeDraft::default();
                    self.page = if self.compose_return == Page::Message
                        && self.inbox.get(self.selected_mail).is_some()
                    {
                        Page::Message
                    } else if self.compose_return == Page::Inspector {
                        Page::Inspector
                    } else {
                        Page::Inbox
                    };
                }
                Ok(Err(err)) => {
                    eprintln!("[SMTP][ERREUR] {err}");
                    self.is_sending = false;
                    self.send_rx = None;
                    self.compose_error = Some(err.clone());
                    self.status = err;
                    self.is_error = true;
                }
                Err(TryRecvError::Empty) => ctx.request_repaint(),
                Err(TryRecvError::Disconnected) => {
                    self.is_sending = false;
                    self.send_rx = None;
                    self.compose_error = Some(
                        tr(
                            self.lang,
                            "L'envoi s'est interrompu de façon inattendue.",
                            "Send stopped unexpectedly.",
                        )
                        .to_string(),
                    );
                    self.is_error = true;
                }
            }
        }
    }

    fn select_account_and_sync(&mut self, idx: usize) {
        if idx >= self.accounts.len() {
            return;
        }
        self.cancel_imap_sync();
        self.clear_multi_select();
        self.all_accounts_mode = false;
        self.selected_account = idx;
        self.draft = self.accounts[idx].clone();
        let _ = self.persist_config();
        self.inbox.clear();
        self.inbox_scroll.reset_all();
        self.message_scroll.reset_all();
        self.mail_account_map.clear();
        self.selected_mail = 0;
        self.inbox_images_dirty = true;
        self.page = Page::Inbox;
        self.start_imap_sync();
    }

    fn render_topbar(&mut self, ui: &mut egui::Ui) {
        let page = self.page;

        if self.status != self.status_shown {
            self.status_shown = self.status.clone();
            self.status_changed = Instant::now();
            self.status_expires_at = None;
        }

        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            match page {
                Page::Inbox => {
                    if self.multi_select {
                        let n = self.selected_indices.len();
                        if icon_button(ui, Icon::Back, true)
                            .on_hover_text(tr(
                                self.lang,
                                "Annuler la sélection",
                                "Cancel selection",
                            ))
                            .clicked()
                        {
                            self.clear_multi_select();
                        }
                        ui.label(
                            RichText::new(i18n::selected_count(self.lang, n))
                                .size(16.0)
                                .strong(),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let can_del = n > 0 && !self.is_deleting;
                            if icon_button(ui, Icon::Trash, can_del)
                                .on_hover_text(tr(
                                    self.lang,
                                    "Supprimer la sélection",
                                    "Delete selection",
                                ))
                                .clicked()
                            {
                                self.confirm_bulk_delete = true;
                            }
                            if ui
                                .add_enabled(
                                    !self.inbox.is_empty(),
                                    egui::Button::new(
                                        RichText::new(tr(self.lang, "Tout", "All")).size(13.0),
                                    ),
                                )
                                .on_hover_text(tr(self.lang, "Tout sélectionner", "Select all"))
                                .clicked()
                            {
                                self.selected_indices = (0..self.inbox.len()).collect();
                                self.multi_select = true;
                            }
                        });
                    } else {
                    let mut chosen: Option<usize> = None;
                    let mut select_all = false;
                    let mut open_accounts = false;

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let more = icon_button(ui, Icon::More, true);
                        egui::Popup::menu(&more)
                            .align(egui::RectAlign::BOTTOM_END)
                            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                            .show(|ui| {
                                ui.set_min_width(220.0);
                                if ui.button(tr(self.lang, "Comptes", "Accounts")).clicked() {
                                    self.page = Page::Accounts;
                                    ui.close();
                                }
                                if ui
                                    .button(tr(
                                        self.lang,
                                        "Sélection multiple",
                                        "Multi-select",
                                    ))
                                    .clicked()
                                {
                                    self.multi_select = true;
                                    self.selected_indices.clear();
                                    self.avatar_hold = None;
                                    ui.close();
                                }
                                ui.separator();
                                let vk_label = match self.vk_mode {
                                    VkMode::Auto => tr(
                                        self.lang,
                                        "Clavier à l'écran : auto",
                                        "On-screen keyboard: auto",
                                    ),
                                    VkMode::Always => tr(
                                        self.lang,
                                        "Clavier à l'écran : toujours",
                                        "On-screen keyboard: always",
                                    ),
                                    VkMode::Never => tr(
                                        self.lang,
                                        "Clavier à l'écran : jamais",
                                        "On-screen keyboard: never",
                                    ),
                                };
                                if ui.button(vk_label).clicked() {
                                    self.vk_mode = match self.vk_mode {
                                        VkMode::Auto => VkMode::Always,
                                        VkMode::Always => VkMode::Never,
                                        VkMode::Never => VkMode::Auto,
                                    };
                                }
                                ui.separator();
                                ui.menu_button(
                                    tr(self.lang, "Vérification auto", "Auto-check"),
                                    |ui| {
                                        for (secs, label) in [
                                            (0u64, tr(self.lang, "Désactivée", "Disabled")),
                                            (60, "1 min"),
                                            (180, "3 min"),
                                            (300, "5 min"),
                                            (600, "10 min"),
                                            (900, "15 min"),
                                            (1800, "30 min"),
                                        ] {
                                            if ui
                                                .selectable_value(
                                                    &mut self.poll_interval_secs,
                                                    secs,
                                                    label,
                                                )
                                                .clicked()
                                            {
                                                self.last_auto_check = Instant::now();
                                                self.save_poll_interval();
                                                ui.close();
                                            }
                                        }
                                    },
                                );
                                ui.menu_button(tr(self.lang, "Langue", "Language"), |ui| {
                                    let mut new_pref: Option<LangPref> = None;
                                    for (pref, label) in [
                                        (LangPref::Auto, i18n::lang_auto_label(self.lang)),
                                        (LangPref::Fr, "Français"),
                                        (LangPref::En, "English"),
                                    ] {
                                        if ui
                                            .selectable_label(self.lang_pref == pref, label)
                                            .clicked()
                                        {
                                            new_pref = Some(pref);
                                            ui.close();
                                        }
                                    }
                                    if let Some(pref) = new_pref {
                                        self.set_lang_pref(pref);
                                    }
                                });
                                ui.separator();
                                ui.label(
                                    RichText::new(tr(
                                        self.lang,
                                        "Taille de l'interface",
                                        "UI scale",
                                    ))
                                    .size(12.0)
                                    .color(pal::TEXT_DIM),
                                );
                                ui.horizontal(|ui| {
                                    let mut changed = false;
                                    if ui.button("  A-  ").clicked() {
                                        self.ui_scale_user =
                                            (self.ui_scale_user / 1.15).clamp(0.5, 3.0);
                                        changed = true;
                                    }
                                    if ui.button("Auto").clicked() {
                                        self.ui_scale_user = 1.0;
                                        changed = true;
                                    }
                                    if ui.button("  A+  ").clicked() {
                                        self.ui_scale_user =
                                            (self.ui_scale_user * 1.15).clamp(0.5, 3.0);
                                        changed = true;
                                    }
                                    if changed {
                                        let _ = self.persist_config();
                                    }
                                });
                            });

                        if icon_button(ui, Icon::Compose, !self.accounts.is_empty())
                            .on_hover_text(tr(self.lang, "Nouveau message", "New message"))
                            .clicked()
                        {
                            self.start_new_message();
                        }

                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            let selected_text = if self.all_accounts_mode {
                                tr(self.lang, "Tous les comptes", "All accounts").to_string()
                            } else {
                                self.accounts
                                    .get(self.selected_account)
                                    .map(|a| a.email.clone())
                                    .unwrap_or_else(|| {
                                        tr(self.lang, "Aucune boîte", "No account").to_string()
                                    })
                            };
                            egui::ComboBox::from_id_salt("account_picker")
                                .selected_text(RichText::new(selected_text).size(15.0).strong())
                                .width((ui.available_width() - 8.0).max(90.0))
                                .show_ui(ui, |ui| {
                                    if self.accounts.len() > 1
                                        && ui
                                            .selectable_label(
                                                self.all_accounts_mode,
                                                tr(self.lang, "Tous les comptes", "All accounts"),
                                            )
                                            .clicked()
                                    {
                                        select_all = true;
                                    }
                                    if self.accounts.len() > 1 {
                                        ui.separator();
                                    }
                                    for (i, acc) in self.accounts.iter().enumerate() {
                                        if ui
                                            .selectable_label(
                                                !self.all_accounts_mode
                                                    && i == self.selected_account,
                                                &acc.email,
                                            )
                                            .clicked()
                                        {
                                            chosen = Some(i);
                                        }
                                    }
                                    ui.separator();
                                    if ui
                                        .selectable_label(
                                            false,
                                            tr(
                                                self.lang,
                                                "Gérer les comptes...",
                                                "Manage accounts...",
                                            ),
                                        )
                                        .clicked()
                                    {
                                        open_accounts = true;
                                    }
                                });
                        });
                    });

                    if select_all {
                        if !self.all_accounts_mode {
                            self.cancel_imap_sync();
                        }
                        self.sync_all_accounts();
                    }
                    if let Some(i) = chosen {
                        self.select_account_and_sync(i);
                    }
                    if open_accounts {
                        self.page = Page::Accounts;
                    }
                    } // else !multi_select
                }
                Page::Message => {
                    if icon_button(ui, Icon::Back, true)
                        .on_hover_text(tr(self.lang, "Retour", "Back"))
                        .clicked()
                    {
                        self.page = Page::Inbox;
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let current = self.inbox.get(self.selected_mail).cloned();
                        let can_delete =
                            current.as_ref().is_some_and(|m| m.uid.is_some()) && !self.is_deleting;
                        let can_reply = current
                            .as_ref()
                            .is_some_and(|m| !m.parsed.from_email.is_empty())
                            && !self.accounts.is_empty();

                        let more = icon_button(ui, Icon::More, true);
                        egui::Popup::menu(&more)
                            .align(egui::RectAlign::BOTTOM_END)
                            .show(|ui| {
                                ui.set_min_width(230.0);
                                let Some(current) = current.clone() else {
                                    return;
                                };
                                if ui
                                    .button(tr(
                                        self.lang,
                                        "Ouvrir dans le navigateur",
                                        "Open in browser",
                                    ))
                                    .clicked()
                                {
                                    ui.close();
                                    self.open_html_in_browser(ui.ctx(), &current.raw_bytes);
                                }
                                let toggle = if self.show_raw_in_inbox {
                                    tr(self.lang, "Afficher le message", "Show message")
                                } else {
                                    tr(self.lang, "Voir la source .eml", "View .eml source")
                                };
                                if ui.button(toggle).clicked() {
                                    self.show_raw_in_inbox = !self.show_raw_in_inbox;
                                    ui.close();
                                }
                                if ui
                                    .button(tr(
                                        self.lang,
                                        "Ouvrir dans l'inspecteur",
                                        "Open in inspector",
                                    ))
                                    .clicked()
                                {
                                    self.raw_input = current.raw_text.clone();
                                    self.inspector_raw_bytes = current.raw_bytes.clone();
                                    self.parsed = current.parsed.clone();
                                    self.inspector_images_dirty = true;
                                    self.page = Page::Inspector;
                                    ui.close();
                                }
                                ui.separator();
                                if ui
                                    .checkbox(
                                        &mut self.auto_load_remote_images,
                                        tr(
                                            self.lang,
                                            "Charger les images externes",
                                            "Load remote images",
                                        ),
                                    )
                                    .changed()
                                {
                                    let _ = self.persist_config();
                                    if self.auto_load_remote_images {
                                        self.inbox_images_dirty = true;
                                    }
                                }
                            });

                        if icon_button(ui, Icon::Trash, can_delete)
                            .on_hover_text(tr(self.lang, "Supprimer", "Delete"))
                            .clicked()
                        {
                            self.confirm_delete = true;
                        }
                        if icon_button(ui, Icon::Reply, can_reply)
                            .on_hover_text(tr(self.lang, "Répondre", "Reply"))
                            .clicked()
                        {
                            self.start_reply();
                        }
                    });
                }
                Page::Compose => {
                    if icon_button(ui, Icon::Back, true)
                        .on_hover_text(tr(self.lang, "Annuler", "Cancel"))
                        .clicked()
                    {
                        self.page = self.compose_return;
                    }
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(if self.compose_is_reply {
                            tr(self.lang, "Réponse", "Reply")
                        } else {
                            tr(self.lang, "Nouveau message", "New message")
                        })
                        .size(16.0)
                        .strong()
                        .color(pal::TEXT),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add_space(4.0);
                        let label = if self.is_sending {
                            tr(self.lang, "Envoi...", "Sending...")
                        } else {
                            tr(self.lang, "Envoyer", "Send")
                        };
                        if ui
                            .add_enabled(
                                !self.is_sending,
                                egui::Button::new(
                                    RichText::new(label)
                                        .strong()
                                        .size(14.0)
                                        .color(Color32::WHITE),
                                )
                                .fill(pal::ACCENT_BG)
                                .stroke(Stroke::NONE)
                                .corner_radius(CornerRadius::same(18))
                                .min_size(egui::vec2(96.0, 36.0)),
                            )
                            .clicked()
                        {
                            self.start_send();
                        }
                    });
                }
                Page::ImageViewer => {
                    if icon_button(ui, Icon::Back, true)
                        .on_hover_text(tr(self.lang, "Retour", "Back"))
                        .clicked()
                    {
                        self.close_image();
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let mut save: Option<MailAttachment> = None;
                        if let Some(st) = self.image_view.as_mut() {
                            if let Some(bytes) = &st.bytes {
                                if ui
                                    .add(egui::Button::new(
                                        RichText::new(tr(self.lang, "Enregistrer", "Save"))
                                            .size(13.5),
                                    ))
                                    .clicked()
                                {
                                    save = Some(MailAttachment {
                                        filename: st.name.clone(),
                                        mime_type: st.mime_type.clone(),
                                        content_id: None,
                                        bytes: (**bytes).clone(),
                                    });
                                }
                            }
                            if ui
                                .add(egui::Button::new("+").min_size(egui::vec2(36.0, 32.0)))
                                .clicked()
                            {
                                st.zoom = (st.zoom * 1.25).clamp(1.0, 6.0);
                            }
                            if ui
                                .add(egui::Button::new("-").min_size(egui::vec2(36.0, 32.0)))
                                .clicked()
                            {
                                st.zoom = (st.zoom / 1.25).clamp(1.0, 6.0);
                            }
                            let name = st.name.clone();
                            ui.with_layout(
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.add_space(4.0);
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(name).size(14.0).strong().color(pal::TEXT),
                                        )
                                        .truncate(),
                                    );
                                },
                            );
                        }
                        if let Some(att) = save {
                            self.save_attachment(&att);
                        }
                    });
                }
                Page::PdfViewer => {
                    if icon_button(ui, Icon::Back, true)
                        .on_hover_text(tr(self.lang, "Retour", "Back"))
                        .clicked()
                    {
                        self.close_pdf();
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let mut save: Option<MailAttachment> = None;
                        if let Some(st) = self.pdf.as_mut() {
                            if let Some(bytes) = Some(&st.bytes) {
                                if ui
                                    .add(egui::Button::new(
                                        RichText::new(tr(self.lang, "Enregistrer", "Save"))
                                            .size(13.5),
                                    ))
                                    .clicked()
                                {
                                    save = Some(MailAttachment {
                                        filename: st.name.clone(),
                                        mime_type: "application/pdf".to_string(),
                                        content_id: None,
                                        bytes: (**bytes).clone(),
                                    });
                                }
                            }
                            if ui
                                .add(egui::Button::new("+").min_size(egui::vec2(36.0, 32.0)))
                                .clicked()
                            {
                                st.zoom = (st.zoom * 1.25).clamp(1.0, 4.0);
                            }
                            if ui
                                .add(egui::Button::new("-").min_size(egui::vec2(36.0, 32.0)))
                                .clicked()
                            {
                                st.zoom = (st.zoom / 1.25).clamp(1.0, 4.0);
                            }
                            let name = st.name.clone();
                            ui.with_layout(
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.add_space(4.0);
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(name).size(14.0).strong().color(pal::TEXT),
                                        )
                                        .truncate(),
                                    );
                                },
                            );
                        }
                        if let Some(att) = save {
                            self.save_attachment(&att);
                        }
                    });
                }
                Page::Accounts | Page::Inspector => {
                    if icon_button(ui, Icon::Back, true)
                        .on_hover_text(tr(self.lang, "Retour", "Back"))
                        .clicked()
                    {
                        self.page = Page::Inbox;
                    }
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(if page == Page::Accounts {
                            tr(self.lang, "Comptes", "Accounts")
                        } else {
                            tr(self.lang, "Inspecteur .eml", ".eml Inspector")
                        })
                        .size(16.0)
                        .strong()
                        .color(pal::TEXT),
                    );
                }
            }
        });

        let busy = self.is_syncing || self.is_deleting || self.is_sending;
        let recent = self.status_changed.elapsed() < Duration::from_secs(6);
        if !self.status.is_empty() && (recent || self.is_error || busy) {
            let color = if self.is_error {
                pal::DANGER
            } else if busy {
                Color32::from_rgb(232, 196, 90)
            } else {
                pal::TEXT_DIM
            };
            let resp = ui.add(
                egui::Label::new(RichText::new(&self.status).size(11.5).color(color))
                    .truncate()
                    .sense(egui::Sense::click()),
            );
            if resp.clicked() {
                self.clear_status();
            }
            if recent && !busy && !self.is_error && self.status_expires_at.is_none() {
                ui.ctx().request_repaint_after(Duration::from_millis(1000));
            }
        }

        ui.add_space(2.0);
        ui.add(egui::Separator::default().spacing(4.0));
    }

    fn render_inbox(&mut self, ui: &mut egui::Ui) {
        if self.confirm_bulk_delete {
            let n = self.selected_indices.len();
            Frame::new()
                .fill(Color32::from_rgb(58, 28, 32))
                .stroke(Stroke::new(1.0, Color32::from_rgb(160, 70, 78)))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(Margin::same(12))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        RichText::new(i18n::confirm_delete_many(self.lang, n))
                            .size(15.0)
                            .strong()
                            .color(Color32::from_rgb(254, 226, 226)),
                    );
                    ui.add(egui::Label::new(
                        RichText::new(tr(
                            self.lang,
                            "Ils seront déplacés vers la Corbeille du serveur, ou supprimés définitivement si le compte n'en a pas.",
                            "They will be moved to the server's Trash folder, or permanently deleted if none exists.",
                        ))
                        .size(12.5)
                        .color(Color32::from_rgb(240, 200, 204)),
                    ));
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        let w = (ui.available_width() - 8.0) / 2.0;
                        if ui
                            .add(
                                egui::Button::new(tr(self.lang, "Annuler", "Cancel"))
                                    .min_size(egui::vec2(w, 40.0)),
                            )
                            .clicked()
                        {
                            self.confirm_bulk_delete = false;
                        }
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new(tr(self.lang, "Supprimer", "Delete"))
                                        .strong()
                                        .color(Color32::WHITE),
                                )
                                .fill(Color32::from_rgb(170, 52, 62))
                                .min_size(egui::vec2(w, 40.0)),
                            )
                            .clicked()
                        {
                            self.start_bulk_delete();
                        }
                    });
                });
            ui.add_space(8.0);
        }

        let mut dismiss_error = false;
        if let Some(err) = &self.last_sync_error {
            Frame::new()
                .fill(Color32::from_rgb(48, 22, 26))
                .stroke(Stroke::new(1.0, Color32::from_rgb(200, 72, 72)))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(Margin::same(12))
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(tr(
                                self.lang,
                                "Erreur de synchronisation IMAP :",
                                "IMAP sync error:",
                            ))
                            .strong()
                            .color(Color32::from_rgb(252, 165, 165)),
                        );
                        ui.add(
                            egui::Label::new(
                                RichText::new(err).color(Color32::from_rgb(254, 226, 226)),
                            )
                            .wrap(),
                        );
                        if ui.small_button(tr(self.lang, "Fermer", "Close")).clicked() {
                            dismiss_error = true;
                        }
                    });
                });
            ui.add_space(10.0);
        }
        if dismiss_error {
            self.last_sync_error = None;
        }

        let mut dismiss_warning = false;
        if let Some(warn) = &self.last_sync_warning {
            Frame::new()
                .fill(Color32::from_rgb(52, 42, 16))
                .stroke(Stroke::new(1.0, Color32::from_rgb(202, 160, 40)))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(Margin::same(12))
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(tr(
                                self.lang,
                                "Synchronisation partielle :",
                                "Partial sync:",
                            ))
                            .strong()
                            .color(Color32::from_rgb(250, 214, 120)),
                        );
                        ui.add(
                            egui::Label::new(
                                RichText::new(warn).color(Color32::from_rgb(254, 243, 199)),
                            )
                            .wrap(),
                        );
                        if ui.small_button(tr(self.lang, "Fermer", "Close")).clicked() {
                            dismiss_warning = true;
                        }
                    });
                });
            ui.add_space(10.0);
        }
        if dismiss_warning {
            self.last_sync_warning = None;
        }

        if self.inbox.is_empty() {
            ui.add_space(24.0);
            if self.is_syncing {
                ui.vertical_centered(|ui| {
                    ui.spinner();
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new(tr(
                            self.lang,
                            "Chargement de la boîte...",
                            "Loading mailbox...",
                        ))
                        .size(14.0)
                        .color(Color32::from_rgb(148, 160, 184)),
                    );
                });
            } else if self.accounts.is_empty() {
                ui.vertical_centered(|ui| {
                    ui.label(
                        RichText::new(tr(
                            self.lang,
                            "Aucune boîte configurée.",
                            "No account configured.",
                        ))
                        .size(15.0)
                        .color(Color32::from_rgb(148, 160, 184)),
                    );
                    ui.add_space(10.0);
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(tr(
                                    self.lang,
                                    "Ajouter un compte",
                                    "Add an account",
                                ))
                                .size(15.0),
                            )
                            .min_size(egui::vec2(200.0, 44.0)),
                        )
                        .clicked()
                    {
                        self.page = Page::Accounts;
                    }
                });
            } else {
                ui.vertical_centered(|ui| {
                    ui.label(
                        RichText::new(tr(
                            self.lang,
                            "Aucun message. Tire vers le bas pour actualiser.",
                            "No messages. Pull down to refresh.",
                        ))
                        .size(14.0)
                        .color(Color32::from_rgb(148, 160, 184)),
                    );
                });
            }
            return;
        }

        if self.ptr_pull_distance > 1.0 && !self.is_syncing {
            let ratio = (self.ptr_pull_distance / PTR_THRESHOLD).clamp(0.0, 1.0);
            let label = if self.ptr_armed {
                tr(self.lang, "Relâchez pour actualiser", "Release to refresh")
            } else {
                tr(
                    self.lang,
                    "Tirez vers le bas pour actualiser",
                    "Pull down to refresh",
                )
            };
            Frame::new()
                .fill(pal::SURFACE)
                .stroke(Stroke::new(
                    1.0,
                    if self.ptr_armed {
                        pal::ACCENT
                    } else {
                        pal::HAIRLINE
                    },
                ))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(label)
                                .size(13.0)
                                .strong()
                                .color(if self.ptr_armed {
                                    pal::ACCENT
                                } else {
                                    pal::TEXT_DIM
                                }),
                        );
                        ui.with_layout(
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                ui.add(
                                    egui::ProgressBar::new(ratio)
                                        .desired_width(90.0)
                                        .show_percentage(),
                                );
                            },
                        );
                    });
                });
            ui.add_space(6.0);
        }

        let scroll_viewport = ui.available_rect_before_wrap();
        let scroll_frame =
            self.inbox_scroll
                .begin_frame(ui.ctx(), scroll_viewport, self.ptr_dragging);

        let mut scroll_area = egui::ScrollArea::vertical()
            .id_salt("inbox_list_scroll")
            .auto_shrink([false, false]);
        if self.ptr_dragging {
            scroll_area = scroll_area.vertical_scroll_offset(0.0);
        } else {
            scroll_area = self.inbox_scroll.apply_to(scroll_area, &scroll_frame);
        }
        let scroll_out = scroll_area.show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                let mut opened: Option<usize> = None;
                // Actions différées : on ne mute pas self pendant l'emprunt de inbox.
                let mut pending_enter: Option<usize> = None;
                let mut pending_toggle: Option<usize> = None;
                let mut pending_hold: Option<(usize, Instant, egui::Pos2)> = None;
                let mut clear_hold = false;
                let mut logos_to_queue: Vec<String> = Vec::new();
                let multi = self.multi_select;
                let pull = self.ptr_pull_distance;
                let block_click = self.inbox_scroll.blocks_click();
                let selected_indices = self.selected_indices.clone();
                let avatar_hold = self.avatar_hold;
                let hold_consumed = self.avatar_hold_consumed;
                let pointer_any_down = ui.input(|i| i.pointer.any_down());
                let inbox_len = self.inbox.len();

                for idx in 0..inbox_len {
                    let mail = &self.inbox[idx];
                    let subject = if mail.parsed.subject.trim().is_empty() {
                        tr(self.lang, "(Sans objet)", "(No subject)")
                    } else {
                        mail.parsed.subject.as_str()
                    };
                    let sender = sender_name(&mail.parsed.from);
                    let sender = if sender.is_empty() {
                        tr(self.lang, "Expéditeur inconnu", "Unknown sender").to_string()
                    } else {
                        sender
                    };
                    let preview = preview_of(&mail.parsed.text_body, 140);
                    let attachments_count = mail.parsed.attachments_count;
                    let date = format_mail_date_short(mail.parsed.date_ts, &mail.parsed.date);

                    let is_checked = selected_indices.contains(&idx);
                    let logo_urls = sender_logo_urls(&mail.parsed.from_email, &mail.parsed.from);
                    for url in &logo_urls {
                        if !self.remote_textures.contains_key(url)
                            && !self.loading_remote_urls.contains(url)
                            && !self.failed_remote_urls.contains_key(url)
                        {
                            logos_to_queue.push(url.clone());
                        }
                    }
                    // Première texture dispo parmi les candidates
                    let logo_tex = logo_urls
                        .iter()
                        .find_map(|u| self.remote_textures.get(u).map(|t| &t.handle));
                    let mut av_resp = None;
                    let row = Frame::new()
                        .inner_margin(Margin::symmetric(2, 11))
                        .fill(if is_checked {
                            Color32::from_rgba_unmultiplied(52, 96, 214, 40)
                        } else {
                            Color32::TRANSPARENT
                        })
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal_top(|ui| {
                                ui.spacing_mut().item_spacing.x = 12.0;
                                let av = if multi && is_checked {
                                    avatar_checked(ui, 40.0)
                                } else {
                                    avatar(ui, &sender, 40.0, logo_tex)
                                };
                                av_resp = Some(av);
                                let w = ui.available_width();
                                ui.vertical(|ui| {
                                    ui.set_width(w);
                                    ui.spacing_mut().item_spacing.y = 2.0;
                                    ui.horizontal(|ui| {
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                ui.label(
                                                    RichText::new(&date)
                                                        .size(11.5)
                                                        .color(pal::TEXT_DIM),
                                                );
                                                if attachments_count > 0 {
                                                    ui.label(
                                                        RichText::new("PJ")
                                                            .size(10.5)
                                                            .strong()
                                                            .color(pal::ACCENT),
                                                    );
                                                }
                                                ui.with_layout(
                                                    egui::Layout::left_to_right(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        ui.add(
                                                            egui::Label::new(
                                                                RichText::new(&sender)
                                                                    .size(15.0)
                                                                    .strong()
                                                                    .color(Color32::from_rgb(
                                                                        226, 232, 245,
                                                                    )),
                                                            )
                                                            .truncate(),
                                                        );
                                                    },
                                                );
                                            },
                                        );
                                    });
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(subject)
                                                .size(14.0)
                                                .color(Color32::from_rgb(208, 214, 228)),
                                        )
                                        .truncate(),
                                    );
                                    if !preview.is_empty() {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(preview)
                                                    .size(13.0)
                                                    .color(pal::TEXT_FAINT),
                                            )
                                            .truncate(),
                                        );
                                    }
                                });
                            });
                        })
                        .response
                        .interact(egui::Sense::click());

                    // Appui long sur la ligne (ou l'avatar) → multi-sélection.
                    // Annulé si le doigt bouge trop (scroll / pull-to-refresh).
                    let mut suppress_open = hold_consumed;
                    let press_on_row = row.is_pointer_button_down_on()
                        || av_resp.as_ref().is_some_and(|a| a.is_pointer_button_down_on());
                    let press_pos = row
                        .interact_pointer_pos()
                        .or_else(|| av_resp.as_ref().and_then(|a| a.interact_pointer_pos()));

                    if !hold_consumed && press_on_row && !block_click {
                        match avatar_hold {
                            Some((i, t, start_pos)) if i == idx => {
                                let moved = press_pos
                                    .map(|p| (p - start_pos).length())
                                    .unwrap_or(0.0);
                                if moved >= 14.0 {
                                    clear_hold = true;
                                } else if t.elapsed() >= Duration::from_millis(350) {
                                    pending_enter = Some(idx);
                                    suppress_open = true;
                                    ui.ctx().request_repaint();
                                } else {
                                    ui.ctx().request_repaint_after(Duration::from_millis(40));
                                }
                            }
                            _ => {
                                if let Some(pos) = press_pos {
                                    pending_hold = Some((idx, Instant::now(), pos));
                                    ui.ctx().request_repaint_after(Duration::from_millis(40));
                                }
                            }
                        }
                    } else if matches!(avatar_hold, Some((i, _, _)) if i == idx) {
                        clear_hold = true;
                    }

                    if multi {
                        if av_resp.as_ref().is_some_and(|a| a.clicked())
                            && !suppress_open
                            && !block_click
                        {
                            pending_toggle = Some(idx);
                            suppress_open = true;
                        }
                    }

                    if row.is_pointer_button_down_on() {
                        ui.painter()
                            .rect_filled(row.rect, 0.0, Color32::from_white_alpha(10));
                    } else if row.hovered() {
                        ui.painter()
                            .rect_filled(row.rect, 0.0, Color32::from_white_alpha(5));
                    }

                    if multi {
                        if row.clicked() && pull < 8.0 && !suppress_open && !block_click {
                            pending_toggle = Some(idx);
                        }
                    } else if row.clicked() && pull < 8.0 && !suppress_open && !block_click {
                        opened = Some(idx);
                    }
                    ui.add(egui::Separator::default().spacing(0.0));
                }

                if let Some(idx) = pending_enter {
                    self.enter_multi_select(idx);
                } else if let Some(idx) = pending_toggle {
                    self.toggle_mail_selection(idx);
                }
                if clear_hold {
                    self.avatar_hold = None;
                } else if let Some(h) = pending_hold {
                    // Ne pas écraser un hold en cours sur le même index.
                    match self.avatar_hold {
                        Some((i, _, _)) if i == h.0 => {}
                        _ => self.avatar_hold = Some(h),
                    }
                }
                if hold_consumed && !pointer_any_down {
                    self.avatar_hold_consumed = false;
                }
                for url in logos_to_queue {
                    self.queue_remote_image(&url);
                }

                if let Some(idx) = opened {
                    self.ptr_pull_distance = 0.0;
                    self.ptr_armed = false;
                    self.ptr_dragging = false;
                    self.inbox_scroll.reset_gesture();
                    self.message_scroll.reset_all();
                    self.clear_multi_select();
                    self.selected_mail = idx;
                    self.inbox_images_dirty = true;
                    self.show_raw_in_inbox = false;
                    self.page = Page::Message;
                }
            });

        if self.page != Page::Inbox {
            return;
        }
        self.inbox_scroll
            .finish_frame(&scroll_frame, scroll_out.state.clamped_offset().y);

        let at_top = self.inbox_scroll.offset_y <= 0.5;
        if self.is_syncing || scroll_frame.touch_cancelled {
            self.ptr_pull_distance = 0.0;
            self.ptr_armed = false;
            self.ptr_dragging = false;
        } else if (!at_top && !self.ptr_dragging)
            || (scroll_frame.down_scroll > 1.0 && !self.ptr_dragging)
        {
            self.ptr_pull_distance = 0.0;
            self.ptr_armed = false;
            self.ptr_dragging = false;
        } else {
            // Appliquer le mouvement avant de traiter un éventuel relâchement (Move + End dans la même frame).
            if scroll_frame.pull_dy > 0.0
                && (scroll_frame.pointer_down
                    || scroll_frame.touch_ended
                    || self.inbox_scroll.has_active_touch())
            {
                self.ptr_dragging = true;
                self.inbox_scroll.stop();
                let damped = if self.ptr_pull_distance < PTR_THRESHOLD {
                    scroll_frame.pull_dy
                } else {
                    scroll_frame.pull_dy * 0.45
                };
                self.ptr_pull_distance = (self.ptr_pull_distance + damped).min(PTR_MAX_PULL);
                self.ptr_armed = self.ptr_pull_distance >= PTR_THRESHOLD;
                ui.ctx().request_repaint();
            }

            let released = scroll_frame.touch_ended
                || (!scroll_frame.using_touch
                    && (scroll_frame.pointer_released || !scroll_frame.pointer_down));
            if released && self.ptr_dragging {
                if self.ptr_armed {
                    self.start_imap_sync();
                }
                self.ptr_pull_distance = 0.0;
                self.ptr_armed = false;
                self.ptr_dragging = false;
            }
        }
    }

    fn render_compose(&mut self, ui: &mut egui::Ui) {
        let dropped = ui.ctx().input(|i| i.raw.dropped_files.clone());
        for file in dropped {
            self.add_attachment_from_path(file.path());
        }

        egui::ScrollArea::vertical()
            .id_salt("compose_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if let Some(err) = self.compose_error.clone() {
                    Frame::new()
                        .fill(Color32::from_rgb(58, 28, 32))
                        .stroke(Stroke::new(1.0, Color32::from_rgb(160, 70, 78)))
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(Margin::same(10))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.add(egui::Label::new(
                                RichText::new(err).color(Color32::from_rgb(254, 226, 226)),
                            ));
                        });
                    ui.add_space(8.0);
                }

                let label = |ui: &mut egui::Ui, text: &str| {
                    ui.label(RichText::new(text).size(12.0).color(pal::TEXT_DIM));
                };
                label(ui, tr(self.lang, "À", "To"));
                ui.add(
                    egui::TextEdit::singleline(&mut self.compose.to).desired_width(f32::INFINITY),
                );
                ui.add_space(4.0);
                label(ui, tr(self.lang, "Objet", "Subject"));
                ui.add(
                    egui::TextEdit::singleline(&mut self.compose.subject)
                        .desired_width(f32::INFINITY),
                );
                ui.add_space(4.0);
                label(ui, tr(self.lang, "Message", "Message"));
                ui.add(
                    egui::TextEdit::multiline(&mut self.compose.body)
                        .desired_width(f32::INFINITY)
                        .desired_rows(12),
                );

                ui.add_space(10.0);
                let total: usize = self.compose.attachments.iter().map(|a| a.bytes.len()).sum();
                label(
                    ui,
                    &i18n::compose_attachments_label(
                        self.lang,
                        self.compose.attachments.len(),
                        &human_size(total),
                    ),
                );
                let mut remove: Option<usize> = None;
                for (i, att) in self.compose.attachments.iter().enumerate() {
                    Frame::new()
                        .fill(pal::SURFACE)
                        .stroke(Stroke::new(1.0, pal::HAIRLINE))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui.button(tr(self.lang, "Retirer", "Remove")).clicked() {
                                            remove = Some(i);
                                        }
                                        ui.with_layout(
                                            egui::Layout::left_to_right(egui::Align::Center),
                                            |ui| {
                                                ui.vertical(|ui| {
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(&att.filename)
                                                                .size(14.0)
                                                                .color(Color32::from_rgb(
                                                                    226, 232, 245,
                                                                )),
                                                        )
                                                        .truncate(),
                                                    );
                                                    ui.label(
                                                        RichText::new(format!(
                                                            "{} · {}",
                                                            att.mime_type,
                                                            human_size(att.bytes.len())
                                                        ))
                                                        .size(11.5)
                                                        .color(pal::TEXT_DIM),
                                                    );
                                                });
                                            },
                                        );
                                    },
                                );
                            });
                        });
                    ui.add_space(4.0);
                }
                if let Some(i) = remove {
                    self.compose.attachments.remove(i);
                }

                if ui
                    .add(
                        egui::Button::new(
                            RichText::new(tr(self.lang, "Joindre un fichier", "Attach a file"))
                                .size(14.0),
                        )
                        .min_size(egui::vec2(ui.available_width(), 44.0)),
                    )
                    .clicked()
                {
                    self.pick_attachments();
                }
                ui.add_space(4.0);
                ui.collapsing(
                    tr(self.lang, "Saisir un chemin de fichier", "Enter a file path"),
                    |ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.attach_path_input)
                                .hint_text(tr(
                                    self.lang,
                                    "~/Téléchargements/document.pdf",
                                    "~/Downloads/document.pdf",
                                ))
                                .desired_width(f32::INFINITY),
                        );
                        if ui
                            .add(
                                egui::Button::new(tr(self.lang, "Ajouter", "Add"))
                                    .min_size(egui::vec2(ui.available_width(), 40.0)),
                            )
                            .clicked()
                        {
                            self.add_attachment_from_typed_path();
                        }
                    },
                );

                if self.is_sending {
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(tr(self.lang, "Envoi en cours...", "Sending..."));
                    });
                }
                ui.add_space(24.0);
            });
    }

    fn render_message(&mut self, ui: &mut egui::Ui) {
        let Some(current) = self.inbox.get(self.selected_mail).cloned() else {
            self.page = Page::Inbox;
            return;
        };

        if self.confirm_delete {
            Frame::new()
                .fill(Color32::from_rgb(58, 28, 32))
                .stroke(Stroke::new(1.0, Color32::from_rgb(160, 70, 78)))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(Margin::same(12))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        RichText::new(tr(
                            self.lang,
                            "Supprimer ce message ?",
                            "Delete this message?",
                        ))
                        .size(15.0)
                        .strong()
                        .color(Color32::from_rgb(254, 226, 226)),
                    );
                    ui.add(egui::Label::new(
                        RichText::new(tr(
                            self.lang,
                            "Il sera déplacé vers la Corbeille du serveur, ou supprimé définitivement si le compte n'en a pas.",
                            "It will be moved to the server's Trash folder, or permanently deleted if none exists.",
                        ))
                        .size(12.5)
                        .color(Color32::from_rgb(240, 200, 204)),
                    ));
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        let w = (ui.available_width() - 8.0) / 2.0;
                        if ui
                            .add(
                                egui::Button::new(tr(self.lang, "Annuler", "Cancel"))
                                    .min_size(egui::vec2(w, 40.0)),
                            )
                            .clicked()
                        {
                            self.confirm_delete = false;
                        }
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new(tr(self.lang, "Supprimer", "Delete"))
                                        .strong()
                                        .color(Color32::WHITE),
                                )
                                .fill(Color32::from_rgb(170, 52, 62))
                                .min_size(egui::vec2(w, 40.0)),
                            )
                            .clicked()
                        {
                            self.start_delete();
                        }
                    });
                });
            ui.add_space(8.0);
        }

        let scroll_viewport = ui.available_rect_before_wrap();
        let scroll_frame = self
            .message_scroll
            .begin_frame(ui.ctx(), scroll_viewport, false);
        let scroll_area = self.message_scroll.apply_to(
            egui::ScrollArea::vertical()
                .id_salt(("message_scroll", self.selected_mail))
                .auto_shrink([false, false]),
            &scroll_frame,
        );
        let scroll_out = scroll_area.show(ui, |ui| {
                let subject = if current.parsed.subject.trim().is_empty() {
                    tr(self.lang, "(Sans objet)", "(No subject)")
                } else {
                    current.parsed.subject.as_str()
                };
                ui.add_space(4.0);
                ui.add(egui::Label::new(
                    RichText::new(subject).size(21.0).color(pal::TEXT),
                ));
                ui.add_space(10.0);

                let sender = sender_name(&current.parsed.from);
                let logo_urls = sender_logo_urls(&current.parsed.from_email, &current.parsed.from);
                for url in &logo_urls {
                    self.queue_remote_image(url);
                }
                let logo_tex = logo_urls
                    .iter()
                    .find_map(|u| self.remote_textures.get(u).map(|t| &t.handle));
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 12.0;
                    avatar(ui, &sender, 42.0, logo_tex);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 1.0;
                        ui.add(egui::Label::new(
                            RichText::new(&sender).size(15.0).strong().color(pal::TEXT),
                        ));
                        if !current.parsed.from_email.is_empty() {
                            ui.add(egui::Label::new(
                                RichText::new(&current.parsed.from_email)
                                    .size(12.5)
                                    .color(pal::TEXT_DIM),
                            ));
                        }
                        if !current.parsed.to.is_empty() {
                            ui.add(egui::Label::new(
                                RichText::new(i18n::to_header(self.lang, &current.parsed.to))
                                    .size(12.0)
                                    .color(pal::TEXT_FAINT),
                            ));
                        }
                        if !current.parsed.date.is_empty() {
                            ui.label(
                                RichText::new(format_mail_date_long(current.parsed.date_ts, &current.parsed.date))
                                    .size(12.0)
                                    .color(pal::TEXT_FAINT),
                            );
                        }
                    });
                });
                ui.add_space(10.0);
                ui.add(egui::Separator::default().spacing(0.0));
                ui.add_space(12.0);

                if self.show_raw_in_inbox {
                    let (shown, truncated) = truncate_chars(&current.raw_text, 150_000);
                    ui.add(egui::Label::new(
                        RichText::new(shown)
                            .monospace()
                            .size(12.0)
                            .color(pal::TEXT),
                    ));
                    if truncated {
                        ui.label(
                            RichText::new(
                                tr(self.lang, "… source tronquée à l'affichage (pièces jointes encodées).", "… source truncated for display (encoded attachments)."),
                            )
                            .size(12.0)
                            .color(Color32::from_rgb(250, 204, 21)),
                        );
                    }
                } else {
                    let view = std::mem::take(&mut self.inbox_view);
                    self.render_body(ui, &view, &current.parsed.text_body);
                    self.render_attachments(ui, &view);
                    self.inbox_view = view;
                }
                ui.add_space(24.0);
            });
        self.message_scroll
            .finish_frame(&scroll_frame, scroll_out.state.clamped_offset().y);
    }

    fn render_inspector(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical()
            .id_salt("inspector_page")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                card().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        RichText::new(i18n::decoded_headers_title(
                            self.lang,
                            self.parsed.attachments_count,
                        ))
                        .size(11.5)
                        .strong()
                        .color(pal::TEXT_DIM),
                    );
                    ui.add_space(6.0);
                    let date_local =
                        format_mail_date_long(self.parsed.date_ts, &self.parsed.date);
                    let sep = tr(self.lang, " : ", ": ");
                    for (label, value) in [
                        (tr(self.lang, "De", "From"), self.parsed.from.as_str()),
                        (tr(self.lang, "À", "To"), self.parsed.to.as_str()),
                        (
                            tr(self.lang, "Date (locale)", "Date (local)"),
                            date_local.as_str(),
                        ),
                        (
                            tr(self.lang, "Date (origine)", "Date (original)"),
                            self.parsed.date.as_str(),
                        ),
                        (tr(self.lang, "Sujet", "Subject"), self.parsed.subject.as_str()),
                    ] {
                        if value.is_empty() {
                            continue;
                        }
                        ui.add(egui::Label::new(
                            RichText::new(format!("{label}{sep}{value}"))
                                .size(13.5)
                                .color(Color32::from_rgb(212, 220, 236)),
                        ));
                    }
                });
                ui.add_space(10.0);

                card().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(tr(
                                self.lang,
                                "MESSAGE BRUT (.EML)",
                                "RAW MESSAGE (.EML)",
                            ))
                            .size(11.5)
                            .strong()
                            .color(pal::TEXT_DIM),
                        );
                        if ui.button(tr(self.lang, "Ouvrir .eml", "Open .eml")).clicked() {
                            self.open_single_eml_in_inspector();
                        }
                        if ui.button(tr(self.lang, "Analyser", "Analyze")).clicked() {
                            self.analyze_current();
                        }
                    });
                    ui.add_space(6.0);
                    egui::ScrollArea::vertical()
                        .id_salt("raw_scroll")
                        .max_height(260.0)
                        .show(ui, |ui| {
                            let resp = ui.add(
                                egui::TextEdit::multiline(&mut self.raw_input)
                                    .code_editor()
                                    .desired_width(f32::INFINITY)
                                    .desired_rows(8),
                            );
                            if resp.changed() {
                                self.inspector_raw_bytes = self.raw_input.as_bytes().to_vec();
                                self.parsed = inspect_email(&self.inspector_raw_bytes);
                                self.status = tr(
                                    self.lang,
                                    "Mis à jour (touche « Analyser » pour les images)",
                                    "Updated (tap Analyze for images)",
                                )
                                .to_string();
                                self.is_error = false;
                            }
                        });
                });
                ui.add_space(10.0);

                card().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(tr(self.lang, "APERÇU", "PREVIEW"))
                                .size(11.5)
                                .strong()
                                .color(pal::TEXT_DIM),
                        );
                        if ui
                            .button(tr(
                                self.lang,
                                "Ouvrir dans le navigateur",
                                "Open in browser",
                            ))
                            .clicked()
                        {
                            let raw = self.inspector_raw_bytes.clone();
                            self.open_html_in_browser(ui.ctx(), &raw);
                        }
                    });
                    ui.add_space(6.0);
                    let view = std::mem::take(&mut self.inspector_view);
                    let text = self.parsed.text_body.clone();
                    self.render_body(ui, &view, &text);
                    self.render_attachments(ui, &view);
                    self.inspector_view = view;
                });
                ui.add_space(24.0);
            });
    }

    fn render_accounts(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical()
            .id_salt("accounts_page")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                self.render_accounts_inner(ui);
                ui.add_space(24.0);
            });
    }

    fn render_accounts_inner(&mut self, ui: &mut egui::Ui) {
        card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(tr(
                        self.lang,
                        "PRÉRÉGLAGES FOURNISSEURS",
                        "PROVIDER PRESETS",
                    ))
                    .size(11.5)
                    .strong()
                    .color(pal::TEXT_DIM),
                );
                ui.add_space(12.0);
                ui.label(
                    RichText::new(i18n::backup_path(
                        self.lang,
                        &config_path().display().to_string(),
                    ))
                    .size(11.5)
                    .color(pal::TEXT_DIM),
                );
            });
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                for preset in ProviderPreset::all() {
                    if ui
                        .add(
                            egui::Button::new(RichText::new(preset.label()).strong().size(13.0))
                                .min_size(egui::vec2(118.0, 32.0)),
                        )
                        .clicked()
                    {
                        self.apply_preset(preset);
                    }
                }
            });
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new(tr(self.lang, "Exporter config", "Export config"))
                                .size(13.0),
                        )
                        .min_size(egui::vec2(130.0, 32.0)),
                    )
                    .clicked()
                {
                    self.export_accounts_config();
                }
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new(tr(self.lang, "Importer config", "Import config"))
                                .size(13.0),
                        )
                        .min_size(egui::vec2(130.0, 32.0)),
                    )
                    .clicked()
                {
                    self.import_accounts_config();
                }
            });
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(tr(self.lang, "Langue :", "Language:"))
                        .size(12.0)
                        .color(pal::TEXT_DIM),
                );
                let mut new_pref: Option<LangPref> = None;
                for (pref, label) in [
                    (LangPref::Auto, i18n::lang_auto_label(self.lang)),
                    (LangPref::Fr, "Français"),
                    (LangPref::En, "English"),
                ] {
                    if ui
                        .selectable_label(self.lang_pref == pref, label)
                        .clicked()
                    {
                        new_pref = Some(pref);
                    }
                }
                if let Some(pref) = new_pref {
                    self.set_lang_pref(pref);
                }
            });
        });

        ui.add_space(12.0);

        {
            card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new(tr(
                        self.lang,
                        "COMPTES CONFIGURÉS",
                        "CONFIGURED ACCOUNTS",
                    ))
                    .size(11.5)
                    .strong()
                    .color(pal::TEXT_DIM),
                );
                ui.add_space(8.0);

                if self.accounts.is_empty() {
                    ui.label(
                        RichText::new(tr(
                            self.lang,
                            "Aucun compte enregistré. Choisis un préréglage ci-dessus, saisis tes identifiants puis clique sur « Enregistrer ».",
                            "No account saved yet. Choose a preset above, enter your credentials, then click Save.",
                        ))
                        .color(Color32::from_rgb(148, 160, 184)),
                    );
                    return;
                }

                ui.scope(|ui| {
                    let mut chosen_index = None;
                    for (idx, acc) in self.accounts.iter().enumerate() {
                        let selected = idx == self.selected_account;
                        let resp = Frame::new()
                            .fill(if selected {
                                Color32::from_rgb(36, 48, 72)
                            } else {
                                Color32::from_rgb(20, 24, 33)
                            })
                            .stroke(Stroke::new(
                                1.0,
                                if selected {
                                    Color32::from_rgb(96, 136, 214)
                                } else {
                                    Color32::from_rgb(38, 45, 58)
                                },
                            ))
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(Margin::same(10))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(
                                    RichText::new(&acc.email)
                                        .size(13.5)
                                        .strong()
                                        .color(Color32::from_rgb(238, 243, 252)),
                                );
                                ui.label(
                                    RichText::new(format!(
                                        "{} · IMAP {}:{} · SMTP {}:{}",
                                        acc.provider_name,
                                        acc.imap_host,
                                        acc.imap_port,
                                        acc.smtp_host,
                                        acc.smtp_port
                                    ))
                                    .size(11.5)
                                    .color(Color32::from_rgb(148, 160, 184)),
                                );
                            })
                            .response
                            .interact(egui::Sense::click());

                        if resp.clicked() {
                            chosen_index = Some(idx);
                        }
                        ui.add_space(6.0);
                    }

                    if let Some(idx) = chosen_index {
                        self.selected_account = idx;
                        self.draft = self.accounts[idx].clone();
                        let _ = self.persist_config();
                        self.status = i18n::account_selected(self.lang, &self.draft.email);
                        self.is_error = false;
                    }
                });
            });

            ui.add_space(12.0);
            card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new(tr(
                        self.lang,
                        "PARAMÈTRES DU COMPTE",
                        "ACCOUNT SETTINGS",
                    ))
                    .size(11.5)
                    .strong()
                    .color(pal::TEXT_DIM),
                );
                ui.add_space(8.0);

                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(tr(
                                    self.lang,
                                    "Enregistrer & Synchroniser",
                                    "Save & Sync",
                                ))
                                .strong()
                                .size(13.0),
                            )
                            .fill(Color32::from_rgb(38, 86, 68))
                            .min_size(egui::vec2(188.0, 32.0)),
                        )
                        .clicked()
                    {
                        self.save_draft_account();
                        if !self.is_error {
                            self.cancel_imap_sync();
                            self.all_accounts_mode = false;
                            self.page = Page::Inbox;
                            self.start_imap_sync();
                        }
                    }

                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(tr(self.lang, "Enregistrer seul", "Save only"))
                                    .size(13.0),
                            )
                            .min_size(egui::vec2(128.0, 32.0)),
                        )
                        .clicked()
                    {
                        self.save_draft_account();
                    }

                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(tr(self.lang, "Nouveau", "New")).size(13.0),
                            )
                            .min_size(egui::vec2(88.0, 32.0)),
                        )
                        .clicked()
                    {
                        self.draft = AccountConfig::from_preset(ProviderPreset::Gmail);
                        self.status = tr(
                            self.lang,
                            "Nouveau brouillon de compte",
                            "New account draft",
                        )
                        .to_string();
                        self.is_error = false;
                    }

                    if ui
                        .add_enabled(
                            !self.accounts.is_empty(),
                            egui::Button::new(
                                RichText::new(tr(self.lang, "Supprimer", "Delete"))
                                    .size(13.0)
                                    .color(Color32::from_rgb(248, 113, 113)),
                            )
                            .min_size(egui::vec2(96.0, 32.0)),
                        )
                        .clicked()
                    {
                        self.delete_selected_account();
                    }
                });

                ui.add_space(10.0);
                ui.separator();
                ui.add_space(10.0);

                ui.scope(|ui| {
                    ui.style_mut().spacing.text_edit_width = ui.available_width().max(120.0);
                    ui.spacing_mut().item_spacing.y = 6.0;
                    ui.label(tr(self.lang, "Fournisseur :", "Provider:"));
                    ui.text_edit_singleline(&mut self.draft.provider_name);

                    let prev_email = self.draft.email.clone();
                    ui.label(tr(self.lang, "Adresse e-mail :", "Email address:"));
                    let email_resp = ui.text_edit_singleline(&mut self.draft.email);
                    if email_resp.changed()
                        && (self.draft.username.is_empty()
                            || self.draft.username == prev_email
                            || self.draft.username.starts_with("utilisateur@"))
                    {
                        self.draft.username = self.draft.email.clone();
                    }

                    ui.label(tr(self.lang, "Utilisateur :", "Username:"));
                    ui.text_edit_singleline(&mut self.draft.username);

                    ui.label(tr(self.lang, "Mot de passe :", "Password:"));
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.draft.password)
                                .password(!self.show_password)
                                .desired_width((ui.available_width() - 90.0).max(80.0)),
                        );
                        if ui
                            .button(if self.show_password {
                                tr(self.lang, "Masquer", "Hide")
                            } else {
                                tr(self.lang, "Voir", "Show")
                            })
                            .clicked()
                        {
                            self.show_password = !self.show_password;
                        }
                    });

                    ui.label(tr(self.lang, "Serveur IMAP :", "IMAP server:"));
                    ui.text_edit_singleline(&mut self.draft.imap_host);

                    ui.label(tr(self.lang, "Port / Sécurité IMAP :", "IMAP port / security:"));
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.draft.imap_port)
                                .desired_width(72.0),
                        );
                        ui.add(
                            egui::TextEdit::singleline(&mut self.draft.imap_security)
                                .desired_width(ui.available_width().max(60.0)),
                        );
                    });

                    ui.label(tr(self.lang, "Serveur SMTP :", "SMTP server:"));
                    ui.text_edit_singleline(&mut self.draft.smtp_host);

                    ui.label(tr(self.lang, "Port / Sécurité SMTP :", "SMTP port / security:"));
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.draft.smtp_port)
                                .desired_width(72.0),
                        );
                        ui.add(
                            egui::TextEdit::singleline(&mut self.draft.smtp_security)
                                .desired_width(ui.available_width().max(60.0)),
                        );
                    });
                });
            });
        }
    }
}

impl eframe::App for MailInspectorApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.update_zoom(ui.ctx());
        self.vk_begin_frame(&ui.ctx().clone());
        self.apply_theme(ui.ctx());
        self.poll_imap_sync(ui.ctx());
        self.poll_bg_check(ui.ctx());
        if self.poll_interval_secs > 0 && !self.accounts.is_empty() {
            let interval = Duration::from_secs(self.poll_interval_secs);
            let elapsed = self.last_auto_check.elapsed();
            if elapsed >= interval {
                self.last_auto_check = Instant::now();
                if self.page == Page::Inbox && !self.is_syncing && !self.multi_select {
                    self.start_imap_sync();
                    if !self.all_accounts_mode {
                        self.start_bg_check(true);
                    }
                } else {
                    self.start_bg_check(self.is_syncing || self.multi_select);
                }
            } else {
                let remaining = interval - elapsed;
                ui.ctx().request_repaint_after(remaining);
            }
        }
        self.poll_remote_images(ui.ctx());
        self.poll_background_ops(ui.ctx());
        self.ensure_images_loaded(ui.ctx());

        if self.vk_visible && self.vk_enabled() {
            let ctx = ui.ctx().clone();
            let panel = egui::Panel::bottom("virtual_keyboard")
                .frame(
                    Frame::new()
                        .fill(pal::SURFACE)
                        .inner_margin(Margin::symmetric(6, 8)),
                )
                .show(ui, |ui| {
                    ui.style_mut().interaction.selectable_labels = false;
                    let (keymap, labels) = match self.lang {
                        Lang::Fr => (vkeyboard::Keymap::Azerty, vkeyboard::KeyLabels::french()),
                        Lang::En => (vkeyboard::Keymap::Qwerty, vkeyboard::KeyLabels::english()),
                    };
                    if let Some(action) = vkeyboard::show_for(ui, self.vk_layer, keymap, labels) {
                        self.vk_handle(&ctx, action);
                    }
                });
            self.vk_rect = panel.response.rect;
        } else {
            self.vk_rect = egui::Rect::NOTHING;
        }

        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(pal::BG)
                    .inner_margin(Margin::symmetric(12, 6)),
            )
            .show(ui, |ui| {
                ui.style_mut().interaction.selectable_labels = false;

                self.render_topbar(ui);
                ui.add_space(4.0);

                match self.page {
                    Page::Inbox => self.render_inbox(ui),
                    Page::Message => self.render_message(ui),
                    Page::Compose => self.render_compose(ui),
                    Page::PdfViewer => self.render_pdf_viewer(ui),
                    Page::ImageViewer => self.render_image_viewer(ui),
                    Page::Inspector => self.render_inspector(ui),
                    Page::Accounts => self.render_accounts(ui),
                }
            });

        if (self.link_hold.is_some() || self.link_hold_consumed)
            && !ui.ctx().input(|i| i.pointer.any_down())
        {
            self.link_hold = None;
            self.link_hold_consumed = false;
        }
    }
}

fn main() -> eframe::Result<()> {
    let fullscreen = wants_fullscreen(
        std::env::var_os("GRID_UNIT_PX").is_some(),
        std::env::var("MAIL_RUST_FULLSCREEN").ok().as_deref(),
    );
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([400.0, 800.0])
        .with_min_inner_size([300.0, 420.0])
        .with_app_id("mail-rust");
    if fullscreen {
        viewport = viewport.with_fullscreen(true).with_decorations(false);
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "UTmail",
        options,
        Box::new(|_cc| {
            let mut app = MailInspectorApp::default();
            if !app.accounts.is_empty() && app.page == Page::Inbox {
                app.start_imap_sync();
                if app.poll_interval_secs > 0 {
                    app.start_bg_check(true);
                }
            }
            Ok(Box::new(app))
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_filename_blocks_path_tricks() {
        assert_eq!(sanitize_filename("../../etc/passwd"), "_.._etc_passwd");
        assert_eq!(sanitize_filename("a\\b:c*d.pdf"), "a_b_c_d.pdf");
        assert_eq!(sanitize_filename("   "), "piece_jointe");
        assert_eq!(sanitize_filename(".bashrc"), "bashrc");
        assert_eq!(sanitize_filename("Reçu été.pdf"), "Reçu été.pdf");
    }

    #[test]
    fn unique_path_never_overwrites() {
        let dir = std::env::temp_dir().join(format!("proton_rust_test_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let p1 = unique_path(&dir, "doc.pdf");
        fs::write(&p1, b"1").unwrap();
        let p2 = unique_path(&dir, "doc.pdf");
        assert_ne!(p1, p2);
        assert_eq!(p2.file_name().unwrap().to_str().unwrap(), "doc (1).pdf");
        fs::write(&p2, b"2").unwrap();
        let p3 = unique_path(&dir, "doc.pdf");
        assert_eq!(p3.file_name().unwrap().to_str().unwrap(), "doc (2).pdf");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn truncate_and_size_helpers() {
        assert_eq!(truncate_chars("abcdef", 3), ("abc", true));
        assert_eq!(truncate_chars("été", 10), ("été", false));
        assert_eq!(truncate_chars("ééé", 2), ("éé", true));
        assert_eq!(human_size(512), "512 o");
        assert_eq!(human_size(2048), "2.0 Ko");
        assert_eq!(human_size(3 * 1024 * 1024), "3.0 Mo");
    }

    #[test]
    fn auto_zoom_targets_a_400_point_wide_phone_ui() {
        let z = auto_zoom_for(1080.0, 2220.0, 1.0, false);
        assert!((z - 2.7).abs() < 0.01, "{z}");
        assert_eq!(auto_zoom_for(1080.0, 2220.0, 2.75, false), 1.0);
        let z2 = auto_zoom_for(1080.0, 2220.0, 2.0, false);
        assert!((z2 - 1.35).abs() < 0.01, "{z2}");
        assert_eq!(auto_zoom_for(400.0, 800.0, 1.0, false), 1.0);
        assert_eq!(auto_zoom_for(1920.0, 1080.0, 1.0, false), 1.0);
        assert_eq!(auto_zoom_for(900.0, 1100.0, 1.0, false), 1.0);
        assert_eq!(auto_zoom_for(1080.0, 1920.0, 1.0, false), 1.0);
        assert!(auto_zoom_for(1080.0, 1920.0, 1.0, true) > 2.0);
        assert!(auto_zoom_for(1700.0, 3500.0, 0.5, true) <= 4.0);
    }

    #[test]
    fn attachments_fall_back_to_a_writable_folder_and_never_overwrite() {
        let root = std::env::temp_dir().join(format!("proton_rust_att_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let blocker = root.join("interdit");
        fs::write(&blocker, b"fichier").unwrap();
        let cands = vec![blocker.join("Downloads"), root.join("ok")];

        let p1 = write_attachment_in(&cands, "Ticket de caisse.pdf", b"un").unwrap();
        assert!(p1.starts_with(root.join("ok")), "{}", p1.display());
        let p2 = write_attachment_in(&cands, "Ticket de caisse.pdf", b"deux").unwrap();
        assert_ne!(p1, p2);
        assert_eq!(fs::read(&p1).unwrap(), b"un");
        assert_eq!(fs::read(&p2).unwrap(), b"deux");

        let p3 = write_attachment_in(&cands, "../../etc/passwd", b"x").unwrap();
        assert!(p3.starts_with(root.join("ok")), "{}", p3.display());

        let err =
            write_attachment_in(&[blocker.join("a"), blocker.join("b")], "x.txt", b"x").unwrap_err();
        assert!(err.contains(" | "), "{err}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn fullscreen_is_automatic_on_ubuntu_touch_and_overridable() {
        assert!(wants_fullscreen(true, None));
        assert!(!wants_fullscreen(false, None));
        assert!(wants_fullscreen(false, Some("1")));
        assert!(wants_fullscreen(false, Some("true")));
        assert!(!wants_fullscreen(true, Some("0")));
        assert!(!wants_fullscreen(true, Some(" Non ")));
        assert!(wants_fullscreen(true, Some("peut-être")));
    }

    #[test]
    fn images_prefer_pictures_and_other_files_prefer_documents() {
        let img = attachment_dirs(true);
        let doc = attachment_dirs(false);
        if let (Some(p), Some(d)) = (dirs::picture_dir(), dirs::document_dir()) {
            let pos = |v: &Vec<PathBuf>, x: &PathBuf| v.iter().position(|e| e == x);
            if let (Some(pi), Some(di)) = (pos(&img, &p), pos(&img, &d)) {
                assert!(pi < di, "images : Images avant Documents");
            }
            if let (Some(pi), Some(di)) = (pos(&doc, &p), pos(&doc, &d)) {
                assert!(di < pi, "autres : Documents avant Images");
            }
        }
        assert!(img.last().is_some() && doc.last().is_some());
    }

    #[test]
    fn system_keyboard_is_preferred_under_phosh() {
        assert!(default_vk_mode(Some("Phosh:GNOME")) == VkMode::Never);
        assert!(default_vk_mode(Some("phosh")) == VkMode::Never);
        assert!(default_vk_mode(Some("GNOME")) == VkMode::Auto);
        assert!(default_vk_mode(Some("Lomiri")) == VkMode::Auto);
        assert!(default_vk_mode(None) == VkMode::Auto);
    }

    #[test]
    fn register_known_mails_seeds_silently_then_notifies_per_account() {
        let mut seen = HashSet::new();
        let mut keys = HashSet::new();

        let first_empty = register_known_mails(&mut seen, &mut keys, "A@Example.com", &[]);
        assert!(first_empty.is_empty());

        let first_mail = register_known_mails(
            &mut seen,
            &mut keys,
            "a@example.com",
            &[("uid:1".to_string(), "Hello".to_string())],
        );
        assert_eq!(first_mail, vec!["Hello"]);

        let b_seed = register_known_mails(
            &mut seen,
            &mut keys,
            "b@example.com",
            &[("uid:1".to_string(), "Ancien".to_string())],
        );
        assert!(b_seed.is_empty());

        let b_new = register_known_mails(
            &mut seen,
            &mut keys,
            "b@example.com",
            &[
                ("uid:1".to_string(), "Ancien".to_string()),
                ("uid:2".to_string(), "Nouveau B".to_string()),
            ],
        );
        assert_eq!(b_new, vec!["Nouveau B"]);
    }

    #[test]
    fn postal_notification_helpers_format_ids_paths_and_text() {
        assert_eq!(
            dbus_escape_path_segment("mon-app.mon-identifiant"),
            "mon_2dapp_2emon_2didentifiant"
        );
        assert_eq!(dbus_escape_path_segment("utmail_test"), "utmail_5ftest");
        assert_eq!(
            parse_ubuntu_touch_app_id("mon-app.mon-identifiant_mon-app_0.1.1"),
            Some((
                "mon-app.mon-identifiant".to_string(),
                "mon-app".to_string()
            ))
        );
        assert_eq!(
            parse_ubuntu_touch_app_id("pkg_hook"),
            Some(("pkg".to_string(), "hook".to_string()))
        );
        assert_eq!(parse_ubuntu_touch_app_id("seul"), None);
        assert_eq!(parse_ubuntu_touch_app_id("_hook"), None);
        assert_eq!(
            sanitize_notif_text("Objet : \"test\" • été\x00ok"),
            "Objet : \"test\" • été ok"
        );
    }

    #[test]
    fn remove_deleted_mail_entries_filters_by_account_and_reindexes() {
        let make_mail = |uid: u32, label: &str| {
            let raw = format!("Subject: {label}\r\n\r\nbody");
            let raw_bytes = raw.as_bytes().to_vec();
            Arc::new(StoredEmail {
                uid_or_seq: uid.to_string(),
                uid: Some(uid),
                uid_validity: None,
                parsed: inspect_email(&raw_bytes),
                raw_bytes,
                raw_text: raw,
            })
        };

        let mut inbox = vec![
            make_mail(42, "A-42"),
            make_mail(42, "B-42"),
            make_mail(99, "A-99"),
        ];
        let mut map = HashMap::from([
            (0usize, "a@example.com".to_string()),
            (1usize, "b@example.com".to_string()),
            (2usize, "a@example.com".to_string()),
        ]);

        let removed = remove_deleted_mail_entries(&mut inbox, &mut map, 42, "A@Example.com", None);
        assert_eq!(removed, 1);
        assert_eq!(inbox.len(), 2);
        assert_eq!(inbox[0].parsed.subject, "B-42");
        assert_eq!(inbox[1].parsed.subject, "A-99");
        assert_eq!(map.get(&0).map(String::as_str), Some("b@example.com"));
        assert_eq!(map.get(&1).map(String::as_str), Some("a@example.com"));
        assert!(!map.contains_key(&2));
    }

    #[test]
    fn seen_mails_round_trip_persists_and_normalizes() {
        let dir = std::env::temp_dir().join(format!("utmail_seen_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("seen_mails.json");

        assert_eq!(
            load_seen_mails_from(&path),
            (HashSet::new(), HashSet::new())
        );

        let seen = HashSet::from(["alice@example.com".to_string(), "bob@example.com".to_string()]);
        let keys = HashSet::from(["alice@example.com:uid:1".to_string()]);
        save_seen_mails_to(&path, &seen, &keys).unwrap();
        assert_eq!(load_seen_mails_from(&path), (seen, keys));
        assert!(!dir.join("seen_mails.json.tmp").exists());

        fs::write(&path, "{json invalide").unwrap();
        assert_eq!(
            load_seen_mails_from(&path),
            (HashSet::new(), HashSet::new())
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_known_mail_keys_keeps_newest_uids_per_account() {
        let mut keys = HashSet::from([
            "alice@example.com:uid:1".to_string(),
            "alice@example.com:uid:2".to_string(),
            "alice@example.com:uid:10".to_string(),
            "alice@example.com:uid:3".to_string(),
            "bob@example.com:uid:1".to_string(),
        ]);

        assert!(!prune_known_mail_keys_for_account(&mut keys, "alice@example.com", 4));
        assert!(prune_known_mail_keys_for_account(&mut keys, "alice@example.com", 2));
        assert!(keys.contains("alice@example.com:uid:10"));
        assert!(keys.contains("alice@example.com:uid:3"));
        assert!(!keys.contains("alice@example.com:uid:1"));
        assert!(!keys.contains("alice@example.com:uid:2"));
        assert!(keys.contains("bob@example.com:uid:1"));
    }

    #[cfg(unix)]
    #[test]
    fn ui_prefs_round_trip_persists_lang_pref() {
        let dir = std::env::temp_dir().join(format!(
            "utmail_ui_prefs_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("ui_prefs.json");
        assert_eq!(load_lang_pref_from(&path), LangPref::Auto);
        save_lang_pref_to(&path, LangPref::En).unwrap();
        assert_eq!(load_lang_pref_from(&path), LangPref::En);
        assert!(!dir.join("ui_prefs.json.tmp").exists());
        save_lang_pref_to(&path, LangPref::Fr).unwrap();
        assert_eq!(load_lang_pref_from(&path), LangPref::Fr);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_private_atomic_sets_0600_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("utmail_priv_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("secret.json");

        write_private_atomic(&path, "{}", true).unwrap();
        let file_mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        let dir_mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600);
        assert_eq!(dir_mode, 0o700);
        assert!(!dir.join("secret.json.tmp").exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
