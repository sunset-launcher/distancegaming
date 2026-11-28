use crate::protocol::InputEvent;
use eframe::Frame;
use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};

#[derive(Debug, Default, Clone, Copy)]
pub struct GrabActions {
    pub exit_fullscreen: bool,
    pub toggle_game_mode: bool,
    pub toggle_hud: bool,
    pub disconnect: bool,
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use wayland_backend::sys::client::{Backend, ObjectId};
    use wayland_client::protocol::{wl_registry, wl_seat, wl_surface::WlSurface};
    use wayland_client::{delegate_noop, Connection, Dispatch, Proxy, QueueHandle};
    use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::{
        zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1,
        zwp_keyboard_shortcuts_inhibitor_v1::{self, ZwpKeyboardShortcutsInhibitorV1},
    };
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{self, GrabMode};
    use x11rb::rust_connection::RustConnection;

    struct WaylandInhibitState {
        seat: Option<wl_seat::WlSeat>,
        mgr: Option<ZwpKeyboardShortcutsInhibitManagerV1>,
    }

    impl Dispatch<wl_registry::WlRegistry, ()> for WaylandInhibitState {
        fn event(
            state: &mut Self,
            reg: &wl_registry::WlRegistry,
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
                    "wl_seat" if state.seat.is_none() => {
                        state.seat =
                            Some(reg.bind::<wl_seat::WlSeat, _, _>(name, version.min(1), qh, ()));
                    }
                    "zwp_keyboard_shortcuts_inhibit_manager_v1" if state.mgr.is_none() => {
                        state.mgr = Some(reg.bind::<ZwpKeyboardShortcutsInhibitManagerV1, _, _>(
                            name,
                            version.min(1),
                            qh,
                            (),
                        ));
                    }
                    _ => {}
                }
            }
        }
    }

    impl Dispatch<ZwpKeyboardShortcutsInhibitorV1, ()> for WaylandInhibitState {
        fn event(
            _: &mut Self,
            _: &ZwpKeyboardShortcutsInhibitorV1,
            _: zwp_keyboard_shortcuts_inhibitor_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    delegate_noop!(WaylandInhibitState: ignore wl_seat::WlSeat);
    delegate_noop!(WaylandInhibitState: ignore ZwpKeyboardShortcutsInhibitManagerV1);

    pub enum PlatformGrab {
        Wayland {
            conn: Connection,
            inhibitor: ZwpKeyboardShortcutsInhibitorV1,
            mgr: ZwpKeyboardShortcutsInhibitManagerV1,
        },
        X11 {
            conn: RustConnection,
        },
    }

    impl Drop for PlatformGrab {
        fn drop(&mut self) {
            match self {
                Self::Wayland {
                    conn,
                    inhibitor,
                    mgr,
                } => {
                    inhibitor.destroy();
                    mgr.destroy();
                    let _ = conn.flush();
                }
                Self::X11 { conn } => {
                    let _ = xproto::ungrab_keyboard(conn, x11rb::CURRENT_TIME);
                    let _ = conn.flush();
                }
            }
        }
    }

    pub fn acquire_platform(frame: &Frame) -> Option<PlatformGrab> {
        let disp = frame.display_handle().ok()?.as_raw();
        let win = frame.window_handle().ok()?.as_raw();

        match (disp, win) {
            (RawDisplayHandle::Wayland(wd), RawWindowHandle::Wayland(ww)) => {
                let backend =
                    unsafe { Backend::from_foreign_display(wd.display.as_ptr() as *mut _) };
                let conn = Connection::from_backend(backend);
                let obj_id = unsafe {
                    ObjectId::from_ptr(WlSurface::interface(), ww.surface.as_ptr() as *mut _)
                }
                .ok()?;
                let surface = WlSurface::from_id(&conn, obj_id).ok()?;
                let mut queue = conn.new_event_queue::<WaylandInhibitState>();
                let qh = queue.handle();
                let mut state = WaylandInhibitState {
                    seat: None,
                    mgr: None,
                };
                let _reg = conn.display().get_registry(&qh, ());
                queue.roundtrip(&mut state).ok()?;

                let (Some(seat), Some(mgr)) = (state.seat.take(), state.mgr.take()) else {
                    tracing::warn!(
                        "Compositor does not expose zwp_keyboard_shortcuts_inhibit_manager_v1"
                    );
                    return None;
                };
                let inhibitor = mgr.inhibit_shortcuts(&surface, &seat, &qh, ());
                let _ = queue.roundtrip(&mut state);
                let _ = conn.flush();
                Some(PlatformGrab::Wayland {
                    conn,
                    inhibitor,
                    mgr,
                })
            }
            (_, RawWindowHandle::Xlib(xh)) => grab_x11(xh.window as u32),
            (_, RawWindowHandle::Xcb(xc)) => grab_x11(xc.window.get()),
            _ => None,
        }
    }

    fn grab_x11(window: u32) -> Option<PlatformGrab> {
        let (conn, _) = x11rb::connect(None).ok()?;
        let _ = xproto::grab_keyboard(
            &conn,
            false,
            window,
            x11rb::CURRENT_TIME,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
        )
        .ok()?
        .reply()
        .ok()?;
        let _ = conn.flush();
        Some(PlatformGrab::X11 { conn })
    }

    pub fn handles_keys_directly(_: &PlatformGrab) -> bool {
        false
    }

    pub fn poll_actions(_: &PlatformGrab) -> GrabActions {
        GrabActions::default()
    }

    pub fn drain_events(_: &PlatformGrab) -> Vec<InputEvent> {
        Vec::new()
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use super::*;
    use crate::input::keymap::KeyCode;
    use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
    use std::sync::{mpsc, Mutex, OnceLock};
    use std::thread::{self, JoinHandle};
    use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, GetForegroundWindow, GetMessageW, PostThreadMessageW, SetWindowsHookExW,
        UnhookWindowsHookEx, KBDLLHOOKSTRUCT, MSG, WH_KEYBOARD_LL, WM_KEYDOWN, WM_QUIT,
        WM_SYSKEYDOWN,
    };

    struct HookGlobals {
        active: AtomicBool,
        target_hwnd: AtomicIsize,
        ctrl_down: AtomicBool,
        alt_down: AtomicBool,
        exit_fullscreen: AtomicBool,
        toggle_game_mode: AtomicBool,
        toggle_hud: AtomicBool,
        disconnect: AtomicBool,
        tx: Mutex<Option<mpsc::Sender<InputEvent>>>,
    }

    static HOOK_GLOBALS: OnceLock<HookGlobals> = OnceLock::new();

    fn globals() -> &'static HookGlobals {
        HOOK_GLOBALS.get_or_init(|| HookGlobals {
            active: AtomicBool::new(false),
            target_hwnd: AtomicIsize::new(0),
            ctrl_down: AtomicBool::new(false),
            alt_down: AtomicBool::new(false),
            exit_fullscreen: AtomicBool::new(false),
            toggle_game_mode: AtomicBool::new(false),
            toggle_hud: AtomicBool::new(false),
            disconnect: AtomicBool::new(false),
            tx: Mutex::new(None),
        })
    }

    unsafe extern "system" fn ll_keyboard_proc(
        ncode: i32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let g = globals();
        if ncode >= 0 && g.active.load(Ordering::Relaxed) {
            let fg = GetForegroundWindow().0 as isize;
            if fg == g.target_hwnd.load(Ordering::Relaxed) {
                let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
                let msg = wparam.0 as u32;
                let pressed = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
                let vk = kb.vkCode;
                let extended = (kb.flags.0 & 1) != 0;

                if matches!(vk, 0x11 | 0xA2 | 0xA3) {
                    g.ctrl_down.store(pressed, Ordering::Relaxed);
                } else if matches!(vk, 0x12 | 0xA4 | 0xA5) {
                    g.alt_down.store(pressed, Ordering::Relaxed);
                }

                let ctrl = g.ctrl_down.load(Ordering::Relaxed);
                let alt = g.alt_down.load(Ordering::Relaxed);

                if pressed && (vk == 0x7A || (ctrl && alt && vk == 0x46)) {
                    g.exit_fullscreen.store(true, Ordering::Relaxed);
                    return LRESULT(1);
                }
                if pressed && ctrl && alt && vk == 0x51 {
                    g.disconnect.store(true, Ordering::Relaxed);
                    return LRESULT(1);
                }
                if pressed && ctrl && alt && vk == 0x47 {
                    g.toggle_game_mode.store(true, Ordering::Relaxed);
                    return LRESULT(1);
                }
                if pressed && ctrl && alt && vk == 0x4F {
                    g.toggle_hud.store(true, Ordering::Relaxed);
                    return LRESULT(1);
                }

                if let Some(kc) = KeyCode::from_windows_vk(vk)
                    .or_else(|| KeyCode::from_windows_scancode(kb.scanCode as u16, extended))
                {
                    if let Ok(guard) = g.tx.try_lock() {
                        if let Some(ref sender) = *guard {
                            let _ = sender.send(InputEvent::Key { key: kc, pressed });
                        }
                    }
                    return LRESULT(1);
                }
            }
        }
        CallNextHookEx(None, ncode, wparam, lparam)
    }

    pub struct PlatformGrab {
        thread_id: u32,
        join: Option<JoinHandle<()>>,
        rx: mpsc::Receiver<InputEvent>,
    }

    impl Drop for PlatformGrab {
        fn drop(&mut self) {
            let g = globals();
            g.active.store(false, Ordering::Relaxed);
            g.ctrl_down.store(false, Ordering::Relaxed);
            g.alt_down.store(false, Ordering::Relaxed);
            if let Ok(mut guard) = g.tx.lock() {
                *guard = None;
            }
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
            if let Some(h) = self.join.take() {
                let _ = h.join();
            }
        }
    }

    pub fn acquire_platform(frame: &Frame) -> Option<PlatformGrab> {
        let win = frame.window_handle().ok()?.as_raw();
        let RawWindowHandle::Win32(wh) = win else {
            return None;
        };
        let hwnd = wh.hwnd.get();
        let (tx, rx) = mpsc::channel();
        let (tid_tx, tid_rx) = mpsc::channel();

        let g = globals();
        g.target_hwnd.store(hwnd, Ordering::Relaxed);
        g.ctrl_down.store(false, Ordering::Relaxed);
        g.alt_down.store(false, Ordering::Relaxed);
        g.exit_fullscreen.store(false, Ordering::Relaxed);
        g.toggle_game_mode.store(false, Ordering::Relaxed);
        g.toggle_hud.store(false, Ordering::Relaxed);
        g.disconnect.store(false, Ordering::Relaxed);
        if let Ok(mut guard) = g.tx.lock() {
            *guard = Some(tx);
        }
        g.active.store(true, Ordering::Relaxed);

        let join = thread::spawn(move || unsafe {
            let tid = GetCurrentThreadId();
            let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), None, 0).ok();
            let _ = tid_tx.send((tid, hook.is_some()));
            if let Some(hk) = hook {
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {}
                let _ = UnhookWindowsHookEx(hk);
            }
        });

        let Ok((thread_id, ok)) = tid_rx.recv() else {
            return None;
        };
        if !ok {
            let _ = join.join();
            return None;
        }

        Some(PlatformGrab {
            thread_id,
            join: Some(join),
            rx,
        })
    }

    pub fn handles_keys_directly(_: &PlatformGrab) -> bool {
        true
    }

    pub fn poll_actions(_: &PlatformGrab) -> GrabActions {
        let g = globals();
        GrabActions {
            exit_fullscreen: g.exit_fullscreen.swap(false, Ordering::Relaxed),
            toggle_game_mode: g.toggle_game_mode.swap(false, Ordering::Relaxed),
            toggle_hud: g.toggle_hud.swap(false, Ordering::Relaxed),
            disconnect: g.disconnect.swap(false, Ordering::Relaxed),
        }
    }

    pub fn drain_events(grab: &PlatformGrab) -> Vec<InputEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = grab.rx.try_recv() {
            out.push(ev);
        }
        out
    }
}

pub struct KeyboardGrab {
    inner: Option<platform::PlatformGrab>,
}

impl KeyboardGrab {
    pub fn new() -> Self {
        Self { inner: None }
    }

    pub fn is_active(&self) -> bool {
        self.inner.is_some()
    }

    pub fn acquire(&mut self, frame: &Frame) {
        if self.inner.is_some() {
            return;
        }
        self.inner = platform::acquire_platform(frame);
        if self.inner.is_some() {
            tracing::info!("Exclusive fullscreen keyboard grab acquired");
        }
    }

    pub fn release(&mut self) {
        if self.inner.take().is_some() {
            tracing::info!("Exclusive fullscreen keyboard grab released");
        }
    }

    pub fn handles_keys_directly(&self) -> bool {
        self.inner
            .as_ref()
            .is_some_and(platform::handles_keys_directly)
    }

    pub fn poll_actions(&self) -> GrabActions {
        self.inner
            .as_ref()
            .map_or_else(GrabActions::default, platform::poll_actions)
    }

    pub fn drain_hook_events(&self) -> Vec<InputEvent> {
        self.inner
            .as_ref()
            .map_or_else(Vec::new, platform::drain_events)
    }
}

impl Default for KeyboardGrab {
    fn default() -> Self {
        Self::new()
    }
}
