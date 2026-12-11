//! Shared test-only GPU setup.
//!
//! libtest has no runtime skip, so a missing adapter fails the test loudly
//! instead of reporting a green pass with zero assertions.

use std::sync::{Mutex, MutexGuard};

use crate::gpu::RenderError;
use crate::offscreen::OffscreenRenderer;

const NO_ADAPTER: &str = "SKIP: no adapter available for nova-render GPU tests. \
libtest cannot mark a runtime skip as ignored, so this test fails instead of \
passing with zero assertions. Run the GPU tests on a machine with an adapter.";

/// Process-wide lock serializing GPU/D3D11/wgpu device creation and execution
/// across parallel `cargo test` threads so drivers cannot deadlock under high
/// concurrent adapter/device init pressure.
static GPU_TEST_LOCK: Mutex<()> = Mutex::new(());

pub(crate) fn gpu_test_lock() -> MutexGuard<'static, ()> {
    GPU_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(crate) fn require_device() -> (wgpu::Device, wgpu::Queue) {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
    let adapter = match pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        ..Default::default()
    })) {
        Ok(adapter) => adapter,
        Err(_) => panic!("{NO_ADAPTER}"),
    };
    match pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        label: Some("nova-render-tests"),
        required_features: wgpu::Features::empty(),
        required_limits: wgpu::Limits::default(),
        ..Default::default()
    })) {
        Ok(pair) => pair,
        Err(error) => panic!("nova-render test device creation failed: {error}"),
    }
}

pub(crate) fn require_offscreen() -> OffscreenRenderer {
    match OffscreenRenderer::new() {
        Ok(renderer) => renderer,
        Err(RenderError::NoAdapter) => panic!("{NO_ADAPTER}"),
        Err(error) => panic!("offscreen test device creation failed: {error}"),
    }
}
