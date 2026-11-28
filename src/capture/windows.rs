use super::{FrameMeta, ScreenCapturer};
use crate::video::yuv::PixelFormat;
use anyhow::{bail, Context, Result};
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication,
    IDXGIResource, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits,
    GetDC, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, SRCCOPY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

pub struct DxgiCapturer {
    monitor_index: usize,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    dupl: IDXGIOutputDuplication,
    staging: Option<ID3D11Texture2D>,
    width: usize,
    height: usize,
    last_frame: Vec<u8>,
}

unsafe impl Send for DxgiCapturer {}

impl DxgiCapturer {
    pub fn new(monitor_index: usize) -> Result<Self> {
        let (device, context, dupl, width, height) = Self::init_dupl(monitor_index)?;
        Ok(Self {
            monitor_index,
            device,
            context,
            dupl,
            staging: None,
            width,
            height,
            last_frame: Vec::new(),
        })
    }

    fn init_dupl(
        monitor_index: usize,
    ) -> Result<(
        ID3D11Device,
        ID3D11DeviceContext,
        IDXGIOutputDuplication,
        usize,
        usize,
    )> {
        unsafe {
            let factory: IDXGIFactory1 =
                CreateDXGIFactory1().context("CreateDXGIFactory1 failed")?;

            let mut outputs = Vec::new();
            let mut adapter_idx = 0u32;
            while let Ok(adapter) = factory.EnumAdapters1(adapter_idx) {
                let mut out_idx = 0u32;
                while let Ok(output) = adapter.EnumOutputs(out_idx) {
                    outputs.push((adapter.clone(), output));
                    out_idx += 1;
                }
                adapter_idx += 1;
            }
            if outputs.is_empty() {
                bail!("no DXGI outputs found");
            }
            let (adapter, output) = &outputs[monitor_index % outputs.len()];
            let output1: IDXGIOutput1 = output.cast().context("cast IDXGIOutput1")?;
            let desc = output.GetDesc().context("IDXGIOutput::GetDesc")?;
            let width = (desc.DesktopCoordinates.right - desc.DesktopCoordinates.left).max(2) as usize;
            let height =
                (desc.DesktopCoordinates.bottom - desc.DesktopCoordinates.top).max(2) as usize;

            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            let adapter_base: IDXGIAdapter = adapter.cast().context("cast IDXGIAdapter")?;
            D3D11CreateDevice(
                &adapter_base,
                D3D_DRIVER_TYPE_UNKNOWN,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .context("D3D11CreateDevice failed")?;

            let device = device.context("D3D11 device missing")?;
            let context = context.context("D3D11 context missing")?;
            let dupl = output1
                .DuplicateOutput(&device)
                .context("IDXGIOutput1::DuplicateOutput failed")?;
            Ok((device, context, dupl, width, height))
        }
    }

    fn ensure_staging(&mut self, tex_desc: &D3D11_TEXTURE2D_DESC) -> Result<ID3D11Texture2D> {
        if let Some(ref st) = self.staging {
            let mut cur = D3D11_TEXTURE2D_DESC::default();
            unsafe { st.GetDesc(&mut cur) };
            if cur.Width == tex_desc.Width && cur.Height == tex_desc.Height {
                return Ok(st.clone());
            }
        }
        let mut desc = *tex_desc;
        desc.Width = tex_desc.Width;
        desc.Height = tex_desc.Height;
        desc.MipLevels = 1;
        desc.ArraySize = 1;
        desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
        desc.SampleDesc.Count = 1;
        desc.Usage = D3D11_USAGE_STAGING;
        desc.BindFlags = 0;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        desc.MiscFlags = 0;

        let mut st: Option<ID3D11Texture2D> = None;
        unsafe {
            self.device
                .CreateTexture2D(&desc, None, Some(&mut st))
                .context("CreateTexture2D staging failed")?;
        }
        let st = st.context("staging texture missing")?;
        self.staging = Some(st.clone());
        Ok(st)
    }
}

impl ScreenCapturer for DxgiCapturer {
    fn backend_name(&self) -> &'static str {
        "Windows(DXGI)"
    }

    fn capture_frame(&mut self, out_buf: &mut Vec<u8>) -> Result<Option<FrameMeta>> {
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut res: Option<IDXGIResource> = None;
            match self.dupl.AcquireNextFrame(16, &mut info, &mut res) {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                    if !self.last_frame.is_empty() {
                        out_buf.clear();
                        out_buf.extend_from_slice(&self.last_frame);
                        return Ok(Some(FrameMeta {
                            width: self.width,
                            height: self.height,
                            stride: self.width * 4,
                            format: PixelFormat::Bgra8,
                        }));
                    }
                    return Ok(None);
                }
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                    let (d, c, dupl, w, h) = Self::init_dupl(self.monitor_index)?;
                    self.device = d;
                    self.context = c;
                    self.dupl = dupl;
                    self.staging = None;
                    self.width = w;
                    self.height = h;
                    return Ok(None);
                }
                Err(e) => return Err(e.into()),
            }

            let Some(res) = res else {
                let _ = self.dupl.ReleaseFrame();
                return Ok(None);
            };
            let tex: ID3D11Texture2D = res.cast().context("cast ID3D11Texture2D")?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut desc);
            self.width = desc.Width as usize;
            self.height = desc.Height as usize;
            let staging = self.ensure_staging(&desc)?;
            self.context.CopyResource(&staging, &tex);
            let _ = self.dupl.ReleaseFrame();

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .context("Map staging texture failed")?;

            let stride = self.width * 4;
            let need = stride * self.height;
            out_buf.resize(need, 255);
            let src_pitch = mapped.RowPitch as usize;
            let src_ptr = mapped.pData as *const u8;
            for row in 0..self.height {
                let src_row = std::slice::from_raw_parts(src_ptr.add(row * src_pitch), stride);
                out_buf[row * stride..(row + 1) * stride].copy_from_slice(src_row);
            }
            self.context.Unmap(&staging, 0);

            self.last_frame.resize(need, 255);
            self.last_frame.copy_from_slice(out_buf);

            Ok(Some(FrameMeta {
                width: self.width,
                height: self.height,
                stride,
                format: PixelFormat::Bgra8,
            }))
        }
    }
}

pub struct GdiCapturer {
    _monitor_index: usize,
}

impl GdiCapturer {
    pub fn new(monitor_index: usize) -> Result<Self> {
        Ok(Self {
            _monitor_index: monitor_index,
        })
    }
}

impl ScreenCapturer for GdiCapturer {
    fn backend_name(&self) -> &'static str {
        "Windows(GDI)"
    }

    fn capture_frame(&mut self, out_buf: &mut Vec<u8>) -> Result<Option<FrameMeta>> {
        unsafe {
            let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(2);
            let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(2);

            let hdc_screen = GetDC(None);
            let hdc_mem = CreateCompatibleDC(hdc_screen);
            let hbmp = CreateCompatibleBitmap(hdc_screen, vw, vh);
            let old = SelectObject(hdc_mem, hbmp);
            let _ = BitBlt(hdc_mem, 0, 0, vw, vh, hdc_screen, vx, vy, SRCCOPY);

            let mut bmi = BITMAPINFO::default();
            bmi.bmiHeader = BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: vw,
                biHeight: -vh, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            };

            let w = vw as usize;
            let h = vh as usize;
            let stride = w * 4;
            out_buf.resize(stride * h, 255);
            GetDIBits(
                hdc_mem,
                hbmp,
                0,
                vh as u32,
                Some(out_buf.as_mut_ptr() as *mut _),
                &mut bmi,
                DIB_RGB_COLORS,
            );

            SelectObject(hdc_mem, old);
            let _ = DeleteObject(hbmp);
            let _ = DeleteDC(hdc_mem);
            ReleaseDC(None, hdc_screen);

            Ok(Some(FrameMeta {
                width: w,
                height: h,
                stride,
                format: PixelFormat::Bgra8,
            }))
        }
    }
}

