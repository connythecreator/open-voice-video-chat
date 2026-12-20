//! One headless wgpu device for the whole test process.
//!
//! The kittest harness creates its wgpu device on the first render. With the
//! default renderer every test thread builds its own Vulkan instance, and a
//! parallel run has crashed inside `libvulkan` while several instances were
//! created at the same time. This module builds one instance and device per
//! process and serialises renderer creation and rendering, so the loader is
//! only ever driven from one thread.

use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use egui::mutex::RwLock;
use egui::{Context, FullOutput, TexturesDelta};
use egui_kittest::wgpu::{WgpuTestRenderer, create_render_state, default_wgpu_setup};
use egui_kittest::{LazyRenderer, TestRenderer};
use egui_wgpu::{RenderState, Renderer, RendererOptions};

static DEVICE: OnceLock<RenderState> = OnceLock::new();
static RENDER: Mutex<()> = Mutex::new(());

/// A lazy renderer for a harness. Harnesses that never render never touch the
/// GPU, and every harness that does render reuses the shared device.
pub fn renderer() -> LazyRenderer {
    LazyRenderer::new(|| {
        let _guard = lock();
        SerialRenderer {
            inner: shared_renderer(),
        }
    })
}

struct SerialRenderer {
    inner: WgpuTestRenderer,
}

impl TestRenderer for SerialRenderer {
    fn handle_delta(&mut self, delta: &mut TexturesDelta) {
        let _guard = lock();
        self.inner.handle_delta(delta);
    }

    fn render(&mut self, ctx: &Context, output: &FullOutput) -> Result<image::RgbaImage, String> {
        let _guard = lock();
        self.inner.render(ctx, output)
    }
}

fn lock() -> MutexGuard<'static, ()> {
    RENDER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A fresh egui renderer on the process-wide device.
///
/// The renderer holds egui's texture map, so each harness needs its own. The
/// instance, adapter, device and queue are shared.
fn shared_renderer() -> WgpuTestRenderer {
    let shared = DEVICE
        .get_or_init(|| create_render_state(default_wgpu_setup(), RendererOptions::PREDICTABLE));
    WgpuTestRenderer::from_render_state(RenderState {
        adapter: shared.adapter.clone(),
        available_adapters: shared.available_adapters.clone(),
        instance: shared.instance.clone(),
        device: shared.device.clone(),
        queue: shared.queue.clone(),
        target_format: shared.target_format,
        renderer: Arc::new(RwLock::new(Renderer::new(
            &shared.device,
            shared.target_format,
            RendererOptions::PREDICTABLE,
        ))),
    })
}
