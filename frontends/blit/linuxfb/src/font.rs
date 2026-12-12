use std::borrow::Cow;
use std::fs;
use std::hash::Hash;
use std::hash::Hasher;
use std::ops::Range;
use std::path::Path;

use blit::Fit;
use blit::LogicalPoint;
use blit::LogicalRect;
use blit::LogicalSize;
use blit::PhysicalPoint;
use blit::Scratch;
use blit::ScratchBuffer;
use blit_gui::text::GlyphFormat;
use blit_gui::text::GlyphImage;
use blit_gui::text::GlyphKey;
use blit_gui::text::GlyphMetrics;
use blit_gui::text::HorizontalAlign;
use blit_gui::text::LineHeight;
use blit_gui::text::PositionedGlyph;
use blit_gui::text::Span;
use blit_gui::text::TextOptions;
use blit_gui::text::TextOverflow;
use blit_gui::text::TextRequest;
use blit_gui::text::TextRun;
use blit_gui::text::TextStyle;
use blit_gui::text::TextSystem;
use blit_gui::text::TextWrap;
use blit_gui::text::VerticalAlign;
use blit_util::cache::DeferredCache;
use blit_util::cache::Equivalent;
use blit_util::cache::Scale;

use crate::Error;

const RUN_CACHE_BYTES: usize = 256 * 1024;

pub struct FontdueText {
    regular: fontdue::Font,
    bold: fontdue::Font,
    runs: DeferredCache<StoredRun, (), RunScale>,
}

impl FontdueText {
    /// Loads the regular and bold faces from font files.
    pub fn open(regular: &Path, bold: &Path) -> Result<Self, Error> {
        Ok(Self {
            regular: load_face(regular)?,
            bold: load_face(bold)?,
            runs: DeferredCache::new(RunScale, RUN_CACHE_BYTES),
        })
    }
}

/// The copy reuses the parsed faces and starts with an empty run cache.
impl Clone for FontdueText {
    fn clone(&self) -> Self {
        Self {
            regular: self.regular.clone(),
            bold: self.bold.clone(),
            runs: DeferredCache::new(RunScale, RUN_CACHE_BYTES),
        }
    }
}

fn load_face(path: &Path) -> Result<fontdue::Font, Error> {
    let bytes = fs::read(path).map_err(|source| Error::io(path, "read font", source))?;
    fontdue::Font::from_bytes(bytes, fontdue::FontSettings::default())
        .map_err(|problem| Error::device(path, format!("not a font: {problem}")))
}

impl TextSystem for FontdueText {
    fn rich_text(&mut self, text: &str, _: &[Span<'_>], style: TextStyle) -> TextRun {
        let query = RunKey {
            text,
            size: style.size,
            bold: style.weight >= 600,
            line_height: style.line_height,
        };
        let (_, index) = self.runs.get_or_insert(query, |query| {
            (
                StoredRun {
                    text: query.text.to_owned(),
                    size: query.size,
                    bold: query.bold,
                    line_height: query.line_height,
                },
                (),
            )
        });
        TextRun(self.runs.handle(index))
    }

    fn measure(
        &mut self,
        text: TextRun,
        max_width: Option<f32>,
        options: TextOptions,
    ) -> Fit<LogicalSize> {
        let Some(index) = self.runs.index(text.0) else {
            return Fit::exact(LogicalSize::new(0.0, 0.0));
        };
        self.runs.touch_index(index);
        let run = self.runs.get_key_index(index);
        let face = self.face(run.bold);
        let (_, line_h) = Self::line_metrics(face, run.size, run.line_height);
        let lines = Self::layout_lines(face, run, max_width, options);
        let width = lines.iter().map(|l| l.width).fold(0.0f32, f32::max);
        let height = (lines.len().max(1) as f32) * line_h;
        let size = LogicalSize::new(width.ceil(), height.ceil());
        let ellipsis_shrink = options.overflow == TextOverflow::Ellipsis
            && (options.wrap == TextWrap::None || options.max_lines == Some(1));
        let min_width = if ellipsis_shrink {
            0.0
        } else {
            match options.wrap {
                TextWrap::None => size.width,
                TextWrap::Word => run
                    .text
                    .split_whitespace()
                    .map(|word| Self::measure_str(face, word, run.size))
                    .fold(0.0f32, f32::max)
                    .ceil()
                    .min(size.width),
                TextWrap::Character => run
                    .text
                    .chars()
                    .map(|ch| face.metrics(ch, run.size).advance_width)
                    .fold(0.0f32, f32::max)
                    .ceil()
                    .min(size.width),
            }
        };
        Fit::new(LogicalSize::new(min_width, size.height), size)
    }

    fn offset_at_position(&mut self, _: LogicalRect, _: &TextRequest, _: LogicalPoint) -> usize {
        0
    }

    fn caret_rect(&mut self, area: LogicalRect, _: &TextRequest, _: usize, _: bool) -> LogicalRect {
        LogicalRect::new(area.x, area.y, 0.0, area.height)
    }

    fn range_rects<'a>(
        &mut self,
        _: LogicalRect,
        _: &TextRequest,
        _: Range<usize>,
        scratch: &'a ScratchBuffer,
    ) -> Scratch<'a, LogicalRect> {
        scratch.alloc(0)
    }

    fn resolve<'a>(
        &mut self,
        area: LogicalRect,
        request: &TextRequest,
        scale: f32,
        scratch: &'a ScratchBuffer,
    ) -> Scratch<'a, PositionedGlyph> {
        let Self {
            regular,
            bold: bold_face,
            runs,
        } = self;
        let Some(index) = runs.index(request.text.0) else {
            return scratch.alloc(0);
        };
        runs.touch_index(index);
        let run = runs.get_key_index(index);
        let face = if run.bold { bold_face } else { regular };
        let font_id = u64::from(run.bold);
        let size = run.size;
        let (ascent, line_h) = Self::line_metrics(face, size, run.line_height);
        let max_width = (area.width > 0.0).then_some(area.width);
        let lines = Self::layout_lines(face, run, max_width, request.options);
        let total_h = lines.len() as f32 * line_h;
        let y_start = match request.options.vertical_align {
            VerticalAlign::Top => area.y,
            VerticalAlign::Center => area.y + ((area.height - total_h) * 0.5).max(0.0),
            VerticalAlign::Bottom => area.y + (area.height - total_h).max(0.0),
        } + request.offset.y;

        let px_size = (size * scale).max(1.0);
        let size_key = (px_size * 64.0).round() as u32;
        let mut out = scratch.alloc(run.text.len() + 4);

        for (line_idx, line) in lines.iter().enumerate() {
            let x_start = match request.options.horizontal_align {
                HorizontalAlign::Left => area.x,
                HorizontalAlign::Center => area.x + ((area.width - line.width) * 0.5).max(0.0),
                HorizontalAlign::Right => area.x + (area.width - line.width).max(0.0),
            } + request.offset.x;
            let baseline = (y_start + line_idx as f32 * line_h + ascent) * scale;
            let mut pen_x = x_start * scale;
            let mut prev = None;

            for ch in line.text.chars().chain(line.ellipsis.chars()) {
                if let Some(p) = prev
                    && let Some(kern) = face.horizontal_kern(p, ch, px_size)
                {
                    pen_x += kern;
                }
                let glyph_id = face.lookup_glyph_index(ch);
                let metrics = face.metrics_indexed(glyph_id, px_size);
                if metrics.width > 0 && metrics.height > 0 {
                    out.push(PositionedGlyph {
                        key: GlyphKey {
                            font: font_id,
                            size: size_key,
                            glyph: u32::from(glyph_id),
                            phase: 0,
                        },
                        origin: PhysicalPoint::new(pen_x.round() as i32, baseline.round() as i32),
                        span: 0,
                    });
                }
                pen_x += metrics.advance_width;
                prev = Some(ch);
            }
        }
        out
    }

    fn rasterize(&mut self, key: GlyphKey) -> GlyphImage {
        let bold = key.font != 0;
        let px_size = (key.size as f32 / 64.0).max(1.0);
        let (metrics, bitmap) = self.face(bold).rasterize_indexed(key.glyph as u16, px_size);
        GlyphImage {
            metrics: GlyphMetrics {
                width: metrics.width as u16,
                height: metrics.height as u16,
                left: metrics.xmin as i16,
                top: -(metrics.ymin + metrics.height as i32) as i16,
            },
            format: GlyphFormat::Alpha8,
            pixels: Cow::Owned(bitmap),
        }
    }

    fn finish_frame(&mut self) {
        self.runs.trim_to_weight();
    }
}

impl FontdueText {
    fn layout_lines<'a>(
        face: &fontdue::Font,
        run: &'a StoredRun,
        max_width: Option<f32>,
        options: TextOptions,
    ) -> Vec<Line<'a>> {
        let limit = options.max_lines.map(usize::from);
        let mut out = Vec::new();

        for raw in run.text.split('\n') {
            if let Some(max_w) = max_width
                && options.wrap != TextWrap::None
            {
                let mut line_start = 0;
                let mut last_break = None;
                let mut w = 0.0;
                for (idx, ch) in raw.char_indices() {
                    let adv = face.metrics(ch, run.size).advance_width;
                    if ch.is_whitespace() {
                        last_break = Some(idx);
                    }
                    if w + adv > max_w && idx > line_start {
                        let cut = if options.wrap == TextWrap::Word {
                            last_break.filter(|&b| b > line_start).unwrap_or(idx)
                        } else {
                            idx
                        };
                        let slice = raw[line_start..cut].trim_end();
                        out.push(Line {
                            text: slice,
                            width: Self::measure_str(face, slice, run.size),
                            ellipsis: "",
                        });
                        line_start = cut;
                        while raw[line_start..].starts_with(' ') {
                            line_start += 1;
                        }
                        last_break = None;
                        w = if line_start <= idx {
                            Self::measure_str(face, &raw[line_start..idx + ch.len_utf8()], run.size)
                        } else {
                            0.0
                        };
                    } else {
                        w += adv;
                    }
                }
                let tail = &raw[line_start..];
                out.push(Line {
                    text: tail,
                    width: Self::measure_str(face, tail, run.size),
                    ellipsis: "",
                });
            } else {
                let width = Self::measure_str(face, raw, run.size);
                out.push(match max_width {
                    Some(max_w) if options.overflow == TextOverflow::Ellipsis && width > max_w => {
                        Self::ellipsized(face, raw, run.size, max_w)
                    }
                    _ => Line {
                        text: raw,
                        width,
                        ellipsis: "",
                    },
                });
            }
        }

        if let Some(max_lines) = limit
            && out.len() > max_lines
        {
            out.truncate(max_lines);
            if options.overflow == TextOverflow::Ellipsis
                && let Some(last) = out.last_mut()
            {
                *last = Self::ellipsized(
                    face,
                    last.text,
                    run.size,
                    max_width.unwrap_or(f32::INFINITY),
                );
            }
        }
        out
    }

    /// The longest start of `text` that fits `max_w` with an ellipsis; the
    /// ellipsis loses dots when even it alone does not fit.
    fn ellipsized<'a>(face: &fontdue::Font, text: &'a str, size: f32, max_w: f32) -> Line<'a> {
        let mut ellipsis = "...";
        while Self::measure_str(face, ellipsis, size) > max_w {
            ellipsis = &ellipsis[1..];
        }
        let target = max_w - Self::measure_str(face, ellipsis, size);
        let mut end = 0;
        let mut w = 0.0;
        for (idx, ch) in text.char_indices() {
            let adv = face.metrics(ch, size).advance_width;
            if w + adv > target {
                break;
            }
            w += adv;
            end = idx + ch.len_utf8();
        }
        Line {
            text: &text[..end],
            width: w + Self::measure_str(face, ellipsis, size),
            ellipsis,
        }
    }

    fn measure_str(face: &fontdue::Font, s: &str, size: f32) -> f32 {
        let mut width = 0.0;
        let mut prev = None;
        for ch in s.chars() {
            if let Some(p) = prev
                && let Some(kern) = face.horizontal_kern(p, ch, size)
            {
                width += kern;
            }
            width += face.metrics(ch, size).advance_width;
            prev = Some(ch);
        }
        width
    }

    fn line_metrics(face: &fontdue::Font, size: f32, line_height: LineHeight) -> (f32, f32) {
        let (ascent, natural) = match face.horizontal_line_metrics(size) {
            Some(m) => (m.ascent, m.new_line_size.max(size)),
            None => (size * 0.8, size * 1.2),
        };
        let height = match line_height {
            LineHeight::Metrics(mult) => natural * mult,
            LineHeight::Absolute(px) => px,
        };
        (ascent, height.max(1.0))
    }

    fn face(&self, bold: bool) -> &fontdue::Font {
        if bold { &self.bold } else { &self.regular }
    }
}

struct StoredRun {
    text: String,
    size: f32,
    bold: bool,
    line_height: LineHeight,
}

struct RunKey<'a> {
    text: &'a str,
    size: f32,
    bold: bool,
    line_height: LineHeight,
}

struct RunScale;

impl Scale<StoredRun, ()> for RunScale {
    fn weight(&self, key: &StoredRun, _: &()) -> usize {
        size_of::<StoredRun>() + key.text.capacity()
    }
}

impl Hash for StoredRun {
    fn hash<H: Hasher>(&self, state: &mut H) {
        hash_run(&self.text, self.size, self.bold, self.line_height, state);
    }
}

impl Hash for RunKey<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        hash_run(self.text, self.size, self.bold, self.line_height, state);
    }
}

impl Equivalent<StoredRun> for RunKey<'_> {
    fn equivalent(&self, other: &StoredRun) -> bool {
        self.text == other.text
            && self.size.to_bits() == other.size.to_bits()
            && self.bold == other.bold
            && match (self.line_height, other.line_height) {
                (LineHeight::Metrics(a), LineHeight::Metrics(b)) => a.to_bits() == b.to_bits(),
                (LineHeight::Absolute(a), LineHeight::Absolute(b)) => a.to_bits() == b.to_bits(),
                _ => false,
            }
    }
}

fn hash_run(text: &str, size: f32, bold: bool, line_height: LineHeight, state: &mut impl Hasher) {
    text.hash(state);
    size.to_bits().hash(state);
    bold.hash(state);
    match line_height {
        LineHeight::Metrics(m) => (0u8, m.to_bits()).hash(state),
        LineHeight::Absolute(a) => (1u8, a.to_bits()).hash(state),
    }
}

struct Line<'a> {
    text: &'a str,
    width: f32,
    ellipsis: &'static str,
}
