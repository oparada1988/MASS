use ab_glyph::{Font, FontRef, PxScale, ScaleFont};
use image::{imageops, Rgba, RgbaImage};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

static SYSTEM_FONT_BYTES: OnceLock<Option<Vec<u8>>> = OnceLock::new();

fn load_system_font() -> Option<FontRef<'static>> {
    let bytes = SYSTEM_FONT_BYTES.get_or_init(|| {
        let candidates = [
            "/usr/share/fonts/adwaita-sans-fonts/AdwaitaSans-Regular.ttf",
            "/usr/share/fonts/google-noto/NotoSans-Bold.ttf",
            "/usr/share/fonts/noto/NotoSans-Bold.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
            "/usr/share/fonts/dejavu-sans-fonts/DejaVuSans-Bold.ttf",
            "/usr/share/fonts/TTF/DejaVuSans-Bold.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
            "/usr/share/fonts/liberation-sans-fonts/LiberationSans-Bold.ttf",
            "/usr/share/fonts/cantarell/Cantarell-Bold.otf",
            "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        ];
        for c in candidates {
            if let Ok(data) = std::fs::read(c) {
                if FontRef::try_from_slice(&data).is_ok() {
                    return Some(data);
                }
            }
        }
        None
    });
    bytes.as_deref().and_then(|b| FontRef::try_from_slice(b).ok())
}

fn blend_pixel(img: &mut RgbaImage, x: i32, y: i32, color: Rgba<u8>, alpha: f32) {
    if x < 0 || y < 0 || x >= img.width() as i32 || y >= img.height() as i32 {
        return;
    }
    let a = (alpha * (color[3] as f32 / 255.0)).clamp(0.0, 1.0);
    if a <= 0.001 {
        return;
    }
    let dst = img.get_pixel(x as u32, y as u32);
    let inv = 1.0 - a;
    let r = (color[0] as f32 * a + dst[0] as f32 * inv).round() as u8;
    let g = (color[1] as f32 * a + dst[1] as f32 * inv).round() as u8;
    let b = (color[2] as f32 * a + dst[2] as f32 * inv).round() as u8;
    img.put_pixel(x as u32, y as u32, Rgba([r, g, b, 255]));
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
            if dist <= r {
                let cov = (r - dist + 0.5).clamp(0.0, 1.0);
                blend_pixel(img, x0 + dx, y0 + dy, color, cov);
            }
        }
    }
}

fn draw_text_clipped(
    img: &mut RgbaImage,
    text: &str,
    x: f32,
    y_baseline: f32,
    px_size: f32,
    max_width: f32,
    color: Rgba<u8>,
) {
    let Some(font) = load_system_font() else {
        return;
    };
    let scale = PxScale::from(px_size);
    let scaled = font.as_scaled(scale);

    // Truncate with ellipsis if text exceeds max_width
    let ellipsis = "…";
    let mut rendered = String::new();
    let mut width = 0.0f32;
    let ell_w = scaled.h_advance(font.glyph_id('…'));

    let chars: Vec<char> = text.chars().collect();
    for (i, &ch) in chars.iter().enumerate() {
        let adv = scaled.h_advance(font.glyph_id(ch));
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
    let mut prev_id = None;
    for ch in rendered.chars() {
        let gid = font.glyph_id(ch);
        if let Some(prev) = prev_id {
            caret_x += scaled.kern(prev, gid);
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
        prev_id = Some(gid);
    }
}

fn draw_midnight_bg(w: u32, h: u32) -> RgbaImage {
    let mut img = RgbaImage::new(w, h);
    for y in 0..h {
        let ty = y as f32 / (h.max(1) as f32);
        for x in 0..w {
            let tx = x as f32 / (w.max(1) as f32);
            let r = (24.0 + (1.0 - tx) * 14.0 * (1.0 - ty)).round() as u8;
            let g = (22.0 + (1.0 - ty) * 6.0).round() as u8;
            let b = (36.0 + (1.0 - tx) * 24.0 * (1.0 - ty)).round() as u8;
            img.put_pixel(x, y, Rgba([r, g, b, 255]));
        }
    }
    img
}

fn composite_cover_rounded(img: &mut RgbaImage, cover_path: &Path, x0: i32, y0: i32, size: u32, radius: f32) -> bool {
    let Ok(src) = image::open(cover_path) else {
        return false;
    };
    let resized = src.resize_to_fill(size, size, imageops::FilterType::Triangle).to_rgba8();
    let s = size as f32;
    let r = radius.min(s / 2.0);
    for dy in 0..size {
        for dx in 0..size {
            let fx = dx as f32 + 0.5;
            let fy = dy as f32 + 0.5;
            let cx = if fx < r { r - fx } else if fx > s - r { fx - (s - r) } else { 0.0 };
            let cy = if fy < r { r - fy } else if fy > s - r { fy - (s - r) } else { 0.0 };
            let dist = (cx * cx + cy * cy).sqrt();
            if dist <= r {
                let cov = (r - dist + 0.5).clamp(0.0, 1.0);
                let px = *resized.get_pixel(dx, dy);
                blend_pixel(img, x0 + dx as i32, y0 + dy as i32, px, cov);
            }
        }
    }
    true
}

fn sanitize_slot(slot: &str) -> String {
    slot.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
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

/// Renders a crisp 200x100 Stream Deck + Now Playing & Volume dial card.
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
    let mut img = draw_midnight_bg(200, 100);

    // Subtle top Midnight purple accent line
    fill_rounded_rect(&mut img, 0, 0, 200, 3, 0.0, Rgba([145, 70, 255, 220]));

    // Left 72x72 album cover frame
    let drawn_cover = cover_path
        .map(|p| composite_cover_rounded(&mut img, p, 10, 14, 72, 10.0))
        .unwrap_or(false);
    if !drawn_cover {
        fill_rounded_rect(&mut img, 10, 14, 72, 72, 10.0, Rgba([38, 34, 62, 255]));
        draw_text_clipped(&mut img, "MASS", 22.0, 56.0, 18.0, 52.0, Rgba([216, 180, 254, 255]));
    }

    // Status pill & player name
    let (badge_txt, badge_bg) = match state {
        "playing" => ("PLAYING", Rgba([34, 197, 94, 220])),
        "paused" => ("PAUSED", Rgba([217, 119, 6, 220])),
        _ => ("IDLE", Rgba([82, 82, 98, 220])),
    };
    fill_rounded_rect(&mut img, 90, 13, 46, 14, 4.0, badge_bg);
    draw_text_clipped(&mut img, badge_txt, 94.0, 23.0, 9.5, 42.0, Rgba([255, 255, 255, 255]));

    draw_text_clipped(
        &mut img,
        player_name,
        140.0,
        23.5,
        10.0,
        54.0,
        Rgba([161, 161, 178, 255]),
    );

    // Track Title & Artist
    let display_title = if title.is_empty() { "Nothing Playing" } else { title };
    let display_artist = if artist.is_empty() { player_name } else { artist };
    draw_text_clipped(&mut img, display_title, 90.0, 46.0, 14.5, 102.0, Rgba([255, 255, 255, 255]));
    draw_text_clipped(&mut img, display_artist, 90.0, 63.0, 11.5, 102.0, Rgba([186, 186, 206, 255]));

    // Volume Bar at bottom right
    let bar_x = 90;
    let bar_y = 78;
    let bar_w = 74;
    let bar_h = 8;
    fill_rounded_rect(&mut img, bar_x, bar_y, bar_w, bar_h, 4.0, Rgba([44, 44, 60, 255]));
    let fill_w = ((bar_w as f32) * (volume.min(100) as f32 / 100.0)).round() as i32;
    let bar_col = if muted {
        Rgba([239, 68, 68, 255])
    } else {
        Rgba([145, 70, 255, 255])
    };
    if fill_w > 0 {
        fill_rounded_rect(&mut img, bar_x, bar_y, fill_w.max(4), bar_h, 4.0, bar_col);
    }

    let vol_lbl = if muted {
        "MUTE".to_string()
    } else {
        format!("{volume}%")
    };
    draw_text_clipped(
        &mut img,
        &vol_lbl,
        168.0,
        86.0,
        10.5,
        30.0,
        if muted {
            Rgba([248, 113, 113, 255])
        } else {
            Rgba([228, 228, 231, 255])
        },
    );

    write_png_atomic(cache_dir, &format!("np_{}", sanitize_slot(slot)), &img)
}

/// Renders a crisp 200x100 Stream Deck + Volume / Mute dial card.
pub fn render_volume_dial(
    cache_dir: &Path,
    slot: &str,
    player_name: &str,
    volume: u8,
    muted: bool,
) -> Option<PathBuf> {
    let mut img = draw_midnight_bg(200, 100);
    let accent = if muted {
        Rgba([239, 68, 68, 230])
    } else {
        Rgba([145, 70, 255, 230])
    };
    fill_rounded_rect(&mut img, 0, 0, 200, 3, 0.0, accent);

    draw_text_clipped(
        &mut img,
        "MUSIC ASSISTANT",
        14.0,
        22.0,
        9.5,
        172.0,
        Rgba([216, 180, 254, 255]),
    );
    draw_text_clipped(
        &mut img,
        player_name,
        14.0,
        42.0,
        14.0,
        118.0,
        Rgba([244, 244, 245, 255]),
    );

    let pct_str = if muted {
        "MUTED".to_string()
    } else {
        format!("{volume}%")
    };
    draw_text_clipped(
        &mut img,
        &pct_str,
        134.0,
        45.0,
        18.0,
        60.0,
        if muted {
            Rgba([248, 113, 113, 255])
        } else {
            Rgba([255, 255, 255, 255])
        },
    );

    let bar_x = 14;
    let bar_y = 66;
    let bar_w = 172;
    let bar_h = 14;
    fill_rounded_rect(&mut img, bar_x, bar_y, bar_w, bar_h, 7.0, Rgba([38, 38, 52, 255]));
    let fill_w = ((bar_w as f32) * (volume.min(100) as f32 / 100.0)).round() as i32;
    if fill_w > 0 {
        fill_rounded_rect(&mut img, bar_x, bar_y, fill_w.max(8), bar_h, 7.0, accent);
    }

    write_png_atomic(cache_dir, &format!("vol_{}", sanitize_slot(slot)), &img)
}
