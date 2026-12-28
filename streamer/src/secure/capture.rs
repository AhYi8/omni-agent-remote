//! Winlogon 桌面原始帧采集。编码仍在普通权限 streamer 中进行。

use super::protocol::{
    FrameHeader, FrameMeta, FRAME_HEADER_SIZE, FRAME_MAGIC, FRAME_MAP_PREFIX, FRAME_MAP_SIZE,
    FRAME_META_SIZE, FRAME_SLOTS, FRAME_SLOT_BASE, FRAME_SLOT_SIZE, FRAME_SLOT_WRITING,
    FRAME_VERSION,
    MAX_FRAME_HEIGHT, MAX_FRAME_WIDTH,
};
use super::win::{self, Handle};
use anyhow::{anyhow, Context};
use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{fence, AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(target_os = "windows")]
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
#[cfg(target_os = "windows")]
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
#[cfg(target_os = "windows")]
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
#[cfg(target_os = "windows")]
use windows::Win32::Graphics::Dxgi::{
    IDXGIDevice, IDXGIOutput1, IDXGIResource, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT,
    DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTPUT_DESC,
};

pub struct FrameSink {
    base: *mut u8,
    mapping: Handle,
    seq: AtomicU64,
}

// 映射只在 worker 内部跨线程共享，句柄生命周期由 FrameSink 自己管理。
unsafe impl Send for FrameSink {}
unsafe impl Sync for FrameSink {}

impl FrameSink {
    pub fn create(session: u32, sid: &str) -> anyhow::Result<Self> {
        let name = format!("{FRAME_MAP_PREFIX}{session}");
        let sddl = format!(
            "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GR;;;{sid})"
        );
        let (mut sa, sd) = win::make_security_attributes(&sddl)
            .map_err(|e| anyhow!("invalid frame mapping SDDL err={e}"))?;
        let name_w = win::wide(&name);
        unsafe {
            win::SetLastError(0);
        }
        let mapping = unsafe {
            win::CreateFileMappingW(
                win::INVALID_HANDLE_VALUE,
                &mut sa,
                4, // PAGE_READWRITE
                0,
                FRAME_MAP_SIZE as u32,
                name_w.as_ptr(),
            )
        };
        let create_err = unsafe { win::GetLastError() };
        win::free_security_descriptor(sd);
        if mapping.is_null() {
            return Err(anyhow!(
                "CreateFileMappingW({name}) failed err={}",
                unsafe { win::GetLastError() }
            ));
        }
        if create_err == 183 {
            // ERROR_ALREADY_EXISTS：同会话进程可能抢建了宽松 DACL 的映射，
            // 不能接管该对象继续写锁屏帧。
            unsafe { win::CloseHandle(mapping) };
            return Err(anyhow!("shared frame mapping already exists"));
        }
        let ptr = unsafe { win::MapViewOfFile(mapping, 0x0002 | 0x0004, 0, 0, FRAME_MAP_SIZE) };
        if ptr.is_null() {
            unsafe { win::CloseHandle(mapping) };
            return Err(anyhow!(
                "MapViewOfFile failed err={}",
                unsafe { win::GetLastError() }
            ));
        }
        let base = ptr as *mut u8;
        unsafe {
            ptr::write_bytes(base, 0, FRAME_HEADER_SIZE);
            let h = &mut *(base as *mut FrameHeader);
            h.magic = FRAME_MAGIC;
            h.version = FRAME_VERSION;
            h.session = session;
            h.slots = FRAME_SLOTS as u32;
            h.slot_size = FRAME_SLOT_SIZE as u32;
        }
        Ok(Self {
            base,
            mapping,
            seq: AtomicU64::new(0),
        })
    }

    pub fn publish(
        &self,
        data: &[u8],
        width: usize,
        height: usize,
        stride: usize,
        origin_x: i32,
        origin_y: i32,
        generation: u32,
    ) -> anyhow::Result<()> {
        if width == 0 || height == 0 || width > MAX_FRAME_WIDTH || height > MAX_FRAME_HEIGHT {
            return Err(anyhow!("frame dimensions unsupported: {width}x{height}"));
        }
        if stride < width * 4 || data.len() < stride * height {
            return Err(anyhow!("invalid frame buffer"));
        }
        let tight = width * height * 4;
        if tight > FRAME_SLOT_SIZE {
            return Err(anyhow!("frame too large for shared slot"));
        }
        let seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let slot = (seq as usize) % FRAME_SLOTS;
        let dst_off = FRAME_SLOT_BASE + slot * FRAME_SLOT_SIZE;
        let meta_off = FRAME_HEADER_SIZE + slot * FRAME_META_SIZE;
        unsafe {
            // 先发布 WRITING 状态，再覆盖像素；读端发现状态不等于自己
            // 读到的序号就丢弃整帧，避免三槽循环复用时的 ABA 撕裂。
            let state = &*(self.base.add(meta_off) as *const AtomicU64);
            state.store(FRAME_SLOT_WRITING | seq, Ordering::Release);
            let dst = self.base.add(dst_off);
            if stride == width * 4 {
                ptr::copy_nonoverlapping(data.as_ptr(), dst, tight);
            } else {
                for y in 0..height {
                    ptr::copy_nonoverlapping(
                        data.as_ptr().add(y * stride),
                        dst.add(y * width * 4),
                        width * 4,
                    );
                }
            }
            let meta = FrameMeta {
                seq,
                generation,
                width: width as u32,
                height: height as u32,
                stride: (width * 4) as u32,
                origin_x,
                origin_y,
                pts_ms: now_ms(),
                _reserved: 0,
            };
            // seq/state 由原子写单独发布，其余字段在 WRITING 期间写入。
            let meta_dst = self.base.add(meta_off);
            ptr::copy_nonoverlapping(
                (std::ptr::addr_of!(meta) as *const u8).add(8),
                meta_dst.add(8),
                std::mem::size_of::<FrameMeta>() - 8,
            );
            state.store(seq, Ordering::Release);
            let header = &mut *(self.base as *mut FrameHeader);
            header.generation = generation;
            fence(Ordering::Release);
            let published = &*(std::ptr::addr_of!(header.published_seq) as *const AtomicU64);
            published.store(seq, Ordering::Release);
        }
        Ok(())
    }
}

impl Drop for FrameSink {
    fn drop(&mut self) {
        unsafe {
            win::UnmapViewOfFile(self.base as *const c_void);
            win::CloseHandle(self.mapping);
        }
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 绑定到调用线程的输入桌面；句柄随守卫析构自动关闭，避免长期运行的
/// worker 按锁屏次数累积桌面句柄，同时保证 SendInput 期间桌面权限有效。
pub(crate) struct BoundInputDesktop {
    handle: Handle,
}

impl Drop for BoundInputDesktop {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                win::CloseDesktop(self.handle);
            }
            self.handle = ptr::null_mut();
        }
    }
}

pub(crate) fn bind_current_input_desktop() -> anyhow::Result<BoundInputDesktop> {
    unsafe {
        // SendInput requires DESKTOP_JOURNALPLAYBACK (0x0020) in addition to
        // normal desktop rights on current Windows builds; requesting only
        // READ|WRITE|SWITCH makes SetThreadDesktop succeed but SendInput fail
        // with ERROR_ACCESS_DENIED. Full desktop access includes the journal
        // rights while keeping the SYSTEM-only worker boundary.
        let desk = win::OpenInputDesktop(0, 0, 0x01FF);
        if desk.is_null() {
            return Err(anyhow!(
                "OpenInputDesktop failed err={}",
                win::GetLastError()
            ));
        }
        if win::SetThreadDesktop(desk) == 0 {
            let err = win::GetLastError();
            win::CloseDesktop(desk);
            return Err(anyhow!("SetThreadDesktop failed err={err}"));
        }
        // 由调用线程持有守卫，线程函数退出时自动关闭；不能在这里立即关闭，
        // 否则会丢失 SendInput 所需的桌面访问状态。
        Ok(BoundInputDesktop { handle: desk })
    }
}

pub fn capture_loop(
    sink: Arc<FrameSink>,
    stop: Arc<AtomicBool>,
    generation: u32,
) -> anyhow::Result<()> {
    let _desktop = bind_current_input_desktop().context("绑定 Winlogon 输入桌面")?;
    unsafe {
        win::SetProcessDPIAware();
    }
    match dxgi_loop(&sink, &stop, generation) {
        Ok(()) => Ok(()),
        Err(e) => {
            if stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            super::win::append_log(
                &install_log_path(),
                &format!("dxgi secure capture failed: {e:#}; fallback GDI"),
            );
            gdi_loop(&sink, &stop, generation)
        }
    }
}

fn install_log_path() -> std::path::PathBuf {
    let base = std::env::var_os("ProgramFiles").unwrap_or_else(|| r"C:\Program Files".into());
    std::path::PathBuf::from(base)
        .join("McpGatewayAgentSecure")
        .join("secure.log")
}

#[cfg(target_os = "windows")]
fn dxgi_loop(sink: &FrameSink, stop: &AtomicBool, generation: u32) -> anyhow::Result<()> {
    use windows::core::ComInterface;
    unsafe {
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
        .map_err(|e| anyhow!("D3D11CreateDevice: {e}"))?;
        let device = device_opt.ok_or_else(|| anyhow!("no D3D11 device"))?;
        let context = ctx_opt.ok_or_else(|| anyhow!("no D3D11 context"))?;
        let dxgi_device: IDXGIDevice = device.cast()?;
        let adapter = dxgi_device.GetAdapter()?;

        let mut output = None;
        let mut out_desc = None;
        for i in 0..8u32 {
            if let Ok(o) = adapter.EnumOutputs(i) {
                let mut d = DXGI_OUTPUT_DESC::default();
                if o.GetDesc(&mut d).is_ok() {
                    let width = (d.DesktopCoordinates.right - d.DesktopCoordinates.left) as usize;
                    let height = (d.DesktopCoordinates.bottom - d.DesktopCoordinates.top) as usize;
                    if width > 0 && height > 0 && d.AttachedToDesktop.as_bool() {
                        output = Some(o);
                        out_desc = Some(d);
                        break;
                    }
                }
            }
        }
        let output = output.ok_or_else(|| anyhow!("no attached DXGI output"))?;
        let desc = out_desc.unwrap();
        let width = (desc.DesktopCoordinates.right - desc.DesktopCoordinates.left) as usize;
        let height = (desc.DesktopCoordinates.bottom - desc.DesktopCoordinates.top) as usize;
        let origin_x = desc.DesktopCoordinates.left;
        let origin_y = desc.DesktopCoordinates.top;
        let output1: IDXGIOutput1 = output.cast()?;
        let duplication = output1
            .DuplicateOutput(&device)
            .map_err(|e| anyhow!("DuplicateOutput: {e}"))?;

        let tex_desc = D3D11_TEXTURE2D_DESC {
            Width: width as u32,
            Height: height as u32,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging_opt: Option<ID3D11Texture2D> = None;
        device
            .CreateTexture2D(&tex_desc, None, Some(&mut staging_opt))
            .map_err(|e| anyhow!("CreateTexture2D staging: {e}"))?;
        let staging = staging_opt.ok_or_else(|| anyhow!("no staging texture"))?;

        let mut last_frame = Instant::now();
        let mut last_publish = Instant::now() - Duration::from_secs(1);
        while !stop.load(Ordering::Relaxed) {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;
            match duplication.AcquireNextFrame(50, &mut info, &mut resource) {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => continue,
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                    return Err(anyhow!("desktop access lost"));
                }
                Err(e) => return Err(anyhow!("AcquireNextFrame: {e}")),
            }
            let resource = match resource {
                Some(r) => r,
                None => continue,
            };
            let texture: ID3D11Texture2D = resource.cast()?;
            context.CopyResource(&staging, &texture);
            let _ = duplication.ReleaseFrame();

            // 锁屏静止时桌面复制仍会因光标/过渡动画返回帧；限制发布频率，
            // 避免静止画面占满本机共享内存带宽。
            if last_publish.elapsed() < Duration::from_millis(45)
                && info.LastPresentTime == 0
                && last_frame.elapsed() < Duration::from_millis(500)
            {
                continue;
            }
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| anyhow!("Map staging: {e}"))?;
            let pitch = mapped.RowPitch as usize;
            let data = std::slice::from_raw_parts(mapped.pData as *const u8, pitch * height);
            let r = sink.publish(data, width, height, pitch, origin_x, origin_y, generation);
            context.Unmap(&staging, 0);
            r?;
            last_publish = Instant::now();
            if info.LastPresentTime != 0 {
                last_frame = Instant::now();
            }
        }
        Ok(())
    }
}

#[cfg(not(target_os = "windows"))]
fn dxgi_loop(_sink: &FrameSink, _stop: &AtomicBool, _generation: u32) -> anyhow::Result<()> {
    Err(anyhow!("windows only"))
}

#[link(name = "user32")]
extern "system" {
    fn GetDC(hwnd: *mut c_void) -> *mut c_void;
    fn ReleaseDC(hwnd: *mut c_void, hdc: *mut c_void) -> i32;
}
#[link(name = "gdi32")]
extern "system" {
    fn CreateCompatibleDC(hdc: *mut c_void) -> *mut c_void;
    fn CreateCompatibleBitmap(hdc: *mut c_void, w: i32, h: i32) -> *mut c_void;
    fn SelectObject(hdc: *mut c_void, obj: *mut c_void) -> *mut c_void;
    fn BitBlt(
        dst: *mut c_void,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        src: *mut c_void,
        sx: i32,
        sy: i32,
        rop: u32,
    ) -> i32;
    fn GetDIBits(
        hdc: *mut c_void,
        bmp: *mut c_void,
        start: u32,
        lines: u32,
        bits: *mut c_void,
        info: *mut BitmapInfo,
        usage: u32,
    ) -> i32;
    fn DeleteObject(obj: *mut c_void) -> i32;
    fn DeleteDC(hdc: *mut c_void) -> i32;
}

#[repr(C)]
struct BitmapInfoHeader {
    size: u32,
    width: i32,
    height: i32,
    planes: u16,
    bit_count: u16,
    compression: u32,
    size_image: u32,
    x_pels: i32,
    y_pels: i32,
    clr_used: u32,
    clr_important: u32,
}
#[repr(C)]
struct BitmapInfo {
    header: BitmapInfoHeader,
    colors: [u32; 3],
}

fn gdi_loop(sink: &FrameSink, stop: &AtomicBool, generation: u32) -> anyhow::Result<()> {
    unsafe {
        let w = win::GetSystemMetrics(0);
        let h = win::GetSystemMetrics(1);
        if w <= 0 || h <= 0 || w as usize > MAX_FRAME_WIDTH || h as usize > MAX_FRAME_HEIGHT {
            return Err(anyhow!("unsupported screen size {w}x{h} for GDI capture"));
        }
        let screen = GetDC(ptr::null_mut());
        if screen.is_null() {
            return Err(anyhow!("GetDC failed"));
        }
        let mem = CreateCompatibleDC(screen);
        if mem.is_null() {
            ReleaseDC(ptr::null_mut(), screen);
            return Err(anyhow!("CreateCompatibleDC failed"));
        }
        let bmp = CreateCompatibleBitmap(screen, w, h);
        if bmp.is_null() {
            DeleteDC(mem);
            ReleaseDC(ptr::null_mut(), screen);
            return Err(anyhow!("GDI bitmap allocation failed"));
        }
        let old = SelectObject(mem, bmp);
        if old.is_null() || old == (-1isize as *mut c_void) {
            DeleteObject(bmp);
            DeleteDC(mem);
            ReleaseDC(ptr::null_mut(), screen);
            return Err(anyhow!("SelectObject(GDI capture) failed"));
        }
        let result = (|| -> anyhow::Result<()> {
            let mut buf = vec![0u8; w as usize * h as usize * 4];
            let mut bi = BitmapInfo {
                header: BitmapInfoHeader {
                    size: std::mem::size_of::<BitmapInfoHeader>() as u32,
                    width: w,
                    height: -h,
                    planes: 1,
                    bit_count: 32,
                    compression: 0,
                    size_image: buf.len() as u32,
                    x_pels: 0,
                    y_pels: 0,
                    clr_used: 0,
                    clr_important: 0,
                },
                colors: [0; 3],
            };
            while !stop.load(Ordering::Relaxed) {
                if SelectObject(mem, bmp).is_null() {
                    return Err(anyhow!("SelectObject before BitBlt failed"));
                }
                let bitblt_ok = BitBlt(mem, 0, 0, w, h, screen, 0, 0, 0x00CC0020 | 0x40000000) != 0;
                // GetDIBits 要求位图未被选入任何 DC，先恢复旧对象再读取像素。
                SelectObject(mem, old);
                if !bitblt_ok {
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
                let lines = GetDIBits(
                    mem,
                    bmp,
                    0,
                    h as u32,
                    buf.as_mut_ptr() as *mut c_void,
                    &mut bi,
                    0,
                );
                if lines <= 0 {
                    return Err(anyhow!("GetDIBits failed"));
                }
                sink.publish(&buf, w as usize, h as usize, w as usize * 4, 0, 0, generation)?;
                std::thread::sleep(Duration::from_millis(80));
            }
            Ok(())
        })();
        SelectObject(mem, old);
        DeleteObject(bmp);
        DeleteDC(mem);
        ReleaseDC(ptr::null_mut(), screen);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_frame_layout_is_readable_by_streamer() {
        let session = super::win::current_session().max(99_000);
        let sink = FrameSink::create(session, "BA").expect("create frame section");
        let data = vec![0x5Au8; 4 * 3 * 4];
        sink.publish(&data, 4, 3, 16, 10, 20, 7).unwrap();
        unsafe {
            let name = format!("{FRAME_MAP_PREFIX}{session}");
            let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
            let mapping = win::OpenFileMappingW(0x0004, 0, wide.as_ptr());
            assert!(!mapping.is_null());
            let ptr = win::MapViewOfFile(mapping, 0x0004, 0, 0, FRAME_MAP_SIZE);
            assert!(!ptr.is_null());
            let base = ptr as *const u8;
            let seq = ptr::read_volatile(base.add(16) as *const u64);
            assert_eq!(seq, 1);
            let slot = (seq as usize) % FRAME_SLOTS;
            let state = ptr::read_volatile(
                base.add(FRAME_HEADER_SIZE + slot * FRAME_META_SIZE) as *const u64,
            );
            assert_eq!(state, seq);
            let meta = ptr::read_volatile(
                base.add(FRAME_HEADER_SIZE + slot * FRAME_META_SIZE) as *const FrameMeta,
            );
            assert_eq!(meta.width, 4);
            assert_eq!(meta.height, 3);
            assert_eq!(meta.stride, 16);
            assert_eq!(meta.origin_x, 10);
            assert_eq!(meta.generation, 7);
            let px = *base.add(FRAME_SLOT_BASE + slot * FRAME_SLOT_SIZE);
            assert_eq!(px, 0x5A);
            win::UnmapViewOfFile(ptr);
            win::CloseHandle(mapping);
        }
    }

    #[test]
    fn existing_frame_section_is_not_hijacked() {
        let session = super::win::current_session().max(99_001);
        let _first = FrameSink::create(session, "BA").expect("first mapping");
        let second = FrameSink::create(session, "BA");
        assert!(second.is_err(), "existing section must be rejected");
    }

    #[test]
    fn bound_input_desktop_closes_handle_on_drop() {
        #[link(name = "user32")]
        extern "system" {
            fn CreateDesktopW(
                name: *const u16,
                device: *const c_void,
                devmode: *const c_void,
                flags: u32,
                access: u32,
                attrs: *mut c_void,
            ) -> Handle;
        }
        let name = format!(
            "OarTestDesktop-{}-{}",
            std::process::id(),
            now_ms()
        );
        let name_w = win::wide(&name);
        let desk = unsafe {
            CreateDesktopW(
                name_w.as_ptr(),
                ptr::null(),
                ptr::null(),
                0,
                0x01FF,
                ptr::null_mut(),
            )
        };
        assert!(!desk.is_null(), "CreateDesktopW failed");
        {
            let _guard = BoundInputDesktop { handle: desk };
        }
        let close_again = unsafe { win::CloseDesktop(desk) };
        assert_eq!(close_again, 0, "Drop should already have closed the desktop handle");
    }
}
