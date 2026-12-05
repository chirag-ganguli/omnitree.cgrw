//! Generates every OmniTree app icon from one procedural SVG design.
//!
//!     cargo run --release --manifest-path tools/icongen/Cargo.toml
//!
//! Writes to `assets/icons/`:
//!   omnitree.svg / omnitree-macos.svg   editable masters (1024 px)
//!   omnitree.ico                        Windows exe, shortcuts, installer (16-256 px)
//!   omnitree.icns                       macOS .app bundle (16-1024 px, Big Sur grid)
//!   omnitree-256.png / omnitree-1024.png  window icon, website, store listings
//!   web/                                favicon.ico, favicon-32.png, icon-192/512.png, apple-touch-icon.png
//! and a preview sheet to `target/icon-preview.png`.
//!
//! The motif is a squarified treemap (what OmniTree draws) in the app's file-type
//! colours. Sizes of 32 px and below use a simplified 4-tile layout snapped to whole
//! pixels so the icon stays crisp in Explorer lists and the title bar.

use resvg::tiny_skia::{Pixmap, Transform};
use resvg::usvg;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy)]
struct Variant {
    /// Empty margin around the icon body, as a fraction of the canvas.
    inset: f64,
    /// Corner radius as a fraction of the body size.
    corner: f64,
    /// macOS icons carry their own drop shadow.
    shadow: bool,
}

/// Windows / Linux / window icon: nearly full-bleed rounded square.
const STANDARD: Variant = Variant { inset: 0.03, corner: 0.20, shadow: false };
/// macOS Big Sur+ grid: 824 px body on a 1024 px canvas, continuous-corner radius.
const MACOS: Variant = Variant { inset: 100.0 / 1024.0, corner: 0.2237, shadow: true };
/// iOS home-screen icon: opaque square, the OS applies its own corner mask.
const FULL_BLEED: Variant = Variant { inset: 0.0, corner: 0.0, shadow: false };

struct Tile {
    u0: f64,
    v0: f64,
    u1: f64,
    v1: f64,
    color: (u8, u8, u8),
}

const BLUE: (u8, u8, u8) = (63, 155, 242);
const CORAL: (u8, u8, u8) = (230, 85, 79);
const AMBER: (u8, u8, u8) = (235, 165, 55);
const EMERALD: (u8, u8, u8) = (55, 195, 135);
const PURPLE: (u8, u8, u8) = (185, 95, 235);
const CYAN: (u8, u8, u8) = (70, 200, 215);

fn full_layout() -> Vec<Tile> {
    vec![
        Tile { u0: 0.00, v0: 0.00, u1: 0.58, v1: 0.62, color: BLUE },
        Tile { u0: 0.00, v0: 0.62, u1: 0.58, v1: 1.00, color: CORAL },
        Tile { u0: 0.58, v0: 0.00, u1: 1.00, v1: 0.40, color: AMBER },
        Tile { u0: 0.58, v0: 0.40, u1: 0.80, v1: 1.00, color: EMERALD },
        Tile { u0: 0.80, v0: 0.40, u1: 1.00, v1: 0.70, color: PURPLE },
        Tile { u0: 0.80, v0: 0.70, u1: 1.00, v1: 1.00, color: CYAN },
    ]
}

fn small_layout() -> Vec<Tile> {
    vec![
        Tile { u0: 0.0, v0: 0.0, u1: 0.6, v1: 0.6, color: BLUE },
        Tile { u0: 0.0, v0: 0.6, u1: 0.6, v1: 1.0, color: CORAL },
        Tile { u0: 0.6, v0: 0.0, u1: 1.0, v1: 0.45, color: AMBER },
        Tile { u0: 0.6, v0: 0.45, u1: 1.0, v1: 1.0, color: EMERALD },
    ]
}

fn hex(c: (u8, u8, u8)) -> String {
    format!("#{:02x}{:02x}{:02x}", c.0, c.1, c.2)
}

fn mix(c: (u8, u8, u8), target: f64, t: f64) -> (u8, u8, u8) {
    let m = |x: u8| (x as f64 + (target - x as f64) * t).round().clamp(0.0, 255.0) as u8;
    (m(c.0), m(c.1), m(c.2))
}

fn build_svg(size: u32, v: Variant) -> String {
    let s = size as f64;
    let small = size <= 32;
    let pixel_snap = size <= 64;
    let snap = |x: f64| if pixel_snap { x.round() } else { x };

    let b0 = snap(s * v.inset);
    let b1 = snap(s - s * v.inset);
    let bw = b1 - b0;
    let rx = bw * v.corner;

    let pad = bw * if small { 0.16 } else { 0.13 };
    let a0 = snap(b0 + pad);
    let a1 = snap(b1 - pad);
    let area = a1 - a0;
    let gap = if small { (s / 16.0).round().max(1.0) } else { bw * 0.024 };
    let tile_r = if small { (s / 32.0).max(0.5) } else { bw * 0.03 };

    let mut defs = String::new();
    let mut body = String::new();

    defs.push_str(&format!(
        r##"<linearGradient id="bg" x1="0" y1="0" x2="0" y2="1">
  <stop offset="0" stop-color="#2a3a5a"/><stop offset="1" stop-color="#0f1521"/>
</linearGradient>"##
    ));
    if v.shadow {
        defs.push_str(&format!(
            r##"<filter id="shadow" x="-20%" y="-20%" width="140%" height="140%">
  <feDropShadow dx="0" dy="{dy:.2}" stdDeviation="{sd:.2}" flood-color="#000" flood-opacity="0.32"/>
</filter>"##,
            dy = s * 0.012,
            sd = s * 0.016
        ));
    }

    let filter = if v.shadow { r#" filter="url(#shadow)""# } else { "" };
    body.push_str(&format!(
        r#"<rect x="{b0}" y="{b0}" width="{bw}" height="{bw}" rx="{rx:.2}" fill="url(#bg)"{filter}/>"#
    ));
    if !small {
        // Faint rim light along the top edge.
        let sw = (s * 0.004).max(1.0);
        body.push_str(&format!(
            r##"<rect x="{x:.2}" y="{x:.2}" width="{w:.2}" height="{w:.2}" rx="{r:.2}" fill="none" stroke="#ffffff" stroke-opacity="0.09" stroke-width="{sw:.2}"/>"##,
            x = b0 + sw / 2.0,
            w = bw - sw,
            r = rx - sw / 2.0
        ));
    }

    let tiles = if small { small_layout() } else { full_layout() };
    for (i, t) in tiles.iter().enumerate() {
        let edge = |u: f64| snap(a0 + u * area);
        // Small sizes: give the whole (integer) gap to one side so edges stay on pixels.
        let (x0, x1, y0, y1) = if small {
            (
                edge(t.u0),
                edge(t.u1) - if t.u1 < 1.0 { gap } else { 0.0 },
                edge(t.v0),
                edge(t.v1) - if t.v1 < 1.0 { gap } else { 0.0 },
            )
        } else {
            let h = gap / 2.0;
            (
                edge(t.u0) + if t.u0 > 0.0 { h } else { 0.0 },
                edge(t.u1) - if t.u1 < 1.0 { h } else { 0.0 },
                edge(t.v0) + if t.v0 > 0.0 { h } else { 0.0 },
                edge(t.v1) - if t.v1 < 1.0 { h } else { 0.0 },
            )
        };
        let top = mix(t.color, 255.0, if small { 0.12 } else { 0.22 });
        let bottom = mix(t.color, 0.0, 0.10);
        defs.push_str(&format!(
            r#"<linearGradient id="t{i}" x1="0" y1="0" x2="0" y2="1"><stop offset="0" stop-color="{}"/><stop offset="1" stop-color="{}"/></linearGradient>"#,
            hex(top),
            hex(bottom)
        ));
        body.push_str(&format!(
            r#"<rect x="{x0:.2}" y="{y0:.2}" width="{w:.2}" height="{h:.2}" rx="{tile_r:.2}" fill="url(#t{i})"/>"#,
            w = (x1 - x0).max(0.0),
            h = (y1 - y0).max(0.0)
        ));
        if !small {
            // Cushion highlight like the in-app treemap: a soft band across the top of each tile.
            let band = ((y1 - y0) * 0.28).min(bw * 0.05);
            body.push_str(&format!(
                r##"<rect x="{x0:.2}" y="{y0:.2}" width="{w:.2}" height="{band:.2}" rx="{tile_r:.2}" fill="#ffffff" fill-opacity="0.10"/>"##,
                w = (x1 - x0).max(0.0)
            ));
        }
    }

    format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{size}" height="{size}" viewBox="0 0 {size} {size}">
<defs>{defs}</defs>
{body}
</svg>
"#
    )
}

fn render(size: u32, v: Variant) -> Pixmap {
    let svg = build_svg(size, v);
    let tree = usvg::Tree::from_str(&svg, &usvg::Options::default()).expect("valid svg");
    let mut pixmap = Pixmap::new(size, size).expect("pixmap");
    resvg::render(&tree, Transform::identity(), &mut pixmap.as_mut());
    pixmap
}

/// Straight (non-premultiplied) RGBA, as ICO/ICNS expect.
fn rgba(p: &Pixmap) -> Vec<u8> {
    let mut out = Vec::with_capacity(p.data().len());
    for px in p.pixels() {
        let c = px.demultiply();
        out.extend_from_slice(&[c.red(), c.green(), c.blue(), c.alpha()]);
    }
    out
}

fn write_ico(path: &Path, sizes: &[u32]) {
    let mut dir = ico::IconDir::new(ico::ResourceType::Icon);
    for &size in sizes {
        let p = render(size, STANDARD);
        let img = ico::IconImage::from_rgba_data(size, size, rgba(&p));
        dir.add_entry(ico::IconDirEntry::encode(&img).expect("encode ico entry"));
    }
    dir.write(fs::File::create(path).expect("create ico")).expect("write ico");
}

fn write_icns(path: &Path) {
    use icns::{IconFamily, IconType, Image, PixelFormat};
    let mut family = IconFamily::new();
    let entries = [
        (IconType::RGBA32_16x16, 16),
        (IconType::RGBA32_16x16_2x, 32),
        (IconType::RGBA32_32x32, 32),
        (IconType::RGBA32_32x32_2x, 64),
        (IconType::RGBA32_128x128, 128),
        (IconType::RGBA32_128x128_2x, 256),
        (IconType::RGBA32_256x256, 256),
        (IconType::RGBA32_256x256_2x, 512),
        (IconType::RGBA32_512x512, 512),
        (IconType::RGBA32_512x512_2x, 1024),
    ];
    for (ty, size) in entries {
        let p = render(size, MACOS);
        let img = Image::from_data(PixelFormat::RGBA, size, size, rgba(&p)).expect("icns image");
        family.add_icon_with_type(&img, ty).expect("add icns icon");
    }
    family
        .write(fs::File::create(path).expect("create icns"))
        .expect("write icns");
}

/// Every rendered size side by side (at 1:1), for eyeballing small-size legibility.
fn write_preview(path: &Path) {
    let sizes = [16u32, 24, 32, 48, 64, 128, 256];
    let pad = 24u32;
    let width: u32 = sizes.iter().sum::<u32>() + pad * (sizes.len() as u32 + 1);
    let height = 256 * 2 + pad * 3;
    let mut sheet = Pixmap::new(width, height).unwrap();
    sheet.fill(resvg::tiny_skia::Color::from_rgba8(236, 238, 242, 255));
    for (row, v) in [STANDARD, MACOS].into_iter().enumerate() {
        let mut x = pad;
        for &s in &sizes {
            let p = render(s, v);
            let y = pad + row as u32 * (256 + pad) + (256 - s) / 2;
            sheet.draw_pixmap(
                x as i32,
                y as i32,
                p.as_ref(),
                &resvg::tiny_skia::PixmapPaint::default(),
                Transform::identity(),
                None,
            );
            x += s + pad;
        }
    }
    sheet.save_png(path).expect("write preview");
}

fn main() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let out = root.join("assets/icons");
    fs::create_dir_all(&out).unwrap();

    fs::write(out.join("omnitree.svg"), build_svg(1024, STANDARD)).unwrap();
    fs::write(out.join("omnitree-macos.svg"), build_svg(1024, MACOS)).unwrap();
    render(256, STANDARD).save_png(out.join("omnitree-256.png")).unwrap();
    render(1024, STANDARD).save_png(out.join("omnitree-1024.png")).unwrap();
    write_ico(&out.join("omnitree.ico"), &[16, 20, 24, 32, 40, 48, 64, 96, 128, 256]);
    write_icns(&out.join("omnitree.icns"));

    // Website favicons: small .ico for browsers, PNGs for Android/PWA, opaque touch icon for iOS.
    let web = out.join("web");
    fs::create_dir_all(&web).unwrap();
    write_ico(&web.join("favicon.ico"), &[16, 32, 48]);
    render(32, STANDARD).save_png(web.join("favicon-32.png")).unwrap();
    render(192, STANDARD).save_png(web.join("icon-192.png")).unwrap();
    render(512, STANDARD).save_png(web.join("icon-512.png")).unwrap();
    render(180, FULL_BLEED).save_png(web.join("apple-touch-icon.png")).unwrap();

    let preview = root.join("target/icon-preview.png");
    fs::create_dir_all(preview.parent().unwrap()).unwrap();
    write_preview(&preview);

    // Read the containers back to prove they're well-formed.
    let ico = ico::IconDir::read(fs::File::open(out.join("omnitree.ico")).unwrap()).unwrap();
    let icns = icns::IconFamily::read(fs::File::open(out.join("omnitree.icns")).unwrap()).unwrap();
    println!(
        "ico sizes: {:?}",
        ico.entries().iter().map(|e| e.width()).collect::<Vec<_>>()
    );
    println!("icns types: {:?}", icns.available_icons());
    println!("wrote {}", out.canonicalize().unwrap().display());
    println!("preview {}", preview.canonicalize().unwrap().display());
}
