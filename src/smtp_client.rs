//! Envoi de messages (réponses) par SMTP.

use crate::imap_client::{normalize_password, AccountConfig};
use lettre::message::{header, Attachment, Mailbox, MultiPart, SinglePart};
use lettre::transport::smtp::authentication::Credentials;
use lettre::{Message, SmtpTransport, Transport};
use std::time::Duration;

const SMTP_TIMEOUT: Duration = Duration::from_secs(30);

/// Taille maximale cumulée des pièces jointes (les serveurs plafonnent vers 25 Mo, et l'encodage
/// base64 ajoute environ un tiers).
pub const MAX_ATTACHMENTS_BYTES: usize = 18 * 1024 * 1024;

/// Fichier à joindre.
#[derive(Debug, Clone)]
pub struct OutgoingAttachment {
    pub filename: String,
    pub mime_type: String,
    pub bytes: Vec<u8>,
}

/// Type MIME d'après l'extension (repli : `application/octet-stream`).
pub fn guess_mime(filename: &str) -> &'static str {
    let ext = filename
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "txt" | "log" => "text/plain",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "md" => "text/markdown",
        "json" => "application/json",
        "xml" => "application/xml",
        "zip" => "application/zip",
        "gz" => "application/gzip",
        "tar" => "application/x-tar",
        "7z" => "application/x-7z-compressed",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "odt" => "application/vnd.oasis.opendocument.text",
        "ods" => "application/vnd.oasis.opendocument.spreadsheet",
        "mp3" => "audio/mpeg",
        "ogg" => "audio/ogg",
        "wav" => "audio/wav",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "eml" => "message/rfc822",
        _ => "application/octet-stream",
    }
}

/// Vérifie qu'ajouter `new_len` octets ne dépasse pas la limite cumulée.
pub fn check_attachment_budget(existing_total: usize, new_len: usize) -> Result<(), String> {
    if existing_total.saturating_add(new_len) > MAX_ATTACHMENTS_BYTES {
        Err(format!(
            "Pièces jointes trop volumineuses : la limite est de {} Mo au total.",
            MAX_ATTACHMENTS_BYTES / (1024 * 1024)
        ))
    } else {
        Ok(())
    }
}

/// Message à envoyer.
#[derive(Debug, Clone)]
pub struct OutgoingMail {
    pub to: String,
    pub subject: String,
    pub body: String,
    /// `Message-ID` du message auquel on répond (avec les chevrons).
    pub in_reply_to: Option<String>,
    /// En-tête `References` complet (avec le message d'origine à la fin).
    pub references: Option<String>,
    pub attachments: Vec<OutgoingAttachment>,
}

fn parse_mailbox(label: &str, value: &str) -> Result<Mailbox, String> {
    value
        .trim()
        .parse::<Mailbox>()
        .map_err(|e| format!("Adresse {label} invalide « {value} » : {e}"))
}

/// Construit le message MIME (UTF-8, texte brut).
pub fn build_message(from_email: &str, mail: &OutgoingMail) -> Result<Message, String> {
    let from = parse_mailbox("expéditeur", from_email)?;

    let mut builder = Message::builder().from(from).subject(mail.subject.trim());

    // Plusieurs destinataires possibles, séparés par des virgules ou des points-virgules.
    let mut any_to = false;
    for part in mail.to.split([',', ';']) {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        builder = builder.to(parse_mailbox("destinataire", part)?);
        any_to = true;
    }
    if !any_to {
        return Err("Destinataire manquant.".to_string());
    }

    if let Some(id) = mail.in_reply_to.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        builder = builder.in_reply_to(id.to_string());
    }
    if let Some(refs) = mail.references.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        builder = builder.references(refs.to_string());
    }

    let text = SinglePart::builder()
        .header(header::ContentType::TEXT_PLAIN)
        .body(mail.body.clone());

    if mail.attachments.is_empty() {
        return builder
            .singlepart(text)
            .map_err(|e| format!("Message invalide : {e}"));
    }

    let mut parts = MultiPart::mixed().singlepart(text);
    for att in &mail.attachments {
        let content_type = header::ContentType::parse(&att.mime_type).unwrap_or_else(|_| {
            header::ContentType::parse("application/octet-stream")
                .expect("type MIME générique valide")
        });
        parts = parts.singlepart(
            Attachment::new(att.filename.clone()).body(att.bytes.clone(), content_type),
        );
    }
    builder
        .multipart(parts)
        .map_err(|e| format!("Message invalide : {e}"))
}

/// Envoie `mail` avec les réglages SMTP du compte (mêmes identifiants que l'IMAP).
pub fn send_mail(account: &AccountConfig, mail: &OutgoingMail) -> Result<(), String> {
    let host = account.smtp_host.trim();
    if host.is_empty() {
        return Err("Serveur SMTP manquant dans les réglages du compte.".to_string());
    }
    let port: u16 = account
        .smtp_port
        .trim()
        .parse()
        .map_err(|_| format!("Port SMTP invalide : {}", account.smtp_port))?;

    let message = build_message(account.email.trim(), mail)?;

    let username = account.username.trim();
    let password = normalize_password(&account.imap_host, &account.password);
    if password.is_empty() {
        return Err("Mot de passe vide pour ce compte.".to_string());
    }

    let security = account.smtp_security.to_ascii_uppercase();
    let use_starttls = security.contains("STARTTLS") || port == 587;

    let builder = if use_starttls {
        SmtpTransport::starttls_relay(host)
    } else {
        SmtpTransport::relay(host)
    }
    .map_err(|e| format!("Configuration SMTP invalide ({host}) : {e}"))?;

    let transport = builder
        .port(port)
        .timeout(Some(SMTP_TIMEOUT))
        .credentials(Credentials::new(username.to_string(), password))
        .build();

    eprintln!("[SMTP] Envoi via {host}:{port} (STARTTLS={use_starttls})...");
    transport
        .send(&message)
        .map(|_| ())
        .map_err(|e| format!("Envoi SMTP impossible ({host}:{port}) : {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::thread;

    fn sample() -> OutgoingMail {
        OutgoingMail {
            to: "Alice <alice@example.com>, bob@example.com".into(),
            subject: "Re: Facture été".into(),
            body: "Merci !\n\nLe 16/12, Alice a écrit :\n> Bonjour".into(),
            in_reply_to: Some("<abc123@example.com>".into()),
            references: Some("<root@example.com> <abc123@example.com>".into()),
            attachments: Vec::new(),
        }
    }

    fn with_attachments() -> OutgoingMail {
        let mut m = sample();
        m.attachments = vec![
            OutgoingAttachment {
                filename: "Reçu été.pdf".into(),
                mime_type: "application/pdf".into(),
                bytes: b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\nfake pdf bytes".to_vec(),
            },
            OutgoingAttachment {
                filename: "notes.txt".into(),
                mime_type: "text/plain".into(),
                bytes: "Bonjour, ça marche.\n".as_bytes().to_vec(),
            },
        ];
        m
    }

    #[test]
    fn builds_a_reply_with_threading_headers() {
        let msg = build_message("moi@gmx.fr", &sample()).unwrap();
        let raw = String::from_utf8(msg.formatted()).unwrap();
        assert!(raw.contains("From: moi@gmx.fr"), "{raw}");
        assert!(raw.contains("alice@example.com") && raw.contains("bob@example.com"), "{raw}");
        assert!(raw.contains("In-Reply-To: <abc123@example.com>"), "{raw}");
        assert!(raw.contains("References: <root@example.com> <abc123@example.com>"), "{raw}");
        assert!(raw.to_ascii_lowercase().contains("charset=utf-8"), "{raw}");
        // l'objet accentué est encodé (RFC 2047), pas envoyé en brut
        assert!(!raw.contains("Facture été"), "{raw}");
    }

    #[test]
    fn rejects_bad_or_missing_recipients() {
        let mut m = sample();
        m.to = "  ".into();
        assert!(build_message("moi@gmx.fr", &m).is_err());
        m.to = "pas une adresse".into();
        assert!(build_message("moi@gmx.fr", &m).is_err());
        assert!(build_message("", &sample()).is_err());
    }

    #[test]
    fn attachments_round_trip_through_the_mime_message() {
        let mail = with_attachments();
        let msg = build_message("moi@gmx.fr", &mail).unwrap();
        let raw = msg.formatted();

        // On relit le message construit avec le même analyseur que pour la réception.
        let content = proton_rust::extract_message_content(&raw);
        assert_eq!(content.attachments.len(), 2, "{:?}", content.attachments.iter().map(|a| &a.filename).collect::<Vec<_>>());
        let pdf = content.attachments.iter().find(|a| a.mime_type == "application/pdf").unwrap();
        assert_eq!(pdf.filename, "Reçu été.pdf"); // nom accentué conservé
        assert_eq!(pdf.bytes, mail.attachments[0].bytes); // octets identiques (binaire inclus)
        let txt = content.attachments.iter().find(|a| a.filename == "notes.txt").unwrap();
        assert_eq!(txt.bytes, mail.attachments[1].bytes);

        // le texte de la réponse est toujours le corps du message
        let parsed = proton_rust::inspect_email(&raw);
        assert!(parsed.text_body.contains("Merci !"), "{}", parsed.text_body);
        assert_eq!(parsed.attachments_count, 2);
    }

    #[test]
    fn mime_guessing_and_size_budget() {
        assert_eq!(guess_mime("Facture.PDF"), "application/pdf");
        assert_eq!(guess_mime("photo.JPG"), "image/jpeg");
        assert_eq!(guess_mime("archive.tar.gz"), "application/gzip");
        assert_eq!(guess_mime("sans_extension"), "application/octet-stream");
        assert_eq!(guess_mime("bizarre.xyz"), "application/octet-stream");

        assert!(check_attachment_budget(0, MAX_ATTACHMENTS_BYTES).is_ok());
        assert!(check_attachment_budget(MAX_ATTACHMENTS_BYTES, 1).is_err());
        assert!(check_attachment_budget(usize::MAX, 10).is_err()); // pas de débordement
    }

    /// Mini serveur SMTP (texte clair) qui mémorise ce qu'on lui envoie.
    fn fake_smtp() -> (u16, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let log = Arc::new(Mutex::new(Vec::new()));
        let log2 = Arc::clone(&log);
        thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut w = stream.try_clone().unwrap();
            let mut r = BufReader::new(stream);
            w.write_all(b"220 fake ESMTP\r\n").unwrap();
            let mut line = String::new();
            let mut in_data = false;
            loop {
                line.clear();
                if r.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let l = line.trim_end().to_string();
                log2.lock().unwrap().push(l.clone());
                if in_data {
                    if l == "." {
                        in_data = false;
                        w.write_all(b"250 queued\r\n").unwrap();
                    }
                    continue;
                }
                let up = l.to_ascii_uppercase();
                if up.starts_with("EHLO") {
                    w.write_all(b"250-fake\r\n250 AUTH PLAIN LOGIN\r\n").unwrap();
                } else if up.starts_with("AUTH PLAIN") {
                    w.write_all(b"235 ok\r\n").unwrap();
                } else if up.starts_with("AUTH LOGIN") {
                    w.write_all(b"334 VXNlcm5hbWU6\r\n").unwrap();
                } else if up.starts_with("MAIL FROM") || up.starts_with("RCPT TO") {
                    w.write_all(b"250 ok\r\n").unwrap();
                } else if up == "DATA" {
                    in_data = true;
                    w.write_all(b"354 go\r\n").unwrap();
                } else if up == "QUIT" {
                    w.write_all(b"221 bye\r\n").unwrap();
                    break;
                } else {
                    w.write_all(b"250 ok\r\n").unwrap();
                }
            }
        });
        (port, log)
    }

    #[test]
    fn delivers_the_message_to_an_smtp_server() {
        let (port, log) = fake_smtp();
        // Transport sans TLS, uniquement pour le test local.
        let msg = build_message("moi@gmx.fr", &sample()).unwrap();
        let transport = SmtpTransport::builder_dangerous("127.0.0.1").port(port).build();
        transport.send(&msg).expect("envoi vers le faux serveur");
        let log = log.lock().unwrap();
        assert!(log.iter().any(|l| l.starts_with("MAIL FROM:<moi@gmx.fr>")), "{log:?}");
        assert!(log.iter().any(|l| l.starts_with("RCPT TO:<alice@example.com>")), "{log:?}");
        assert!(log.iter().any(|l| l.starts_with("RCPT TO:<bob@example.com>")), "{log:?}");
        assert!(log.iter().any(|l| l.starts_with("In-Reply-To: <abc123@example.com>")), "{log:?}");
    }

    #[test]
    fn delivers_a_message_with_attachments() {
        let (port, log) = fake_smtp();
        let msg = build_message("moi@gmx.fr", &with_attachments()).unwrap();
        let transport = SmtpTransport::builder_dangerous("127.0.0.1").port(port).build();
        transport.send(&msg).expect("envoi vers le faux serveur");
        let log = log.lock().unwrap();
        assert!(log.iter().any(|l| l.to_ascii_lowercase().starts_with("content-type: multipart/mixed")), "{log:?}");
        assert!(log.iter().any(|l| l.to_ascii_lowercase().contains("content-disposition: attachment")), "{log:?}");
        assert!(log.iter().any(|l| l.to_ascii_lowercase().contains("application/pdf")), "{log:?}");
    }

    /// Garde-fou : établir une connexion TLS ne doit JAMAIS paniquer (conflit de fournisseurs
    /// cryptographiques `rustls`). Vers un port qui n'est pas du TLS, on attend une simple erreur.
    #[test]
    fn tls_setup_does_not_panic() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let _ = s.write_all(b"pas du TLS\r\n");
            }
        });
        let account = AccountConfig {
            provider_name: "Test".into(),
            email: "moi@gmx.fr".into(),
            username: "moi@gmx.fr".into(),
            password: "secret".into(),
            imap_host: "imap.gmx.com".into(),
            imap_port: "993".into(),
            imap_security: "SSL/TLS".into(),
            smtp_host: "localhost".into(),
            smtp_port: port.to_string(),
            smtp_security: "SSL/TLS".into(),
        };
        let res = std::panic::catch_unwind(|| send_mail(&account, &sample()));
        assert!(res.is_ok(), "panique pendant l'initialisation TLS");
        assert!(res.unwrap().is_err());
    }
}
