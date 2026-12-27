use std::collections::hash_map::RandomState;
use std::fs::File;
use std::hash::{BuildHasher, Hasher};
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

// Ubuntu Touch 20.04+ (Lomiri), avec repli sur l'ancien namespace (16.04)
const URL_DISPATCHER_TARGETS: &[(&str, &str)] = &[
    ("com.lomiri.URLDispatcher", "/com/lomiri/URLDispatcher"),
    ("com.canonical.URLDispatcher", "/com/canonical/URLDispatcher"),
];

// Cache de détection du service D-Bus URLDispatcher pour éviter les appels
// inutiles et le bruit sur stderr sous desktop Linux (Pop!_OS, etc.).
const DISPATCHER_UNKNOWN: u8 = 0;
const DISPATCHER_LOMIRI: u8 = 1;
const DISPATCHER_CANONICAL: u8 = 2;
const DISPATCHER_UNAVAILABLE: u8 = 3;

static DISPATCHER_STATE: AtomicU8 = AtomicU8::new(DISPATCHER_UNKNOWN);
static HTML_TOKEN_COUNTER: AtomicU64 = AtomicU64::new(0);

const HTML_SERVER_TTL: Duration = Duration::from_secs(120);
const HTML_SERVER_MAX_GETS: u8 = 3;
const HTTP_MAX_REQUEST_BYTES: usize = 8192;

/// Données extraites d'un lien `mailto:`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailtoData {
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub subject: Option<String>,
    pub body: Option<String>,
}

/// Type de lien reconnu et assaini à partir d'un `href` brut.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkTarget {
    Http(String),
    Tel(String),
    Mailto(MailtoData),
}

/// Réinitialise le cache D-Bus (utile si un service a été installé/relancé à chaud).
#[allow(dead_code)]
pub fn reset_dbus_cache() {
    DISPATCHER_STATE.store(DISPATCHER_UNKNOWN, Ordering::Relaxed);
}

/// Décode les entités HTML (`&amp;`, `&#38;`, `&#x26;`, ...) en une seule passe
/// sans toucher au percent-encoding (`%2F`, `%3D`, `%26`, ...) de l'URL.
pub fn decode_html_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;

    while let Some(amp_idx) = rest.find('&') {
        out.push_str(&rest[..amp_idx]);
        let after_amp = &rest[amp_idx + 1..];

        if let Some(semi_idx) = after_amp.find(';') {
            if semi_idx > 0 && semi_idx <= 10 {
                if let Some(decoded) = resolve_html_entity(&after_amp[..semi_idx]) {
                    out.push_str(&decoded);
                    rest = &after_amp[semi_idx + 1..];
                    continue;
                }
            }
        }

        out.push('&');
        rest = after_amp;
    }

    out.push_str(rest);
    out
}

fn resolve_html_entity(entity: &str) -> Option<String> {
    match entity {
        "amp" => Some("&".to_string()),
        "lt" => Some("<".to_string()),
        "gt" => Some(">".to_string()),
        "quot" => Some("\"".to_string()),
        "apos" => Some("'".to_string()),
        "nbsp" => Some(" ".to_string()),
        _ => {
            if let Some(hex) = entity
                .strip_prefix("#x")
                .or_else(|| entity.strip_prefix("#X"))
            {
                let code = u32::from_str_radix(hex, 16).ok()?;
                char::from_u32(code).map(|c| c.to_string())
            } else if let Some(dec) = entity.strip_prefix('#') {
                let code = dec.parse::<u32>().ok()?;
                char::from_u32(code).map(|c| c.to_string())
            } else {
                None
            }
        }
    }
}

fn strip_prefix_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        s.get(prefix.len()..)
    } else {
        None
    }
}

fn pre_clean(raw: &str) -> Result<String, String> {
    let decoded = decode_html_entities(raw);
    let cleaned: String = decoded
        .trim()
        .chars()
        .filter(|c| !matches!(c, '\r' | '\n' | '\t'))
        .collect();

    if cleaned.is_empty() {
        return Err("URL vide".to_string());
    }
    if cleaned.chars().any(|c| c.is_control()) {
        return Err("URL invalide (caractères de contrôle)".to_string());
    }
    Ok(cleaned)
}

fn strip_crlf(s: &str) -> String {
    s.chars()
        .filter(|c| !matches!(c, '\r' | '\n'))
        .collect::<String>()
        .trim()
        .to_string()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Décode `%XX` sans convertir `+` en espace (important pour `mailto:` / RFC 6068).
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }

    String::from_utf8_lossy(&out).into_owned()
}

fn push_addresses(target: &mut Vec<String>, raw_list: &str) {
    for part in raw_list.split(',') {
        let addr = strip_crlf(part);
        if !addr.is_empty() {
            target.push(addr);
        }
    }
}

/// Nettoie, décode les entités HTML et valide une URL `http://` ou `https://`.
pub fn sanitize_http_url(raw: &str) -> Result<String, String> {
    let cleaned = pre_clean(raw)?;
    sanitize_http_cleaned(&cleaned)
}

fn sanitize_http_cleaned(cleaned: &str) -> Result<String, String> {
    let after_scheme = strip_prefix_ascii_case(cleaned, "https://")
        .or_else(|| strip_prefix_ascii_case(cleaned, "http://"))
        .ok_or_else(|| "Schéma non autorisé (seuls http://, https://, tel: et mailto: sont acceptés)".to_string())?;

    if after_scheme.is_empty()
        || after_scheme.starts_with('/')
        || after_scheme.starts_with('?')
        || after_scheme.starts_with('#')
    {
        return Err("URL HTTP(S) sans nom d'hôte".to_string());
    }

    Ok(cleaned.to_string())
}

fn sanitize_tel_cleaned(cleaned: &str) -> Result<String, String> {
    let rest = strip_prefix_ascii_case(cleaned, "tel:")
        .ok_or_else(|| "Schéma tel: attendu".to_string())?
        .trim();

    let (raw_number, raw_params) = rest.split_once(';').unwrap_or((rest, ""));

    let mut number = String::with_capacity(raw_number.len());
    let mut has_digit = false;
    for c in raw_number.chars() {
        if c.is_ascii_digit() {
            has_digit = true;
            number.push(c);
        } else if matches!(c, '+' | '*' | '#') {
            number.push(c);
        } else if matches!(c, ' ' | '-' | '.' | '(' | ')') {
            // Séparateurs visuels supprimés pour compatibilité maximale
        } else {
            return Err("Numéro de téléphone invalide".to_string());
        }
    }

    if !has_digit {
        return Err("Numéro de téléphone vide".to_string());
    }

    let mut out = format!("tel:{number}");
    if !raw_params.is_empty() {
        if !raw_params
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '=' | ';' | '-' | '+' | '*'))
        {
            return Err("Paramètres tel: invalides".to_string());
        }
        out.push(';');
        out.push_str(raw_params);
    }

    Ok(out)
}

fn parse_mailto_cleaned(cleaned: &str) -> Result<MailtoData, String> {
    let rest = strip_prefix_ascii_case(cleaned, "mailto:")
        .ok_or_else(|| "Schéma mailto: attendu".to_string())?;

    let (addr_part, query_part) = rest.split_once('?').unwrap_or((rest, ""));

    let mut data = MailtoData {
        to: Vec::new(),
        cc: Vec::new(),
        bcc: Vec::new(),
        subject: None,
        body: None,
    };

    push_addresses(&mut data.to, &percent_decode(addr_part));

    for pair in query_part.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (raw_k, raw_v) = pair.split_once('=').unwrap_or((pair, ""));
        let key = percent_decode(raw_k).trim().to_ascii_lowercase();
        let val = percent_decode(raw_v);

        match key.as_str() {
            "to" => push_addresses(&mut data.to, &val),
            "cc" => push_addresses(&mut data.cc, &val),
            "bcc" => push_addresses(&mut data.bcc, &val),
            "subject" => data.subject = Some(strip_crlf(&val)),
            "body" => data.body = Some(val.replace("\r\n", "\n").replace('\r', "\n")),
            _ => {}
        }
    }

    Ok(data)
}

/// Analyse un lien brut (`http://`, `https://`, `tel:` ou `mailto:`) après décodage HTML.
pub fn parse_link(raw: &str) -> Result<LinkTarget, String> {
    let cleaned = pre_clean(raw)?;

    if strip_prefix_ascii_case(&cleaned, "http://").is_some()
        || strip_prefix_ascii_case(&cleaned, "https://").is_some()
    {
        Ok(LinkTarget::Http(sanitize_http_cleaned(&cleaned)?))
    } else if strip_prefix_ascii_case(&cleaned, "tel:").is_some() {
        Ok(LinkTarget::Tel(sanitize_tel_cleaned(&cleaned)?))
    } else if strip_prefix_ascii_case(&cleaned, "mailto:").is_some() {
        Ok(LinkTarget::Mailto(parse_mailto_cleaned(&cleaned)?))
    } else {
        Err("Schéma non autorisé (seuls http://, https://, tel: et mailto: sont acceptés)".to_string())
    }
}

/// Retourne une URL propre pour affichage / copie presse-papiers (décodage HTML sans percent-decoding).
#[allow(dead_code)]
pub fn clean_url_for_display(raw: &str) -> String {
    pre_clean(raw).unwrap_or_else(|_| decode_html_entities(raw).trim().to_string())
}

fn is_permanent_service_absence(err: &str) -> bool {
    err.contains("ServiceUnknown")
        || err.contains("NameHasNoOwner")
        || err.contains("UnknownObject")
        || err.contains("UnknownInterface")
        || err.contains("UnknownMethod")
}

fn is_permanent_bus_absence(err: &str) -> bool {
    err.contains("DBUS_SESSION_BUS_ADDRESS")
        || err.contains("No such file")
        || err.contains("Connection refused")
        || err.contains("Failed to determine address")
}

fn open_via_dbus(uri: &str) -> Result<(), String> {
    let state = DISPATCHER_STATE.load(Ordering::Relaxed);
    if state == DISPATCHER_UNAVAILABLE {
        return Err("URLDispatcher indisponible (cache)".to_string());
    }

    let conn = zbus::blocking::Connection::session().map_err(|e| {
        let msg = e.to_string();
        if is_permanent_bus_absence(&msg) {
            DISPATCHER_STATE.store(DISPATCHER_UNAVAILABLE, Ordering::Relaxed);
        }
        format!("connexion session D-Bus impossible : {msg}")
    })?;

    let indices: &[usize] = match state {
        DISPATCHER_LOMIRI => &[0],
        DISPATCHER_CANONICAL => &[1],
        _ => &[0, 1],
    };

    let mut errors = Vec::new();
    let mut all_absent = true;

    for &idx in indices {
        let (service, path) = URL_DISPATCHER_TARGETS[idx];
        match conn.call_method(
            Some(service),
            path,
            Some(service),
            "DispatchURL",
            &(uri, ""), // 2e arg : identifiant d'app cible ("" = handler par défaut)
        ) {
            Ok(_) => {
                let new_state = if idx == 0 {
                    DISPATCHER_LOMIRI
                } else {
                    DISPATCHER_CANONICAL
                };
                DISPATCHER_STATE.store(new_state, Ordering::Relaxed);
                return Ok(());
            }
            Err(e) => {
                let msg = e.to_string();
                if !is_permanent_service_absence(&msg) {
                    all_absent = false;
                }
                errors.push(format!("{service}: {msg}"));
            }
        }
    }

    if all_absent {
        if indices.len() == URL_DISPATCHER_TARGETS.len() {
            DISPATCHER_STATE.store(DISPATCHER_UNAVAILABLE, Ordering::Relaxed);
        } else {
            // La cible mise en cache a disparu : reprobe au prochain appel
            DISPATCHER_STATE.store(DISPATCHER_UNKNOWN, Ordering::Relaxed);
        }
    }

    Err(errors.join(" | "))
}

fn open_via_xdg_open(uri: &str) -> Result<(), String> {
    let candidates = ["xdg-open", "/usr/bin/xdg-open"];
    let mut last_err = None;

    for bin in candidates {
        match Command::new(bin).arg(uri).spawn() {
            Ok(mut child) => {
                // Évite un processus zombie sans bloquer l'UI
                std::thread::spawn(move || match child.wait() {
                    Ok(status) if !status.success() => {
                        eprintln!("[open_url] {bin} terminé avec le statut : {status}");
                    }
                    Err(e) => eprintln!("[open_url] attente {bin} échouée : {e}"),
                    _ => {}
                });
                return Ok(());
            }
            Err(e) => {
                let kind = e.kind();
                last_err = Some(format!("{bin}: {e}"));
                if kind != ErrorKind::NotFound {
                    break;
                }
            }
        }
    }

    Err(last_err.unwrap_or_else(|| "xdg-open indisponible".to_string()))
}

fn dispatch_uri(uri: &str) -> Result<(), String> {
    let was_unavailable = DISPATCHER_STATE.load(Ordering::Relaxed) == DISPATCHER_UNAVAILABLE;

    match open_via_dbus(uri) {
        Ok(()) => Ok(()),
        Err(dbus_err) => {
            if !was_unavailable {
                eprintln!("[open_url] URLDispatcher indisponible ({dbus_err}), repli sur xdg-open");
            }
            open_via_xdg_open(uri)
                .map_err(|xdg_err| format!("D-Bus: {dbus_err} ; xdg-open: {xdg_err}"))
        }
    }
}

/// Ouvre une URL `http://`, `https://` ou `tel:`.
/// Compatible avec l'appel existant `url_opener::open_url(url)` de `src/main.rs`.
///
/// Pour intercepter les liens `mailto:` et ouvrir la vue de rédaction interne,
/// utiliser plutôt `parse_link(url)` avant d'appeler `dispatch_link(target)`.
pub fn open_url(raw_url: &str) -> Result<(), String> {
    match parse_link(raw_url)? {
        LinkTarget::Http(url) => dispatch_uri(&url),
        LinkTarget::Tel(tel) => dispatch_uri(&tel),
        LinkTarget::Mailto(_) => Err(
            "Lien mailto: détecté — utilisez parse_link() pour ouvrir la rédaction interne"
                .to_string(),
        ),
    }
}

/// Ouvre directement une cible déjà validée (`Http` ou `Tel`).
#[allow(dead_code)]
pub fn open_target(target: &LinkTarget) -> Result<(), String> {
    match target {
        LinkTarget::Http(url) => dispatch_uri(url),
        LinkTarget::Tel(tel) => dispatch_uri(tel),
        LinkTarget::Mailto(_) => Err(
            "Lien mailto: à traiter par la vue de rédaction interne".to_string(),
        ),
    }
}

/// Exécute `open_url` dans un thread dédié pour ne pas bloquer le thread UI (`egui`).
#[allow(dead_code)]
pub fn open_url_async<F>(raw_url: String, on_done: F)
where
    F: FnOnce(Result<(), String>) + Send + 'static,
{
    std::thread::spawn(move || {
        on_done(open_url(&raw_url));
    });
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn generate_token() -> String {
    let mut bytes = [0u8; 16];
    if let Ok(mut f) = File::open("/dev/urandom") {
        if f.read_exact(&mut bytes).is_ok() {
            return hex_encode(&bytes);
        }
    }

    // Repli sans dépendance externe si /dev/urandom est indisponible
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let pid = u64::from(std::process::id());
    let seq = HTML_TOKEN_COUNTER.fetch_add(1, Ordering::Relaxed);

    let mut h1 = RandomState::new().build_hasher();
    h1.write_u128(nanos);
    h1.write_u64(pid);
    h1.write_u64(seq);
    let a = h1.finish();

    let mut h2 = RandomState::new().build_hasher();
    h2.write_u64(a);
    h2.write_u64(seq.wrapping_add(1));
    let b = h2.finish();

    bytes[..8].copy_from_slice(&a.to_le_bytes());
    bytes[8..].copy_from_slice(&b.to_le_bytes());
    hex_encode(&bytes)
}

fn write_simple_response(stream: &mut TcpStream, status: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

/// Retourne `true` si la page HTML complète a été servie (`GET` sur le chemin attendu).
fn serve_html_connection(mut stream: TcpStream, expected_path: &str, body: &[u8]) -> bool {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

    let mut buf = [0u8; HTTP_MAX_REQUEST_BYTES];
    let mut total = 0usize;

    loop {
        if total == buf.len() {
            write_simple_response(&mut stream, "431 Request Header Fields Too Large", "Header too large");
            return false;
        }
        match stream.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => {
                total += n;
                if buf[..total].windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }

    if total == 0 {
        return false;
    }

    let req = String::from_utf8_lossy(&buf[..total]);
    let Some(first_line) = req.lines().next() else {
        return false;
    };

    let mut parts = first_line.split_whitespace();
    let (Some(method), Some(raw_target)) = (parts.next(), parts.next()) else {
        write_simple_response(&mut stream, "400 Bad Request", "Bad request");
        return false;
    };

    if method != "GET" && method != "HEAD" {
        write_simple_response(&mut stream, "405 Method Not Allowed", "Method not allowed");
        return false;
    }

    let path = raw_target.split_once('?').map_or(raw_target, |(p, _)| p);

    if path == "/favicon.ico" {
        let resp = "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(resp.as_bytes());
        let _ = stream.flush();
        return false;
    }

    if path != expected_path {
        write_simple_response(&mut stream, "404 Not Found", "Not found");
        return false;
    }

    let header = format!(
        "HTTP/1.1 200 OK\r\n\
         Content-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Content-Security-Policy: script-src 'none'; object-src 'none'; base-uri 'none'; form-action 'none';\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Referrer-Policy: no-referrer\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );

    if stream.write_all(header.as_bytes()).is_err() {
        return false;
    }
    if method == "GET" && stream.write_all(body).is_err() {
        return false;
    }
    let _ = stream.flush();
    method == "GET"
}

fn start_html_loopback_server(html: String) -> Result<(String, Arc<AtomicBool>), String> {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .map_err(|e| format!("impossible d'ouvrir le port local : {e}"))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("impossible de configurer le socket local : {e}"))?;

    let port = listener
        .local_addr()
        .map_err(|e| format!("adresse locale introuvable : {e}"))?
        .port();

    let path = format!("/{}.html", generate_token());
    let url = format!("http://127.0.0.1:{port}{path}");
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_worker = Arc::clone(&cancel);
    let body = html.into_bytes();

    std::thread::spawn(move || {
        let deadline = Instant::now() + HTML_SERVER_TTL;
        let mut served_gets: u8 = 0;

        while !cancel_worker.load(Ordering::Relaxed)
            && Instant::now() < deadline
            && served_gets < HTML_SERVER_MAX_GETS
        {
            match listener.accept() {
                Ok((stream, _)) => {
                    if serve_html_connection(stream, &path, &body) {
                        served_gets = served_gets.saturating_add(1);
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(_) => break,
            }
        }
    });

    Ok((url, cancel))
}

/// Sert une vue HTML en mémoire sur `127.0.0.1` (jeton aléatoire, CSP sans JS,
/// durée de vie limitée) puis l'ouvre dans le navigateur par défaut.
/// Évite les fichiers temporaires `/tmp` et les refus `file://` sous confinement.
///
/// Note Ubuntu Touch : à tester sur l'appareil (si Lomiri suspend l'application
/// avant la fin du chargement par Morph Browser, augmenter la tolérance ou
/// garder un repli adapté).
#[allow(dead_code)]
pub fn open_html_via_loopback(html: &str) -> Result<(), String> {
    let (url, cancel) = start_html_loopback_server(html.to_string())?;
    match dispatch_uri(&url) {
        Ok(()) => Ok(()),
        Err(e) => {
            cancel.store(true, Ordering::Relaxed);
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_html_entities_single_pass_without_percent_decoding() {
        let raw = "https://track.example.com/click?a=1&amp;b=foo%2Fbar%3D2&amp;c=&#x26;&#38;&unknown;";
        assert_eq!(
            decode_html_entities(raw),
            "https://track.example.com/click?a=1&b=foo%2Fbar%3D2&c=&&&unknown;"
        );
        assert_eq!(decode_html_entities("&amp;amp;"), "&amp;");
        assert_eq!(decode_html_entities("a&b&amp;c"), "a&b&c");
    }

    #[test]
    fn validates_http_urls() {
        assert_eq!(
            sanitize_http_url("  HTTPS://groover.co/path?x=1&amp;y=2\r\n ").unwrap(),
            "HTTPS://groover.co/path?x=1&y=2"
        );
        assert!(sanitize_http_url("").is_err());
        assert!(sanitize_http_url("-n").is_err());
        assert!(sanitize_http_url("javascript:alert(1)").is_err());
        assert!(sanitize_http_url("file:///etc/passwd").is_err());
        assert!(sanitize_http_url("https://").is_err());
        assert!(sanitize_http_url("https://example.com/\x07bad").is_err());
    }

    #[test]
    fn parses_tel_uris() {
        assert_eq!(
            parse_link("tel:+33 6 12-34-56-78").unwrap(),
            LinkTarget::Tel("tel:+33612345678".to_string())
        );
        assert_eq!(
            parse_link("TEL:+33123456789;ext=42").unwrap(),
            LinkTarget::Tel("tel:+33123456789;ext=42".to_string())
        );
        assert!(parse_link("tel:not-a-number").is_err());
    }

    #[test]
    fn parses_mailto_uris_preserving_plus_and_utf8() {
        let link = "mailto:blue+ride@example.com?subject=Salut%20l%27%C3%A9quipe%0D%0A&amp;cc=a@b.fr,c@d.fr&amp;body=Ligne%201%0ALigne%202";
        assert_eq!(
            parse_link(link).unwrap(),
            LinkTarget::Mailto(MailtoData {
                to: vec!["blue+ride@example.com".to_string()],
                cc: vec!["a@b.fr".to_string(), "c@d.fr".to_string()],
                bcc: vec![],
                subject: Some("Salut l'équipe".to_string()),
                body: Some("Ligne 1\nLigne 2".to_string()),
            })
        );
    }

    #[test]
    fn detects_permanent_dbus_absence() {
        assert!(is_permanent_service_absence(
            "org.freedesktop.DBus.Error.ServiceUnknown: The name is not activatable"
        ));
        assert!(!is_permanent_service_absence(
            "org.freedesktop.DBus.Error.AccessDenied: Rejected by AppArmor"
        ));
    }

    #[test]
    fn loopback_server_serves_html_with_csp() {
        let (url, cancel) = start_html_loopback_server("<h1>Test</h1>".to_string()).unwrap();
        let rest = url.strip_prefix("http://").unwrap();
        let (addr, path_no_slash) = rest.split_once('/').unwrap();

        let mut stream = TcpStream::connect(addr).unwrap();
        write!(
            stream,
            "GET /{path_no_slash} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();

        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        cancel.store(true, Ordering::Relaxed);

        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(response.contains("script-src 'none'"));
        assert!(response.ends_with("<h1>Test</h1>"));
    }

    #[test]
    fn handles_utf8_prefix_without_panic() {
        assert!(parse_link("éàü://test").is_err());
    }
}
