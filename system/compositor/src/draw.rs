//! Drawing windows: vello_cpu fills shapes and glyphs, parley shapes and
//! lays out text in Inter, which the compositor brings (`fonts/`, under
//! the SIL Open Font License). Everything that knows the renderer is in
//! this module.

use parley::fontique::{Blob, Collection, CollectionOptions};
use parley::{
    FontContext, FontFamily, FontFamilyName, FontWeight, Layout, LayoutContext, PositionedLayoutItem,
    StyleProperty,
};
use vello_cpu::color::{AlphaColor, Srgb};
use vello_cpu::kurbo::{Affine, Rect as KRect, RoundedRect, Shape};
use vello_cpu::{Glyph, Pixmap, RenderContext, Resources};

use crate::layout::{self, Kind, LaidOut, Tree};

const REGULAR: &[u8] = include_bytes!("../fonts/Inter-Regular.ttf");
const SEMIBOLD: &[u8] = include_bytes!("../fonts/Inter-SemiBold.ttf");

/// Text sizes, in pixels.
const TEXT_SIZE: f32 = 15.0;
const TITLE_SIZE: f32 = 14.0;

type Colour = AlphaColor<Srgb>;

const fn rgb(hex: u32) -> Colour {
    Colour::from_rgb8((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

const WINDOW: Colour = rgb(0xfbfaf7);
const EDGE: Colour = rgb(0x5f6873);
const TITLE_FOCUSED: Colour = rgb(0x3a5f8f);
const TITLE_FOCUSED_TEXT: Colour = rgb(0xffffff);
const TITLE: Colour = rgb(0xd6d3cc);
const TITLE_TEXT: Colour = rgb(0x45433f);
const TEXT: Colour = rgb(0x202020);
const BUTTON: Colour = rgb(0xe7e3da);
const BUTTON_PRESSED: Colour = rgb(0xc9c2b3);
const CONTROL_EDGE: Colour = rgb(0xa9a397);
const FIELD: Colour = rgb(0xffffff);
const CANVAS: Colour = rgb(0xffffff);

/// How text looks.
#[derive(Clone, Copy)]
struct Style {
    size: f32,
    bold: bool,
    colour: Colour,
}

/// Text in a window.
const BODY: Style = Style {
    size: TEXT_SIZE,
    bold: false,
    colour: TEXT,
};

/// The fonts, and what laying text out and drawing glyphs keep between
/// calls.
pub struct Fonts {
    fonts: FontContext,
    layouts: LayoutContext<()>,
    resources: Resources,
}

impl Fonts {
    pub fn new() -> Fonts {
        let mut collection = Collection::new(CollectionOptions {
            shared: false,
            system_fonts: false,
        });
        for font in [REGULAR, SEMIBOLD] {
            collection.register_fonts(Blob::new(std::sync::Arc::new(font)), None);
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
    fn lay_out(&mut self, text: &str, size: f32, bold: bool) -> Layout<()> {
        let mut builder = self.layouts.ranged_builder(&mut self.fonts, text, 1.0, true);
        builder.push_default(StyleProperty::FontFamily(FontFamily::Single(
            FontFamilyName::Named("Inter".into()),
        )));
        builder.push_default(StyleProperty::FontSize(size));
        if bold {
            builder.push_default(StyleProperty::FontWeight(FontWeight::new(600.0)));
        }
        let mut layout = builder.build(text);
        layout.break_all_lines(None);
        layout
    }

    /// How much room `text` takes on one line, in whole pixels.
    pub fn measure(&mut self, text: &str, bold: bool) -> (i32, i32) {
        let layout = self.lay_out(text, TEXT_SIZE, bold);
        // An empty line still has a line's height.
        let height = if text.is_empty() {
            self.lay_out(" ", TEXT_SIZE, bold).height()
        } else {
            layout.height()
        };
        (layout.width().ceil() as i32, height.ceil() as i32)
    }

    /// Draw `text` with its line's top left corner at `(x, y)`.
    fn text(&mut self, ctx: &mut RenderContext, text: &str, (x, y): (f64, f64), style: Style) {
        let layout = self.lay_out(text, style.size, style.bold);
        ctx.set_paint(style.colour);
        ctx.set_transform(Affine::translate((x, y)));
        for line in layout.lines() {
            for item in line.items() {
                let PositionedLayoutItem::GlyphRun(run) = item else {
                    continue;
                };
                let font = run.run().font();
                let glyphs = run.positioned_glyphs().map(|g| Glyph {
                    id: g.id,
                    x: g.x,
                    y: g.y,
                });
                let _ = ctx
                    .glyph_run(&mut self.resources, font)
                    .font_size(run.run().font_size())
                    .hint(true)
                    .fill_glyphs(glyphs);
            }
        }
        ctx.reset_transform();
    }

    /// A window: its title bar, its edge and its tree, as 4 bytes a
    /// pixel: red, green, blue, and one left at 255.
    pub fn window(
        &mut self,
        title: &str,
        tree: &Tree,
        focused: bool,
        focus: Option<usize>,
        pressed: Option<usize>,
    ) -> Vec<u8> {
        let (w, h) = (tree.width as u16, tree.height as u16);
        let mut ctx = RenderContext::new(w, h);
        let (wf, hf) = (f64::from(w), f64::from(h));
        // The edge, then the window inside it.
        ctx.set_paint(EDGE);
        ctx.fill_rect(&KRect::new(0.0, 0.0, wf, hf));
        ctx.set_paint(WINDOW);
        let b = f64::from(layout::BORDER);
        ctx.fill_rect(&KRect::new(b, b, wf - b, hf - b));
        // The title bar, its title centred.
        let bar = f64::from(layout::TITLE_HEIGHT);
        ctx.set_paint(if focused { TITLE_FOCUSED } else { TITLE });
        ctx.fill_rect(&KRect::new(b, b, wf - b, bar));
        let title_layout = self.lay_out(title, TITLE_SIZE, true);
        let (tw, th) = (f64::from(title_layout.width()), f64::from(title_layout.height()));
        let colour = if focused { TITLE_FOCUSED_TEXT } else { TITLE_TEXT };
        let style = Style {
            size: TITLE_SIZE,
            bold: true,
            colour,
        };
        self.text(
            &mut ctx,
            title,
            (((wf - tw) / 2.0).max(8.0), (bar - th) / 2.0),
            style,
        );

        // The tree, clipped to the window inside its edge.
        ctx.push_clip_layer(&KRect::new(b, bar, wf - b, hf - b).to_path(0.1));
        for (place, node) in tree.nodes.iter().enumerate() {
            self.node(&mut ctx, node, focus == Some(place), pressed == Some(place));
        }
        ctx.pop_layer();

        let mut pixmap = Pixmap::new(w, h);
        ctx.flush();
        ctx.render(&mut pixmap, &mut self.resources);
        let mut pixels = pixmap.data_as_u8_slice().to_vec();
        // Canvases are the app's own pixels.
        for node in &tree.nodes {
            blit_canvas(&mut pixels, tree.width, node);
        }
        pixels
    }

    fn node(&mut self, ctx: &mut RenderContext, node: &LaidOut, focused: bool, pressed: bool) {
        let r = node.rect;
        let (x, y, w, h) = (f64::from(r.x), f64::from(r.y), f64::from(r.w), f64::from(r.h));
        match &node.kind {
            Kind::Column | Kind::Row => {}
            Kind::Text(text) => self.text(ctx, text, (x, y), BODY),
            Kind::Button(label) => {
                let outer = RoundedRect::new(x, y, x + w, y + h, 6.0);
                let inner = RoundedRect::new(x + 1.0, y + 1.0, x + w - 1.0, y + h - 1.0, 5.0);
                ctx.set_paint(CONTROL_EDGE);
                ctx.fill_path(&outer.to_path(0.1));
                ctx.set_paint(if pressed { BUTTON_PRESSED } else { BUTTON });
                ctx.fill_path(&inner.to_path(0.1));
                let (mx, my) = layout::BUTTON_MARGIN;
                self.text(ctx, label, (x + f64::from(mx), y + f64::from(my)), BODY);
            }
            Kind::TextField { text, .. } => {
                let edge = if focused { 2.0 } else { 1.0 };
                let outer = RoundedRect::new(x, y, x + w, y + h, 4.0);
                let inner = RoundedRect::new(x + edge, y + edge, x + w - edge, y + h - edge, 3.0);
                ctx.set_paint(if focused { TITLE_FOCUSED } else { CONTROL_EDGE });
                ctx.fill_path(&outer.to_path(0.1));
                ctx.set_paint(FIELD);
                ctx.fill_path(&inner.to_path(0.1));
                let (mx, my) = layout::FIELD_MARGIN;
                let room = w - 2.0 * f64::from(mx);
                let width = f64::from(self.lay_out(text, TEXT_SIZE, false).width());
                // The end of the text, where typing goes, stays in view.
                let shift = (width - room).max(0.0);
                ctx.push_clip_layer(
                    &KRect::new(x + f64::from(mx) - 1.0, y, x + w - f64::from(mx) + 2.0, y + h).to_path(0.1),
                );
                let tx = x + f64::from(mx) - shift;
                self.text(ctx, text, (tx, y + f64::from(my)), BODY);
                if focused {
                    ctx.set_paint(TEXT);
                    let cx = (tx + width).round();
                    ctx.fill_rect(&KRect::new(
                        cx,
                        y + f64::from(my),
                        cx + 1.0,
                        y + h - f64::from(my),
                    ));
                }
                ctx.pop_layer();
            }
            Kind::Canvas { .. } => {
                ctx.set_paint(CANVAS);
                ctx.fill_rect(&KRect::new(x, y, x + w, y + h));
            }
        }
    }
}

/// Copy what the app painted on a canvas into its window's pixels (a
/// window `width` pixels wide), clipped to the window's inside.
pub fn blit_canvas(pixels: &mut [u8], width: i32, node: &LaidOut) {
    let Kind::Canvas {
        pixels: Some(painted),
    } = &node.kind
    else {
        return;
    };
    let height = pixels.len() as i32 / 4 / width.max(1);
    let r = node.rect;
    let left = r.x.max(layout::BORDER);
    let right = (r.x + r.w).min(width - layout::BORDER);
    if right <= left {
        return;
    }
    for row in 0..r.h {
        let y = r.y + row;
        if y < layout::TITLE_HEIGHT || y >= height - layout::BORDER {
            continue;
        }
        let from = ((row * r.w + (left - r.x)) * 4) as usize;
        let to = ((y * width + left) * 4) as usize;
        let len = ((right - left) * 4) as usize;
        pixels[to..to + len].copy_from_slice(&painted[from..from + len]);
        // The fourth byte is the app's to ignore: the screen's is 255.
        for alpha in pixels[to..to + len].iter_mut().skip(3).step_by(4) {
            *alpha = 255;
        }
    }
}
