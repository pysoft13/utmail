//! Clavier virtuel AZERTY dessiné par l'application.
//!
//! Sur Ubuntu Touch, le clavier système n'apparaît que si l'application le demande par un
//! protocole que la bibliothèque graphique ne gère pas toujours : l'application dessine donc le
//! sien et injecte les touches comme de vrais événements de saisie.

use crate::dictation::Dictation;
use eframe::egui::{self, Color32, Event, Key, Modifiers, RichText};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Layer {
    Lower,
    Upper,
    Symbols,
    Emoji,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum KeyAction {
    Char(String),
    Space,
    Backspace,
    Enter,
    Shift,
    ShowLayer(Layer),
    Paste,
    Hide,
    ToggleLayout,
    Mic,
    /// Aucune saisie : garde seulement le focus du champ (appui long).
    Refocus,
    Replace { erase: usize, text: String },
}

const DICT: &str = "bonjour merci cordialement salut bonsoir je vous nous est pas pour que une des les avec dans sur \
mais très bien tout plus votre notre message réponse demande rendez-vous réunion demain aujourd'hui semaine \
pouvez pourriez souhaite voudrais serait avons avez sommes suis fait faire envoyer envoyé reçu recevoir joint \
pièce fichier document facture devis commande contrat dossier information question problème solution possible \
disponible confirmer confirmation après avant comme aussi encore toujours jamais maintenant bientôt madame \
monsieur chère cher amicalement bises journée soirée matin midi soir heure date adresse numéro téléphone \
appeler rappeler quand comment pourquoi parce alors donc voici voilà meilleures salutations distinguées \
veuillez agréer expression sentiments prochain prochaine dernier dernière nouveau nouvelle petit grand \
travail maison famille vacances week-end plaisir désolé excuse retard urgent important prévu";

const DICT_EN: &str = "hello hi thanks thank you please dear regards best kind sincerely the and for with that \
this have will would could should about message email reply answer meeting tomorrow today week morning \
afternoon evening send sent receive received attached attachment file document invoice quote order contract \
information question problem solution possible available confirm confirmation after before also still \
always never now soon because however therefore looking forward hearing from your our their there here \
when what where which how great good nice sorry delay urgent important next last new work home family \
holiday weekend pleasure appreciate let know call phone number address date time schedule project team";

fn translate(label: &str, english: bool) -> &str {
    match label {
        "Maj" if english => "Shift",
        "MAJ" if english => "SHIFT",
        "Espace" if english => "Space",
        "Eff" if english => "Del",
        "Entrée" if english => "Enter",
        "Fermer" if english => "Close",
        other => other,
    }
}

fn fold(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .map(|c| match c {
            'à' | 'â' | 'ä' => 'a',
            'é' | 'è' | 'ê' | 'ë' => 'e',
            'î' | 'ï' => 'i',
            'ô' | 'ö' => 'o',
            'ù' | 'û' | 'ü' => 'u',
            'ç' => 'c',
            c => c,
        })
        .collect()
}

fn accents_of(c: char) -> Option<&'static str> {
    Some(match c {
        'a' => "àâäæ",
        'c' => "ç",
        'e' => "éèêë",
        'i' => "îï",
        'o' => "ôöœ",
        'u' => "ùûü",
        _ => return None,
    })
}

fn state_file() -> Option<std::path::PathBuf> {
    let app = std::env::var("APP_ID").ok();
    let pkg = app.as_deref().and_then(|a| a.split('_').next()).unwrap_or("proton_rust");
    Some(dirs::data_dir()?.join(pkg).join("clavier.txt"))
}

/// Texte dicté : provisoire tant que `done` est faux.
pub struct Dictated {
    pub text: String,
    pub done: bool,
}

/// Préférences et mémoire du clavier (disposition, mots appris).
#[derive(Default)]
pub struct KbState {
    pub english: bool,
    word: String,
    learned: std::collections::HashMap<String, u32>,
    accents: Option<(char, bool)>,
    long_fired: bool,
    dictation: Option<Dictation>,
    mic_msg: String,
    shown: String,
}

impl KbState {
    pub fn load() -> Self {
        let mut st = Self::default();
        if let Some(data) = state_file().and_then(|p| std::fs::read_to_string(p).ok()) {
            for line in data.lines() {
                if line == "qwerty=1" {
                    st.english = true;
                } else if let Some((w, n)) = line.split_once('\t') {
                    st.learned.insert(w.to_string(), n.parse().unwrap_or(1));
                }
            }
        }
        st
    }

    fn ranked(&self) -> Vec<(&String, &u32)> {
        let mut v: Vec<_> = self.learned.iter().collect();
        v.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        v
    }

    fn save(&self) {
        let Some(path) = state_file() else { return };
        let mut out = format!("qwerty={}\n", u8::from(self.english));
        for (w, n) in self.ranked().into_iter().take(500) {
            out.push_str(&format!("{w}\t{n}\n"));
        }
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(path, out);
    }

    pub fn dictating(&self) -> bool {
        self.dictation.is_some()
    }

    /// À appeler à chaque image, clavier visible ou non : le texte reconnu quand il change.
    pub fn poll_dictation(&mut self) -> Option<Dictated> {
        let d = self.dictation.as_ref()?;
        let Some(result) = d.poll() else {
            if d.is_open() {
                let msg = if d.recording() { "Parlez, puis ⏹" } else { "Transcription..." };
                self.mic_msg = msg.into();
            }
            let text = d.preview();
            if text == self.shown {
                return None;
            }
            self.shown.clone_from(&text);
            return Some(Dictated { text, done: false });
        };
        self.dictation = None;
        self.shown.clear();
        self.word.clear();
        let text = match result {
            Ok(text) => {
                self.mic_msg = if text.is_empty() { "Rien entendu".into() } else { String::new() };
                text
            }
            Err(e) => {
                self.mic_msg = e;
                String::new()
            }
        };
        Some(Dictated { text, done: true })
    }

    pub fn reset_word(&mut self) {
        self.word.clear();
        self.accents = None;
    }

    fn learn(&mut self, w: &str) {
        if w.chars().count() >= 3 {
            let prefix = if self.english { "en:" } else { "" };
            *self.learned.entry(format!("{prefix}{}", w.to_lowercase())).or_insert(0) += 1;
            self.save();
        }
    }

    fn track(&mut self, action: &KeyAction) {
        match action {
            KeyAction::Char(c) if c.chars().all(char::is_alphabetic) => self.word.push_str(c),
            KeyAction::Backspace => {
                self.word.pop();
            }
            KeyAction::Char(_) | KeyAction::Space | KeyAction::Enter => {
                let w = std::mem::take(&mut self.word);
                self.learn(&w);
            }
            KeyAction::Replace { text, .. } => {
                self.word.clear();
                self.learn(text.trim());
            }
            _ => self.word.clear(),
        }
    }

    fn suggestions(&self) -> Vec<String> {
        if self.word.is_empty() {
            return Vec::new();
        }
        let prefix = fold(&self.word);
        let typed = self.word.to_lowercase();
        let capital = self.word.starts_with(char::is_uppercase);
        let mut out: Vec<String> = Vec::new();
        let english = self.english;
        let words = self.ranked().into_iter().filter_map(move |(w, _)| {
            if english { w.strip_prefix("en:") } else { (!w.starts_with("en:")).then_some(w.as_str()) }
        });
        let dict = if english { DICT_EN } else { DICT };
        for w in words.chain(dict.split_whitespace()) {
            if out.len() == 2 {
                break;
            }
            if w == typed || !fold(w).starts_with(&prefix) {
                continue;
            }
            let mut s = w.to_string();
            if capital {
                let mut it = w.chars();
                if let Some(f) = it.next() {
                    s = f.to_uppercase().chain(it).collect();
                }
            }
            if !out.contains(&s) {
                out.push(s);
            }
        }
        out
    }
}

pub struct KeyDef {
    pub label: String,
    pub action: KeyAction,
    /// Largeur relative dans la rangée.
    pub weight: f32,
}

fn ch(c: &str) -> KeyDef {
    KeyDef {
        label: c.to_string(),
        action: KeyAction::Char(c.to_string()),
        weight: 1.0,
    }
}

fn special(label: &str, action: KeyAction, weight: f32) -> KeyDef {
    KeyDef {
        label: label.to_string(),
        action,
        weight,
    }
}

fn letters(row: &str, upper: bool) -> Vec<KeyDef> {
    row.chars()
        .map(|c| {
            if upper {
                ch(&c.to_uppercase().to_string())
            } else {
                ch(&c.to_string())
            }
        })
        .collect()
}

/// Rangées de touches de la couche demandée.
pub fn layout(layer: Layer) -> Vec<Vec<KeyDef>> {
    layout_for(layer, false)
}

pub fn layout_for(layer: Layer, qwerty: bool) -> Vec<Vec<KeyDef>> {
    match layer {
        Layer::Lower | Layer::Upper => {
            let up = layer == Layer::Upper;
            let mut r3 = vec![special("Maj", KeyAction::Shift, 1.5)];
            r3.extend(letters(if qwerty { "zxcvbnm" } else { "wxcvbn" }, up));
            r3.push(special("Eff", KeyAction::Backspace, 1.5));
            vec![
                letters(if qwerty { "qwertyuiop" } else { "azertyuiop" }, up),
                letters(if qwerty { "asdfghjkl" } else { "qsdfghjklm" }, up),
                r3,
                vec![
                    special("123", KeyAction::ShowLayer(Layer::Symbols), 1.4),
                    special("☺", KeyAction::ShowLayer(Layer::Emoji), 1.0),
                    ch(","),
                    special("Espace", KeyAction::Space, 2.6),
                    ch("."),
                    special("Entrée", KeyAction::Enter, 1.6),
                    special("Fermer", KeyAction::Hide, 1.5),
                ],
            ]
        }
        Layer::Emoji => vec![
            letters("😀😁😂😅😉😊😍😘😎", false),
            letters("😛😜😏😐😴😢😭😡😱", false),
            letters("👍👎👏🙏💪❤🎉🔥✅", false),
            vec![
                special("ABC", KeyAction::ShowLayer(Layer::Lower), 1.4),
                special("Espace", KeyAction::Space, 2.6),
                special("Eff", KeyAction::Backspace, 1.5),
                special("Entrée", KeyAction::Enter, 1.6),
                special("Fermer", KeyAction::Hide, 1.5),
            ],
        ],
        Layer::Symbols => {
            let mut r3 = letters("()-_/:;!?", false);
            r3.push(special("Eff", KeyAction::Backspace, 1.5));
            vec![
                letters("1234567890", false),
                letters("éèêàùçôîïû", false),
                r3,
                vec![
                    special("ABC", KeyAction::ShowLayer(Layer::Lower), 1.4),
                    special("☺", KeyAction::ShowLayer(Layer::Emoji), 1.0),
                    ch("@"),
                    special("Espace", KeyAction::Space, 2.6),
                    ch("."),
                    special("Entrée", KeyAction::Enter, 1.6),
                    special("Fermer", KeyAction::Hide, 1.5),
                ],
            ]
        }
    }
}

/// Événements egui correspondant à une touche (texte ou touche de contrôle).
pub fn events_for(action: &KeyAction) -> Vec<Event> {
    let key_press = |key: Key| {
        vec![
            Event::Key {
                key,
                physical_key: Some(key),
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            },
            Event::Key {
                key,
                physical_key: Some(key),
                pressed: false,
                repeat: false,
                modifiers: Modifiers::NONE,
            },
        ]
    };
    match action {
        KeyAction::Char(s) => vec![Event::Text(s.clone())],
        KeyAction::Space => vec![Event::Text(" ".to_string())],
        KeyAction::Backspace => key_press(Key::Backspace),
        KeyAction::Enter => key_press(Key::Enter),
        KeyAction::Replace { erase, text } => {
            let mut events: Vec<Event> = (0..*erase).flat_map(|_| key_press(Key::Backspace)).collect();
            events.push(Event::Text(text.clone()));
            events
        }
        _ => Vec::new(),
    }
}

/// Couche à afficher après une touche : Maj bascule, une lettre majuscule retombe en minuscule.
pub fn next_layer(current: Layer, action: &KeyAction) -> Layer {
    match action {
        KeyAction::Shift => match current {
            Layer::Lower => Layer::Upper,
            Layer::Upper => Layer::Lower,
            other => other,
        },
        KeyAction::ShowLayer(l) => *l,
        KeyAction::Char(_) if current == Layer::Upper => Layer::Lower,
        _ => current,
    }
}

/// Dessine le clavier ; retourne la touche tapée (au plus une par image).
/// `predict` active les suggestions et l'apprentissage (rédaction seulement, jamais les mots de passe).
pub fn show(ui: &mut egui::Ui, st: &mut KbState, layer: Layer, predict: bool) -> Option<KeyAction> {
    let mut tapped: Option<KeyAction> = None;
    let spacing = 5.0;
    let key_h = 46.0;
    let rows = layout_for(layer, st.english);
    if predict {
        crate::dictation::preload(st.english);
    } else {
        st.word.clear();
    }

    ui.spacing_mut().item_spacing = egui::vec2(spacing, spacing);
    // Le remplissage par défaut des boutons rendrait les touches plus larges que leur case.
    ui.spacing_mut().button_padding = egui::vec2(1.0, 4.0);
    let top = |ui: &mut egui::Ui, w: f32, label: &str| {
        ui.add_sized(
            [w, 36.0],
            egui::Button::new(RichText::new(label).size(14.0).color(Color32::from_rgb(234, 237, 244)))
                .fill(Color32::from_rgb(26, 30, 40))
                .corner_radius(egui::CornerRadius::same(7)),
        )
        .clicked()
    };
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(spacing, spacing);
        let side = 62.0;
        let mid = (ui.available_width() - 2.0 * (side + spacing) - (54.0 + spacing)).max(60.0);
        if top(ui, side, if st.english { "EN" } else { "FR" }) {
            tapped = Some(KeyAction::ToggleLayout);
        }
        let items: Vec<(String, KeyAction)> = match st.accents {
            Some((base, upper)) => accents_of(base)
                .unwrap_or("")
                .chars()
                .map(|c| {
                    let s = if upper { c.to_uppercase().to_string() } else { c.to_string() };
                    (s.clone(), KeyAction::Char(s))
                })
                .collect(),
            None => {
                let erase = st.word.chars().count();
                st.suggestions()
                    .into_iter()
                    .map(|s| (s.clone(), KeyAction::Replace { erase, text: format!("{s} ") }))
                    .collect()
            }
        };
        if !st.mic_msg.is_empty() {
            ui.add_sized([mid, 36.0], egui::Label::new(RichText::new(&st.mic_msg).size(13.0)).truncate());
        } else if items.is_empty() {
            ui.allocate_space(egui::vec2(mid, 36.0));
        } else {
            let n = items.len() as f32;
            let w = (mid - spacing * (n - 1.0)) / n;
            for (label, action) in items {
                if top(ui, w, &label) {
                    tapped = Some(action);
                }
            }
        }
        let mic = match &st.dictation {
            None => "🎤",
            Some(d) if d.recording() => "⏹",
            Some(_) => "⏳",
        };
        if top(ui, 54.0, mic) {
            tapped = Some(KeyAction::Mic);
        }
        if top(ui, side, if st.english { "Paste" } else { "Coller" }) {
            tapped = Some(KeyAction::Paste);
        }
    });
    for row in &rows {
        let total_w: f32 = row.iter().map(|k| k.weight).sum();
        let avail = ui.available_width() - spacing * (row.len() as f32 - 1.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(spacing, spacing);
            for key in row {
                let w = (avail * key.weight / total_w).max(20.0);
                let is_special = !matches!(key.action, KeyAction::Char(_));
                let active_shift = key.action == KeyAction::Shift && layer == Layer::Upper;
                let fill = if active_shift {
                    Color32::from_rgb(52, 96, 214)
                } else if is_special {
                    Color32::from_rgb(26, 30, 40)
                } else {
                    Color32::from_rgb(44, 50, 66)
                };
                let size = if is_special && key.label.chars().count() > 2 { 13.0 } else { 19.0 };
                let resp = ui.add_sized(
                    [w, key_h],
                    egui::Button::new(
                        RichText::new(translate(&key.label, st.english))
                            .size(size)
                            .color(Color32::from_rgb(234, 237, 244)),
                    )
                    .fill(fill)
                    .corner_radius(egui::CornerRadius::same(7)),
                );
                let accent_base = match &key.action {
                    KeyAction::Char(c) if !st.english => c
                        .chars()
                        .next()
                        .and_then(|c| c.to_lowercase().next())
                        .filter(|c| accents_of(*c).is_some()),
                    _ => None,
                };
                if let Some(base) = accent_base {
                    if resp.is_pointer_button_down_on() {
                        let held = ui.input(|i| i.pointer.press_start_time().map_or(0.0, |t| i.time - t));
                        if held >= 0.4 && !st.long_fired {
                            st.long_fired = true;
                            st.accents = Some((base, layer == Layer::Upper));
                            tapped = Some(KeyAction::Refocus);
                        }
                        ui.ctx().request_repaint_after(std::time::Duration::from_millis(50));
                    }
                }
                if resp.clicked() && !st.long_fired {
                    tapped = Some(key.action.clone());
                }
            }
        });
    }
    // Fin d'un appui long : le relâchement ne tape pas la lettre.
    if st.long_fired && !ui.input(|i| i.pointer.any_down()) {
        st.long_fired = false;
        tapped = Some(KeyAction::Refocus);
    }
    match &tapped {
        None | Some(KeyAction::Refocus) => {}
        Some(KeyAction::ToggleLayout) => {
            st.english = !st.english;
            st.dictation = None;
            st.mic_msg.clear();
            st.reset_word();
            st.save();
            tapped = Some(KeyAction::Refocus);
        }
        Some(KeyAction::Mic) => {
            match &st.dictation {
                None => {
                    st.shown.clear();
                    st.dictation = Some(Dictation::start(st.english));
                    st.mic_msg = "Ouverture du micro...".into();
                }
                Some(d) if d.recording() => {
                    d.stop();
                    st.mic_msg = "Transcription...".into();
                }
                Some(_) => {}
            }
            tapped = Some(KeyAction::Refocus);
        }
        Some(action) => {
            st.accents = None;
            if *action == KeyAction::Hide {
                st.dictation = None;
            }
            if st.dictation.is_none() {
                st.mic_msg.clear();
            }
            if predict {
                st.track(action);
            }
        }
    }
    tapped
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all_chars(layer: Layer) -> String {
        layout(layer)
            .iter()
            .flatten()
            .filter_map(|k| match &k.action {
                KeyAction::Char(c) => Some(c.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn layouts_are_complete_and_azerty() {
        let lower = all_chars(Layer::Lower);
        for c in 'a'..='z' {
            assert!(lower.contains(c), "lettre manquante : {c}");
        }
        // disposition AZERTY : première rangée « azertyuiop »
        let first: String = layout(Layer::Lower)[0]
            .iter()
            .map(|k| k.label.clone())
            .collect();
        assert_eq!(first, "azertyuiop");
        assert!(all_chars(Layer::Upper).contains('Q'));
        let sym = all_chars(Layer::Symbols);
        for c in "0123456789éèêàùç@.,".chars() {
            // la virgule est sur la couche lettres ; on vérifie le reste ici
            if c != ',' {
                assert!(sym.contains(c), "symbole manquant : {c}");
            }
        }
        // tout est cliquable : poids positifs, et chaque couche a Espace, Entrée, Eff
        for layer in [Layer::Lower, Layer::Upper, Layer::Symbols, Layer::Emoji] {
            let keys: Vec<_> = layout(layer).into_iter().flatten().collect();
            assert!(keys.iter().all(|k| k.weight > 0.0));
            for needed in [KeyAction::Space, KeyAction::Enter, KeyAction::Backspace, KeyAction::Hide] {
                assert!(keys.iter().any(|k| k.action == needed), "{layer:?} sans {needed:?}");
            }
        }
    }

    #[test]
    fn shift_is_one_shot_and_layers_switch() {
        let a = KeyAction::Char("a".into());
        assert_eq!(next_layer(Layer::Lower, &KeyAction::Shift), Layer::Upper);
        assert_eq!(next_layer(Layer::Upper, &KeyAction::Shift), Layer::Lower);
        assert_eq!(next_layer(Layer::Upper, &a), Layer::Lower); // une majuscule puis retour
        assert_eq!(next_layer(Layer::Lower, &a), Layer::Lower);
        assert_eq!(next_layer(Layer::Lower, &KeyAction::ShowLayer(Layer::Symbols)), Layer::Symbols);
        assert_eq!(next_layer(Layer::Symbols, &a), Layer::Symbols);
    }

    /// Saisie réelle dans un champ de texte egui : les événements injectés au début d'une image
    /// (comme le fait l'application) doivent modifier le texte du champ qui a le focus.
    #[test]
    fn injected_events_edit_the_focused_text_field() {
        let ctx = egui::Context::default();
        let mut text = String::from("ab");
        let id = egui::Id::new("champ_test");

        let mut run = |events: Vec<Event>, text: &mut String, request_focus: bool| {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::pos2(0.0, 0.0),
                    egui::vec2(400.0, 800.0),
                )),
                ..Default::default()
            };
            let mut output = ctx.run_ui(raw, |ui| {
                if request_focus {
                    ui.ctx().memory_mut(|m| m.request_focus(id));
                }
                // injection en début d'image, comme dans l'application
                ui.ctx().input_mut(|i| i.events.extend(events.clone()));
                ui.add(egui::TextEdit::singleline(text).id(id));
            });
            output.textures_delta.clear();
        };

        run(vec![], &mut text, true); // donne le focus
        run(events_for(&KeyAction::Char("é".into())), &mut text, false);
        run(events_for(&KeyAction::Space), &mut text, false);
        run(events_for(&KeyAction::Char("c".into())), &mut text, false);
        assert_eq!(text, "abé c");
        run(events_for(&KeyAction::Backspace), &mut text, false);
        assert_eq!(text, "abé ");
        run(events_for(&KeyAction::Backspace), &mut text, false);
        run(events_for(&KeyAction::Backspace), &mut text, false);
        assert_eq!(text, "ab");
    }

    #[test]
    fn paste_event_edits_the_focused_text_field() {
        let ctx = egui::Context::default();
        let mut text = String::from("ab");
        let id = egui::Id::new("champ_coller_test");

        let mut run = |events: Vec<Event>, text: &mut String, request_focus: bool| {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::pos2(0.0, 0.0),
                    egui::vec2(400.0, 800.0),
                )),
                ..Default::default()
            };
            let mut output = ctx.run_ui(raw, |ui| {
                if request_focus {
                    ui.ctx().memory_mut(|m| m.request_focus(id));
                }
                ui.ctx().input_mut(|i| i.events.extend(events.clone()));
                ui.add(egui::TextEdit::singleline(text).id(id));
            });
            output.textures_delta.clear();
        };

        run(vec![], &mut text, true);
        run(vec![Event::Paste(" collé".to_string())], &mut text, false);
        assert_eq!(text, "ab collé");
    }
}
