//! Shared D3D11/D3D12 fence used to order decoder writes against wgpu reads.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use windows::core::{Interface, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, GENERIC_ALL, HANDLE};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11Device5, ID3D11DeviceContext, ID3D11DeviceContext4, ID3D11Fence,
    D3D11_FENCE_FLAG_SHARED,
};
use windows::Win32::Graphics::Direct3D12::{ID3D12Device, ID3D12Fence};

use crate::BridgeError;

/// Monotonic timeline shared by the decoder (D3D11) and the sampler (D3D12).
///
/// `decode` is the last value signalled after a decoder copy; `gpu` is the last
/// value signalled after wgpu sampling. `released` records the GPU value the
/// decoder has observed through [`D3d11Fence::wait_for_gpu`], so a decoder
/// write cannot start while the GPU still owns the surface.
pub(crate) struct FenceState {
    next: AtomicU64,
    decode: AtomicU64,
    gpu: AtomicU64,
    released: AtomicU64,
    gpu_active: AtomicBool,
}

impl FenceState {
    fn new() -> Self {
        Self {
            next: AtomicU64::new(0),
            decode: AtomicU64::new(0),
            gpu: AtomicU64::new(0),
            released: AtomicU64::new(0),
            gpu_active: AtomicBool::new(false),
        }
    }

    pub(crate) fn next_value(&self) -> u64 {
        self.next.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub(crate) fn publish_decode(&self, value: u64) {
        self.decode.store(value, Ordering::SeqCst);
    }

    pub(crate) fn publish_gpu(&self, value: u64) {
        self.gpu.store(value, Ordering::SeqCst);
    }

    pub(crate) fn last_decode(&self) -> Option<u64> {
        match self.decode.load(Ordering::SeqCst) {
            0 => None,
            value => Some(value),
        }
    }

    pub(crate) fn last_gpu(&self) -> Option<u64> {
        match self.gpu.load(Ordering::SeqCst) {
            0 => None,
            value => Some(value),
        }
    }

    /// The decoder may copy only after it has waited for the last GPU signal
    /// and no frame is currently sampling the surface.
    pub(crate) fn decoder_may_write(&self) -> bool {
        !self.gpu_active.load(Ordering::SeqCst)
            && self.gpu.load(Ordering::SeqCst) <= self.released.load(Ordering::SeqCst)
    }

    pub(crate) fn begin_gpu_frame(&self) {
        self.gpu_active.store(true, Ordering::SeqCst);
    }

    pub(crate) fn end_gpu_frame(&self) {
        self.gpu_active.store(false, Ordering::SeqCst);
    }

    pub(crate) fn mark_released(&self, value: u64) {
        self.released.store(value, Ordering::SeqCst);
    }
}

/// `D3d11Fence` created with `D3D11_FENCE_FLAG_SHARED` and exported as an NT
/// handle. The D3D12 consumer opens the same handle as `ID3D12Fence`.
pub(crate) struct D3d11Fence {
    fence: ID3D11Fence,
    handle: HANDLE,
    state: Arc<FenceState>,
}

impl D3d11Fence {
    pub(crate) fn new(device: &ID3D11Device) -> Result<Self, BridgeError> {
        let device5 = device.cast::<ID3D11Device5>()?;
        let mut fence: Option<ID3D11Fence> = None;
        unsafe {
            device5.CreateFence(0, D3D11_FENCE_FLAG_SHARED, &mut fence)?;
        }
        let fence = fence.ok_or(BridgeError::Unsupported("CreateFence returned no fence"))?;
        // GENERIC_ALL is the only access D3D12's OpenSharedHandle accepts.
        let handle = unsafe { fence.CreateSharedHandle(None, GENERIC_ALL.0, PCWSTR::null())? };
        Ok(Self {
            fence,
            handle,
            state: Arc::new(FenceState::new()),
        })
    }

    pub(crate) fn state(&self) -> Arc<FenceState> {
        Arc::clone(&self.state)
    }

    /// Signal a new decode value after the decoder's copy. `Flush` publishes the
    /// immediate context's queued work so a D3D12 queue wait can observe it.
    pub(crate) fn signal_decode_done(
        &self,
        context: &ID3D11DeviceContext,
    ) -> Result<u64, BridgeError> {
        if !self.state.decoder_may_write() {
            return Err(BridgeError::OutOfOrder(
                "decoder write before waiting for the previous GPU release",
            ));
        }
        let value = self.state.next_value();
        let context4 = context.cast::<ID3D11DeviceContext4>()?;
        unsafe {
            context4.Signal(&self.fence, value)?;
            context.Flush();
        }
        self.state.publish_decode(value);
        Ok(value)
    }

    /// Queue a GPU-side wait for the last wgpu signal, then record it as
    /// released. Decoder copies issued after this are ordered after sampling.
    pub(crate) fn wait_for_gpu(&self, context: &ID3D11DeviceContext) -> Result<u64, BridgeError> {
        let value = self.state.last_gpu().ok_or(BridgeError::OutOfOrder(
            "no GPU release has been signalled by the importer",
        ))?;
        let context4 = context.cast::<ID3D11DeviceContext4>()?;
        unsafe { context4.Wait(&self.fence, value)? };
        self.state.mark_released(value);
        Ok(value)
    }

    pub(crate) fn open_d3d12(&self, device: &ID3D12Device) -> Result<ID3D12Fence, BridgeError> {
        let mut opened = None;
        unsafe { device.OpenSharedHandle(self.handle, &mut opened)? };
        opened.ok_or(BridgeError::Unsupported(
            "OpenSharedHandle returned no D3D12 fence",
        ))
    }

    /// Test-only: reserve a decode value without signalling it, so a GPU wait
    /// on that value must block until [`Self::signal_next`] publishes a higher
    /// value.
    pub(crate) fn hold_decode(&self) -> Result<u64, BridgeError> {
        if !self.state.decoder_may_write() {
            return Err(BridgeError::OutOfOrder(
                "decoder write before waiting for the previous GPU release",
            ));
        }
        let value = self.state.next_value();
        self.state.publish_decode(value);
        Ok(value)
    }

    /// Test-only: signal a fresh, higher fence value. This releases a GPU wait
    /// parked by [`Self::hold_decode`] even though the held value itself is
    /// below an already-enqueued D3D12 signal (D3D11 requires monotonic
    /// signals).
    pub(crate) fn signal_next(&self, context: &ID3D11DeviceContext) -> Result<u64, BridgeError> {
        let value = self.state.next_value();
        let context4 = context.cast::<ID3D11DeviceContext4>()?;
        unsafe {
            context4.Signal(&self.fence, value)?;
            context.Flush();
        }
        Ok(value)
    }
}

impl Drop for D3d11Fence {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}
