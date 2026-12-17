//! The app icon, drawn from `icon.svg` in the sizes and formats the tray and
//! the macOS app bundle take.

use anyhow::{Context as _, Result};
use resvg::tiny_skia::{Pixmap, Transform};
use resvg::usvg::{Options, Tree};

pub const SVG: &str = include_str!("icon.svg");

/// The margin and the dot of `icon.svg`, which the tray's version changes
#[cfg(any(not(target_os = "macos"), test))]
const VIEW: &str = r#"viewBox="0 0 128 128""#;
#[cfg(any(not(target_os = "macos"), test))]
const DOT: &str = r##"<circle cx="64" cy="62" r="8" fill="#3fb950"/>"##;

/// The menu bar draws an icon as a silhouette in its own colour, so this one
/// has no tile, and tells a running cluster by its shape: a filled centre.
#[cfg(any(target_os = "macos", test))]
const TEMPLATE_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 128 128">
  <path d="M64 12 L109 38 L109 90 L64 116 L19 90 L19 38 Z" fill="none" stroke="#000" stroke-width="11" stroke-linejoin="round"/>
  <circle cx="64" cy="64" r="18" fill="FILL" stroke="#000" stroke-width="9"/>
</svg>"##;

/// Square, four bytes per pixel: red, green, blue, alpha (not premultiplied)
pub struct Image {
    pub size: u32,
    pub rgba: Vec<u8>,
}

/// The icon for a panel: no margin, and a dot in the status colour `status`
/// (`0xrrggbb`) that is large enough to tell at about 20 pixels.
#[cfg(any(not(target_os = "macos"), test))]
pub fn tray(status: u32, size: u32) -> Result<Image> {
    let dot = format!(
        r##"<circle cx="64" cy="62" r="20" fill="#{status:06x}" stroke="#161b22" stroke-width="7"/>"##
    );
    let svg = SVG
        .replace(VIEW, r#"viewBox="8 8 112 112""#)
        .replace(DOT, &dot);
    Ok(straight(&render(&svg, size)?))
}

#[cfg(any(target_os = "macos", test))]
pub fn template(running: bool, size: u32) -> Result<Image> {
    let svg = TEMPLATE_SVG.replace("FILL", if running { "#000" } else { "none" });
    Ok(straight(&render(&svg, size)?))
}

/// The icon as an `.icns` file: a header, then one PNG per size, each behind
/// a four-letter type and its length (header included), big-endian.
#[cfg(any(target_os = "macos", test))]
pub fn icns() -> Result<Vec<u8>> {
    const SIZES: [(&[u8; 4], u32); 8] = [
        (b"ic11", 32), // 16pt @2x
        (b"ic12", 64), // 32pt @2x
        (b"ic07", 128),
        (b"ic13", 256), // 128pt @2x
        (b"ic08", 256),
        (b"ic14", 512), // 256pt @2x
        (b"ic09", 512),
        (b"ic10", 1024), // 512pt @2x
    ];
    let mut body = Vec::new();
    for (kind, size) in SIZES {
        let png = render(SVG, size)?
            .encode_png()
            .context("Failed to encode the icon")?;
        body.extend_from_slice(kind);
        body.extend_from_slice(&(png.len() as u32 + 8).to_be_bytes());
        body.extend_from_slice(&png);
    }
    let mut file = b"icns".to_vec();
    file.extend_from_slice(&(body.len() as u32 + 8).to_be_bytes());
    file.extend(body);
    Ok(file)
}

fn render(svg: &str, size: u32) -> Result<Pixmap> {
    let tree = Tree::from_str(svg, &Options::default()).context("Failed to read the icon")?;
    let mut pixmap = Pixmap::new(size, size).context("Invalid icon size")?;
    let scale = size as f32 / tree.size().width();
    resvg::render(
        &tree,
        Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    Ok(pixmap)
}

fn straight(pixmap: &Pixmap) -> Image {
    let rgba = pixmap
        .pixels()
        .iter()
        .flat_map(|p| {
            let c = p.demultiply();
            [c.red(), c.green(), c.blue(), c.alpha()]
        })
        .collect();
    Image {
        size: pixmap.width(),
        rgba,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn center(image: &Image) -> &[u8] {
        let middle = (image.size / 2 * image.size + image.size / 2) as usize * 4;
        &image.rgba[middle..middle + 4]
    }

    #[test]
    fn the_tray_icon_carries_the_status_colour_in_its_dot() {
        let icon = tray(0xe5534b, 64).unwrap();
        assert_eq!(icon.rgba.len(), 64 * 64 * 4);
        assert_eq!(center(&icon), [0xe5, 0x53, 0x4b, 0xff]);
        // The corner is outside the rounded tile, which reaches the edge
        assert_eq!(icon.rgba[3], 0);
        assert_eq!(icon.rgba[32 * 4 + 3], 0xff);
    }

    #[test]
    fn the_menu_bar_icon_is_filled_only_while_running() {
        assert_eq!(center(&template(true, 36).unwrap())[3], 0xff);
        assert_eq!(center(&template(false, 36).unwrap())[3], 0);
    }

    #[test]
    fn icns_entries_are_pngs_of_their_declared_length() {
        let file = icns().unwrap();
        assert_eq!(&file[..4], b"icns");
        let length = |at: usize| u32::from_be_bytes(file[at..at + 4].try_into().unwrap()) as usize;
        assert_eq!(length(4), file.len());

        let (mut at, mut entries) = (8, 0);
        while at < file.len() {
            assert_eq!(&file[at + 8..at + 12], b"\x89PNG");
            at += length(at + 4);
            entries += 1;
        }
        assert_eq!((at, entries), (file.len(), 8));
    }
}
