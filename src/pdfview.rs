//! Rendu de pages PDF en images, entièrement en mémoire (aucun fichier à écrire : utile quand
//! l'appli n'a pas le droit d'écrire sur le disque).
//!
//! S'appuie sur `hayro` (Rust pur, CPU). Limites connues : pas de PDF chiffré, quelques
//! fonctions avancées absentes. Un plantage du moteur sur un fichier atypique est rattrapé et
//! devient une simple erreur affichable.

use hayro::hayro_interpret::InterpreterSettings;
use hayro::hayro_syntax::Pdf;
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::{render, PixmapSettings, RenderCache, RenderSettings};
use std::panic::{catch_unwind, AssertUnwindSafe};

/// Nombre maximal de pages affichées (les tickets et factures en ont 1 à 3).
pub const MAX_PAGES: usize = 40;
/// Largeur maximale d'une page rendue, en pixels (borne la mémoire : ~20 Mo par page).
pub const MAX_PIXEL_WIDTH: u32 = 2000;
/// Hauteur maximale d'une page rendue, en pixels.
const MAX_PIXEL_HEIGHT: f32 = 6000.0;

/// Informations sur un document.
pub struct PdfInfo {
    /// Dimensions de chaque page affichable, en points PDF (1/72 pouce).
    pub page_sizes: Vec<(f32, f32)>,
    /// Vrai si le document a plus de pages que `MAX_PAGES`.
    pub truncated: bool,
}

/// Page rendue : pixels RGBA8 (fond blanc opaque, donc prémultiplié = non prémultiplié).
pub struct RenderedPage {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "cause inconnue".to_string())
}

/// Ouvre le document et lit la taille de ses pages.
pub fn inspect(bytes: &[u8]) -> Result<PdfInfo, String> {
    if !bytes.starts_with(b"%PDF") && !bytes.windows(5).take(1024).any(|w| w == b"%PDF-") {
        return Err("Ce fichier ne ressemble pas à un PDF.".to_string());
    }
    catch_unwind(AssertUnwindSafe(|| {
        let pdf = Pdf::new(bytes.to_vec())
            .map_err(|e| format!("PDF illisible (chiffré ou endommagé ?) : {e:?}"))?;
        let pages = pdf.pages();
        if pages.is_empty() {
            return Err("Ce PDF ne contient aucune page.".to_string());
        }
        let page_sizes: Vec<(f32, f32)> = pages
            .iter()
            .take(MAX_PAGES)
            .map(|p| p.render_dimensions())
            .collect();
        Ok(PdfInfo {
            truncated: pages.len() > MAX_PAGES,
            page_sizes,
        })
    }))
    .unwrap_or_else(|p| Err(format!("Le moteur PDF a échoué : {}", panic_message(p))))
}

/// Rend la page `index` (à partir de 0) avec la largeur demandée en pixels.
pub fn render_page(bytes: &[u8], index: usize, pixel_width: u32) -> Result<RenderedPage, String> {
    catch_unwind(AssertUnwindSafe(|| {
        let pdf = Pdf::new(bytes.to_vec()).map_err(|e| format!("PDF illisible : {e:?}"))?;
        let pages = pdf.pages();
        let page = pages
            .get(index)
            .ok_or_else(|| format!("Page {} introuvable.", index + 1))?;

        let (w_pt, h_pt) = page.render_dimensions();
        if !(w_pt.is_finite() && h_pt.is_finite()) || w_pt < 1.0 || h_pt < 1.0 {
            return Err("Dimensions de page invalides.".to_string());
        }

        let wanted_w = pixel_width.clamp(64, MAX_PIXEL_WIDTH) as f32;
        let mut scale = wanted_w / w_pt;
        if h_pt * scale > MAX_PIXEL_HEIGHT {
            scale = MAX_PIXEL_HEIGHT / h_pt; // page très haute : on borne la hauteur
        }

        let cache = RenderCache::new();
        let pixmap = render(
            page,
            &cache,
            &InterpreterSettings::default(),
            &RenderSettings::default(),
            &PixmapSettings {
                x_scale: scale,
                y_scale: scale,
                bg_color: WHITE,
            },
        );
        Ok(RenderedPage {
            width: pixmap.width() as usize,
            height: pixmap.height() as usize,
            rgba: pixmap.data_as_u8_slice().to_vec(),
        })
    }))
    .unwrap_or_else(|p| Err(format!("Le rendu a échoué : {}", panic_message(p))))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// PDF minimal à `pages` pages A4 : un titre en Helvetica (police standard, non incluse dans
    /// le fichier) et un bandeau noir. La table `xref` est calculée correctement.
    fn make_pdf(pages: usize) -> Vec<u8> {
        let mut objs: Vec<String> = Vec::new();
        // 1 = catalogue, 2 = arbre des pages, 3 = police, puis (page, contenu) pour chaque page
        objs.push("<< /Type /Catalog /Pages 2 0 R >>".to_string());
        let kids: Vec<String> = (0..pages).map(|i| format!("{} 0 R", 4 + 2 * i)).collect();
        objs.push(format!(
            "<< /Type /Pages /Kids [{}] /Count {} >>",
            kids.join(" "),
            pages
        ));
        objs.push("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string());
        for i in 0..pages {
            let content_id = 5 + 2 * i;
            objs.push(format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Resources << /Font << /F1 3 0 R >> >> /Contents {content_id} 0 R >>"
            ));
            let stream = format!(
                "0 0 0 rg 40 740 515 40 re f BT /F1 36 Tf 40 680 Td (Facture {}) Tj ET",
                i + 1
            );
            objs.push(format!(
                "<< /Length {} >>\nstream\n{}\nendstream",
                stream.len(),
                stream
            ));
        }

        let mut out: Vec<u8> = b"%PDF-1.4\n".to_vec();
        let mut offsets: Vec<usize> = Vec::new();
        for (i, body) in objs.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n{}\nendobj\n", i + 1, body).as_bytes());
        }
        let xref_pos = out.len();
        out.extend_from_slice(format!("xref\n0 {}\n", objs.len() + 1).as_bytes());
        out.extend_from_slice(b"0000000000 65535 f \n");
        for off in offsets {
            out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
                objs.len() + 1,
                xref_pos
            )
            .as_bytes(),
        );
        out
    }

    fn dark_pixels(p: &RenderedPage) -> usize {
        p.rgba
            .chunks_exact(4)
            .filter(|px| px[0] < 100 && px[1] < 100 && px[2] < 100)
            .count()
    }

    #[test]
    fn inspects_page_count_and_sizes() {
        let info = inspect(&make_pdf(3)).unwrap();
        assert_eq!(info.page_sizes.len(), 3);
        assert!(!info.truncated);
        let (w, h) = info.page_sizes[0];
        assert!((w - 595.0).abs() < 1.0 && (h - 842.0).abs() < 1.0, "{w}x{h}");
    }

    #[test]
    fn renders_a_page_with_the_requested_width_and_visible_content() {
        let pdf = make_pdf(2);
        let page = render_page(&pdf, 1, 400).unwrap();
        assert_eq!(page.width, 400);
        // A4 : hauteur ≈ 400 × 842 / 595 ≈ 566
        assert!((page.height as i64 - 566).abs() <= 2, "{}", page.height);
        assert_eq!(page.rgba.len(), page.width * page.height * 4);
        // le bandeau noir (515×40 pt) + le texte doivent donner de nombreux pixels sombres
        let dark = dark_pixels(&page);
        assert!(dark > 5_000, "page presque blanche : {dark} pixels sombres");
        // le fond est blanc opaque
        assert_eq!(&page.rgba[0..4], &[255, 255, 255, 255]);
    }

    #[test]
    fn text_in_a_standard_font_is_rendered() {
        // Sans le bandeau noir, il ne reste que le texte « Facture 1 » : il doit être dessiné.
        let mut pdf = String::from_utf8(make_pdf(1)).unwrap();
        pdf = pdf.replace("0 0 0 rg 40 740 515 40 re f ", "");
        // le retrait change les longueurs : on laisse le moteur reconstruire la table xref
        let page = render_page(pdf.as_bytes(), 0, 600).unwrap();
        let dark = dark_pixels(&page);
        assert!(dark > 300, "texte absent : {dark} pixels sombres");
    }

    #[test]
    fn width_is_clamped_to_protect_memory() {
        let page = render_page(&make_pdf(1), 0, 50_000).unwrap();
        assert_eq!(page.width as u32, MAX_PIXEL_WIDTH);
    }

    #[test]
    fn invalid_inputs_return_errors_not_panics() {
        assert!(inspect(b"ceci n'est pas un pdf").is_err());
        assert!(inspect(b"%PDF-1.4\ngarbage garbage").is_err());
        assert!(render_page(&make_pdf(1), 5, 300).is_err()); // page hors limites
        assert!(render_page(b"%PDF-1.4 truncated", 0, 300).is_err());
    }
}
