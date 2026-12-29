//! Paint: shapes and text into pixels, for the compositor (the graphics
//! milestone).
//!
//! It serves `squire:paint/paint` (system/paint.sq): vello_cpu fills
//! rectangles, rounded or not, and glyphs; parley shapes and lays out text
//! in Inter, which it brings (`fonts/`, under the SIL Open Font License).
//! The compositor, written in Squire, decides what goes where; this
//! component only turns its list of shapes into pixels. It keeps nothing
//! between calls but its fonts: an image comes in the list of shapes, as a
//! buffer it is lent for the call. All it imports is `squire:shared/memory`,
//! for those buffers, and so it can do nothing but that.

wit_bindgen::generate!({
    path: ["../../wit/shared.wit", "../../wit/gen/squire-paint.wit"],
    inline: "
        package squire:paint-component;

        world paint {
          export squire:paint/paint@0.1.0;
        }
    ",
    world: "squire:paint-component/paint",
    generate_all,
});

use std::cell::RefCell;
use std::sync::Arc;

use exports::squire::paint::paint::{
    Colour, Font, Guest, Rect, Shape, ShapeFill, ShapeImage, ShapeText, TextSize,
};
use parley::fontique::{Blob, Collection, CollectionOptions};
use parley::{
    FontContext, FontFamily, FontFamilyName, FontWeight, Layout, LayoutContext, PositionedLayoutItem,
    StyleProperty,
};
use squire::shared::memory::SharedBuffer;
use vello_cpu::color::{AlphaColor, Srgb};
use vello_cpu::kurbo::{Affine, Rect as KRect, RoundedRect, Shape as _};
use vello_cpu::peniko::ImageQuality;
use vello_cpu::{Glyph, Image, ImageSource, Pixmap, RenderContext, Resources};

const REGULAR: &[u8] = include_bytes!("../fonts/Inter-Regular.ttf");
const SEMIBOLD: &[u8] = include_bytes!("../fonts/Inter-SemiBold.ttf");

/// The widest and tallest area one `draw` makes, in pixels.
const MAX_AREA: i32 = 4096;

/// The longest text, in bytes.
const MAX_TEXT: usize = 4096;

/// The biggest font, in pixels.
const MAX_FONT: u32 = 512;

/// The fonts, and what laying text out and drawing glyphs keep between
/// calls.
struct Fonts {
    fonts: FontContext,
    layouts: LayoutContext<()>,
    resources: Resources,
}

thread_local! {
    static FONTS: RefCell<Option<Fonts>> = const { RefCell::new(None) };
}

/// Run `f` with the fonts, loading them the first time.
fn with_fonts<T>(f: impl FnOnce(&mut Fonts) -> T) -> T {
    FONTS.with(|cell| f(cell.borrow_mut().get_or_insert_with(Fonts::new)))
}

impl Fonts {
    fn new() -> Fonts {
        let mut collection = Collection::new(CollectionOptions {
            shared: false,
            system_fonts: false,
        });
        for font in [REGULAR, SEMIBOLD] {
            collection.register_fonts(Blob::new(Arc::new(font)), None);
        }
        Fonts {
            fonts: FontContext {
                collection,
                ..FontContext::default()
            },
            layouts: LayoutContext::new(),
            resources: Resources::new(),
        }
    }

    /// `text` on one line.
    fn lay_out(&mut self, text: &str, font: Font) -> Layout<()> {
        let mut builder = self.layouts.ranged_builder(&mut self.fonts, text, 1.0, true);
        builder.push_default(StyleProperty::FontFamily(FontFamily::Single(
            FontFamilyName::Named("Inter".into()),
        )));
        builder.push_default(StyleProperty::FontSize(font.size as f32));
        if font.bold {
            builder.push_default(StyleProperty::FontWeight(FontWeight::new(600.0)));
        }
        let mut layout = builder.build(text);
        layout.break_all_lines(None);
        layout
    }

    fn measure(&mut self, text: &str, font: Font) -> TextSize {
        let layout = self.lay_out(text, font);
        // An empty line still has a line's height.
        let height = if text.is_empty() {
            self.lay_out(" ", font).height()
        } else {
            layout.height()
        };
        TextSize {
            // With the spaces at its end, where a cursor can be.
            width: layout.full_width().ceil() as i32,
            height: height.ceil() as i32,
        }
    }

    /// Draw `text` with its line's top left corner at `(x, y)`.
    fn text(&mut self, ctx: &mut RenderContext, text: &str, (x, y): (f64, f64), font: Font, colour: Colour) {
        let layout = self.lay_out(text, font);
        ctx.set_paint(paint(colour));
        ctx.set_transform(ctx.transform().then_translate((x, y).into()));
        for line in layout.lines() {
            for item in line.items() {
                let PositionedLayoutItem::GlyphRun(run) = item else {
                    continue;
                };
                let glyphs = run.positioned_glyphs().map(|g| Glyph {
                    id: g.id,
                    x: g.x,
                    y: g.y,
                });
                let _ = ctx
                    .glyph_run(&mut self.resources, run.run().font())
                    .font_size(run.run().font_size())
                    .hint(true)
                    .fill_glyphs(glyphs);
            }
        }
        ctx.set_transform(ctx.transform().then_translate((-x, -y).into()));
    }
}

/// `c` with its red and blue swapped: screens take blue first, and
/// vello_cpu writes red first. It treats the two alike, so what it draws
/// comes out in the screen's order with no pass over the pixels.
fn paint(c: Colour) -> AlphaColor<Srgb> {
    AlphaColor::from_rgb8(c.blue, c.green, c.red)
}

fn krect(r: &Rect) -> KRect {
    let (x, y) = (f64::from(r.x), f64::from(r.y));
    KRect::new(x, y, x + f64::from(r.width), y + f64::from(r.height))
}

fn check_text(text: &str) -> Result<(), String> {
    if text.len() > MAX_TEXT {
        return Err(format!("text is at most {MAX_TEXT} bytes"));
    }
    Ok(())
}

fn check_font(font: Font) -> Result<(), String> {
    if font.size == 0 || font.size > MAX_FONT {
        return Err(format!("a font is 1 to {MAX_FONT} pixels, not {}", font.size));
    }
    Ok(())
}

/// A shape as `draw` draws it: an image's rows that the area shows, read.
enum Mark {
    Fill(ShapeFill),
    Text(ShapeText),
    /// The rows of an image from `top` down, opaque, at `x`.
    Image {
        x: i32,
        top: i32,
        rows: Pixmap,
    },
    Clip(Rect),
    Unclip,
}

impl Mark {
    /// `shape` as `draw` draws it in `area`, or nothing for an image that
    /// `area` does not show.
    fn of(area: &Rect, shape: Shape) -> Result<Option<Mark>, String> {
        Ok(Some(match shape {
            Shape::Fill(fill) => Mark::Fill(fill),
            Shape::Text(text) => Mark::Text(text),
            Shape::Image(ShapeImage { place, pixels }) => {
                let size = pixels.size();
                return image(area, &place, size as usize, |at, len| pixels.read(at, len));
            }
            Shape::Clip(rect) => Mark::Clip(rect),
            Shape::Unclip => Mark::Unclip,
        }))
    }
}

/// The rows of the image at `place` that `area` shows, or nothing if it
/// shows none. The image has `size` bytes, 4 a pixel, the fourth ignored,
/// rows from the top; `read(at, len)` gives the `len` bytes at `at`.
fn image(
    area: &Rect,
    place: &Rect,
    size: usize,
    read: impl FnOnce(u32, u32) -> Vec<u8>,
) -> Result<Option<Mark>, String> {
    let (width, height) = (place.width, place.height);
    let sides = 1..=MAX_AREA;
    if !sides.contains(&width) || !sides.contains(&height) {
        return Err(format!(
            "an image is 1 to {MAX_AREA} pixels each way, not {width}x{height}"
        ));
    }
    let row = width as usize * 4;
    if size != row * height as usize {
        return Err(format!(
            "{size} bytes for a {width}x{height} image (4 bytes a pixel)"
        ));
    }
    let top = place.y.max(area.y);
    let bottom = place
        .y
        .saturating_add(height)
        .min(area.y.saturating_add(area.height));
    let (left, right) = (area.x, area.x.saturating_add(area.width));
    if top >= bottom || place.x >= right || place.x.saturating_add(width) <= left {
        return Ok(None);
    }
    let bytes = read(
        ((top - place.y) as usize * row) as u32,
        ((bottom - top) as usize * row) as u32,
    );
    let mut rows = Pixmap::new(width as u16, (bottom - top) as u16);
    let (to, _) = rows.data_as_u8_slice_mut().as_chunks_mut::<4>();
    for (to, from) in to.iter_mut().zip(bytes.as_chunks::<4>().0) {
        // Blue first, as in `paint`.
        *to = [from[2], from[1], from[0], 255];
    }
    Ok(Some(Mark::Image {
        x: place.x,
        top,
        rows,
    }))
}

/// The pixels of `area`, with `marks` in it: blue, green, red and 255.
fn draw(area: Rect, marks: Vec<Mark>) -> Result<Pixmap, String> {
    if area.width < 1 || area.height < 1 || area.width > MAX_AREA || area.height > MAX_AREA {
        return Err(format!(
            "an area is 1 to {MAX_AREA} pixels each way, not {}x{}",
            area.width, area.height
        ));
    }
    let (w, h) = (area.width as u16, area.height as u16);
    let mut ctx = RenderContext::new(w, h);
    // Shapes are where `area` is: move them to the pixmap's corner.
    let origin = Affine::translate((-f64::from(area.x), -f64::from(area.y)));
    ctx.set_transform(origin);
    let mut clips = 0;
    with_fonts(|fonts| -> Result<(), String> {
        for mark in marks {
            match mark {
                Mark::Fill(fill) => {
                    ctx.set_paint(paint(fill.colour));
                    let rect = krect(&fill.place);
                    if fill.radius == 0 {
                        ctx.fill_rect(&rect);
                    } else {
                        let rounded = RoundedRect::from_rect(rect, f64::from(fill.radius));
                        ctx.fill_path(&rounded.to_path(0.1));
                    }
                }
                Mark::Text(text) => {
                    check_text(&text.text)?;
                    check_font(text.font)?;
                    let at = (f64::from(text.x), f64::from(text.y));
                    fonts.text(&mut ctx, &text.text, at, text.font, text.colour);
                }
                Mark::Image { x, top, rows } => {
                    let (width, height) = (f64::from(rows.width()), f64::from(rows.height()));
                    let image = Image {
                        image: ImageSource::Pixmap(Arc::new(rows)),
                        sampler: Default::default(),
                    }
                    .with_quality(ImageQuality::Low);
                    // The image's own pixels, moved to their place.
                    let at = Affine::translate((f64::from(x), f64::from(top)));
                    ctx.set_transform(origin * at);
                    ctx.set_paint(image);
                    ctx.fill_rect(&KRect::new(0.0, 0.0, width, height));
                    ctx.set_transform(origin);
                }
                Mark::Clip(rect) => {
                    ctx.push_clip_layer(&krect(&rect).to_path(0.1));
                    clips += 1;
                }
                Mark::Unclip => {
                    if clips == 0 {
                        return Err("an unclip with no clip".into());
                    }
                    ctx.pop_layer();
                    clips -= 1;
                }
            }
        }
        Ok(())
    })?;
    if clips > 0 {
        return Err(format!("{clips} clips are not closed"));
    }
    let mut pixmap = Pixmap::new(w, h);
    ctx.flush();
    with_fonts(|fonts| ctx.render(&mut pixmap, &mut fonts.resources));
    Ok(pixmap)
}

struct Paint;

impl Guest for Paint {
    fn measure(text: String, font: Font) -> Result<TextSize, String> {
        check_text(&text)?;
        check_font(font)?;
        Ok(with_fonts(|fonts| fonts.measure(&text, font)))
    }

    fn draw(area: Rect, shapes: Vec<Shape<'_>>, into: &SharedBuffer) -> Result<(), String> {
        let mut marks = Vec::with_capacity(shapes.len());
        for shape in shapes {
            marks.extend(Mark::of(&area, shape)?);
        }
        let pixmap = draw(area, marks)?;
        let pixels = pixmap.data_as_u8_slice();
        if into.size() < pixels.len() as u32 {
            return Err(format!(
                "{} bytes for an area that takes {}",
                into.size(),
                pixels.len()
            ));
        }
        into.write(0, pixels);
        Ok(())
    }
}

export!(Paint);

#[cfg(test)]
mod tests {
    use super::*;

    const RED: Colour = Colour {
        red: 0xd0,
        green: 0x30,
        blue: 0x30,
    };
    const FONT: Font = Font {
        size: 15,
        bold: false,
    };

    fn rect(x: i32, y: i32, width: i32, height: i32) -> Rect {
        Rect { x, y, width, height }
    }

    fn at(pixels: &[u8], width: i32, x: i32, y: i32) -> [u8; 4] {
        let i = ((y * width + x) * 4) as usize;
        [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
    }

    /// The pixels of `area` with `shapes`, and `images` at their places:
    /// each read as paint reads a buffer it is lent.
    fn drawn(area: Rect, shapes: Vec<Mark>, images: Vec<(Rect, Vec<u8>)>) -> Result<Vec<u8>, String> {
        let mut marks = shapes;
        for (place, bytes) in images {
            let read = |at: u32, len: u32| bytes[at as usize..(at + len) as usize].to_vec();
            marks.extend(image(&area, &place, bytes.len(), read)?);
        }
        Ok(draw(area, marks)?.data_as_u8_slice().to_vec())
    }

    fn fill(place: Rect, colour: Colour) -> Mark {
        Mark::Fill(ShapeFill {
            place,
            radius: 0,
            colour,
        })
    }

    #[test]
    fn fills_clips_and_images_land_in_the_area() {
        let img = [0x10, 0x20, 0x30, 0].repeat(4 * 4);
        // The area is at (100, 50): shapes are in the same coordinates.
        let green = Colour {
            red: 0,
            green: 0xff,
            blue: 0,
        };
        let pixels = drawn(
            rect(100, 50, 40, 30),
            vec![
                fill(rect(100, 50, 40, 30), RED),
                Mark::Clip(rect(100, 50, 10, 10)),
                fill(rect(100, 50, 20, 20), green),
                Mark::Unclip,
            ],
            vec![(rect(130, 70, 4, 4), img)],
        )
        .unwrap();
        assert_eq!(pixels.len(), 40 * 30 * 4);
        assert_eq!(at(&pixels, 40, 5, 5), [0, 0xff, 0, 255]);
        assert_eq!(at(&pixels, 40, 15, 5), [0x30, 0x30, 0xd0, 255]);
        assert_eq!(at(&pixels, 40, 31, 21), [0x30, 0x20, 0x10, 255]);
        assert_eq!(at(&pixels, 40, 35, 21), [0x30, 0x30, 0xd0, 255]);
    }

    #[test]
    fn text_has_room_and_ink() {
        let size = Paint::measure("Clicked 0 times".into(), FONT).unwrap();
        assert!(size.width > 50 && size.height > 10, "{size:?}");
        assert!(Paint::measure(String::new(), FONT).unwrap().height == size.height);
        // Spaces take room at the end of a line too.
        assert!(
            Paint::measure("Clicked ".into(), FONT).unwrap().width
                > Paint::measure("Clicked".into(), FONT).unwrap().width
        );
        let pixels = drawn(
            rect(0, 0, size.width, size.height),
            vec![Mark::Text(ShapeText {
                text: "Clicked 0 times".into(),
                x: 0,
                y: 0,
                font: FONT,
                colour: Colour {
                    red: 0x20,
                    green: 0x20,
                    blue: 0x20,
                },
            })],
            vec![],
        )
        .unwrap();
        // Text on nothing: dark pixels where its glyphs are.
        let ink = pixels.as_chunks::<4>().0.iter().filter(|p| p[3] > 0x80).count();
        assert!(ink > 50, "{ink} pixels of ink");
    }

    #[test]
    fn bad_calls_are_errors() {
        assert!(drawn(rect(0, 0, 0, 5), vec![], vec![]).is_err());
        assert!(drawn(rect(0, 0, 5, 5), vec![Mark::Unclip], vec![]).is_err());
        assert!(drawn(rect(0, 0, 5, 5), vec![Mark::Clip(rect(0, 0, 1, 1))], vec![]).is_err());
        assert!(drawn(rect(0, 0, 2, 2), vec![], vec![(rect(0, 0, 2, 2), vec![0; 15])]).is_err());
        assert!(drawn(rect(0, 0, 2, 2), vec![], vec![(rect(0, 0, 2, 1), vec![0; 16])]).is_err());
        assert!(drawn(rect(0, 0, 2, 2), vec![], vec![(rect(0, 0, 0, 2), vec![])]).is_err());
        let tall = rect(0, 0, 1, MAX_AREA + 1);
        assert!(drawn(rect(0, 0, 2, 2), vec![], vec![(tall, vec![0; 16388])]).is_err());
        assert!(Paint::measure("x".into(), Font { size: 0, bold: false }).is_err());
    }

    #[test]
    fn only_the_rows_the_area_shows_are_read() {
        // Rows of 0, 1, 2, ... in a 3x100 image at (10, 0).
        let bytes: Vec<u8> = (0..100u8).flat_map(|y| [y; 3 * 4]).collect();
        let place = rect(10, 0, 3, 100);
        let mut asked = None;
        let read = |at: u32, len: u32| {
            asked = Some((at, len));
            bytes[at as usize..(at + len) as usize].to_vec()
        };
        let Some(Mark::Image { x, top, rows }) =
            image(&rect(0, 40, 20, 5), &place, bytes.len(), read).unwrap()
        else {
            panic!("rows to draw");
        };
        assert_eq!((x, top, rows.width(), rows.height()), (10, 40, 3, 5));
        assert_eq!(asked, Some((40 * 12, 5 * 12)));
        let first = rows.data_as_u8_slice();
        assert_eq!(&first[..4], &[40, 40, 40, 255]);
        // Drawn, the band shows rows 40 to 44 of it.
        let pixels = drawn(rect(0, 40, 20, 5), vec![], vec![(place, bytes.clone())]).unwrap();
        assert_eq!(at(&pixels, 20, 11, 0), [40, 40, 40, 255]);
        assert_eq!(at(&pixels, 20, 11, 4), [44, 44, 44, 255]);
        assert_eq!(at(&pixels, 20, 9, 2)[3], 0);
        // An image the area does not show is not read.
        let none = |_: u32, _: u32| -> Vec<u8> { panic!("read") };
        assert!(
            image(&rect(0, 100, 20, 5), &place, bytes.len(), none)
                .unwrap()
                .is_none()
        );
        assert!(
            image(&rect(13, 0, 20, 5), &place, bytes.len(), none)
                .unwrap()
                .is_none()
        );
    }
}
