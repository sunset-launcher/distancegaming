use super::keymap::KeyCode;
use super::InputInjector;
use crate::protocol::{InputEvent, MouseButton};
use anyhow::{bail, Context, Result};
use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::ConnectionExt as _;
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_REL: u16 = 0x02;
const EV_ABS: u16 = 0x03;

const SYN_REPORT: u16 = 0;

const REL_X: u16 = 0x00;
const REL_Y: u16 = 0x01;
const REL_HWHEEL: u16 = 0x06;
const REL_WHEEL: u16 = 0x08;

const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;

const BTN_LEFT: u16 = 0x110;
const BTN_RIGHT: u16 = 0x111;
const BTN_MIDDLE: u16 = 0x112;
const BTN_SIDE: u16 = 0x113;
const BTN_EXTRA: u16 = 0x114;

const UI_DEV_CREATE: libc::c_ulong = 0x5501;
const UI_DEV_DESTROY: libc::c_ulong = 0x5502;
const UI_DEV_SETUP: libc::c_ulong = 0x405c_5503;
const UI_ABS_SETUP: libc::c_ulong = 0x401c_5504;
const UI_SET_EVBIT: libc::c_ulong = 0x4004_5564;
const UI_SET_KEYBIT: libc::c_ulong = 0x4004_5565;
const UI_SET_RELBIT: libc::c_ulong = 0x4004_5566;
const UI_SET_ABSBIT: libc::c_ulong = 0x4004_5567;
const UI_SET_PROPBIT: libc::c_ulong = 0x4004_556E;
const INPUT_PROP_DIRECT: libc::c_int = 0x01;

#[repr(C)]
#[derive(Clone, Copy)]
struct InputId {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct UinputSetup {
    id: InputId,
    name: [u8; 80],
    ff_effects_max: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct InputAbsinfo {
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct UinputAbsSetup {
    code: u16,
    _pad: u16,
    absinfo: InputAbsinfo,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RawInputEvent {
    time: libc::timeval,
    type_: u16,
    code: u16,
    value: i32,
}

struct UinputDevice {
    fd: OwnedFd,
}

impl UinputDevice {
    fn open_raw() -> Result<OwnedFd> {
        let path = CString::new("/dev/uinput").unwrap();
        let fd = unsafe { libc::open(path.as_ptr(), libc::O_WRONLY | libc::O_NONBLOCK) };
        if fd < 0 {
            let err = std::io::Error::last_os_error();
            bail!("open(/dev/uinput) failed: {err}");
        }
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    fn ioctl_int(fd: &OwnedFd, req: libc::c_ulong, val: libc::c_int) -> Result<()> {
        let rc = unsafe { libc::ioctl(fd.as_raw_fd(), req as _, val) };
        if rc < 0 {
            bail!("ioctl({req:#x}, {val}) failed: {}", std::io::Error::last_os_error());
        }
        Ok(())
    }

    fn create_rel_and_kbd() -> Result<Self> {
        let fd = Self::open_raw()?;
        Self::ioctl_int(&fd, UI_SET_EVBIT, EV_KEY as i32)?;
        Self::ioctl_int(&fd, UI_SET_EVBIT, EV_REL as i32)?;

        for btn in [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE, BTN_SIDE, BTN_EXTRA] {
            Self::ioctl_int(&fd, UI_SET_KEYBIT, btn as i32)?;
        }
        for &k in KeyCode::ALL {
            Self::ioctl_int(&fd, UI_SET_KEYBIT, k.to_linux_evdev() as i32)?;
        }
        for rel in [REL_X, REL_Y, REL_WHEEL, REL_HWHEEL] {
            Self::ioctl_int(&fd, UI_SET_RELBIT, rel as i32)?;
        }

        Self::finalize_device(&fd, b"DistanceGaming Virtual Kbd+Mouse", 0x0001)?;
        Ok(Self { fd })
    }

    fn create_abs_pointer() -> Result<Self> {
        let fd = Self::open_raw()?;
        Self::ioctl_int(&fd, UI_SET_EVBIT, EV_KEY as i32)?;
        Self::ioctl_int(&fd, UI_SET_EVBIT, EV_ABS as i32)?;
        let _ = Self::ioctl_int(&fd, UI_SET_PROPBIT, INPUT_PROP_DIRECT);

        for btn in [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE, BTN_SIDE, BTN_EXTRA] {
            Self::ioctl_int(&fd, UI_SET_KEYBIT, btn as i32)?;
        }
        for axis in [ABS_X, ABS_Y] {
            Self::ioctl_int(&fd, UI_SET_ABSBIT, axis as i32)?;
            let abs = UinputAbsSetup {
                code: axis,
                _pad: 0,
                absinfo: InputAbsinfo {
                    value: 0,
                    minimum: 0,
                    maximum: 65535,
                    fuzz: 0,
                    flat: 0,
                    resolution: 0,
                },
            };
            let rc = unsafe { libc::ioctl(fd.as_raw_fd(), UI_ABS_SETUP as _, &abs) };
            if rc < 0 {
                bail!("UI_ABS_SETUP failed: {}", std::io::Error::last_os_error());
            }
        }

        Self::finalize_device(&fd, b"DistanceGaming Virtual Tablet", 0x0002)?;
        Ok(Self { fd })
    }

    fn finalize_device(fd: &OwnedFd, label: &[u8], product: u16) -> Result<()> {
        let mut name = [0u8; 80];
        let copy_len = label.len().min(79);
        name[..copy_len].copy_from_slice(&label[..copy_len]);
        let setup = UinputSetup {
            id: InputId {
                bustype: 0x03, // BUS_USB
                vendor: 0x1209,
                product,
                version: 1,
            },
            name,
            ff_effects_max: 0,
        };
        let rc = unsafe { libc::ioctl(fd.as_raw_fd(), UI_DEV_SETUP as _, &setup) };
        if rc < 0 {
            bail!("UI_DEV_SETUP failed: {}", std::io::Error::last_os_error());
        }
        let rc = unsafe { libc::ioctl(fd.as_raw_fd(), UI_DEV_CREATE as _) };
        if rc < 0 {
            bail!("UI_DEV_CREATE failed: {}", std::io::Error::last_os_error());
        }
        Ok(())
    }

    fn emit(&self, type_: u16, code: u16, value: i32) -> Result<()> {
        let ev = RawInputEvent {
            time: libc::timeval {
                tv_sec: 0,
                tv_usec: 0,
            },
            type_,
            code,
            value,
        };
        let ptr = (&ev as *const RawInputEvent) as *const libc::c_void;
        let written = unsafe { libc::write(self.fd.as_raw_fd(), ptr, std::mem::size_of::<RawInputEvent>()) };
        if written < 0 {
            bail!("uinput write failed: {}", std::io::Error::last_os_error());
        }
        Ok(())
    }

    fn sync(&self) -> Result<()> {
        self.emit(EV_SYN, SYN_REPORT, 0)
    }
}

impl Drop for UinputDevice {
    fn drop(&mut self) {
        unsafe {
            libc::ioctl(self.fd.as_raw_fd(), UI_DEV_DESTROY as _);
        }
    }
}

pub struct LinuxInputInjector {
    rel_kbd: UinputDevice,
    abs_ptr: UinputDevice,
}

impl LinuxInputInjector {
    pub fn new() -> Result<Self> {
        let rel_kbd = UinputDevice::create_rel_and_kbd()?;
        let abs_ptr = UinputDevice::create_abs_pointer()?;
        Ok(Self { rel_kbd, abs_ptr })
    }
}

fn button_to_evdev(b: MouseButton) -> u16 {
    match b {
        MouseButton::Left => BTN_LEFT,
        MouseButton::Right => BTN_RIGHT,
        MouseButton::Middle => BTN_MIDDLE,
        MouseButton::Back => BTN_SIDE,
        MouseButton::Forward => BTN_EXTRA,
    }
}

impl InputInjector for LinuxInputInjector {
    fn backend_name(&self) -> &'static str {
        "Linux(/dev/uinput)"
    }

    fn inject(&mut self, event: InputEvent) -> Result<()> {
        match event {
            InputEvent::MouseAbsMove { x, y } => {
                self.abs_ptr.emit(EV_ABS, ABS_X, x as i32)?;
                self.abs_ptr.emit(EV_ABS, ABS_Y, y as i32)?;
                self.abs_ptr.sync()?;
            }
            InputEvent::MouseRelMove { dx, dy } => {
                if dx != 0 {
                    self.rel_kbd.emit(EV_REL, REL_X, dx as i32)?;
                }
                if dy != 0 {
                    self.rel_kbd.emit(EV_REL, REL_Y, dy as i32)?;
                }
                self.rel_kbd.sync()?;
            }
            InputEvent::MouseButton { button, pressed } => {
                self.rel_kbd
                    .emit(EV_KEY, button_to_evdev(button), i32::from(pressed))?;
                self.rel_kbd.sync()?;
            }
            InputEvent::MouseWheel { dx, dy } => {
                if dy != 0 {
                    self.rel_kbd.emit(EV_REL, REL_WHEEL, dy as i32)?;
                }
                if dx != 0 {
                    self.rel_kbd.emit(EV_REL, REL_HWHEEL, dx as i32)?;
                }
                self.rel_kbd.sync()?;
            }
            InputEvent::Key { key, pressed } => {
                self.rel_kbd
                    .emit(EV_KEY, key.to_linux_evdev(), i32::from(pressed))?;
                self.rel_kbd.sync()?;
            }
        }
        Ok(())
    }
}

struct XTestInjector {
    conn: RustConnection,
    root: u32,
    width: u16,
    height: u16,
}

impl XTestInjector {
    fn new() -> Result<Self> {
        let (conn, screen_num) = x11rb::connect(None).context("XTest connect failed")?;
        let screen = &conn.setup().roots[screen_num];
        Ok(Self {
            root: screen.root,
            width: screen.width_in_pixels.max(1),
            height: screen.height_in_pixels.max(1),
            conn,
        })
    }
}

impl InputInjector for XTestInjector {
    fn backend_name(&self) -> &'static str {
        "Linux(X11 XTest)"
    }

    fn inject(&mut self, event: InputEvent) -> Result<()> {
        match event {
            InputEvent::MouseAbsMove { x, y } => {
                let px = ((x as u32) * (self.width as u32) / 65535) as i16;
                let py = ((y as u32) * (self.height as u32) / 65535) as i16;
                self.conn.warp_pointer(x11rb::NONE, self.root, 0, 0, 0, 0, px, py)?;
            }
            InputEvent::MouseRelMove { dx, dy } => {
                self.conn
                    .xtest_fake_input(6, 1, 0, self.root, dx, dy, 0)?;
            }
            InputEvent::MouseButton { button, pressed } => {
                let btn = match button {
                    MouseButton::Left => 1,
                    MouseButton::Middle => 2,
                    MouseButton::Right => 3,
                    MouseButton::Back => 8,
                    MouseButton::Forward => 9,
                };
                let typ = if pressed { 4 } else { 5 };
                self.conn
                    .xtest_fake_input(typ, btn, 0, self.root, 0, 0, 0)?;
            }
            InputEvent::MouseWheel { dx: _, dy } => {
                if dy != 0 {
                    let btn = if dy > 0 { 4 } else { 5 };
                    for _ in 0..dy.abs().min(5) {
                        self.conn.xtest_fake_input(4, btn, 0, self.root, 0, 0, 0)?;
                        self.conn.xtest_fake_input(5, btn, 0, self.root, 0, 0, 0)?;
                    }
                }
            }
            InputEvent::Key { key, pressed } => {
                let x11_keycode = (key.to_linux_evdev() + 8) as u8;
                let typ = if pressed { 2 } else { 3 };
                self.conn
                    .xtest_fake_input(typ, x11_keycode, 0, self.root, 0, 0, 0)?;
            }
        }
        let _ = self.conn.flush();
        Ok(())
    }
}

struct NoopInjector;
impl InputInjector for NoopInjector {
    fn backend_name(&self) -> &'static str {
        "ReadOnly(no /dev/uinput perm)"
    }

    fn inject(&mut self, _event: InputEvent) -> Result<()> {
        Ok(())
    }
}

pub fn create_fallback_injector() -> Box<dyn InputInjector> {
    if std::env::var_os("DISPLAY").is_some() {
        if let Ok(xtest) = XTestInjector::new() {
            return Box::new(xtest);
        }
    }
    tracing::warn!(
        "Input injection disabled: grant /dev/uinput access (e.g. `sudo usermod -aG input $USER` and udev rule) for remote mouse/keyboard."
    );
    Box::new(NoopInjector)
}

