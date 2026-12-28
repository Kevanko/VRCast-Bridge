<div align="center">

<img src="docs/media/logo.svg" width="96" alt="VRCast Bridge logo">

# VRCast Bridge

Videos, anime and your screen in a VRChat video player, with one link.

[![Download](https://img.shields.io/github/v/release/Kevanko/VRCast-Bridge?label=Download&style=flat-square&color=8a5cff)](https://github.com/Kevanko/VRCast-Bridge/releases/latest)
![Windows 10 and 11](https://img.shields.io/badge/Windows-10%20%2F%2011-3b4bff?style=flat-square)
![Linux](https://img.shields.io/badge/Linux-X11-3b4bff?style=flat-square)
[![MIT](https://img.shields.io/badge/license-MIT-2a2f55?style=flat-square)](LICENSE)

<img src="docs/media/demo.gif" width="800" alt="VRCast Bridge: paste a playlist, go live, copy one link into AVPro in VRChat, then switch themes and fonts">

<sub>In the frame: open movies by <a href="https://studio.blender.org/films/">Blender Studio</a> (CC BY)</sub>

**[English](#english)** &nbsp;|&nbsp; **[Русский](#русский)**

</div>

## English

VRCast Bridge streams from your PC to the AVPro player in a VRChat world. The desktop app uses Rust and GPUI. You can switch videos, pause, adjust quality or switch to screen capture on the same viewer link. Viewer latency depends on the route and the player's buffer.

If the picture freezes while sound continues, use **Restart video** next to quality during a broadcast. On a narrow window, look for the circular arrow. It keeps your queue and link.

- **Queue:** YouTube and playlists, VK, Rutube, AnimeLib and other Kodik sites, direct `.mp4` / `.m3u8` links, your own files. Spotify playlists, albums and copied tracks play via YouTube.
- **Screen:** a monitor, a window or a region, with system or per-app sound.
- **Friends:** a free public link (Cloudflare, Serveo, Pinggy) or your own server, installed with one command.
- **Phone remote:** scan a QR code and control the stream from your phone's browser, nothing to install.
- **Queue file:** export the queue to a JSON file and import it back later; import adds to the end of the queue.

### Quick start

**Windows x64** · Run [VRCast.Bridge.exe](https://github.com/Kevanko/VRCast-Bridge/releases/latest/download/VRCast.Bridge.exe) and follow setup. For an existing installation, finish your broadcast and choose **Update** when prompted. Keep the existing installation folder. On first use, allow time to download missing media tools.

**Linux x86-64 (X11)** · Download the `.AppImage` or `.deb` from [Releases](https://github.com/Kevanko/VRCast-Bridge/releases/latest). Packages are built on Ubuntu 22.04 and tested on 22.04 and 24.04. To update, replace the AppImage or install the new Debian package over the previous version.

```bash
chmod +x VRCast-Bridge-*.AppImage && ./VRCast-Bridge-*.AppImage
# or: sudo apt install ./VRCast-Bridge-*-amd64.deb
```

To go live, follow these steps.

1. Paste a link into the queue, or open **Screen**.
2. Press **Show in VRChat**.
3. Copy the link at the top and paste it into AVPro in the world. The button next to it chooses who can open the link: only you, everyone via a free tunnel, or everyone via your own server.

The world needs an **AVPro** player, and **Allow Untrusted URLs** must be on in your VRChat settings (it is per account).

### Your own server

On any Linux VPS with systemd:

```bash
curl -fsSL https://raw.githubusercontent.com/Kevanko/VRCast-Bridge/main/server/install.sh | sudo bash
```

It prints the address and a key. In the app: **Settings → Links and servers → Add server → Already set up**, paste both, then pick **Own server** at the top. Manage it later with `vrcast status`, `sudo vrcast key`, `sudo vrcast update` or `sudo vrcast uninstall`.

### Phone remote

**Settings → Phone**, then scan the QR code with a phone on the same Wi-Fi. The remote opens in the phone browser. Only paired devices can control the app.

More: [Linux, phone remote and building from source](docs/LINUX-AND-PHONE.md) (in Russian), [full guide](docs/GUIDE.md).

## Русский

VRCast Bridge передаёт эфир с компьютера в плеер AVPro в мире VRChat. Приложение для ПК работает на Rust и GPUI. Можно переключать видео, ставить на паузу, менять качество и переходить на захват экрана. Ссылка у зрителей сохраняется. Задержка зависит от маршрута и буфера плеера.

Если изображение застыло, а звук идёт, нажмите **Перезапустить видео** рядом с выбором качества во время эфира. В узком окне ищите значок с круговой стрелкой. Очередь и ссылка сохранятся.

- **Очередь:** YouTube и плейлисты, VK, Rutube, AnimeLib и другие сайты с Kodik, прямые ссылки `.mp4` и `.m3u8`, свои файлы. Плейлисты, альбомы и скопированные треки Spotify — звук берётся с YouTube.
- **Экран:** монитор, окно или область, системный звук или звук одного приложения.
- **Для друзей:** бесплатная публичная ссылка (Cloudflare, Serveo, Pinggy) или свой сервер, который ставится одной командой.
- **Пульт с телефона:** наведите камеру на QR-код и управляйте эфиром из браузера телефона, ничего не устанавливая.
- **Файл очереди:** очередь можно сохранить в JSON-файл и позже загрузить обратно; импорт добавляет ролики в конец очереди.

### Быстрый старт

**Windows x64** · Запустите [VRCast.Bridge.exe](https://github.com/Kevanko/VRCast-Bridge/releases/latest/download/VRCast.Bridge.exe) и следуйте подсказкам установщика. Если программа уже установлена, завершите эфир и нажмите **Обновить** в окне новой версии. Сохраните прежнюю папку установки. При первом запуске дождитесь загрузки недостающих компонентов.

**Linux x86-64 (X11)** · Скачайте `.AppImage` или `.deb` из [релизов](https://github.com/Kevanko/VRCast-Bridge/releases/latest). Пакеты собраны на Ubuntu 22.04 и проверены на версиях 22.04 и 24.04. Для обновления замените AppImage или установите новый пакет поверх старого.

```bash
chmod +x VRCast-Bridge-*.AppImage && ./VRCast-Bridge-*.AppImage
# или: sudo apt install ./VRCast-Bridge-*-amd64.deb
```

Чтобы начать эфир, выполните три шага.

1. Вставьте ссылку в очередь или откройте вкладку «Экран».
2. Нажмите «Показать в VRChat».
3. Скопируйте ссылку сверху и вставьте в AVPro в мире. Кнопка рядом со ссылкой выбирает, кто сможет её открыть: только вы, все через бесплатный туннель или все через свой сервер.

В мире нужен плеер **AVPro**, а в настройках VRChat включён **Allow Untrusted URLs** (это настройка аккаунта, у каждого своя).

### Свой сервер

На любом Linux-сервере с systemd:

```bash
curl -fsSL https://raw.githubusercontent.com/Kevanko/VRCast-Bridge/main/server/install.sh | sudo bash
```

Скрипт покажет адрес и ключ. В программе: «Настройки → Ссылки и серверы → Добавить сервер → Уже настроен», вставьте их и сверху выберите «Свой сервер». Дальше сервером управляет команда `vrcast`: `vrcast status`, `sudo vrcast key`, `sudo vrcast update`, `sudo vrcast uninstall`.

Без консоли тоже можно: «Добавить сервер → Настроить с нуля», программа сама зайдёт по SSH (пароль не сохраняется).

### Пульт с телефона

«Настройки → Телефон», затем наведите камеру телефона в той же Wi-Fi на QR-код. Пульт открывается в браузере телефона. Управлять программой могут только привязанные устройства.

Подробнее: [Linux, пульт с телефона и сборка](docs/LINUX-AND-PHONE.md), [полное руководство](docs/GUIDE.md).

<div align="center">

<sub>[MIT](LICENSE)</sub>

</div>
