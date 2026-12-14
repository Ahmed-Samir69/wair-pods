//! Liquid glass for the main window's cards (the C# app's liquidGL): each card holds an effect
//! slot (`ui::glass`) that this compositor paints with rune-fx's lens: the colour field behind it
//! refracted through a bevelled slab, frosted, with a rim light, a veil that keeps the text
//! readable and a soft shadow. The slot reads a copy of what was drawn before it.

use rune::compose::{Compositor, DeviceKey, Frame};
use rune::render::{EffectPhase, EffectSite, KIND_EFFECT};
use rune_fx::{Fx, FxFrame, FxLayer, FxOptions, FxRenderer, FxSlot, LensParams, Shape, rgb};

use crate::State;

/// `El::effect` mark of a glass card; `effect_data[0]` is 1 on the dark theme.
pub const LENS: u32 = 0x4C;

/// The card glass: a shallow bevel that bends the colour field at the edges, enough frost to
/// soften it, and a veil of the card colour so text on it keeps its contrast.
fn lens(dark: bool) -> LensParams {
    LensParams {
        bevel: 16.0,
        depth: 14.0,
        dispersion: 0.1,
        magnification: 1.0,
        frost: 0.6,
        frost_sigma: 22.0,
        shadow: if dark { 0.4 } else { 0.22 },
        rim: if dark { 1.0 } else { 1.4 },
        tint: if dark { rgb(0x2a2e38) } else { rgb(0xffffff) },
        veil: if dark { 0.55 } else { 0.5 },
        ..Default::default()
    }
}

struct FxCache {
    device_key: DeviceKey,
    format: wgpu::TextureFormat,
    fx: FxRenderer,
}

#[derive(Default)]
pub struct Gfx {
    fx: Option<FxCache>,
}

impl Compositor<State> for Gfx {
    fn release_gpu(&mut self) { self.fx = None; }

    fn render(&mut self, f: &mut Frame<'_, State>) {
        let (device, queue, size) = (f.device, f.queue, f.size);
        let t = f.rt.t as f32;
        let mut at: Vec<u32> = Vec::new();
        let mut layers: Vec<FxLayer> = Vec::new();
        let mut placements: Vec<FxSlot> = Vec::new();
        {
            let paint = f.rt.paint_buffers_mut();
            for (n, i) in paint.instances.iter().enumerate() {
                if i.params[1] != KIND_EFFECT || paint.marks.get(n).copied() != Some(LENS) {
                    continue;
                }
                // Rects are in device pixels; the lens works in points at the slot's scale.
                let k = i.params[3];
                let [x, y, w, h] = i.rect.map(|v| v / k);
                let r = i.radii.iter().fold(0.0f32, |a, v| a.max(v.abs())) / k;
                at.push(n as u32);
                layers.push(Fx::lens(lens(i.uv[0] > 0.5)).on(Shape::rounded(x, y, w, h, r)).at(t));
                placements.push(FxSlot::default().scale(k).clip(i.clip, i.fade));
            }
        }
        let device_key = f.device_key();
        if self.fx.as_ref().is_none_or(|c| c.device_key != device_key || c.format != f.format) {
            let cache = f.pipeline_cache();
            let fx = FxRenderer::with_pipeline_cache(device, f.format, FxOptions { dither: true }, cache.as_ref());
            self.fx = Some(FxCache { device_key, format: f.format, fx });
        }
        let Some(cache) = self.fx.as_mut() else { return };
        let fx = &mut cache.fx;
        fx.add_format(device, f.ui.layer_format());
        fx.set_srgb_blend(f.srgb_blend());
        let frame = FxFrame { viewport: [size.0, size.1], scale: 1.0, layers: &layers, backdrop: None, sources: &[] };
        fx.prepare_with_encoder(device, queue, f.encoder, &frame, &placements);
        let clear = f.rt.clear_color();
        f.prepare_ui();
        f.ui.draw_with_backdrop(f.encoder, f.target, clear, &mut |phase, s: &EffectSite<'_>| {
            // Slots follow paint order, so both phases find the same layer.
            let Ok(k) = at.binary_search(&s.index) else { return };
            match phase {
                EffectPhase::Backdrop(enc) => {
                    if let Some(bd) = s.backdrop {
                        fx.blur_backdrop(device, queue, enc, bd, k);
                    }
                }
                EffectPhase::Draw(pass) => fx.draw_layer_in(pass, s.format, s.origin, k),
            }
        });
    }
}
