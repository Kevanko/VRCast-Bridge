# Linux, пульт с телефона и сборка

Подробности, которые не поместились в README.

## Linux

Проще всего — пакет из [релизов](https://github.com/Kevanko/VRCast-Bridge/releases/latest): `.AppImage` для любого дистрибутива или `.deb` для Ubuntu и Debian. Внутри всё нужное, Node.js ставить не надо; обновляется скачиванием нового пакета.

Запуск из исходников (нужны Node.js 20+ и `ffmpeg`; `yt-dlp`, MediaMTX и cloudflared программа докачает сама или возьмёт из `PATH`):

```bash
git clone https://github.com/Kevanko/VRCast-Bridge.git && cd VRCast-Bridge
npm ci && ./bin/vrcast install      # зависимости и оболочка (Electron)
ln -s "$PWD/bin/vrcast" ~/.local/bin/vrcast
vrcast                              # окно приложения; vrcast stop|status|log
```

Оболочка (`desktop/`, Electron) повторяет Windows-версию: окно со страницей сервера, значок в трее (в GNOME нужно расширение AppIndicator), крестик прячет в трей, вопросы при выходе про идущий эфир и несохранённый список, перетаскивание файлов, выбор области экрана и подсветка источника, запоминание размера окна. Без неё `vrcast` откроет окно Chrome. Данные лежат в `$XDG_DATA_HOME/VRCastBridge` (по умолчанию `~/.local/share/VRCastBridge`), адрес — `http://127.0.0.1:4717`.

| Что | Как работает в Linux |
|---|---|
| Экран, монитор, область, окно | X11 через `x11grab`; список мониторов — `xrandr`, окон — `xprop` и `xwininfo`. В Wayland захват идёт через XWayland и видит только X11-окна |
| Звук | PulseAudio / PipeWire (`pw-dump` или `pactl`): системный звук, выбранный выход или микрофон. Звук одного приложения не вырезается — берётся весь системный |
| Автообновление, захват окна через Windows Graphics Capture, регулировка звука приложений | Только Windows |

Если MediaMTX не стартует с ошибкой `inotify: too many open files`, поднимите лимит: `sudo sysctl fs.inotify.max_user_instances=512`.

### Пульт в браузере телефона

Ставить ничего не нужно. На ПК: «Настройки → Телефон» — там QR-код, ссылка и код. Пульт в той же теме, что программа на ПК. Наведите на QR-код камеру телефона (в одной сети Wi-Fi) — в браузере откроется страница `/m`, сама привяжется по коду из QR и покажет: «Сейчас» (пауза, перемотка, далее, громкость, скорость, повтор, начать и остановить эфир, «Транслировать экран ПК»), «Очередь» (ссылки YouTube, Rutube, VK и других, файлы с телефона загрузкой, порядок, удаление), «Ссылки» (для плеера и быстрая, с копированием) и «Ещё» (качество, кадры, куда идёт эфир).

- Ключ остаётся в браузере телефона; «Забыть этот телефон» в пульте и «Забыть» в списке устройств на ПК его отключают. Там же можно задать необязательный PIN и имя ПК в сети.
- Выключить программу, поменять папку кеша и серверы с пульта нельзя. Экран самого телефона в эфир не идёт.
- В Linux может понадобиться `sudo ufw allow 4717/tcp`.

Тесты: `npm test` (тесты с захватом экрана пропускаются без `DISPLAY`).


## Устройство

```
источник (экран или видео) → ffmpeg ┬→ RTSP-сервер → ссылка для VRChat
                                    └→ HLS-релей   → запасная ссылка и предпросмотр
```

Видео кодируется один раз и расходится в два канала. Формат кадра закреплён за сеансом эфира, поэтому смена источника не заставляет плеер переинициализировать декодер — из-за этого раньше и приходилось жать resync.

Ядро — Node.js без внешних зависимостей в рантайме. Оболочка — WinForms и WebView2. Захват звука — компонент на C# с NAudio, захват окон — на Rust через Windows Graphics Capture.

## Сборка

```powershell
git clone https://github.com/Kevanko/VRCast-Bridge.git
cd VRCast-Bridge
npm install
powershell -ExecutionPolicy Bypass -File tools/fetch-tools.ps1

dotnet publish audio-helper/VRCast.AudioCapture.csproj -c Release -o audio-helper/bin/publish
copy audio-helper\bin\publish\VRCast.AudioCapture.exe tools\
cargo build --release --manifest-path capture-helper/Cargo.toml
copy capture-helper\target\release\vrcast-window-capture.exe tools\VRCast.WindowCapture.exe

dotnet publish launcher/VRCastBridge.Launcher.csproj -c Release -o launcher/bin/publish
powershell -ExecutionPolicy Bypass -File tools/sign.ps1
```

`npm test` — интеграционные проверки: поднимают настоящий сервер и гоняют через него реальный поток — задержку, стабильность при снижении битрейта, переключение источников, восстановление после сбоев.

