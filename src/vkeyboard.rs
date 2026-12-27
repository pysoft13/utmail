//! Clavier virtuel AZERTY dessiné par l'application.
//!
//! Sur Ubuntu Touch, le clavier système n'apparaît que si l'application le demande par un
//! protocole que la bibliothèque graphique ne gère pas toujours : l'application dessine donc le
//! sien et injecte les touches comme de vrais événements de saisie.

use eframe::egui::{self, Color32, Event, Key, Modifiers, RichText};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Layer {
    Lower,
    Upper,
    Symbols,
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
    match layer {
        Layer::Lower | Layer::Upper => {
            let up = layer == Layer::Upper;
            let mut r3 = vec![special("Maj", KeyAction::Shift, 1.5)];
            r3.extend(letters("wxcvbn", up));
            r3.push(special("Eff", KeyAction::Backspace, 1.5));
            vec![
                letters("azertyuiop", up),
                letters("qsdfghjklm", up),
                r3,
                vec![
                    special("123", KeyAction::ShowLayer(Layer::Symbols), 1.4),
                    ch(","),
                    special("Espace", KeyAction::Space, 3.2),
                    ch("."),
                    special("Entrée", KeyAction::Enter, 1.6),
                    special("Fermer", KeyAction::Hide, 1.5),
                ],
            ]
        }
        Layer::Symbols => {
            let mut r3 = letters("()-_/:;!?", false);
            r3.push(special("Eff", KeyAction::Backspace, 1.5));
            vec![
                letters("1234567890", false),
                letters("éèêàùçôîïû", false),
                r3,
                vec![
                    special("ABC", KeyAction::ShowLayer(Layer::Lower), 1.4),
                    ch("@"),
                    special("Espace", KeyAction::Space, 3.2),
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
        KeyAction::Shift | KeyAction::ShowLayer(_) | KeyAction::Paste | KeyAction::Hide => {
            Vec::new()
        }
    }
}

/// Couche à afficher après une touche : Maj bascule, une lettre majuscule retombe en minuscule.
pub fn next_layer(current: Layer, action: &KeyAction) -> Layer {
    match action {
        KeyAction::Shift => match current {
            Layer::Lower => Layer::Upper,
            Layer::Upper => Layer::Lower,
            Layer::Symbols => Layer::Symbols,
        },
        KeyAction::ShowLayer(l) => *l,
        KeyAction::Char(_) if current == Layer::Upper => Layer::Lower,
        _ => current,
    }
}

/// Dessine le clavier ; retourne la touche tapée (au plus une par image).
pub fn show(ui: &mut egui::Ui, layer: Layer) -> Option<KeyAction> {
    let mut tapped: Option<KeyAction> = None;
    let spacing = 5.0;
    let key_h = 46.0;
    let rows = layout(layer);

    ui.spacing_mut().item_spacing = egui::vec2(spacing, spacing);
    // Le remplissage par défaut des boutons rendrait les touches plus larges que leur case.
    ui.spacing_mut().button_padding = egui::vec2(1.0, 4.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(spacing, spacing);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let resp = ui.add_sized(
                [88.0, 34.0],
                egui::Button::new(
                    RichText::new("Coller")
                        .size(13.0)
                        .color(Color32::from_rgb(234, 237, 244)),
                )
                .fill(Color32::from_rgb(26, 30, 40))
                .corner_radius(egui::CornerRadius::same(7)),
            );
            if resp.clicked() {
                tapped = Some(KeyAction::Paste);
            }
        });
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
                        RichText::new(&key.label)
                            .size(size)
                            .color(Color32::from_rgb(234, 237, 244)),
                    )
                    .fill(fill)
                    .corner_radius(egui::CornerRadius::same(7)),
                );
                if resp.clicked() {
                    tapped = Some(key.action.clone());
                }
            }
        });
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
        for layer in [Layer::Lower, Layer::Upper, Layer::Symbols] {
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
