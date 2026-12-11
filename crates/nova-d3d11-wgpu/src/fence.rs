//! Shared D3D11/D3D12 fence used to order decoder writes against wgpu reads.

use std::sync::Arc;

use windows::core::{Interface, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, GENERIC_ALL, HANDLE};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11Device5, ID3D11DeviceContext, ID3D11DeviceContext4, ID3D11Fence,
    D3D11_FENCE_FLAG_SHARED,
};
use windows::Win32::Graphics::Direct3D12::{ID3D12Device, ID3D12Fence};

use crate::fence_state::FenceState;
use crate::BridgeError;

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
        // SAFETY: `device5` is a valid COM `ID3D11Device5` interface; `fence` is a valid out-pointer.
        unsafe {
            device5.CreateFence(0, D3D11_FENCE_FLAG_SHARED, &mut fence)?;
        }
        let fence = fence.ok_or(BridgeError::Unsupported("CreateFence returned no fence"))?;
        // GENERIC_ALL is the only access D3D12's OpenSharedHandle accepts.
        // SAFETY: `fence` was created with `D3D11_FENCE_FLAG_SHARED`; null name creates an unnamed
        // NT handle owned by this struct and closed in `Drop`.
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

    pub(crate) fn shared_handle(&self) -> HANDLE {
        self.handle
    }

    /// Signal a new decode value after the decoder's copy. `Flush` publishes the
    /// immediate context's queued work so a D3D12 queue wait can observe it.
    pub(crate) fn signal_decode_done(
        &self,
        context: &ID3D11DeviceContext,
    ) -> Result<u64, BridgeError> {
        let value = self.state.try_reserve_decode_signal()?;
        let context4 = context.cast::<ID3D11DeviceContext4>()?;
        // SAFETY: `context4` and `self.fence` belong to the same D3D11 device; `value` is strictly
        // greater than every previously signalled fence value.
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
        let value = self.state.try_gpu_wait_target()?;
        let context4 = context.cast::<ID3D11DeviceContext4>()?;
        // SAFETY: `context4` and `self.fence` belong to the same D3D11 device; `value` has already
        // been queued for signalling by the D3D12 consumer queue.
        unsafe { context4.Wait(&self.fence, value)? };
        self.state.mark_released(value);
        Ok(value)
    }

    pub(crate) fn open_d3d12(&self, device: &ID3D12Device) -> Result<ID3D12Fence, BridgeError> {
        let mut opened = None;
        // SAFETY: `self.handle` is a valid live NT handle exported with `GENERIC_ALL` from a
        // shared `ID3D11Fence` on the same adapter LUID; `OpenSharedHandle` duplicates its own
        // kernel reference and writes the resulting `ID3D12Fence` into `opened`.
        unsafe { device.OpenSharedHandle(self.handle, &mut opened)? };
        opened.ok_or(BridgeError::Unsupported(
            "OpenSharedHandle returned no D3D12 fence",
        ))
    }

    /// Test-only: reserve a decode value without signalling it, so a GPU wait
    /// on that value must block until [`Self::signal_next`] publishes a higher
    /// value.
    pub(crate) fn hold_decode(&self) -> Result<u64, BridgeError> {
        let value = self.state.try_reserve_decode_signal()?;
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
        // SAFETY: `context4` and `self.fence` belong to the same D3D11 device; `value` is strictly
        // monotonic.
        unsafe {
            context4.Signal(&self.fence, value)?;
            context.Flush();
        }
        Ok(value)
    }
}

impl Drop for D3d11Fence {
    fn drop(&mut self) {
        // SAFETY: `self.handle` is exclusively owned by this `D3d11Fence` and was returned by
        // `ID3D11Fence::CreateSharedHandle`; closing it once in `Drop` releases the NT handle.
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}
