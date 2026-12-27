use gpui::{AssetSource, SharedString};
use std::borrow::Cow;

include!(concat!(env!("OUT_DIR"), "/artwork.rs"));

pub struct Assets;

// Unlike the monochrome toolbar symbols, the brand keeps its own gradient
// in every theme. Rasterize the mask once. Only the three bars move.
pub fn brand(cx:&gpui::App)->Option<std::sync::Arc<gpui::RenderImage>>{
    let svg=Assets.load("brand").ok()??;
    cx.svg_renderer().render_single_frame(&svg,1.).ok()
}

impl AssetSource for Assets {
    fn load(&self, path: &str) -> anyhow::Result<Option<Cow<'static, [u8]>>> {
        let name = path.strip_suffix(".svg").unwrap_or(path);
        Ok(ICONS.binary_search_by_key(&name, |(key, _)| *key).ok()
            .map(|i| Cow::Borrowed(ICONS[i].1.as_bytes())))
    }

    fn list(&self, path: &str) -> anyhow::Result<Vec<SharedString>> {
        Ok(ICONS.iter().filter(|(name, _)| name.starts_with(path))
            .map(|(name, _)| format!("{name}.svg").into()).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn published_palettes_have_not_drifted() {
        assert_eq!(THEMES.len(), 9);
        assert_eq!(theme("midnight").bg, gpui::rgb(0x03040a));
        assert_eq!(theme("minimal-light").bg, gpui::rgb(0xffffff));
        assert_eq!(theme("minimal").bg, gpui::rgb(0x000000));
        assert_eq!(theme("unknown").accent, gpui::rgb(0x8a5cff));
    }

    #[test]
    fn original_icons_are_standalone_vectors() {
        assert!(ICONS.len() >= 30);
        for id in ["gear", "note", "play", "display", "copy", "folder-plus"] {
            let bytes = Assets.load(&format!("{id}.svg")).unwrap().unwrap();
            let svg = std::str::from_utf8(&bytes).unwrap();
            assert!(svg.starts_with("<svg ") && svg.ends_with("</svg>"));
            assert!(!svg.contains("<symbol"));
        }
    }
}
