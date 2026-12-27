//! Conversion d'un e-mail HTML en suite de blocs affichables dans une interface native
//! (une colonne, adaptée à un téléphone) : paragraphes, titres, listes, liens et images
//! **dans l'ordre du document**. Les tableaux de mise en page des newsletters sont mis à plat.

use ego_tree::NodeRef;
use scraper::{Html, Node};

#[derive(Debug, Clone, PartialEq)]
pub enum Span {
    Text {
        text: String,
        bold: bool,
        italic: bool,
        link: Option<String>,
    },
    Image {
        /// `cid:…`, `data:image/…` ou `http(s)://…`
        src: String,
        alt: String,
        /// Largeur demandée par le HTML (en pixels), si connue.
        width: Option<f32>,
        link: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Align {
    #[default]
    Left,
    Center,
    Right,
}

/// Une colonne d'une rangée de tableau (cellule `td`/`th`).
#[derive(Debug, Clone, PartialEq)]
pub struct Column {
    pub blocks: Vec<Block>,
    /// Largeur relative (en pixels d'une mise en page de 600 px) ; sert à répartir la place.
    pub weight: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Block {
    Paragraph {
        spans: Vec<Span>,
        /// 0 = texte normal, 1..=3 = titres (h1, h2, h3 et plus petits).
        heading: u8,
        bullet: bool,
        align: Align,
    },
    Rule,
    /// Rangée de tableau à plusieurs cellules : affichée côte à côte.
    Columns(Vec<Column>),
}

const MAX_DEPTH: usize = 150;
const MAX_BLOCKS: usize = 4000;
const MAX_TEXT_CHARS: usize = 300_000;

struct Walker {
    blocks: Vec<Block>,
    cur: Vec<Span>,
    bold: u32,
    italic: u32,
    link: Option<String>,
    heading: u8,
    align: Align,
    pending_bullet: bool,
    text_chars: usize,
}

fn norm_style(style: &str) -> String {
    style
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase()
}

fn is_hidden(el: &scraper::node::Element) -> bool {
    if el.attr("hidden").is_some() {
        return true;
    }
    if let Some(style) = el.attr("style") {
        let s = norm_style(style);
        // Marqueurs sans ambiguïté.
        if s.contains("display:none")
            || s.contains("visibility:hidden")
            || s.contains("mso-hide:all")
            || s.contains("opacity:0;")
            || s.ends_with("opacity:0")
        {
            return true;
        }
        // Préheader : boîte réduite à rien ET rognée. `font-size:0` seul n'est PAS un masquage :
        // les newsletters l'utilisent sur des conteneurs entiers pour supprimer les espaces
        // entre colonnes.
        if (s.contains("max-height:0;") || s.ends_with("max-height:0") || s.contains("max-height:0px"))
            && s.contains("overflow:hidden")
        {
            return true;
        }
    }
    false
}

/// `font-size:0` : masquage uniquement quand l'élément ne contient que du texte (pas un conteneur).
fn is_zero_font_text_only(el: &scraper::node::Element, node: NodeRef<'_, Node>) -> bool {
    let Some(style) = el.attr("style") else {
        return false;
    };
    let s = norm_style(style);
    let zero = s.contains("font-size:0;") || s.ends_with("font-size:0") || s.contains("font-size:0px");
    zero && node.children().all(|c| matches!(c.value(), Node::Text(_)))
}

fn element_align(el: &scraper::node::Element, name: &str) -> Option<Align> {
    if name == "center" {
        return Some(Align::Center);
    }
    let from_value = |v: &str| match v.trim().to_ascii_lowercase().as_str() {
        "center" | "middle" => Some(Align::Center),
        "right" | "end" => Some(Align::Right),
        "left" | "start" => Some(Align::Left),
        _ => None,
    };
    if let Some(style) = el.attr("style") {
        let s = norm_style(style);
        if let Some(pos) = s.find("text-align:") {
            let v = s[pos + 11..].split(';').next().unwrap_or("");
            if let Some(a) = from_value(v) {
                return Some(a);
            }
        }
    }
    el.attr("align").and_then(from_value)
}

/// Largeur demandée d'une cellule, ramenée à des pixels d'une mise en page de 600 px.
fn cell_width_hint(el: &scraper::node::Element) -> Option<f32> {
    let from = |v: &str| -> Option<f32> {
        let v = v.trim();
        if let Some(p) = v.strip_suffix('%') {
            p.trim().parse::<f32>().ok().map(|n| n * 6.0)
        } else {
            parse_px(v)
        }
    };
    if let Some(w) = el.attr("width").and_then(from) {
        return Some(w).filter(|w| *w > 0.0);
    }
    let style = el.attr("style").map(norm_style).unwrap_or_default();
    let mut start = 0;
    while let Some(pos) = style[start..].find("width:") {
        let abs = start + pos;
        if abs == 0 || style.as_bytes()[abs - 1] != b'-' {
            let v = style[abs + 6..].split(';').next().unwrap_or("");
            return from(v).filter(|w| *w > 0.0);
        }
        start = abs + 6;
    }
    None
}

fn parse_px(value: &str) -> Option<f32> {
    let v = value.trim().trim_end_matches("px").trim();
    v.parse::<f32>().ok().filter(|n| n.is_finite() && *n >= 0.0)
}

/// Valeur CSS `name:NNpx` dans un attribut style (déjà normalisé).
fn css_px(style: &str, name: &str) -> Option<f32> {
    let needle = format!("{name}:");
    let mut start = 0;
    while let Some(pos) = style[start..].find(&needle) {
        let abs = start + pos;
        // évite de lire `max-width:` quand on cherche `width:`
        let preceded_by_dash = abs > 0 && style.as_bytes()[abs - 1] == b'-';
        if !preceded_by_dash {
            let rest = &style[abs + needle.len()..];
            let val = rest.split(';').next().unwrap_or("");
            return parse_px(val);
        }
        start = abs + needle.len();
    }
    None
}

fn is_zero_width(c: char) -> bool {
    matches!(
        c,
        '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{2060}' | '\u{feff}' | '\u{00ad}' | '\u{034f}'
            | '\u{061c}' | '\u{180e}'
    )
}

fn is_space(c: char) -> bool {
    c.is_whitespace() || c == '\u{00a0}' || c == '\u{2007}' || c == '\u{202f}'
}

fn is_block_tag(name: &str) -> bool {
    matches!(
        name,
        "address"
            | "article"
            | "aside"
            | "blockquote"
            | "body"
            | "center"
            | "dd"
            | "details"
            | "dir"
            | "div"
            | "dl"
            | "dt"
            | "fieldset"
            | "figcaption"
            | "figure"
            | "footer"
            | "form"
            | "header"
            | "html"
            | "main"
            | "menu"
            | "nav"
            | "ol"
            | "p"
            | "pre"
            | "section"
            | "summary"
            | "table"
            | "tbody"
            | "td"
            | "tfoot"
            | "th"
            | "thead"
            | "tr"
            | "ul"
    )
}

fn safe_link(href: &str) -> Option<String> {
    let h = href.trim();
    let lower = h.to_ascii_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("mailto:")
        || lower.starts_with("tel:")
    {
        Some(h.to_string())
    } else {
        None
    }
}

impl Walker {
    fn new() -> Self {
        Self {
            blocks: Vec::new(),
            cur: Vec::new(),
            bold: 0,
            italic: 0,
            link: None,
            heading: 0,
            align: Align::Left,
            pending_bullet: false,
            text_chars: 0,
        }
    }

    fn cur_ends_with_space(&self) -> bool {
        match self.cur.last() {
            Some(Span::Text { text, .. }) => text.ends_with(' '),
            Some(Span::Image { .. }) => true,
            None => true, // début de paragraphe : pas d'espace de tête
        }
    }

    fn add_text(&mut self, raw: &str) {
        if self.text_chars > MAX_TEXT_CHARS {
            return;
        }
        let mut out = String::with_capacity(raw.len());
        let mut prev_space = self.cur_ends_with_space();
        for c in raw.chars() {
            if is_zero_width(c) {
                continue;
            }
            if is_space(c) {
                if !prev_space {
                    out.push(' ');
                    prev_space = true;
                }
            } else {
                out.push(c);
                prev_space = false;
            }
        }
        if out.is_empty() {
            return;
        }
        self.text_chars += out.len();

        let (bold, italic, link) = (self.bold > 0 || self.heading > 0, self.italic > 0, self.link.clone());
        if let Some(Span::Text {
            text,
            bold: b,
            italic: i,
            link: l,
        }) = self.cur.last_mut()
        {
            if *b == bold && *i == italic && *l == link {
                text.push_str(&out);
                return;
            }
        }
        self.cur.push(Span::Text {
            text: out,
            bold,
            italic,
            link,
        });
    }

    fn flush(&mut self) {
        // retire l'espace final du dernier texte
        if let Some(Span::Text { text, .. }) = self.cur.last_mut() {
            while text.ends_with(' ') {
                text.pop();
            }
        }
        while matches!(self.cur.last(), Some(Span::Text { text, .. }) if text.is_empty()) {
            self.cur.pop();
        }
        if self.cur.is_empty() || self.blocks.len() >= MAX_BLOCKS {
            self.cur.clear();
            return;
        }
        let spans = std::mem::take(&mut self.cur);
        self.blocks.push(Block::Paragraph {
            spans,
            heading: self.heading,
            bullet: std::mem::take(&mut self.pending_bullet),
            align: self.align,
        });
    }

    fn walk_children(&mut self, node: NodeRef<'_, Node>, depth: usize) {
        for child in node.children() {
            self.walk(child, depth + 1);
        }
    }

    fn walk(&mut self, node: NodeRef<'_, Node>, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        match node.value() {
            Node::Text(t) => self.add_text(t),
            Node::Element(el) => {
                let name = el.name().to_ascii_lowercase();
                if matches!(
                    name.as_str(),
                    "head" | "style" | "script" | "title" | "template" | "noscript" | "svg"
                        | "iframe" | "object" | "embed" | "meta" | "link" | "video" | "audio"
                ) || is_hidden(el)
                    || is_zero_font_text_only(el, node)
                {
                    return;
                }

                let new_align = element_align(el, &name);
                match name.as_str() {
                    "img" => self.add_image(el),
                    "tr" => self.walk_row(node, el, new_align, depth),
                    "br" => self.flush(),
                    "hr" => {
                        self.flush();
                        if self.blocks.len() < MAX_BLOCKS {
                            self.blocks.push(Block::Rule);
                        }
                    }
                    "a" => {
                        let previous = self.link.clone();
                        if let Some(l) = el.attr("href").and_then(safe_link) {
                            self.link = Some(l);
                        }
                        self.walk_children(node, depth);
                        self.link = previous;
                    }
                    "b" | "strong" | "th" => {
                        if name == "th" {
                            self.flush();
                        }
                        self.bold += 1;
                        self.walk_children(node, depth);
                        self.bold -= 1;
                        if name == "th" {
                            self.flush();
                        }
                    }
                    "i" | "em" | "cite" | "dfn" => {
                        self.italic += 1;
                        self.walk_children(node, depth);
                        self.italic -= 1;
                    }
                    "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                        self.flush();
                        let prev_align = self.align;
                        if let Some(a) = new_align {
                            self.align = a;
                        }
                        let level = name.as_bytes()[1] - b'0';
                        self.heading = level.min(3);
                        self.walk_children(node, depth);
                        self.flush();
                        self.heading = 0;
                        self.align = prev_align;
                    }
                    "li" => {
                        self.flush();
                        let prev_align = self.align;
                        if let Some(a) = new_align {
                            self.align = a;
                        }
                        self.pending_bullet = true;
                        self.walk_children(node, depth);
                        self.flush();
                        self.pending_bullet = false;
                        self.align = prev_align;
                    }
                    n if is_block_tag(n) => {
                        self.flush();
                        let prev_align = self.align;
                        if let Some(a) = new_align {
                            self.align = a;
                        }
                        self.walk_children(node, depth);
                        self.flush();
                        self.align = prev_align;
                    }
                    _ => self.walk_children(node, depth),
                }
            }
            _ => self.walk_children(node, depth),
        }
    }

    /// Ligne de tableau : plusieurs cellules non vides => rangée de colonnes côte à côte,
    /// une seule => son contenu à la suite (mise à plat).
    fn walk_row(
        &mut self,
        node: NodeRef<'_, Node>,
        _el: &scraper::node::Element,
        new_align: Option<Align>,
        depth: usize,
    ) {
        self.flush();
        let prev_align = self.align;
        if let Some(a) = new_align {
            self.align = a;
        }

        let cells: Vec<NodeRef<'_, Node>> = node
            .children()
            .filter(|c| {
                matches!(c.value(), Node::Element(e)
                    if matches!(e.name(), "td" | "th") && !is_hidden(e))
            })
            .collect();

        let mut built: Vec<(Vec<Block>, Option<f32>)> = Vec::new();
        for cell in &cells {
            let Node::Element(cel) = cell.value() else {
                continue;
            };
            let mut sub = Walker::new();
            sub.align = element_align(cel, cel.name()).unwrap_or(self.align);
            sub.bold = self.bold + u32::from(cel.name() == "th");
            sub.italic = self.italic;
            sub.link = self.link.clone();
            sub.walk_children(*cell, depth + 1);
            sub.flush();
            if !sub.blocks.is_empty() {
                built.push((sub.blocks, cell_width_hint(cel)));
            }
        }

        if built.len() >= 2 && self.blocks.len() < MAX_BLOCKS {
            let default_w = 600.0 / built.len() as f32;
            let columns = built
                .into_iter()
                .map(|(blocks, hint)| Column {
                    blocks,
                    weight: hint.unwrap_or(default_w),
                })
                .collect();
            self.blocks.push(Block::Columns(columns));
        } else {
            for (blocks, _) in built {
                self.blocks.extend(blocks);
            }
        }
        self.align = prev_align;
    }

    fn add_image(&mut self, el: &scraper::node::Element) {
        let Some(src) = el.attr("src").map(str::trim).filter(|s| !s.is_empty()) else {
            return;
        };
        let lower = src.to_ascii_lowercase();
        if !(lower.starts_with("cid:")
            || lower.starts_with("data:image/")
            || lower.starts_with("http://")
            || lower.starts_with("https://"))
        {
            return;
        }

        let style = el.attr("style").map(norm_style).unwrap_or_default();
        let width = el
            .attr("width")
            .and_then(parse_px)
            .or_else(|| css_px(&style, "width"));
        let height = el
            .attr("height")
            .and_then(parse_px)
            .or_else(|| css_px(&style, "height"));

        // pixels espions et séparateurs : on n'en fait rien
        if matches!(width, Some(w) if w <= 2.0) || matches!(height, Some(h) if h <= 2.0) {
            return;
        }

        let alt = el
            .attr("alt")
            .unwrap_or("")
            .chars()
            .filter(|c| !is_zero_width(*c))
            .collect::<String>()
            .trim()
            .to_string();

        self.cur.push(Span::Image {
            src: src.to_string(),
            alt,
            width,
            link: self.link.clone(),
        });
    }
}

/// Convertit un document HTML en blocs.
pub fn html_to_blocks(html: &str) -> Vec<Block> {
    let doc = Html::parse_document(html);
    let mut w = Walker::new();
    w.walk(doc.tree.root(), 0);
    w.flush();
    w.blocks
}

/// Texte brut des blocs (sans les images ni les liens), pour la liste et le repli texte.
pub fn blocks_to_text(blocks: &[Block]) -> String {
    fn push(blocks: &[Block], out: &mut String, prev_bullet: &mut bool) {
        for block in blocks {
            match block {
                Block::Paragraph { spans, bullet, .. } => {
                    let line: String = spans
                        .iter()
                        .filter_map(|s| match s {
                            Span::Text { text, .. } => Some(text.as_str()),
                            Span::Image { .. } => None,
                        })
                        .collect::<String>()
                        .trim()
                        .to_string();
                    if line.is_empty() {
                        continue;
                    }
                    if !out.is_empty() {
                        out.push_str(if *bullet && *prev_bullet { "\n" } else { "\n\n" });
                    }
                    if *bullet {
                        out.push_str("• ");
                    }
                    out.push_str(&line);
                    *prev_bullet = *bullet;
                }
                Block::Rule => {
                    if !out.is_empty() {
                        out.push_str("\n\n————————\n");
                    }
                    *prev_bullet = false;
                }
                Block::Columns(cols) => {
                    for col in cols {
                        push(&col.blocks, out, prev_bullet);
                    }
                }
            }
        }
    }
    let mut out = String::new();
    let mut prev_bullet = false;
    push(blocks, &mut out, &mut prev_bullet);
    out
}

/// Sources de toutes les images du corps, dans l'ordre du document (colonnes comprises).
pub fn collect_image_srcs(blocks: &[Block]) -> Vec<String> {
    let mut out = Vec::new();
    for block in blocks {
        match block {
            Block::Paragraph { spans, .. } => {
                for span in spans {
                    if let Span::Image { src, .. } = span {
                        out.push(src.clone());
                    }
                }
            }
            Block::Columns(cols) => {
                for col in cols {
                    out.extend(collect_image_srcs(&col.blocks));
                }
            }
            Block::Rule => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat(blocks: &[Block]) -> Vec<&Block> {
        let mut out = Vec::new();
        for b in blocks {
            match b {
                Block::Columns(cols) => {
                    for c in cols {
                        out.extend(flat(&c.blocks));
                    }
                }
                other => out.push(other),
            }
        }
        out
    }

    fn texts(blocks: &[Block]) -> Vec<String> {
        flat(blocks)
            .into_iter()
            .map(|b| match b {
                Block::Paragraph { spans, .. } => spans
                    .iter()
                    .map(|s| match s {
                        Span::Text { text, .. } => text.clone(),
                        Span::Image { src, .. } => format!("<IMG {src}>"),
                    })
                    .collect::<String>(),
                _ => "---".to_string(),
            })
            .collect()
    }

    #[test]
    fn layout_tables_become_a_single_column_in_document_order() {
        let html = r#"<html><head><style>p{color:red}</style></head><body>
        <table><tr><td><a href="https://shop.example/x"><img src="https://img.example/logo.png" alt="Logo" width="120"></a></td>
        <td><h1>Votre colis est livré&nbsp;!</h1></td></tr>
        <tr><td><p>Bonjour   <b>Thierry</b>,</p><p>Commande n° 406-2406273</p></td></tr></table>
        <ul><li>Un</li><li>Deux</li></ul><hr><img src="https://t.example/p.gif" width="1" height="1">
        <img src="cid:banner@x"></body></html>"#;
        let b = html_to_blocks(html);
        let t = texts(&b);
        assert_eq!(
            t,
            vec![
                "<IMG https://img.example/logo.png>",
                "Votre colis est livré !",
                "Bonjour Thierry,",
                "Commande n° 406-2406273",
                "Un",
                "Deux",
                "---",
                "<IMG cid:banner@x>",
            ]
        );
        let f = flat(&b);
        // le logo est cliquable et garde sa largeur demandée
        match f[0] {
            Block::Paragraph { spans, .. } => match &spans[0] {
                Span::Image { link, width, alt, .. } => {
                    assert_eq!(link.as_deref(), Some("https://shop.example/x"));
                    assert_eq!(*width, Some(120.0));
                    assert_eq!(alt, "Logo");
                }
                other => panic!("{other:?}"),
            },
            _ => panic!(),
        }
        // titre et puces
        assert!(matches!(f[1], Block::Paragraph { heading: 1, .. }));
        assert!(matches!(f[4], Block::Paragraph { bullet: true, .. }));
    }

    #[test]
    fn hidden_preheader_and_zero_width_padding_are_dropped() {
        let html = r#"<div style="display:none;max-height:0">Texte caché</div>
        <span style="font-size: 0px">invisible</span>
        <p>Salut&zwnj;&zwnj;&#847; monde</p>"#;
        let t = texts(&html_to_blocks(html));
        assert_eq!(t, vec!["Salut monde"]);
    }

    #[test]
    fn dangerous_links_and_images_are_ignored() {
        let html = r#"<a href="javascript:alert(1)">clic</a><img src="file:///etc/passwd"><img src="ftp://x/y.png">"#;
        let b = html_to_blocks(html);
        match &b[0] {
            Block::Paragraph { spans, .. } => {
                assert_eq!(spans.len(), 1);
                assert!(matches!(&spans[0], Span::Text { link: None, .. }));
            }
            _ => panic!(),
        }
        assert_eq!(b.len(), 1);
    }

    #[test]
    fn plain_text_rendering_of_blocks() {
        let b = html_to_blocks("<h2>Titre</h2><p>Un <i>texte</i>.</p><ul><li>a</li><li>b</li></ul>");
        assert_eq!(blocks_to_text(&b), "Titre\n\nUn texte.\n\n• a\n• b");
    }

    #[test]
    fn deeply_nested_html_does_not_overflow_the_stack() {
        let html = format!("{}x{}", "<div>".repeat(5000), "</div>".repeat(5000));
        let _ = html_to_blocks(&html);
    }

    #[test]
    fn email_wrappers_with_font_size_zero_are_not_treated_as_hidden() {
        // Structure typique d'une newsletter responsive (Amazon…) : `font-size:0` sur les conteneurs
        // pour supprimer les espaces entre colonnes, préheader masqué par display:none.
        let html = r#"<!DOCTYPE html><html><head><style>td{x:y}</style></head><body style="margin:0">
        <div style="display:none;max-height:0;overflow:hidden;font-size:1px">Aperçu caché&zwnj;&nbsp;&zwnj;</div>
        <!--[if mso]><table><tr><td><![endif]-->
        <table role="presentation" width="100%" style="font-size:0"><tr><td align="center" style="font-size:0">
        <div style="display:inline-block;width:100%;max-width:600px;font-size:16px">
          <a href="https://www.amazon.fr/x"><img src="https://m.media-amazon.com/logo.png" alt="Amazon" width="120" style="display:block"></a>
          <a href="https://www.amazon.fr/lmg"><img src="https://m.media-amazon.com/banner.jpg" alt="Les Offres Cadeaux" width="600"></a>
          <h2 style="font-size:30px">Acheter par prix</h2>
          <a href="https://www.amazon.fr/25" style="font-size:0"><span style="font-size:20px">Moins de</span><br><span>25&euro;</span></a>
        </div></td></tr></table>
        <!--[if mso]></td></tr></table><![endif]--></body></html>"#;
        let b = html_to_blocks(html);
        let t = texts(&b);
        assert!(t.iter().any(|l| l == "Acheter par prix"), "{t:?}");
        assert!(t.iter().any(|l| l.contains("Moins de")), "{t:?}");
        assert!(t.iter().any(|l| l.contains("banner.jpg")), "{t:?}");
        assert!(!t.iter().any(|l| l.contains("Aperçu caché")), "{t:?}");
    }


    #[test]
    fn multi_cell_rows_become_side_by_side_columns() {
        let html = r#"<table><tr><td width="120"><img src="https://x/logo.png" width="120"></td>
        <td align="right"><a href="https://x/l">Créer une liste</a></td></tr>
        <tr><td><img src="https://x/a.png"></td><td><img src="https://x/b.png"></td></tr>
        <tr><td><p>Seule cellule</p></td></tr></table>"#;
        let b = html_to_blocks(html);
        assert_eq!(b.len(), 3, "{b:#?}");
        match &b[0] {
            Block::Columns(cols) => {
                assert_eq!(cols.len(), 2);
                assert_eq!(cols[0].weight, 120.0);
                assert_eq!(cols[1].weight, 300.0); // défaut : 600 / 2
                assert!(matches!(&cols[1].blocks[0], Block::Paragraph { align: Align::Right, .. }));
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(&b[1], Block::Columns(c) if c.len() == 2));
        // une seule cellule : mise à plat
        assert!(matches!(&b[2], Block::Paragraph { .. }));
        assert_eq!(
            collect_image_srcs(&b),
            vec!["https://x/logo.png", "https://x/a.png", "https://x/b.png"]
        );
    }

    #[test]
    fn centered_cells_and_empty_spacer_cells() {
        let html = r#"<table><tr><td style="text-align:center"><b>Moins de</b><br>25&euro;</td>
        <td>&nbsp;</td><td align="center">Autre</td></tr></table><center>Au centre</center><p>À gauche</p>"#;
        let b = html_to_blocks(html);
        // la cellule vide (espaceur) ne fait pas une colonne
        match &b[0] {
            Block::Columns(cols) => assert_eq!(cols.len(), 2, "{cols:#?}"),
            other => panic!("{other:?}"),
        }
        let f = flat(&b);
        assert!(matches!(f[0], Block::Paragraph { align: Align::Center, .. }));
        let last_two = &f[f.len() - 2..];
        assert!(matches!(last_two[0], Block::Paragraph { align: Align::Center, .. }));
        assert!(matches!(last_two[1], Block::Paragraph { align: Align::Left, .. }));
    }

}
