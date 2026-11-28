use super::{FrameMeta, ScreenCapturer};
use crate::video::yuv::PixelFormat;
use anyhow::{Context, Result};
use x11rb::connection::Connection;
use x11rb::protocol::shm;
use x11rb::protocol::xproto::{self, ImageFormat};
use x11rb::rust_connection::RustConnection;

struct X11Shm {
    seg: shm::Seg,
    ptr: *mut u8,
    size: usize,
}

unsafe impl Send for X11Shm {}

impl X11Shm {
    fn new(conn: &RustConnection, size: usize) -> Result<Self> {
        shm::query_version(conn)?.reply()?;
        let shmid = unsafe {
            libc::shmget(
                libc::IPC_PRIVATE,
                size,
                libc::IPC_CREAT | libc::IPC_EXCL | 0o600,
            )
        };
        if shmid < 0 {
            anyhow::bail!("shmget failed");
        }
        let ptr = unsafe { libc::shmat(shmid, std::ptr::null(), 0) };
        // Mark segment for removal on detach/exit even before attach completes.
        unsafe { libc::shmctl(shmid, libc::IPC_RMID, std::ptr::null_mut()) };
        if ptr == (-1isize as *mut libc::c_void) {
            anyhow::bail!("shmat failed");
        }
        let seg = conn.generate_id()?;
        if let Err(e) = shm::attach(conn, seg, shmid as u32, false) {
            unsafe { libc::shmdt(ptr) };
            return Err(e.into());
        }
        if let Err(e) = conn.flush() {
            unsafe { libc::shmdt(ptr) };
            return Err(e.into());
        }
        Ok(Self {
            seg,
            ptr: ptr as *mut u8,
            size,
        })
    }
}

impl Drop for X11Shm {
    fn drop(&mut self) {
        unsafe {
            libc::shmdt(self.ptr as *const libc::c_void);
        }
    }
}

pub struct X11Capturer {
    conn: RustConnection,
    root: xproto::Window,
    width: u16,
    height: u16,
    shm: Option<X11Shm>,
}

impl X11Capturer {
    pub fn new() -> Result<Self> {
        let (conn, screen_num) = x11rb::connect(None).context("failed to connect to X11")?;
        let setup = conn.setup();
        let screen = &setup.roots[screen_num];
        let root = screen.root;
        let width = screen.width_in_pixels;
        let height = screen.height_in_pixels;
        let size = (width as usize) * (height as usize) * 4;
        let shm = X11Shm::new(&conn, size).ok();

        Ok(Self {
            conn,
            root,
            width,
            height,
            shm,
        })
    }
}

impl ScreenCapturer for X11Capturer {
    fn backend_name(&self) -> &'static str {
        if self.shm.is_some() {
            "X11(MIT-SHM)"
        } else {
            "X11(GetImage)"
        }
    }

    fn capture_frame(&mut self, out_buf: &mut Vec<u8>) -> Result<Option<FrameMeta>> {
        let w = self.width as usize;
        let h = self.height as usize;
        let stride = w * 4;
        let need = stride * h;

        if let Some(ref shm) = self.shm {
            let reply = shm::get_image(
                &self.conn,
                self.root,
                0,
                0,
                self.width,
                self.height,
                !0,
                ImageFormat::Z_PIXMAP.into(),
                shm.seg,
                0,
            )?
            .reply()?;
            let copy_len = need.min(reply.size as usize).min(shm.size);
            if out_buf.len() != need {
                out_buf.resize(need, 255);
            }
            let src = unsafe { std::slice::from_raw_parts(shm.ptr, copy_len) };
            out_buf[..copy_len].copy_from_slice(src);
        } else {
            let reply = xproto::get_image(
                &self.conn,
                ImageFormat::Z_PIXMAP,
                self.root,
                0,
                0,
                self.width,
                self.height,
                !0,
            )?
            .reply()?;
            if out_buf.len() != need {
                out_buf.resize(need, 255);
            }
            let copy_len = need.min(reply.data.len());
            out_buf[..copy_len].copy_from_slice(&reply.data[..copy_len]);
        }

        Ok(Some(FrameMeta {
            width: w,
            height: h,
            stride,
            format: PixelFormat::Bgra8,
        }))
    }
}

