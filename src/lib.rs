pub mod rich;
pub use rich::{collect_image_srcs, Align, Block, Column, Span};

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use mail_parser::MessageParser;
use std::net::{IpAddr, ToSocketAddrs};
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct ParsedEmail {
    pub from: String,
    pub to: String,
    pub subject: String,
    /// Horodatage Unix UTC — l'affichage utilise toujours le fuseau local *courant*.
    pub date_ts: Option<i64>,
    /// Date d'origine (RFC3339 avec offset), pour l'inspecteur.
    pub date: String,
    pub text_body: String,
    pub attachments_count: usize,
    /// Adresse seule de l'expéditeur (sans le nom).
    pub from_email: String,
    /// Adresse seule de `Reply-To` (vide s'il n'y en a pas).
    pub reply_to_email: String,
    /// `Message-ID` sans chevrons.
    pub message_id: String,
    /// Identifiants de `References` (sinon `In-Reply-To`), sans chevrons.
    pub references: Vec<String>,
}

/// Pièce jointe (ou image inline référencée par `cid:`) extraite d'un message.
#[derive(Debug, Clone)]
pub struct MailAttachment {
    pub filename: String,
    pub mime_type: String,
    pub content_id: Option<String>,
    pub bytes: Vec<u8>,
}

/// Contenu « annexe » d'un message : fichiers joints, images `data:` et URL d'images distantes.
#[derive(Debug, Clone, Default)]
pub struct MessageContent {
    /// Parties MIME non textuelles (fichiers joints + images inline `cid:`).
    pub attachments: Vec<MailAttachment>,
    /// Images `data:image/...;base64,` trouvées dans le HTML.
    pub inline_data_images: Vec<MailAttachment>,
    /// URL `http(s)://` d'images référencées par le HTML.
    pub remote_urls: Vec<String>,
}

/// Extrait la valeur brute de l'en-tête `Subject:` depuis un email ou un bloc d'en-têtes.
pub fn extract_subject(raw_email: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(raw_email);
    let mut current_subject: Option<String> = None;

    for line in text.lines() {
        if line.is_empty() {
            break;
        }

        if line.starts_with(' ') || line.starts_with('\t') {
            if let Some(ref mut subj) = current_subject {
                subj.push(' ');
                subj.push_str(line.trim());
            }
            continue;
        }

        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("subject") {
                current_subject = Some(value.trim().to_string());
            } else if current_subject.is_some() {
                break;
            }
        }
    }

    current_subject
}

/// Garantit une chaîne UTF-8 valide en remplaçant toute séquence invalide par `U+FFFD`.
pub fn ensure_valid_utf8(input: &[u8]) -> String {
    String::from_utf8_lossy(input).into_owned()
}

/// Décode un jeton RFC 2047 de forme `=?charset?encoding?encoded_text?=`.
fn decode_encoded_word(token: &str) -> Option<String> {
    let inner = token.strip_prefix("=?")?.strip_suffix("?=")?;
    let (charset, rest) = inner.split_once('?')?;
    let (encoding, payload) = rest.split_once('?')?;

    let raw_bytes: Vec<u8> = match encoding.to_ascii_uppercase().as_str() {
        "B" => STANDARD.decode(payload.as_bytes()).ok()?,
        "Q" => decode_q_encoding(payload.as_bytes()),
        _ => return None,
    };

    match charset.to_ascii_lowercase().as_str() {
        "utf-8" | "utf8" | "us-ascii" | "ascii" => Some(ensure_valid_utf8(&raw_bytes)),
        "iso-8859-1" | "latin1" => Some(raw_bytes.into_iter().map(|b| b as char).collect()),
        _ => Some(ensure_valid_utf8(&raw_bytes)),
    }
}

/// Décodage Quoted-Printable spécifique RFC 2047 (`_` -> espace, `=XX` -> octet hexadécimal).
fn decode_q_encoding(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;

    while i < bytes.len() {
        match bytes[i] {
            b'_' => {
                out.push(b' ');
                i += 1;
            }
            b'=' if i + 2 < bytes.len() => {
                let hex_str = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
                if let Some(byte_val) = hex_str.and_then(|s| u8::from_str_radix(s, 16).ok()) {
                    out.push(byte_val);
                    i += 3;
                    continue;
                }
                out.push(bytes[i]);
                i += 1;
            }
            other => {
                out.push(other);
                i += 1;
            }
        }
    }

    out
}

/// Décode une chaîne contenant un ou plusieurs mots encodés RFC 2047.
pub fn decode_rfc2047(input: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let mut cursor = 0;

    while let Some(rel_start) = input[cursor..].find("=?") {
        let start = cursor + rel_start;
        result.push_str(&input[cursor..start]);

        let after_prefix = start + 2;
        if let Some(rel_end) = input[after_prefix..].find("?=") {
            let end = after_prefix + rel_end + 2;
            let token = &input[start..end];
            if let Some(decoded) = decode_encoded_word(token) {
                result.push_str(&decoded);
                cursor = end;
                continue;
            }
        }

        result.push_str("=?");
        cursor = after_prefix;
    }

    result.push_str(&input[cursor..]);
    ensure_valid_utf8(result.as_bytes())
}

/// Pipeline complet : extrait `Subject`, décode RFC 2047 et sécurise l'UTF-8.
pub fn parse_subject_safe(raw_email: &[u8]) -> String {
    match extract_subject(raw_email) {
        Some(raw_subject) => decode_rfc2047(&raw_subject),
        None => String::new(),
    }
}

/// Parse un email brut complet avec `mail-parser` tout en conservant le repli sûr sur `Subject`.

/// Instant UTC (Unix) extrait d'un en-tête Date.
fn email_date_to_utc_ts(d: &mail_parser::DateTime) -> i64 {
    d.to_timestamp()
}

/// Formate un timestamp UTC dans le fuseau local *actuel* de l'appareil (DST, voyage, etc.).
pub fn format_ts_local(ts: i64, fmt: &str) -> String {
    use chrono::{Local, TimeZone};
    match Local.timestamp_opt(ts, 0).single() {
        Some(local) => local.format(fmt).to_string(),
        None => String::new(),
    }
}

/// Date courte liste : `25/12 16:30` selon le fuseau local courant.
pub fn format_mail_date_short(ts: Option<i64>, fallback: &str) -> String {
    if let Some(ts) = ts {
        let s = format_ts_local(ts, "%d/%m %H:%M");
        if !s.is_empty() {
            return s;
        }
    }
    fallback_short_date(fallback)
}

/// Date longue lecture : `25/12/2026 16:30` selon le fuseau local courant.
pub fn format_mail_date_long(ts: Option<i64>, fallback: &str) -> String {
    if let Some(ts) = ts {
        let s = format_ts_local(ts, "%d/%m/%Y %H:%M");
        if !s.is_empty() {
            return s;
        }
    }
    fallback_long_date(fallback)
}

fn fallback_short_date(date: &str) -> String {
    let b = date.as_bytes();
    if b.len() >= 16
        && b[4] == b'-'
        && b[7] == b'-'
        && (b[10] == b'T' || b[10] == b' ')
        && b[13] == b':'
    {
        format!("{}/{} {}", &date[8..10], &date[5..7], &date[11..16])
    } else {
        date.to_string()
    }
}

fn fallback_long_date(date: &str) -> String {
    let b = date.as_bytes();
    if b.len() >= 16
        && b[4] == b'-'
        && b[7] == b'-'
        && (b[10] == b'T' || b[10] == b' ')
        && b[13] == b':'
    {
        format!(
            "{}/{}/{} {}",
            &date[8..10],
            &date[5..7],
            &date[0..4],
            &date[11..16]
        )
    } else {
        date.to_string()
    }
}

pub fn inspect_email(raw_email: &[u8]) -> ParsedEmail {
    if let Some(msg) = MessageParser::new().parse(raw_email) {
        let from = msg
            .from()
            .and_then(|list| list.first())
            .map(|addr| match (addr.name(), addr.address()) {
                (Some(name), Some(email)) => format!("{name} <{email}>"),
                (None, Some(email)) => email.to_string(),
                (Some(name), None) => name.to_string(),
                (None, None) => String::new(),
            })
            .unwrap_or_default();

        let to = msg
            .to()
            .map(|list| {
                list.mailboxes()
                    .map(|addr| match (addr.name(), addr.address()) {
                        (Some(name), Some(email)) => format!("{name} <{email}>"),
                        (None, Some(email)) => email.to_string(),
                        (Some(name), None) => name.to_string(),
                        (None, None) => String::new(),
                    })
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();

        let subject = msg
            .subject()
            .map(|s| ensure_valid_utf8(s.as_bytes()))
            .unwrap_or_else(|| parse_subject_safe(raw_email));

        let (date_ts, date) = match msg.date() {
            Some(d) => (Some(email_date_to_utc_ts(&d)), d.to_rfc3339()),
            None => (None, String::new()),
        };

        let text_body = readable_body(&msg);

        let attachments_count = attachment_parts(&msg)
            .iter()
            .filter(|p| {
                // un logo/une image inline référencée par `cid:` n'est pas une « pièce jointe »
                !(p.content_id().is_some() && part_mime_type(p).starts_with("image/"))
            })
            .count();

        let first_email = |list: Option<mail_parser::AddressList<'_>>| -> String {
            list.and_then(|l| l.mailboxes().next().and_then(|m| m.address().map(str::to_string)))
                .unwrap_or_default()
        };
        let from_email = first_email(msg.from());
        let reply_to_email = first_email(msg.reply_to());
        let message_id = msg.message_id().unwrap_or("").trim().to_string();
        let mut references: Vec<String> = msg
            .references()
            .map(|l| l.iter().map(|s| s.trim().to_string()).collect())
            .unwrap_or_default();
        if references.is_empty() {
            references = msg
                .in_reply_to()
                .map(|l| l.iter().map(|s| s.trim().to_string()).collect())
                .unwrap_or_default();
        }
        references.retain(|r| !r.is_empty());

        ParsedEmail {
            from,
            to,
            subject,
            date_ts,
            date,
            text_body,
            attachments_count,
            from_email,
            reply_to_email,
            message_id,
            references,
        }
    } else {
        ParsedEmail {
            from: String::new(),
            to: String::new(),
            subject: parse_subject_safe(raw_email),
            date_ts: None,
            date: String::new(),
            text_body: String::new(),
            attachments_count: 0,
            from_email: String::new(),
            reply_to_email: String::new(),
            message_id: String::new(),
            references: Vec::new(),
        }
    }
}


// ---------------------------------------------------------------------------
// Téléchargement d'images distantes (protégé contre l'accès au réseau local)
// ---------------------------------------------------------------------------

const REMOTE_IMAGE_MAX_BYTES: u64 = 10 * 1024 * 1024;
const MAX_REDIRECTS: usize = 4;

fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || o[0] == 0
                || (o[0] == 100 && (o[1] & 0xc0) == 64)) // 100.64.0.0/10 (CGNAT)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_ip(IpAddr::V4(v4));
            }
            let seg = v6.segments();
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg[0] & 0xfe00) == 0xfc00 // fc00::/7 (ULA)
                || (seg[0] & 0xffc0) == 0xfe80) // fe80::/10 (lien local)
        }
    }
}

/// Extrait (hôte, port) d'une URL http(s).
fn parse_http_url(url: &str) -> Option<(String, u16)> {
    let lower = url.to_ascii_lowercase();
    let (prefix_len, default_port) = if lower.starts_with("https://") {
        (8, 443)
    } else if lower.starts_with("http://") {
        (7, 80)
    } else {
        return None;
    };
    let authority = url[prefix_len..].split(['/', '?', '#']).next()?;
    let authority = authority.rsplit('@').next()?; // ignore user:pass@

    if let Some(stripped) = authority.strip_prefix('[') {
        let end = stripped.find(']')?;
        let host = &stripped[..end];
        let port = stripped[end + 1..]
            .strip_prefix(':')
            .and_then(|p| p.parse().ok())
            .unwrap_or(default_port);
        return Some((host.to_string(), port));
    }

    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, p.parse().ok()?),
        None => (authority, default_port),
    };
    if host.is_empty() {
        None
    } else {
        Some((host.to_string(), port))
    }
}

/// Refuse les URL dont l'hôte se résout vers une adresse locale/privée.
fn check_public_target(url: &str) -> Result<(), String> {
    let (host, port) = parse_http_url(url).ok_or_else(|| "URL non supportée".to_string())?;
    let addrs: Vec<_> = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|e| format!("Résolution DNS impossible pour {host} : {e}"))?
        .collect();
    if addrs.is_empty() || addrs.iter().any(|a| !is_public_ip(a.ip())) {
        return Err(format!(
            "Adresse locale ou privée bloquée ({host}) : protection du réseau local"
        ));
    }
    Ok(())
}

fn resolve_location(current: &str, location: &str) -> Result<String, String> {
    let lower = location.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return Ok(location.to_string());
    }
    let scheme_end = current.find("://").ok_or("URL invalide")? + 3;
    let scheme = &current[..scheme_end];
    if let Some(rest) = location.strip_prefix("//") {
        return Ok(format!("{scheme}{rest}"));
    }
    if location.starts_with('/') {
        let authority = current[scheme_end..].split(['/', '?', '#']).next().unwrap_or("");
        return Ok(format!("{scheme}{authority}{location}"));
    }
    Err("Redirection relative non supportée".to_string())
}

/// Télécharge une image distante (≤ 10 Mo, délai 20 s). Les redirections sont suivies à la main
/// pour revérifier à chaque étape que la cible n'est pas sur le réseau local.
pub fn download_remote_image(url: &str) -> Result<Vec<u8>, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(20)))
        .max_redirects(0)
        .http_status_as_error(false)
        .user_agent("Mozilla/5.0 (X11; Linux x86_64; rv:128.0) Gecko/20100101 Firefox/128.0")
        .build()
        .into();

    let mut current = url.to_string();
    for _ in 0..=MAX_REDIRECTS {
        check_public_target(&current)?;
        let resp = agent
            .get(&current)
            .header(
                "Accept",
                "image/avif,image/webp,image/png,image/jpeg,image/*;q=0.8,*/*;q=0.5",
            )
            .call()
            .map_err(|e| format!("Téléchargement échoué : {e}"))?;

        let status = resp.status().as_u16();
        if (300..400).contains(&status) {
            let location = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| format!("HTTP {status} sans destination"))?
                .to_string();
            current = resolve_location(&current, &location)?;
            continue;
        }
        if !(200..300).contains(&status) {
            return Err(format!("HTTP {status}"));
        }
        return resp
            .into_body()
            .with_config()
            .limit(REMOTE_IMAGE_MAX_BYTES)
            .read_to_vec()
            .map_err(|e| format!("Lecture HTTP échouée : {e}"));
    }
    Err("Trop de redirections".to_string())
}

/// Brouillon de réponse prêt à être modifié puis envoyé.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReplyDraft {
    pub to: String,
    pub subject: String,
    /// Corps : deux lignes vides (pour écrire au-dessus), puis le message cité (`> …`).
    pub body: String,
    pub in_reply_to: Option<String>,
    pub references: Option<String>,
}

fn reply_date(ts: Option<i64>, fallback: &str) -> String {
    if let Some(ts) = ts {
        let s = format_ts_local(ts, "%d/%m/%Y à %H:%M");
        if !s.is_empty() {
            return s;
        }
    }
    fallback_long_date(fallback).replace(' ', " à ")
}

/// Prépare la réponse à `original` : destinataire (Reply-To sinon From), objet « Re: … »,
/// citation du message, et en-têtes de fil de discussion (`In-Reply-To`, `References`).
pub fn build_reply_draft(original: &ParsedEmail) -> ReplyDraft {
    let to = if !original.reply_to_email.trim().is_empty() {
        original.reply_to_email.trim().to_string()
    } else {
        original.from_email.trim().to_string()
    };

    let subject = original.subject.trim();
    let lower = subject.to_lowercase();
    let subject = if lower.starts_with("re:") || lower.starts_with("re :") {
        subject.to_string()
    } else if subject.is_empty() {
        "Re:".to_string()
    } else {
        format!("Re: {subject}")
    };

    const MAX_QUOTED_CHARS: usize = 6000;
    let quoted_src: String = original.text_body.chars().take(MAX_QUOTED_CHARS).collect();
    let quoted = quoted_src
        .lines()
        .map(|l| if l.trim().is_empty() { ">".to_string() } else { format!("> {l}") })
        .collect::<Vec<_>>()
        .join("\n");
    let who = if original.from.trim().is_empty() { "l'expéditeur" } else { original.from.trim() };
    let when = reply_date(original.date_ts, &original.date);
    let header = if when.is_empty() {
        format!("{who} a écrit :")
    } else {
        format!("Le {when}, {who} a écrit :")
    };
    let body = format!("\n\n{header}\n{quoted}\n");

    let id = original.message_id.trim();
    let in_reply_to = if id.is_empty() { None } else { Some(format!("<{id}>")) };
    let mut refs: Vec<String> = original
        .references
        .iter()
        .map(|r| format!("<{}>", r.trim_matches(['<', '>'])))
        .collect();
    if !id.is_empty() {
        refs.push(format!("<{id}>"));
    }
    let references = if refs.is_empty() { None } else { Some(refs.join(" ")) };

    ReplyDraft {
        to,
        subject,
        body,
        in_reply_to,
        references,
    }
}

/// Corps HTML du message sous forme de blocs (texte, liens, images dans l'ordre).
/// Vide si le message n'a pas de vraie partie HTML (on affiche alors `ParsedEmail::text_body`).
pub fn message_blocks(raw_email: &[u8]) -> Vec<Block> {
    use mail_parser::PartKind;
    let Some(msg) = MessageParser::new().parse(raw_email) else {
        return Vec::new();
    };
    let has_real_html = msg
        .root()
        .parts()
        .any(|p| matches!(p.kind(), PartKind::Html) && !p.is_attachment());
    if !has_real_html {
        return Vec::new();
    }
    msg.body_html(0)
        .map(|html| rich::html_to_blocks(&html))
        .unwrap_or_default()
}

/// Raccourcit les URL très longues (liens de suivi des newsletters) en `[lien : domaine]`.
fn shorten_long_urls(text: &str) -> String {
    const MAX_URL_LEN: usize = 60;
    text.lines()
        .map(|line| {
            line.split(' ')
                .map(|tok| {
                    let core = tok.trim_start_matches(['<', '(', '[']);
                    let lower = core.to_ascii_lowercase();
                    if tok.len() > MAX_URL_LEN
                        && (lower.starts_with("http://") || lower.starts_with("https://"))
                    {
                        let host = core
                            .split("://")
                            .nth(1)
                            .and_then(|r| r.split(['/', '?', '>', ')', ']']).next())
                            .unwrap_or("");
                        format!("[lien : {host}]")
                    } else {
                        tok.to_string()
                    }
                })
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Supprime les espaces de fin de ligne et réduit les suites de lignes vides à une seule.
fn tidy_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut blank_run = 0;
    for line in text.lines() {
        let line = line.trim_end().replace('\u{a0}', " ");
        if line.trim().is_empty() {
            blank_run += 1;
            if blank_run > 1 {
                continue;
            }
            out.push('\n');
        } else {
            blank_run = 0;
            out.push_str(&line);
            out.push('\n');
        }
    }
    out.trim().to_string()
}

/// Texte lisible du message : pour les mails HTML (newsletters…), conversion du HTML en texte
/// (liens de suivi et balises disparaissent) ; sinon version texte brut, URL longues raccourcies.
fn readable_body(msg: &mail_parser::Message) -> String {
    use mail_parser::PartKind;

    let has_real_html = msg
        .root()
        .parts()
        .any(|p| matches!(p.kind(), PartKind::Html) && !p.is_attachment());

    if has_real_html {
        if let Some(html) = msg.body_html(0) {
            let html = html.into_owned();
            let blocks = rich::html_to_blocks(&html);
            let text = shorten_long_urls(&tidy_text(&rich::blocks_to_text(&blocks)));
            if text.chars().filter(|c| c.is_alphanumeric()).count() >= 3 {
                return text;
            }
        }
    }

    let plain = msg
        .body_text(0)
        .map(|cow| ensure_valid_utf8(cow.as_bytes()))
        .unwrap_or_default();
    shorten_long_urls(&tidy_text(&plain))
}

fn find_ci_ascii(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|w| w.eq_ignore_ascii_case(needle))
}

fn decode_base64_clean(bytes: &[u8]) -> Option<Vec<u8>> {
    let cleaned: Vec<u8> = bytes
        .iter()
        .copied()
        .filter(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
        .collect();
    if cleaned.is_empty() {
        return None;
    }
    STANDARD.decode(&cleaned).ok()
}

/// Décode une URI `data:image/...;base64,...` en octets.
pub fn decode_data_uri_image(src: &str) -> Option<Vec<u8>> {
    let (meta, data) = src.split_once(',')?;
    if !meta.to_ascii_lowercase().starts_with("data:image/")
        || !meta.to_ascii_lowercase().ends_with(";base64")
    {
        return None;
    }
    decode_base64_clean(data.as_bytes())
}

fn part_mime_type(part: &mail_parser::MessagePart<'_>) -> String {
    part.content_type()
        .map(|ct| match ct.subtype() {
            Some(sub) => format!("{}/{}", ct.ctype(), sub),
            None => ct.ctype().to_string(),
        })
        .unwrap_or_else(|| "application/octet-stream".to_string())
        .to_ascii_lowercase()
}

/// Parties « fichier » du message racine : pièces jointes déclarées, parties binaires (dont les images
/// inline `cid:` — que `mail-parser` range dans le corps HTML plutôt que dans `attachments()`),
/// et messages `message/rfc822` joints. Les parties textuelles du corps sont exclues.
fn attachment_parts<'m>(msg: &'m mail_parser::Message) -> Vec<mail_parser::MessagePart<'m>> {
    use mail_parser::PartKind;
    msg.root()
        .parts()
        .filter(|p| {
            p.is_attachment()
                || p.is_message()
                || matches!(p.kind(), PartKind::Binary | PartKind::InlineBinary)
        })
        .collect()
}

fn clean_content_id(raw: &str) -> Option<String> {
    let id = raw.trim().trim_start_matches('<').trim_end_matches('>').trim();
    if id.is_empty() {
        None
    } else {
        Some(id.to_string())
    }
}

/// Analyse le HTML et repère les images `data:` (décodées) et les URL `http(s)` (listées).
fn extract_html_images(html: &str, out: &mut MessageContent) {
    let bytes = html.as_bytes();
    let mut cursor = 0;

    while let Some(rel) = find_ci_ascii(&bytes[cursor..], b"<img") {
        let tag_start = cursor + rel;
        let Some(end_rel) = bytes[tag_start..].iter().position(|&b| b == b'>') else {
            break;
        };
        let tag_end = tag_start + end_rel;
        let tag_str = String::from_utf8_lossy(&bytes[tag_start..tag_end]).into_owned();
        cursor = tag_end + 1;

        let Some(src_rel) = find_ci_ascii(tag_str.as_bytes(), b"src=") else {
            continue;
        };
        let rest = tag_str[src_rel + 4..].trim_start();

        let raw_src = if let Some(after_q) = rest.strip_prefix('"') {
            after_q.split('"').next().unwrap_or("")
        } else if let Some(after_q) = rest.strip_prefix('\'') {
            after_q.split('\'').next().unwrap_or("")
        } else {
            rest.split_whitespace().next().unwrap_or("")
        };

        let src = raw_src
            .replace("&amp;", "&")
            .replace("&#38;", "&")
            .replace("&#x26;", "&")
            .trim()
            .to_string();
        let lower = src.to_ascii_lowercase();

        if lower.starts_with("data:image/") {
            if let Some((meta, data)) = src.split_once(',') {
                if meta.to_ascii_lowercase().ends_with(";base64") {
                    if let Some(img_bytes) = decode_base64_clean(data.as_bytes()) {
                        let mime_type = meta[5..]
                            .split(';')
                            .next()
                            .unwrap_or("image/png")
                            .to_ascii_lowercase();
                        let ext = mime_type.split('/').nth(1).unwrap_or("img").to_string();
                        let n = out.inline_data_images.len() + 1;
                        out.inline_data_images.push(MailAttachment {
                            filename: format!("image_integree_{n}.{ext}"),
                            mime_type,
                            content_id: None,
                            bytes: img_bytes,
                        });
                    }
                }
            }
        } else if (lower.starts_with("http://") || lower.starts_with("https://"))
            && out.remote_urls.len() < 30
            && !out.remote_urls.contains(&src)
        {
            out.remote_urls.push(src);
        }
    }
}

/// Extrait les pièces jointes, les images inline (`cid:`), les images `data:` et les URL d'images distantes.
///
/// S'appuie sur `mail-parser` (décodage des charsets, MIME imbriqué, boundaries mal formées…).
pub fn extract_message_content(raw_email: &[u8]) -> MessageContent {
    let mut out = MessageContent::default();
    let Some(msg) = MessageParser::new().parse(raw_email) else {
        return out;
    };

    for (idx, part) in attachment_parts(&msg).into_iter().enumerate() {
        let mime_type = part_mime_type(&part);
        let content_id = part.content_id().and_then(clean_content_id);

        let mut filename = part.attachment_name().map(decode_rfc2047);
        if filename.as_deref().map(str::trim).unwrap_or("").is_empty() {
            filename = None;
        }
        let filename = filename.unwrap_or_else(|| {
            if part.is_message() {
                let subj = part
                    .nested()
                    .and_then(|m| m.subject().map(str::to_string))
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "message".to_string());
                format!("{subj}.eml")
            } else {
                let ext = mime_type.split('/').nth(1).unwrap_or("bin");
                match &content_id {
                    Some(cid) => format!("{cid}.{ext}"),
                    None => format!("piece_jointe_{}.{}", idx + 1, ext),
                }
            }
        });

        out.attachments.push(MailAttachment {
            filename,
            mime_type,
            content_id,
            bytes: part.decoded().into_owned(),
        });
    }

    if let Some(html) = msg.body_html(0) {
        extract_html_images(&html, &mut out);
    }

    out
}

/// Construit une page HTML autonome pour affichage dans un navigateur :
/// les images `cid:` sont remplacées par des `data:` URI, aucun script n'est exécutable (CSP),
/// et les images distantes ne sont autorisées que si `allow_remote` est vrai.
pub fn build_html_view(raw_email: &[u8], allow_remote: bool) -> Option<String> {
    let msg = MessageParser::new().parse(raw_email)?;
    let mut html = msg.body_html(0)?.into_owned();

    for part in attachment_parts(&msg) {
        let mime_type = part_mime_type(&part);
        if !mime_type.starts_with("image/") {
            continue;
        }
        let Some(cid) = part.content_id().and_then(clean_content_id) else {
            continue;
        };
        let data_uri = format!("data:{mime_type};base64,{}", STANDARD.encode(part.decoded()));
        for prefix in ["cid:", "CID:", "Cid:"] {
            html = html.replace(&format!("{prefix}{cid}"), &data_uri);
        }
    }

    let img_src = if allow_remote {
        "data: https: http:"
    } else {
        "data:"
    };
    let title = msg
        .subject()
        .unwrap_or("Message")
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");

    Some(format!(
        "<!doctype html><html><head><meta charset=\"utf-8\">\
<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; img-src {img_src}; style-src 'unsafe-inline'; font-src data:\">\
<meta name=\"referrer\" content=\"no-referrer\"><base target=\"_blank\">\
<title>{title}</title></head><body>{html}</body></html>"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    // PNG 1x1 valide
    const PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

    fn sample_mail() -> Vec<u8> {
        format!(
            "From: =?UTF-8?Q?Andr=C3=A9?= <andre@example.com>\r\n\
To: bob@example.com, \"Carol\" <carol@example.com>\r\n\
Subject: =?UTF-8?Q?Facture_=C3=A9t=C3=A9?=\r\n\
Date: Wed, 16 Dec 2026 22:00:00 +0100\r\n\
MIME-Version: 1.0\r\n\
Content-Type: multipart/mixed; boundary=\"MIX\"\r\n\r\n\
--MIX\r\n\
Content-Type: multipart/related; boundary=\"REL\"\r\n\r\n\
--REL\r\n\
Content-Type: multipart/alternative; boundary=\"ALT\"\r\n\r\n\
--ALT\r\n\
Content-Type: text/plain; charset=utf-8\r\n\
Content-Transfer-Encoding: quoted-printable\r\n\r\n\
Bonjour =C3=A9t=C3=A9\r\n\
--ALT\r\n\
Content-Type: text/html; charset=utf-8\r\n\r\n\
<html><body><p>Bonjour <b>Bob</b></p><img src=\"cid:logo@x\"><img src=\"https://exemple.org/t.png\"></body></html>\r\n\
--ALT--\r\n\
--REL\r\n\
Content-Type: image/png; name=\"logo.png\"\r\n\
Content-ID: <logo@x>\r\n\
Content-Disposition: inline; filename=\"logo.png\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
{PNG_B64}\r\n\
--REL--\r\n\
--MIX\r\n\
Content-Type: application/pdf; name=\"=?UTF-8?Q?Re=C3=A7u.pdf?=\"\r\n\
Content-Disposition: attachment; filename=\"=?UTF-8?Q?Re=C3=A7u.pdf?=\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
JVBERi0xLjQKJSVFT0YK\r\n\
--MIX--\r\n"
        )
        .into_bytes()
    }

    #[test]
    fn parses_headers_and_body() {
        let p = inspect_email(&sample_mail());
        assert_eq!(p.subject, "Facture été");
        assert!(p.from.contains("André"));
        assert!(p.to.contains("bob@example.com") && p.to.contains("carol@example.com"));
        // Le message a une partie HTML : c'est elle qui est convertie en texte lisible.
        assert!(p.text_body.contains("Bonjour Bob"), "{}", p.text_body);
        assert_eq!(p.attachments_count, 1); // le logo inline `cid:` n'est pas une pièce jointe
    }

    #[test]
    fn extracts_attachments_inline_image_and_remote_urls() {
        let c = extract_message_content(&sample_mail());
        assert_eq!(c.attachments.len(), 2, "{:?}", c.attachments.iter().map(|a| (&a.filename, &a.mime_type)).collect::<Vec<_>>());
        let logo = c.attachments.iter().find(|a| a.mime_type == "image/png").unwrap();
        assert_eq!(logo.content_id.as_deref(), Some("logo@x"));
        assert_eq!(&logo.bytes[1..4], b"PNG");
        let pdf = c.attachments.iter().find(|a| a.mime_type == "application/pdf").unwrap();
        assert_eq!(pdf.filename, "Reçu.pdf");
        assert!(pdf.bytes.starts_with(b"%PDF-1.4"));
        assert_eq!(c.remote_urls, vec!["https://exemple.org/t.png".to_string()]);
    }

    #[test]
    fn html_view_inlines_cid_and_blocks_remote() {
        let html = build_html_view(&sample_mail(), false).unwrap();
        assert!(html.contains("data:image/png;base64,"));
        assert!(!html.contains("cid:logo@x"));
        assert!(html.contains("img-src data:;"));
        let html2 = build_html_view(&sample_mail(), true).unwrap();
        assert!(html2.contains("img-src data: https: http:;"));
    }

    #[test]
    fn data_uri_images_are_found() {
        let raw = format!(
            "Content-Type: text/html; charset=utf-8\r\n\r\n<img src=\"data:image/png;base64,{PNG_B64}\">"
        );
        let c = extract_message_content(raw.as_bytes());
        assert_eq!(c.inline_data_images.len(), 1);
    }

    #[test]
    fn plain_text_only_mail_still_gets_html_view() {
        let raw = b"From: a@b.c\r\nSubject: Hi\r\nContent-Type: text/plain\r\n\r\nSalut <script>\r\n";
        let html = build_html_view(raw, false).unwrap();
        assert!(!html.contains("<script>"));
    }

    fn newsletter() -> Vec<u8> {
        let long = "https://t.news.darty.com/r/?id=t1f2deb39,adf47a0a,a49c33d&e=ZW1sLXB1Ymxpc2hlcj1hZG9iZSZlbWwtbmFtZT0xNjIwMDQ5NDcmZGFydHljaWQ9ZW1haWxfYW5pbWNvX3ZlbnRlLWZsYXhibmNlbWVudF8xNzEyMjYtcmVzdGUtMTYyMDA0OTQ3";
        format!(
            "From: Darty <darty@news.darty.com>\r\nSubject: Une surprise\r\nMIME-Version: 1.0\r\n\
Content-Type: multipart/alternative; boundary=\"A\"\r\n\r\n\
--A\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n\
{long}\r\n15€ offerts tous les 150€ d'achats\r\n{long}\r\n\
--A\r\nContent-Type: text/html; charset=utf-8\r\n\r\n\
<html><body><table><tr><td><a href=\"{long}\"><img src=\"https://img.darty.com/b.jpg\" alt=\"Bannière\"></a></td></tr>\
<tr><td><h1>Une surprise vous attend</h1><p>15€ offerts tous les 150€ d'achats</p>\
<p><a href=\"{long}\">J'en profite</a></p></td></tr></table></body></html>\r\n--A--\r\n"
        )
        .into_bytes()
    }

    #[test]
    fn newsletter_body_is_readable_without_tracking_urls() {
        let p = inspect_email(&newsletter());
        assert!(p.text_body.contains("15€ offerts"), "{}", p.text_body);
        assert!(p.text_body.contains("J'en profite"), "{}", p.text_body);
        assert!(p.text_body.contains("Une surprise vous attend"), "{}", p.text_body);
        assert!(!p.text_body.contains("ZW1sLXB1"), "{}", p.text_body);
    }

    #[test]
    fn message_blocks_keep_images_in_order() {
        let blocks = message_blocks(&sample_mail());
        let srcs: Vec<String> = rich::collect_image_srcs(&blocks);
        assert_eq!(srcs, vec!["cid:logo@x".to_string(), "https://exemple.org/t.png".to_string()]);
        // un mail texte brut n'a pas de blocs
        let raw = b"From: a@b.c\r\nSubject: x\r\nContent-Type: text/plain\r\n\r\nSalut\r\n";
        assert!(message_blocks(raw).is_empty());
    }

    #[test]
    fn plain_only_mail_gets_long_urls_shortened() {
        let raw = b"From: a@b.c\r\nSubject: x\r\nContent-Type: text/plain\r\n\r\nVoir https://t.exemple.com/r/?id=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa fin\r\n\r\n\r\n\r\nSalut\r\n";
        let p = inspect_email(raw);
        assert!(p.text_body.contains("[lien : t.exemple.com]"), "{}", p.text_body);
        assert!(p.text_body.contains("fin"));
        assert!(!p.text_body.contains("\n\n\n"));
    }


    #[test]
    fn local_and_private_addresses_are_blocked() {
        for ip in ["127.0.0.1", "10.1.2.3", "192.168.1.1", "172.16.0.9", "169.254.1.1", "0.0.0.0", "100.64.0.1", "::1", "fe80::1", "fd00::1", "::ffff:192.168.0.1"] {
            assert!(!is_public_ip(ip.parse().unwrap()), "{ip} devrait être bloquée");
        }
        for ip in ["8.8.8.8", "93.184.216.34", "2606:4700:4700::1111"] {
            assert!(is_public_ip(ip.parse().unwrap()), "{ip} devrait être autorisée");
        }
    }

    #[test]
    fn url_parsing_and_local_targets() {
        assert_eq!(parse_http_url("https://exemple.org/a.png"), Some(("exemple.org".into(), 443)));
        assert_eq!(parse_http_url("http://exemple.org:8080/x"), Some(("exemple.org".into(), 8080)));
        assert_eq!(parse_http_url("http://user:pw@127.0.0.1/x"), Some(("127.0.0.1".into(), 80)));
        assert_eq!(parse_http_url("http://[::1]:81/x"), Some(("::1".into(), 81)));
        assert_eq!(parse_http_url("ftp://exemple.org/x"), None);
        assert!(check_public_target("http://127.0.0.1:8080/reboot").is_err());
        assert!(check_public_target("http://192.168.1.1/admin").is_err());
        assert!(check_public_target("http://localhost/x").is_err());
        assert!(check_public_target("http://[::1]/x").is_err());
    }

    #[test]
    fn redirect_locations_are_resolved() {
        assert_eq!(resolve_location("https://a.com/x/y", "https://b.com/z").unwrap(), "https://b.com/z");
        assert_eq!(resolve_location("https://a.com/x/y?q=1", "/img.png").unwrap(), "https://a.com/img.png");
        assert_eq!(resolve_location("https://a.com/x", "//cdn.b.com/i.png").unwrap(), "https://cdn.b.com/i.png");
        assert!(resolve_location("https://a.com/x", "relatif.png").is_err());
    }

    #[test]
    fn reply_draft_uses_reply_to_quotes_and_threads() {
        let raw = b"From: Amazon <annonce@amazon.fr>\r\nReply-To: sav@amazon.fr\r\nTo: moi@gmx.fr\r\n\
Subject: Votre colis\r\nDate: Wed, 16 Dec 2026 17:06:14 +0000\r\nMessage-ID: <m2@amazon.fr>\r\n\
References: <m0@amazon.fr> <m1@amazon.fr>\r\nContent-Type: text/plain\r\n\r\nBonjour\r\n\r\nVotre colis est livre.\r\n";
        let p = inspect_email(raw);
        assert_eq!(p.from_email, "annonce@amazon.fr");
        assert_eq!(p.reply_to_email, "sav@amazon.fr");
        assert_eq!(p.message_id, "m2@amazon.fr");
        assert_eq!(p.references, vec!["m0@amazon.fr", "m1@amazon.fr"]);

        let d = build_reply_draft(&p);
        assert_eq!(d.to, "sav@amazon.fr"); // Reply-To prioritaire
        assert_eq!(d.subject, "Re: Votre colis");
        assert!(d.body.starts_with("\n\nLe 16/12/2026 à 17:06, Amazon <annonce@amazon.fr> a écrit :\n> Bonjour\n>\n> Votre colis est livre."), "{:?}", d.body);
        assert_eq!(d.in_reply_to.as_deref(), Some("<m2@amazon.fr>"));
        assert_eq!(d.references.as_deref(), Some("<m0@amazon.fr> <m1@amazon.fr> <m2@amazon.fr>"));

        // « Re: » déjà présent : pas de « Re: Re: » ; sans Reply-To : adresse de l'expéditeur
        let mut p2 = p.clone();
        p2.subject = "RE: Votre colis".into();
        p2.reply_to_email.clear();
        let d2 = build_reply_draft(&p2);
        assert_eq!(d2.subject, "RE: Votre colis");
        assert_eq!(d2.to, "annonce@amazon.fr");
    }

}
