//! The app icon's generated assets, rendered from `assets/icon.svg` (a full-bleed 100×100 tile).
//!
//! - **macOS** follows Apple's Big Sur grid: the tile is 824/1024 of a transparent canvas with a
//!   soft drop shadow (`icon-macos.svg`), rendered to `macos/kiln-<n>.png` and packed into
//!   `AppIcon.icns` (written here, so generating needs no `iconutil`).
//! - **Linux** gets the full-bleed tile at the usual hicolor sizes, laid out as in an icon theme
//!   (`hicolor/<n>x<n>/apps/kiln.png`) so installing is a copy.
//!
//! `cargo run -p kiln-icons` rewrites them; the outputs are committed.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use resvg::{tiny_skia, usvg};

/// The macOS PNG sizes: everything an `.icns` holds.
pub const MACOS_SIZES: [u32; 7] = [16, 32, 64, 128, 256, 512, 1024];

/// The hicolor sizes Linux desktops look up.
pub const LINUX_SIZES: [u32; 8] = [16, 24, 32, 48, 64, 128, 256, 512];

/// Apple's Big Sur icon grid, in a 1024 canvas: the tile's size and its margin on each side.
const MACOS_CANVAS: f32 = 1024.;
const MACOS_TILE: f32 = 824.;

/// `.icns` element types holding PNG data, with the pixel size each wants (`@2x` types hold the
/// double-size image of the point size).
const ICNS_TYPES: [(&[u8; 4], u32); 10] = [
    (b"icp4", 16),
    (b"icp5", 32),
    (b"ic11", 32),
    (b"ic12", 64),
    (b"ic07", 128),
    (b"ic13", 256),
    (b"ic08", 256),
    (b"ic14", 512),
    (b"ic09", 512),
    (b"ic10", 1024),
];

/// One generated file, its path relative to `assets/`.
#[derive(Debug)]
pub struct Output {
    pub path: PathBuf,
    pub bytes: Vec<u8>,
}

/// Every generated asset for the icon `source` (the text of `assets/icon.svg`).
pub fn outputs(source: &str) -> Result<Vec<Output>> {
    let mut out = Vec::new();
    let macos = macos_svg(source)?;
    let mut macos_pngs = Vec::new();
    for size in MACOS_SIZES {
        let png = render_png(&macos, size)?;
        out.push(Output {
            path: PathBuf::from(format!("macos/kiln-{size}.png")),
            bytes: png.clone(),
        });
        macos_pngs.push((size, png));
    }
    out.push(Output {
        path: "icon-macos.svg".into(),
        bytes: macos.into_bytes(),
    });
    out.push(Output {
        path: "AppIcon.icns".into(),
        bytes: icns(&macos_pngs)?,
    });
    for size in LINUX_SIZES {
        out.push(Output {
            path: linux_icon_path(size),
            bytes: render_png(source, size)?,
        });
    }
    Ok(out)
}

/// Where the Linux icon of `size` lives, under `assets/` and under an icon theme alike.
pub fn linux_icon_path(size: u32) -> PathBuf {
    PathBuf::from(format!("hicolor/{size}x{size}/apps/kiln.png"))
}

/// Writes `outputs` under `assets`, creating directories.
pub fn write(assets: &Path, outputs: &[Output]) -> Result<()> {
    for output in outputs {
        let path = assets.join(&output.path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, &output.bytes).with_context(|| format!("writing {path:?}"))?;
    }
    Ok(())
}

/// The full-bleed `source` placed on Apple's grid: an 824 tile centred in a 1024 canvas, with a
/// soft shadow below it.
pub fn macos_svg(source: &str) -> Result<String> {
    let body = svg_body(source)?;
    let margin = (MACOS_CANVAS - MACOS_TILE) / 2.;
    let scale = MACOS_TILE / 100.;
    Ok(format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1024 1024">
  <!-- Generated from icon.svg by `cargo run -p kiln-icons`: Apple's Big Sur grid. -->
  <defs>
    <filter id="shadow" x="-10%" y="-10%" width="120%" height="125%">
      <feDropShadow dx="0" dy="12" stdDeviation="14" flood-color="#000" flood-opacity="0.3"/>
    </filter>
  </defs>
  <g filter="url(#shadow)">
    <g transform="translate({margin} {margin}) scale({scale})">
{body}
    </g>
  </g>
</svg>
"##
    ))
}

/// What's inside the root `<svg>` element. The source must use a 100×100 view box.
fn svg_body(source: &str) -> Result<&str> {
    let open = source.find("<svg").context("no <svg> element")?;
    let start = open + source[open..].find('>').context("unclosed <svg> tag")? + 1;
    if !source[open..start].contains(r#"viewBox="0 0 100 100""#) {
        bail!("the icon must have viewBox=\"0 0 100 100\"");
    }
    let end = source.rfind("</svg>").context("no </svg>")?;
    Ok(source[start..end].trim_matches('\n'))
}

/// `svg` rendered to a `size`×`size` PNG.
pub fn render_png(svg: &str, size: u32) -> Result<Vec<u8>> {
    let tree = usvg::Tree::from_str(svg, &usvg::Options::default())?;
    let mut pixmap = tiny_skia::Pixmap::new(size, size).context("zero-sized icon")?;
    let scale = size as f32 / tree.size().width();
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    Ok(pixmap.encode_png()?)
}

/// An `.icns` file of PNG elements from `pngs` (pixel size → PNG).
pub fn icns(pngs: &[(u32, Vec<u8>)]) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    for (kind, size) in ICNS_TYPES {
        let png = pngs
            .iter()
            .find(|(s, _)| *s == size)
            .map(|(_, png)| png)
            .with_context(|| format!("no {size}px PNG for the icns"))?;
        body.extend_from_slice(kind);
        body.extend_from_slice(&(png.len() as u32 + 8).to_be_bytes());
        body.extend_from_slice(png);
    }
    let mut file = b"icns".to_vec();
    file.extend_from_slice(&(body.len() as u32 + 8).to_be_bytes());
    file.extend(body);
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = include_str!("../../../assets/icon.svg");

    fn decode(png: &[u8]) -> tiny_skia::Pixmap {
        tiny_skia::Pixmap::decode_png(png).unwrap()
    }

    fn alpha(pixmap: &tiny_skia::Pixmap, x: u32, y: u32) -> u8 {
        pixmap.pixel(x, y).unwrap().alpha()
    }

    #[test]
    fn outputs_cover_macos_icns_and_the_hicolor_sizes() {
        let outputs = outputs(SOURCE).unwrap();
        let paths: Vec<_> = outputs.iter().map(|o| o.path.to_str().unwrap()).collect();
        assert_eq!(
            paths,
            [
                "macos/kiln-16.png",
                "macos/kiln-32.png",
                "macos/kiln-64.png",
                "macos/kiln-128.png",
                "macos/kiln-256.png",
                "macos/kiln-512.png",
                "macos/kiln-1024.png",
                "icon-macos.svg",
                "AppIcon.icns",
                "hicolor/16x16/apps/kiln.png",
                "hicolor/24x24/apps/kiln.png",
                "hicolor/32x32/apps/kiln.png",
                "hicolor/48x48/apps/kiln.png",
                "hicolor/64x64/apps/kiln.png",
                "hicolor/128x128/apps/kiln.png",
                "hicolor/256x256/apps/kiln.png",
                "hicolor/512x512/apps/kiln.png",
            ]
        );
        for output in outputs
            .iter()
            .filter(|o| o.path.extension().unwrap() == "png")
        {
            let pixmap = decode(&output.bytes);
            let name = output.path.to_str().unwrap();
            let size: u32 = name
                .trim_start_matches("macos/kiln-")
                .trim_start_matches("hicolor/")
                .split(['x', '.'])
                .next()
                .unwrap()
                .parse()
                .unwrap();
            assert_eq!((pixmap.width(), pixmap.height()), (size, size), "{name}");
        }
    }

    #[test]
    fn the_macos_icon_sits_on_apples_grid_with_a_transparent_margin() {
        let pixmap = decode(&render_png(&macos_svg(SOURCE).unwrap(), 1024).unwrap());
        // The margin left and right of the tile and above it is clear; the shadow falls below.
        assert_eq!(alpha(&pixmap, 20, 512), 0);
        assert_eq!(alpha(&pixmap, 1003, 512), 0);
        assert_eq!(alpha(&pixmap, 512, 20), 0);
        assert!(alpha(&pixmap, 512, 935) > 0, "a shadow under the tile");
        // The tile spans 100..924 and is opaque inside.
        assert_eq!(alpha(&pixmap, 104, 512), 255);
        assert_eq!(alpha(&pixmap, 919, 512), 255);
        assert_eq!(alpha(&pixmap, 512, 104), 255);
        assert!(alpha(&pixmap, 96, 512) < 128);
    }

    #[test]
    fn the_linux_icon_is_the_full_bleed_tile() {
        let pixmap = decode(&render_png(SOURCE, 64).unwrap());
        assert_eq!(alpha(&pixmap, 1, 32), 255, "edge to edge");
        assert_eq!(alpha(&pixmap, 0, 0), 0, "rounded corner");
    }

    #[test]
    fn macos_svg_rejects_another_view_box() {
        let error = macos_svg(r#"<svg viewBox="0 0 24 24"><rect/></svg>"#).unwrap_err();
        assert!(error.to_string().contains("viewBox"));
    }

    #[test]
    fn icns_holds_one_png_element_per_type_with_big_endian_lengths() {
        let pngs: Vec<_> = MACOS_SIZES
            .iter()
            .map(|&size| (size, vec![size as u8; 3]))
            .collect();
        let file = icns(&pngs).unwrap();
        assert_eq!(&file[..4], b"icns");
        assert_eq!(
            u32::from_be_bytes(file[4..8].try_into().unwrap()) as usize,
            file.len()
        );
        let mut elements = Vec::new();
        let mut at = 8;
        while at < file.len() {
            let kind = std::str::from_utf8(&file[at..at + 4]).unwrap().to_owned();
            let len = u32::from_be_bytes(file[at + 4..at + 8].try_into().unwrap()) as usize;
            elements.push((kind, file[at + 8..at + len].to_vec()));
            at += len;
        }
        assert_eq!(at, file.len());
        let sizes: Vec<_> = elements
            .iter()
            .map(|(kind, data)| (kind.as_str(), data[0] as u32))
            .collect();
        // Sizes wrap at u8 (1024 → 0, 256 → 0, 512 → 0): check the small ones exactly.
        assert_eq!(
            &sizes[..5],
            &[
                ("icp4", 16),
                ("icp5", 32),
                ("ic11", 32),
                ("ic12", 64),
                ("ic07", 128)
            ]
        );
        assert_eq!(
            elements.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>()[5..],
            ["ic13", "ic08", "ic14", "ic09", "ic10"]
        );
    }

    #[test]
    fn icns_needs_every_size() {
        assert!(icns(&[(16, vec![1])]).is_err());
    }

    #[test]
    fn write_lays_outputs_out_under_assets() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = [Output {
            path: linux_icon_path(48),
            bytes: b"png".to_vec(),
        }];
        write(dir.path(), &outputs).unwrap();
        assert_eq!(
            std::fs::read(dir.path().join("hicolor/48x48/apps/kiln.png")).unwrap(),
            b"png"
        );
    }

    /// The committed macOS SVG matches the source (the PNGs are rendered from it; their bytes
    /// may differ by a bit across CPUs, so they're checked by size above, not compared).
    #[test]
    fn committed_macos_svg_is_up_to_date() {
        let committed = include_str!("../../../assets/icon-macos.svg");
        assert_eq!(
            committed,
            macos_svg(SOURCE).unwrap(),
            "run `cargo run -p kiln-icons`"
        );
    }
}
