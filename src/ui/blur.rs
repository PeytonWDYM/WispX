//! Cached, transparent glyph masks for Gaussian blur effects in Slint's software renderer.
//!
//! Email masks are drawn from random decoy letters, never the secret itself, so no amount
//! of deblurring or font-matching a screenshot can recover the email. History row masks blur
//! only the currently hovered row on demand so hovering reveals a centered Copy button.
use std::{
    collections::HashMap,
    hash::{BuildHasher, RandomState},
    sync::{Arc, Mutex, OnceLock},
};

use ab_glyph::{Font, FontVec, PxScale, ScaleFont, VariableFont, point};
use fontique::{
    Attributes, Collection, CollectionOptions, FontStyle, FontWeight, FontWidth, GenericFamily,
    QueryFamily, QueryStatus, SourceCache,
};
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

const LEVELS: usize = 5;
// Even the lightest frame is too soft to read; the crisp native text takes over below it.
const MIN_SIGMA: f32 = 1.5;
const MAX_SIGMA: f32 = 4.5;
const ROW_SIGMA: f32 = 3.0;

pub struct Frames {
    pub images: Vec<Image>,
    pub pad: f32,
}

type FontCache = Mutex<HashMap<(String, u16), Arc<FontVec>>>;

struct AlphaCanvas {
    alpha: Vec<f32>,
    width: usize,
    height: usize,
}

impl AlphaCanvas {
    fn new(width: usize, height: usize) -> Self {
        Self {
            alpha: vec![0.0; width * height],
            width,
            height,
        }
    }

    fn draw_run(
        &mut self,
        font: &ab_glyph::PxScaleFont<&FontVec>,
        glyph_scale: PxScale,
        text: &str,
        start_x: f32,
        baseline: f32,
    ) {
        let mut caret = start_x;
        let mut previous = None;
        for ch in text.chars() {
            let id = font.glyph_id(ch);
            if let Some(prev) = previous {
                caret += font.kern(prev, id);
            }
            let glyph = id.with_scale_and_position(glyph_scale, point(caret, baseline));
            caret += font.h_advance(id);
            previous = Some(id);
            let Some(outline) = font.outline_glyph(glyph) else {
                continue;
            };
            let bounds = outline.px_bounds();
            outline.draw(|x, y, coverage| {
                let x = bounds.min.x as i32 + x as i32;
                let y = bounds.min.y as i32 + y as i32;
                if x >= 0 && y >= 0 && x < self.width as i32 && y < self.height as i32 {
                    let pixel = &mut self.alpha[y as usize * self.width + x as usize];
                    *pixel += coverage * (1.0 - *pixel);
                }
            });
        }
    }
}

/// Uses the window's family before the platform's UI and sans-serif fallbacks, cached by weight.
fn load_font(family: &str, weight: u16) -> Option<Arc<FontVec>> {
    static CACHE: OnceLock<FontCache> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let key = (family.to_owned(), weight);
    if let Some(cached) = cache.lock().expect("font cache").get(&key) {
        return Some(cached.clone());
    }
    let mut collection = Collection::new(CollectionOptions {
        shared: false,
        system_fonts: true,
    });
    let mut source_cache = SourceCache::default();
    let mut query = collection.query(&mut source_cache);
    query.set_families([
        QueryFamily::Named(family),
        QueryFamily::Generic(GenericFamily::SystemUi),
        QueryFamily::Generic(GenericFamily::SansSerif),
    ]);
    query.set_attributes(Attributes::new(
        FontWidth::NORMAL,
        FontStyle::Normal,
        if weight >= 600 {
            FontWeight::SEMI_BOLD
        } else {
            FontWeight::NORMAL
        },
    ));
    let mut found = None;
    query.matches_with(|font| {
        match FontVec::try_from_vec_and_index(font.blob.data().to_vec(), font.index) {
            Ok(mut font) => {
                // Selecting a variable font's face does not set its axis in ab_glyph.
                font.set_variation(b"wght", f32::from(weight));
                found = Some(Arc::new(font));
                QueryStatus::Stop
            }
            Err(_) => QueryStatus::Continue,
        }
    });
    if let Some(font) = &found {
        cache.lock().expect("font cache").insert(key, font.clone());
    }
    found
}

/// Random lowercase letters, one per character of the secret.
fn decoy(secret: &str) -> String {
    let seed = RandomState::new();
    (0..secret.chars().count())
        .map(|i| char::from(b'a' + (seed.hash_one(i) % 26) as u8))
        .collect()
}

fn measure_run(font: &ab_glyph::PxScaleFont<&FontVec>, text: &str) -> f32 {
    let mut width = 0.0;
    let mut previous = None;
    for ch in text.chars() {
        let id = font.glyph_id(ch);
        if let Some(prev) = previous {
            width += font.kern(prev, id);
        }
        width += font.h_advance(id);
        previous = Some(id);
    }
    width
}

fn wrap_lines(font: &ab_glyph::PxScaleFont<&FontVec>, text: &str, max_width: f32) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        let candidate = if current.is_empty() {
            word.to_owned()
        } else {
            format!("{current} {word}")
        };
        if measure_run(font, &candidate) <= max_width || current.is_empty() {
            current = candidate;
        } else {
            lines.push(current);
            current = word.to_owned();
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

/// Rasterizes a decoy of `secret` once at device resolution; every level shares the same
/// origin and padding.
pub fn text(secret: &str, family: &str, font_size: f32, scale: f32) -> Option<Frames> {
    if secret.is_empty() {
        return None;
    }
    let text = decoy(secret);
    let font = load_font(family, 600)?;
    // Slint sizes an em; ab_glyph sizes ascent minus descent instead.
    let pixels = font_size * scale;
    let em_scale = font.height_unscaled() / font.units_per_em()?;
    // Slint shapes at fractional sizes but its software glyph cache uses integer pixel sizes.
    let glyph_scale = PxScale::from(pixels.floor() * em_scale);
    let font = font.as_ref().as_scaled(PxScale::from(pixels * em_scale));
    let pad = (3.0 * MAX_SIGMA * scale).ceil();
    // The software renderer snaps each glyph run's baseline to a device pixel.
    let baseline = pad + font.ascent().round();
    let advance = measure_run(&font, &text);
    let width = (pad + advance + pad).ceil() as usize;
    let height = (font.height() + pad * 2.0).ceil() as usize;
    let mut canvas = AlphaCanvas::new(width, height);
    canvas.draw_run(&font, glyph_scale, &text, pad, baseline);
    let images = (0..=LEVELS)
        .map(|level| {
            let mut mask = canvas.alpha.clone();
            let sigma = MIN_SIGMA + (MAX_SIGMA - MIN_SIGMA) * level as f32 / LEVELS as f32;
            gaussian(&mut mask, width, sigma * scale);
            let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(width as u32, height as u32);
            for (pixel, alpha) in buffer.make_mut_slice().iter_mut().zip(mask) {
                *pixel = Rgba8Pixel::new(255, 255, 255, (alpha * 255.0).round() as u8);
            }
            Image::from_rgba8(buffer)
        })
        .collect();
    Some(Frames {
        images,
        pad: pad / scale,
    })
}

/// Rasterizes and blurs one hovered History row (wrapped text + right-aligned timestamp)
/// into a single colorizable mask sized to the row's exact logical bounds.
pub fn row(
    text: &str,
    time: &str,
    logical_width: f32,
    logical_height: f32,
    family: &str,
    font_size: f32,
    scale: f32,
) -> Option<Image> {
    if logical_width < 40.0 || logical_height < 16.0 || scale <= 0.0 {
        return None;
    }
    let width = (logical_width * scale).ceil().min(2400.0) as usize;
    let height = (logical_height * scale).ceil().min(800.0) as usize;
    let font_vec = load_font(family, 400)?;
    let em_scale = font_vec.height_unscaled() / font_vec.units_per_em()?;

    let body_px = font_size * scale;
    let body_glyph = PxScale::from(body_px.floor() * em_scale);
    let body_font = font_vec
        .as_ref()
        .as_scaled(PxScale::from(body_px * em_scale));

    let time_px = 12.0 * scale;
    let time_glyph = PxScale::from(time_px.floor() * em_scale);
    let time_font = font_vec
        .as_ref()
        .as_scaled(PxScale::from(time_px * em_scale));

    let pad_x = 14.0 * scale;
    let pad_y = 12.0 * scale;
    let gap = 12.0 * scale;
    let time_width = measure_run(&time_font, time).max(58.0 * scale);
    let text_max_width = (width as f32 - pad_x * 2.0 - gap - time_width).max(40.0 * scale);

    let mut canvas = AlphaCanvas::new(width, height);
    let line_step = (body_font.height() + body_font.line_gap()).max(body_px * 1.25);
    let mut baseline = pad_y + body_font.ascent().round();
    for line in wrap_lines(&body_font, text, text_max_width) {
        if baseline - body_font.ascent() > height as f32 {
            break;
        }
        canvas.draw_run(&body_font, body_glyph, &line, pad_x, baseline);
        baseline += line_step;
    }
    if !time.is_empty() {
        let actual_time_w = measure_run(&time_font, time);
        let time_x = (width as f32 - pad_x - actual_time_w).max(pad_x);
        let time_baseline = pad_y + time_font.ascent().round() + scale;
        canvas.draw_run(&time_font, time_glyph, time, time_x, time_baseline);
    }

    gaussian(&mut canvas.alpha, width, ROW_SIGMA * scale);
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(width as u32, height as u32);
    for (pixel, a) in buffer.make_mut_slice().iter_mut().zip(canvas.alpha) {
        *pixel = Rgba8Pixel::new(255, 255, 255, (a * 255.0).round() as u8);
    }
    Some(Image::from_rgba8(buffer))
}

/// Three separable box filters approximate a Gaussian with the requested variance.
fn gaussian(alpha: &mut [f32], width: usize, sigma: f32) {
    let ideal = (4.0 * sigma * sigma + 1.0).sqrt();
    let lower = (ideal.floor() as usize - 1) / 2 * 2 + 1;
    let lower_f = lower as f32;
    let count = ((12.0 * sigma * sigma - 3.0 * lower_f * lower_f - 12.0 * lower_f - 9.0)
        / (-4.0 * lower_f - 4.0))
        .round() as usize;
    let mut scratch = vec![0.0; alpha.len()];
    for pass in 0..3 {
        let radius = if pass < count {
            lower / 2
        } else {
            lower / 2 + 1
        };
        box_pass(alpha, &mut scratch, width, radius, false);
        box_pass(&scratch, alpha, width, radius, true);
    }
}

/// Sliding sums keep each pass linear; samples outside the mask are transparent.
fn box_pass(input: &[f32], output: &mut [f32], width: usize, radius: usize, vertical: bool) {
    let height = input.len() / width;
    let (lines, length, stride, line_stride) = if vertical {
        (width, height, width, 1)
    } else {
        (height, width, 1, width)
    };
    let divisor = (radius * 2 + 1) as f32;
    for line in 0..lines {
        let start = line * line_stride;
        let mut sum: f32 = (0..=radius.min(length - 1))
            .map(|i| input[start + i * stride])
            .sum();
        for i in 0..length {
            output[start + i * stride] = sum / divisor;
            if i >= radius {
                sum -= input[start + (i - radius) * stride];
            }
            if i + radius + 1 < length {
                sum += input[start + (i + radius + 1) * stride];
            }
        }
    }
}
