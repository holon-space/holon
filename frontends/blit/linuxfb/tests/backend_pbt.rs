//! Backend properties against a fake framebuffer: a plain file, mapped with a
//! drawn geometry, stands in for `/dev/fb0`, so the pixels the backend writes
//! are read back from the file.

use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::path::PathBuf;
use std::sync::OnceLock;

use blit::LogicalRect;
use blit::ScratchBuffer;
use blit_cpu::Pixel;
use blit_gui::blur::BackdropBlur;
use blit_gui::color::Color;
use blit_gui::rectangle::Rectangle;
use blit_gui::shadow::Shadow;
use blit_gui::style::Border;
use blit_gui::style::ConicGradient;
use blit_gui::style::Fill;
use blit_gui::style::GradientStop;
use blit_gui::style::LinearGradient;
use blit_gui::text::FrameText;
use blit_gui::text::HorizontalAlign;
use blit_gui::text::TextOptions;
use blit_gui::text::TextOverflow;
use blit_gui::text::TextRequest;
use blit_gui::text::TextStyle;
use blit_gui::text::TextSystem;
use blit_gui::text::TextWrap;
use blit_linuxfb::EinkCtx;
use blit_linuxfb::FbGeometry;
use blit_linuxfb::FontdueText;
use blit_linuxfb::Framebuffer;
use blit_linuxfb::Gray8;
use blit_linuxfb::Rgba32;
use blit_linuxfb::eink::mxcfb_mtk::Refresh;
use blit_linuxfb::touch::TouchCalibration;
use blit_linuxfb::touch::TouchInput;
use proptest::prelude::*;

/// Every byte of a fresh fake framebuffer; a byte the backend must not touch
/// still holds it afterwards.
const SENTINEL: u8 = 0xA5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Depth {
    Gray8,
    Rgba32,
}

impl Depth {
    fn bytes(self) -> u32 {
        match self {
            Depth::Gray8 => 1,
            Depth::Rgba32 => 4,
        }
    }
}

/// A panel: pixel depth, visible size and the unused bytes at the end of each
/// line (real framebuffers pad lines to an alignment).
#[derive(Clone, Copy, Debug)]
struct Panel {
    depth: Depth,
    width: u32,
    height: u32,
    pad_bytes: u32,
}

impl Panel {
    fn geometry(self) -> FbGeometry {
        FbGeometry {
            width: self.width,
            height: self.height,
            stride: self.width * self.depth.bytes() + self.pad_bytes,
            bpp: self.depth.bytes() * 8,
        }
    }

    fn len(self) -> usize {
        (self.geometry().stride * self.height) as usize
    }
}

fn depth() -> impl Strategy<Value = Depth> {
    prop_oneof![Just(Depth::Gray8), Just(Depth::Rgba32)]
}

/// A panel whose line length is a whole number of pixels.
fn panel() -> impl Strategy<Value = Panel> {
    (depth(), 4u32..=64, 4u32..=48, 0u32..=4).prop_map(|(depth, width, height, pad_pixels)| Panel {
        depth,
        width,
        height,
        pad_bytes: pad_pixels * depth.bytes(),
    })
}

/// One of the 16 grey levels an e-ink panel shows without dithering.
fn panel_level() -> impl Strategy<Value = u8> {
    (0u8..16).prop_map(|level| level * 0x11)
}

/// An opaque colour; on a grey panel also the panel levels themselves.
fn opaque_color(depth: Depth) -> BoxedStrategy<Color> {
    match depth {
        Depth::Gray8 => prop_oneof![
            panel_level().prop_map(|v| Color::rgb(v, v, v)),
            any_opaque()
        ]
        .boxed(),
        Depth::Rgba32 => any_opaque().boxed(),
    }
}

/// The panel level nearest the colour's Rec. 601 luma.
fn nearest_level(color: Color) -> u8 {
    let luma = (77.0 * f64::from(color.red)
        + 150.0 * f64::from(color.green)
        + 29.0 * f64::from(color.blue))
        / 256.0;
    ((luma / 17.0).round() * 17.0) as u8
}

/// A filled grid cell in physical pixels.
#[derive(Clone, Copy, Debug)]
struct Cell {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    color: Color,
}

/// A panel and a grid over it whose cells are filled or left empty; cells
/// never overlap, so each filled pixel has exactly one expected colour.
fn scene() -> impl Strategy<Value = (Panel, Vec<Cell>)> {
    panel().prop_flat_map(|panel| {
        (1u32..=4.min(panel.width), 1u32..=4.min(panel.height)).prop_flat_map(
            move |(cols, rows)| {
                let cells = (cols * rows) as usize;
                prop::collection::vec(prop::option::of(opaque_color(panel.depth)), cells).prop_map(
                    move |colors| {
                        let (cell_w, cell_h) = (panel.width / cols, panel.height / rows);
                        let filled = colors
                            .into_iter()
                            .enumerate()
                            .filter_map(|(i, color)| {
                                let (col, row) = (i as u32 % cols, i as u32 / cols);
                                color.map(|color| Cell {
                                    x: col * cell_w,
                                    y: row * cell_h,
                                    width: cell_w,
                                    height: cell_h,
                                    color,
                                })
                            })
                            .collect();
                        (panel, filled)
                    },
                )
            },
        )
    })
}

/// A draw the e-ink panel cannot show without dithering or ghosting.
#[derive(Clone, Debug)]
enum Refused {
    TranslucentFill(Color),
    TranslucentBorder(Color),
    TranslucentText(Color),
    Opacity(f32),
    LinearGradient(Color, Color),
    ConicGradient(Color, Color),
    Glow(Color, f32),
    Blur(f32),
}

fn translucent() -> impl Strategy<Value = Color> {
    (any::<[u8; 3]>(), 1u8..=254).prop_map(|([r, g, b], a)| Color::rgba(r, g, b, a))
}

fn any_opaque() -> impl Strategy<Value = Color> {
    any::<[u8; 3]>().prop_map(|[r, g, b]| Color::rgb(r, g, b))
}

fn refused() -> impl Strategy<Value = Refused> {
    prop_oneof![
        translucent().prop_map(Refused::TranslucentFill),
        translucent().prop_map(Refused::TranslucentBorder),
        translucent().prop_map(Refused::TranslucentText),
        (0.0f32..1.0).prop_map(Refused::Opacity),
        (any_opaque(), any_opaque()).prop_map(|(a, b)| Refused::LinearGradient(a, b)),
        (any_opaque(), any_opaque()).prop_map(|(a, b)| Refused::ConicGradient(a, b)),
        (any_opaque(), 0.0f32..8.0).prop_map(|(c, blur)| Refused::Glow(c, blur)),
        (1.0f32..8.0).prop_map(Refused::Blur),
    ]
}

fn font() -> PathBuf {
    let dir =
        std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR for a test run");
    Path::new(&dir).join("../../../assets/fonts/DejaVuSans.ttf")
}

fn fake_framebuffer(dir: &Path, panel: Panel) -> PathBuf {
    let path = dir.join("fb0");
    std::fs::write(&path, vec![SENTINEL; panel.len()]).expect("write the fake framebuffer");
    path
}

fn context<P: Pixel>(path: &Path, geometry: FbGeometry) -> EinkCtx<blit_linuxfb::FbBuffer<P>> {
    let buffer = Framebuffer::map_file(path, geometry)
        .expect("map the fake framebuffer")
        .into_buffer::<P>()
        .expect("a buffer of the panel's depth");
    EinkCtx::new(buffer, Box::new(text_system()))
}

/// Parsing the font is most of a case's time, so it is parsed once.
fn text_system() -> FontdueText {
    static TEXT: OnceLock<FontdueText> = OnceLock::new();
    TEXT.get_or_init(|| FontdueText::open(&font(), &font()).expect("load the test font"))
        .clone()
}

fn rect(cell: &Cell) -> LogicalRect {
    LogicalRect::new(
        cell.x as f32,
        cell.y as f32,
        cell.width as f32,
        cell.height as f32,
    )
}

/// Paints one frame and renders it into the framebuffer.
fn frame<B: blit_cpu::PixelBuffer + 'static>(
    cx: &mut EinkCtx<B>,
    paint: impl FnOnce(&mut EinkCtx<B>),
) {
    cx.renderer.reset_frame();
    cx.renderer.invalidate_all();
    paint(cx);
    cx.renderer.render(1);
}

fn render_cells<P: Pixel>(path: &Path, panel: Panel, cells: &[Cell]) {
    let mut cx = context::<P>(path, panel.geometry());
    frame(&mut cx, |cx| {
        for cell in cells {
            Rectangle::new()
                .background(Fill::Solid(cell.color))
                .paint(rect(cell), cx);
        }
    });
}

fn pixel_bytes(depth: Depth, color: Color) -> Vec<u8> {
    match depth {
        Depth::Gray8 => vec![nearest_level(color)],
        Depth::Rgba32 => vec![color.red, color.green, color.blue, 0xFF],
    }
}

fn refusal_paint<B: blit_cpu::PixelBuffer + 'static>(
    cx: &mut EinkCtx<B>,
    refused: &Refused,
    area: LogicalRect,
) {
    let stops;
    match *refused {
        Refused::TranslucentFill(c) => Rectangle::new().background(Fill::Solid(c)).paint(area, cx),
        Refused::TranslucentBorder(c) => Rectangle::new()
            .background(Fill::Solid(Color::WHITE))
            .border(Border::solid(1.0, c))
            .paint(area, cx),
        Refused::TranslucentText(c) => {
            let run = blit_gui::Context::text(cx).text_run("e-ink", TextStyle::new().color(c));
            let colors = blit::HasFrameStore::store_mut(cx).slice_from(&[c]);
            blit::Paint::paint(cx, area, &FrameText::new(run, colors))
        }
        Refused::Opacity(opacity) => Rectangle::new()
            .background(Fill::Solid(Color::BLACK))
            .opacity(opacity)
            .paint(area, cx),
        Refused::LinearGradient(a, b) => {
            stops = [GradientStop::new(0.0, a), GradientStop::new(1.0, b)];
            Rectangle::new()
                .background(LinearGradient::new(&stops))
                .paint(area, cx)
        }
        Refused::ConicGradient(a, b) => {
            stops = [GradientStop::new(0.0, a), GradientStop::new(1.0, b)];
            Rectangle::new()
                .background(ConicGradient::new(&stops))
                .paint(area, cx)
        }
        Refused::Glow(c, blur) => blit::Paint::paint(cx, area, &Shadow::new(c).blur(blur)),
        Refused::Blur(radius) => blit::Paint::paint(cx, area, &BackdropBlur::new(radius)),
    }
}

/// kindle.yaml's accents: primary, primaryDark, primaryLight, success, error,
/// warning.
const KINDLE_ACCENTS: [[u8; 3]; 6] = [
    [0x00, 0x66, 0x6A],
    [0x00, 0x44, 0x48],
    [0x2A, 0x8A, 0x8A],
    [0x2E, 0x6B, 0x2E],
    [0xB0, 0x28, 0x1C],
    [0xA8, 0x5A, 0x00],
];

/// A grey panel shows any opaque colour as the panel level nearest its luma,
/// so no colour reaches the panel as a grey it dithers. The Kindle accents run
/// first.
#[test]
fn opaque_colours_snap_to_the_nearest_panel_level() {
    let check = |[r, g, b]: [u8; 3]| {
        prop_assert_eq!(
            Gray8::from_rgb(r, g, b).0,
            nearest_level(Color::rgb(r, g, b)),
            "#{:02X}{:02X}{:02X}",
            r,
            g,
            b
        );
        Ok(())
    };
    for accent in KINDLE_ACCENTS {
        check(accent).unwrap();
    }
    proptest::test_runner::TestRunner::new(ProptestConfig {
        failure_persistence: None,
        ..ProptestConfig::default()
    })
    .run(&any::<[u8; 3]>(), check)
    .unwrap();
}

/// A glyph pixel of full coverage in an opaque text colour is the pixel an
/// opaque fill of that colour gives, on every path of the target.
fn full_coverage_text_snaps(color: [u8; 3], below: Vec<u8>) -> Result<(), TestCaseError> {
    let [r, g, b] = color;
    let mut pixels: Vec<Gray8> = below.iter().map(|&v| Gray8(v)).collect();
    let coverage = vec![255u8; pixels.len()];
    Gray8::blend_alpha_slice(&mut pixels, Color::rgb(r, g, b), &coverage);
    let want = nearest_level(Color::rgb(r, g, b));
    for (i, pixel) in pixels.iter().enumerate() {
        prop_assert_eq!(
            pixel.0,
            want,
            "pixel {} of {} under #{:02X}{:02X}{:02X}",
            i,
            pixels.len(),
            r,
            g,
            b
        );
    }
    Ok(())
}

#[test]
fn opaque_text_reaches_a_grey_panel_on_panel_levels() {
    for accent in KINDLE_ACCENTS {
        full_coverage_text_snaps(accent, vec![0xFF; 16]).unwrap();
    }
    proptest::test_runner::TestRunner::new(ProptestConfig {
        failure_persistence: None,
        ..ProptestConfig::default()
    })
    .run(
        &(any::<[u8; 3]>(), prop::collection::vec(any::<u8>(), 0..64)),
        |(color, below)| full_coverage_text_snaps(color, below),
    )
    .unwrap();
}

/// Coverage in runs: empty and full groups of 8 reach the skips of the NEON
/// blend, free bytes its arithmetic.
fn coverage() -> impl Strategy<Value = Vec<u8>> {
    prop::collection::vec(
        prop_oneof![
            Just(vec![0u8; 8]),
            Just(vec![255u8; 8]),
            prop::collection::vec(any::<u8>(), 1..12),
        ],
        0..10,
    )
    .prop_map(|runs| runs.concat())
}

/// `Gray8::blend_alpha_slice` writes the bytes of the scalar blend over the
/// colour's grey `Gray8::luma`: on armv7 this compares the NEON path with it.
fn blend_equals_scalar(
    color: Color,
    below: Vec<u8>,
    coverage: Vec<u8>,
) -> Result<(), TestCaseError> {
    let mut pixels: Vec<Gray8> = below.iter().map(|&v| Gray8(v)).collect();
    Gray8::blend_alpha_slice(&mut pixels, color, &coverage);
    let mut want = below.clone();
    let len = want.len().min(coverage.len());
    Gray8::blend_coverage_slice(
        &mut want[..len],
        Gray8::luma(color.red, color.green, color.blue),
        color.alpha,
        &coverage[..len],
    );
    let got: Vec<u8> = pixels.iter().map(|pixel| pixel.0).collect();
    prop_assert_eq!(
        got,
        want,
        "{:?} over {:?} with coverage {:?}",
        color,
        below,
        coverage
    );
    Ok(())
}

#[test]
fn the_simd_text_blend_writes_the_scalar_bytes() {
    for [r, g, b] in KINDLE_ACCENTS {
        blend_equals_scalar(
            Color::rgb(r, g, b),
            vec![0xFF; 24],
            [vec![255; 16], vec![128; 8]].concat(),
        )
        .unwrap();
    }
    proptest::test_runner::TestRunner::new(ProptestConfig {
        failure_persistence: None,
        ..ProptestConfig::default()
    })
    .run(
        &(
            (any::<[u8; 3]>(), prop_oneof![Just(255u8), any::<u8>()]),
            coverage(),
            prop::collection::vec(any::<u8>(), 0..96),
        ),
        |(([r, g, b], a), coverage, below)| {
            blend_equals_scalar(Color::rgba(r, g, b, a), below, coverage)
        },
    )
    .unwrap();
}

proptest! {
    #![proptest_config(ProptestConfig {
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    /// Every pixel of an opaque fill is the colour the panel shows for it,
    /// byte for byte: the colour itself on an RGBA panel, the nearest panel
    /// level on a grey panel. The line padding stays untouched.
    #[test]
    fn opaque_fills_reach_the_panel_as_the_panel_shows_them((panel, cells) in scene()) {
        let dir = tempfile::tempdir().unwrap();
        let path = fake_framebuffer(dir.path(), panel);
        match panel.depth {
            Depth::Gray8 => render_cells::<Gray8>(&path, panel, &cells),
            Depth::Rgba32 => render_cells::<Rgba32>(&path, panel, &cells),
        }
        let bytes = std::fs::read(&path).unwrap();
        let geometry = panel.geometry();
        let px = panel.depth.bytes() as usize;
        for cell in &cells {
            let want = pixel_bytes(panel.depth, cell.color);
            for y in cell.y..cell.y + cell.height {
                for x in cell.x..cell.x + cell.width {
                    let at = y as usize * geometry.stride as usize + x as usize * px;
                    prop_assert_eq!(
                        &bytes[at..at + px], &want[..],
                        "pixel ({}, {}) of the {:?} fill {:?}", x, y, panel.depth, cell
                    );
                }
            }
        }
        for y in 0..panel.height as usize {
            let line_end = y * geometry.stride as usize + geometry.stride as usize;
            let padding = &bytes[line_end - panel.pad_bytes as usize..line_end];
            prop_assert!(padding.iter().all(|&b| b == SENTINEL), "line {} padding written: {:?}", y, padding);
        }
    }

    /// A translucent fill or border, a group opacity, a gradient, a glow or a
    /// backdrop blur stops the frame with an e-ink error before anything
    /// reaches the panel.
    #[test]
    fn translucency_gradients_and_glows_are_refused_before_the_panel(panel in panel(), refused in refused()) {
        let dir = tempfile::tempdir().unwrap();
        let path = fake_framebuffer(dir.path(), panel);
        let area = LogicalRect::new(0.0, 0.0, panel.width as f32, panel.height as f32);
        let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| match panel.depth {
            Depth::Gray8 => frame(&mut context::<Gray8>(&path, panel.geometry()), |cx| refusal_paint(cx, &refused, area)),
            Depth::Rgba32 => frame(&mut context::<Rgba32>(&path, panel.geometry()), |cx| refusal_paint(cx, &refused, area)),
        }));
        let message = match outcome {
            Ok(()) => return Err(TestCaseError::fail(format!("{refused:?} was drawn on {:?}", panel.depth))),
            Err(payload) => payload
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_default(),
        };
        prop_assert!(message.contains("e-ink"), "refusal of {:?} does not say why: {:?}", refused, message);
        let bytes = std::fs::read(&path).unwrap();
        prop_assert!(bytes.iter().all(|&b| b == SENTINEL), "{:?} reached the panel", refused);
    }

    /// A buffer whose pixel size does not match the panel's depth, or whose
    /// line length is no whole number of pixels, is refused, and the error
    /// names the device.
    #[test]
    fn a_buffer_that_does_not_fit_the_panel_is_refused(panel in panel(), odd_pad in 1u32..=3) {
        let dir = tempfile::tempdir().unwrap();
        let path = fake_framebuffer(dir.path(), panel);
        let fb = || Framebuffer::map_file(&path, panel.geometry()).unwrap();
        let wrong_depth = match panel.depth {
            Depth::Gray8 => fb().into_buffer::<Rgba32>().map(|_| ()),
            Depth::Rgba32 => fb().into_buffer::<Gray8>().map(|_| ()),
        };
        let shown = path.display().to_string();
        let err = wrong_depth.expect_err("a buffer of the other depth");
        prop_assert!(err.to_string().contains(&shown), "{}", err);

        let odd = Panel { depth: Depth::Rgba32, pad_bytes: odd_pad, ..panel };
        let odd_path = fake_framebuffer(dir.path(), odd);
        let err = Framebuffer::map_file(&odd_path, odd.geometry())
            .and_then(|fb| fb.into_buffer::<Rgba32>().map(|_| ()))
            .expect_err("a line length of no whole pixels");
        prop_assert!(err.to_string().contains(&odd_path.display().to_string()), "{}", err);

        let short = dir.path().join("short");
        std::fs::write(&short, vec![SENTINEL; panel.len() - 1]).unwrap();
        let err = Framebuffer::map_file(&short, panel.geometry()).map(|_| ()).expect_err("a file shorter than the panel");
        prop_assert!(err.to_string().contains(&short.display().to_string()), "{}", err);
    }

    /// A framebuffer, refresh, touch or font file that is missing or is no
    /// such device fails to open with an error that names its path.
    #[test]
    fn a_device_that_fails_to_open_is_named(name in "[a-z][a-z0-9_]{0,12}", junk in prop::collection::vec(any::<u8>(), 0..64)) {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join(format!("{name}-missing"));
        let plain = dir.path().join(format!("{name}-plain"));
        std::fs::write(&plain, &junk).unwrap();
        let calibration = TouchCalibration { width: 1072.0, height: 1448.0, swap_axes: false, mirror_x: false, mirror_y: false };
        for path in [&missing, &plain] {
            let shown = path.display().to_string();
            let errors = [
                ("framebuffer", Framebuffer::open(path).map(|_| ()).err()),
                ("refresh", Refresh::open(path).map(|_| ()).err()),
                ("touch", TouchInput::open(path, calibration).map(|_| ()).err()),
                ("font", FontdueText::open(path, path).map(|_| ()).err()),
            ];
            for (device, err) in errors {
                let err = err.unwrap_or_else(|| panic!("the {device} opened {shown}"));
                prop_assert!(err.to_string().contains(&shown), "the {} error does not name {}: {}", device, shown, err);
            }
        }
    }
}

/// A text to lay out and the box it is laid out in.
#[derive(Clone, Debug)]
struct Layout {
    text: String,
    size: f32,
    area: LogicalRect,
    options: TextOptions,
}

/// Empty, spaces only, one long word, words and lines of printable text.
fn layout_text() -> impl Strategy<Value = String> {
    prop_oneof![
        Just(String::new()),
        " {1,12}",
        "[a-zA-Z]{8,60}",
        "[a-z]{1,12}( {1,3}[a-z]{1,12}){0,10}",
        "[ -~\n\u{c0}-\u{ff}]{0,80}",
    ]
}

fn layout() -> impl Strategy<Value = Layout> {
    (
        layout_text(),
        6.0f32..48.0,
        (0.0f32..64.0, 1.0f32..480.0),
        prop_oneof![
            Just(TextWrap::None),
            Just(TextWrap::Word),
            Just(TextWrap::Character)
        ],
        prop_oneof![Just(TextOverflow::Clip), Just(TextOverflow::Ellipsis)],
        prop_oneof![
            Just(HorizontalAlign::Left),
            Just(HorizontalAlign::Center),
            Just(HorizontalAlign::Right)
        ],
        prop::option::of(1u16..6),
    )
        .prop_map(
            |(text, size, (x, width), wrap, overflow, align, max_lines)| Layout {
                text,
                size,
                area: LogicalRect::new(x, 0.0, width, 4096.0),
                options: TextOptions::new()
                    .wrap(wrap)
                    .overflow(overflow)
                    .horizontal_align(align)
                    .max_lines(max_lines),
            },
        )
}

/// How far a glyph's ink may lie outside its pen box: rounding the pen to a
/// whole pixel and flooring the ink's left edge move it by less than 1.5 px,
/// and the test font's side bearings (the left bearing of `j`) stay below a
/// tenth of the font size.
fn ink_slack(size: f32) -> f32 {
    1.5 + 0.1 * size
}

/// Every glyph's ink lies inside the width of the box. Two layouts are exempt:
/// `TextWrap::None` with `TextOverflow::Clip` lays a line out at full length
/// and leaves the cut to the renderer, and a glyph alone on its line whose ink
/// is wider than the box.
fn glyphs_stay_inside_the_width(layout: &Layout) -> Result<(), TestCaseError> {
    if layout.options.wrap == TextWrap::None && layout.options.overflow == TextOverflow::Clip {
        return Ok(());
    }
    let mut text = text_system();
    let run = text.text_run(&layout.text, TextStyle::new().size(layout.size));
    let scratch = ScratchBuffer::default();
    let glyphs = text.resolve(
        layout.area,
        &TextRequest::new(run).options(layout.options),
        1.0,
        &scratch,
    );
    let inks: Vec<(i32, f32, f32)> = glyphs
        .iter()
        .map(|glyph| {
            let metrics = text.rasterize(glyph.key).metrics;
            let left = (glyph.origin.x + i32::from(metrics.left)) as f32;
            (glyph.origin.y, left, left + f32::from(metrics.width))
        })
        .collect();
    let lo = layout.area.x - ink_slack(layout.size);
    let hi = layout.area.x + layout.area.width + ink_slack(layout.size);
    for &(baseline, left, right) in &inks {
        let alone = inks.iter().filter(|ink| ink.0 == baseline).count() == 1
            && right - left > layout.area.width;
        prop_assert!(
            alone || (lo <= left && right <= hi),
            "ink {}..{} on baseline {} outside {}..{}",
            left,
            right,
            baseline,
            lo,
            hi
        );
    }
    Ok(())
}

#[test]
fn laid_out_text_stays_inside_the_wrap_width() {
    let fixed = [
        ("", 16.0, 100.0, TextWrap::Word),
        ("     ", 16.0, 10.0, TextWrap::Word),
        (
            "Supercalifragilisticexpialidocious",
            24.0,
            60.0,
            TextWrap::Word,
        ),
        (
            "Supercalifragilisticexpialidocious",
            24.0,
            60.0,
            TextWrap::Character,
        ),
        (
            "the quick brown fox jumps over the lazy dog",
            16.0,
            90.0,
            TextWrap::Word,
        ),
        ("W", 40.0, 4.0, TextWrap::Character),
    ];
    for (text, size, width, wrap) in fixed {
        let layout = Layout {
            text: text.to_owned(),
            size,
            area: LogicalRect::new(0.0, 0.0, width, 4096.0),
            options: TextOptions::new().wrap(wrap),
        };
        glyphs_stay_inside_the_width(&layout).unwrap_or_else(|e| panic!("{layout:?}: {e}"));
    }
    proptest::test_runner::TestRunner::new(ProptestConfig {
        cases: 512,
        failure_persistence: None,
        ..ProptestConfig::default()
    })
    .run(&layout(), |layout| glyphs_stay_inside_the_width(&layout))
    .unwrap();
}
