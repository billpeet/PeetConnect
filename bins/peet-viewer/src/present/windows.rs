//! Direct3D presentation through DirectComposition.
//!
//! GPUI's Windows window has no redirection surface (`WS_EX_NOREDIRECTIONBITMAP`) and draws
//! via its own DirectComposition target, so ordinary child windows never appear inside it.
//! Instead we attach a second composition target to the same HWND, below GPUI's, holding one
//! visual whose content is a composition swap chain. GPUI leaves the video area transparent
//! and our frames show through; GPUI can still draw chrome over the video.
//!
//! Several sources (monitors, or one window) share the one swap chain: each visible source
//! gets its own converter whose output lands in that source's tile, and every present
//! composites the latest tile of each source into the back buffer. Decoded NV12 textures are converted by the video
//! processor on the GPU, so the display path never touches system memory.

use std::collections::HashMap;

use anyhow::{Context, Result};
use peet_capture::windows::D3dDevice;
use peet_codec::windows::{DecodedFrame, GpuConverter, MfH264Decoder};
use peet_codec::CodecError;
use peet_proto::SourceId;
use windows::core::Interface;
use windows::Win32::Foundation::{HANDLE, HWND, RECT, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D11::{ID3D11RenderTargetView, ID3D11Texture2D, D3D11_BOX};
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice, IDCompositionDevice, IDCompositionTarget, IDCompositionVisual,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIDevice, IDXGIFactory2, IDXGISwapChain2, DXGI_PRESENT, DXGI_SCALING_STRETCH,
    DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT,
    DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows::Win32::System::Threading::WaitForSingleObject;

use super::{layout, tiles, Edges, SharedTiles, SharedVideoArea, View};

/// An `HWND`, as a number so that threads can pass it around.
pub type NativeWindow = isize;

pub type Decoder = MfH264Decoder;

impl From<Edges> for RECT {
    fn from(e: Edges) -> Self {
        Self {
            left: e.left,
            top: e.top,
            right: e.right,
            bottom: e.bottom,
        }
    }
}

/// Per-source conversion state.
struct Slot {
    converter: GpuConverter,
    /// Most recent converted output, composited on every present.
    latest: Option<ID3D11Texture2D>,
    /// Destination within the swap chain.
    rect: Edges,
}

/// Presents decoded frames into a DirectComposition visual on a GPUI window.
pub struct Presenter {
    device: D3dDevice,
    comp: IDCompositionDevice,
    _target: IDCompositionTarget,
    visual: IDCompositionVisual,
    swapchain: IDXGISwapChain2,
    waitable: HANDLE,
    area: SharedVideoArea,
    tiles: SharedTiles,
    size: (u32, u32),
    offset: (i32, i32),
    slots: HashMap<SourceId, Slot>,
    /// Views (in order) the current layout was computed for.
    layout_for: Vec<View>,
    rects: HashMap<SourceId, Edges>,
    vsync: bool,
}

impl std::fmt::Debug for Presenter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Presenter")
            .field("size", &self.size)
            .field("offset", &self.offset)
            .field("views", &self.layout_for)
            .field("vsync", &self.vsync)
            .finish_non_exhaustive()
    }
}

impl Presenter {
    /// Attaches to a GPUI window, with a graphics device of its own.
    pub fn open(
        window: NativeWindow,
        area: SharedVideoArea,
        tiles: SharedTiles,
        vsync: bool,
    ) -> Result<Self> {
        let hwnd = HWND(window as *mut core::ffi::c_void);
        Self::new(D3dDevice::for_adapter(0)?, hwnd, area, tiles, vsync)
    }

    /// A decoder whose pictures this presenter takes.
    pub fn decoder(&self, width: u32, height: u32) -> Result<Decoder, CodecError> {
        MfH264Decoder::new(width, height, &self.device.device)
    }

    /// Nothing to do: the software decoder is the same component here.
    #[allow(clippy::unused_self, clippy::needless_pass_by_ref_mut)]
    pub fn decode_failed(&mut self) {}

    /// `hwnd` is the GPUI window. Can be called from any thread; the presenter then belongs to
    /// the calling thread.
    pub fn new(
        device: D3dDevice,
        hwnd: HWND,
        area: SharedVideoArea,
        tiles: SharedTiles,
        vsync: bool,
    ) -> Result<Self> {
        let initial = area.placement();
        let size = (
            initial.width.max(1).cast_unsigned(),
            initial.height.max(1).cast_unsigned(),
        );
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: size.0,
            Height: size.1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT
                .0
                .cast_unsigned(),
        };
        // SAFETY: plain COM calls on live objects; everything created is retained in `self`.
        let (comp, target, visual, swapchain, waitable) = unsafe {
            let dxgi_device: IDXGIDevice = device.device.cast()?;
            let comp: IDCompositionDevice = DCompositionCreateDevice(&dxgi_device)
                .context("creating DirectComposition device")?;
            // GPUI owns the topmost target; ours sits underneath and shows through the
            // transparent video area.
            let target = comp
                .CreateTargetForHwnd(hwnd, false)
                .context("creating composition target (is another one already attached?)")?;
            let visual = comp.CreateVisual()?;
            let factory: IDXGIFactory2 = device.adapter.GetParent()?;
            let swapchain = factory
                .CreateSwapChainForComposition(&device.device, &desc, None)
                .context("creating composition swap chain")?;
            let swapchain: IDXGISwapChain2 = swapchain.cast()?;
            swapchain.SetMaximumFrameLatency(1)?;
            let waitable = swapchain.GetFrameLatencyWaitableObject();
            visual.SetContent(&swapchain)?;
            visual.SetOffsetX2(initial.x as f32)?;
            visual.SetOffsetY2(initial.y as f32)?;
            target.SetRoot(&visual)?;
            comp.Commit()?;
            (comp, target, visual, swapchain, waitable)
        };
        tracing::info!(?initial, "composition presenter attached");
        Ok(Self {
            device,
            comp,
            _target: target,
            visual,
            swapchain,
            waitable,
            area,
            tiles,
            size,
            offset: (initial.x, initial.y),
            slots: HashMap::new(),
            layout_for: Vec::new(),
            rects: HashMap::new(),
            vsync,
        })
    }

    fn sync_placement(&mut self) -> Result<bool> {
        let p = self.area.placement();
        if p.width <= 0 || p.height <= 0 {
            return Ok(false);
        }
        let size = (p.width.cast_unsigned(), p.height.cast_unsigned());
        if size != self.size {
            self.slots.clear();
            self.layout_for.clear();
            // SAFETY: no back buffer references are held across this call.
            unsafe {
                self.swapchain.ResizeBuffers(
                    0,
                    size.0,
                    size.1,
                    DXGI_FORMAT_UNKNOWN,
                    DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT,
                )?;
            }
            self.size = size;
            tracing::debug!(?size, "video surface resized");
        }
        if (p.x, p.y) != self.offset {
            // SAFETY: visual and device are live.
            unsafe {
                self.visual.SetOffsetX2(p.x as f32)?;
                self.visual.SetOffsetY2(p.y as f32)?;
                self.comp.Commit()?;
            }
            self.offset = (p.x, p.y);
            self.layout_for.clear();
        }
        Ok(true)
    }

    /// Recomputes tiles when the visible views (or the surface) changed.
    fn sync_layout(&mut self, visible: &[View]) {
        if visible == self.layout_for {
            return;
        }
        self.layout_for = visible.to_vec();
        self.rects = layout(visible, self.size);
        self.slots.retain(|id, _| self.rects.contains_key(id));
        for (id, slot) in &mut self.slots {
            let rect = self.rects[id];
            if slot.rect != rect {
                slot.rect = rect;
                slot.converter.set_dest_rect(Some(rect.into()));
                slot.latest = None;
            }
        }
        *self.tiles.lock().expect("tiles poisoned") = tiles(visible, &self.rects, self.offset);
    }

    /// Converts one source's frame into its tile and presents the composite of every visible
    /// source's latest tile. Blocks until the swap chain has room, which with a latency of
    /// one means roughly one vsync.
    pub fn present(
        &mut self,
        source: SourceId,
        frame: &DecodedFrame,
        visible: &[View],
    ) -> Result<()> {
        if !self.sync_placement()? {
            return Ok(());
        }
        self.sync_layout(visible);
        let Some(&rect) = self.rects.get(&source) else {
            return Ok(());
        };
        let in_size = (frame.width, frame.height);
        if self
            .slots
            .get(&source)
            .is_some_and(|s| s.converter.in_size() != in_size)
        {
            self.slots.remove(&source);
        }
        if !self.slots.contains_key(&source) {
            let converter = GpuConverter::nv12_to_bgra(
                &self.device.device,
                &self.device.context,
                in_size,
                self.size,
            )?;
            converter.set_dest_rect(Some(rect.into()));
            self.slots.insert(
                source,
                Slot {
                    converter,
                    latest: None,
                    rect,
                },
            );
        }
        let slot = self.slots.get_mut(&source).expect("slot just ensured");
        let converted = slot
            .converter
            .convert(&frame.texture, frame.subresource)?
            .clone();
        slot.latest = Some(converted);

        // SAFETY: waitable handle and swap chain are live; the back buffer is used only here
        // and every source texture is owned by a converter that outlives this call.
        unsafe {
            let wait = WaitForSingleObject(self.waitable, 1000);
            if wait != WAIT_OBJECT_0 {
                tracing::debug!(?wait, "swap chain wait did not signal");
            }
            let back_buffer: ID3D11Texture2D = self.swapchain.GetBuffer(0)?;
            let mut rtv: Option<ID3D11RenderTargetView> = None;
            self.device
                .device
                .CreateRenderTargetView(&back_buffer, None, Some(&mut rtv))?;
            if let Some(rtv) = rtv {
                self.device
                    .context
                    .ClearRenderTargetView(&rtv, &[0.0, 0.0, 0.0, 1.0]);
            }
            for slot in self.slots.values() {
                let Some(texture) = &slot.latest else {
                    continue;
                };
                let r = slot.rect;
                let b = D3D11_BOX {
                    left: r.left.max(0).cast_unsigned(),
                    top: r.top.max(0).cast_unsigned(),
                    front: 0,
                    right: r.right.max(0).cast_unsigned(),
                    bottom: r.bottom.max(0).cast_unsigned(),
                    back: 1,
                };
                self.device.context.CopySubresourceRegion(
                    &back_buffer,
                    0,
                    b.left,
                    b.top,
                    0,
                    texture,
                    0,
                    Some(&b),
                );
            }
            let hr = self
                .swapchain
                .Present(u32::from(self.vsync), DXGI_PRESENT(0));
            if hr != windows::core::HRESULT(0) {
                tracing::warn!(
                    code = format!("{:#010x}", hr.0),
                    "Present returned a non-S_OK status"
                );
            }
            hr.ok()?;
        }
        let (x, y) = self.offset;
        self.area.fill(Edges {
            left: x,
            top: y,
            right: x + self.size.0.cast_signed(),
            bottom: y + self.size.1.cast_signed(),
        });
        Ok(())
    }
}

impl Drop for Presenter {
    fn drop(&mut self) {
        self.area.empty();
    }
}
