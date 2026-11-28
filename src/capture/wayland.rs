use super::{FrameMeta, ScreenCapturer};
use crate::video::yuv::PixelFormat;
use anyhow::{bail, Context, Result};
use std::ffi::CString;
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use wayland_client::protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool};
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, QueueHandle, WEnum};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1, zwlr_screencopy_manager_v1,
};

struct ShmBuffer {
    _fd: OwnedFd,
    ptr: *mut u8,
    len: usize,
    pool: wl_shm_pool::WlShmPool,
    buffer: wl_buffer::WlBuffer,
    width: u32,
    height: u32,
    stride: u32,
    format: wl_shm::Format,
    pixel_format: PixelFormat,
}

unsafe impl Send for ShmBuffer {}

impl Drop for ShmBuffer {
    fn drop(&mut self) {
        self.buffer.destroy();
        self.pool.destroy();
        unsafe {
            libc::munmap(self.ptr as *mut libc::c_void, self.len);
        }
    }
}

struct WaylandState {
    shm: Option<wl_shm::WlShm>,
    screencopy_mgr: Option<zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1>,
    mgr_version: u32,
    outputs: Vec<wl_output::WlOutput>,

    // Per-frame capture state
    pending_format: Option<(wl_shm::Format, u32, u32, u32)>,
    buffer_done: bool,
    frame_ready: bool,
    frame_failed: bool,
    y_invert: bool,
}

impl WaylandState {
    fn new() -> Self {
        Self {
            shm: None,
            screencopy_mgr: None,
            mgr_version: 1,
            outputs: Vec::new(),
            pending_format: None,
            buffer_done: false,
            frame_ready: false,
            frame_failed: false,
            y_invert: false,
        }
    }

    fn reset_frame(&mut self) {
        self.pending_format = None;
        self.buffer_done = false;
        self.frame_ready = false;
        self.frame_failed = false;
        self.y_invert = false;
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for WaylandState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_shm" => {
                    state.shm = Some(registry.bind::<wl_shm::WlShm, _, _>(name, 1, qh, ()));
                }
                "wl_output" => {
                    let out = registry.bind::<wl_output::WlOutput, _, _>(name, 1, qh, ());
                    state.outputs.push(out);
                }
                "zwlr_screencopy_manager_v1" => {
                    let v = version.min(3);
                    state.mgr_version = v;
                    state.screencopy_mgr = Some(registry.bind::<
                        zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
                        _,
                        _,
                    >(name, v, qh, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_screencopy_frame_v1::Event::Buffer {
                format,
                width,
                height,
                stride,
            } => {
                if let WEnum::Value(fmt) = format {
                    // Prefer standard 32-bit RGB/BGR formats
                    let supported = matches!(
                        fmt,
                        wl_shm::Format::Argb8888
                            | wl_shm::Format::Xrgb8888
                            | wl_shm::Format::Abgr8888
                            | wl_shm::Format::Xbgr8888
                    );
                    if supported || state.pending_format.is_none() {
                        state.pending_format = Some((fmt, width, height, stride));
                    }
                }
                if state.mgr_version < 3 {
                    state.buffer_done = true;
                }
            }
            zwlr_screencopy_frame_v1::Event::BufferDone => {
                state.buffer_done = true;
            }
            zwlr_screencopy_frame_v1::Event::Flags { flags } => {
                let raw = match flags {
                    WEnum::Value(f) => f.bits(),
                    WEnum::Unknown(v) => v,
                };
                state.y_invert = (raw & 1) != 0;
            }
            zwlr_screencopy_frame_v1::Event::Ready { .. } => {
                state.frame_ready = true;
            }
            zwlr_screencopy_frame_v1::Event::Failed => {
                state.frame_failed = true;
            }
            _ => {}
        }
    }
}

delegate_noop!(WaylandState: ignore wl_shm::WlShm);
delegate_noop!(WaylandState: ignore wl_shm_pool::WlShmPool);
delegate_noop!(WaylandState: ignore wl_buffer::WlBuffer);
delegate_noop!(WaylandState: ignore wl_output::WlOutput);
delegate_noop!(WaylandState: ignore zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1);

pub struct WaylandCapturer {
    _conn: Connection,
    queue: EventQueue<WaylandState>,
    state: WaylandState,
    monitor_index: usize,
    shm_buf: Option<ShmBuffer>,
}

impl WaylandCapturer {
    pub fn new(monitor_index: usize) -> Result<Self> {
        let conn = Connection::connect_to_env().context("failed to connect to Wayland display")?;
        let display = conn.display();
        let mut queue: EventQueue<WaylandState> = conn.new_event_queue();
        let qh = queue.handle();
        let mut state = WaylandState::new();

        let _registry = display.get_registry(&qh, ());
        queue
            .roundtrip(&mut state)
            .context("Wayland registry roundtrip failed")?;

        if state.shm.is_none() {
            bail!("Wayland wl_shm global missing");
        }
        if state.screencopy_mgr.is_none() {
            bail!("Compositor does not support zwlr_screencopy_manager_v1");
        }
        if state.outputs.is_empty() {
            bail!("No wl_output found");
        }

        Ok(Self {
            _conn: conn,
            queue,
            state,
            monitor_index,
            shm_buf: None,
        })
    }

    fn ensure_shm_buffer(
        &mut self,
        format: wl_shm::Format,
        width: u32,
        height: u32,
        stride: u32,
    ) -> Result<&ShmBuffer> {
        let reuse = self.shm_buf.as_ref().is_some_and(|b| {
            b.width == width && b.height == height && b.stride == stride && b.format == format
        });
        if reuse {
            return Ok(self.shm_buf.as_ref().unwrap());
        }

        self.shm_buf = None;
        let pixel_format = match format {
            wl_shm::Format::Argb8888 | wl_shm::Format::Xrgb8888 => PixelFormat::Bgra8,
            wl_shm::Format::Abgr8888 | wl_shm::Format::Xbgr8888 => PixelFormat::Rgba8,
            other => bail!("unsupported Wayland shm format: {other:?}"),
        };

        let size = (stride as usize) * (height as usize);
        let cname = CString::new("dg-screencopy").unwrap();
        let raw_fd = unsafe { libc::memfd_create(cname.as_ptr(), libc::MFD_CLOEXEC) };
        if raw_fd < 0 {
            bail!("memfd_create failed");
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        if unsafe { libc::ftruncate(raw_fd, size as libc::off_t) } != 0 {
            bail!("ftruncate failed");
        }
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                raw_fd,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            bail!("mmap failed");
        }

        let shm = self.state.shm.as_ref().unwrap();
        let qh = self.queue.handle();
        let pool = shm.create_pool(fd.as_fd(), size as i32, &qh, ());
        let buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            stride as i32,
            format,
            &qh,
            (),
        );

        self.shm_buf = Some(ShmBuffer {
            _fd: fd,
            ptr: ptr as *mut u8,
            len: size,
            pool,
            buffer,
            width,
            height,
            stride,
            format,
            pixel_format,
        });
        Ok(self.shm_buf.as_ref().unwrap())
    }
}

impl ScreenCapturer for WaylandCapturer {
    fn backend_name(&self) -> &'static str {
        "Wayland(wlr-screencopy)"
    }

    fn capture_frame(&mut self, out_buf: &mut Vec<u8>) -> Result<Option<FrameMeta>> {
        self.state.reset_frame();
        let qh = self.queue.handle();
        let output = &self.state.outputs[self.monitor_index % self.state.outputs.len()];
        let mgr = self.state.screencopy_mgr.as_ref().unwrap();
        let frame = mgr.capture_output(1, output, &qh, ());
        let _ = self._conn.flush();

        let mut copied = false;
        while !self.state.frame_ready && !self.state.frame_failed {
            self.queue
                .blocking_dispatch(&mut self.state)
                .context("Wayland dispatch failed")?;

            if self.state.buffer_done && !copied {
                let Some((fmt, w, h, stride)) = self.state.pending_format else {
                    frame.destroy();
                    bail!("screencopy BufferDone without buffer format");
                };
                self.ensure_shm_buffer(fmt, w, h, stride)?;
                let buf = self.shm_buf.as_ref().unwrap();
                frame.copy(&buf.buffer);
                let _ = self._conn.flush();
                copied = true;
            }
        }

        frame.destroy();

        if self.state.frame_failed {
            return Ok(None);
        }

        let Some(ref shm_buf) = self.shm_buf else {
            return Ok(None);
        };
        let w = shm_buf.width as usize;
        let h = shm_buf.height as usize;
        let stride = shm_buf.stride as usize;
        let out_stride = w * 4;
        let total = out_stride * h;
        if out_buf.len() != total {
            out_buf.resize(total, 255);
        }

        let src = unsafe { std::slice::from_raw_parts(shm_buf.ptr, shm_buf.len) };
        if !self.state.y_invert && stride == out_stride {
            out_buf.copy_from_slice(&src[..total]);
        } else {
            for y in 0..h {
                let sy = if self.state.y_invert { h - 1 - y } else { y };
                let srow = &src[sy * stride..sy * stride + out_stride];
                let drow = &mut out_buf[y * out_stride..(y + 1) * out_stride];
                drow.copy_from_slice(srow);
            }
        }

        Ok(Some(FrameMeta {
            width: w,
            height: h,
            stride: out_stride,
            format: shm_buf.pixel_format,
        }))
    }
}

