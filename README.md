# DistanceGaming

[![CI](https://github.com/sunset-launcher/distancegaming/actions/workflows/ci.yml/badge.svg)](https://github.com/sunset-launcher/distancegaming/actions/workflows/ci.yml)

Приложение на **Rust** для удалённого управления ПК и стриминга игр с минимальной задержкой (в духе AnyDesk / Parsec), работающее **напрямую по UDP** с использованием **белого (публичного) IP**.

> Готовые сборки для **Linux** и **Windows** автоматически собираются в [GitHub Actions](https://github.com/sunset-launcher/distancegaming/actions), а при создании тега `v*` (например, `v0.1.0`) публикуются в GitHub Releases.

## Основные возможности
- **Прямой UDP-транспорт** без ретрансляторов-посредников: минимальный пинг и джиттер.
- **Определение белого IP (STUN)**: автоматическое определение публичного IPv4 на вкладке хоста и командой `distancegaming stun`.
- **Видеопоток H.264 (OpenH264)** с низкой задержкой, до 60–120 FPS и сменой битрейта/разрешения.
- **Защита от потерь UDP (XOR FEC + PLI)**: восстановление потерянных пакетов на лету без ожидания повторной TCP-передачи + быстрый запрос ключевого кадра при сильных потерях.
- **Стерео-звук 48 кГц (IMA-ADPCM по UDP)** с низколатентным jitter-буфером (~20–40 мс):
  - **Linux**: захват системного звука через `parec` / `pw-record` (PulseAudio/PipeWire monitor) и воспроизведение через `pacat` / `pw-play`.
  - **Windows**: нативный WASAPI Loopback + WASAPI Render.
- **Шифрование и авторизация**: `PBKDF2-HMAC-SHA256` + `HKDF` + `ChaCha20-Poly1305` (AEAD) с защитой от повторов (replay-window) и защитой от UDP-амплификации (challenge-response).
- **Игровой ввод**:
  - Обычный режим (абсолютные координаты мыши для рабочего стола).
  - **Игровой FPS-режим (`Ctrl+Alt+G`)**: захват курсора и передача относительных дельт мыши + физические сканкоды клавиатуры (WASD работает при любой раскладке).
- **Кроссплатформенность**:
  - **Linux**: Wayland (`zwlr_screencopy_manager_v1` — Hyprland, Sway, wlroots) + X11 (`MIT-SHM` / `GetImage`), ввод через `/dev/uinput` (два виртуальных устройства: клавиатура+относительная мышь и абсолютный планшет) с fallback на X11 XTest.
  - **Windows**: DXGI Desktop Duplication (с fallback на GDI BitBlt), ввод через Win32 `SendInput`, звук через WASAPI.

## Быстрый старт

### Сборка
```bash
cargo build --release
```
*(Совет: если установить `nasm` и пересобрать проект, OpenH264 автоматически включит x86_64 SIMD-ассемблер и станет ~2–3× быстрее при 1080p60+).*

### Запуск GUI (как AnyDesk)
```bash
./target/release/distancegaming
```
1. На ПК-хосте откройте вкладку **«Раздавать этот ПК (Хост)»**, скопируйте показанный **белый IP:порт** (по умолчанию UDP `29876`) и пароль, нажмите **«Запустить хост»**.
2. На клиентском ПК откройте вкладку **«Подключиться к ПК»**, введите `IP:порт` и пароль, выберите профиль качества и нажмите **«Подключиться по UDP»**.

### Запуск из терминала (CLI)
```bash
# Узнать свой белый IP
./target/release/distancegaming stun

# Запустить хост без GUI (например, на сервере/игровом ПК)
./target/release/distancegaming host --port 29876 --password MYPASS --fps 60 --bitrate 14000

# Подключиться сразу к хосту в окно просмотра
./target/release/distancegaming connect 203.0.113.10:29876 --password MYPASS
```

## Настройка белого IP и прав в Linux

1. **Проброс порта / Файрвол**:
   - Если хост подключён через роутер с белым IP на WAN, настройте **Port Forwarding** для **UDP порта 29876** на локальный IP вашего ПК.
   - Разрешите входящий UDP `29876` в файрволе (Windows Defender / `nftables` / `ufw`).
2. **Права на `/dev/uinput` (Linux Wayland/Hyprland)**:
   Чтобы клиент мог управлять мышью и клавиатурой хоста:
   ```bash
   sudo usermod -aG input $USER
   echo 'KERNEL=="uinput", MODE="0660", GROUP="input", OPTIONS+="static_node=uinput"' | sudo tee /etc/udev/rules.d/99-uinput.rules
   sudo udevadm control --reload-rules && sudo udevadm trigger
   ```
   (После добавления в группу `input` перелогиньтесь).

## Горячие клавиши в окне трансляции
- `Ctrl + Alt + G` — включить/выключить **FPS-режим мыши** (захват и скрытие курсора)
- `Ctrl + Alt + O` — показать/скрыть оверлей статистики (FPS, RTT, битрейт, FEC)
- `F11` (или `Ctrl + Alt + F`) — полноэкранный режим
- `Ctrl + Alt + Q` — отключиться от хоста

