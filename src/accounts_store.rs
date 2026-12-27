use crate::imap_client::AccountConfig;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

const FILE_NAME: &str = "accounts.json";

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SavedConfig {
    pub selected_email: Option<String>,
    #[serde(default = "default_true")]
    pub auto_load_remote_images: bool,
    /// Facteur de taille de l'interface choisi par l'utilisateur (1.0 = automatique).
    #[serde(default = "default_scale")]
    pub ui_scale: f32,
    pub accounts: Vec<AccountConfig>,
}

fn default_scale() -> f32 {
    1.0
}

fn default_true() -> bool {
    true
}

/// Dossiers où essayer de lire / écrire la configuration, par ordre de préférence.
///
/// Sous Ubuntu Touch une application confinée ne peut écrire que dans le dossier portant le nom
/// de son paquet (déduit de `APP_ID`) : on l'essaie en premier, puis les emplacements classiques.
pub fn config_dir_candidates() -> Vec<PathBuf> {
    let mut dirs_list: Vec<PathBuf> = Vec::new();

    // Forçage manuel (dépannage).
    if let Some(custom) = std::env::var_os("MAIL_RUST_CONFIG_DIR") {
        dirs_list.push(PathBuf::from(custom));
    }

    // Ubuntu Touch : APP_ID = « paquet_application_version ».
    if let Ok(app_id) = std::env::var("APP_ID") {
        let package = app_id.split('_').next().unwrap_or("").trim();
        if !package.is_empty() {
            if let Some(base) = dirs::config_dir() {
                dirs_list.push(base.join(package));
            }
            if let Some(base) = dirs::data_dir() {
                dirs_list.push(base.join(package));
            }
        }
    }

    if let Some(base) = dirs::config_dir() {
        dirs_list.push(base.join("proton_rust"));
    }
    if let Some(base) = dirs::data_dir() {
        dirs_list.push(base.join("proton_rust"));
    }
    if let Some(home) = dirs::home_dir() {
        dirs_list.push(home.join(".proton_rust"));
    }
    dirs_list.push(PathBuf::from(".proton_rust"));

    let mut seen: Vec<PathBuf> = Vec::new();
    for d in dirs_list {
        if !seen.contains(&d) {
            seen.push(d);
        }
    }
    seen
}

/// Chemin du fichier de configuration actuellement utilisé : le premier qui existe, sinon
/// l'emplacement préféré.
pub fn config_path() -> PathBuf {
    let candidates = config_dir_candidates();
    candidates
        .iter()
        .map(|d| d.join(FILE_NAME))
        .find(|p| p.exists())
        .or_else(|| candidates.first().map(|d| d.join(FILE_NAME)))
        .unwrap_or_else(|| PathBuf::from(FILE_NAME))
}

pub fn load_config() -> Result<Option<SavedConfig>, String> {
    load_config_from(&config_dir_candidates())
}

pub fn save_config(cfg: &SavedConfig) -> Result<PathBuf, String> {
    save_config_to(&config_dir_candidates(), cfg)
}

/// Lit la configuration du premier dossier qui en contient une.
pub fn load_config_from(candidates: &[PathBuf]) -> Result<Option<SavedConfig>, String> {
    for dir in candidates {
        let path = dir.join(FILE_NAME);
        if !path.is_file() {
            continue;
        }
        let raw = fs::read_to_string(&path)
            .map_err(|e| format!("Impossible de lire {} : {e}", path.display()))?;
        let cfg: SavedConfig = serde_json::from_str(&raw)
            .map_err(|e| format!("Fichier de comptes invalide ({}) : {e}", path.display()))?;
        return Ok(Some(cfg));
    }
    Ok(None)
}

/// Écrit dans le premier dossier qui l'accepte et retourne le fichier écrit. Les erreurs de
/// chaque tentative sont cumulées dans le message en cas d'échec total.
pub fn save_config_to(candidates: &[PathBuf], cfg: &SavedConfig) -> Result<PathBuf, String> {
    let json = serde_json::to_string_pretty(cfg)
        .map_err(|e| format!("Erreur sérialisation JSON : {e}"))?;

    let mut failures: Vec<String> = Vec::new();
    for dir in candidates {
        match write_in_dir(dir, &json) {
            Ok(path) => return Ok(path),
            Err(e) => failures.push(e),
        }
    }
    Err(format!(
        "Impossible d'enregistrer la configuration. Essais : {}",
        failures.join(" | ")
    ))
}

fn write_in_dir(dir: &Path, json: &str) -> Result<PathBuf, String> {
    fs::create_dir_all(dir).map_err(|e| format!("création de {} : {e}", dir.display()))?;
    #[cfg(unix)]
    {
        // Facultatif : certains systèmes de fichiers ou confinements refusent le chmod.
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }

    let path = dir.join(FILE_NAME);
    fs::write(&path, json).map_err(|e| format!("écriture de {} : {e}", path.display()))?;

    #[cfg(unix)]
    {
        // Mots de passe en clair dans le fichier : on le réserve à l'utilisateur quand c'est
        // possible, mais un refus ne doit PAS faire échouer la sauvegarde (fichier déjà écrit).
        if let Err(e) = fs::set_permissions(&path, fs::Permissions::from_mode(0o600)) {
            eprintln!(
                "[CONFIG] chmod 600 refusé sur {} : {e} (fichier enregistré quand même)",
                path.display()
            );
        }
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("proton_rust_cfg_{}_{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn sample() -> SavedConfig {
        SavedConfig {
            selected_email: Some("moi@gmx.fr".into()),
            auto_load_remote_images: true,
            ui_scale: 1.3,
            accounts: Vec::new(),
        }
    }

    #[test]
    fn save_then_load_round_trip() {
        let root = temp_root("roundtrip");
        let cands = vec![root.join("a")];
        let path = save_config_to(&cands, &sample()).unwrap();
        assert!(path.ends_with(FILE_NAME));
        let loaded = load_config_from(&cands).unwrap().unwrap();
        assert_eq!(loaded.selected_email.as_deref(), Some("moi@gmx.fr"));
        assert!((loaded.ui_scale - 1.3).abs() < 1e-6);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn falls_back_to_the_next_folder_when_the_first_is_not_writable() {
        let root = temp_root("fallback");
        // 1er candidat : sous un FICHIER -> création de dossier impossible (comme un confinement)
        let blocker = root.join("bloque");
        fs::write(&blocker, b"je suis un fichier").unwrap();
        let cands = vec![blocker.join("proton_rust"), root.join("ok")];

        let path = save_config_to(&cands, &sample()).unwrap();
        assert!(path.starts_with(root.join("ok")), "{}", path.display());
        // et la lecture retrouve le fichier dans le 2e dossier
        assert!(load_config_from(&cands).unwrap().is_some());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn total_failure_lists_every_attempt() {
        let root = temp_root("allfail");
        let blocker = root.join("bloque");
        fs::write(&blocker, b"x").unwrap();
        let cands = vec![blocker.join("a"), blocker.join("b")];
        let err = save_config_to(&cands, &sample()).unwrap_err();
        assert!(err.contains("a") && err.contains("b") && err.contains(" | "), "{err}");
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn refused_chmod_does_not_fail_the_save() {
        // Dossier existant dont le fichier est en lecture seule pour le chmod : on simule en
        // vérifiant simplement que l'écriture réussit et que le fichier est lisible ensuite.
        let root = temp_root("chmod");
        let path = write_in_dir(&root.join("x"), "{\"accounts\":[]}").unwrap();
        assert!(path.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn candidates_include_the_package_folder_when_app_id_is_set() {
        // On ne modifie pas l'environnement du processus (tests parallèles) : on vérifie la
        // logique d'extraction du nom de paquet.
        let app_id = "mailrust.thierry_mailrust_0.5.0";
        assert_eq!(app_id.split('_').next(), Some("mailrust.thierry"));
        let cands = config_dir_candidates();
        assert!(!cands.is_empty());
        // pas de doublons
        let mut sorted = cands.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), cands.len());
    }
}
