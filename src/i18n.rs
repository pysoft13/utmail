//! Internationalisation légère (FR / EN) sans dépendance externe.
//!
//! La langue par défaut suit l'environnement POSIX (`LC_ALL`, `LC_MESSAGES`,
//! `LANGUAGE`, `LANG`). L'utilisateur peut forcer Français ou English dans
//! l'interface ; le choix est mémorisé dans `ui_prefs.json`.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Lang {
    Fr,
    En,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LangPref {
    Auto,
    Fr,
    En,
}

impl LangPref {
    pub fn as_code(self) -> &'static str {
        match self {
            LangPref::Auto => "auto",
            LangPref::Fr => "fr",
            LangPref::En => "en",
        }
    }

    pub fn from_code(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "fr" | "fr-fr" | "fr_fr" => LangPref::Fr,
            "en" | "en-us" | "en_us" | "en-gb" | "en_gb" => LangPref::En,
            _ => LangPref::Auto,
        }
    }

    pub fn resolve(self) -> Lang {
        match self {
            LangPref::Auto => detect_system_lang(),
            LangPref::Fr => Lang::Fr,
            LangPref::En => Lang::En,
        }
    }
}

/// Détecte la langue à partir d'une chaîne POSIX (ex. `fr_FR.UTF-8`, `en_US:en`).
pub fn detect_lang_from(val: &str) -> Option<Lang> {
    for part in val.split(':') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower == "c" || lower == "posix" {
            continue;
        }
        if lower.starts_with("fr") {
            return Some(Lang::Fr);
        }
        if lower.starts_with("en") {
            return Some(Lang::En);
        }
        return Some(Lang::En);
    }
    None
}

/// Détecte la langue système via `LC_ALL`, `LC_MESSAGES`, `LANGUAGE`, `LANG`.
pub fn detect_system_lang() -> Lang {
    for var in ["LC_ALL", "LC_MESSAGES", "LANGUAGE", "LANG"] {
        if let Ok(val) = std::env::var(var) {
            if let Some(lang) = detect_lang_from(&val) {
                return lang;
            }
        }
    }
    Lang::En
}

#[inline]
pub fn tr(lang: Lang, fr: &'static str, en: &'static str) -> &'static str {
    match lang {
        Lang::Fr => fr,
        Lang::En => en,
    }
}

pub fn lang_changed(lang: Lang) -> &'static str {
    tr(lang, "Langue : Français", "Language: English")
}

pub fn lang_auto_label(lang: Lang) -> &'static str {
    tr(lang, "Auto (système)", "Auto (system)")
}

pub fn accounts_loaded(lang: Lang, n: usize) -> String {
    match lang {
        Lang::Fr => {
            if n <= 1 {
                format!("{n} compte chargé")
            } else {
                format!("{n} comptes chargés")
            }
        }
        Lang::En => {
            if n <= 1 {
                format!("{n} account loaded")
            } else {
                format!("{n} accounts loaded")
            }
        }
    }
}

pub fn selected_count(lang: Lang, n: usize) -> String {
    match lang {
        Lang::Fr => {
            if n == 0 {
                "Sélection".to_string()
            } else if n == 1 {
                "1 sélectionné".to_string()
            } else {
                format!("{n} sélectionnés")
            }
        }
        Lang::En => {
            if n == 0 {
                "Selection".to_string()
            } else {
                format!("{n} selected")
            }
        }
    }
}

pub fn new_mails_title(lang: Lang, n: usize) -> String {
    match lang {
        Lang::Fr => {
            if n <= 1 {
                "Nouveau message".to_string()
            } else {
                format!("{n} nouveaux messages")
            }
        }
        Lang::En => {
            if n <= 1 {
                "New message".to_string()
            } else {
                format!("{n} new messages")
            }
        }
    }
}

pub fn image_decode_panicked(lang: Lang, msg: &str) -> String {
    match lang {
        Lang::Fr => format!("Décodage image interrompu : {msg}"),
        Lang::En => format!("Image decoding interrupted: {msg}"),
    }
}

pub fn image_info_remote(lang: Lang, w: usize, h: usize) -> String {
    match lang {
        Lang::Fr => format!("{w}x{h} px · Externe"),
        Lang::En => format!("{w}x{h} px · Remote"),
    }
}

pub fn config_exported(lang: Lang, path: &str) -> String {
    match lang {
        Lang::Fr => format!("Configuration exportée : {path}"),
        Lang::En => format!("Configuration exported: {path}"),
    }
}

pub fn export_write_failed(lang: Lang, err: &str) -> String {
    match lang {
        Lang::Fr => format!("Échec écriture export : {err}"),
        Lang::En => format!("Failed to write export: {err}"),
    }
}

pub fn json_serialize_failed(lang: Lang, err: &str) -> String {
    match lang {
        Lang::Fr => format!("Échec sérialisation JSON : {err}"),
        Lang::En => format!("JSON serialization failed: {err}"),
    }
}

pub fn read_failed(lang: Lang, path: &str, err: &str) -> String {
    match lang {
        Lang::Fr => format!("Lecture impossible ({path}) : {err}"),
        Lang::En => format!("Cannot read ({path}): {err}"),
    }
}

pub fn invalid_json(lang: Lang, err: &str) -> String {
    match lang {
        Lang::Fr => format!("JSON invalide : {err}"),
        Lang::En => format!("Invalid JSON: {err}"),
    }
}

pub fn accounts_imported(lang: Lang, count: usize, path: &str) -> String {
    match lang {
        Lang::Fr => {
            if count <= 1 {
                format!("{count} compte disponible après import depuis {path}")
            } else {
                format!("{count} comptes disponibles après import depuis {path}")
            }
        }
        Lang::En => {
            if count <= 1 {
                format!("{count} account available after importing from {path}")
            } else {
                format!("{count} accounts available after importing from {path}")
            }
        }
    }
}

pub fn connecting_imap(lang: Lang, host: &str, port: &str) -> String {
    match lang {
        Lang::Fr => format!("Connexion IMAP à {host}:{port}..."),
        Lang::En => format!("Connecting via IMAP to {host}:{port}..."),
    }
}

pub fn sync_thread_panicked(lang: Lang, msg: &str) -> String {
    match lang {
        Lang::Fr => format!("Le thread de synchronisation a planté : {msg}"),
        Lang::En => format!("Sync thread crashed: {msg}"),
    }
}

pub fn syncing_all(lang: Lang, total: usize) -> String {
    match lang {
        Lang::Fr => {
            if total <= 1 {
                format!("Synchronisation globale ({total} compte)...")
            } else {
                format!("Synchronisation globale ({total} comptes)...")
            }
        }
        Lang::En => {
            if total <= 1 {
                format!("Syncing all ({total} account)...")
            } else {
                format!("Syncing all ({total} accounts)...")
            }
        }
    }
}

pub fn syncing_account_n(lang: Lang, idx: usize, total: usize, email: &str) -> String {
    match lang {
        Lang::Fr => format!("Synchronisation {idx}/{total} : {email}..."),
        Lang::En => format!("Syncing {idx}/{total}: {email}..."),
    }
}

pub fn account_crash(lang: Lang, email: &str, msg: &str) -> String {
    match lang {
        Lang::Fr => format!("{email} : plantage ({msg})"),
        Lang::En => format!("{email}: crashed ({msg})"),
    }
}

pub fn fetched_count(lang: Lang, count: usize) -> String {
    match lang {
        Lang::Fr => {
            if count == 0 {
                "INBOX ouverte : 0 message sur le serveur".to_string()
            } else if count == 1 {
                "1 message récupéré".to_string()
            } else {
                format!("{count} messages récupérés")
            }
        }
        Lang::En => {
            if count == 0 {
                "INBOX opened: 0 messages on server".to_string()
            } else if count == 1 {
                "1 message fetched".to_string()
            } else {
                format!("{count} messages fetched")
            }
        }
    }
}

pub fn merged_count(lang: Lang, count: usize) -> String {
    match lang {
        Lang::Fr => {
            if count <= 1 {
                format!("{count} message regroupé (tous comptes)")
            } else {
                format!("{count} messages regroupés (tous comptes)")
            }
        }
        Lang::En => {
            if count <= 1 {
                format!("{count} message merged (all accounts)")
            } else {
                format!("{count} messages merged (all accounts)")
            }
        }
    }
}

pub fn bg_thread_panicked(lang: Lang, msg: &str) -> String {
    match lang {
        Lang::Fr => format!("Le thread de vérification a planté : {msg}"),
        Lang::En => format!("Background check thread crashed: {msg}"),
    }
}

pub fn loaded_path(lang: Lang, path: &str) -> String {
    match lang {
        Lang::Fr => format!("Chargé : {path}"),
        Lang::En => format!("Loaded: {path}"),
    }
}

pub fn error_fmt(lang: Lang, err: &str) -> String {
    match lang {
        Lang::Fr => format!("Erreur : {err}"),
        Lang::En => format!("Error: {err}"),
    }
}

pub fn preset_applied(lang: Lang, label: &str) -> String {
    match lang {
        Lang::Fr => format!("Préréglage {label} appliqué"),
        Lang::En => format!("Applied {label} preset"),
    }
}

pub fn account_saved(lang: Lang, email: &str) -> String {
    match lang {
        Lang::Fr => format!("Compte {email} sauvegardé"),
        Lang::En => format!("Account {email} saved"),
    }
}

pub fn account_selected(lang: Lang, email: &str) -> String {
    match lang {
        Lang::Fr => format!("Compte {email} sélectionné"),
        Lang::En => format!("Account {email} selected"),
    }
}

pub fn account_deleted(lang: Lang, email: &str) -> String {
    match lang {
        Lang::Fr => format!("Compte {email} supprimé"),
        Lang::En => format!("Account {email} deleted"),
    }
}

pub fn saved_path(lang: Lang, path: &str) -> String {
    match lang {
        Lang::Fr => format!("Enregistré : {path}"),
        Lang::En => format!("Saved: {path}"),
    }
}

pub fn saved_many_ok(lang: Lang, saved: usize, place: &str) -> String {
    match lang {
        Lang::Fr => {
            if saved <= 1 {
                format!("{saved} fichier enregistré dans {place}")
            } else {
                format!("{saved} fichiers enregistrés dans {place}")
            }
        }
        Lang::En => {
            if saved <= 1 {
                format!("{saved} file saved to {place}")
            } else {
                format!("{saved} files saved to {place}")
            }
        }
    }
}

pub fn saved_many_err(lang: Lang, saved: usize, failed: usize, details: &str) -> String {
    match lang {
        Lang::Fr => format!("{saved} enregistré(s), {failed} échec(s) : {details}"),
        Lang::En => format!("{saved} saved, {failed} failed: {details}"),
    }
}

pub fn cannot_open_link(lang: Lang, err: &str) -> String {
    match lang {
        Lang::Fr => format!("Impossible d'ouvrir le lien ({err})"),
        Lang::En => format!("Cannot open link ({err})"),
    }
}

pub fn cannot_open_browser(lang: Lang, err: &str) -> String {
    match lang {
        Lang::Fr => format!("Impossible d'ouvrir le navigateur ({err})"),
        Lang::En => format!("Cannot open browser ({err})"),
    }
}

pub fn remote_images_pending(lang: Lang, count: usize) -> String {
    match lang {
        Lang::Fr => {
            if count <= 1 {
                format!("{count} image externe non chargée")
            } else {
                format!("{count} images externes non chargées")
            }
        }
        Lang::En => {
            if count <= 1 {
                format!("{count} remote image not loaded")
            } else {
                format!("{count} remote images not loaded")
            }
        }
    }
}

pub fn attachments_header(lang: Lang, count: usize) -> String {
    match lang {
        Lang::Fr => format!("PIÈCES JOINTES ({count})"),
        Lang::En => format!("ATTACHMENTS ({count})"),
    }
}

pub fn compose_attachments_label(lang: Lang, count: usize, size: &str) -> String {
    match lang {
        Lang::Fr => format!("Pièces jointes ({count}) · {size}"),
        Lang::En => format!("Attachments ({count}) · {size}"),
    }
}

pub fn moved_to_trash(lang: Lang, folder: &str) -> String {
    match lang {
        Lang::Fr => format!("Message déplacé vers « {folder} »"),
        Lang::En => format!("Message moved to \"{folder}\""),
    }
}

pub fn deleting_count(lang: Lang, count: usize) -> String {
    match lang {
        Lang::Fr => {
            if count <= 1 {
                format!("Suppression de {count} message...")
            } else {
                format!("Suppression de {count} messages...")
            }
        }
        Lang::En => {
            if count <= 1 {
                format!("Deleting {count} message...")
            } else {
                format!("Deleting {count} messages...")
            }
        }
    }
}

pub fn bulk_delete_partial(lang: Lang, ok: usize, err: &str) -> String {
    match lang {
        Lang::Fr => format!("{ok} supprimé(s), erreur : {err}"),
        Lang::En => format!("{ok} deleted, error: {err}"),
    }
}

pub fn bulk_delete_failed(lang: Lang, err: &str) -> String {
    match lang {
        Lang::Fr => format!("Suppression échouée : {err}"),
        Lang::En => format!("Delete failed: {err}"),
    }
}

pub fn bulk_delete_ok(lang: Lang, ok: usize) -> String {
    match lang {
        Lang::Fr => {
            if ok <= 1 {
                format!("{ok} message supprimé")
            } else {
                format!("{ok} messages supprimés")
            }
        }
        Lang::En => {
            if ok <= 1 {
                format!("{ok} message deleted")
            } else {
                format!("{ok} messages deleted")
            }
        }
    }
}

pub fn confirm_delete_many(lang: Lang, n: usize) -> String {
    match lang {
        Lang::Fr => {
            if n <= 1 {
                format!("Supprimer {n} message ?")
            } else {
                format!("Supprimer {n} messages ?")
            }
        }
        Lang::En => {
            if n <= 1 {
                format!("Delete {n} message?")
            } else {
                format!("Delete {n} messages?")
            }
        }
    }
}

pub fn cannot_read_path(lang: Lang, path: &str, err: &str) -> String {
    match lang {
        Lang::Fr => format!("Impossible de lire {path} : {err}"),
        Lang::En => format!("Cannot read {path}: {err}"),
    }
}

pub fn not_a_file(lang: Lang, path: &str) -> String {
    match lang {
        Lang::Fr => format!("{path} n'est pas un fichier."),
        Lang::En => format!("{path} is not a file."),
    }
}

pub fn cannot_display_pdf(lang: Lang, name: &str, err: &str) -> String {
    match lang {
        Lang::Fr => format!("Impossible d'afficher « {name} » : {err}"),
        Lang::En => format!("Cannot display \"{name}\": {err}"),
    }
}

pub fn pdf_truncated(lang: Lang, max_pages: usize) -> String {
    match lang {
        Lang::Fr => format!("Seules les {max_pages} premières pages sont affichées."),
        Lang::En => format!("Only the first {max_pages} pages are displayed."),
    }
}

pub fn decoded_headers_title(lang: Lang, count: usize) -> String {
    match lang {
        Lang::Fr => {
            if count <= 1 {
                format!("EN-TÊTES DÉCODÉS · {count} pièce jointe")
            } else {
                format!("EN-TÊTES DÉCODÉS · {count} pièces jointes")
            }
        }
        Lang::En => {
            if count <= 1 {
                format!("DECODED HEADERS · {count} attachment")
            } else {
                format!("DECODED HEADERS · {count} attachments")
            }
        }
    }
}

pub fn backup_path(lang: Lang, path: &str) -> String {
    match lang {
        Lang::Fr => format!("Sauvegarde : {path}"),
        Lang::En => format!("Saved to: {path}"),
    }
}

pub fn to_header(lang: Lang, to: &str) -> String {
    match lang {
        Lang::Fr => format!("À : {to}"),
        Lang::En => format!("To: {to}"),
    }
}

pub fn cc_prefix(lang: Lang, cc: &str) -> String {
    match lang {
        Lang::Fr => format!("Cc : {cc}"),
        Lang::En => format!("Cc: {cc}"),
    }
}

pub fn bcc_prefix(lang: Lang, bcc: &str) -> String {
    match lang {
        Lang::Fr => format!("Cci : {bcc}"),
        Lang::En => format!("Bcc: {bcc}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_french_and_english_locales() {
        assert_eq!(detect_lang_from("fr_FR.UTF-8"), Some(Lang::Fr));
        assert_eq!(detect_lang_from("fr_BE"), Some(Lang::Fr));
        assert_eq!(detect_lang_from("en_US.UTF-8"), Some(Lang::En));
        assert_eq!(detect_lang_from("C:fr_FR:en"), Some(Lang::Fr));
        assert_eq!(detect_lang_from("de_DE.UTF-8"), Some(Lang::En));
        assert_eq!(detect_lang_from("POSIX"), None);
        assert_eq!(detect_lang_from(""), None);
    }

    #[test]
    fn lang_pref_round_trip() {
        for pref in [LangPref::Auto, LangPref::Fr, LangPref::En] {
            assert_eq!(LangPref::from_code(pref.as_code()), pref);
        }
        assert_eq!(LangPref::from_code("unknown"), LangPref::Auto);
        assert_eq!(LangPref::Fr.resolve(), Lang::Fr);
        assert_eq!(LangPref::En.resolve(), Lang::En);
    }
}
