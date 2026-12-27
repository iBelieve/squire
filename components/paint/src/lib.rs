//! Paint: shapes and text into pixels, for the compositor (the graphics
//! milestone).
//!
//! It serves `squire:paint/paint` (system/paint.sq): vello_cpu fills
//! rectangles, rounded or not, and glyphs; parley shapes and lays out text
//! in Inter, which it brings (`fonts/`, under the SIL Open Font License).
//! The compositor, written in Squire, decides what goes where; this
//! component only turns its list of shapes into pixels. It keeps nothing
//! between calls but its fonts and the images that it is told to keep. All it
//! imports is `squire:shared/memory`, for the buffers it is lent, and so it
//! can do nothing but that.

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
use std::collections::BTreeMap;
use std::sync::Arc;

use exports::squire::paint::paint::{Colour, Font, Guest, ImageSize, Rect, Shape, TextSize};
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

/// The most bytes that the images it keeps take in all.
const MAX_IMAGES: usize = 32 << 20;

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
    static IMAGES: RefCell<Images> = RefCell::default();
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
            width: layout.width().ceil() as i32,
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

fn paint(c: Colour) -> AlphaColor<Srgb> {
    AlphaColor::from_rgb8(c.red, c.green, c.blue)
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

/// The images that the caller has paint keep, by its numbers.
#[derive(Default)]
struct Images(BTreeMap<u32, Arc<Pixmap>>);

fn size_of(image: &Pixmap) -> usize {
    image.data_as_u8_slice().len()
}

impl Images {
    /// Keep `image`, `width` by `height`, opaque. `read` gives its bytes, 4 a
    /// pixel, the fourth ignored.
    fn keep(
        &mut self,
        image: u32,
        size: ImageSize,
        bytes: usize,
        read: impl FnOnce() -> Vec<u8>,
    ) -> Result<(), String> {
        let ImageSize { width, height } = size;
        let sides = 1..=MAX_AREA as u32;
        if !sides.contains(&width) || !sides.contains(&height) {
            return Err(format!(
                "an image is 1 to {MAX_AREA} pixels each way, not {width}x{height}"
            ));
        }
        if bytes != (width * height * 4) as usize {
            return Err(format!(
                "{bytes} bytes for a {width}x{height} image (4 bytes a pixel)"
            ));
        }
        let others = self.0.iter().filter(|(other, _)| **other != image);
        if others.map(|(_, kept)| size_of(kept)).sum::<usize>() + bytes > MAX_IMAGES {
            return Err(format!("images take at most {} MiB in all", MAX_IMAGES >> 20));
        }
        // (The one before goes first, to have room for this one.)
        self.0.remove(&image);
        let mut pixmap = Pixmap::new(width as u16, height as u16);
        let (to, _) = pixmap.data_as_u8_slice_mut().as_chunks_mut::<4>();
        for (to, from) in to.iter_mut().zip(read().as_chunks::<4>().0) {
            *to = [from[0], from[1], from[2], 255];
        }
        self.0.insert(image, Arc::new(pixmap));
        Ok(())
    }

    /// The image `image`, which has to have the size of `place`.
    fn at(&self, image: u32, place: &Rect) -> Result<Image, String> {
        let Some(kept) = self.0.get(&image) else {
            return Err(format!("there is no image {image}"));
        };
        let (width, height) = (i32::from(kept.width()), i32::from(kept.height()));
        if (width, height) != (place.width, place.height) {
            return Err(format!(
                "image {image} is {width}x{height}, not {}x{}",
                place.width, place.height
            ));
        }
        Ok(Image {
            image: ImageSource::Pixmap(kept.clone()),
            sampler: Default::default(),
        }
        .with_quality(ImageQuality::Low))
    }
}

/// The pixels of `area`, with `shapes` in it.
fn draw(area: Rect, shapes: Vec<Shape>) -> Result<Pixmap, String> {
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
        for shape in shapes {
            match shape {
                Shape::Fill(fill) => {
                    ctx.set_paint(paint(fill.colour));
                    let rect = krect(&fill.place);
                    if fill.radius == 0 {
                        ctx.fill_rect(&rect);
                    } else {
                        let rounded = RoundedRect::from_rect(rect, f64::from(fill.radius));
                        ctx.fill_path(&rounded.to_path(0.1));
                    }
                }
                Shape::Text(text) => {
                    check_text(&text.text)?;
                    check_font(text.font)?;
                    let at = (f64::from(text.x), f64::from(text.y));
                    fonts.text(&mut ctx, &text.text, at, text.font, text.colour);
                }
                Shape::Image(img) => {
                    let place = img.place;
                    let image = IMAGES.with_borrow(|images| images.at(img.image, &place))?;
                    // The image's own pixels, moved to its place.
                    let at = Affine::translate((f64::from(place.x), f64::from(place.y)));
                    ctx.set_transform(origin * at);
                    ctx.set_paint(image);
                    ctx.fill_rect(&KRect::new(
                        0.0,
                        0.0,
                        f64::from(place.width),
                        f64::from(place.height),
                    ));
                    ctx.set_transform(origin);
                }
                Shape::Clip(rect) => {
                    ctx.push_clip_layer(&krect(&rect).to_path(0.1));
                    clips += 1;
                }
                Shape::Unclip => {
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

    fn keep(image: u32, size: ImageSize, pixels: &SharedBuffer) -> Result<(), String> {
        let bytes = pixels.size();
        let read = || pixels.read(0, bytes);
        IMAGES.with_borrow_mut(|images| images.keep(image, size, bytes as usize, read))
    }

    fn forget(image: u32) -> Result<(), String> {
        IMAGES.with_borrow_mut(|images| images.0.remove(&image));
        Ok(())
    }

    fn draw(area: Rect, shapes: Vec<Shape>, into: &SharedBuffer) -> Result<(), String> {
        let pixmap = draw(area, shapes)?;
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

    fn drawn(area: Rect, shapes: Vec<Shape>) -> Result<Vec<u8>, String> {
        Ok(draw(area, shapes)?.data_as_u8_slice().to_vec())
    }

    fn keep(image: u32, width: u32, height: u32, pixels: Vec<u8>) -> Result<(), String> {
        let size = ImageSize { width, height };
        IMAGES.with_borrow_mut(|images| images.keep(image, size, pixels.len(), || pixels))
    }

    fn shown(image: u32, place: Rect) -> Shape {
        Shape::Image(exports::squire::paint::paint::ShapeImage { place, image })
    }

    #[test]
    fn fills_clips_and_images_land_in_the_area() {
        let mut img = Vec::new();
        for _ in 0..4 * 4 {
            img.extend([0x10, 0x20, 0x30, 0]);
        }
        keep(3, 4, 4, img).unwrap();
        // The area is at (100, 50): shapes are in the same coordinates.
        let pixels = drawn(
            rect(100, 50, 40, 30),
            vec![
                Shape::Fill(exports::squire::paint::paint::ShapeFill {
                    place: rect(100, 50, 40, 30),
                    radius: 0,
                    colour: RED,
                }),
                Shape::Clip(rect(100, 50, 10, 10)),
                Shape::Fill(exports::squire::paint::paint::ShapeFill {
                    place: rect(100, 50, 20, 20),
                    radius: 0,
                    colour: Colour {
                        red: 0,
                        green: 0xff,
                        blue: 0,
                    },
                }),
                Shape::Unclip,
                shown(3, rect(130, 70, 4, 4)),
            ],
        )
        .unwrap();
        assert_eq!(pixels.len(), 40 * 30 * 4);
        assert_eq!(at(&pixels, 40, 5, 5), [0, 0xff, 0, 255]);
        assert_eq!(at(&pixels, 40, 15, 5), [0xd0, 0x30, 0x30, 255]);
        assert_eq!(at(&pixels, 40, 31, 21), [0x10, 0x20, 0x30, 255]);
        assert_eq!(at(&pixels, 40, 35, 21), [0xd0, 0x30, 0x30, 255]);
    }

    #[test]
    fn text_has_room_and_ink() {
        let size = Paint::measure("Clicked 0 times".into(), FONT).unwrap();
        assert!(size.width > 50 && size.height > 10, "{size:?}");
        assert!(Paint::measure(String::new(), FONT).unwrap().height == size.height);
        let pixels = drawn(
            rect(0, 0, size.width, size.height),
            vec![Shape::Text(exports::squire::paint::paint::ShapeText {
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
        )
        .unwrap();
        // Text on nothing: dark pixels where its glyphs are.
        let ink = pixels.as_chunks::<4>().0.iter().filter(|p| p[3] > 0x80).count();
        assert!(ink > 50, "{ink} pixels of ink");
    }

    #[test]
    fn bad_calls_are_errors() {
        assert!(drawn(rect(0, 0, 0, 5), vec![]).is_err());
        assert!(drawn(rect(0, 0, 5, 5), vec![Shape::Unclip]).is_err());
        assert!(drawn(rect(0, 0, 5, 5), vec![Shape::Clip(rect(0, 0, 1, 1))]).is_err());
        assert!(drawn(rect(0, 0, 5, 5), vec![shown(1, rect(0, 0, 2, 2))]).is_err());
        assert!(Paint::measure("x".into(), Font { size: 0, bold: false }).is_err());
    }

    #[test]
    fn images_stay_until_they_are_forgotten() {
        assert!(keep(1, 2, 2, vec![0; 15]).is_err());
        assert!(keep(1, 0, 2, vec![]).is_err());
        assert!(keep(1, 1, MAX_AREA as u32 + 1, vec![0; 16388]).is_err());
        for shade in [0x40, 0x80] {
            keep(1, 2, 2, vec![shade; 16]).unwrap();
            for _ in 0..2 {
                let pixels = drawn(rect(0, 0, 2, 2), vec![shown(1, rect(0, 0, 2, 2))]).unwrap();
                assert_eq!(at(&pixels, 2, 1, 1), [shade, shade, shade, 255]);
            }
        }
        assert!(drawn(rect(0, 0, 2, 2), vec![shown(1, rect(0, 0, 2, 1))]).is_err());
        // Two of 16 MiB are all there is room for, but not with the first.
        let big = || vec![0; 16 << 20];
        keep(2, 2048, 2048, big()).unwrap();
        assert!(keep(3, 2048, 2048, big()).is_err());
        Paint::forget(1).unwrap();
        assert!(drawn(rect(0, 0, 2, 2), vec![shown(1, rect(0, 0, 2, 2))]).is_err());
        keep(3, 2048, 2048, big()).unwrap();
        // One can take its own place.
        keep(3, 2048, 2048, big()).unwrap();
    }
}
