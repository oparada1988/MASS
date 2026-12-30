use ab_glyph::{Font, FontRef, PxScale, ScaleFont};
use image::{imageops, Rgba, RgbaImage};
use std::collections::HashMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// Native 2× HiDPI Stream Deck + / + XL dial card resolution (exact 2:1 aspect -> 200x100 hardware).
pub const DIAL_W: u32 = 400;
pub const DIAL_H: u32 = 200;

/// Unified 2-dial stitched canvas at 2× HiDPI (exact 4:1 aspect -> 400x100 hardware across two dials).
pub const STITCH_W: u32 = DIAL_W * 2;
pub const STITCH_H: u32 = DIAL_H;

static SYSTEM_FONT_STORE: OnceLock<Vec<(Vec<u8>, u32)>> = OnceLock::new();
static SYSTEM_FONT_REFS: OnceLock<Vec<FontRef<'static>>> = OnceLock::new();
static BLURRED_COVER_CACHE: OnceLock<Mutex<HashMap<PathBuf, Arc<RgbaImage>>>> = OnceLock::new();
static RESIZED_COVER_CACHE: OnceLock<Mutex<HashMap<(PathBuf, u32), Arc<RgbaImage>>>> =
    OnceLock::new();

fn query_fc_match(pattern: &str) -> Option<(String, u32)> {
    let out = std::process::Command::new("fc-match")
        .args(["-f", "%{file}\t%{index}\n", pattern])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let line = String::from_utf8_lossy(&out.stdout);
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut parts = trimmed.split('\t');
    let path = parts.next()?.trim().to_string();
    let idx = parts
        .next()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(0);
    if path.is_empty() {
        None
    } else {
        Some((path, idx))
    }
}

fn try_load_font_face(path: &str, index: u32) -> Option<(Vec<u8>, u32)> {
    let data = std::fs::read(path).ok()?;
    let face = FontRef::try_from_slice_and_index(&data, index).ok()?;
    // Reject bitmap-only fonts that have no vector outlines (e.g. color bitmap emoji).
    let has_outline = ['A', '0', 'あ', 'ア', '中', '한', 'а', 'ا']
        .iter()
        .any(|&probe| {
            let gid = face.glyph_id(probe);
            gid.0 != 0 && face.outline_glyph(gid.with_scale(PxScale::from(24.0))).is_some()
        });
    if has_outline {
        Some((data, index))
    } else {
        None
    }
}

/// Loads a prioritized font fallback chain once per process:
/// 1) Primary bold Latin sans font (crisp UI look for English/numbers)
/// 2) System CJK & international fallbacks (Japanese, Korean, Chinese, Cyrillic, etc.)
fn load_system_fonts() -> &'static [FontRef<'static>] {
    let store = SYSTEM_FONT_STORE.get_or_init(|| {
        let mut loaded: Vec<(Vec<u8>, u32)> = Vec::new();
        let mut seen: std::collections::HashSet<(String, u32)> = std::collections::HashSet::new();

        let primary_candidates = [
            "/usr/share/fonts/adwaita-sans-fonts/AdwaitaSans-Regular.ttf",
            "/usr/share/fonts/google-noto/NotoSans-Bold.ttf",
            "/usr/share/fonts/noto/NotoSans-Bold.ttf",
            "/usr/share/fonts/truetype/noto/NotoSans-Bold.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
            "/usr/share/fonts/dejavu-sans-fonts/DejaVuSans-Bold.ttf",
            "/usr/share/fonts/TTF/DejaVuSans-Bold.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
            "/usr/share/fonts/liberation-sans-fonts/LiberationSans-Bold.ttf",
            "/usr/share/fonts/cantarell/Cantarell-Bold.otf",
            "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        ];
        for c in primary_candidates {
            if let Some(entry) = try_load_font_face(c, 0) {
                seen.insert((c.to_string(), 0));
                loaded.push(entry);
                break;
            }
        }

        // Dynamic fontconfig queries for CJK & international scripts (Ubuntu/Mint/Fedora/Arch)
        let fc_patterns = [
            "sans-serif:lang=ja:weight=bold",
            "sans-serif:lang=ja",
            "sans-serif:lang=ko:weight=bold",
            "sans-serif:lang=zh-cn:weight=bold",
            "sans-serif:lang=ar",
        ];
        for pat in fc_patterns {
            if let Some((path, idx)) = query_fc_match(pat) {
                if seen.insert((path.clone(), idx)) {
                    if let Some(entry) = try_load_font_face(&path, idx) {
                        loaded.push(entry);
                    }
                }
            }
        }

        // Static CJK & broad-Unicode fallbacks in case `fc-match` is unavailable
        let fallback_candidates = [
            ("/usr/share/fonts/opentype/noto/NotoSansCJK-Bold.ttc", 0),
            ("/usr/share/fonts/noto-cjk/NotoSansCJK-Bold.ttc", 0),
            ("/usr/share/fonts/google-noto-cjk/NotoSansCJK-Bold.ttc", 0),
            ("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc", 0),
            ("/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc", 0),
            ("/usr/share/fonts/google-noto-cjk/NotoSansCJK-Regular.ttc", 0),
            ("/usr/share/fonts/truetype/droid/DroidSansFallbackFull.ttf", 0),
            ("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf", 0),
            ("/usr/share/fonts/TTF/DejaVuSans.ttf", 0),
        ];
        for (path, idx) in fallback_candidates {
            if seen.insert((path.to_string(), idx)) {
                if let Some(entry) = try_load_font_face(path, idx) {
                    loaded.push(entry);
                }
            }
        }

        loaded
    });

    SYSTEM_FONT_REFS.get_or_init(|| {
        store
            .iter()
            .filter_map(|(bytes, idx)| FontRef::try_from_slice_and_index(bytes, *idx).ok())
            .collect()
    })
}

fn resolve_glyph<'a>(
    fonts: &'a [FontRef<'static>],
    ch: char,
) -> (usize, &'a FontRef<'static>, ab_glyph::GlyphId) {
    for (idx, f) in fonts.iter().enumerate() {
        let gid = f.glyph_id(ch);
        if gid.0 != 0 {
            return (idx, f, gid);
        }
    }
    let f = &fonts[0];
    (0, f, f.glyph_id(ch))
}

/// True Porter-Duff `source-over` alpha compositing so transparent backgrounds stay transparent
/// and anti-aliased edges blend smoothly over any Ballista Card Color or touchscreen wallpaper.
fn blend_pixel(img: &mut RgbaImage, x: i32, y: i32, color: Rgba<u8>, coverage: f32) {
    if x < 0 || y < 0 || x >= img.width() as i32 || y >= img.height() as i32 {
        return;
    }
    let sa = (coverage * (color[3] as f32 / 255.0)).clamp(0.0, 1.0);
    if sa <= 0.001 {
        return;
    }
    let dst = img.get_pixel(x as u32, y as u32);
    let da = dst[3] as f32 / 255.0;
    let out_a = sa + da * (1.0 - sa);
    if out_a <= 0.001 {
        return;
    }
    let inv = 1.0 - sa;
    let r = ((color[0] as f32 * sa + dst[0] as f32 * da * inv) / out_a)
        .round()
        .clamp(0.0, 255.0) as u8;
    let g = ((color[1] as f32 * sa + dst[1] as f32 * da * inv) / out_a)
        .round()
        .clamp(0.0, 255.0) as u8;
    let b = ((color[2] as f32 * sa + dst[2] as f32 * da * inv) / out_a)
        .round()
        .clamp(0.0, 255.0) as u8;
    let a = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
    img.put_pixel(x as u32, y as u32, Rgba([r, g, b, a]));
}

fn fill_rounded_rect(
    img: &mut RgbaImage,
    x0: i32,
    y0: i32,
    w: i32,
    h: i32,
    radius: f32,
    color: Rgba<u8>,
) {
    let r = radius.min(w as f32 / 2.0).min(h as f32 / 2.0);
    for dy in 0..h {
        for dx in 0..w {
            let fx = dx as f32 + 0.5;
            let fy = dy as f32 + 0.5;
            let cx = if fx < r {
                r - fx
            } else if fx > w as f32 - r {
                fx - (w as f32 - r)
            } else {
                0.0
            };
            let cy = if fy < r {
                r - fy
            } else if fy > h as f32 - r {
                fy - (h as f32 - r)
            } else {
                0.0
            };
            let dist = (cx * cx + cy * cy).sqrt();
            if dist <= r + 0.5 {
                let cov = (r - dist + 0.5).clamp(0.0, 1.0);
                blend_pixel(img, x0 + dx, y0 + dy, color, cov);
            }
        }
    }
}

fn stroke_rounded_rect(
    img: &mut RgbaImage,
    x0: i32,
    y0: i32,
    w: i32,
    h: i32,
    radius: f32,
    thickness: f32,
    color: Rgba<u8>,
) {
    let r = radius.min(w as f32 / 2.0).min(h as f32 / 2.0);
    let half_w = w as f32 / 2.0;
    let half_h = h as f32 / 2.0;
    for dy in 0..h {
        for dx in 0..w {
            let px = (dx as f32 + 0.5 - half_w).abs() - (half_w - r);
            let py = (dy as f32 + 0.5 - half_h).abs() - (half_h - r);
            let outside = (px.max(0.0).powi(2) + py.max(0.0).powi(2)).sqrt();
            let inside = px.max(py).min(0.0);
            let sdf = outside + inside - r;
            if sdf <= 0.5 && sdf >= -(thickness + 0.5) {
                let outer_cov = (0.5 - sdf).clamp(0.0, 1.0);
                let inner_cov = (sdf + thickness + 0.5).clamp(0.0, 1.0);
                let cov = outer_cov.min(inner_cov);
                blend_pixel(img, x0 + dx, y0 + dy, color, cov);
            }
        }
    }
}

fn fill_circle(img: &mut RgbaImage, cx: f32, cy: f32, r: f32, color: Rgba<u8>) {
    let x_min = (cx - r - 1.5).floor() as i32;
    let x_max = (cx + r + 1.5).ceil() as i32;
    let y_min = (cy - r - 1.5).floor() as i32;
    let y_max = (cy + r + 1.5).ceil() as i32;
    for y in y_min..=y_max {
        for x in x_min..=x_max {
            let d = ((x as f32 + 0.5 - cx).powi(2) + (y as f32 + 0.5 - cy).powi(2)).sqrt();
            if d <= r + 0.5 {
                let cov = (r - d + 0.5).clamp(0.0, 1.0);
                blend_pixel(img, x, y, color, cov);
            }
        }
    }
}

fn draw_line_thick(
    img: &mut RgbaImage,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    thickness: f32,
    color: Rgba<u8>,
) {
    let r = thickness * 0.5;
    let min_x = (x0.min(x1) - r - 1.5).floor() as i32;
    let max_x = (x0.max(x1) + r + 1.5).ceil() as i32;
    let min_y = (y0.min(y1) - r - 1.5).floor() as i32;
    let max_y = (y0.max(y1) + r + 1.5).ceil() as i32;
    let dx = x1 - x0;
    let dy = y1 - y0;
    let len_sq = (dx * dx + dy * dy).max(1e-5);
    for y in min_y..=max_y {
        for x in min_x..=max_x {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            let t = (((px - x0) * dx + (py - y0) * dy) / len_sq).clamp(0.0, 1.0);
            let proj_x = x0 + t * dx;
            let proj_y = y0 + t * dy;
            let d = ((px - proj_x).powi(2) + (py - proj_y).powi(2)).sqrt();
            if d <= r + 0.5 {
                let cov = (r - d + 0.5).clamp(0.0, 1.0);
                blend_pixel(img, x, y, color, cov);
            }
        }
    }
}

fn fill_triangle(
    img: &mut RgbaImage,
    p0: (f32, f32),
    p1: (f32, f32),
    p2: (f32, f32),
    color: Rgba<u8>,
) {
    let min_x = p0.0.min(p1.0).min(p2.0).floor() as i32 - 1;
    let max_x = p0.0.max(p1.0).max(p2.0).ceil() as i32 + 1;
    let min_y = p0.1.min(p1.1).min(p2.1).floor() as i32 - 1;
    let max_y = p0.1.max(p1.1).max(p2.1).ceil() as i32 + 1;

    let edge = |a: (f32, f32), b: (f32, f32), px: f32, py: f32| -> f32 {
        (px - a.0) * (b.1 - a.1) - (py - a.1) * (b.0 - a.0)
    };
    let area = edge(p0, p1, p2.0, p2.1);
    if area.abs() < 1e-4 {
        return;
    }
    let sign = area.signum();

    // 4x4 supersampling for crisp anti-aliased triangle edges
    for y in min_y..=max_y {
        for x in min_x..=max_x {
            let mut hits = 0u32;
            for sy in 0..4 {
                for sx in 0..4 {
                    let px = x as f32 + (sx as f32 + 0.5) * 0.25;
                    let py = y as f32 + (sy as f32 + 0.5) * 0.25;
                    let e0 = edge(p0, p1, px, py) * sign;
                    let e1 = edge(p1, p2, px, py) * sign;
                    let e2 = edge(p2, p0, px, py) * sign;
                    if e0 >= 0.0 && e1 >= 0.0 && e2 >= 0.0 {
                        hits += 1;
                    }
                }
            }
            if hits > 0 {
                blend_pixel(img, x, y, color, hits as f32 / 16.0);
            }
        }
    }
}

fn draw_arc(
    img: &mut RgbaImage,
    cx: f32,
    cy: f32,
    radius: f32,
    start_deg: f32,
    end_deg: f32,
    thickness: f32,
    color: Rgba<u8>,
) {
    let steps = 24;
    let mut prev: Option<(f32, f32)> = None;
    for i in 0..=steps {
        let t = i as f32 / steps as f32;
        let rad = (start_deg + (end_deg - start_deg) * t).to_radians();
        let pt = (cx + radius * rad.cos(), cy + radius * rad.sin());
        if let Some(p) = prev {
            draw_line_thick(img, p.0, p.1, pt.0, pt.1, thickness, color);
        }
        prev = Some(pt);
    }
}

fn draw_play_glyph(img: &mut RgbaImage, cx: f32, cy: f32, size: f32, color: Rgba<u8>) {
    let half = size * 0.5;
    fill_triangle(
        img,
        (cx - half * 0.72, cy - half),
        (cx + half * 0.95, cy),
        (cx - half * 0.72, cy + half),
        color,
    );
}

fn draw_pause_glyph(img: &mut RgbaImage, cx: f32, cy: f32, size: f32, color: Rgba<u8>) {
    let bar_w = (size * 0.28).round() as i32;
    let bar_h = size.round() as i32;
    let gap = (size * 0.24).round() as i32;
    let x0 = (cx - (bar_w as f32 + gap as f32 * 0.5)).round() as i32;
    let y0 = (cy - bar_h as f32 * 0.5).round() as i32;
    fill_rounded_rect(img, x0, y0, bar_w, bar_h, 4.0, color);
    fill_rounded_rect(img, x0 + bar_w + gap, y0, bar_w, bar_h, 4.0, color);
}

fn draw_play_pause_glyph(img: &mut RgbaImage, cx: f32, cy: f32, size: f32, color: Rgba<u8>) {
    let tri_h = size * 0.84;
    let tri_x = cx - size * 0.26;
    fill_triangle(
        img,
        (tri_x - size * 0.28, cy - tri_h * 0.5),
        (tri_x + size * 0.34, cy),
        (tri_x - size * 0.28, cy + tri_h * 0.5),
        color,
    );
    let bar_w = (size * 0.16).round().max(4.0) as i32;
    let bar_h = (size * 0.80).round() as i32;
    let y0 = (cy - bar_h as f32 * 0.5).round() as i32;
    let bx1 = (cx + size * 0.16).round() as i32;
    let bx2 = bx1 + bar_w + (size * 0.10).round().max(3.0) as i32;
    fill_rounded_rect(img, bx1, y0, bar_w, bar_h, 3.0, color);
    fill_rounded_rect(img, bx2, y0, bar_w, bar_h, 3.0, color);
}

fn draw_speaker_glyph(
    img: &mut RgbaImage,
    cx: f32,
    cy: f32,
    size: f32,
    muted: bool,
    color: Rgba<u8>,
) {
    let body_w = (size * 0.24).round() as i32;
    let body_h = (size * 0.36).round() as i32;
    let bx = (cx - size * 0.44).round() as i32;
    let by = (cy - body_h as f32 * 0.5).round() as i32;
    fill_rounded_rect(img, bx, by, body_w, body_h, 3.5, color);

    let cone_left = bx as f32 + body_w as f32 - 2.0;
    let cone_right = cx + size * 0.04;
    fill_triangle(
        img,
        (cone_left, cy - size * 0.18),
        (cone_right, cy - size * 0.44),
        (cone_right, cy + size * 0.44),
        color,
    );
    fill_triangle(
        img,
        (cone_left, cy - size * 0.18),
        (cone_right, cy + size * 0.44),
        (cone_left, cy + size * 0.18),
        color,
    );

    if muted {
        let x1 = cx + size * 0.16;
        let x2 = cx + size * 0.44;
        let y1 = cy - size * 0.14;
        let y2 = cy + size * 0.14;
        let red = Rgba([239, 68, 68, 255]);
        draw_line_thick(img, x1, y1, x2, y2, (size * 0.10).max(3.5), red);
        draw_line_thick(img, x2, y1, x1, y2, (size * 0.10).max(3.5), red);
    } else {
        let stroke = (size * 0.09).max(3.0);
        draw_arc(img, cone_right - 2.0, cy, size * 0.24, -42.0, 42.0, stroke, color);
        draw_arc(img, cone_right - 2.0, cy, size * 0.40, -48.0, 48.0, stroke, color);
    }
}

fn draw_playlist_glyph(img: &mut RgbaImage, cx: f32, cy: f32, size: f32, color: Rgba<u8>) {
    let start_x = (cx - size * 0.46).round() as i32;
    let dot_sz = (size * 0.16).round().max(4.0) as i32;
    let line_x = start_x + dot_sz + (size * 0.10).round().max(4.0) as i32;
    let line_h = (size * 0.12).round().max(4.0) as i32;
    let full_w = (size * 0.66).round() as i32;
    let short_w = (size * 0.48).round() as i32;
    let offsets = [-0.28f32, 0.0f32, 0.28f32];
    for (idx, off) in offsets.iter().enumerate() {
        let y = (cy + size * off - dot_sz as f32 * 0.5).round() as i32;
        fill_rounded_rect(img, start_x, y, dot_sz, dot_sz, 3.0, color);
        let ly = (cy + size * off - line_h as f32 * 0.5).round() as i32;
        let lw = if idx == 2 { short_w } else { full_w };
        fill_rounded_rect(img, line_x, ly, lw, line_h, (line_h as f32) * 0.5, color);
    }
}

fn draw_music_note_glyph(img: &mut RgbaImage, cx: f32, cy: f32, size: f32, color: Rgba<u8>) {
    let r = size * 0.16;
    let lx = cx - size * 0.22;
    let rx = cx + size * 0.22;
    let ly = cy + size * 0.28;
    let ry = cy + size * 0.18;
    let top_y = cy - size * 0.32;
    let stem_w = (size * 0.10).max(3.5);
    fill_circle(img, lx, ly, r, color);
    fill_circle(img, rx, ry, r, color);
    draw_line_thick(img, lx + r * 0.72, ly, lx + r * 0.72, top_y + 6.0, stem_w, color);
    draw_line_thick(img, rx + r * 0.72, ry, rx + r * 0.72, top_y - 2.0, stem_w, color);
    draw_line_thick(
        img,
        lx + r * 0.72,
        top_y + 6.0,
        rx + r * 0.72,
        top_y - 2.0,
        stem_w * 1.4,
        color,
    );
}

fn measure_text_width(text: &str, px_size: f32) -> f32 {
    let fonts = load_system_fonts();
    if fonts.is_empty() {
        return 0.0;
    }
    let scale = PxScale::from(px_size);
    let mut width = 0.0f32;
    let mut prev: Option<(usize, ab_glyph::GlyphId)> = None;
    for ch in text.chars() {
        let (fidx, font, gid) = resolve_glyph(fonts, ch);
        let scaled = font.as_scaled(scale);
        if let Some((prev_fidx, prev_gid)) = prev {
            if prev_fidx == fidx {
                width += scaled.kern(prev_gid, gid);
            }
        }
        width += scaled.h_advance(gid);
        prev = Some((fidx, gid));
    }
    width
}

fn draw_text_clipped(
    img: &mut RgbaImage,
    text: &str,
    x: f32,
    y_baseline: f32,
    px_size: f32,
    max_width: f32,
    color: Rgba<u8>,
) -> f32 {
    let fonts = load_system_fonts();
    if fonts.is_empty() {
        return 0.0;
    }
    let scale = PxScale::from(px_size);

    let ellipsis = "…";
    let (_, ell_font, ell_gid) = resolve_glyph(fonts, '…');
    let ell_w = ell_font.as_scaled(scale).h_advance(ell_gid);

    let mut rendered = String::new();
    let mut width = 0.0f32;
    let chars: Vec<char> = text.chars().collect();
    for (i, &ch) in chars.iter().enumerate() {
        let (_, font, gid) = resolve_glyph(fonts, ch);
        let adv = font.as_scaled(scale).h_advance(gid);
        let remaining = i + 1 < chars.len();
        if width + adv + if remaining { ell_w } else { 0.0 } > max_width {
            if !rendered.is_empty() {
                rendered.push_str(ellipsis);
            }
            break;
        }
        rendered.push(ch);
        width += adv;
    }

    let mut caret_x = x;
    let mut prev: Option<(usize, ab_glyph::GlyphId)> = None;
    for ch in rendered.chars() {
        let (fidx, font, gid) = resolve_glyph(fonts, ch);
        let scaled = font.as_scaled(scale);
        if let Some((prev_fidx, prev_gid)) = prev {
            if prev_fidx == fidx {
                caret_x += scaled.kern(prev_gid, gid);
            }
        }
        let glyph = gid.with_scale_and_position(scale, ab_glyph::point(caret_x, y_baseline));
        if let Some(outlined) = font.outline_glyph(glyph) {
            let bounds = outlined.px_bounds();
            outlined.draw(|gx, gy, v| {
                let px = bounds.min.x as i32 + gx as i32;
                let py = bounds.min.y as i32 + gy as i32;
                blend_pixel(img, px, py, color, v);
            });
        }
        caret_x += scaled.h_advance(gid);
        prev = Some((fidx, gid));
    }
    caret_x - x
}

fn draw_text_right_aligned(
    img: &mut RgbaImage,
    text: &str,
    right_x: f32,
    y_baseline: f32,
    px_size: f32,
    max_width: f32,
    color: Rgba<u8>,
) {
    let w = measure_text_width(text, px_size).min(max_width);
    let x = (right_x - w).max(0.0);
    let _ = draw_text_clipped(img, text, x, y_baseline, px_size, max_width, color);
}

/// Draws single-line text at `preferred_px`, scaling down cleanly toward `min_px` only if needed
/// so large hardware-legible labels never clip unnecessarily.
fn draw_text_autofit(
    img: &mut RgbaImage,
    text: &str,
    x: f32,
    y_baseline: f32,
    preferred_px: f32,
    min_px: f32,
    max_width: f32,
    color: Rgba<u8>,
) -> f32 {
    let measured = measure_text_width(text, preferred_px);
    let px_size = if measured > max_width && measured > 1.0 {
        (preferred_px * (max_width / measured)).clamp(min_px, preferred_px)
    } else {
        preferred_px
    };
    draw_text_clipped(img, text, x, y_baseline, px_size, max_width + 2.0, color)
}

/// Wraps text cleanly across up to 2 lines (word-aware + character-level fallback for spaceless CJK).
fn draw_text_wrapped_2lines(
    img: &mut RgbaImage,
    text: &str,
    x: f32,
    y_line1: f32,
    line_gap: f32,
    px_size: f32,
    max_width: f32,
    color: Rgba<u8>,
) -> usize {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return 0;
    }
    if measure_text_width(trimmed, px_size) <= max_width {
        let _ = draw_text_clipped(img, trimmed, x, y_line1 + line_gap * 0.35, px_size, max_width, color);
        return 1;
    }

    let words: Vec<&str> = trimmed.split_whitespace().collect();
    if words.len() <= 1 || measure_text_width(words[0], px_size) > max_width {
        // Character-level wrap for spaceless CJK titles or single long tokens
        let mut line1 = String::new();
        let mut split_byte = 0usize;
        for (bidx, ch) in trimmed.char_indices() {
            let mut cand = line1.clone();
            cand.push(ch);
            if measure_text_width(&cand, px_size) <= max_width || line1.is_empty() {
                line1 = cand;
                split_byte = bidx + ch.len_utf8();
            } else {
                break;
            }
        }
        let line2 = trimmed[split_byte..].trim_start();
        let _ = draw_text_clipped(img, &line1, x, y_line1, px_size, max_width, color);
        if !line2.is_empty() {
            let _ = draw_text_clipped(img, line2, x, y_line1 + line_gap, px_size, max_width, color);
            return 2;
        }
        return 1;
    }

    let mut line1 = String::new();
    let mut split_idx = 0usize;
    for (i, word) in words.iter().enumerate() {
        let cand = if line1.is_empty() {
            (*word).to_string()
        } else {
            format!("{line1} {word}")
        };
        if measure_text_width(&cand, px_size) <= max_width || line1.is_empty() {
            line1 = cand;
            split_idx = i + 1;
        } else {
            break;
        }
    }

    let line2 = words[split_idx..].join(" ");
    let _ = draw_text_clipped(img, &line1, x, y_line1, px_size, max_width, color);
    if !line2.is_empty() {
        let _ = draw_text_clipped(img, &line2, x, y_line1 + line_gap, px_size, max_width, color);
        2
    } else {
        1
    }
}

fn draw_pill(
    img: &mut RgbaImage,
    x: i32,
    y: i32,
    h: i32,
    text: &str,
    px_size: f32,
    bg: Rgba<u8>,
    fg: Rgba<u8>,
) -> i32 {
    let tw = measure_text_width(text, px_size);
    let pad_x = 12.0;
    let w = (tw + pad_x * 2.0).ceil().max(56.0) as i32;
    fill_rounded_rect(img, x, y, w, h, (h as f32) * 0.32, bg);
    let baseline = y as f32 + h as f32 * 0.72;
    let _ = draw_text_clipped(img, text, x as f32 + pad_x, baseline, px_size, tw + 64.0, fg);
    w
}

fn load_resized_cover(cover_path: &Path, size: u32) -> Option<Arc<RgbaImage>> {
    let key = (cover_path.to_path_buf(), size);
    let cache = RESIZED_COVER_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(g) = cache.lock() {
        if let Some(hit) = g.get(&key) {
            return Some(hit.clone());
        }
    }
    let src = image::open(cover_path).ok()?;
    let resized = Arc::new(
        src.resize_to_fill(size, size, imageops::FilterType::Lanczos3)
            .to_rgba8(),
    );
    if let Ok(mut g) = cache.lock() {
        if g.len() >= 16 {
            g.clear();
        }
        g.insert(key, resized.clone());
    }
    Some(resized)
}

fn composite_cover_rounded(
    img: &mut RgbaImage,
    cover_path: &Path,
    x0: i32,
    y0: i32,
    size: u32,
    radius: f32,
) -> bool {
    let Some(resized) = load_resized_cover(cover_path, size) else {
        return false;
    };
    let s = size as f32;
    let r = radius.min(s / 2.0);
    for dy in 0..size {
        for dx in 0..size {
            let fx = dx as f32 + 0.5;
            let fy = dy as f32 + 0.5;
            let cx = if fx < r {
                r - fx
            } else if fx > s - r {
                fx - (s - r)
            } else {
                0.0
            };
            let cy = if fy < r {
                r - fy
            } else if fy > s - r {
                fy - (s - r)
            } else {
                0.0
            };
            let dist = (cx * cx + cy * cy).sqrt();
            if dist <= r + 0.5 {
                let cov = (r - dist + 0.5).clamp(0.0, 1.0);
                let px = *resized.get_pixel(dx, dy);
                blend_pixel(img, x0 + dx as i32, y0 + dy as i32, px, cov);
            }
        }
    }
    true
}

fn new_transparent_dial() -> RgbaImage {
    RgbaImage::from_pixel(DIAL_W, DIAL_H, Rgba([0, 0, 0, 0]))
}

fn sanitize_slot(slot: &str) -> String {
    slot.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn write_png_atomic(cache_dir: &Path, name: &str, img: &RgbaImage) -> Option<PathBuf> {
    let cards_dir = cache_dir.join("cards");
    let _ = std::fs::create_dir_all(&cards_dir);
    let dest = cards_dir.join(format!("{name}.png"));
    let tmp = cards_dir.join(format!("{name}.tmp.png"));
    if img.save_with_format(&tmp, image::ImageFormat::Png).is_ok() {
        if std::fs::rename(&tmp, &dest).is_ok() {
            return Some(dest);
        }
    }
    None
}

/// Renders a crisp 400x200 (2:1) transparent Stream Deck + Now Playing & Volume dial card.
pub fn render_now_playing_dial_image(
    player_name: &str,
    title: &str,
    artist: &str,
    state: &str,
    volume: u8,
    muted: bool,
    cover_path: Option<&Path>,
) -> RgbaImage {
    let mut img = new_transparent_dial();

    // Left 148x148 rounded album art (or translucent fallback tile with music note glyph)
    let drawn_cover = cover_path
        .map(|p| composite_cover_rounded(&mut img, p, 18, 26, 148, 18.0))
        .unwrap_or(false);
    if !drawn_cover {
        fill_rounded_rect(&mut img, 18, 26, 148, 148, 18.0, Rgba([255, 255, 255, 20]));
        stroke_rounded_rect(&mut img, 18, 26, 148, 148, 18.0, 2.0, Rgba([255, 255, 255, 42]));
        draw_music_note_glyph(&mut img, 92.0, 100.0, 68.0, Rgba([236, 236, 239, 235]));
    }

    // Status pill & player name
    let (badge_txt, badge_bg) = match state {
        "playing" => ("PLAYING", Rgba([34, 197, 94, 230])),
        "paused" => ("PAUSED", Rgba([217, 119, 6, 230])),
        _ => ("IDLE", Rgba([113, 113, 122, 185])),
    };
    let pill_w = draw_pill(
        &mut img,
        182,
        26,
        28,
        badge_txt,
        16.0,
        badge_bg,
        Rgba([255, 255, 255, 255]),
    );
    let _ = draw_text_clipped(
        &mut img,
        player_name,
        182.0 + pill_w as f32 + 10.0,
        46.0,
        17.5,
        (386.0 - (182.0 + pill_w as f32 + 10.0)).max(40.0),
        Rgba([192, 192, 204, 240]),
    );

    // Track Title & Artist
    let display_title = if title.is_empty() {
        "Nothing Playing"
    } else {
        title
    };
    let display_artist = if artist.is_empty() {
        player_name
    } else {
        artist
    };
    let _ = draw_text_clipped(
        &mut img,
        display_title,
        182.0,
        92.0,
        26.0,
        204.0,
        Rgba([255, 255, 255, 255]),
    );
    let _ = draw_text_clipped(
        &mut img,
        display_artist,
        182.0,
        124.0,
        20.0,
        204.0,
        Rgba([196, 196, 212, 235]),
    );

    // Bottom right Volume Bar + %
    let bar_x = 182;
    let bar_y = 154;
    let bar_w = 136;
    let bar_h = 14;
    fill_rounded_rect(&mut img, bar_x, bar_y, bar_w, bar_h, 7.0, Rgba([255, 255, 255, 36]));
    let fill_w = ((bar_w as f32) * (volume.min(100) as f32 / 100.0)).round() as i32;
    let bar_col = if muted {
        Rgba([239, 68, 68, 255])
    } else {
        Rgba([145, 70, 255, 255])
    };
    if fill_w > 0 {
        fill_rounded_rect(&mut img, bar_x, bar_y, fill_w.max(10), bar_h, 7.0, bar_col);
    }

    let vol_lbl = if muted {
        "MUTE".to_string()
    } else {
        format!("{volume}%")
    };
    draw_text_right_aligned(
        &mut img,
        &vol_lbl,
        386.0,
        168.0,
        19.0,
        62.0,
        if muted {
            Rgba([248, 113, 113, 255])
        } else {
            Rgba([236, 236, 239, 255])
        },
    );

    img
}

pub fn render_now_playing_dial(
    cache_dir: &Path,
    slot: &str,
    player_name: &str,
    title: &str,
    artist: &str,
    state: &str,
    volume: u8,
    muted: bool,
    cover_path: Option<&Path>,
) -> Option<PathBuf> {
    let img = render_now_playing_dial_image(
        player_name,
        title,
        artist,
        state,
        volume,
        muted,
        cover_path,
    );
    write_png_atomic(cache_dir, &format!("np_{}", sanitize_slot(slot)), &img)
}

#[derive(Debug, Clone)]
pub struct StitchedNowPlayingParams<'a> {
    pub player_name: &'a str,
    pub title: &'a str,
    pub artist: &'a str,
    pub album: &'a str,
    pub state: &'a str,
    pub volume: u8,
    pub muted: bool,
    pub elapsed_secs: Option<f64>,
    pub duration_secs: Option<f64>,
    pub cover_path: Option<&'a Path>,
    pub album_backdrop: bool,
    pub bg_opacity: u8,
    pub show_progress: bool,
    pub accent_color: &'a str,
    pub vol_hud_active: bool,
}

pub fn parse_hex_rgb(hex: &str) -> (u8, u8, u8) {
    let s = hex.trim().trim_start_matches('#');
    if s.len() == 6 {
        if let (Ok(r), Ok(g), Ok(b)) = (
            u8::from_str_radix(&s[0..2], 16),
            u8::from_str_radix(&s[2..4], 16),
            u8::from_str_radix(&s[4..6], 16),
        ) {
            return (r, g, b);
        }
    }
    (145, 70, 255)
}

fn format_mm_ss(secs: f64) -> String {
    let total = secs.max(0.0).floor() as u64;
    let hrs = total / 3600;
    let mins = (total % 3600) / 60;
    let s = total % 60;
    if hrs > 0 {
        format!("{hrs}:{mins:02}:{s:02}")
    } else {
        format!("{mins}:{s:02}")
    }
}

fn load_blurred_cover(cover_path: &Path) -> Option<Arc<RgbaImage>> {
    let cache = BLURRED_COVER_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(g) = cache.lock() {
        if let Some(hit) = g.get(cover_path) {
            return Some(hit.clone());
        }
    }
    let src = image::open(cover_path).ok()?;
    let small = src
        .resize_to_fill(128, 128, imageops::FilterType::Triangle)
        .to_rgba8();
    let blurred = Arc::new(imageops::blur(&small, 5.0));
    if let Ok(mut g) = cache.lock() {
        if g.len() >= 12 {
            g.clear();
        }
        g.insert(cover_path.to_path_buf(), blurred.clone());
    }
    Some(blurred)
}

fn composite_blurred_backdrop_rounded(
    img: &mut RgbaImage,
    cover_path: &Path,
    x0: i32,
    y0: i32,
    w: u32,
    h: u32,
    radius: f32,
) -> bool {
    let Some(blurred) = load_blurred_cover(cover_path) else {
        return false;
    };
    let bw = blurred.width().max(1) as f32;
    let bh = blurred.height().max(1) as f32;
    let fw = w as f32;
    let fh = h as f32;
    let scale = (fw / bw).max(fh / bh);
    let draw_w = bw * scale;
    let draw_h = bh * scale;
    let ox = (fw - draw_w) * 0.5;
    let oy = (fh - draw_h) * 0.5;
    let r = radius.min(fw / 2.0).min(fh / 2.0);

    for dy in 0..h {
        let fy = dy as f32 + 0.5;
        let cy = if fy < r {
            r - fy
        } else if fy > fh - r {
            fy - (fh - r)
        } else {
            0.0
        };
        let sy = ((fy - oy) / scale).clamp(0.0, bh - 1.001);
        let sy0 = sy.floor() as u32;
        let sy1 = (sy0 + 1).min(blurred.height() - 1);
        let ty = sy - sy0 as f32;

        for dx in 0..w {
            let fx = dx as f32 + 0.5;
            let cx = if fx < r {
                r - fx
            } else if fx > fw - r {
                fx - (fw - r)
            } else {
                0.0
            };
            let dist = (cx * cx + cy * cy).sqrt();
            if dist > r + 0.5 {
                continue;
            }
            let cov = (r - dist + 0.5).clamp(0.0, 1.0);
            let sx = ((fx - ox) / scale).clamp(0.0, bw - 1.001);
            let sx0 = sx.floor() as u32;
            let sx1 = (sx0 + 1).min(blurred.width() - 1);
            let tx = sx - sx0 as f32;

            let p00 = blurred.get_pixel(sx0, sy0).0;
            let p10 = blurred.get_pixel(sx1, sy0).0;
            let p01 = blurred.get_pixel(sx0, sy1).0;
            let p11 = blurred.get_pixel(sx1, sy1).0;

            let mut rgba = [0u8; 4];
            for ch in 0..4 {
                let top = p00[ch] as f32 * (1.0 - tx) + p10[ch] as f32 * tx;
                let bot = p01[ch] as f32 * (1.0 - tx) + p11[ch] as f32 * tx;
                rgba[ch] = (top * (1.0 - ty) + bot * ty).round().clamp(0.0, 255.0) as u8;
            }
            blend_pixel(img, x0 + dx as i32, y0 + dy as i32, Rgba(rgba), cov);

            // Subtle horizontal dark scrim for crisp foreground legibility over any album art
            let t = fx / fw.max(1.0);
            let scrim_a = if t <= 0.55 {
                0.50 + (0.60 - 0.50) * (t / 0.55)
            } else {
                0.60 + (0.66 - 0.60) * ((t - 0.55) / 0.45)
            };
            blend_pixel(
                img,
                x0 + dx as i32,
                y0 + dy as i32,
                Rgba([13, 13, 23, (scrim_a * 255.0).round() as u8]),
                cov,
            );
        }
    }
    true
}

/// Renders the unified 800×200 (2× HiDPI -> 400×100 hardware) TouchPulse-inspired Option A
/// Stitched 2-Dial Now Playing card with large crisp cover art, generous Title + Artist · Album,
/// compact top-right player/mute pill, inline progress bar with start/end timestamps, optional
/// Gaussian-blurred Album Art Backdrop, adjustable Background Opacity (0%–100%), and an on-demand
/// 3-second Volume Bar HUD that replaces the progress bar when turning/pressing the volume dial.
pub fn render_stitched_now_playing_image(params: &StitchedNowPlayingParams<'_>) -> RgbaImage {
    let mut img = RgbaImage::from_pixel(STITCH_W, STITCH_H, Rgba([0, 0, 0, 0]));
    let (ar, ag, ab) = parse_hex_rgb(params.accent_color);
    let is_playing = params.state == "playing";

    let pad = 4i32;
    let cw = (STITCH_W as i32) - pad * 2;
    let ch = (STITCH_H as i32) - pad * 2;
    let card_r = 20.0f32;
    let bg_alpha = (params.bg_opacity.min(100) as f32) / 100.0;
    let use_shadow = params.album_backdrop || bg_alpha < 0.72;

    // 1. Unified 800×200 rounded card background
    if params.album_backdrop {
        let drawn_blur = params
            .cover_path
            .map(|p| {
                composite_blurred_backdrop_rounded(
                    &mut img,
                    p,
                    pad,
                    pad,
                    cw as u32,
                    ch as u32,
                    card_r,
                )
            })
            .unwrap_or(false);
        if !drawn_blur {
            fill_rounded_rect(&mut img, pad, pad, cw, ch, card_r, Rgba([22, 22, 30, 240]));
        }
    } else if bg_alpha > 0.005 {
        let a = (bg_alpha * 255.0).round().clamp(0.0, 255.0) as u8;
        fill_rounded_rect(&mut img, pad, pad, cw, ch, card_r, Rgba([22, 22, 28, a]));
    }

    // Outer unified border glow
    if params.album_backdrop || bg_alpha > 0.005 || is_playing || params.vol_hud_active {
        let (border_col, border_w) = if params.vol_hud_active && params.muted {
            (Rgba([239, 68, 68, 204]), 3.0)
        } else if is_playing || params.vol_hud_active {
            (Rgba([ar, ag, ab, 168]), 2.8)
        } else {
            let a = (0.12 * bg_alpha.max(0.25) * 255.0).round() as u8;
            (Rgba([255, 255, 255, a]), 2.2)
        };
        stroke_rounded_rect(&mut img, pad, pad, cw, ch, card_r, border_w, border_col);
    }

    // 2. Left Column: Large Crisp 152×152 Square Album Cover (76×76 @ 1×)
    let art_x = 24i32;
    let art_y = 24i32;
    let art_sz = 152u32;
    let art_r = 16.0f32;
    let drawn_cover = params
        .cover_path
        .map(|p| composite_cover_rounded(&mut img, p, art_x, art_y, art_sz, art_r))
        .unwrap_or(false);
    if drawn_cover {
        stroke_rounded_rect(
            &mut img,
            art_x,
            art_y,
            art_sz as i32,
            art_sz as i32,
            art_r,
            2.0,
            Rgba([255, 255, 255, 46]),
        );
    } else {
        fill_rounded_rect(
            &mut img,
            art_x,
            art_y,
            art_sz as i32,
            art_sz as i32,
            art_r,
            Rgba([ar, ag, ab, 56]),
        );
        stroke_rounded_rect(
            &mut img,
            art_x,
            art_y,
            art_sz as i32,
            art_sz as i32,
            art_r,
            2.0,
            Rgba([ar, ag, ab, 118]),
        );
        draw_music_note_glyph(&mut img, 100.0, 100.0, 68.0, Rgba([240, 240, 255, 242]));
    }

    // 3. Full-Width Right Area (x = 200..772 -> 572px wide @ 2×)
    let info_x = 200.0f32;
    let right_edge = 772.0f32;
    let info_w = right_edge - info_x;
    let show_bottom_bar = params.vol_hud_active || params.show_progress;

    // Top-right compact MA Player / Mute pill
    let mut title_right = right_edge;
    let badge_label = if !params.player_name.trim().is_empty() {
        params.player_name.trim()
    } else if params.muted {
        "Muted"
    } else {
        ""
    };
    if !badge_label.is_empty() || params.muted {
        let pill_h = 32i32;
        let pill_y = 22i32;
        let pill_px = 18.5f32;
        let text_w = measure_text_width(badge_label, pill_px);
        let pill_w = (text_w + 46.0).clamp(96.0, 210.0).ceil() as i32;
        let pill_x = (right_edge as i32) - pill_w;
        title_right = (pill_x as f32) - 16.0;

        let pill_bg = if params.muted {
            Rgba([239, 68, 68, 62])
        } else {
            Rgba([255, 255, 255, 28])
        };
        fill_rounded_rect(&mut img, pill_x, pill_y, pill_w, pill_h, pill_h as f32 * 0.5, pill_bg);

        let icon_cy = pill_y as f32 + pill_h as f32 * 0.5;
        if params.muted {
            draw_speaker_glyph(
                &mut img,
                pill_x as f32 + 18.0,
                icon_cy,
                19.0,
                true,
                Rgba([248, 113, 113, 255]),
            );
        } else {
            let dot_col = if is_playing {
                Rgba([ar, ag, ab, 250])
            } else {
                Rgba([194, 199, 217, 205])
            };
            fill_circle(&mut img, pill_x as f32 + 16.0, icon_cy, 5.5, dot_col);
        }

        let pill_fg = if params.muted {
            Rgba([252, 165, 165, 255])
        } else {
            Rgba([235, 237, 250, 245])
        };
        let _ = draw_text_clipped(
            &mut img,
            badge_label,
            pill_x as f32 + 31.0,
            pill_y as f32 + 22.5,
            pill_px,
            (pill_w as f32 - 40.0).max(36.0),
            pill_fg,
        );
    }

    // Larger Bold Song Title
    let display_title = if params.title.trim().is_empty() {
        "Nothing Playing"
    } else {
        params.title.trim()
    };
    let title_baseline = if show_bottom_bar { 54.0 } else { 86.0 };
    let title_px = 37.0f32;
    let title_w = (title_right - info_x).max(160.0);
    if use_shadow {
        let _ = draw_text_clipped(
            &mut img,
            display_title,
            info_x,
            title_baseline + 2.4,
            title_px,
            title_w,
            Rgba([0, 0, 0, 175]),
        );
    }
    let _ = draw_text_clipped(
        &mut img,
        display_title,
        info_x,
        title_baseline,
        title_px,
        title_w,
        Rgba([255, 255, 255, 255]),
    );

    // Larger Artist · Album line spanning the full 572px width
    let artist = params.artist.trim();
    let album = params.album.trim();
    let sub_meta = match (!artist.is_empty(), !album.is_empty()) {
        (true, true) => format!("{artist} · {album}"),
        (true, false) => artist.to_string(),
        (false, true) => album.to_string(),
        (false, false) => String::new(),
    };
    if !sub_meta.is_empty() {
        let sub_baseline = title_baseline + 39.0;
        let sub_px = 26.5f32;
        if use_shadow {
            let _ = draw_text_clipped(
                &mut img,
                &sub_meta,
                info_x,
                sub_baseline + 2.0,
                sub_px,
                info_w,
                Rgba([0, 0, 0, 165]),
            );
        }
        let _ = draw_text_clipped(
            &mut img,
            &sub_meta,
            info_x,
            sub_baseline,
            sub_px,
            info_w,
            Rgba([214, 217, 242, 245]),
        );
    }

    // 4. Centered Lower Band (bar_cy = 145): On-Demand 3s Volume Bar HUD OR Inline Progress Bar
    let bar_cy = 145.0f32;
    if params.vol_hud_active {
        let spk_cx = info_x + 18.0;
        let spk_col = if params.muted {
            Rgba([239, 68, 68, 255])
        } else {
            Rgba([248, 250, 255, 255])
        };
        draw_speaker_glyph(&mut img, spk_cx, bar_cy, 34.0, params.muted, spk_col);

        let vol_txt = if params.muted {
            "MUTE".to_string()
        } else {
            format!("{}%", params.volume.min(100))
        };
        let vol_col = if params.muted {
            Rgba([248, 113, 113, 255])
        } else {
            Rgba([255, 255, 255, 255])
        };
        let pct_px = 27.5f32;
        let pct_baseline = bar_cy + 9.5;
        if use_shadow {
            draw_text_right_aligned(
                &mut img,
                &vol_txt,
                right_edge,
                pct_baseline + 2.0,
                pct_px,
                96.0,
                Rgba([0, 0, 0, 175]),
            );
        }
        draw_text_right_aligned(
            &mut img,
            &vol_txt,
            right_edge,
            pct_baseline,
            pct_px,
            96.0,
            vol_col,
        );

        let bar_x = (info_x + 48.0).round() as i32;
        let bar_end = (right_edge - 98.0).round() as i32;
        let bar_w = (bar_end - bar_x).max(60);
        let bar_h = 14i32;
        let bar_y = (bar_cy - bar_h as f32 * 0.5).round() as i32;
        fill_rounded_rect(&mut img, bar_x, bar_y, bar_w, bar_h, 7.0, Rgba([255, 255, 255, 48]));

        let frac = (params.volume.min(100) as f32) / 100.0;
        let fill_w = (bar_w as f32 * frac).round() as i32;
        let fill_col = if params.muted {
            Rgba([239, 68, 68, 240])
        } else {
            Rgba([ar, ag, ab, 255])
        };
        if fill_w > 0 {
            fill_rounded_rect(&mut img, bar_x, bar_y, fill_w.max(12), bar_h, 7.0, fill_col);
        }
        let knob_x = (bar_x as f32 + bar_w as f32 * frac).clamp(bar_x as f32 + 7.0, bar_end as f32 - 7.0);
        fill_circle(&mut img, knob_x, bar_cy, 10.5, Rgba([255, 255, 255, 255]));
    } else if params.show_progress {
        let has_dur = params.duration_secs.map(|d| d > 0.0).unwrap_or(false);
        let elapsed_str = match params.elapsed_secs {
            Some(e) => format_mm_ss(e),
            None => "0:00".to_string(),
        };
        let dur_str = match params.duration_secs.filter(|&d| d > 0.0) {
            Some(d) => format_mm_ss(d),
            None if is_playing => "LIVE".to_string(),
            None => "--:--".to_string(),
        };

        let ts_px = 21.5f32;
        let ts_baseline = bar_cy + 7.5;
        let ts_col = Rgba([212, 215, 236, 235]);
        let left_w = measure_text_width(&elapsed_str, ts_px).max(46.0);
        let right_w = measure_text_width(&dur_str, ts_px).max(52.0);

        if use_shadow {
            let _ = draw_text_clipped(
                &mut img,
                &elapsed_str,
                info_x,
                ts_baseline + 1.8,
                ts_px,
                92.0,
                Rgba([0, 0, 0, 175]),
            );
            draw_text_right_aligned(
                &mut img,
                &dur_str,
                right_edge,
                ts_baseline + 1.8,
                ts_px,
                96.0,
                Rgba([0, 0, 0, 175]),
            );
        }
        let _ = draw_text_clipped(&mut img, &elapsed_str, info_x, ts_baseline, ts_px, 92.0, ts_col);
        draw_text_right_aligned(&mut img, &dur_str, right_edge, ts_baseline, ts_px, 96.0, ts_col);

        let bar_x = (info_x + left_w + 16.0).round() as i32;
        let bar_end = (right_edge - right_w - 16.0).round() as i32;
        let bar_w = (bar_end - bar_x).max(60);
        let bar_h = 10i32;
        let bar_y = (bar_cy - bar_h as f32 * 0.5).round() as i32;
        fill_rounded_rect(&mut img, bar_x, bar_y, bar_w, bar_h, 5.0, Rgba([255, 255, 255, 48]));

        if has_dur {
            let dur = params.duration_secs.unwrap_or(1.0).max(1.0);
            let el = params.elapsed_secs.unwrap_or(0.0).clamp(0.0, dur);
            let frac = (el / dur) as f32;
            let fill_w = (bar_w as f32 * frac).round() as i32;
            if fill_w > 0 {
                fill_rounded_rect(
                    &mut img,
                    bar_x,
                    bar_y,
                    fill_w.max(10),
                    bar_h,
                    5.0,
                    Rgba([ar, ag, ab, 255]),
                );
            }
            let knob_x = (bar_x as f32 + bar_w as f32 * frac)
                .clamp(bar_x as f32 + 5.0, bar_end as f32 - 5.0);
            fill_circle(&mut img, knob_x, bar_cy, 8.0, Rgba([255, 255, 255, 255]));
        }
    }

    img
}

/// Splits a unified 800×200 stitched image into seamless left (400×200) and right (400×200) halves.
pub fn split_stitched_halves(full: &RgbaImage) -> (RgbaImage, RgbaImage) {
    let left = imageops::crop_imm(full, 0, 0, DIAL_W, DIAL_H).to_image();
    let right = imageops::crop_imm(full, DIAL_W, 0, DIAL_W, DIAL_H).to_image();
    (left, right)
}

/// Encodes an RGBA image directly to in-memory PNG bytes for zero-disk-I/O `set_frame` updates.
pub fn encode_rgba_to_png(img: &RgbaImage) -> Option<Vec<u8>> {
    let mut buf = Cursor::new(Vec::with_capacity(24 * 1024));
    img.write_to(&mut buf, image::ImageFormat::Png).ok()?;
    Some(buf.into_inner())
}

/// Renders a crisp 400x200 (2:1) transparent Stream Deck + Volume / Mute dial card.
pub fn render_volume_dial_image(player_name: &str, volume: u8, muted: bool) -> RgbaImage {
    let mut img = new_transparent_dial();

    let accent = if muted {
        Rgba([239, 68, 68, 255])
    } else {
        Rgba([145, 70, 255, 255])
    };

    // Speaker glyph badge on top-left
    fill_rounded_rect(&mut img, 22, 24, 72, 72, 16.0, Rgba([255, 255, 255, 20]));
    stroke_rounded_rect(&mut img, 22, 24, 72, 72, 16.0, 2.0, Rgba([255, 255, 255, 40]));
    draw_speaker_glyph(
        &mut img,
        58.0,
        60.0,
        42.0,
        muted,
        if muted {
            Rgba([161, 161, 170, 255])
        } else {
            Rgba([236, 236, 239, 255])
        },
    );

    let _ = draw_text_clipped(
        &mut img,
        "MUSIC ASSISTANT",
        110.0,
        46.0,
        16.0,
        175.0,
        Rgba([216, 180, 254, 245]),
    );
    let _ = draw_text_clipped(
        &mut img,
        player_name,
        110.0,
        82.0,
        26.0,
        175.0,
        Rgba([255, 255, 255, 255]),
    );

    let pct_str = if muted {
        "MUTE".to_string()
    } else {
        format!("{volume}%")
    };
    draw_text_right_aligned(
        &mut img,
        &pct_str,
        378.0,
        78.0,
        34.0,
        106.0,
        if muted {
            Rgba([248, 113, 113, 255])
        } else {
            Rgba([255, 255, 255, 255])
        },
    );

    // Wide translucent volume bar at bottom
    let bar_x = 22;
    let bar_y = 128;
    let bar_w = 356;
    let bar_h = 26;
    fill_rounded_rect(&mut img, bar_x, bar_y, bar_w, bar_h, 13.0, Rgba([255, 255, 255, 34]));
    let fill_w = ((bar_w as f32) * (volume.min(100) as f32 / 100.0)).round() as i32;
    if fill_w > 0 {
        fill_rounded_rect(&mut img, bar_x, bar_y, fill_w.max(18), bar_h, 13.0, accent);
    }

    img
}

pub fn render_volume_dial(
    cache_dir: &Path,
    slot: &str,
    player_name: &str,
    volume: u8,
    muted: bool,
) -> Option<PathBuf> {
    let img = render_volume_dial_image(player_name, volume, muted);
    write_png_atomic(cache_dir, &format!("vol_{}", sanitize_slot(slot)), &img)
}

/// Renders a crisp 400x200 (2:1) transparent Stream Deck + Play / Pause dial card.
pub fn render_play_pause_dial_image(
    player_name: &str,
    track_title: &str,
    state: &str,
    volume: u8,
    muted: bool,
) -> RgbaImage {
    let mut img = new_transparent_dial();

    let (badge_txt, badge_bg, ring_col) = match state {
        "playing" => (
            "PLAYING",
            Rgba([34, 197, 94, 230]),
            Rgba([34, 197, 94, 150]),
        ),
        "paused" => (
            "PAUSED",
            Rgba([217, 119, 6, 230]),
            Rgba([217, 119, 6, 150]),
        ),
        _ => (
            "IDLE",
            Rgba([113, 113, 122, 185]),
            Rgba([255, 255, 255, 42]),
        ),
    };

    // Left 148x148 rounded translucent tile with crisp symbolic Play/Pause glyph
    fill_rounded_rect(&mut img, 18, 26, 148, 148, 18.0, Rgba([255, 255, 255, 20]));
    stroke_rounded_rect(&mut img, 18, 26, 148, 148, 18.0, 2.5, ring_col);
    let glyph_col = Rgba([236, 236, 239, 255]);
    match state {
        "playing" => draw_pause_glyph(&mut img, 92.0, 100.0, 62.0, glyph_col),
        "paused" => draw_play_glyph(&mut img, 94.0, 100.0, 64.0, glyph_col),
        _ => draw_play_pause_glyph(&mut img, 92.0, 100.0, 68.0, glyph_col),
    }

    // Right side: status pill + player name + optional track subtitle + live volume bar
    let _ = draw_pill(
        &mut img,
        182,
        26,
        28,
        badge_txt,
        16.0,
        badge_bg,
        Rgba([255, 255, 255, 255]),
    );

    let _ = draw_text_clipped(
        &mut img,
        player_name,
        182.0,
        92.0,
        26.0,
        204.0,
        Rgba([255, 255, 255, 255]),
    );
    let sub = if !track_title.is_empty() {
        track_title
    } else {
        "Press to Play / Pause"
    };
    let _ = draw_text_clipped(
        &mut img,
        sub,
        182.0,
        124.0,
        19.0,
        204.0,
        Rgba([192, 192, 206, 235]),
    );

    // Bottom right volume bar + %
    let bar_x = 182;
    let bar_y = 154;
    let bar_w = 136;
    let bar_h = 14;
    fill_rounded_rect(&mut img, bar_x, bar_y, bar_w, bar_h, 7.0, Rgba([255, 255, 255, 36]));
    let fill_w = ((bar_w as f32) * (volume.min(100) as f32 / 100.0)).round() as i32;
    let bar_col = if muted {
        Rgba([239, 68, 68, 255])
    } else {
        Rgba([145, 70, 255, 255])
    };
    if fill_w > 0 {
        fill_rounded_rect(&mut img, bar_x, bar_y, fill_w.max(10), bar_h, 7.0, bar_col);
    }

    let vol_lbl = if muted {
        "MUTE".to_string()
    } else {
        format!("{volume}%")
    };
    draw_text_right_aligned(
        &mut img,
        &vol_lbl,
        386.0,
        168.0,
        19.0,
        62.0,
        if muted {
            Rgba([248, 113, 113, 255])
        } else {
            Rgba([236, 236, 239, 255])
        },
    );

    img
}

pub fn render_play_pause_dial(
    cache_dir: &Path,
    slot: &str,
    player_name: &str,
    track_title: &str,
    state: &str,
    volume: u8,
    muted: bool,
) -> Option<PathBuf> {
    let img = render_play_pause_dial_image(player_name, track_title, state, volume, muted);
    write_png_atomic(cache_dir, &format!("pp_{}", sanitize_slot(slot)), &img)
}

/// Renders a crisp 400x200 (2:1) transparent Stream Deck + Playlist Browser dial card:
/// left = rounded playlist cover art, right = pill + index counter, 2-line playlist name, large song count.
pub fn render_playlist_dial_image(
    playlist_name: &str,
    track_count: Option<usize>,
    index_1based: usize,
    total_playlists: usize,
    _target_player: &str,
    just_launched: bool,
    cover_path: Option<&Path>,
) -> RgbaImage {
    let mut img = new_transparent_dial();

    // Left 148x148 rounded playlist cover art (or subtle translucent playlist glyph tile)
    let drawn_cover = cover_path
        .map(|p| composite_cover_rounded(&mut img, p, 18, 26, 148, 18.0))
        .unwrap_or(false);
    if !drawn_cover {
        fill_rounded_rect(&mut img, 18, 26, 148, 148, 18.0, Rgba([255, 255, 255, 20]));
        stroke_rounded_rect(&mut img, 18, 26, 148, 148, 18.0, 2.0, Rgba([255, 255, 255, 42]));
        draw_playlist_glyph(&mut img, 92.0, 100.0, 68.0, Rgba([236, 236, 239, 235]));
    }
    if just_launched {
        stroke_rounded_rect(&mut img, 18, 26, 148, 148, 18.0, 3.0, Rgba([34, 197, 94, 240]));
    }

    // Top right: pill + index counter ("3 / 19")
    let (pill_txt, pill_bg) = if just_launched {
        ("PLAYING", Rgba([34, 197, 94, 235]))
    } else {
        ("PLAYLIST", Rgba([145, 70, 255, 220]))
    };
    let _ = draw_pill(
        &mut img,
        182,
        24,
        28,
        pill_txt,
        15.5,
        pill_bg,
        Rgba([255, 255, 255, 255]),
    );

    if total_playlists > 0 {
        let counter = format!("{index_1based} / {total_playlists}");
        draw_text_right_aligned(
            &mut img,
            &counter,
            386.0,
            44.0,
            17.5,
            84.0,
            Rgba([192, 192, 206, 235]),
        );
    }

    // Center right: 2-line wrapped Playlist Name
    let title = if playlist_name.trim().is_empty() {
        "No Playlists"
    } else {
        playlist_name
    };
    let _ = draw_text_wrapped_2lines(
        &mut img,
        title,
        182.0,
        85.0,
        28.5,
        24.0,
        204.0,
        Rgba([255, 255, 255, 255]),
    );

    // Bottom right: large high-legibility song count ("# Songs")
    let songs_str = match track_count {
        Some(1) => "1 Song".to_string(),
        Some(n) => format!("{n} Songs"),
        None if total_playlists == 0 => "Click Refresh".to_string(),
        None => "Loading…".to_string(),
    };
    let _ = draw_text_autofit(
        &mut img,
        &songs_str,
        182.0,
        172.0,
        36.0,
        24.0,
        204.0,
        Rgba([226, 226, 238, 250]),
    );

    img
}

pub fn render_playlist_dial(
    cache_dir: &Path,
    slot: &str,
    playlist_name: &str,
    track_count: Option<usize>,
    index_1based: usize,
    total_playlists: usize,
    target_player: &str,
    just_launched: bool,
    cover_path: Option<&Path>,
) -> Option<PathBuf> {
    let img = render_playlist_dial_image(
        playlist_name,
        track_count,
        index_1based,
        total_playlists,
        target_player,
        just_launched,
        cover_path,
    );
    write_png_atomic(cache_dir, &format!("pl_{}", sanitize_slot(slot)), &img)
}

/// Renders a crisp 400x200 (2:1) transparent Stream Deck + Select Player dial card.
pub fn render_player_selector_dial_image(
    player_name: &str,
    state: &str,
    volume: u8,
    muted: bool,
    is_active_selection: bool,
    index_1based: usize,
    total_players: usize,
) -> RgbaImage {
    let mut img = new_transparent_dial();

    let (border_col, pill_txt, pill_bg) = if is_active_selection {
        (
            Rgba([145, 70, 255, 235]),
            "ACTIVE",
            Rgba([34, 197, 94, 230]),
        )
    } else {
        (
            Rgba([255, 255, 255, 42]),
            "SELECT",
            Rgba([113, 113, 122, 205]),
        )
    };

    // Left 148x148 rounded translucent speaker badge + live playback status dot
    fill_rounded_rect(&mut img, 18, 26, 148, 148, 18.0, Rgba([255, 255, 255, 20]));
    stroke_rounded_rect(&mut img, 18, 26, 148, 148, 18.0, 3.0, border_col);
    draw_speaker_glyph(
        &mut img,
        92.0,
        100.0,
        66.0,
        muted,
        if is_active_selection {
            Rgba([255, 255, 255, 255])
        } else {
            Rgba([212, 212, 220, 235])
        },
    );

    let dot_col = match state {
        "playing" => Rgba([34, 197, 94, 255]),
        "paused" => Rgba([245, 158, 11, 255]),
        _ => Rgba([113, 113, 122, 220]),
    };
    fill_circle(&mut img, 148.0, 44.0, 7.5, dot_col);

    // Top right: ACTIVE/PLAYER pill + counter ("2 / 5")
    let _ = draw_pill(
        &mut img,
        182,
        24,
        28,
        pill_txt,
        15.5,
        pill_bg,
        Rgba([255, 255, 255, 255]),
    );
    if total_players > 0 {
        let counter = format!("{index_1based} / {total_players}");
        draw_text_right_aligned(
            &mut img,
            &counter,
            386.0,
            44.0,
            17.5,
            84.0,
            Rgba([192, 192, 206, 235]),
        );
    }

    // Center right: 2-line wrapped Player Name
    let display_name = if player_name.trim().is_empty() {
        "No Players Found"
    } else {
        player_name
    };
    let _ = draw_text_wrapped_2lines(
        &mut img,
        display_name,
        182.0,
        85.0,
        28.5,
        24.5,
        204.0,
        Rgba([255, 255, 255, 255]),
    );

    // Bottom right: large high-legibility status / press prompt + volume
    let vol_s = if muted {
        "Muted".to_string()
    } else {
        format!("{volume}%")
    };
    let state_lbl = match state {
        "playing" => "Playing",
        "paused" => "Paused",
        _ => "Idle",
    };
    let footer = if total_players == 0 {
        "Check Server".to_string()
    } else if is_active_selection {
        format!("{state_lbl} · {vol_s}")
    } else {
        format!("Press · {vol_s}")
    };
    let _ = draw_text_autofit(
        &mut img,
        &footer,
        182.0,
        172.0,
        32.0,
        23.0,
        204.0,
        if is_active_selection {
            Rgba([134, 239, 172, 250])
        } else {
            Rgba([226, 226, 238, 250])
        },
    );

    img
}

pub fn render_player_selector_dial(
    cache_dir: &Path,
    slot: &str,
    player_name: &str,
    state: &str,
    volume: u8,
    muted: bool,
    is_active_selection: bool,
    index_1based: usize,
    total_players: usize,
) -> Option<PathBuf> {
    let img = render_player_selector_dial_image(
        player_name,
        state,
        volume,
        muted,
        is_active_selection,
        index_1based,
        total_players,
    );
    write_png_atomic(cache_dir, &format!("ps_{}", sanitize_slot(slot)), &img)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_five_dial_cards_are_400x200_and_preserve_transparent_corners() {
        let cards = [
            render_now_playing_dial_image(
                "Office",
                "Bohemian Rhapsody",
                "Queen",
                "playing",
                72,
                false,
                None,
            ),
            render_volume_dial_image("Office", 65, false),
            render_play_pause_dial_image("Office", "Bohemian Rhapsody", "playing", 72, false),
            render_playlist_dial_image(
                "All 90s Hits & Classics",
                Some(42),
                3,
                19,
                "Office",
                false,
                None,
            ),
            render_player_selector_dial_image("Living Room", "playing", 60, false, true, 2, 5),
        ];

        for (idx, img) in cards.iter().enumerate() {
            assert_eq!(
                (img.width(), img.height()),
                (400, 200),
                "dial card #{idx} must be 400x200 (2:1 HiDPI)"
            );
            // Outer corners must remain fully transparent so Card Color & wallpaper shine through
            assert_eq!(img.get_pixel(0, 0)[3], 0, "card #{idx} top-left must be transparent");
            assert_eq!(img.get_pixel(399, 0)[3], 0, "card #{idx} top-right must be transparent");
            assert_eq!(img.get_pixel(0, 199)[3], 0, "card #{idx} bottom-left must be transparent");
            assert_eq!(img.get_pixel(399, 199)[3], 0, "card #{idx} bottom-right must be transparent");
            // Must actually draw visible foreground content
            assert!(
                img.pixels().any(|p| p[3] > 200),
                "card #{idx} must contain visible foreground content"
            );
        }
    }

    #[test]
    fn japanese_cjk_fallback_resolves_non_tofu_glyphs() {
        let fonts = load_system_fonts();
        assert!(!fonts.is_empty(), "at least one system font must load");
        let has_cjk_font = fonts.iter().any(|f| f.glyph_id('ダ').0 != 0);
        if has_cjk_font {
            for ch in ['ダ', 'ン', '・', 'メ', 'イ', 'ソ'] {
                let (_, font, gid) = resolve_glyph(fonts, ch);
                assert_ne!(gid.0, 0, "character '{ch}' should resolve via CJK fallback font");
                assert!(
                    font.outline_glyph(gid.with_scale(PxScale::from(24.0))).is_some(),
                    "character '{ch}' must have a renderable vector outline"
                );
            }
        }
        let img = render_playlist_dial_image(
            "Dan Mason ダン・メイソン Radio",
            Some(46),
            5,
            19,
            "Office",
            false,
            None,
        );
        assert_eq!((img.width(), img.height()), (400, 200));
        assert_eq!(img.get_pixel(0, 0)[3], 0);
    }

    #[test]
    fn stitched_now_playing_is_800x200_splits_cleanly_and_supports_transparency_and_hud() {
        let base = StitchedNowPlayingParams {
            player_name: "Living Room",
            title: "Livin' Loose",
            artist: "George Clanton",
            album: "Slide",
            state: "playing",
            volume: 74,
            muted: false,
            elapsed_secs: Some(102.0),
            duration_secs: Some(243.0),
            cover_path: None,
            album_backdrop: false,
            bg_opacity: 100,
            show_progress: true,
            accent_color: "#9146ff",
            vol_hud_active: false,
        };
        let full = render_stitched_now_playing_image(&base);
        assert_eq!((full.width(), full.height()), (800, 200));
        assert_eq!(full.get_pixel(0, 0)[3], 0);
        assert_eq!(full.get_pixel(799, 199)[3], 0);

        let (left, right) = split_stitched_halves(&full);
        assert_eq!((left.width(), left.height()), (400, 200));
        assert_eq!((right.width(), right.height()), (400, 200));
        assert!(encode_rgba_to_png(&left).map(|b| !b.is_empty()).unwrap_or(false));
        assert!(encode_rgba_to_png(&right).map(|b| !b.is_empty()).unwrap_or(false));

        // 0% opacity keeps interior background pixels transparent so wallpaper shines through
        let mut transparent = base.clone();
        transparent.bg_opacity = 0;
        let t_img = render_stitched_now_playing_image(&transparent);
        assert_eq!(t_img.get_pixel(400, 190)[3], 0);

        // Volume HUD mode renders distinctly from progress bar mode
        let mut hud = base.clone();
        hud.vol_hud_active = true;
        let hud_img = render_stitched_now_playing_image(&hud);
        assert_ne!(full.as_raw(), hud_img.as_raw());
    }
}
