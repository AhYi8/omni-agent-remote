//! Windows.Graphics.Capture (WGC) single-monitor capturer.
//!
//! Used as the fast fallback when DXGI Desktop Duplication fails on
//! virtual displays (e.g. GameViewer / IDD) where GDI BitBlt costs ~48ms.
//! Skips pure software WARP adapters so GPU-less servers stay on GDI.

#[cfg(target_os = "windows")]
mod imp {
    use std::ffi::c_void;
    use std::time::{Duration, Instant};

    use windows::core::ComInterface;
    use windows::Graphics::Capture::{
        Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
    };
    use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
    use windows::Graphics::DirectX::DirectXPixelFormat;
    use windows::Win32::Foundation::{BOOL, LPARAM, RECT};
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Resource, ID3D11Texture2D,
        D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
        D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    };
    use windows::Win32::Graphics::Dxgi::{DXGI_ADAPTER_DESC1, IDXGIAdapter1, IDXGIDevice};
    use windows::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
    };
    use windows::Win32::System::WinRT::Direct3D11::{
        CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
    };
    use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
    use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};

    const MONITORINFOF_PRIMARY: u32 = 1;

    #[derive(Debug, Clone)]
    pub struct MonitorInfo {
        pub index: usize,
        pub name: String,
        pub x: i32,
        pub y: i32,
        pub width: i32,
        pub height: i32,
        pub primary: bool,
        pub hmon: isize,
    }

    pub struct WgcCapturer {
        context: ID3D11DeviceContext,
        device: ID3D11Device,
        frame_pool: Direct3D11CaptureFramePool,
        session: GraphicsCaptureSession,
        staging: Option<ID3D11Texture2D>,
        staging_w: u32,
        staging_h: u32,
        pub width: usize,
        pub height: usize,
        pub origin_x: i32,
        pub origin_y: i32,
        bgra: Vec<u8>,
    }

    impl Drop for WgcCapturer {
        fn drop(&mut self) {
            let _ = self.session.Close();
            let _ = self.frame_pool.Close();
        }
    }

    unsafe extern "system" fn find_primary_proc(
        hmon: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        let out = &mut *(lparam.0 as *mut Option<HMONITOR>);
        if out.is_none() {
            *out = Some(hmon);
        }
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            rcMonitor: RECT::default(),
            rcWork: RECT::default(),
            dwFlags: 0,
        };
        if GetMonitorInfoW(hmon, &mut mi).as_bool() && (mi.dwFlags & MONITORINFOF_PRIMARY) != 0 {
            *out = Some(hmon);
            return BOOL(0); // stop at primary
        }
        BOOL(1)
    }

    unsafe extern "system" fn enum_monitors_proc(
        hmon: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        let out = &mut *(lparam.0 as *mut Vec<MonitorInfo>);
        let mut mi = MONITORINFOEXW::default();
        mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(hmon, &mut mi.monitorInfo as *mut MONITORINFO).as_bool() {
            let r = mi.monitorInfo.rcMonitor;
            let end = mi.szDevice.iter().position(|&c| c == 0).unwrap_or(mi.szDevice.len());
            let raw_name = String::from_utf16_lossy(&mi.szDevice[..end]);
            let name = raw_name.replace("\\\\.\\", "");
            let primary = (mi.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0;
            out.push(MonitorInfo {
                index: out.len(),
                name,
                x: r.left,
                y: r.top,
                width: r.right - r.left,
                height: r.bottom - r.top,
                primary,
                hmon: hmon.0,
            });
        }
        BOOL(1)
    }

    pub fn list_monitors() -> Vec<MonitorInfo> {
        let mut list: Vec<MonitorInfo> = Vec::new();
        unsafe {
            let _ = EnumDisplayMonitors(
                HDC::default(),
                None,
                Some(enum_monitors_proc),
                LPARAM(&mut list as *mut _ as isize),
            );
        }
        // Sort primary first, then left-to-right, top-to-bottom.
        list.sort_by_key(|m| (!m.primary, m.x, m.y));
        for (i, m) in list.iter_mut().enumerate() {
            m.index = i;
        }
        list
    }

    fn find_primary_monitor() -> Option<HMONITOR> {
        let mut found: Option<HMONITOR> = None;
        unsafe {
            let _ = EnumDisplayMonitors(
                HDC::default(),
                None,
                Some(find_primary_proc),
                LPARAM(&mut found as *mut _ as isize),
            );
        }
        found
    }

    impl WgcCapturer {
        pub fn new_primary() -> anyhow::Result<Self> {
            let hmon = find_primary_monitor()
                .ok_or_else(|| anyhow::anyhow!("no primary HMONITOR found"))?;
            Self::new_monitor(hmon.0, 0, 0)
        }

        pub fn new_monitor(hmon_raw: isize, origin_x: i32, origin_y: i32) -> anyhow::Result<Self> {
            let hmon = HMONITOR(hmon_raw);
            unsafe {
                // Ignore RPC_E_CHANGED_MODE if COM/WinRT already initialized.
                let _ = RoInitialize(RO_INIT_MULTITHREADED);

                let mut device_opt: Option<ID3D11Device> = None;
                let mut ctx_opt: Option<ID3D11DeviceContext> = None;
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    None,
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device_opt),
                    None,
                    Some(&mut ctx_opt),
                )
                .map_err(|e| anyhow::anyhow!("D3D11CreateDevice: {e}"))?;
                let device = device_opt.ok_or_else(|| anyhow::anyhow!("no D3D11 device"))?;
                let context = ctx_opt.ok_or_else(|| anyhow::anyhow!("no D3D11 context"))?;

                let dxgi_dev: IDXGIDevice = device
                    .cast()
                    .map_err(|e| anyhow::anyhow!("cast IDXGIDevice: {e}"))?;
                // Skip pure software WARP adapter (vendor 0x1414, device 0x008c).
                if let Ok(adapter) = dxgi_dev.GetAdapter() {
                    if let Ok(a1) = adapter.cast::<IDXGIAdapter1>() {
                        let mut desc = DXGI_ADAPTER_DESC1::default();
                        if a1.GetDesc1(&mut desc).is_ok() {
                            if desc.VendorId == 0x1414 && desc.DeviceId == 0x008c {
                                anyhow::bail!("skipping software WARP adapter for WGC");
                            }
                        }
                    }
                }

                let inspectable = CreateDirect3D11DeviceFromDXGIDevice(&dxgi_dev)
                    .map_err(|e| anyhow::anyhow!("CreateDirect3D11DeviceFromDXGIDevice: {e}"))?;
                let d3d_winrt: IDirect3DDevice = inspectable
                    .cast()
                    .map_err(|e| anyhow::anyhow!("cast IDirect3DDevice: {e}"))?;

                let interop =
                    windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                        .map_err(|e| anyhow::anyhow!("IGraphicsCaptureItemInterop: {e}"))?;
                let item: GraphicsCaptureItem = interop
                    .CreateForMonitor(hmon)
                    .map_err(|e| anyhow::anyhow!("CreateForMonitor: {e}"))?;
                let size = item
                    .Size()
                    .map_err(|e| anyhow::anyhow!("item.Size: {e}"))?;
                if size.Width <= 0 || size.Height <= 0 {
                    anyhow::bail!("invalid WGC size {}x{}", size.Width, size.Height);
                }

                let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                    &d3d_winrt,
                    DirectXPixelFormat::B8G8R8A8UIntNormalized,
                    2,
                    size,
                )
                .map_err(|e| anyhow::anyhow!("CreateFreeThreaded: {e}"))?;
                let session = frame_pool
                    .CreateCaptureSession(&item)
                    .map_err(|e| anyhow::anyhow!("CreateCaptureSession: {e}"))?;
                // Best-effort: omit OS cursor from video (cursor.rs syncs shape cleanly)
                // and hide yellow capture border on Win11+.
                let _ = session.SetIsCursorCaptureEnabled(false);
                let _ = session.SetIsBorderRequired(false);
                session
                    .StartCapture()
                    .map_err(|e| anyhow::anyhow!("StartCapture: {e}"))?;

                Ok(Self {
                    context,
                    device,
                    frame_pool,
                    session,
                    staging: None,
                    staging_w: 0,
                    staging_h: 0,
                    width: size.Width as usize,
                    height: size.Height as usize,
                    origin_x,
                    origin_y,
                    bgra: Vec::new(),
                })
            }
        }

        /// Wait briefly for a fresh frame, copy it to tightly-packed BGRA,
        /// and return `Ok(Some((&bgra, width, height, stride)))` or `Ok(None)`
        /// if no new frame arrived before `timeout`.
        pub fn grab(&mut self, timeout: Duration) -> anyhow::Result<Option<(&[u8], usize, usize, usize)>> {
            let deadline = Instant::now() + timeout;
            let mut frame = loop {
                match self.frame_pool.TryGetNextFrame() {
                    Ok(f) => break f,
                    Err(_) => {
                        if Instant::now() >= deadline {
                            return Ok(None);
                        }
                        std::thread::sleep(Duration::from_millis(2));
                    }
                }
            };
            // Always prefer the newest frame if the pool buffered another one
            // while encoding; drops stale frame latency (16-33ms).
            while let Ok(newer) = self.frame_pool.TryGetNextFrame() {
                drop(frame);
                frame = newer;
            }

            unsafe {
                let surface = frame
                    .Surface()
                    .map_err(|e| anyhow::anyhow!("frame.Surface: {e}"))?;
                let access: IDirect3DDxgiInterfaceAccess = surface
                    .cast()
                    .map_err(|e| anyhow::anyhow!("cast IDirect3DDxgiInterfaceAccess: {e}"))?;
                let tex: ID3D11Texture2D = access
                    .GetInterface()
                    .map_err(|e| anyhow::anyhow!("GetInterface ID3D11Texture2D: {e}"))?;

                let mut desc = D3D11_TEXTURE2D_DESC::default();
                tex.GetDesc(&mut desc);
                if desc.Width == 0 || desc.Height == 0 {
                    return Ok(None);
                }

                if self.staging.is_none() || self.staging_w != desc.Width || self.staging_h != desc.Height {
                    let sdesc = D3D11_TEXTURE2D_DESC {
                        Width: desc.Width,
                        Height: desc.Height,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: desc.Format,
                        SampleDesc: desc.SampleDesc,
                        Usage: D3D11_USAGE_STAGING,
                        BindFlags: 0,
                        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                        MiscFlags: 0,
                    };
                    let mut st: Option<ID3D11Texture2D> = None;
                    self.device
                        .CreateTexture2D(&sdesc, None, Some(&mut st))
                        .map_err(|e| anyhow::anyhow!("CreateTexture2D staging: {e}"))?;
                    self.staging = st;
                    self.staging_w = desc.Width;
                    self.staging_h = desc.Height;
                    self.width = desc.Width as usize;
                    self.height = desc.Height as usize;
                }

                let staging = self.staging.as_ref().unwrap();
                let dst_res: ID3D11Resource = staging
                    .cast()
                    .map_err(|e| anyhow::anyhow!("cast staging resource: {e}"))?;
                let src_res: ID3D11Resource = tex
                    .cast()
                    .map_err(|e| anyhow::anyhow!("cast src resource: {e}"))?;
                self.context.CopyResource(&dst_res, &src_res);

                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.context
                    .Map(&dst_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .map_err(|e| anyhow::anyhow!("Map staging: {e}"))?;

                let w = self.width;
                let h = self.height;
                let row_bytes = w * 4;
                let pitch = mapped.RowPitch as usize;
                self.bgra.resize(row_bytes * h, 0);
                let src_ptr = mapped.pData as *const u8;
                if pitch == row_bytes {
                    std::ptr::copy_nonoverlapping(src_ptr, self.bgra.as_mut_ptr(), row_bytes * h);
                } else {
                    for y in 0..h {
                        let s = src_ptr.add(y * pitch);
                        let d = self.bgra.as_mut_ptr().add(y * row_bytes);
                        std::ptr::copy_nonoverlapping(s, d, row_bytes);
                    }
                }
                self.context.Unmap(&dst_res, 0);

                // Keep frame alive until copy finishes.
                drop(frame);
                Ok(Some((&self.bgra, w, h, row_bytes)))
            }
        }
    }

    // Keep unused warning away if c_void isn't referenced directly.
    #[allow(dead_code)]
    type _Unused = *mut c_void;
}

#[cfg(target_os = "windows")]
pub use imp::{list_monitors, MonitorInfo, WgcCapturer};
