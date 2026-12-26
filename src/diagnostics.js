// Каталог диагностики: код проблемы → что случилось простыми словами и что
// делать (русский и английский). Код попадает в журнал в скобках [VRC-XXX-000],
// окно «Журнал» по нему показывает плашку «Что случилось / Что делать», а отчёт
// для помощи — разбор. diagnose() узнаёт известные случаи по тексту ошибки
// (stderr ffmpeg, ответы yt-dlp, сообщения туннелей).
//
// Коды: VRC-<область>-<номер>. Области: FFM ffmpeg, MTX MediaMTX, TUN туннель,
// SRC источник/yt-dlp, ANI аниме-парсеры, DSK диск и кэш, NET сеть, UPD обновление,
// LAY раскладка папок, PWR нагрузка, GPU видеокарта, PRT порты, CAP захват,
// SRV свой сервер, LNC лаунчер, SYS программа.

// d(код, [заголовок RU, EN], [причина RU, EN], [что делать RU, EN], шаблоны)
const d = (code, title, cause, fix, match = []) => ({ code, title: { ru: title[0], en: title[1] }, cause: { ru: cause[0], en: cause[1] }, fix: { ru: fix[0], en: fix[1] }, match });

export const CATALOG = [
  // ---- ffmpeg ----
  d('VRC-FFM-001', ['ffmpeg не найден или не запускается', 'ffmpeg is missing or will not start'],
    ['Файл ffmpeg отсутствует или его заблокировал антивирус.', 'The ffmpeg file is missing or was blocked by antivirus.'],
    ['Переустановите программу или добавьте её папку в исключения антивируса.', 'Reinstall the app or add its folder to the antivirus exclusions.'],
    [/spawn ffmpeg(\.exe)? ENOENT|ffmpeg(\.exe)?: (command )?not found|ffmpeg[^\n]*is not recognized/i]),
  d('VRC-FFM-002', ['Нет нужного кодека или кодировщика', 'Required codec or encoder is missing'],
    ['Этот ffmpeg собран без нужного кодека или формат ролика не поддерживается.', 'This ffmpeg build lacks the codec, or the clip format is unsupported.'],
    ['Выберите «Процессор» в настройках кодировщика или обновите программу (ffmpeg идёт в комплекте).', 'Switch the encoder to "CPU" in settings or update the app (ffmpeg ships with it).'],
    [/Unknown encoder|Encoder .* not found|Unknown decoder|Decoder .* not found|Codec not currently supported|Could not find codec parameters|Unsupported codec|Automatic encoder selection failed/i]),
  d('VRC-FFM-003', ['Драйвер или видеокарта не справляется с кодированием', 'GPU driver or video card cannot encode'],
    ['Драйвер видеокарты устарел, завис или кодировщик (NVENC/AMF/QuickSync) занят другими программами.', 'The GPU driver is outdated or hung, or the hardware encoder (NVENC/AMF/QuickSync) is busy.'],
    ['Обновите драйвер видеокарты, закройте другие записи экрана, либо выберите «Процессор» в настройках кодировщика.', 'Update the GPU driver, close other screen recorders, or choose "CPU" in encoder settings.'],
    [/OpenEncodeSessionEx failed|nvcuda\.dll|Cannot load nvcuda|CUDA_ERROR|No NVENC capable devices|Driver does not support the required nvenc API|nvenc.*(error|failed)|Failed to (initialise|initialize) (VAAPI|AMF)|AMF.*(fail|error)|DXGI_ERROR_DEVICE|Error creating a MFX session|MFX.*(fail|error)|Error initializing an internal frame pool|device removed/i]),
  d('VRC-FFM-004', ['Нет прав на файл или папку', 'No permission for a file or folder'],
    ['Файл занят другой программой или у программы нет прав на запись.', 'The file is in use by another program or the app has no write permission.'],
    ['Закройте программы, использующие этот файл, или выберите другую папку для кэша в настройках.', 'Close programs using that file or pick another cache folder in settings.'],
    [/Permission denied|Access is denied|EACCES|EPERM|Operation not permitted/i]),
  d('VRC-FFM-005', ['Закончилось место на диске', 'Disk is full'],
    ['На диске с кэшем или временными файлами нет свободного места.', 'The cache or temp drive has no free space.'],
    ['Освободите место или перенесите кэш на другой диск (Настройки → Кэш), нажмите «Очистить кэш».', 'Free up space or move the cache to another drive (Settings → Cache), use "Clear cache".'],
    [/No space left on device|There is not enough space on the disk|ENOSPC|disk full/i]),
  d('VRC-FFM-006', ['Источник не открывается по сети', 'Source cannot be opened over the network'],
    ['Сервер ролика не отвечает, отклонил запрос или соединение оборвалось.', 'The media server did not answer, refused the request, or the connection dropped.'],
    ['Проверьте интернет и VPN. Если ссылка с YouTube — обновите yt-dlp (кнопка в настройках) и добавьте ролик заново.', 'Check internet and VPN. For YouTube links update yt-dlp (settings) and re-add the clip.'],
    [/Server returned 4\d\d|Server returned 5\d\d|Connection (refused|timed out|reset)|Failed to resolve hostname|Name or service not known|Network is unreachable|Input\/output error|Error in the pull function|HTTP error (4|5)\d\d/i]),
  d('VRC-FFM-007', ['Файл повреждён или формат не распознан', 'File is damaged or the format is not recognized'],
    ['Ролик скачан не до конца или это не медиафайл.', 'The clip is incomplete or not a media file.'],
    ['Удалите ролик из очереди и добавьте заново; очистите кэш, если повторяется.', 'Remove the clip from the queue and re-add it; clear the cache if it repeats.'],
    [/Invalid data found when processing input|moov atom not found|Error opening input|No such file or directory/i]),
  d('VRC-FFM-008', ['ffmpeg получил несовместимые параметры', 'ffmpeg got incompatible options'],
    ['Версия ffmpeg не поддерживает один из параметров эфира.', 'This ffmpeg version does not support one of the stream options.'],
    ['Обновите программу до последней версии. Если параметры свои — верните настройки по умолчанию.', 'Update the app. If you set custom values, reset settings to defaults.'],
    [/Error parsing options|Unrecognized option|Option .* not found|cannot be applied to input|Error setting option|Error applying (stream|option)/i]),
  d('VRC-FFM-009', ['ffmpeg аварийно завершился', 'ffmpeg crashed'],
    ['Процесс упал без сообщения (код сбоя Windows). Чаще всего виноват драйвер видеокарты или нехватка памяти.', 'The process crashed silently (Windows crash code). Usually the GPU driver or low memory.'],
    ['Выберите «Процессор» в настройках кодировщика, обновите драйвер видеокарты, закройте тяжёлые программы.', 'Choose "CPU" in encoder settings, update the GPU driver, close heavy programs.'],
    [/(?<![\w])(3221225477|3221225725|3221226505|-1073741819|-1073740791|0xC0000005|0xC0000409|SIGSEGV|SIGABRT|SIGKILL|SIGBUS)(?![\w])/i]),
  d('VRC-FFM-010', ['Не хватило памяти', 'Out of memory'],
    ['ffmpeg или видеокарте не хватило оперативной или видеопамяти.', 'ffmpeg or the GPU ran out of RAM or video memory.'],
    ['Снизьте качество эфира, закройте другие программы, выберите 720p.', 'Lower the stream quality, close other programs, pick 720p.'],
    [/Cannot allocate memory|out of memory|ENOMEM|Failed to allocate|bad_alloc/i]),
  d('VRC-FFM-011', ['Поток встал и был перезапущен', 'The stream stalled and was restarted'],
    ['Кадры перестали выходить из ffmpeg: источник завис, сеть пропала или перегружена видеокарта.', 'ffmpeg stopped producing frames: the source froze, the network dropped, or the GPU is overloaded.'],
    ['Обычно ничего: программа перезапускает поток сама. Если повторяется — смотрите соседние записи журнала (VRC-GPU, VRC-NET).', 'Usually nothing: the app restarts the stream by itself. If it repeats, check neighbouring log entries (VRC-GPU, VRC-NET).'],
    [/Поток встал/]),

  // ---- MediaMTX ----
  d('VRC-MTX-001', ['Мгновенный канал не запускается: порт занят', 'Instant channel cannot start: port in use'],
    ['Порт RTSP или WebRTC уже занят другой программой (часто вторая копия VRCast).', 'The RTSP or WebRTC port is used by another program (often a second VRCast).'],
    ['Закройте вторую копию программы или смените порт в «Настройки → Сеть»; затем перезапустите эфир.', 'Close the other copy or change the port in Settings → Network, then restart the stream.'],
    [/address already in use|Only one usage of each socket address|bind: .*in use/i]),
  d('VRC-MTX-002', ['MediaMTX не найден или заблокирован', 'MediaMTX is missing or blocked'],
    ['Файл mediamtx.exe удалён или его убрал антивирус.', 'mediamtx.exe was deleted or quarantined by antivirus.'],
    ['Добавьте папку программы в исключения антивируса и переустановите программу.', 'Add the app folder to antivirus exclusions and reinstall.'],
    [/spawn .*mediamtx(\.exe)? ENOENT|mediamtx[^\n]*(not found|не найден)/i]),
  d('VRC-MTX-003', ['Мгновенный канал падает снова и снова', 'Instant channel keeps crashing'],
    ['Процесс MediaMTX завершается сразу после запуска (см. причину рядом в журнале).', 'The MediaMTX process exits right after start (see the reason next to it).'],
    ['Перезапустите программу. Не помогло — отправьте «Отчёт для помощи».', 'Restart the app. If that does not help, send the "Help report".'],
    [/RTSP-сервер (не запускается|остановился)/]),

  // ---- Туннели ----
  d('VRC-TUN-001', ['Cloudflare не подключается', 'Cloudflare cannot connect'],
    ['Сеть или VPN блокирует порт 7844 (QUIC/HTTP2) до серверов Cloudflare.', 'The network or VPN blocks port 7844 to Cloudflare edge servers.'],
    ['В «Ссылки и серверы» → «Дополнительно» → «Сетевая карта» попробуйте «Авто» или укажите карту вручную.', 'Under Links and servers → Advanced → Network adapter, try Auto or choose an adapter.'],
    [/Cloudflare не подключается|failed to connect to the edge|Unable to establish connection with Cloudflare|no free edge addresses/i]),
  d('VRC-TUN-002', ['Сервис ссылки не выдал адрес', 'Link service gave no address'],
    ['Сервис (Serveo, Pinggy, localhost.run) не ответил за отведённое время или временно недоступен.', 'The service (Serveo, Pinggy, localhost.run) did not answer in time or is down.'],
    ['Подождите минуту — программа попробует другой сервис. Если все недоступны, включите свой сервер.', 'Wait a minute: the app tries another service. If all are down, use your own server.'],
    [/не выдал адрес|не ответил за \d+ с|Could not resolve hostname/i]),
  d('VRC-TUN-003', ['Соединение с сервисом ссылки оборвалось', 'Link service connection dropped'],
    ['Сервис закрыл сессию (бесплатные сервисы делают это регулярно) или пропала сеть.', 'The service closed the session (free services do this regularly) or the network dropped.'],
    ['Ничего: сторож переподключит ссылку сам. Адрес может поменяться — покажите друзьям новый.', 'Nothing: the watchdog reconnects. The address may change — share the new one.'],
    [/Connection (closed|reset) by|Remote side unexpectedly closed|Network error: Connection|FATAL ERROR: Network error|broken pipe|отключился|Connection timed out/i]),
  d('VRC-TUN-004', ['Ссылка не открывается у зрителей', 'The link does not open for viewers'],
    ['Сервис отвечает ошибкой (530/502/1033) или заглушкой вместо потока.', 'The service answers with an error (530/502/1033) or a stub page instead of the stream.'],
    ['Сторож чинит это сам: повторит, переподключит, сменит сервис. Следите за записями TUN_WATCHDOG.', 'The watchdog repairs it: retry, reconnect, switch service. Watch the TUN_WATCHDOG entries.'],
    [/Сторож: ссылка .* не отвечает|error code: 1033|edge-down/]),
  d('VRC-TUN-005', ['Ссылка работает, но поток идёт медленно', 'The link works but the stream is slow'],
    ['Канал через сервис ссылки уже, чем нужно для выбранного качества.', 'The link service path is narrower than the chosen quality needs.'],
    ['Программа сама снизила битрейт. Для лучшего качества включите свой сервер.', 'The app lowered the bitrate. For better quality use your own server.'],
    [/поток идёт плохо|не отдаёт данные/i]),
  d('VRC-TUN-006', ['Все быстрые ссылки недоступны', 'All quick links are unavailable'],
    ['Ни один сервис не работает из вашей сети (чаще всего VPN, «Запрет» или блокировка провайдера).', 'No service works from your network (usually VPN, zapret or ISP blocking).'],
    ['Проверьте VPN и обход блокировок, выберите свою сетевую карту или используйте свой сервер трансляции.', 'Check VPN/bypass tools, pick your own adapter, or use your own streaming server.'],
    [/остальные сервисы не работают|Компоненты публичной ссылки не найдены|Сторож: ссылка не открывается|туннели не работают|Публичная ссылка не отдаёт поток/i]),
  d('VRC-TUN-007', ['SSH-ключ или сервер отклонён', 'SSH key or server rejected'],
    ['Хост-ключ не совпал или сервер не принял вход.', 'The host key did not match or the server refused login.'],
    ['Проверьте адрес и ключ своего сервера в разделе «Ссылки и серверы».', 'Check your server address and key under Links and servers.'],
    [/Host key verification failed|Permission denied \(publickey|REMOTE HOST IDENTIFICATION HAS CHANGED|host key .* does not match|Access denied/i]),

  // ---- Источники / yt-dlp ----
  d('VRC-SRC-001', ['Сайт отклонил загрузку (403)', 'The site refused the download (403)'],
    ['YouTube или другой сайт запретил запрос: устаревший yt-dlp или блокировка по адресу.', 'YouTube or another site refused the request: outdated yt-dlp or address block.'],
    ['Обновите yt-dlp (Настройки → Компоненты). Если не помогло — включите VPN или попробуйте позже. Ролик сыграет прямо из сети.', 'Update yt-dlp (Settings → Components). If it persists use a VPN or try later. The clip will play straight from the network.'],
    [/HTTP Error 403|403: Forbidden|unable to download video data.*Forbidden/i]),
  d('VRC-SRC-002', ['Нужен вход или подтверждение возраста', 'Sign-in or age check required'],
    ['Ролик с возрастным ограничением или YouTube просит подтвердить, что вы не робот.', 'The clip is age-restricted or YouTube asks to confirm you are not a bot.'],
    ['Такой ролик не проиграть без входа в аккаунт: возьмите другую ссылку или скачайте файл и добавьте его с компьютера.', 'Such clips need an account: use another link or download the file and add it from your computer.'],
    [/confirm your age|Sign in to confirm|not a bot|age-restricted|login required|members-only|only available for Music Premium/i]),
  d('VRC-SRC-003', ['Ролик недоступен в вашем регионе', 'The clip is blocked in your region'],
    ['Правообладатель закрыл ролик для вашей страны.', 'The rights holder blocked the clip in your country.'],
    ['Включите VPN на выбранную страну или найдите другую копию ролика.', 'Use a VPN for another country or find another copy.'],
    [/not available in your country|blocked it in your country|geo.?restrict/i]),
  d('VRC-SRC-004', ['yt-dlp устарел', 'yt-dlp is outdated'],
    ['Сайт изменил формат страницы, и старая версия yt-dlp не может разобрать ролик.', 'The site changed its page format and the old yt-dlp cannot parse the clip.'],
    ['Обновите yt-dlp (Настройки → Компоненты → «Обновить»).', 'Update yt-dlp (Settings → Components → Update).'],
    [/Unable to extract|Please update|nsig extraction failed|Signature extraction failed|Unsupported URL|player response|Requested format is not available/i]),
  d('VRC-SRC-005', ['Ролик удалён или приватный', 'The clip was removed or is private'],
    ['Автор удалил ролик или закрыл доступ.', 'The author removed the clip or made it private.'],
    ['Уберите его из очереди и возьмите другую ссылку.', 'Remove it from the queue and use another link.'],
    [/Video unavailable|Private video|has been removed|was deleted|This video is not available|Video is private|account associated with this video has been terminated/i]),
  d('VRC-SRC-006', ['Файл очереди не найден на диске', 'Queue file not found on disk'],
    ['Файл переместили, удалили или отключили диск.', 'The file was moved, deleted, or the drive is disconnected.'],
    ['Верните файл на место или добавьте его заново.', 'Put the file back or add it again.'],
    [/Файл недоступен и пропускается/i]),
  d('VRC-SRC-007', ['Прямая ссылка не открылась', 'Direct link did not open'],
    ['Сервер не отдаёт файл по ссылке: она устарела, закрыта или требует вход.', 'The server does not serve the file: the link expired, is closed or needs a login.'],
    ['Откройте ссылку в браузере: если там тоже ошибка, возьмите новую.', 'Open the link in a browser: if it fails there too, get a new one.'],
    [/Прямая ссылка не открылась|Не удалось открыть «/]),
  d('VRC-SRC-008', ['Несколько роликов подряд не открываются', 'Several clips in a row fail'],
    ['У роликов одна и та же ошибка — проблема не в них, а в сети, VPN или yt-dlp.', 'The clips fail the same way — the problem is network, VPN or yt-dlp, not the clips.'],
    ['Проверьте VPN, обновите yt-dlp, попробуйте другую ссылку.', 'Check VPN, update yt-dlp, try another link.'],
    [/Прогрев остановлен|Треки не открываются один за другим/]),
  d('VRC-SRC-009', ['yt-dlp не найден или не обновился', 'yt-dlp missing or failed to update'],
    ['Файл yt-dlp отсутствует или обновление не скачалось.', 'The yt-dlp file is missing or the update did not download.'],
    ['Проверьте интернет и повторите «Обновить» в настройках; либо переустановите программу.', 'Check the internet and retry Update in settings, or reinstall.'],
    [/spawn .*yt-dlp(\.exe)? ENOENT|Обновление yt-dlp:/i]),

  // ---- Аниме-парсеры ----
  d('VRC-ANI-001', ['AnimeLib изменил ответ', 'AnimeLib changed its response'],
    ['Форма ответа API AnimeLib стала другой, парсер не находит серии.', 'The AnimeLib API response shape changed, the parser cannot find episodes.'],
    ['Обновите программу — парсеры обновляются вместе с ней. Другие сайты и ссылки работают.', 'Update the app — parsers ship with it. Other sites and links keep working.'],
    [/AnimeLib|animelib/i]),
  d('VRC-ANI-002', ['Kodik изменил ответ', 'Kodik changed its response'],
    ['Kodik изменил шифрование ссылок (/ftor) или структуру ответа.', 'Kodik changed link encryption (/ftor) or the response structure.'],
    ['Обновите программу. Пока вместо Kodik можно вставить прямую ссылку на серию.', 'Update the app. Meanwhile paste a direct episode link instead.'],
    [/Kodik|kodik|\/ftor/]),
  d('VRC-ANI-003', ['Аниме-сайт недоступен', 'Anime site is unreachable'],
    ['Сайт не отвечает из вашей сети.', 'The site does not answer from your network.'],
    ['Проверьте VPN и интернет; попробуйте позже.', 'Check VPN and internet; try later.'],
    [/ENOTFOUND|ETIMEDOUT|ECONNRESET|fetch failed|timeout|не отвечает/i]),

  // ---- Диск и кэш ----
  d('VRC-DSK-001', ['Мало места на диске кэша', 'Low disk space on the cache drive'],
    ['На диске меньше свободного места, чем нужно для скачивания роликов.', 'The drive has less free space than downloads need.'],
    ['Нажмите «Очистить кэш» или перенесите кэш на другой диск (Настройки → Кэш).', 'Use "Clear cache" or move the cache to another drive (Settings → Cache).'],
    [/мало места|Недостаточно места/i]),
  d('VRC-DSK-002', ['Нет прав на папку кэша', 'No permission for the cache folder'],
    ['Папка кэша защищена от записи или диск отключён.', 'The cache folder is write-protected or the drive is gone.'],
    ['Выберите другую папку кэша в настройках.', 'Choose another cache folder in settings.'],
    [/Не удаётся писать в|Кеш недоступен/i]),

  // ---- Сеть ----
  d('VRC-NET-001', ['VPN мешает потоку', 'VPN interferes with the stream'],
    ['Трафик программы уходит через VPN или правило мимо него, из-за чего скорость падает.', 'Traffic goes through the VPN (or around it by rule), which hurts speed.'],
    ['Откройте «Ссылки и серверы» → «Дополнительно» → «Сетевая карта» и выберите «Авто» или свою карту.', 'Open Links and servers → Advanced → Network adapter and select Auto or your adapter.'],
    [/Включён VPN|через VPN/]),
  d('VRC-NET-002', ['Запущен обход блокировок («Запрет», GoodbyeDPI)', 'A bypass tool is running (zapret, GoodbyeDPI)'],
    ['Такие программы меняют пакеты и могут рвать туннели и RTSP.', 'Such tools alter packets and can break tunnels and RTSP.'],
    ['Добавьте в исключения домены сервисов ссылок или выключите обход на время эфира.', 'Exclude the link services\' domains or turn the bypass off during streaming.'],
    [/обход блокировок: (winws|goodbyedpi|zapret|nfqws|tpws|ciadpi|byedpi|spoofdpi)/i]),
  d('VRC-NET-003', ['DNS отдаёт поддельные адреса (fake-ip)', 'DNS returns fake addresses (fake-ip)'],
    ['VPN/прокси подменяет DNS адресами 198.18.x.x, и прямые проверки ссылок врут.', 'A VPN/proxy rewrites DNS to 198.18.x.x, so direct link checks lie.'],
    ['Включите в VPN режим «redir-host» или исключите программу из DNS-подмены.', 'Switch the VPN to redir-host mode or exclude the app from DNS rewriting.'],
    [/198\.18\.\d+\.\d+|fake-?ip/i]),
  d('VRC-NET-004', ['Нет связи с интернетом', 'No internet connection'],
    ['Запросы не доходят: нет сети, закрыт доступ или DNS не отвечает.', 'Requests do not get through: no network, blocked access or DNS down.'],
    ['Проверьте подключение; отключите и снова включите VPN.', 'Check the connection; toggle the VPN.'],
    [/ENOTFOUND|EAI_AGAIN|ECONNREFUSED|ETIMEDOUT|ECONNRESET|fetch failed|getaddrinfo/i]),
  d('VRC-NET-005', ['Выбранная сетевая карта не достаёт до сервера', 'The chosen network adapter cannot reach the server'],
    ['Карта отключена или не имеет выхода в интернет.', 'The adapter is down or has no internet.'],
    ['В «Ссылки и серверы» → «Дополнительно» → «Сетевая карта» выберите «Как в системе» или другую карту.', 'Under Links and servers → Advanced → Network adapter, choose System default or another adapter.'],
    [/Сетевая карта .* не достаёт/i]),

  // ---- Обновление ----
  d('VRC-UPD-001', ['Обновление не скачалось', 'Update download failed'],
    ['Нет связи с GitHub или файл скачался не полностью.', 'GitHub is unreachable or the file downloaded partially.'],
    ['Повторите позже или скачайте установщик на странице релизов.', 'Retry later or download the installer from the releases page.'],
    [/Не удалось скачать обновление|Загрузка обновления/i]),
  d('VRC-UPD-002', ['Подпись обновления не прошла проверку', 'Update signature check failed'],
    ['Файл повреждён или его подменили.', 'The file is damaged or was tampered with.'],
    ['Скачайте установщик заново с официальной страницы релизов.', 'Download the installer again from the official releases page.'],
    [/Проверка подписи/i]),
  d('VRC-UPD-003', ['Установка обновления не удалась', 'Update installation failed'],
    ['Установщик не запустился: нет прав или файл занят.', 'The installer did not start: no permission or file is locked.'],
    ['Закройте программу целиком и запустите скачанный установщик вручную.', 'Fully close the app and run the downloaded installer manually.'],
    [/Установка обновления:|Не удалось установить обновление/i]),
  d('VRC-UPD-004', ['Компонент (cloudflared) не обновился', 'A component (cloudflared) did not update'],
    ['Не удалось скачать новую версию компонента.', 'The new component version could not be downloaded.'],
    ['Ничего срочного: работает прежняя версия. Повторите позже.', 'Nothing urgent: the previous version keeps working. Retry later.'],
    [/Обновление cloudflared:/i]),

  // ---- Раскладка папок / лаунчер ----
  d('VRC-LAY-001', ['Перенос файлов в новую раскладку не удался', 'Moving files to the new layout failed'],
    ['Один из файлов занят или нет прав на запись.', 'A file is in use or there is no write permission.'],
    ['Закройте другие копии программы и запустите заново. Старые файлы не удалены.', 'Close other copies and start again. The old files are untouched.'],
    [/переход: не скопирован/i]),
  d('VRC-LAY-002', ['Новая версия не поднялась, выполнен откат', 'The new version failed to start, rolled back'],
    ['Свежая версия не запустилась, программа вернулась на прежнюю рабочую.', 'The new version did not start; the app went back to the previous working one.'],
    ['Работайте как обычно. Отправьте «Отчёт для помощи» — там причина сбоя новой версии.', 'Carry on. Send the "Help report" — it holds the reason the new version failed.'],
    [/не поднялась .*откат/i]),
  d('VRC-LAY-003', ['Не удалось распаковать или переключить версию', 'Failed to unpack or switch the version'],
    ['Нет места на диске программы или антивирус блокирует запись.', 'No space on the program drive or antivirus blocks writing.'],
    ['Освободите место, добавьте папку программы в исключения антивируса.', 'Free some space, add the app folder to antivirus exclusions.'],
    [/Commit:|распаковк/i]),
  d('VRC-LNC-001', ['Сервер программы не запустился', 'The app server did not start'],
    ['Внутренний сервер завершился при запуске: не скачался Node.js, занят порт или повреждены файлы.', 'The internal server exited at startup: Node.js failed to download, port busy or files damaged.'],
    ['Проверьте интернет (при первом запуске догружаются компоненты), закройте вторую копию, переустановите программу.', 'Check the internet (components download on first run), close the other copy, reinstall.'],
    [/Сервер не запустился|Не удалось запустить сервер|Не найден файл src/i]),
  d('VRC-LNC-002', ['Не удалось скачать Node.js', 'Could not download Node.js'],
    ['Нет доступа к nodejs.org (интернет, VPN, блокировка).', 'nodejs.org is unreachable (internet, VPN, blocking).'],
    ['Проверьте интернет или установите Node.js 20 вручную.', 'Check the internet or install Node.js 20 manually.'],
    [/Не удалось скачать Node/i]),
  d('VRC-LNC-003', ['Сбой в оболочке программы', 'Crash in the app shell'],
    ['Необработанная ошибка в окне программы (лаунчере).', 'An unhandled error in the program window (launcher).'],
    ['Перезапустите программу и отправьте «Отчёт для помощи» (в нём трассировка из crash.log).', 'Restart the app and send the "Help report" (it contains the crash.log trace).'],
    [/Сбой в программе|UnhandledException/i]),

  // ---- Нагрузка и видеокарта ----
  d('VRC-PWR-001', ['Поток не успевает: компьютер перегружен', 'The stream cannot keep up: the computer is overloaded'],
    ['Процессор забит, ноутбук работает от батареи или в режиме экономии/перегрелся.', 'The CPU is saturated, the laptop is on battery/power saver or overheated.'],
    ['Подключите питание, выберите режим «Высокая производительность», снизьте качество, закройте лишнее.', 'Plug in power, select High performance, lower quality, close extra programs.'],
    [/Поток не успевает|снижаю нагрузку|Свой сервер не успевает/i]),
  d('VRC-GPU-001', ['Кодирование переведено на процессор', 'Encoding switched to the CPU'],
    ['Видеокарта перестала отдавать кадры раз за разом, и программа до конца эфира кодирует процессором.', 'The video card repeatedly stopped producing frames; the app encodes on the CPU for the rest of the stream.'],
    ['Обновите драйвер видеокарты. Чтобы вернуть видеокарту, перезапустите эфир.', 'Update the GPU driver. Restart the stream to try the GPU again.'],
    [/перестаёт выдавать кадры|декодирую и кодирую процессор|Переход на процессор/i]),
  d('VRC-GPU-002', ['Видеокарта для кодирования не найдена', 'No hardware encoder found'],
    ['Подходящей видеокарты нет, кодирование идёт на процессоре.', 'No suitable GPU, encoding runs on the CPU.'],
    ['Это нормально; для слабых ПК выберите 720p/30.', 'This is normal; on weak PCs pick 720p/30.'],
    [/видеокарта не найдена/i]),
  d('VRC-GPU-003', ['Лимит одновременных кодирований NVIDIA', 'NVIDIA concurrent encode limit'],
    ['Драйвер NVIDIA ограничивает число одновременных сессий NVENC; их занимают другие записи экрана.', 'The NVIDIA driver limits concurrent NVENC sessions; other recorders occupy them.'],
    ['Закройте другие программы записи/трансляции или выберите «Процессор».', 'Close other recording/streaming programs or choose "CPU".'],
    [/incompatible client key|Maximum encode sessions|NV_ENC_ERR_OUT_OF_MEMORY|too many sessions/i]),

  // ---- Порты ----
  d('VRC-PRT-001', ['Порт программы занят', 'App port is busy'],
    ['Другая программа (или вторая копия VRCast) слушает этот порт.', 'Another program (or a second VRCast) listens on this port.'],
    ['Закройте вторую копию или смените порт в «Настройки → Сеть».', 'Close the second copy or change the port in Settings → Network.'],
    [/EADDRINUSE|Порт \d+ занят|Не удалось занять/i]),

  // ---- Захват ----
  d('VRC-CAP-001', ['Захват экрана или окна падает', 'Screen or window capture keeps failing'],
    ['Компонент захвата завершается: окно закрыли, экран заблокирован или драйвер отказал.', 'The capture component exits: the window closed, screen locked or the driver failed.'],
    ['Выберите окно или монитор заново; обновите драйвер видеокарты.', 'Re-select the window or monitor; update the GPU driver.'],
    [/Захват (экрана|окна) (неожиданно остановился|падает|остановился с кодом)/i]),
  d('VRC-CAP-002', ['Не выбрано окно для захвата', 'No window selected for capture'],
    ['Режим «Окно» включён, но окно не выбрано или оно закрыто.', 'Window mode is on but no window is selected, or it was closed.'],
    ['Откройте список окон и выберите нужное.', 'Open the window list and pick one.'],
    [/Выберите окно для захвата/i]),
  d('VRC-CAP-003', ['Компонент звука остановился', 'The audio component stopped'],
    ['Помощник захвата звука завершился неожиданно.', 'The audio capture helper exited unexpectedly.'],
    ['Программа перезапускает захват сама; если повторяется — выберите другое звуковое устройство.', 'The app restarts capture by itself; if it repeats, choose another audio device.'],
    [/Компонент звука неожиданно остановился/i]),

  // ---- Свой сервер ----
  d('VRC-SRV-001', ['Свой сервер недоступен по SSH', 'Own server unreachable over SSH'],
    ['Неверный адрес, пароль или сервер выключен.', 'Wrong address or password, or the server is off.'],
    ['Проверьте адрес и пароль в разделе «Ссылки и серверы» и убедитесь, что сервер включён.', 'Check the address and password under Links and servers and make sure the server is on.'],
    [/Authentication failed|ssh: connect to host|Permission denied, please try again|Не удалось подключиться к серверу/i]),
  d('VRC-SRV-002', ['Свой сервер отклонил канал', 'Own server rejected the channel'],
    ['Сервер не принимает публикацию: неверный ключ или порт закрыт.', 'The server does not accept publishing: wrong key or closed port.'],
    ['Нажмите «Настроить сервер» заново, откройте порт RTSP в фаерволе сервера.', 'Press "Set up server" again and open the RTSP port on the server firewall.'],
    [/Свой сервер отклонил канал|401 Unauthorized/i]),
  d('VRC-SRV-003', ['Канал до своего сервера слабый', 'Channel to your server is weak'],
    ['Канал до сервера не тянет выбранный битрейт.', 'The path to the server cannot carry the chosen bitrate.'],
    ['Программа снизила битрейт сама. Выберите карту, которая идёт мимо VPN, или сервер ближе.', 'The app lowered the bitrate. Pick an adapter bypassing the VPN or a closer server.'],
    [/Замер канала до своего сервера не удался/i]),
  d('VRC-SRV-004', ['Развёртывание сервера не удалось', 'Server deployment failed'],
    ['Установка на сервер прервалась: нет доступа, не хватает прав или пакеты не скачались.', 'Installation on the server aborted: no access, insufficient rights or packages failed.'],
    ['Проверьте доступ root по SSH и подключение сервера к интернету, повторите.', 'Check SSH root access and the server\'s internet, then retry.'],
    [/Развёртывание сервера/i]),

  // ---- Программа ----
  d('VRC-SYS-001', ['Внутренняя ошибка программы', 'Internal application error'],
    ['Необработанная ошибка в коде. Программа продолжила работу.', 'An unhandled error in the code. The app kept running.'],
    ['Если что-то перестало работать — перезапустите программу и отправьте «Отчёт для помощи».', 'If something stopped working, restart the app and send the "Help report".'],
    [/Внутренняя ошибка|Непойманная ошибка|Необработанный промис/i]),
];

const BY_CODE = new Map(CATALOG.map(entry => [entry.code, entry]));
export const CODE_RE = /VRC-[A-Z]{3}-\d{3}/g;
export const hasCode = code => BY_CODE.has(code);
export const entryFor = code => BY_CODE.get(code) || null;

// Вид для интерфейса и отчёта на нужном языке.
export function describe(code, lang = 'ru') {
  const e = BY_CODE.get(code);
  if (!e) return null;
  const l = lang === 'en' ? 'en' : 'ru';
  return { code, title: e.title[l], cause: e.cause[l], fix: e.fix[l] };
}

// Области, шаблоны которых слишком общие, чтобы применять их без подсказки,
// из какого раздела пришла ошибка.
const ТОЛЬКО_ПО_ОБЛАСТИ = new Set(['ANI', 'TUN', 'NET', 'LAY', 'LNC', 'DSK']);

// Известный случай по тексту ошибки: первая подходящая запись или null.
// area — подсказка раздела (FFM, TUN, SRC…): сначала ищем в нём, потом по общим.
export function diagnose(text, area = '') {
  const source = String(text || '');
  if (!source.trim()) return null;
  const search = list => { for (const e of list) if (e.match.some(re => re.test(source))) return e; return null; };
  if (area) { const found = search(CATALOG.filter(e => e.code.startsWith(`VRC-${area}-`))); if (found) return found; }
  return search(CATALOG.filter(e => !ТОЛЬКО_ПО_ОБЛАСТИ.has(e.code.split('-')[1])));
}

// stderr ffmpeg → запись или null (кодеки, драйверы, права, диск, память).
export function diagnoseFfmpeg(stderr) {
  return diagnose(stderr, 'FFM') || diagnose(stderr, 'GPU') || diagnose(stderr, 'MTX');
}

// Ошибка видеокарты бывает раньше длинного отчёта о закрытии FFmpeg.
// Храним только признак сбоя и ограниченный остаток незаконченной строки.
const encoderErrors = ['VRC-FFM-003', 'VRC-GPU-003'].flatMap(code => entryFor(code).match);
export function trackEncoderError(child, chunk) {
  if (child.encoderFailed) return;
  const lines = ((child.encoderPartial || '') + String(chunk)).split(/[\r\n]/);
  child.encoderPartial = lines.at(-1).slice(-512);
  if (lines.some(line => encoderErrors.some(pattern => pattern.test(line)))) {
    child.encoderFailed = true;
    child.encoderPartial = '';
  }
}

// Компонент журнала → область каталога: подсказка для diagnose().
export const ОБЛАСТЬ_КОМПОНЕНТА = {
  ffmpeg: 'FFM', туннель: 'TUN', источник: 'SRC', парсер: 'ANI', обновление: 'UPD', сеть: 'NET',
  доставка: 'SRV', захват: 'CAP', лаунчер: 'LNC', раскладка: 'LAY', эфир: 'FFM', сервер: 'SYS',
};

// Код выхода Windows из «страшных» (аварии) → понятное имя.
export function exitCodeName(code) {
  if (code == null || typeof code !== 'number') return '';
  const unsigned = code < 0 ? code + 2 ** 32 : code;
  const names = { 3221225477: '0xC0000005 нарушение доступа', 3221225725: '0xC00000FD переполнение стека', 3221226505: '0xC0000409 сбой стека', 3221225786: '0xC000013A прервано' };
  return names[unsigned] || (code > 255 || code < 0 ? `0x${unsigned.toString(16).toUpperCase()}` : '');
}
