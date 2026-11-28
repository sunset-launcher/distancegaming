use crate::client::ClientEngine;
use crate::config::{
    generate_password, load_persisted_state, save_persisted_state, AppStatePersist, ClientConfig,
    HostConfig, QualityPreset, RecentHost, StreamSettings, DEFAULT_PORT,
};
use crate::host::HostEngine;
use crate::input::grab::KeyboardGrab;
use crate::input::keymap::KeyCode;
use crate::protocol::{InputEvent, MouseButton};
use crate::stun::{discover_local_ipv4, discover_public_ipv4};
use eframe::egui::{
    self, Color32, CursorGrab, Event, ImageData, Key, Modifiers, PointerButton, Pos2, Rect,
    RichText, Rounding, Stroke, TextureHandle, TextureOptions, Vec2, ViewportCommand,
};
use parking_lot::Mutex;
use std::sync::Arc;
use std::thread;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    Connect,
    Host,
}

#[derive(Clone)]
struct StunState {
    public_ip: Option<String>,
    local_ip: Option<String>,
    loading: bool,
    error: Option<String>,
}

pub struct DistanceGamingApp {
    tab: ActiveTab,
    persist: AppStatePersist,

    // Connect form
    remote_addr: String,
    connect_password: String,
    connect_preset: QualityPreset,
    connect_settings: StreamSettings,
    connect_audio: bool,
    connect_error: Option<String>,

    // Host form
    host_port_str: String,
    host_password: String,
    show_host_password: bool,
    host_monitor: usize,
    host_preset: QualityPreset,
    host_settings: StreamSettings,
    host_audio: bool,
    host_test_pattern: bool,
    host_error: Option<String>,
    host_engine: Option<HostEngine>,
    stun: Arc<Mutex<StunState>>,

    // Viewer state
    client_engine: Option<ClientEngine>,
    frame_tex: Option<TextureHandle>,
    last_frame_gen: u64,
    game_mode: bool,
    show_hud: bool,
    fullscreen: bool,
    kb_grab: KeyboardGrab,
    last_modifiers: Modifiers,
    last_abs_sent: Option<(u16, u16)>,
}

impl DistanceGamingApp {
    pub fn new(_cc: &eframe::CreationContext<'_>, auto_connect: Option<ClientConfig>) -> Self {
        let persist = load_persisted_state();
        let default_addr = persist
            .recent_hosts
            .first()
            .map(|h| h.addr.clone())
            .unwrap_or_else(|| format!("127.0.0.1:{DEFAULT_PORT}"));
        let default_port = persist.last_host_port.unwrap_or(DEFAULT_PORT);

        let local_ip = discover_local_ipv4().map(|ip| ip.to_string());
        let stun = Arc::new(Mutex::new(StunState {
            public_ip: None,
            local_ip,
            loading: true,
            error: None,
        }));
        Self::spawn_stun_probe(Arc::clone(&stun));

        let mut app = Self {
            tab: ActiveTab::Connect,
            persist,
            remote_addr: default_addr,
            connect_password: String::new(),
            connect_preset: QualityPreset::BalancedGaming,
            connect_settings: QualityPreset::BalancedGaming.to_settings(true),
            connect_audio: true,
            connect_error: None,

            host_port_str: default_port.to_string(),
            host_password: generate_password(10),
            show_host_password: true,
            host_monitor: 0,
            host_preset: QualityPreset::BalancedGaming,
            host_settings: QualityPreset::BalancedGaming.to_settings(true),
            host_audio: true,
            host_test_pattern: false,
            host_error: None,
            host_engine: None,
            stun,

            client_engine: None,
            frame_tex: None,
            last_frame_gen: 0,
            game_mode: false,
            show_hud: true,
            fullscreen: false,
            kb_grab: KeyboardGrab::new(),
            last_modifiers: Modifiers::NONE,
            last_abs_sent: None,
        };

        if let Some(cfg) = auto_connect {
            app.remote_addr = cfg.remote_addr.clone();
            app.connect_password = cfg.password.clone();
            app.connect_settings = cfg.settings;
            app.connect_audio = cfg.audio_playback;
            app.try_connect(None);
        }

        app
    }

    fn spawn_stun_probe(stun: Arc<Mutex<StunState>>) {
        {
            let mut g = stun.lock();
            g.loading = true;
            g.error = None;
        }
        thread::spawn(move || {
            let local = discover_local_ipv4().map(|ip| ip.to_string());
            match discover_public_ipv4() {
                Ok(ip) => {
                    let mut g = stun.lock();
                    g.public_ip = Some(ip.to_string());
                    g.local_ip = local;
                    g.loading = false;
                }
                Err(e) => {
                    let mut g = stun.lock();
                    g.local_ip = local;
                    g.loading = false;
                    g.error = Some(format!("STUN недоступен: {e}"));
                }
            }
        });
    }

    fn try_connect(&mut self, ctx: Option<egui::Context>) {
        self.connect_error = None;
        let mut settings = self.connect_settings;
        settings.audio_enabled = self.connect_audio;
        let addr = normalize_addr(&self.remote_addr);
        self.remote_addr = addr.clone();

        let cfg = ClientConfig {
            remote_addr: addr.clone(),
            password: self.connect_password.clone(),
            settings: settings.sanitized(),
            audio_playback: self.connect_audio,
        };

        match ClientEngine::connect(cfg, ctx) {
            Ok(client) => {
                self.client_engine = Some(client);
                self.last_frame_gen = 0;
                self.game_mode = false;
                self.show_hud = true;
                self.last_modifiers = Modifiers::NONE;

                self.persist.recent_hosts.retain(|h| h.addr != addr);
                self.persist.recent_hosts.insert(
                    0,
                    RecentHost {
                        addr: addr.clone(),
                        label: addr,
                    },
                );
                self.persist.recent_hosts.truncate(6);
                save_persisted_state(&self.persist);
            }
            Err(e) => {
                self.connect_error = Some(format!("{e:#}"));
            }
        }
    }

    fn try_start_host(&mut self) {
        self.host_error = None;
        let port: u16 = match self.host_port_str.trim().parse() {
            Ok(p) if p > 0 => p,
            _ => {
                self.host_error = Some("Укажите корректный UDP порт (1..65535)".to_string());
                return;
            }
        };
        if self.host_password.trim().is_empty() {
            self.host_error = Some("Пароль не может быть пустым".to_string());
            return;
        }
        let mut settings = self.host_settings;
        settings.audio_enabled = self.host_audio;
        let cfg = HostConfig {
            bind_ip: "0.0.0.0".to_string(),
            port,
            password: self.host_password.clone(),
            monitor_index: self.host_monitor,
            use_mock_capture: self.host_test_pattern,
            settings: settings.sanitized(),
        };

        match HostEngine::start(cfg) {
            Ok(engine) => {
                self.host_engine = Some(engine);
                self.persist.last_host_port = Some(port);
                save_persisted_state(&self.persist);
            }
            Err(e) => {
                self.host_error = Some(format!("{e:#}"));
            }
        }
    }

    fn set_fullscreen(&mut self, ctx: &egui::Context, frame: &eframe::Frame, enable: bool) {
        if self.fullscreen == enable {
            return;
        }
        self.fullscreen = enable;
        ctx.send_viewport_cmd(ViewportCommand::Fullscreen(enable));
        if enable {
            self.kb_grab.acquire(frame);
        } else {
            self.kb_grab.release();
            self.release_remote_modifiers();
        }
    }

    fn release_remote_modifiers(&mut self) {
        if let Some(ref client) = self.client_engine {
            client.send_input_batch(&[
                InputEvent::Key {
                    key: KeyCode::LCtrl,
                    pressed: false,
                },
                InputEvent::Key {
                    key: KeyCode::LShift,
                    pressed: false,
                },
                InputEvent::Key {
                    key: KeyCode::LAlt,
                    pressed: false,
                },
                InputEvent::Key {
                    key: KeyCode::LMeta,
                    pressed: false,
                },
            ]);
        }
        self.last_modifiers = Modifiers::NONE;
    }

    fn disconnect_viewer(&mut self, ctx: &egui::Context) {
        if self.game_mode {
            self.set_game_mode(ctx, false);
        }
        if self.fullscreen {
            self.fullscreen = false;
            ctx.send_viewport_cmd(ViewportCommand::Fullscreen(false));
        }
        self.kb_grab.release();
        self.release_remote_modifiers();
        if let Some(c) = self.client_engine.take() {
            c.disconnect();
        }
        self.frame_tex = None;
    }

    fn set_game_mode(&mut self, ctx: &egui::Context, enable: bool) {
        self.game_mode = enable;
        if enable {
            ctx.send_viewport_cmd(ViewportCommand::CursorGrab(CursorGrab::Locked));
            ctx.send_viewport_cmd(ViewportCommand::CursorVisible(false));
        } else {
            ctx.send_viewport_cmd(ViewportCommand::CursorGrab(CursorGrab::None));
            ctx.send_viewport_cmd(ViewportCommand::CursorVisible(true));
        }
    }

    fn render_launcher(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("dg_top")
            .frame(
                egui::Frame::none()
                    .fill(Color32::from_rgb(18, 21, 28))
                    .inner_margin(egui::Margin::symmetric(20.0, 12.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("DistanceGaming")
                            .size(22.0)
                            .strong()
                            .color(Color32::from_rgb(240, 244, 250)),
                    );
                    ui.label(
                        RichText::new("UDP Direct Remote Desktop & Gaming")
                            .size(13.0)
                            .color(Color32::from_rgb(140, 155, 178)),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let hosting = self.host_engine.is_some();
                        let (badge_txt, badge_col) = if hosting {
                            ("HOST ACTIVE", Color32::from_rgb(34, 197, 94))
                        } else {
                            ("READY", Color32::from_rgb(96, 165, 250))
                        };
                        ui.label(RichText::new(badge_txt).strong().color(badge_col));
                    });
                });
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui
                        .selectable_label(
                            self.tab == ActiveTab::Connect,
                            RichText::new("  Подключиться к ПК  ").size(15.0),
                        )
                        .clicked()
                    {
                        self.tab = ActiveTab::Connect;
                    }
                    if ui
                        .selectable_label(
                            self.tab == ActiveTab::Host,
                            RichText::new("  Раздавать этот ПК (Хост)  ").size(15.0),
                        )
                        .clicked()
                    {
                        self.tab = ActiveTab::Host;
                    }
                });
            });

        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(Color32::from_rgb(13, 16, 22))
                    .inner_margin(egui::Margin::same(20.0)),
            )
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| match self.tab {
                    ActiveTab::Connect => self.render_connect_tab(ui, ctx),
                    ActiveTab::Host => self.render_host_tab(ui),
                });
            });
    }

    fn render_connect_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.columns(2, |cols| {
            // Left: Connection credentials
            cols[0].group(|ui| {
                ui.set_min_width(ui.available_width());
                ui.heading("Подключение по белому IP (UDP)");
                ui.add_space(8.0);

                ui.label("Адрес хоста (IP:порт):");
                ui.add(
                    egui::TextEdit::singleline(&mut self.remote_addr)
                        .hint_text("203.0.113.10:29876")
                        .desired_width(f32::INFINITY),
                );
                ui.add_space(6.0);

                ui.label("Пароль доступа:");
                ui.add(
                    egui::TextEdit::singleline(&mut self.connect_password)
                        .password(true)
                        .hint_text("Введите пароль хоста")
                        .desired_width(f32::INFINITY),
                );
                ui.add_space(10.0);

                ui.checkbox(&mut self.connect_audio, "Принимать звук с хоста (48 кГц стерео)");
                ui.add_space(10.0);

                let btn = egui::Button::new(
                    RichText::new("Подключиться по UDP")
                        .size(16.0)
                        .strong()
                        .color(Color32::WHITE),
                )
                .fill(Color32::from_rgb(37, 99, 235))
                .min_size(Vec2::new(ui.available_width(), 40.0));

                if ui.add(btn).clicked()
                    || (ui.input(|i| i.key_pressed(Key::Enter)) && !self.connect_password.is_empty())
                {
                    self.try_connect(Some(ctx.clone()));
                }

                if let Some(ref err) = self.connect_error {
                    ui.add_space(8.0);
                    ui.colored_label(Color32::from_rgb(248, 113, 113), err);
                }
            });

            if !self.persist.recent_hosts.is_empty() {
                cols[0].add_space(12.0);
                cols[0].group(|ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(RichText::new("Недавние хосты").strong());
                    ui.add_space(4.0);
                    let recent = self.persist.recent_hosts.clone();
                    for h in recent {
                        if ui.button(&h.addr).clicked() {
                            self.remote_addr = h.addr;
                        }
                    }
                });
            }

            // Right: Quality / Gaming settings
            cols[1].group(|ui| {
                ui.set_min_width(ui.available_width());
                ui.heading("Профиль качества и FPS");
                ui.add_space(8.0);
                for preset in [
                    QualityPreset::UltraLowLatency,
                    QualityPreset::BalancedGaming,
                    QualityPreset::HighQuality,
                    QualityPreset::Custom,
                ] {
                    if ui
                        .radio(self.connect_preset == preset, preset.label())
                        .clicked()
                    {
                        self.connect_preset = preset;
                        if preset != QualityPreset::Custom {
                            self.connect_settings = preset.to_settings(self.connect_audio);
                        }
                    }
                }
                ui.add_space(8.0);
                let mut fps_val = self.connect_settings.fps as i32;
                if ui
                    .add(egui::Slider::new(&mut fps_val, 30..=120).text("FPS"))
                    .changed()
                {
                    self.connect_preset = QualityPreset::Custom;
                    self.connect_settings.fps = fps_val as u16;
                }
                let mut kbps = self.connect_settings.bitrate_kbps as i32;
                if ui
                    .add(egui::Slider::new(&mut kbps, 2000..=40000).text("Битрейт (kbps)"))
                    .changed()
                {
                    self.connect_preset = QualityPreset::Custom;
                    self.connect_settings.bitrate_kbps = kbps as u32;
                }
                let mut max_w = self.connect_settings.max_width as i32;
                let mut max_h = self.connect_settings.max_height as i32;
                ui.horizontal(|ui| {
                    ui.label("Макс. разрешение:");
                    if ui
                        .add(egui::DragValue::new(&mut max_w).range(640..=3840).speed(16))
                        .changed()
                    {
                        self.connect_preset = QualityPreset::Custom;
                        self.connect_settings.max_width = (max_w as u16) & !1;
                    }
                    ui.label("×");
                    if ui
                        .add(egui::DragValue::new(&mut max_h).range(480..=2160).speed(16))
                        .changed()
                    {
                        self.connect_preset = QualityPreset::Custom;
                        self.connect_settings.max_height = (max_h as u16) & !1;
                    }
                });

                ui.add_space(12.0);
                ui.separator();
                ui.label(RichText::new("Горячие клавиши в сессии:").strong());
                ui.label("• Ctrl + Alt + G — Игровой режим (захват мыши для FPS-игр)");
                ui.label("• Ctrl + Alt + O — Показать / скрыть оверлей статистики");
                ui.label("• F11 — Полный экран");
                ui.label("• Ctrl + Alt + Q — Отключиться");
            });
        });
    }

    fn render_host_tab(&mut self, ui: &mut egui::Ui) {
        let stun_snapshot = self.stun.lock().clone();

        ui.columns(2, |cols| {
            cols[0].group(|ui| {
                ui.set_min_width(ui.available_width());
                ui.heading("Ваш адрес (Белый IP + UDP)");
                ui.add_space(8.0);

                let port_num: u16 = self.host_port_str.trim().parse().unwrap_or(DEFAULT_PORT);
                if stun_snapshot.loading {
                    ui.label("Определение белого IP через STUN...");
                } else if let Some(ref pub_ip) = stun_snapshot.public_ip {
                    let full_addr = format!("{pub_ip}:{port_num}");
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(&full_addr)
                                .size(20.0)
                                .strong()
                                .color(Color32::from_rgb(74, 222, 128)),
                        );
                        if ui.button("Копировать").clicked() {
                            ui.output_mut(|o| o.copied_text = full_addr.clone());
                        }
                    });
                } else {
                    ui.colored_label(
                        Color32::from_rgb(251, 191, 36),
                        stun_snapshot
                            .error
                            .as_deref()
                            .unwrap_or("Белый IP не определён"),
                    );
                }

                if let Some(ref lan) = stun_snapshot.local_ip {
                    ui.label(format!("Локальный LAN IP: {lan}:{port_num}"));
                }
                if ui.button("Обновить белый IP (STUN)").clicked() {
                    Self::spawn_stun_probe(Arc::clone(&self.stun));
                }

                ui.add_space(10.0);
                ui.separator();
                ui.add_space(6.0);

                let running = self.host_engine.is_some();
                ui.add_enabled_ui(!running, |ui| {
                    ui.horizontal(|ui| {
                        ui.label("UDP порт:");
                        ui.add(egui::TextEdit::singleline(&mut self.host_port_str).desired_width(90.0));
                        ui.label("Монитор #:");
                        ui.add(egui::DragValue::new(&mut self.host_monitor).range(0..=7));
                    });
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.label("Пароль:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.host_password)
                                .password(!self.show_host_password)
                                .desired_width(160.0),
                        );
                        if ui.button("Сген.").clicked() {
                            self.host_password = generate_password(10);
                        }
                        if ui.button("Коп.").clicked() {
                            ui.output_mut(|o| o.copied_text = self.host_password.clone());
                        }
                    });
                    ui.checkbox(&mut self.show_host_password, "Показывать пароль");
                    ui.checkbox(&mut self.host_audio, "Передавать звук с ПК (Loopback)");
                    ui.checkbox(&mut self.host_test_pattern, "Тестовый паттерн (без захвата экрана)");
                });

                ui.add_space(10.0);
                if running {
                    let stop_btn = egui::Button::new(
                        RichText::new("Остановить хост")
                            .size(16.0)
                            .strong()
                            .color(Color32::WHITE),
                    )
                    .fill(Color32::from_rgb(220, 38, 38))
                    .min_size(Vec2::new(ui.available_width(), 40.0));
                    if ui.add(stop_btn).clicked() {
                        if let Some(h) = self.host_engine.take() {
                            h.stop();
                        }
                    }
                } else {
                    let start_btn = egui::Button::new(
                        RichText::new("Запустить хост (слушать UDP)")
                            .size(16.0)
                            .strong()
                            .color(Color32::WHITE),
                    )
                    .fill(Color32::from_rgb(22, 163, 74))
                    .min_size(Vec2::new(ui.available_width(), 40.0));
                    if ui.add(start_btn).clicked() {
                        self.try_start_host();
                    }
                }

                if let Some(ref err) = self.host_error {
                    ui.add_space(6.0);
                    ui.colored_label(Color32::from_rgb(248, 113, 113), err);
                }
            });

            cols[1].group(|ui| {
                ui.set_min_width(ui.available_width());
                ui.heading("Параметры трансляции и статус");
                ui.add_space(8.0);

                if let Some(ref engine) = self.host_engine {
                    let st = engine.stats();
                    ui.label(format!("Слушает: {}", st.local_addr));
                    ui.label(format!("Захват видео: {}", st.capture_backend));
                    ui.label(format!("Ввод (мышь/клав): {}", st.input_backend));
                    ui.label(format!("Звук: {}", st.audio_backend));
                    ui.separator();
                    if let Some(ref cli) = st.connected_client {
                        ui.colored_label(
                            Color32::from_rgb(74, 222, 128),
                            format!("Клиент подключён: {cli}"),
                        );
                    } else {
                        ui.label("Ожидание подключения клиента...");
                    }
                    ui.label(format!(
                        "FPS: {:.1} | Поток: {:.1} Мбит/с | Кадров: {}",
                        st.fps,
                        st.bitrate_kbps as f32 / 1000.0,
                        st.frames_sent
                    ));
                } else {
                    for preset in [
                        QualityPreset::UltraLowLatency,
                        QualityPreset::BalancedGaming,
                        QualityPreset::HighQuality,
                    ] {
                        if ui
                            .radio(self.host_preset == preset, preset.label())
                            .clicked()
                        {
                            self.host_preset = preset;
                            self.host_settings = preset.to_settings(self.host_audio);
                        }
                    }
                    let mut fps_val = self.host_settings.fps as i32;
                    if ui
                        .add(egui::Slider::new(&mut fps_val, 30..=120).text("Макс. FPS"))
                        .changed()
                    {
                        self.host_settings.fps = fps_val as u16;
                    }
                    let mut kbps = self.host_settings.bitrate_kbps as i32;
                    if ui
                        .add(egui::Slider::new(&mut kbps, 2000..=40000).text("Макс. битрейт (kbps)"))
                        .changed()
                    {
                        self.host_settings.bitrate_kbps = kbps as u32;
                    }
                }

                ui.add_space(10.0);
                ui.separator();
                ui.label(RichText::new("Важно для белого IP:").strong());
                ui.label("1. Если ПК за роутером — пробросьте UDP порт (по умолчанию 29876) на этот ПК.");
                ui.label("2. Разрешите входящий UDP на порту 29876 в файрволе (Windows Defender / nftables).");
                ui.label("3. На Linux Wayland/Hyprland для удалённого управления нужен доступ к /dev/uinput.");
            });
        });
    }

    fn render_viewer(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        let Some(ref client) = self.client_engine else {
            return;
        };

        let stats = client.stats();
        if let Some(ref reason) = stats.disconnect_reason {
            self.connect_error = Some(reason.clone());
            self.disconnect_viewer(ctx);
            return;
        }

        if let Some(decoded) = client.latest_frame_if_newer(self.last_frame_gen) {
            self.last_frame_gen = decoded.generation;
            let img_data = ImageData::Color(Arc::clone(&decoded.image));
            match self.frame_tex {
                Some(ref mut tex) => tex.set(img_data, TextureOptions::LINEAR),
                None => {
                    self.frame_tex = Some(ctx.load_texture(
                        "remote_frame",
                        img_data,
                        TextureOptions::LINEAR,
                    ));
                }
            }
        }

        // Check viewer hotkeys (from egui and/or Win32 LL keyboard grab)
        let actions = self.kb_grab.poll_actions();
        let mut toggle_game_mode = actions.toggle_game_mode;
        let mut toggle_hud = actions.toggle_hud;
        let mut toggle_fullscreen = actions.exit_fullscreen;
        let mut want_disconnect = actions.disconnect;

        if !self.kb_grab.handles_keys_directly() {
            ctx.input(|i| {
                let ca = i.modifiers.ctrl && i.modifiers.alt;
                if ca && i.key_pressed(Key::G) {
                    toggle_game_mode = true;
                }
                if ca && i.key_pressed(Key::O) {
                    toggle_hud = true;
                }
                if ca && i.key_pressed(Key::Q) {
                    want_disconnect = true;
                }
                if i.key_pressed(Key::F11) || (ca && i.key_pressed(Key::F)) {
                    toggle_fullscreen = true;
                }
            });
        }

        if want_disconnect {
            self.disconnect_viewer(ctx);
            return;
        }
        if toggle_game_mode {
            let gm = !self.game_mode;
            self.set_game_mode(ctx, gm);
        }
        if toggle_hud {
            self.show_hud = !self.show_hud;
        }
        if toggle_fullscreen {
            let fs = !self.fullscreen;
            self.set_fullscreen(ctx, frame, fs);
        }

        let mut video_rect = Rect::NOTHING;

        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(Color32::BLACK))
            .show(ctx, |ui| {
                let avail = ui.available_rect_before_wrap();
                if let Some(ref tex) = self.frame_tex {
                    let tex_size = tex.size_vec2();
                    let scale = (avail.width() / tex_size.x.max(1.0))
                        .min(avail.height() / tex_size.y.max(1.0));
                    let draw_size = tex_size * scale;
                    video_rect = Rect::from_center_size(avail.center(), draw_size);
                    ui.painter().image(
                        tex.id(),
                        video_rect,
                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                        Color32::WHITE,
                    );
                } else {
                    ui.centered_and_justified(|ui| {
                        ui.label(
                            RichText::new("Ожидание первого видеокадра H.264...")
                                .size(18.0)
                                .color(Color32::LIGHT_GRAY),
                        );
                    });
                }

                // Forward input when pointer is over canvas or in game mode
                self.forward_input_events(ctx, video_rect);

                // Optional floating HUD overlay
                if self.show_hud {
                    self.render_hud(ui, ctx, frame, &stats);
                }
            });
    }

    fn forward_input_events(&mut self, ctx: &egui::Context, video_rect: Rect) {
        let hook_events = self.kb_grab.drain_hook_events();
        let direct_keys = self.kb_grab.handles_keys_directly();

        let Some(ref client) = self.client_engine else {
            return;
        };
        let mut batch: Vec<InputEvent> = hook_events;
        let game_mode = self.game_mode;
        let pointer_wants_hud = ctx.is_pointer_over_area() && self.show_hud && !game_mode;

        let (events, cur_mods) = ctx.input(|i| (i.events.clone(), i.modifiers));

        if !direct_keys {
            // Emit modifier key transitions
            let mod_pairs = [
                (self.last_modifiers.ctrl, cur_mods.ctrl, KeyCode::LCtrl),
                (self.last_modifiers.shift, cur_mods.shift, KeyCode::LShift),
                (self.last_modifiers.alt, cur_mods.alt, KeyCode::LAlt),
                (self.last_modifiers.mac_cmd, cur_mods.mac_cmd, KeyCode::LMeta),
            ];
            for (was, now, kc) in mod_pairs {
                if was != now {
                    batch.push(InputEvent::Key {
                        key: kc,
                        pressed: now,
                    });
                }
            }
            self.last_modifiers = cur_mods;
        }

        for ev in events {
            match ev {
                Event::MouseMoved(delta) if game_mode => {
                    let dx = delta.x.round().clamp(i16::MIN as f32, i16::MAX as f32) as i16;
                    let dy = delta.y.round().clamp(i16::MIN as f32, i16::MAX as f32) as i16;
                    if dx != 0 || dy != 0 {
                        batch.push(InputEvent::MouseRelMove { dx, dy });
                    }
                }
                Event::PointerMoved(pos) if !game_mode && !pointer_wants_hud => {
                    if video_rect.width() > 1.0 && video_rect.height() > 1.0 && video_rect.contains(pos) {
                        let nx = ((pos.x - video_rect.left()) / video_rect.width()).clamp(0.0, 1.0);
                        let ny = ((pos.y - video_rect.top()) / video_rect.height()).clamp(0.0, 1.0);
                        let ax = (nx * 65535.0).round() as u16;
                        let ay = (ny * 65535.0).round() as u16;
                        if self.last_abs_sent != Some((ax, ay)) {
                            self.last_abs_sent = Some((ax, ay));
                            batch.push(InputEvent::MouseAbsMove { x: ax, y: ay });
                        }
                    }
                }
                Event::PointerButton {
                    button, pressed, ..
                } if !pointer_wants_hud => {
                    let mb = match button {
                        PointerButton::Primary => MouseButton::Left,
                        PointerButton::Secondary => MouseButton::Right,
                        PointerButton::Middle => MouseButton::Middle,
                        PointerButton::Extra1 => MouseButton::Back,
                        PointerButton::Extra2 => MouseButton::Forward,
                    };
                    batch.push(InputEvent::MouseButton {
                        button: mb,
                        pressed,
                    });
                }
                Event::MouseWheel { delta, .. } if !pointer_wants_hud => {
                    let dy = if delta.y > 0.1 {
                        1
                    } else if delta.y < -0.1 {
                        -1
                    } else {
                        0
                    };
                    let dx = if delta.x > 0.1 {
                        1
                    } else if delta.x < -0.1 {
                        -1
                    } else {
                        0
                    };
                    if dx != 0 || dy != 0 {
                        batch.push(InputEvent::MouseWheel { dx, dy });
                    }
                }
                Event::Key {
                    key,
                    physical_key,
                    pressed,
                    repeat,
                    modifiers,
                } if !direct_keys => {
                    // Do not forward local shortcut combos
                    if modifiers.ctrl && modifiers.alt && matches!(key, Key::G | Key::O | Key::Q | Key::F) {
                        continue;
                    }
                    if key == Key::F11 {
                        continue;
                    }
                    if repeat {
                        continue;
                    }
                    let target_key = physical_key.unwrap_or(key);
                    if let Some(kc) = KeyCode::from_egui_key(target_key) {
                        batch.push(InputEvent::Key { key: kc, pressed });
                    }
                }
                _ => {}
            }
        }

        if !batch.is_empty() {
            client.send_input_batch(&batch);
        }
    }

    fn render_hud(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        frame: &eframe::Frame,
        stats: &crate::client::ClientStatsSnapshot,
    ) {
        let mut disconnect_clicked = false;
        let mut toggle_gm_clicked = false;
        let mut toggle_fs_clicked = false;

        egui::Area::new(egui::Id::new("dg_hud"))
            .anchor(egui::Align2::CENTER_TOP, Vec2::new(0.0, 8.0))
            .show(ctx, |ui| {
                egui::Frame::none()
                    .fill(Color32::from_rgba_unmultiplied(15, 20, 28, 215))
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(55, 65, 81)))
                    .rounding(Rounding::same(8.0))
                    .inner_margin(egui::Margin::symmetric(12.0, 6.0))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!(
                                    "{} | {:.0} FPS | RTT {:.1} ms | {:.1} Mbps | FEC {}",
                                    stats.remote_addr,
                                    stats.fps,
                                    stats.rtt_ms,
                                    stats.bitrate_kbps as f32 / 1000.0,
                                    stats.fec_recoveries
                                ))
                                .color(Color32::from_rgb(229, 231, 235))
                                .small(),
                            );
                            ui.separator();
                            if let Some(ref client) = self.client_engine {
                                let mut muted = client.is_audio_muted();
                                let audio_lbl = if muted { "Звук: Выкл" } else { "Звук: Вкл" };
                                if ui.small_button(audio_lbl).clicked() {
                                    muted = !muted;
                                    client.set_audio_muted(muted);
                                }
                                if ui.small_button("Ключ. кадр").clicked() {
                                    client.request_keyframe();
                                }
                            }
                            let gm_lbl = if self.game_mode {
                                "FPS-мышь: ВКЛ (Ctrl+Alt+G)"
                            } else {
                                "FPS-мышь (Ctrl+Alt+G)"
                            };
                            if ui.small_button(gm_lbl).clicked() {
                                toggle_gm_clicked = true;
                            }
                            if self.kb_grab.is_active() {
                                ui.label(
                                    RichText::new("🔒 Клавиатура захвачена (F11 — выход)")
                                        .color(Color32::from_rgb(74, 222, 128))
                                        .small(),
                                );
                                ui.separator();
                            }
                            if ui.small_button("F11").clicked() {
                                toggle_fs_clicked = true;
                            }
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("Откл.").color(Color32::WHITE).small(),
                                    )
                                    .fill(Color32::from_rgb(185, 28, 28)),
                                )
                                .clicked()
                            {
                                disconnect_clicked = true;
                            }
                        });
                    });
            });

        let _ = ui;
        if disconnect_clicked {
            self.disconnect_viewer(ctx);
        } else if toggle_gm_clicked {
            let gm = !self.game_mode;
            self.set_game_mode(ctx, gm);
        } else if toggle_fs_clicked {
            let fs = !self.fullscreen;
            self.set_fullscreen(ctx, frame, fs);
        }
    }
}

impl eframe::App for DistanceGamingApp {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        if self.client_engine.is_some() {
            self.render_viewer(ctx, frame);
            let interval_ms = if self.kb_grab.handles_keys_directly() {
                16
            } else {
                250
            };
            ctx.request_repaint_after(std::time::Duration::from_millis(interval_ms));
        } else {
            self.render_launcher(ctx);
            if self.host_engine.is_some() || self.stun.lock().loading {
                ctx.request_repaint_after(std::time::Duration::from_millis(300));
            }
        }
    }
}

fn normalize_addr(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return format!("127.0.0.1:{DEFAULT_PORT}");
    }
    if s.contains(':') {
        s.to_string()
    } else {
        format!("{s}:{DEFAULT_PORT}")
    }
}

