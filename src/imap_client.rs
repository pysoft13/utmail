use imap::{ClientBuilder, ConnectionMode, Session};
use proton_rust::{inspect_email, ParsedEmail};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::time::Duration;

/// Nombre de messages téléchargés par commande FETCH (un message défaillant n'empêche plus les autres).
const BATCH_SIZE: u32 = 5;
/// Délai maximal sans aucune donnée du serveur avant d'abandonner (évite le « Synchronisation… » infini).
const READ_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountConfig {
    pub provider_name: String,
    pub email: String,
    pub username: String,
    pub password: String,
    pub imap_host: String,
    pub imap_port: String,
    pub imap_security: String,
    pub smtp_host: String,
    pub smtp_port: String,
    pub smtp_security: String,
}

#[derive(Clone)]
pub struct StoredEmail {
    #[allow(dead_code)]
    pub uid_or_seq: String,
    /// UID IMAP stable (None pour un message qui ne vient pas du serveur).
    pub uid: Option<u32>,
    /// UIDVALIDITY de la boîte au moment du téléchargement (garde-fou pour la suppression).
    pub uid_validity: Option<u32>,
    pub raw_bytes: Vec<u8>,
    pub raw_text: String,
    pub parsed: ParsedEmail,
}

/// Résultat d'une synchronisation : les messages récupérés + les lots qui ont échoué.
pub struct SyncResult {
    pub emails: Vec<StoredEmail>,
    pub warnings: Vec<String>,
}

/// Messages envoyés par le thread de synchronisation vers l'interface.
pub enum SyncMessage {
    Progress(String),
    Done(Result<SyncResult, String>),
}

fn provider_hint(host: &str) -> &'static str {
    let h = host.to_ascii_lowercase();
    if h.contains("gmail") || h.contains("google") {
        " Astuce Gmail : il faut un « mot de passe d'application » (validation en 2 étapes requise), pas le mot de passe du compte."
    } else if h.contains("gmx") {
        " Astuce GMX : active l'accès IMAP dans Paramètres > POP3/IMAP (« Autoriser l'accès via un programme externe »)."
    } else if h.contains("laposte") {
        " Astuce LaPoste.net : vérifie que l'accès IMAP est activé dans les paramètres de la messagerie."
    } else {
        ""
    }
}

/// Mot de passe réellement envoyé au serveur : espaces de début/fin retirés (copier-coller) et,
/// pour Gmail, tous les espaces (Google affiche le mot de passe d'application en groupes de 4).
pub fn normalize_password(host: &str, raw: &str) -> String {
    let h = host.to_ascii_lowercase();
    if h.contains("gmail") || h.contains("google") {
        raw.chars().filter(|c| !c.is_whitespace()).collect()
    } else {
        raw.trim().to_string()
    }
}

fn tls_hint(err: &str) -> &'static str {
    let e = err.to_ascii_lowercase();
    if e.contains("certificate") || e.contains("unknownissuer") || e.contains("invalid peer") {
        " Le certificat du serveur n'est pas reconnu : vérifie que le paquet « ca-certificates » est installé et à jour."
    } else {
        ""
    }
}

fn stored_from_body(seq: u32, uid: Option<u32>, uid_validity: Option<u32>, body: &[u8]) -> StoredEmail {
    StoredEmail {
        uid_or_seq: format!("#{seq}"),
        uid,
        uid_validity,
        raw_bytes: body.to_vec(),
        raw_text: String::from_utf8_lossy(body).into_owned(),
        parsed: inspect_email(body),
    }
}

/// Télécharge un lot (plage de numéros de séquence), du plus récent au plus ancien.
/// Essaie `BODY.PEEK[]` puis, en repli, `RFC822`.
fn fetch_batch<T: Read + Write>(
    session: &mut Session<T>,
    sequence_set: &str,
    uid_validity: Option<u32>,
) -> Result<Vec<StoredEmail>, String> {
    let mut peek_error: Option<String> = None;

    match session.fetch(sequence_set, "(UID BODY.PEEK[])") {
        Ok(fetches) => {
            let mut out = Vec::new();
            for fetch in fetches.iter().rev() {
                match fetch.body() {
                    Some(body) => out.push(stored_from_body(fetch.message, fetch.uid, uid_validity, body)),
                    None => eprintln!(
                        "[IMAP] Message #{} sans corps avec BODY.PEEK[].",
                        fetch.message
                    ),
                }
            }
            if !out.is_empty() {
                return Ok(out);
            }
        }
        Err(err) => {
            eprintln!("[IMAP] Échec BODY.PEEK[] sur {sequence_set} : {err} — repli RFC822...");
            peek_error = Some(err.to_string());
        }
    }

    let fetches = session.fetch(sequence_set, "(UID RFC822)").map_err(|e| match &peek_error {
        Some(pe) => format!("BODY.PEEK[] : {pe} ; RFC822 : {e}"),
        None => format!("RFC822 : {e}"),
    })?;
    let out: Vec<StoredEmail> = fetches
        .iter()
        .rev()
        .filter_map(|f| f.body().map(|b| stored_from_body(f.message, f.uid, uid_validity, b)))
        .collect();
    if out.is_empty() {
        Err("le serveur n'a retourné aucun corps de message".to_string())
    } else {
        Ok(out)
    }
}

/// Ouvre INBOX et télécharge les `limit` derniers messages, par lots, du plus récent au plus ancien.
/// Générique sur le transport pour pouvoir être testé avec un faux serveur.
pub fn download_messages<T: Read + Write>(
    session: &mut Session<T>,
    limit: u32,
    progress: &dyn Fn(String),
) -> Result<SyncResult, String> {
    progress("Ouverture de INBOX...".to_string());
    let mailbox = session
        .select("INBOX")
        .map_err(|e| format!("Impossible d'ouvrir INBOX : {e}"))?;

    let total = mailbox.exists;
    let uid_validity = mailbox.uid_validity;
    eprintln!("[IMAP] INBOX ouverte : {total} message(s) présent(s).");
    if total == 0 {
        return Ok(SyncResult {
            emails: Vec::new(),
            warnings: Vec::new(),
        });
    }

    let first = total.saturating_sub(limit.saturating_sub(1)).max(1);
    let wanted = total - first + 1;

    let mut emails: Vec<StoredEmail> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut consecutive_failures = 0;
    let mut hi = total;

    loop {
        let lo = hi.saturating_sub(BATCH_SIZE - 1).max(first);
        let set = format!("{lo}:{hi}");
        progress(format!(
            "Téléchargement… {}/{} message(s)",
            emails.len(),
            wanted
        ));

        match fetch_batch(session, &set, uid_validity) {
            Ok(mut batch) => {
                consecutive_failures = 0;
                emails.append(&mut batch);
            }
            Err(err) => {
                eprintln!("[IMAP][ERREUR] Lot {set} : {err}");
                warnings.push(format!("Messages {set} non téléchargés : {err}"));
                consecutive_failures += 1;
                if consecutive_failures >= 2 {
                    warnings.push("Arrêt après 2 lots en échec consécutifs.".to_string());
                    break;
                }
            }
        }

        if lo <= first {
            break;
        }
        hi = lo - 1;
    }

    if emails.is_empty() {
        return Err(format!(
            "INBOX contient {total} message(s) mais aucun n'a pu être téléchargé. {}",
            warnings.join(" | ")
        ));
    }

    eprintln!(
        "[IMAP] Terminé : {} message(s) décodé(s), {} avertissement(s).",
        emails.len(),
        warnings.len()
    );
    Ok(SyncResult { emails, warnings })
}

/// Ouvre une session IMAP authentifiée (TLS, timeout de lecture, message d'erreur explicite).
fn open_session(
    account: &AccountConfig,
    progress: &dyn Fn(String),
) -> Result<Session<imap::Connection>, String> {
    let host = account.imap_host.trim();
    if host.is_empty() {
        return Err("Hôte IMAP manquant.".to_string());
    }

    let port: u16 = account
        .imap_port
        .trim()
        .parse()
        .map_err(|_| format!("Port IMAP invalide : {}", account.imap_port))?;

    let username = account.username.trim();
    if username.is_empty() || !username.contains('@') || username.starts_with("utilisateur@") {
        return Err(
            "Identifiant IMAP invalide : renseigne l'adresse e-mail complète (ex. nom@domaine.fr) et non ton nom d'affichage."
                .to_string(),
        );
    }

    let password = normalize_password(host, &account.password);
    if password.is_empty() {
        return Err("Mot de passe vide pour ce compte.".to_string());
    }

    let security = account.imap_security.to_ascii_uppercase();
    let use_starttls = security.contains("STARTTLS") || port == 143;

    eprintln!("[IMAP] Connexion à {host}:{port} (STARTTLS={use_starttls}) pour {username}...");
    progress(format!("Connexion à {host}:{port}..."));

    let mut builder = ClientBuilder::new(host, port);
    builder = builder.mode(if use_starttls {
        ConnectionMode::StartTls
    } else {
        ConnectionMode::Tls
    });

    let client = builder.connect().map_err(|e| {
        let msg = e.to_string();
        format!(
            "Connexion IMAP impossible ({host}:{port}) : {msg}.{}",
            tls_hint(&msg)
        )
    })?;

    // Timeout de lecture : sans lui, un serveur qui se tait bloque l'application indéfiniment.
    let mut conn = client
        .into_inner()
        .map_err(|e| format!("Erreur interne de connexion : {e}"))?;
    {
        use imap::extensions::idle::SetReadTimeout;
        conn.set_read_timeout(Some(READ_TIMEOUT))
            .map_err(|e| format!("Impossible de définir le timeout réseau : {e}"))?;
    }
    let client = imap::Client::new(conn);

    progress("Authentification...".to_string());
    eprintln!("[IMAP] Connecté. Authentification...");
    let password_len = password.chars().count();
    eprintln!("[IMAP] Mot de passe envoyé : {password_len} caractère(s).");
    client.login(username, &password).map_err(|(e, _)| {
        format!(
            "Échec authentification IMAP pour {username} : {e} (mot de passe envoyé : {password_len} caractères).{}",
            provider_hint(host)
        )
    })
}

pub fn fetch_inbox_messages(
    account: &AccountConfig,
    limit: u32,
    progress: &dyn Fn(String),
) -> Result<SyncResult, String> {
    let mut session = open_session(account, progress)?;
    let result = download_messages(&mut session, limit, progress);
    let _ = session.logout();
    result
}

/// Ce qui est arrivé au message supprimé.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeleteOutcome {
    /// Déplacé vers ce dossier (Corbeille du serveur) : récupérable.
    MovedToTrash(String),
    /// Aucun dossier Corbeille trouvé : supprimé définitivement.
    DeletedPermanently,
}

/// Noms usuels de la Corbeille quand le serveur n'annonce pas l'attribut `\Trash`.
fn looks_like_trash(name: &str) -> bool {
    let last = name
        .rsplit(['/', '.'])
        .next()
        .unwrap_or(name)
        .trim()
        .to_lowercase();
    matches!(
        last.as_str(),
        "trash" | "corbeille" | "deleted items" | "deleted messages" | "éléments supprimés"
            | "papierkorb" | "gelöscht" | "bin" | "elementos eliminados"
    )
}

/// Dossier Corbeille : attribut spécial `\Trash` (RFC 6154), sinon nom usuel.
fn find_trash_folder<T: Read + Write>(session: &mut Session<T>) -> Option<String> {
    use imap_proto::NameAttribute;
    let list = session.list(Some(""), Some("*")).ok()?;
    let mut by_name: Option<String> = None;
    for name in list.iter() {
        if name.attributes().contains(&NameAttribute::Trash) {
            return Some(name.name().to_string());
        }
        if by_name.is_none() && looks_like_trash(name.name()) {
            by_name = Some(name.name().to_string());
        }
    }
    by_name
}

fn flag_deleted_and_expunge<T: Read + Write>(
    session: &mut Session<T>,
    uid_set: &str,
) -> Result<(), String> {
    session
        .uid_store(uid_set, "+FLAGS (\\Deleted)")
        .map_err(|e| format!("Impossible de marquer le message supprimé : {e}"))?;
    if session.uid_expunge(uid_set).is_err() {
        // Serveur sans UIDPLUS : EXPUNGE classique.
        session
            .expunge()
            .map_err(|e| format!("Impossible d'effacer le message : {e}"))?;
    }
    Ok(())
}

/// Supprime le message `uid` de INBOX : déplacement vers la Corbeille du serveur si elle existe,
/// sinon suppression définitive. Refuse d'agir si la boîte a été renumérotée (UIDVALIDITY).
pub fn delete_message<T: Read + Write>(
    session: &mut Session<T>,
    uid: u32,
    uid_validity: Option<u32>,
) -> Result<DeleteOutcome, String> {
    let mailbox = session
        .select("INBOX")
        .map_err(|e| format!("Impossible d'ouvrir INBOX : {e}"))?;
    if let (Some(expected), Some(actual)) = (uid_validity, mailbox.uid_validity) {
        if expected != actual {
            return Err(
                "La boîte a changé sur le serveur : touche « Actualiser » puis réessaie."
                    .to_string(),
            );
        }
    }

    let uid_set = uid.to_string();
    if let Some(trash) = find_trash_folder(session) {
        if session.uid_mv(&uid_set, &trash).is_ok() {
            return Ok(DeleteOutcome::MovedToTrash(trash));
        }
        // Serveur sans MOVE : copie puis suppression de l'original.
        session
            .uid_copy(&uid_set, &trash)
            .map_err(|e| format!("Impossible de copier vers {trash} : {e}"))?;
        flag_deleted_and_expunge(session, &uid_set)?;
        return Ok(DeleteOutcome::MovedToTrash(trash));
    }

    flag_deleted_and_expunge(session, &uid_set)?;
    Ok(DeleteOutcome::DeletedPermanently)
}

/// Connexion + suppression d'un message de la boîte du compte.
pub fn delete_inbox_message(
    account: &AccountConfig,
    uid: u32,
    uid_validity: Option<u32>,
) -> Result<DeleteOutcome, String> {
    let mut session = open_session(account, &|_| {})?;
    let result = delete_message(&mut session, uid, uid_validity);
    let _ = session.logout();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, Mutex};
    use std::thread;

    const PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

    fn make_message(n: u32) -> Vec<u8> {
        if n == 7 {
            format!(
                "From: Alice <alice@example.com>\r\nTo: moi@example.com\r\nSubject: Message {n} avec PJ\r\n\
MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"B\"\r\n\r\n\
--B\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nCorps {n}\r\n\
--B\r\nContent-Type: image/png; name=\"pixel.png\"\r\nContent-Disposition: attachment; filename=\"pixel.png\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n{PNG_B64}\r\n--B--\r\n"
            )
            .into_bytes()
        } else {
            format!(
                "From: Alice <alice@example.com>\r\nTo: moi@example.com\r\nSubject: Message {n}\r\n\r\nCorps {n}\r\n"
            )
            .into_bytes()
        }
    }

    struct FakeCfg {
        total: u32,
        fail_peek_for: Option<u32>,
        /// Liste des dossiers renvoyée par LIST : (attributs, nom).
        folders: Vec<(&'static str, &'static str)>,
        move_supported: bool,
        uid_validity: u32,
    }

    impl FakeCfg {
        fn basic(total: u32, fail_peek_for: Option<u32>) -> Self {
            Self {
                total,
                fail_peek_for,
                folders: vec![("\\HasNoChildren", "INBOX"), ("\\HasNoChildren \\Trash", "Corbeille")],
                move_supported: true,
                uid_validity: 1,
            }
        }
    }

    fn spawn_fake_server(total: u32, fail_peek_for: Option<u32>) -> (u16, Arc<Mutex<Vec<String>>>) {
        spawn_fake_server_cfg(FakeCfg::basic(total, fail_peek_for))
    }

    /// Mini serveur IMAP (texte clair) : LOGIN, SELECT, FETCH, LIST, UID MOVE/COPY/STORE/EXPUNGE,
    /// EXPUNGE, LOGOUT. UID de chaque message = 1000 + numéro de séquence.
    fn spawn_fake_server_cfg(cfg: FakeCfg) -> (u16, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let log = Arc::new(Mutex::new(Vec::new()));
        let log2 = Arc::clone(&log);
        thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut writer = stream.try_clone().unwrap();
            let mut reader = BufReader::new(stream);
            writer.write_all(b"* OK IMAP4rev1 fake ready\r\n").unwrap();
            let mut line = String::new();
            loop {
                line.clear();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                log2.lock().unwrap().push(line.trim_end().to_string());
                let mut it = line.trim_end().splitn(3, ' ');
                let tag = it.next().unwrap_or("").to_string();
                let cmd = it.next().unwrap_or("").to_ascii_uppercase();
                let rest = it.next().unwrap_or("").to_string();
                let ok = |w: &mut TcpStream, extra: &str| {
                    w.write_all(format!("{extra}{tag} OK done\r\n").as_bytes()).unwrap()
                };
                match cmd.as_str() {
                    "LOGIN" => ok(&mut writer, ""),
                    "SELECT" => ok(
                        &mut writer,
                        &format!(
                            "* FLAGS (\\Seen \\Deleted)\r\n* {} EXISTS\r\n* 0 RECENT\r\n* OK [UIDVALIDITY {}] ok\r\n",
                            cfg.total, cfg.uid_validity
                        ),
                    ),
                    "LIST" => {
                        let mut out = String::new();
                        for (attrs, name) in &cfg.folders {
                            out.push_str(&format!("* LIST ({attrs}) \"/\" \"{name}\"\r\n"));
                        }
                        ok(&mut writer, &out)
                    }
                    "FETCH" => {
                        let mut parts = rest.splitn(2, ' ');
                        let range = parts.next().unwrap_or("1:1");
                        let query = parts.next().unwrap_or("").to_ascii_uppercase();
                        let (lo, hi) = range.split_once(':').unwrap_or((range, range));
                        let (lo, hi): (u32, u32) = (lo.parse().unwrap(), hi.parse().unwrap());
                        if query.contains("PEEK")
                            && cfg.fail_peek_for.map_or(false, |n| (lo..=hi).contains(&n))
                        {
                            writer
                                .write_all(format!("{tag} NO [SERVERBUG] peek refused\r\n").as_bytes())
                                .unwrap();
                            continue;
                        }
                        for n in lo..=hi {
                            let msg = make_message(n);
                            let item = if query.contains("PEEK") { "BODY[]" } else { "RFC822" };
                            let uid = if query.contains("UID") { format!("UID {} ", 1000 + n) } else { String::new() };
                            writer
                                .write_all(format!("* {n} FETCH ({uid}{item} {{{}}}\r\n", msg.len()).as_bytes())
                                .unwrap();
                            writer.write_all(&msg).unwrap();
                            writer.write_all(b")\r\n").unwrap();
                        }
                        ok(&mut writer, "");
                    }
                    "UID" => {
                        let sub = rest.split(' ').next().unwrap_or("").to_ascii_uppercase();
                        match sub.as_str() {
                            "MOVE" if cfg.move_supported => ok(&mut writer, "* 5 EXPUNGE\r\n"),
                            "MOVE" => writer
                                .write_all(format!("{tag} BAD MOVE unsupported\r\n").as_bytes())
                                .unwrap(),
                            "COPY" | "STORE" => ok(&mut writer, ""),
                            "EXPUNGE" => ok(&mut writer, "* 5 EXPUNGE\r\n"),
                            _ => writer.write_all(format!("{tag} BAD unknown\r\n").as_bytes()).unwrap(),
                        }
                    }
                    "EXPUNGE" => ok(&mut writer, ""),
                    "LOGOUT" => {
                        writer
                            .write_all(format!("* BYE bye\r\n{tag} OK LOGOUT completed\r\n").as_bytes())
                            .unwrap();
                        break;
                    }
                    _ => writer
                        .write_all(format!("{tag} BAD unknown\r\n").as_bytes())
                        .unwrap(),
                }
            }
        });
        (port, log)
    }

    fn open_session(port: u16) -> Session<TcpStream> {
        let tcp = TcpStream::connect(("127.0.0.1", port)).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut client = imap::Client::new(tcp);
        client.read_greeting().unwrap();
        client
            .login("moi@example.com", "secret")
            .map_err(|(e, _)| e)
            .unwrap()
    }

    fn commands(log: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
        log.lock().unwrap().clone()
    }

    #[test]
    fn delete_moves_to_the_trash_folder_with_move() {
        let (port, log) = spawn_fake_server(6, None);
        let mut session = open_session(port);
        let out = delete_message(&mut session, 1005, Some(1)).unwrap();
        assert_eq!(out, DeleteOutcome::MovedToTrash("Corbeille".to_string()));
        let cmds = commands(&log);
        assert!(cmds.iter().any(|c| c.contains("UID MOVE 1005")), "{cmds:?}");
        assert!(!cmds.iter().any(|c| c.contains("UID STORE")), "{cmds:?}");
    }

    #[test]
    fn delete_falls_back_to_copy_store_expunge_without_move() {
        let mut cfg = FakeCfg::basic(6, None);
        cfg.move_supported = false;
        let (port, log) = spawn_fake_server_cfg(cfg);
        let mut session = open_session(port);
        let out = delete_message(&mut session, 1005, Some(1)).unwrap();
        assert_eq!(out, DeleteOutcome::MovedToTrash("Corbeille".to_string()));
        let cmds = commands(&log);
        assert!(cmds.iter().any(|c| c.contains("UID COPY 1005")), "{cmds:?}");
        assert!(cmds.iter().any(|c| c.contains("UID STORE 1005") && c.contains("Deleted")), "{cmds:?}");
        assert!(cmds.iter().any(|c| c.contains("UID EXPUNGE 1005")), "{cmds:?}");
    }

    #[test]
    fn delete_is_permanent_when_no_trash_exists() {
        let mut cfg = FakeCfg::basic(6, None);
        cfg.folders = vec![("\\HasNoChildren", "INBOX"), ("\\HasNoChildren \\Sent", "Envoyes")];
        let (port, log) = spawn_fake_server_cfg(cfg);
        let mut session = open_session(port);
        let out = delete_message(&mut session, 1005, Some(1)).unwrap();
        assert_eq!(out, DeleteOutcome::DeletedPermanently);
        let cmds = commands(&log);
        assert!(!cmds.iter().any(|c| c.contains("UID MOVE") || c.contains("UID COPY")), "{cmds:?}");
        assert!(cmds.iter().any(|c| c.contains("UID STORE 1005")), "{cmds:?}");
    }

    #[test]
    fn delete_finds_trash_by_common_name_without_attribute() {
        let mut cfg = FakeCfg::basic(6, None);
        cfg.folders = vec![("\\HasNoChildren", "INBOX"), ("\\HasNoChildren", "[Gmail]/Corbeille")];
        let (port, _log) = spawn_fake_server_cfg(cfg);
        let mut session = open_session(port);
        let out = delete_message(&mut session, 1005, Some(1)).unwrap();
        assert_eq!(out, DeleteOutcome::MovedToTrash("[Gmail]/Corbeille".to_string()));
    }

    #[test]
    fn delete_refuses_when_uidvalidity_changed() {
        let mut cfg = FakeCfg::basic(6, None);
        cfg.uid_validity = 2; // le serveur a renuméroté la boîte
        let (port, log) = spawn_fake_server_cfg(cfg);
        let mut session = open_session(port);
        let err = delete_message(&mut session, 1005, Some(1)).unwrap_err();
        assert!(err.contains("Actualiser"), "{err}");
        let cmds = commands(&log);
        assert!(!cmds.iter().any(|c| c.contains("UID MOVE") || c.contains("UID STORE") || c.contains("UID COPY")), "{cmds:?}");
    }

    #[test]
    fn fetched_messages_carry_their_uid_and_uidvalidity() {
        let (port, _log) = spawn_fake_server(3, None);
        let mut session = open_session(port);
        let res = download_messages(&mut session, 25, &|_| {}).unwrap();
        assert_eq!(res.emails[0].uid, Some(1003));
        assert_eq!(res.emails[2].uid, Some(1001));
        assert!(res.emails.iter().all(|m| m.uid_validity == Some(1)));
    }

    #[test]
    fn downloads_in_batches_newest_first_and_parses_attachment() {
        let (port, log) = spawn_fake_server(12, None);
        let mut session = open_session(port);
        let steps = std::cell::RefCell::new(Vec::new());
        let res = download_messages(&mut session, 25, &|s| steps.borrow_mut().push(s)).unwrap();

        assert_eq!(res.emails.len(), 12);
        assert!(res.warnings.is_empty());
        assert_eq!(res.emails[0].uid_or_seq, "#12");
        assert_eq!(res.emails[11].uid_or_seq, "#1");
        assert_eq!(res.emails[0].parsed.subject, "Message 12");
        assert!(res.emails[0].parsed.text_body.contains("Corps 12"));

        let with_att = res.emails.iter().find(|m| m.uid_or_seq == "#7").unwrap();
        assert_eq!(with_att.parsed.attachments_count, 1);

        // 12 messages / lots de 5 => 3 FETCH : 8:12, 3:7, 1:2
        let fetches: Vec<String> = log
            .lock()
            .unwrap()
            .iter()
            .filter(|l| l.contains("FETCH"))
            .cloned()
            .collect();
        assert_eq!(fetches.len(), 3, "{fetches:?}");
        assert!(fetches[0].contains("8:12") && fetches[2].contains("1:2"));
        assert!(!steps.borrow().is_empty());
    }

    #[test]
    fn respects_limit() {
        let (port, _log) = spawn_fake_server(40, None);
        let mut session = open_session(port);
        let res = download_messages(&mut session, 7, &|_| {}).unwrap();
        assert_eq!(res.emails.len(), 7);
        assert_eq!(res.emails[0].uid_or_seq, "#40");
        assert_eq!(res.emails[6].uid_or_seq, "#34");
    }

    #[test]
    fn falls_back_to_rfc822_when_peek_is_refused() {
        let (port, log) = spawn_fake_server(6, Some(3));
        let mut session = open_session(port);
        let res = download_messages(&mut session, 25, &|_| {}).unwrap();
        assert_eq!(res.emails.len(), 6);
        assert!(log.lock().unwrap().iter().any(|l| l.contains("RFC822")));
    }

    #[test]
    fn empty_inbox_is_ok() {
        let (port, _log) = spawn_fake_server(0, None);
        let mut session = open_session(port);
        let res = download_messages(&mut session, 25, &|_| {}).unwrap();
        assert!(res.emails.is_empty());
    }
}
