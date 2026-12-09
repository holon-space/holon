//! Device check: draws the 16 panel grey levels as bands, each labelled
//! with its level in regular and bold text; a tap reverses them, a tap in
//! the top-left 96x96 corner quits.
//!
//! `grey-levels <framebuffer> <input dir> <regular font> <bold font>`, on a
//! Kindle: `grey-levels /dev/fb0 /dev/input <font>.ttf <font>.ttf`.

use std::path::Path;

use blit::LogicalRect;
use blit::input::Input;
use blit::input::TouchPhase;
use blit_cpu::Pixel;
use blit_gui::color::Color;
use blit_gui::rectangle::Rectangle;
use blit_gui::style::Fill;
use blit_gui::text::FrameText;
use blit_gui::text::TextStyle;
use blit_linuxfb::EinkCtx;
use blit_linuxfb::Error;
use blit_linuxfb::FontdueText;
use blit_linuxfb::Framebuffer;
use blit_linuxfb::Gray8;
use blit_linuxfb::Rgba32;
use blit_linuxfb::eink::mxcfb_mtk::Refresh;
use blit_linuxfb::eink::mxcfb_mtk::Waveform;
use blit_linuxfb::touch::TouchCalibration;
use blit_linuxfb::touch::TouchInput;

const QUIT_CORNER: f32 = 96.0;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let [_, fb, input, regular, bold] = args.as_slice() else {
        eprintln!("usage: grey-levels <framebuffer> <input dir> <regular font> <bold font>");
        std::process::exit(2);
    };
    if let Err(e) = run(
        Path::new(fb),
        Path::new(input),
        Path::new(regular),
        Path::new(bold),
    ) {
        eprintln!("grey-levels: {e}");
        std::process::exit(1);
    }
}

fn run(fb_path: &Path, input: &Path, regular: &Path, bold: &Path) -> Result<(), Error> {
    let fb = Framebuffer::open(fb_path)?;
    let geometry = fb.geometry();
    eprintln!(
        "grey-levels: {} {} {geometry:?}",
        fb_path.display(),
        fb.id()
    );
    let refresh = Refresh::open(fb_path)?;
    let touch = TouchInput::find(
        input,
        TouchCalibration {
            width: geometry.width as f32,
            height: geometry.height as f32,
            swap_axes: false,
            mirror_x: false,
            mirror_y: false,
        },
    )?;
    eprintln!("grey-levels: touch {}", touch.path().display());
    let text = FontdueText::open(regular, bold)?;
    match geometry.bpp {
        8 => show::<Gray8>(fb, refresh, touch, text),
        32 => show::<Rgba32>(fb, refresh, touch, text),
        bpp => Err(Error::Device {
            path: fb_path.to_path_buf(),
            problem: format!("{bpp} bpp; 8 or 32 expected"),
        }),
    }
}

fn show<P: Pixel>(
    fb: Framebuffer,
    mut refresh: Refresh,
    mut touch: TouchInput,
    text: FontdueText,
) -> Result<(), Error> {
    let geometry = fb.geometry();
    let panel = (geometry.width, geometry.height);
    let mut cx = EinkCtx::new(fb.into_buffer::<P>()?, Box::new(text));
    let band = geometry.height as f32 / 16.0;
    let mut reversed = false;
    loop {
        cx.renderer.reset_frame();
        cx.renderer.invalidate_all();
        for i in 0..16u8 {
            let level = if reversed { 15 - i } else { i } * 0x11;
            let area = LogicalRect::new(0.0, f32::from(i) * band, geometry.width as f32, band);
            Rectangle::new()
                .background(Fill::Solid(Color::rgb(level, level, level)))
                .paint(area, &mut cx);
            let ink = if level < 0x80 {
                Color::WHITE
            } else {
                Color::BLACK
            };
            let label = format!("grey 0x{level:02X}");
            for (x, weight) in [(QUIT_CORNER, 400), (geometry.width as f32 / 2.0, 700)] {
                let style = TextStyle::new().color(ink).size(band / 2.0).weight(weight);
                let run = blit_gui::Context::text(&mut cx).text_run(&label, style);
                let colors = blit::HasFrameStore::store_mut(&mut cx).slice_from(&[ink]);
                let at = LogicalRect::new(
                    x,
                    f32::from(i) * band,
                    geometry.width as f32 / 2.0 - QUIT_CORNER,
                    band,
                );
                blit::Paint::paint(&mut cx, at, &FrameText::new(run, colors));
            }
        }
        cx.renderer.render(1);
        refresh.update((0, 0, panel.0, panel.1), panel, Waveform::Gc16, true)?;
        let tap = loop {
            if let Some(Input::Touch {
                position,
                phase: TouchPhase::Up,
                ..
            }) = touch.poll_event(-1)?
            {
                break position;
            }
        };
        if tap.x < QUIT_CORNER && tap.y < QUIT_CORNER {
            return Ok(());
        }
        reversed = !reversed;
    }
}
