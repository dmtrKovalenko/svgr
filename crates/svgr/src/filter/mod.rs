// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at http://mozilla.org/MPL/2.0/.

use crate::blit::FastDrawPixmap;
use std::rc::Rc;

use rgb::{FromSlice, RGBA8};
use tiny_skia::IntRect;
use usvgr::{ApproxEqUlps, ApproxZeroUlps};

mod box_blur;
mod color_matrix;
mod component_transfer;
mod composite;
mod convolve_matrix;
mod displacement_map;
mod iir_blur;
mod lighting;
mod morphology;
mod turbulence;

// TODO: apply single primitive filters in-place

/// An image reference.
///
/// Image pixels should be stored in RGBA order.
///
/// Some filters will require premultipled channels, some not.
/// See specific filter documentation for details.
#[derive(Clone, Copy)]
pub struct ImageRef<'a> {
    data: &'a [RGBA8],
    width: u32,
    height: u32,
}

impl<'a> ImageRef<'a> {
    /// Creates a new image reference.
    ///
    /// Doesn't clone the provided data.
    #[inline]
    pub fn new(width: u32, height: u32, data: &'a [RGBA8]) -> Self {
        ImageRef {
            data,
            width,
            height,
        }
    }

    #[inline]
    fn alpha_at(&self, x: u32, y: u32) -> i16 {
        self.data[(self.width * y + x) as usize].a as i16
    }
}

/// A mutable `ImageRef` variant.
pub struct ImageRefMut<'a> {
    data: &'a mut [RGBA8],
    width: u32,
    height: u32,
}

impl<'a> ImageRefMut<'a> {
    /// Creates a new mutable image reference.
    ///
    /// Doesn't clone the provided data.
    #[inline]
    pub fn new(width: u32, height: u32, data: &'a mut [RGBA8]) -> Self {
        ImageRefMut {
            data,
            width,
            height,
        }
    }

    #[inline]
    fn pixel_at(&self, x: u32, y: u32) -> RGBA8 {
        self.data[(self.width * y + x) as usize]
    }

    #[inline]
    fn pixel_at_mut(&mut self, x: u32, y: u32) -> &mut RGBA8 {
        &mut self.data[(self.width * y + x) as usize]
    }
}

#[derive(Debug)]
pub(crate) enum Error {
    InvalidRegion,
    NoResults,
}

trait PixmapExt: Sized {
    fn copy_region(&self, region: IntRect) -> Result<tiny_skia::Pixmap, Error>;
    fn clear(&mut self);
    fn into_srgb(&mut self);
    fn into_linear_rgb(&mut self);
}

impl PixmapExt for tiny_skia::Pixmap {
    fn copy_region(&self, region: IntRect) -> Result<tiny_skia::Pixmap, Error> {
        let rect = IntRect::from_xywh(region.x(), region.y(), region.width(), region.height())
            .ok_or(Error::InvalidRegion)?;
        self.clone_rect(rect).ok_or(Error::InvalidRegion)
    }

    fn clear(&mut self) {
        self.fill(tiny_skia::Color::TRANSPARENT);
    }

    fn into_srgb(&mut self) {
        convert_premultiplied(self.data_mut().as_rgba_mut(), &TO_SRGB);
    }

    fn into_linear_rgb(&mut self) {
        convert_premultiplied(self.data_mut().as_rgba_mut(), &TO_LINEAR);
    }
}

/// Each direction has only 256 x 256 possible (alpha, channel) pairs.
type PremultipliedTable = [[u8; 256]; 256];

static TO_LINEAR: std::sync::LazyLock<PremultipliedTable> =
    std::sync::LazyLock::new(|| premultiplied_table(SRGB_TO_LINEAR_RGB_TABLE));
static TO_SRGB: std::sync::LazyLock<PremultipliedTable> =
    std::sync::LazyLock::new(|| premultiplied_table(LINEAR_RGB_TO_SRGB_TABLE));

fn premultiplied_table(table: &[u8; 256]) -> PremultipliedTable {
    let mut result = [[0; 256]; 256];
    for (alpha, row) in result.iter_mut().enumerate().skip(1) {
        let a = alpha as f32 / 255.0;
        for (c, out) in row.iter_mut().enumerate() {
            let demultiplied = (c as f32 / a + 0.5) as u8;
            *out = (table[demultiplied as usize] as f32 * a + 0.5) as u8;
        }
    }
    result
}

fn convert_premultiplied(data: &mut [RGBA8], table: &PremultipliedTable) {
    for p in data {
        let row = &table[p.a as usize];
        p.r = row[p.r as usize];
        p.g = row[p.g as usize];
        p.b = row[p.b as usize];
    }
}

/// Multiplies provided pixels alpha.
fn multiply_alpha(data: &mut [RGBA8]) {
    for p in data {
        let a = p.a as f32 / 255.0;
        p.b = (p.b as f32 * a + 0.5) as u8;
        p.g = (p.g as f32 * a + 0.5) as u8;
        p.r = (p.r as f32 * a + 0.5) as u8;
    }
}

/// Demultiplies provided pixels alpha.
fn demultiply_alpha(data: &mut [RGBA8]) {
    for p in data {
        let a = p.a as f32 / 255.0;
        p.b = (p.b as f32 / a + 0.5) as u8;
        p.g = (p.g as f32 / a + 0.5) as u8;
        p.r = (p.r as f32 / a + 0.5) as u8;
    }
}

/// Precomputed sRGB to LinearRGB table.
///
/// Since we are storing the result in `u8`, there is no need to compute those
/// values each time. Mainly because it's very expensive.
///
/// ```text
/// if (C_srgb <= 0.04045)
///     C_lin = C_srgb / 12.92;
///  else
///     C_lin = pow((C_srgb + 0.055) / 1.055, 2.4);
/// ```
///
/// Thanks to librsvg for the idea.
#[rustfmt::skip]
const SRGB_TO_LINEAR_RGB_TABLE: &[u8; 256] = &[
    0,   0,   0,   0,   0,   0,  0,    1,   1,   1,   1,   1,   1,   1,   1,   1,
    1,   1,   2,   2,   2,   2,  2,    2,   2,   2,   3,   3,   3,   3,   3,   3,
    4,   4,   4,   4,   4,   5,  5,    5,   5,   6,   6,   6,   6,   7,   7,   7,
    8,   8,   8,   8,   9,   9,  9,   10,  10,  10,  11,  11,  12,  12,  12,  13,
    13,  13,  14,  14,  15,  15,  16,  16,  17,  17,  17,  18,  18,  19,  19,  20,
    20,  21,  22,  22,  23,  23,  24,  24,  25,  25,  26,  27,  27,  28,  29,  29,
    30,  30,  31,  32,  32,  33,  34,  35,  35,  36,  37,  37,  38,  39,  40,  41,
    41,  42,  43,  44,  45,  45,  46,  47,  48,  49,  50,  51,  51,  52,  53,  54,
    55,  56,  57,  58,  59,  60,  61,  62,  63,  64,  65,  66,  67,  68,  69,  70,
    71,  72,  73,  74,  76,  77,  78,  79,  80,  81,  82,  84,  85,  86,  87,  88,
    90,  91,  92,  93,  95,  96,  97,  99, 100, 101, 103, 104, 105, 107, 108, 109,
    111, 112, 114, 115, 116, 118, 119, 121, 122, 124, 125, 127, 128, 130, 131, 133,
    134, 136, 138, 139, 141, 142, 144, 146, 147, 149, 151, 152, 154, 156, 157, 159,
    161, 163, 164, 166, 168, 170, 171, 173, 175, 177, 179, 181, 183, 184, 186, 188,
    190, 192, 194, 196, 198, 200, 202, 204, 206, 208, 210, 212, 214, 216, 218, 220,
    222, 224, 226, 229, 231, 233, 235, 237, 239, 242, 244, 246, 248, 250, 253, 255,
];

/// Precomputed LinearRGB to sRGB table.
///
/// Since we are storing the result in `u8`, there is no need to compute those
/// values each time. Mainly because it's very expensive.
///
/// ```text
/// if (C_lin <= 0.0031308)
///     C_srgb = C_lin * 12.92;
/// else
///     C_srgb = 1.055 * pow(C_lin, 1.0 / 2.4) - 0.055;
/// ```
///
/// Thanks to librsvg for the idea.
#[rustfmt::skip]
const LINEAR_RGB_TO_SRGB_TABLE: &[u8; 256] = &[
    0,  13,  22,  28,  34,  38,  42,  46,  50,  53,  56,  59,  61,  64,  66,  69,
    71,  73,  75,  77,  79,  81,  83,  85,  86,  88,  90,  92,  93,  95,  96,  98,
    99, 101, 102, 104, 105, 106, 108, 109, 110, 112, 113, 114, 115, 117, 118, 119,
    120, 121, 122, 124, 125, 126, 127, 128, 129, 130, 131, 132, 133, 134, 135, 136,
    137, 138, 139, 140, 141, 142, 143, 144, 145, 146, 147, 148, 148, 149, 150, 151,
    152, 153, 154, 155, 155, 156, 157, 158, 159, 159, 160, 161, 162, 163, 163, 164,
    165, 166, 167, 167, 168, 169, 170, 170, 171, 172, 173, 173, 174, 175, 175, 176,
    177, 178, 178, 179, 180, 180, 181, 182, 182, 183, 184, 185, 185, 186, 187, 187,
    188, 189, 189, 190, 190, 191, 192, 192, 193, 194, 194, 195, 196, 196, 197, 197,
    198, 199, 199, 200, 200, 201, 202, 202, 203, 203, 204, 205, 205, 206, 206, 207,
    208, 208, 209, 209, 210, 210, 211, 212, 212, 213, 213, 214, 214, 215, 215, 216,
    216, 217, 218, 218, 219, 219, 220, 220, 221, 221, 222, 222, 223, 223, 224, 224,
    225, 226, 226, 227, 227, 228, 228, 229, 229, 230, 230, 231, 231, 232, 232, 233,
    233, 234, 234, 235, 235, 236, 236, 237, 237, 238, 238, 238, 239, 239, 240, 240,
    241, 241, 242, 242, 243, 243, 244, 244, 245, 245, 246, 246, 246, 247, 247, 248,
    248, 249, 249, 250, 250, 251, 251, 251, 252, 252, 253, 253, 254, 254, 255, 255,
];

/// Converts input pixel from sRGB into LinearRGB.
///
/// Provided pixels should have an **unpremultiplied alpha**.
///
/// RGB channels order of the input image doesn't matter, but alpha channel must be the last one.
#[cfg_attr(not(test), allow(dead_code))]
fn into_linear_rgb(data: &mut [RGBA8]) {
    for p in data {
        p.r = SRGB_TO_LINEAR_RGB_TABLE[p.r as usize];
        p.g = SRGB_TO_LINEAR_RGB_TABLE[p.g as usize];
        p.b = SRGB_TO_LINEAR_RGB_TABLE[p.b as usize];
    }
}

/// Converts input pixel from LinearRGB into sRGB.
///
/// Provided pixels should have an **unpremultiplied alpha**.
///
/// RGB channels order of the input image doesn't matter, but alpha channel must be the last one.
#[cfg_attr(not(test), allow(dead_code))]
fn from_linear_rgb(data: &mut [RGBA8]) {
    for p in data {
        p.r = LINEAR_RGB_TO_SRGB_TABLE[p.r as usize];
        p.g = LINEAR_RGB_TO_SRGB_TABLE[p.g as usize];
        p.b = LINEAR_RGB_TO_SRGB_TABLE[p.b as usize];
    }
}

// TODO: https://github.com/rust-lang/rust/issues/44095
#[inline]
fn f32_bound(min: f32, val: f32, max: f32) -> f32 {
    debug_assert!(min.is_finite());
    debug_assert!(max.is_finite());

    if val > max {
        max
    } else if val >= min {
        val
    } else {
        // Catches `val < min` as well as a NaN `val`.
        min
    }
}

#[derive(Clone)]
struct Image {
    /// Filter primitive result.
    ///
    /// All images have the same size which is equal to the current filter region.
    image: Rc<tiny_skia::Pixmap>,

    /// Image's region that has actual data.
    ///
    /// Region is in global coordinates and not in `image` one.
    ///
    /// Image's content outside this region will be transparent/cleared.
    ///
    /// Currently used only for `feTile`.
    region: IntRect,

    /// The current color space.
    color_space: usvgr::filter::ColorInterpolation,
}

impl Image {
    fn from_image(
        image: tiny_skia::Pixmap,
        color_space: usvgr::filter::ColorInterpolation,
    ) -> Self {
        let (w, h) = (image.width(), image.height());
        Image {
            image: Rc::new(image),
            region: IntRect::from_xywh(0, 0, w, h).unwrap(),
            color_space,
        }
    }

    fn into_color_space(
        self,
        color_space: usvgr::filter::ColorInterpolation,
    ) -> Result<Self, Error> {
        if color_space != self.color_space {
            let region = self.region;

            let mut image = self.take()?;

            match color_space {
                usvgr::filter::ColorInterpolation::SRGB => image.into_srgb(),
                usvgr::filter::ColorInterpolation::LinearRGB => image.into_linear_rgb(),
            }

            Ok(Image {
                image: Rc::new(image),
                region,
                color_space,
            })
        } else {
            Ok(self)
        }
    }

    fn take(self) -> Result<tiny_skia::Pixmap, Error> {
        match Rc::try_unwrap(self.image) {
            Ok(v) => Ok(v),
            Err(v) => Ok((*v).clone()),
        }
    }

    fn width(&self) -> u32 {
        self.image.width()
    }

    fn height(&self) -> u32 {
        self.image.height()
    }

    fn as_ref(&self) -> &tiny_skia::Pixmap {
        &self.image
    }
}

/// Removes the color of transparent pixels, like blending onto a transparent pixmap does.
/// A filter that makes such a pixel visible would show it.
fn clear_transparent(pixmap: &mut tiny_skia::Pixmap) {
    for p in pixmap.data_mut().as_rgba_mut() {
        let visible = if p.a == 0 { 0 } else { 255 };
        p.r &= visible;
        p.g &= visible;
        p.b &= visible;
    }
}

/// A pixmap of the size of `region` that holds `image`, the first layer of a primitive
/// that draws its inputs on top of each other. The buffer of an image that nothing else
/// reads is taken as it is, otherwise the image is copied: both are cheaper than
/// blending it onto a new transparent pixmap.
fn first_layer(
    image: Image,
    region: IntRect,
    pixmap_pool: &crate::cache::PixmapPool,
) -> Result<tiny_skia::Pixmap, Error> {
    if image.width() == region.width() && image.height() == region.height() {
        let mut pixmap = image.take()?;
        clear_transparent(&mut pixmap);
        return Ok(pixmap);
    }

    let mut pixmap = pixmap_pool
        .take_or_allocate(region.width(), region.height())
        .ok_or(Error::NoResults)?;
    pixmap.fast_draw_pixmap(
        0,
        0,
        image.as_ref().as_ref(),
        &tiny_skia::PixmapPaint::default(),
        tiny_skia::Transform::identity(),
        None,
    );
    Ok(pixmap)
}

struct FilterResult {
    name: String,
    image: Image,
}

pub fn apply(
    filter: &usvgr::filter::Filter,
    ts: tiny_skia::Transform,
    source: &mut tiny_skia::Pixmap,
    cache: &mut crate::cache::SvgrCache,
    pixmap_pool: &crate::cache::PixmapPool,
) {
    let result = apply_inner(filter, ts, source, cache, pixmap_pool);
    let result = result.and_then(|image| apply_to_canvas(image, source));

    // Clear on error.
    if result.is_err() {
        source.fill(tiny_skia::Color::TRANSPARENT);
    }

    match result {
        Ok(_) => {}
        Err(Error::InvalidRegion) => {
            log::warn!("Filter has an invalid region.");
        }
        Err(Error::NoResults) => {}
    }
}

fn apply_inner(
    filter: &usvgr::filter::Filter,
    ts: usvgr::Transform,
    source: &mut tiny_skia::Pixmap,
    cache: &mut crate::cache::SvgrCache,
    pixmap_pool: &crate::cache::PixmapPool,
) -> Result<Image, Error> {
    let region = filter
        .rect()
        .transform(ts)
        .map(|r| r.to_int_rect())
        .ok_or(Error::InvalidRegion)?;

    // The source pixmap is clamped to `max_bbox` in `render_group`, so the filter
    // region (derived directly from the unclamped filter rect) can be larger than
    // the buffer we actually render into.
    let source_rect =
        IntRect::from_xywh(0, 0, source.width(), source.height()).ok_or(Error::InvalidRegion)?;
    let region = crate::geom::fit_to_rect(region, source_rect).ok_or(Error::InvalidRegion)?;

    let mut results: Vec<FilterResult> = Vec::new();

    for primitive in filter.primitives() {
        let mut subregion = primitive
            .rect()
            .transform(ts)
            .map(|r| r.to_int_rect())
            .ok_or(Error::InvalidRegion)?;

        // `feOffset` inherits its region from the input.
        if let usvgr::filter::Kind::Offset(ref fe) = primitive.kind() {
            if let usvgr::filter::Input::Reference(ref name) = fe.input() {
                if let Some(res) = results.iter().rev().find(|v| v.name == *name) {
                    subregion = res.image.region;
                }
            }
        }

        let cs = primitive.color_interpolation();

        let mut result = match primitive.kind() {
            usvgr::filter::Kind::Blend(ref fe) => {
                let input1 = get_input(fe.input1(), region, source, &results)?;
                let input2 = get_input(fe.input2(), region, source, &results)?;
                apply_blend(fe, cs, region, input1, input2, pixmap_pool)
            }
            usvgr::filter::Kind::DropShadow(ref fe) => {
                let input = get_input(fe.input(), region, source, &results)?;
                apply_drop_shadow(fe, cs, ts, input, pixmap_pool)
            }
            usvgr::filter::Kind::Flood(ref fe) => apply_flood(fe, region, pixmap_pool),
            usvgr::filter::Kind::GaussianBlur(ref fe) => {
                let input = get_input(fe.input(), region, source, &results)?;
                apply_blur(fe, cs, ts, input)
            }
            usvgr::filter::Kind::Offset(ref fe) => {
                let input = get_input(fe.input(), region, source, &results)?;
                apply_offset(fe, ts, input, pixmap_pool)
            }
            usvgr::filter::Kind::Composite(ref fe) => {
                let input1 = get_input(fe.input1(), region, source, &results)?;
                let input2 = get_input(fe.input2(), region, source, &results)?;
                apply_composite(fe, cs, region, input1, input2, pixmap_pool)
            }
            usvgr::filter::Kind::Merge(ref fe) => {
                apply_merge(fe, cs, region, source, &results, pixmap_pool)
            }
            usvgr::filter::Kind::Tile(ref fe) => {
                let input = get_input(fe.input(), region, source, &results)?;
                apply_tile(input, region, pixmap_pool)
            }
            usvgr::filter::Kind::Image(ref fe) => {
                apply_image(fe, region, subregion, ts, cache, pixmap_pool)
            }
            usvgr::filter::Kind::ComponentTransfer(ref fe) => {
                let input = get_input(fe.input(), region, source, &results)?;
                apply_component_transfer(fe, cs, input)
            }
            usvgr::filter::Kind::ColorMatrix(ref fe) => {
                let input = get_input(fe.input(), region, source, &results)?;
                apply_color_matrix(fe, cs, input)
            }
            usvgr::filter::Kind::ConvolveMatrix(ref fe) => {
                let input = get_input(fe.input(), region, source, &results)?;
                apply_convolve_matrix(fe, cs, input)
            }
            usvgr::filter::Kind::Morphology(ref fe) => {
                let input = get_input(fe.input(), region, source, &results)?;
                apply_morphology(fe, cs, ts, input)
            }
            usvgr::filter::Kind::DisplacementMap(ref fe) => {
                let input1 = get_input(fe.input1(), region, source, &results)?;
                let input2 = get_input(fe.input2(), region, source, &results)?;
                apply_displacement_map(fe, region, cs, ts, input1, input2, pixmap_pool)
            }
            usvgr::filter::Kind::Turbulence(ref fe) => {
                apply_turbulence(fe, region, cs, ts, pixmap_pool)
            }
            usvgr::filter::Kind::DiffuseLighting(ref fe) => {
                let input = get_input(fe.input(), region, source, &results)?;
                apply_diffuse_lighting(fe, region, cs, ts, input, pixmap_pool)
            }
            usvgr::filter::Kind::SpecularLighting(ref fe) => {
                let input = get_input(fe.input(), region, source, &results)?;
                apply_specular_lighting(fe, region, cs, ts, input, pixmap_pool)
            }
        }?;

        let fills_region = result.width() == region.width() && result.height() == region.height();
        if subregion != region && fills_region && subregion.contains(&region) {
            // Nothing in the allocated buffer needs clearing. Retain the
            // original primitive region for subsequent feTile/feOffset.
            result.region = subregion;
        } else if subregion != region {
            // Clip result.

            // TODO: explain
            let subregion2 = if let usvgr::filter::Kind::Offset(..) = primitive.kind() {
                // We do not support clipping on feOffset.
                region.translate_to(0, 0)
            } else {
                subregion.translate(-region.x(), -region.y())
            }
            .unwrap();

            let color_space = result.color_space;

            let pixmap = {
                // This is cropping by clearing the pixels outside the region.
                let mut paint = tiny_skia::Paint::default();
                paint.set_color(tiny_skia::Color::BLACK);
                paint.blend_mode = tiny_skia::BlendMode::Clear;

                let mut pixmap = result.take()?;
                let w = pixmap.width() as f32;
                let h = pixmap.height() as f32;

                if let Some(rect) = tiny_skia::Rect::from_xywh(0.0, 0.0, w, subregion2.y() as f32) {
                    pixmap.fill_rect(rect, &paint, tiny_skia::Transform::identity(), None);
                }

                if let Some(rect) = tiny_skia::Rect::from_xywh(0.0, 0.0, subregion2.x() as f32, h) {
                    pixmap.fill_rect(rect, &paint, tiny_skia::Transform::identity(), None);
                }

                if let Some(rect) = tiny_skia::Rect::from_xywh(subregion2.right() as f32, 0.0, w, h)
                {
                    pixmap.fill_rect(rect, &paint, tiny_skia::Transform::identity(), None);
                }

                if let Some(rect) =
                    tiny_skia::Rect::from_xywh(0.0, subregion2.bottom() as f32, w, h)
                {
                    pixmap.fill_rect(rect, &paint, tiny_skia::Transform::identity(), None);
                }

                pixmap
            };

            result = Image {
                image: Rc::new(pixmap),
                region: subregion,
                color_space,
            };
        }

        results.push(FilterResult {
            name: primitive.result().to_string(),
            image: result,
        });
    }

    if let Some(res) = results.pop() {
        Ok(res.image)
    } else {
        Err(Error::NoResults)
    }
}

fn get_input(
    input: &usvgr::filter::Input,
    region: IntRect,
    source: &tiny_skia::Pixmap,
    results: &[FilterResult],
) -> Result<Image, Error> {
    match input {
        usvgr::filter::Input::SourceGraphic => {
            let image = source.clone();

            Ok(Image {
                image: Rc::new(image),
                region,
                color_space: usvgr::filter::ColorInterpolation::SRGB,
            })
        }
        usvgr::filter::Input::SourceAlpha => {
            let mut image = source.clone();
            // Set RGB to black. Keep alpha as is.
            for p in image.data_mut().as_rgba_mut() {
                p.r = 0;
                p.g = 0;
                p.b = 0;
            }

            Ok(Image {
                image: Rc::new(image),
                region,
                color_space: usvgr::filter::ColorInterpolation::SRGB,
            })
        }
        usvgr::filter::Input::Reference(ref name) => {
            if let Some(v) = results.iter().rev().find(|v| v.name == *name) {
                Ok(v.image.clone())
            } else {
                // Technically unreachable.
                log::warn!("Unknown filter primitive reference '{}'.", name);
                get_input(
                    &usvgr::filter::Input::SourceGraphic,
                    region,
                    source,
                    results,
                )
            }
        }
    }
}

trait PixmapToImageRef<'a> {
    fn as_image_ref(&'a self) -> ImageRef<'a>;
    fn as_image_ref_mut(&'a mut self) -> ImageRefMut<'a>;
}

impl<'a> PixmapToImageRef<'a> for tiny_skia::Pixmap {
    fn as_image_ref(&'a self) -> ImageRef<'a> {
        ImageRef::new(self.width(), self.height(), self.data().as_rgba())
    }

    fn as_image_ref_mut(&'a mut self) -> ImageRefMut<'a> {
        ImageRefMut::new(self.width(), self.height(), self.data_mut().as_rgba_mut())
    }
}

fn apply_drop_shadow(
    fe: &usvgr::filter::DropShadow,
    cs: usvgr::filter::ColorInterpolation,
    ts: usvgr::Transform,
    input: Image,
    pixmap_pool: &crate::cache::PixmapPool,
) -> Result<Image, Error> {
    let (dx, dy) = match scale_coordinates(fe.dx(), fe.dy(), ts) {
        Some(v) => v,
        None => return Ok(input),
    };

    let mut pixmap = pixmap_pool
        .take_or_allocate(input.width(), input.height())
        .ok_or(Error::NoResults)?;
    let input_pixmap = input.into_color_space(cs)?.take()?;
    let mut shadow_pixmap = input_pixmap.clone();

    if let Some((std_dx, std_dy, use_box_blur)) =
        resolve_std_dev(fe.std_dev_x().get(), fe.std_dev_y().get(), ts)
    {
        if use_box_blur {
            box_blur::apply(std_dx, std_dy, shadow_pixmap.as_image_ref_mut(), true);
        } else {
            iir_blur::apply(std_dx, std_dy, shadow_pixmap.as_image_ref_mut());
        }
    }

    // flood
    let color = tiny_skia::Color::from_rgba8(
        fe.color().red,
        fe.color().green,
        fe.color().blue,
        fe.opacity().to_u8(),
    );
    for p in shadow_pixmap.pixels_mut() {
        let mut color = color;
        color.apply_opacity(p.alpha() as f32 / 255.0);
        *p = color.premultiply().to_color_u8();
    }

    match cs {
        usvgr::filter::ColorInterpolation::SRGB => shadow_pixmap.into_srgb(),
        usvgr::filter::ColorInterpolation::LinearRGB => shadow_pixmap.into_linear_rgb(),
    }

    pixmap.fast_draw_pixmap(
        dx as i32,
        dy as i32,
        shadow_pixmap.as_ref(),
        &tiny_skia::PixmapPaint::default(),
        tiny_skia::Transform::identity(),
        None,
    );

    pixmap.fast_draw_pixmap(
        0,
        0,
        input_pixmap.as_ref(),
        &tiny_skia::PixmapPaint::default(),
        tiny_skia::Transform::identity(),
        None,
    );

    Ok(Image::from_image(pixmap, cs))
}

fn apply_blur(
    fe: &usvgr::filter::GaussianBlur,
    cs: usvgr::filter::ColorInterpolation,
    ts: usvgr::Transform,
    input: Image,
) -> Result<Image, Error> {
    let (std_dx, std_dy, use_box_blur) =
        match resolve_std_dev(fe.std_dev_x().get(), fe.std_dev_y().get(), ts) {
            Some(v) => v,
            None => return Ok(input),
        };

    let mut pixmap = input.into_color_space(cs)?.take()?;

    if use_box_blur {
        box_blur::apply(
            std_dx,
            std_dy,
            pixmap.as_image_ref_mut(),
            matches!(fe.input(), usvgr::filter::Input::SourceAlpha),
        );
    } else {
        iir_blur::apply(std_dx, std_dy, pixmap.as_image_ref_mut());
    }

    Ok(Image::from_image(pixmap, cs))
}

fn apply_offset(
    fe: &usvgr::filter::Offset,
    ts: usvgr::Transform,
    input: Image,
    pixmap_pool: &crate::cache::PixmapPool,
) -> Result<Image, Error> {
    let (dx, dy) = match scale_coordinates(fe.dx(), fe.dy(), ts) {
        Some(v) => v,
        None => return Ok(input),
    };

    if dx.approx_zero_ulps(4) && dy.approx_zero_ulps(4) {
        return Ok(input);
    }

    let mut pixmap = pixmap_pool
        .take_or_allocate(input.width(), input.height())
        .ok_or(Error::NoResults)?;

    pixmap.fast_draw_pixmap(
        dx as i32,
        dy as i32,
        input.as_ref().as_ref(),
        &tiny_skia::PixmapPaint::default(),
        tiny_skia::Transform::identity(),
        None,
    );

    Ok(Image::from_image(pixmap, input.color_space))
}

fn apply_blend(
    fe: &usvgr::filter::Blend,
    cs: usvgr::filter::ColorInterpolation,
    region: IntRect,
    input1: Image,
    input2: Image,
    pixmap_pool: &crate::cache::PixmapPool,
) -> Result<Image, Error> {
    let input1 = input1.into_color_space(cs)?;
    let input2 = input2.into_color_space(cs)?;

    let mut pixmap = first_layer(input2, region, pixmap_pool)?;

    pixmap.fast_draw_pixmap(
        0,
        0,
        input1.as_ref().as_ref(),
        &tiny_skia::PixmapPaint {
            blend_mode: crate::render::convert_blend_mode(fe.mode()),
            ..tiny_skia::PixmapPaint::default()
        },
        tiny_skia::Transform::identity(),
        None,
    );

    Ok(Image::from_image(pixmap, cs))
}

fn apply_composite(
    fe: &usvgr::filter::Composite,
    cs: usvgr::filter::ColorInterpolation,
    region: IntRect,
    input1: Image,
    input2: Image,
    pixmap_pool: &crate::cache::PixmapPool,
) -> Result<Image, Error> {
    use usvgr::filter::CompositeOperator as Operator;

    let input1 = input1.into_color_space(cs)?;
    // Source-in and source-out need only the second input's alpha.
    // Color space conversion of the mask cannot affect that channel.
    if matches!(fe.operator(), Operator::In | Operator::Out)
        && input1.width() == region.width()
        && input1.height() == region.height()
        && input2.width() == region.width()
        && input2.height() == region.height()
    {
        let mut pixels = input1.take()?;
        let invert = if matches!(fe.operator(), Operator::Out) {
            255
        } else {
            0
        };
        for (src, mask) in pixels
            .data_mut()
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(input2.as_ref().data().as_chunks::<4>().0)
        {
            let alpha = u32::from(mask[3] ^ invert);
            for ch in src {
                *ch = crate::blit::div255(u32::from(*ch) * alpha) as u8;
            }
        }
        return Ok(Image::from_image(pixels, cs));
    }
    let input2 = input2.into_color_space(cs)?;

    let mut pixmap = pixmap_pool
        .take_or_allocate(region.width(), region.height())
        .ok_or(Error::NoResults)?;

    if let Operator::Arithmetic { k1, k2, k3, k4 } = fe.operator() {
        let pixmap1 = input1.take()?;
        let pixmap2 = input2.take()?;

        composite::arithmetic(
            k1,
            k2,
            k3,
            k4,
            pixmap1.as_image_ref(),
            pixmap2.as_image_ref(),
            pixmap.as_image_ref_mut(),
        );

        return Ok(Image::from_image(pixmap, cs));
    }

    pixmap.fast_draw_pixmap(
        0,
        0,
        input2.as_ref().as_ref(),
        &tiny_skia::PixmapPaint::default(),
        tiny_skia::Transform::identity(),
        None,
    );

    let blend_mode = match fe.operator() {
        Operator::Over => tiny_skia::BlendMode::SourceOver,
        Operator::In => tiny_skia::BlendMode::SourceIn,
        Operator::Out => tiny_skia::BlendMode::SourceOut,
        Operator::Atop => tiny_skia::BlendMode::SourceAtop,
        Operator::Xor => tiny_skia::BlendMode::Xor,
        Operator::Arithmetic { .. } => tiny_skia::BlendMode::SourceOver,
    };

    pixmap.fast_draw_pixmap(
        0,
        0,
        input1.as_ref().as_ref(),
        &tiny_skia::PixmapPaint {
            blend_mode,
            ..tiny_skia::PixmapPaint::default()
        },
        tiny_skia::Transform::identity(),
        None,
    );

    Ok(Image::from_image(pixmap, cs))
}

fn apply_merge(
    fe: &usvgr::filter::Merge,
    cs: usvgr::filter::ColorInterpolation,
    region: IntRect,
    source: &tiny_skia::Pixmap,
    results: &[FilterResult],
    pixmap_pool: &crate::cache::PixmapPool,
) -> Result<Image, Error> {
    let mut inputs = fe.inputs().iter();
    let mut pixmap = match inputs.next() {
        Some(input) => {
            let input = get_input(input, region, source, results)?;
            first_layer(input.into_color_space(cs)?, region, pixmap_pool)?
        }
        None => pixmap_pool
            .take_or_allocate(region.width(), region.height())
            .ok_or(Error::NoResults)?,
    };

    for input in inputs {
        let input = get_input(input, region, source, results)?;
        let input = input.into_color_space(cs)?;
        pixmap.fast_draw_pixmap(
            0,
            0,
            input.as_ref().as_ref(),
            &tiny_skia::PixmapPaint::default(),
            tiny_skia::Transform::identity(),
            None,
        );
    }

    Ok(Image::from_image(pixmap, cs))
}

fn apply_flood(
    fe: &usvgr::filter::Flood,
    region: IntRect,
    pixmap_pool: &crate::cache::PixmapPool,
) -> Result<Image, Error> {
    let c = fe.color();

    let mut pixmap = pixmap_pool
        .take_or_allocate(region.width(), region.height())
        .ok_or(Error::NoResults)?;
    pixmap.fill(tiny_skia::Color::from_rgba8(
        c.red,
        c.green,
        c.blue,
        fe.opacity().to_u8(),
    ));

    Ok(Image::from_image(
        pixmap,
        usvgr::filter::ColorInterpolation::SRGB,
    ))
}

fn apply_tile(
    input: Image,
    region: IntRect,
    pixmap_pool: &crate::cache::PixmapPool,
) -> Result<Image, Error> {
    let subregion = input.region.translate(-region.x(), -region.y()).unwrap();

    let tile_pixmap = input.image.copy_region(subregion)?;
    let mut paint = tiny_skia::Paint::default();
    paint.shader = tiny_skia::Pattern::new(
        tile_pixmap.as_ref(),
        tiny_skia::SpreadMode::Repeat,
        tiny_skia::FilterQuality::Bicubic,
        1.0,
        tiny_skia::Transform::from_translate(subregion.x() as f32, subregion.y() as f32),
    );

    let mut pixmap = pixmap_pool
        .take_or_allocate(region.width(), region.height())
        .ok_or(Error::NoResults)?;
    let rect = tiny_skia::Rect::from_xywh(0.0, 0.0, region.width() as f32, region.height() as f32)
        .unwrap();
    pixmap.fill_rect(rect, &paint, tiny_skia::Transform::identity(), None);

    Ok(Image::from_image(
        pixmap,
        usvgr::filter::ColorInterpolation::SRGB,
    ))
}

fn apply_image(
    fe: &usvgr::filter::Image,
    region: IntRect,
    subregion: IntRect,
    ts: usvgr::Transform,
    cache: &mut crate::cache::SvgrCache,
    pixmap_pool: &crate::cache::PixmapPool,
) -> Result<Image, Error> {
    let mut pixmap = pixmap_pool
        .take_or_allocate(region.width(), region.height())
        .ok_or(Error::NoResults)?;

    match fe.data() {
        usvgr::filter::ImageKind::Image(ref kind) => {
            let dx = (subregion.x() - region.x()) as f32;
            let dy = (subregion.y() - region.y()) as f32;
            let transform = tiny_skia::Transform::from_translate(dx, dy);

            let view_box = usvgr::ViewBox {
                rect: subregion
                    .translate_to(0, 0)
                    .unwrap()
                    .to_rect()
                    .to_non_zero_rect()
                    .unwrap(),
                aspect: fe.aspect(),
            };

            crate::image::render_inner(
                kind,
                view_box,
                transform,
                fe.rendering_mode(),
                &mut pixmap.as_mut(),
                cache,
                pixmap_pool,
            );
        }
        usvgr::filter::ImageKind::Use(ref node) => {
            let (sx, sy) = ts.get_scale();

            let transform = tiny_skia::Transform::from_row(
                sx,
                0.0,
                0.0,
                sy,
                subregion.x() as f32,
                subregion.y() as f32,
            );

            let ctx = crate::render::Context {
                max_bbox: tiny_skia::IntRect::from_xywh(0, 0, region.width(), region.height())
                    .unwrap(),
            };

            crate::render::render_nodes(
                node,
                &ctx,
                transform,
                &mut pixmap.as_mut(),
                cache,
                pixmap_pool,
            );
        }
    }

    Ok(Image::from_image(
        pixmap,
        usvgr::filter::ColorInterpolation::SRGB,
    ))
}

fn apply_component_transfer(
    fe: &usvgr::filter::ComponentTransfer,
    cs: usvgr::filter::ColorInterpolation,
    input: Image,
) -> Result<Image, Error> {
    let mut pixmap = input.into_color_space(cs)?.take()?;

    demultiply_alpha(pixmap.data_mut().as_rgba_mut());
    component_transfer::apply(fe, pixmap.as_image_ref_mut());
    multiply_alpha(pixmap.data_mut().as_rgba_mut());

    Ok(Image::from_image(pixmap, cs))
}

fn apply_color_matrix(
    fe: &usvgr::filter::ColorMatrix,
    cs: usvgr::filter::ColorInterpolation,
    input: Image,
) -> Result<Image, Error> {
    let mut pixmap = input.into_color_space(cs)?.take()?;

    // SVG glow and shadow matrices often use only the input alpha. Evaluate
    // all possible outputs once, with the same color rounding as the slow path.
    if let usvgr::filter::ColorMatrixKind::Matrix(m) = fe.kind() {
        if pixmap.data().len() >= 4 * 256
            && m.as_chunks::<5>().0.iter().all(|row| row[..3] == [0.0; 3])
        {
            let mut colors = std::array::from_fn::<_, 256, _>(|i| RGBA8::new(0, 0, 0, i as u8));
            color_matrix::apply(fe.kind(), ImageRefMut::new(256, 1, &mut colors));
            multiply_alpha(&mut colors);
            for pixel in pixmap.data_mut().as_rgba_mut() {
                *pixel = colors[pixel.a as usize];
            }
            return Ok(Image::from_image(pixmap, cs));
        }
    }

    demultiply_alpha(pixmap.data_mut().as_rgba_mut());
    color_matrix::apply(fe.kind(), pixmap.as_image_ref_mut());
    multiply_alpha(pixmap.data_mut().as_rgba_mut());

    Ok(Image::from_image(pixmap, cs))
}

fn apply_convolve_matrix(
    fe: &usvgr::filter::ConvolveMatrix,
    cs: usvgr::filter::ColorInterpolation,
    input: Image,
) -> Result<Image, Error> {
    let mut pixmap = input.into_color_space(cs)?.take()?;

    if fe.preserve_alpha() {
        demultiply_alpha(pixmap.data_mut().as_rgba_mut());
    }

    convolve_matrix::apply(fe, pixmap.as_image_ref_mut());

    Ok(Image::from_image(pixmap, cs))
}

fn apply_morphology(
    fe: &usvgr::filter::Morphology,
    cs: usvgr::filter::ColorInterpolation,
    ts: usvgr::Transform,
    input: Image,
) -> Result<Image, Error> {
    let mut pixmap = input.into_color_space(cs)?.take()?;

    let (rx, ry) = match scale_coordinates(fe.radius_x().get(), fe.radius_y().get(), ts) {
        Some(v) => v,
        None => return Ok(Image::from_image(pixmap, cs)),
    };

    if !(rx > 0.0 && ry > 0.0) {
        pixmap.clear();
        return Ok(Image::from_image(pixmap, cs));
    }

    morphology::apply(fe.operator(), rx, ry, pixmap.as_image_ref_mut());

    Ok(Image::from_image(pixmap, cs))
}

fn apply_displacement_map(
    fe: &usvgr::filter::DisplacementMap,
    region: IntRect,
    cs: usvgr::filter::ColorInterpolation,
    ts: usvgr::Transform,
    input1: Image,
    input2: Image,
    pixmap_pool: &crate::cache::PixmapPool,
) -> Result<Image, Error> {
    let pixmap1 = input1.into_color_space(cs)?.take()?;
    let mut pixmap2 = input2.into_color_space(cs)?.take()?;

    // The displacement map must be read using non-premultiplied color values.
    demultiply_alpha(pixmap2.data_mut().as_rgba_mut());

    let mut pixmap = pixmap_pool
        .take_or_allocate(region.width(), region.height())
        .ok_or(Error::NoResults)?;

    // `scale` is in user units, convert it into pixels.
    let (sx, sy) = match scale_coordinates(fe.scale(), fe.scale(), ts) {
        Some(v) => v,
        None => return Ok(Image::from_image(pixmap1, cs)),
    };

    displacement_map::apply(
        fe,
        sx,
        sy,
        pixmap1.as_image_ref(),
        pixmap2.as_image_ref(),
        pixmap.as_image_ref_mut(),
    );

    Ok(Image::from_image(pixmap, cs))
}

fn apply_turbulence(
    fe: &usvgr::filter::Turbulence,
    region: IntRect,
    cs: usvgr::filter::ColorInterpolation,
    ts: usvgr::Transform,
    pixmap_pool: &crate::cache::PixmapPool,
) -> Result<Image, Error> {
    let mut pixmap = pixmap_pool
        .take_or_allocate(region.width(), region.height())
        .ok_or(Error::NoResults)?;

    let (sx, sy) = ts.get_scale();
    if sx.approx_zero_ulps(4) || sy.approx_zero_ulps(4) {
        return Ok(Image::from_image(pixmap, cs));
    }

    turbulence::apply(
        region.x() as f64 - ts.tx as f64,
        region.y() as f64 - ts.ty as f64,
        sx as f64,
        sy as f64,
        fe.base_frequency_x().get() as f64,
        fe.base_frequency_y().get() as f64,
        fe.num_octaves(),
        fe.seed(),
        fe.stitch_tiles(),
        fe.kind() == usvgr::filter::TurbulenceKind::FractalNoise,
        pixmap.as_image_ref_mut(),
    );

    multiply_alpha(pixmap.data_mut().as_rgba_mut());

    Ok(Image::from_image(pixmap, cs))
}

fn apply_diffuse_lighting(
    fe: &usvgr::filter::DiffuseLighting,
    region: IntRect,
    cs: usvgr::filter::ColorInterpolation,
    ts: usvgr::Transform,
    input: Image,
    pixmap_pool: &crate::cache::PixmapPool,
) -> Result<Image, Error> {
    let mut pixmap = pixmap_pool
        .take_or_allocate(region.width(), region.height())
        .ok_or(Error::NoResults)?;

    let light_source = transform_light_source(fe.light_source(), region, ts);

    lighting::diffuse_lighting(
        fe,
        light_source,
        input.as_ref().as_image_ref(),
        pixmap.as_image_ref_mut(),
    );

    Ok(Image::from_image(pixmap, cs))
}

fn apply_specular_lighting(
    fe: &usvgr::filter::SpecularLighting,
    region: IntRect,
    cs: usvgr::filter::ColorInterpolation,
    ts: usvgr::Transform,
    input: Image,
    pixmap_pool: &crate::cache::PixmapPool,
) -> Result<Image, Error> {
    let mut pixmap = pixmap_pool
        .take_or_allocate(region.width(), region.height())
        .ok_or(Error::NoResults)?;

    let light_source = transform_light_source(fe.light_source(), region, ts);

    lighting::specular_lighting(
        fe,
        light_source,
        input.as_ref().as_image_ref(),
        pixmap.as_image_ref_mut(),
    );

    Ok(Image::from_image(pixmap, cs))
}

// TODO: do not modify LightSource
fn transform_light_source(
    mut source: usvgr::filter::LightSource,
    region: IntRect,
    ts: usvgr::Transform,
) -> usvgr::filter::LightSource {
    use std::f32::consts::SQRT_2;
    use usvgr::filter::LightSource;

    match source {
        LightSource::DistantLight(..) => {}
        LightSource::PointLight(ref mut light) => {
            let mut point = tiny_skia::Point::from_xy(light.x, light.y);
            ts.map_point(&mut point);
            light.x = point.x - region.x() as f32;
            light.y = point.y - region.y() as f32;
            light.z = light.z * (ts.sx * ts.sx + ts.sy * ts.sy).sqrt() / SQRT_2;
        }
        LightSource::SpotLight(ref mut light) => {
            let sz = (ts.sx * ts.sx + ts.sy * ts.sy).sqrt() / SQRT_2;

            let mut point = tiny_skia::Point::from_xy(light.x, light.y);
            ts.map_point(&mut point);
            light.x = point.x - region.x() as f32;
            light.y = point.y - region.y() as f32;
            light.z *= sz;

            let mut point = tiny_skia::Point::from_xy(light.points_at_x, light.points_at_y);
            ts.map_point(&mut point);
            light.points_at_x = point.x - region.x() as f32;
            light.points_at_y = point.y - region.y() as f32;
            light.points_at_z *= sz;
        }
    }

    source
}

fn apply_to_canvas(input: Image, pixmap: &mut tiny_skia::Pixmap) -> Result<(), Error> {
    let input = input.into_color_space(usvgr::filter::ColorInterpolation::SRGB)?;

    // Most results already have the right dimensions and uniquely own their
    // buffer. Move it instead of clearing and compositing an entire canvas.
    if input.width() == pixmap.width() && input.height() == pixmap.height() {
        *pixmap = input.take()?;
        clear_transparent(pixmap);
        return Ok(());
    }
    pixmap.fill(tiny_skia::Color::TRANSPARENT);
    pixmap.fast_draw_pixmap(
        0,
        0,
        input.as_ref().as_ref(),
        &tiny_skia::PixmapPaint::default(),
        tiny_skia::Transform::identity(),
        None,
    );

    Ok(())
}

/// Conservative reach of all intermediates of a filter that preserves
/// transparent black. A box blur has finite support. Adding the radii of
/// *all* passes also covers filter graphs with branches. Unbounded sources,
/// IIR filters, custom primitive regions and unknown operations opt out.
pub(crate) fn padding(filter: &usvgr::filter::Filter, ts: usvgr::Transform) -> Option<(i32, i32)> {
    use usvgr::filter::{ColorMatrixKind, CompositeOperator, Kind};

    // Pure blur layers may be cached across fractional translations. Keep
    // their unclipped region so eligibility for that cache stays unchanged.
    if filter
        .primitives()
        .iter()
        .all(|p| matches!(p.kind(), Kind::GaussianBlur(_)))
    {
        return None;
    }
    let (mut x, mut y) = (0i32, 0i32);
    for primitive in filter.primitives() {
        if primitive.rect() != filter.rect() {
            return None;
        }
        match primitive.kind() {
            Kind::GaussianBlur(fe) => {
                if let Some((sx, sy, boxed)) =
                    resolve_std_dev(fe.std_dev_x().get(), fe.std_dev_y().get(), ts)
                {
                    if !boxed {
                        return None;
                    }
                    x = x.checked_add(box_blur::radius(sx as f32)?)?;
                    y = y.checked_add(box_blur::radius(sy as f32)?)?;
                }
            }
            Kind::Offset(fe) if fe.dx() == 0.0 && fe.dy() == 0.0 => {}
            Kind::Flood(fe) if fe.opacity().get() == 0.0 => {}
            Kind::ColorMatrix(fe) => {
                if matches!(fe.kind(), ColorMatrixKind::Matrix(m) if m[19] != 0.0) {
                    return None;
                }
            }
            Kind::Composite(fe)
                if !matches!(fe.operator(), CompositeOperator::Arithmetic { .. }) => {}
            Kind::Blend(_) | Kind::Merge(_) => {}
            _ => return None,
        }
    }
    Some((x, y))
}

/// Calculates Gaussian blur sigmas for the current world transform.
///
/// If the last flag is set, then a box blur should be used. Or IIR otherwise.
fn resolve_std_dev(std_dx: f32, std_dy: f32, ts: usvgr::Transform) -> Option<(f64, f64, bool)> {
    let (mut std_dx, mut std_dy) = scale_coordinates(std_dx, std_dy, ts)?;

    // 'A negative value or a value of zero disables the effect of the given filter primitive
    // (i.e., the result is the filter input image).'
    if std_dx.approx_eq_ulps(&0.0, 4) && std_dy.approx_eq_ulps(&0.0, 4) {
        return None;
    }

    // Ignore tiny sigmas. In case of IIR blur it can lead to a transparent image.
    if std_dx < 0.05 {
        std_dx = 0.0;
    }

    if std_dy < 0.05 {
        std_dy = 0.0;
    }

    const BLUR_SIGMA_THRESHOLD: f32 = 2.0;
    // Check that the current feGaussianBlur filter can be applied using a box blur.
    let box_blur = std_dx >= BLUR_SIGMA_THRESHOLD || std_dy >= BLUR_SIGMA_THRESHOLD;

    Some((std_dx as f64, std_dy as f64, box_blur))
}

fn scale_coordinates(x: f32, y: f32, ts: usvgr::Transform) -> Option<(f32, f32)> {
    let (sx, sy) = ts.get_scale();
    Some((x * sx, y * sy))
}

#[cfg(test)]
mod color_space_tests {
    use super::*;

    #[test]
    fn fused_conversion_matches_separate_passes() {
        let mut pixels = Vec::new();
        for a in 0..=255u8 {
            for c in 0..=255 {
                pixels.push(RGBA8::new(c, 255 - c, c / 3, a));
            }
        }
        // invalid premultiplied values must behave the same too
        pixels.push(RGBA8::new(200, 10, 0, 0));
        pixels.push(RGBA8::new(255, 255, 255, 3));

        for (fused_table, separate) in [
            (&*TO_LINEAR, into_linear_rgb as fn(&mut [RGBA8])),
            (&*TO_SRGB, from_linear_rgb as fn(&mut [RGBA8])),
        ] {
            let mut expected = pixels.clone();
            demultiply_alpha(&mut expected);
            separate(&mut expected);
            multiply_alpha(&mut expected);

            let mut actual = pixels.clone();
            convert_premultiplied(&mut actual, fused_table);
            assert_eq!(expected, actual);
        }
    }
}
