//! A text system that never fails to find a family: an unknown family
//! resolves to the system UI font.
//!
//! GPUI's `TextSystem::resolve_font` panics when neither the requested family
//! nor any family of GPUI's built-in fallback stack (`.ZedMono`, `Helvetica`,
//! `Noto Sans`, `DejaVu Sans`, `Arial`, ...) is installed. Android phones ship
//! none of those (Roboto is the system font, and some vendors drop Noto Sans),
//! so a library that asks for a desktop family such as `DejaVu Sans Mono`,
//! even only to probe whether it is installed, would crash the app on the
//! first text layout. [`SystemFontFallback`] answers such a request with
//! `.SystemUIFont` (Roboto, see `AndroidPlatform::new`) and logs a warning.

use std::borrow::Cow;
use std::sync::Arc;

use anyhow::Result;
use gpui::{
    Bounds, DevicePixels, Font, FontId, FontMetrics, FontRun, GlyphId, Hsla, LineLayout,
    MissingGlyphSink, Pixels, PlatformTextSystem, RenderGlyphParams, Size, TextRenderingMode,
};
use gpui_wgpu::CosmicTextSystem;

/// The virtual family GPUI's text systems resolve to the platform font.
const SYSTEM_UI_FONT: &str = ".SystemUIFont";

/// Wraps [`CosmicTextSystem`] and resolves an unknown family to the system UI
/// font; everything else is passed through unchanged.
pub(crate) struct SystemFontFallback(pub(crate) Arc<CosmicTextSystem>);

impl PlatformTextSystem for SystemFontFallback {
    fn add_fonts(&self, fonts: Vec<Cow<'static, [u8]>>) -> Result<()> {
        self.0.add_fonts(fonts)
    }

    fn set_missing_glyph_sink(&self, sink: Option<Arc<dyn MissingGlyphSink>>) {
        self.0.set_missing_glyph_sink(sink)
    }

    fn all_font_names(&self) -> Vec<String> {
        self.0.all_font_names()
    }

    fn font_id(&self, descriptor: &Font) -> Result<FontId> {
        match self.0.font_id(descriptor) {
            Ok(font_id) => Ok(font_id),
            Err(error) if descriptor.family != SYSTEM_UI_FONT => {
                let mut system_font = descriptor.clone();
                system_font.family = SYSTEM_UI_FONT.into();
                match self.0.font_id(&system_font) {
                    Ok(font_id) => {
                        log::warn!(
                            "font family {:?} is not installed ({error:#}); using the system font",
                            descriptor.family
                        );
                        Ok(font_id)
                    }
                    Err(_) => Err(error),
                }
            }
            Err(error) => Err(error),
        }
    }

    fn prewarm_fonts(&self, font_ids: &[FontId]) {
        self.0.prewarm_fonts(font_ids)
    }

    fn font_metrics(&self, font_id: FontId) -> FontMetrics {
        self.0.font_metrics(font_id)
    }

    fn typographic_bounds(&self, font_id: FontId, glyph_id: GlyphId) -> Result<Bounds<f32>> {
        self.0.typographic_bounds(font_id, glyph_id)
    }

    fn advance(&self, font_id: FontId, glyph_id: GlyphId) -> Result<Size<f32>> {
        self.0.advance(font_id, glyph_id)
    }

    fn glyph_for_char(&self, font_id: FontId, ch: char) -> Option<GlyphId> {
        self.0.glyph_for_char(font_id, ch)
    }

    fn glyph_raster_bounds(&self, params: &RenderGlyphParams) -> Result<Bounds<DevicePixels>> {
        self.0.glyph_raster_bounds(params)
    }

    fn rasterize_glyph(
        &self,
        params: &RenderGlyphParams,
        raster_bounds: Bounds<DevicePixels>,
    ) -> Result<(Size<DevicePixels>, Vec<u8>)> {
        self.0.rasterize_glyph(params, raster_bounds)
    }

    fn layout_line(&self, text: &str, font_size: Pixels, runs: &[FontRun]) -> LineLayout {
        self.0.layout_line(text, font_size, runs)
    }

    fn recommended_rendering_mode(&self, font_id: FontId, font_size: Pixels) -> TextRenderingMode {
        self.0.recommended_rendering_mode(font_id, font_size)
    }

    fn glyph_dilation_for_color(&self, color: Hsla) -> u8 {
        self.0.glyph_dilation_for_color(color)
    }
}
