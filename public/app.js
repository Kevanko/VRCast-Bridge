const $ = selector => document.querySelector(selector);
const $$ = selector => [...document.querySelectorAll(selector)];
// Запись в DOM только при настоящем изменении. Состояние приходит каждую
// секунду, а почти всё в нём от раза к разу одинаково: присвоение того же
// текста, класса или hidden всё равно пересоздаёт узлы и будит перерасчёт
// стилей и вёрстки — рядом с эфиром и VRChat это чистая потеря процессора.
function setText(node, value) { value=String(value??''); if (node.textContent!==value) node.textContent=value; }
function setHtml(node, value) { if (node._html!==value) { node._html=value; node.innerHTML=value; } }
function setHidden(node, value) { value=Boolean(value); if (node.hidden!==value) node.hidden=value; }
function setDisabled(node, value) { value=Boolean(value); if (node.disabled!==value) node.disabled=value; }
function setClass(node, value) { if (node.className!==value) node.className=value; }
function setTitle(node, value) { if (node.title!==value) node.title=value; }
// localStorage может отказать (SecurityError, запрет хранилища) — тогда
// помним в памяти до закрытия окна, а не роняем весь интерфейс.
const запасноеХранилище=new Map();
function взять(key){ try{ return localStorage.getItem(key); }catch{ return запасноеХранилище.has(key)?запасноеХранилище.get(key):null; } }
function положить(key,value){ запасноеХранилище.set(key,String(value)); try{ localStorage.setItem(key,String(value)); }catch{} }
// Предпросмотр по умолчанию выключен: декодирование эфира в окне стоит больше,
// чем само кодирование. Включается кнопкой с глазом и запоминается.
const ui = { previewOn: взять('previewOn')==='1', windowHidden: false, source: 'queue', output: 'local', status: null, sources: { windows: [], monitors: [], audioDevices: [], audioOutputs: [] }, hls: null, previewUrl: '', progressAt: 0, seeking: false, seekPending: false, seekDraft: 0, seekRevision: 0, previewBusy: false, previewTimer: null, speedPendingUntil: 0, loopPendingUntil: 0, queueSignature: '', tracks: new Map(), tracksVersion: 0, tracksBusy: false, tracksFocus: '', dropTargetId: '', check: null, checkRun: 0, untrustedClosed: взять('untrustedHint')==='1' };

async function api(path, options = {}) {
  // Один короткий повтор при обрыве связи: программа может на секунду уйти в
  // перезапуск, и сырое «Failed to fetch» пугает без причины. Если и повтор не
  // прошёл — говорим по-человечески, что связь с ядром пропала.
  // Повторяем только чтение: POST мог дойти, а потерялся лишь ответ, и
  // повтор добавил бы трек дважды или второй раз развернул сервер.
  const чтение = ['GET', 'HEAD'].includes(String(options.method || 'GET').toUpperCase());
  let response;
  try {
    response = await fetch(path, { ...options, headers: { 'Content-Type': 'application/json', ...(options.headers || {}) } });
  } catch {
    if (!чтение) throw new Error('Нет связи с программой — она перезапускается. Подождите пару секунд.');
    await new Promise(r => setTimeout(r, 700));
    try {
      response = await fetch(path, { ...options, headers: { 'Content-Type': 'application/json', ...(options.headers || {}) } });
    } catch {
      throw new Error('Нет связи с программой — она перезапускается. Подождите пару секунд.');
    }
  }
  const data = await response.json().catch(() => ({}));
  if (!response.ok) throw new Error(data.error || `Ошибка ${response.status}`);
  return data;
}

function toast(message, error = false) {
  const node = $('#toast'); node.textContent = message; node.classList.toggle('error', error); node.classList.add('show');
  clearTimeout(toast.timer); toast.timer = setTimeout(() => node.classList.remove('show'), 2800);
}

function escapeHtml(value) { return String(value).replace(/[&<>'"]/g, char => ({ '&':'&amp;','<':'&lt;','>':'&gt;',"'":'&#39;','"':'&quot;' })[char]); }
function formatTime(seconds) { const n=Math.max(0,Math.floor(Number(seconds)||0)),h=Math.floor(n/3600),m=Math.floor((n%3600)/60),s=n%60; return h?`${h}:${String(m).padStart(2,'0')}:${String(s).padStart(2,'0')}`:`${m}:${String(s).padStart(2,'0')}`; }
function currentItem(state) { return state.queue.find(item => item.id === state.currentId); }

function progressPosition(state = ui.status) {
  if (!state?.progress) return 0;
  const extra = state.running && !state.playback?.paused && !state.playback?.busy && state.activeKind === 'queue' ? (Date.now() - ui.progressAt) / 1000 * (state.playback.speed || 1) : 0;
  return Math.min(Number(state.progress.duration) || Number.MAX_SAFE_INTEGER, Number(state.progress.elapsed || 0) + extra);
}


function renderProgress() {
  const state = ui.status;
  // Локальный просмотр: время и перемотка — у самого видео в окне, эфир тут ни при чём.
  if (ui.localPreviewId && !state?.running) {
    const video=$('#streamPreview'), total=Number.isFinite(video.duration)?video.duration:0;
    const position=ui.seeking?ui.seekDraft:video.currentTime||0;
    setText($('#elapsedTime'),formatTime(position)); setText($('#totalTime'),formatTime(total));
    if (!ui.seeking) paintSeek(total?Math.min(100,position/total*100):0);
    const загружено=video.buffered.length?video.buffered.end(video.buffered.length-1):0;
    paintBuffered(total?загружено/total*100:0);
    return;
  }
  if (!state?.progress || state.activeKind !== 'queue') {
    setText($('#elapsedTime'),'0:00'); setText($('#totalTime'),'');
    if (!ui.seeking&&!ui.seekPending) paintSeek(0);
    paintBuffered(0);
    return;
  }
  const position=(ui.seeking||ui.seekPending)?ui.seekDraft:progressPosition(state), total=Number(state?.progress?.duration)||0, percent=total?Math.min(100,position/total*100):0;
  setText($('#elapsedTime'),formatTime(position)); setText($('#totalTime'),total?formatTime(total):'');
  if (!ui.seeking&&!ui.seekPending) paintSeek(percent);
  paintBuffered((Number(state.progress.buffered)||0)*100);
}
// Светлая полоса — сколько трека уже скачано: в её пределах перемотка идёт с диска.
function paintBuffered(percent) {
  const bar=$('#seekBar'), step=Math.round(Math.min(100,percent)*2)/2;
  if (bar._buffered===step) return;
  bar._buffered=step; bar.style.setProperty('--buffered',`${step}%`);
}
// Полоса перемотки двигается по десятым долям процента: чаще перерисовывать
// её незачем, а каждая запись стиля — это перерасчёт и отрисовка плеера.
function paintSeek(percent) {
  const bar=$('#seekBar'), step=Math.round(percent*10);
  if (bar._step===step) return;
  bar._step=step; bar.value=String(step); bar.style.setProperty('--seek',`${step/10}%`);
}

function renderNowPlaying(state) {
  // Название играющего уже подсвечено в очереди — второй раз его не пишем.
  // В плеере остаётся только то, чего в списке не видно сразу: что дальше.
  const item=currentItem(state), играет=Boolean(item&&state.running&&state.activeKind==='queue');
  let следующий=null;
  if (играет) { const номер=state.queue.findIndex(entry=>entry.id===item.id); следующий=state.queue[номер+1]||(state.playback?.loopMode==='all'?state.queue[0]:null); }
  const есть=Boolean(следующий&&следующий.id!==item?.id);
  setHidden($('#nowNext'),!есть); setHidden($('#nowSpacer'),есть);
  if (есть) setText($('#nowTitle'),следующий.title);
  // Иконка паузы: в эфире — по состоянию плеера, в локальном предпросмотре — по video.
  setHtml($('#togglePause'),icon((ui.localPreviewId&&!state.running)?($('#streamPreview').paused?'play':'pause'):state.running&&state.activeKind==='queue'&&!state.playback?.paused?'pause':'play'));
  if(Date.now()>ui.speedPendingUntil)paintSpeed(state.playback?.speed||1);
  if(Date.now()>ui.loopPendingUntil)paintLoop(state.playback?.loopMode||'once');
  const локально=Boolean(ui.localPreviewId&&!state.running);
  const транспортВыкл=!локально&&(state.activeKind!=='queue'||!state.running);
  $('#playerUi').classList.toggle('disabled',транспортВыкл);
  $('#playerUi').classList.toggle('local',локально);
  // Не только вид: те же контролы выключены и для клавиатуры и экранного диктора.
  // В локальном предпросмотре играет сам браузер: пауза работает, а перемотка,
  // соседние треки, скорость и повтор — это команды эфиру, их там нет.
  for(const id of ['#previousTrack','#nextTrack','#speedSelect','#loopSelect'])setDisabled($(id),транспортВыкл||локально);
  setDisabled($('#seekBar'),транспортВыкл);
  setDisabled($('#togglePause'),транспортВыкл);
  $('#monitor').classList.toggle('capture',ui.source==='screen');
  $('#monitor').classList.toggle('idle',!state.running);
}

const SPEED_STEPS=[0.5,0.75,1,1.25,1.5,2];
const icon=name=>`<svg class="ic" aria-hidden="true"><use href="#i-${name}"/></svg>`;
const LOOP_STEPS=[['once','repeat','Без повтора'],['all','repeat','Повтор очереди'],['one','repeat-one','Повтор трека']];
function paintSpeed(value){const button=$('#speedSelect');if(button.dataset.value!==String(value))button.dataset.value=String(value);setText(button,`${value}×`);
  button.classList.toggle('on',Number(value)!==1);setTitle(button,`Скорость воспроизведения: ${value}×`);}
function paintLoop(mode){const button=$('#loopSelect');const step=LOOP_STEPS.find(item=>item[0]===mode)||LOOP_STEPS[0];
  if(button.dataset.value!==step[0])button.dataset.value=step[0];setHtml(button,icon(step[1]));button.classList.toggle('on',step[0]!=='once');setTitle(button,step[2]);}

// Пустой кадр: одно предложение и, если есть что сделать, одно действие.
function monitorPlaceholder(title, text, name = 'broadcast', action = '') {
  setText($('#monitorPlaceholderTitle'),title); setText($('#monitorPlaceholderText'),text); setHtml($('#monitorPlaceholderIcon'),icon(name));
  setHidden($('#monitorPlaceholderText'),!text);
  setHidden($('#monitorPlaceholderAction'),!action); if(action)setText($('#monitorPlaceholderAction'),action);
}
$('#monitorPlaceholderAction').addEventListener('click',()=>{ if(!ui.previewOn)$('#previewToggle').click(); });

// Декодирование 1080p60 в окне программы стоит около полутора ядер — больше,
// чем всё кодирование эфира. Поэтому предпросмотр выключается, а на свёрнутом
// окне останавливается сам: смотреть его в этот момент всё равно некому.
// Предпросмотр декодирует видео постоянно — это заметная нагрузка. Пока окно
// свёрнуто или вы в другой программе (в VRChat), он не нужен: отключаем, а при
// возвращении подключаемся заново за секунду.
function previewAllowed() {
  return ui.previewOn && !ui.windowHidden && !ui.windowBlurred;
}

function stopPreview() {
  ui.hls?.destroy(); ui.hls=null; ui.rtc?.close(); ui.rtc=null; ui.previewUrl='';
  const video=$('#streamPreview');
  // Локальный трек на свёрнутом окне только ставим на паузу: иначе после
  // разворачивания плеер оставался пустым, а кнопка паузы управляла ничем.
  if (ui.localPreviewId && !ui.status?.running) video.pause();
  else {
    video.pause();
    if (video.srcObject) video.srcObject=null;
    if (video.hasAttribute('src')) { video.removeAttribute('src'); video.load?.(); }
    $('#monitor').classList.remove('previewing');
  }
  // Кадр захвата — отдельная картинка: без этого при выключении оставался экран.
  const снимок=$('#capturePreview');
  if (снимок.hasAttribute('src')) снимок.removeAttribute('src');
  $('#monitor').classList.remove('source-preview');
}

// Браузер сам играет только эти форматы; остальное (mkv, avi, ролики по
// ссылке) сервер отдаёт кодом 415/404, и в консоли копились ошибки загрузки.
const ЛОКАЛЬНО_ИГРАЕТСЯ=/\.(mp4|webm|m4v|m4a|mp3|aac|ogg|opus|wav)$/i;

// Локальный предпросмотр: трек играет прямо в браузере, без эфира. Так видео
// можно посмотреть и подготовить, а показ начнётся только по «Показать в VRChat».
function показатьЛокальныйПредпросмотр(id){
  const item=(ui.status?.queue||[]).find(x=>x.id===id);
  if(!item)return;
  ui.localNote=null;
  if(!item.local||item.unavailable||!ЛОКАЛЬНО_ИГРАЕТСЯ.test(item.sourceUrl||'')){
    if(ui.localPreviewId)очиститьЛокальныйПредпросмотр();
    ui.localNote=[item.title,'Смотреть можно после запуска — нажмите «Показать в VRChat»','broadcast'];
    if(ui.status)render(ui.status);
    return;
  }
  // Глаз выключен — трек не открываем: иначе видео декодировалось вопреки
  // настройке, а выключатель потом оставлял на экране последний кадр.
  if(!previewAllowed()){
    if(ui.localPreviewId)очиститьЛокальныйПредпросмотр();
    ui.localNote=[item.title,'Предпросмотр выключен','eye-off','Включить'];
    if(ui.status)render(ui.status);
    return;
  }
  ui.localPreviewId=id;
  ui.hls?.destroy(); ui.hls=null; ui.rtc?.close(); ui.rtc=null; ui.previewUrl='';
  const video=$('#streamPreview'), monitor=$('#monitor');
  video.srcObject=null;
  video.src=`/api/local-media/${encodeURIComponent(id)}?t=${Date.now()}`;
  video.load?.();
  monitor.classList.add('previewing'); monitor.classList.remove('source-preview');
  video.play().then(()=>video.pause()).catch(()=>{
    // Кодек внутри файла браузер не тянет (HEVC и т. п.) — показываем название
    // и подсказку: смотреть можно только в эфире.
    if(ui.localPreviewId!==id)return;
    очиститьЛокальныйПредпросмотр();
    ui.localNote=[item.title,'Смотреть можно после запуска — нажмите «Показать в VRChat»','broadcast'];
    if(ui.status)render(ui.status);
  });
  if(ui.status)render(ui.status);
}

function переключитьЛокальнуюПаузу(){
  if(!ui.localPreviewId)return;
  const video=$('#streamPreview');
  if(video.paused)video.play().catch(()=>{}); else video.pause();
}
// Иконка play/pause следует за локальным плеером сразу, не дожидаясь render.
for(const событие of ['play','pause']) $('#streamPreview').addEventListener(событие,()=>{
  if(ui.localPreviewId&&!ui.status?.running) setHtml($('#togglePause'),icon($('#streamPreview').paused?'play':'pause'));
});

function очиститьЛокальныйПредпросмотр(){
  ui.localPreviewId='';
  const video=$('#streamPreview');
  try{ video.pause(); }catch{}
  if(video.hasAttribute('src')){ video.removeAttribute('src'); video.load?.(); }
  $('#monitor').classList.remove('previewing');
}

function paintPreviewToggle() {
  const button=$('#previewToggle');
  button.classList.toggle('off',!ui.previewOn);
  setTitle(button,ui.previewOn?'Выключить предпросмотр — освободит процессор':'Включить предпросмотр');
  setHtml(button,icon(ui.previewOn?'eye':'eye-off'));
}

// Что написать в пустом кадре. Раньше надпись оставалась от прошлого
// состояния: после остановки эфира висело «Картинка выключена», а при
// выключенном предпросмотре — «Ничего не выбрано», хотя дело в выключателе.
function paintMonitorPlaceholder(state) {
  const monitor=$('#monitor');
  // Пауза ради экономии — как в Discord: говорим честно, а не «ничего не выбрано».
  if (ui.previewOn&&(ui.windowHidden||ui.windowBlurred)&&!monitor.classList.contains('previewing')) {
    monitorPlaceholder('Предпросмотр на паузе',state.running?'Показ идёт — картинка вернётся, когда откроете окно':'Окно не в фокусе — так не тратится процессор','eye-off');
    return;
  }
  if (monitor.classList.contains('window-paused')||monitor.classList.contains('source-preview')) return;
  if (state.running) {
    if (!ui.previewOn) monitorPlaceholder('Показ идёт','Картинка в окне выключена — так не тратится процессор','eye-off','Включить');
    else monitorPlaceholder('Показ идёт','Картинка появится через пару секунд','broadcast');
    return;
  }
  if (ui.localPreviewId) return;
  if (ui.source==='queue' && ui.localNote) return monitorPlaceholder(...ui.localNote);
  if (ui.source==='screen') return ui.previewOn?monitorPlaceholder('Выберите экран или окно','','display'):monitorPlaceholder('Предпросмотр выключен','Так окно не тратит процессор','eye-off','Включить');
  monitorPlaceholder(state.queue.length?'Выберите видео':'Добавьте видео',state.queue.length?'Нажмите на ролик справа':'','broadcast');
}

function startPreview(state) {
  const video=$('#streamPreview'), monitor=$('#monitor');
  if (!previewAllowed()) {
    if (ui.hls||ui.rtc||ui.previewUrl) stopPreview();
    return;
  }
  if (!state.running) {
    // Локальный предпросмотр трогать нельзя — он живёт своей жизнью до эфира.
    if (ui.localPreviewId) return;
    if (ui.hls||ui.rtc||ui.previewUrl||video.srcObject||video.hasAttribute('src')) {
      ui.hls?.destroy(); ui.hls=null; ui.rtc?.close(); ui.rtc=null; ui.previewUrl=''; video.removeAttribute('src'); video.srcObject=null;
    }
    monitor.classList.remove('previewing'); return;
  }
  // Эфир пошёл — локальный предпросмотр больше не нужен.
  if (ui.localPreviewId) ui.localPreviewId='';
  const previewSource=(state.localPlaybackUrl||state.playbackUrl).replace(/live\.m3u8(?:\?.*)?$/,'preview.m3u8');
  // WebRTC — мгновенная картинка, но без звука: AAC эфира туда не проходит.
  // Включили звук предпросмотра — показываем HLS, в нём звук есть.
  const черезWebrtc=Boolean(state.webrtcUrl)&&!ui.webrtcFailed&&взять('previewSound')!=='1';
  const previewKey=`${черезWebrtc?'rtc':'hls'}|${previewSource}`;
  // Ключ включает способ показа: без этого связь WebRTC пересоздавалась на
  // каждом обновлении состояния, и картинка дёргалась.
  if (ui.previewUrl===previewKey && (ui.hls||ui.rtc)) return;
  ui.hls?.destroy(); ui.hls=null; ui.rtc?.close(); ui.rtc=null; ui.previewUrl=previewKey;
  if (!черезWebrtc) video.srcObject=null;
  if (черезWebrtc) {
    startWebrtcPreview(state.webrtcUrl, video, monitor, previewKey);
    return;
  }
  if (window.Hls?.isSupported()) {
    // Предпросмотр всегда живой, без отложенного показа: настройка задержки
    // убрана, поэтому и здесь минимальный буфер.
    const hls=new window.Hls({lowLatencyMode:true,liveSyncDurationCount:1,liveMaxLatencyDurationCount:3,maxBufferLength:12,maxMaxBufferLength:15,backBufferLength:1,manifestLoadingTimeOut:5000,levelLoadingTimeOut:5000}); ui.hls=hls;
    hls.loadSource(`${previewSource}?preview=${Date.now()}`); hls.attachMedia(video);
    hls.on(window.Hls.Events.MANIFEST_PARSED,()=>{monitor.classList.add('previewing');video.play().catch(()=>{});});
    hls.on(window.Hls.Events.ERROR,(_,data)=>{if(!data.fatal||!ui.status?.running)return;hls.destroy();ui.hls=null;ui.previewUrl='';if(ui.status?.stream?.state!=='offline')setTimeout(()=>startPreview(ui.status),2000);});
  }
}

function renderStorage(state){
  const cache=state.cache||{}, select=$('#cacheRoot');
  const drives=cache.drives||[];
  const signature=`${drives.join(',')}|${cache.root||''}`;
  if(ui.driveSignature!==signature){
    ui.driveSignature=signature;
    select.innerHTML=`<option value="">Диск с Windows</option>`+drives.map(drive=>`<option value="${drive}\\">${drive} диск</option>`).join('');
    select.value=cache.root||'';
  }
  const лимит=cache.limitGb?`${cache.limitGb} ГБ`:'авто';
  // «Занято 0 МБ» ничего не говорит — строка появляется, когда есть что считать.
  const занято=Number(cache.sizeMb)||0;
  setHidden($('#cacheInfo'),!занято);
  setText($('#cacheSize'),занято?`Занято ${занято} МБ из ${лимит}`:'');
  setDisabled($('#clearCache'),!занято);
  if(document.activeElement!==$('#cacheLimit'))$('#cacheLimit').value=String(cache.limitGb||0);
  const free=state.disk?.freeMb;
  const всего=state.disk?.totalMb;
  const место=free!==null&&free!==undefined&&всего
    ? ` · свободно ${(free/1024).toFixed(1)} из ${(всего/1024).toFixed(0)} ГБ`
    : '';
  // Полный путь занимал три строки и светил имя пользователя. Показываем диск
  // и конец пути, целиком — во всплывающей подсказке.
  const путь=String(cache.path||''), части=путь.split(/[\\/]/).filter(Boolean);
  const коротко=части.length>3?[части[0],'…',...части.slice(-2)].join('\\'):путь;
  setText($('#cacheHint'),путь&&занято?`${коротко}${место}`:'');
  setTitle($('#cacheHint'),путь);
}

function renderServers(state) {
  const servers=state.config.servers||[], active=state.config.activeServerId||'';
  const remote=state.rtsp?.remote||{};
  const список=$('#serverList');
  const подпись=JSON.stringify([servers.map(item=>[item.id,item.name,item.host,item.reachable]),active,remote.live,state.config.outputMode]);
  if(список.dataset.signature!==подпись){
    список.dataset.signature=подпись;
    список.innerHTML=servers.length?servers.map(item=>{
      const выбран=item.id===active&&state.config.outputMode==='remote';
      // Лампа у каждой карточки: красная — сервер не отвечает, зелёная-пульс —
      // через него сейчас идёт эфир, спокойная зелёная — на связи, серая —
      // ещё проверяем. Недоступный сервер краснеет, а не висит в «подключаюсь».
      const лампа=item.reachable===false?'down':(выбран&&remote.live)?'live':item.reachable===true?'ok':'wait';
      const состояние=item.reachable===false?'Не отвечает':'';
      return `<li class="server-card${выбран?' on':''}" data-id="${escapeHtml(item.id)}">
        <button class="card-pick" type="button" aria-pressed="${выбран}" title="Вещать через этот сервер">
          <i class="lamp ${лампа}"></i>
          <b>${escapeHtml(item.name)}</b>
          <em>${состояние}</em>
          <small>${escapeHtml(item.host)}</small>
        </button>
        <button class="card-more" type="button" data-edit="${escapeHtml(item.id)}" aria-label="Настроить «${escapeHtml(item.name)}»">···</button>
      </li>`;
    }).join(''):'<li class="server-empty">Сервера пока нет.<br>Он даёт постоянную ссылку — раздать её можно один раз и больше не менять.</li>';
  }
  // Молчим, когда всё идёт как надо: об этом уже говорят лампа и карточка.
  // Порт — тот, что записан у сервера: раньше подсказка всегда называла 8554.
  const порт=servers.find(item=>item.id===active)?.rtspPort||8554;
  setText($('#serverHint'),!servers.length?'Есть свой VPS — подключите его, и ссылка перестанет меняться.'
    :remote.reachable===false?`Сервер не отвечает. Проверьте, что машина включена и порт ${порт} открыт.`
    :state.config.outputMode!=='remote'?'Выберите сервер, чтобы вещать через него.'
    :'');
}

// «Этот ПК»: одна ссылка для своей сети (друзьям рядом) и, если есть белый IP,
// ссылка через интернет. Подпись над ссылкой, в самой ссылке — только адрес.
function заполнитьСсылку(строкаId, подписьId, url){
  const строка=$(строкаId), подпись=$(подписьId);
  setHidden(строка,!url); setHidden(подпись,!url);
  const кнопка=строка.querySelector('.direct-copy');
  if(url){ setText(строка.querySelector('code'),url); if(кнопка.dataset.url!==url)кнопка.dataset.url=url; }
}
function renderLocalOutput(state){
  const d=state.rtsp?.direct||{};
  const direct=$('#directAccess');
  if(!direct.disabled)direct.checked=Boolean(state.config.directAccess||state.config.whiteIp);
  заполнитьСсылку('#localLinkRow','#localLinkCaption',d.local||'');
  заполнитьСсылку('#whiteLinkRow','#whiteLinkCaption',d.white||'');
  const поле=$('#whiteIp');
  if(document.activeElement!==поле) поле.value=state.config.whiteIp||'';
  // Порт берём из самой ссылки: RTSP этого ПК слушает не 8554 (тот — у своего
  // сервера), и подсказка отправляла открывать на роутере не тот порт.
  const порт=(d.white||'').match(/:(\d+)\//)?.[1]||'';
  setText($('#localHint'),d.white
    ?`Для интернета на роутере должен быть открыт порт ${порт} (TCP).`
    :d.local
      ?'Откроется у друзей в вашей сети. Для интернета впишите белый IP.'
      :'Пока ссылка работает только на этом ПК.');
}

// Прямая ссылка — по клику копируем.
$('#setNet').addEventListener('click',async event=>{
  const кнопка=event.target.closest('.direct-copy'); if(!кнопка)return;
  const получилось=await copyText(кнопка.dataset.url||'');
  toast(получилось?'Ссылка скопирована':'Не удалось скопировать',!получилось);
});
$('#directAccess').addEventListener('change',async event=>{
  const control=event.currentTarget, directAccess=control.checked;
  control.disabled=true;
  try{
    const state=await saveConfig(directAccess?{directAccess}:{directAccess,whiteIp:''});
    render(state);
    if(directAccess&&state.running)toast('Прямая ссылка заработает после остановки эфира.');
  }catch(error){control.checked=!directAccess; toast(error.message,true);}
  finally{control.disabled=false;}
});
// Белый IP: сохраняем, как только человек закончил вводить.
$('#whiteIp').addEventListener('change',async()=>{
  try{ render(await saveConfig({whiteIp:$('#whiteIp').value.trim()})); toast($('#whiteIp').value.trim()?'Белый IP сохранён':'Белый IP убран'); }
  catch(error){ toast(error.message,true); }
});

// Карточка целиком — переключатель: нажали, значит вещаем через этот сервер.
$('#serverList').addEventListener('click',async event=>{
  const правка=event.target.closest('[data-edit]');
  if(правка)return openServerDialog(правка.dataset.edit);
  const карточка=event.target.closest('.server-card');
  if(!карточка)return;
  try{ render(await api(`/api/servers/${encodeURIComponent(карточка.dataset.id)}/activate`,{method:'POST'})); }
  catch(error){ toast(error.message,true); }
});

const serverDialog=$('#serverDialog');
let правимСервер='';

function показатьОшибку(поле,текст){ поле.textContent=текст||''; поле.hidden=!текст; }

async function openServerDialog(id){
  const сервер=(ui.status?.config?.servers||[]).find(item=>item.id===id);
  if(!сервер)return;
  правимСервер=id;
  $('#serverDialogTitle').textContent=сервер.name;
  $('#serverRename').value=сервер.name;
  $('#serverAddress').value=сервер.host;
  $('#serverPermanent').checked=сервер.permanentLink!==false;
  рисоватьРежимСсылки();
  $('#wipeConfirm').hidden=true;
  $('#wipePassword').value='';
  показатьОшибку($('#serverDialogError'),'');
  // Ключ прячем: это пароль, показывать его первым встречному через плечо ни
  // к чему. Точки, пока не нажмут «показать»; настоящее значение — в data-key.
  const плашка=$('#serverKeyValue');
  плашка.dataset.key=''; плашка.dataset.shown='0'; плашка.textContent='••••••••••••';
  if(!serverDialog.open||serverDialog.classList.contains('closing'))serverDialog.showModal();
  // Запоздалый ответ по прошлому серверу не должен показать его ключ в окне
  // другого: пишем, только если это всё ещё последний запрос и тот же сервер.
  const номер=ui.keyRequest=(ui.keyRequest||0)+1;
  let ключ='';
  try{ ключ=(await api(`/api/servers/${encodeURIComponent(id)}/key`)).key||''; }catch{}
  if(номер!==ui.keyRequest||правимСервер!==id||!serverDialog.open)return;
  плашка.dataset.key=ключ;
  рисоватьКлюч();
}

function рисоватьКлюч(){
  const плашка=$('#serverKeyValue');
  const есть=Boolean(плашка.dataset.key);
  const открыт=плашка.dataset.shown==='1';
  плашка.textContent=!есть?'ключа нет — сервер подключён без него'
    :открыт?плашка.dataset.key:'••••••••••••';
  $('#revealServerKey').querySelector('use').setAttribute('href',открыт?'#i-eye-off':'#i-eye');
  $('#revealServerKey').hidden=!есть;
  $('#copyServerKey').hidden=!есть;
}

function рисоватьРежимСсылки(){
  const постоянная=$('#serverPermanent').checked;
  $('#permanentNote').textContent=постоянная
    ?'Один адрес навсегда — раздайте его раз и не меняйте.'
    :'Случайный адрес. Можно сменить в любой момент — старая ссылка перестанет открываться.';
  $('#serverNewLink').hidden=постоянная;
}
$('#serverPermanent').addEventListener('change',рисоватьРежимСсылки);
$('#serverNewLink').addEventListener('click',async()=>{
  const кнопка=$('#serverNewLink'); кнопка.disabled=true;
  try{
    render(await api(`/api/servers/${encodeURIComponent(правимСервер)}/linkmode`,{method:'POST',body:JSON.stringify({permanent:false,regenerate:true})}));
    toast('Новый адрес готов — старая ссылка больше не работает');
  }catch(error){ показатьОшибку($('#serverDialogError'),error.message); }
  finally{ кнопка.disabled=false; }
});

function закрытьДиалогСервера(){
  // Только close(): removeAttribute('open') оставляло модальное окно в
  // половинчатом состоянии — логически закрыто, а на экране висит.
  try{ serverDialog.close(); }catch{ serverDialog.removeAttribute('open'); }
}
$('#serverDialogClose').addEventListener('click',закрытьДиалогСервера);
// Клик по затемнению и Escape закрывают тоже — как ждёшь от любого окна.
// Но закрываем только если нажатие И началось на затемнении: иначе выделение
// текста в поле, когда мышь заезжает за край и отпускается на фоне, считалось
// кликом по фону и захлопывало окно — бесячий стандартный баг.
let нажалиНаФон=false;
serverDialog.addEventListener('mousedown',event=>{ нажалиНаФон=(event.target===serverDialog); });
serverDialog.addEventListener('click',event=>{ if(event.target===serverDialog && нажалиНаФон)закрытьДиалогСервера(); });
serverDialog.addEventListener('cancel',event=>{ event.preventDefault(); закрытьДиалогСервера(); });
$('#revealServerKey').addEventListener('click',()=>{
  const плашка=$('#serverKeyValue');
  плашка.dataset.shown=плашка.dataset.shown==='1'?'0':'1';
  рисоватьКлюч();
});
$('#copyServerKey').addEventListener('click',async()=>{
  const ключ=$('#serverKeyValue').dataset.key||'';
  if(!ключ)return toast('Ключа нет',true);
  const получилось=await copyText(ключ);
  toast(получилось?'Ключ скопирован — можно отдать другу':'Не удалось скопировать',!получилось);
});
$('#saveServer').addEventListener('click',async()=>{
  const кнопка=$('#saveServer'); кнопка.disabled=true;
  try{
    const результат=await api(`/api/servers/${encodeURIComponent(правимСервер)}/edit`,{method:'POST',
      body:JSON.stringify({name:$('#serverRename').value,host:$('#serverAddress').value,permanentLink:$('#serverPermanent').checked})});
    // Окно закрываем первым: если перерисовка споткнётся, это не должно
    // оставлять человека в открытом окне с уже сохранёнными изменениями.
    закрытьДиалогСервера(); toast('Сохранено'); render(результат.status);
  }catch(error){ показатьОшибку($('#serverDialogError'),error.message); }
  finally{ кнопка.disabled=false; }
});
$('#serverForget').addEventListener('click',async()=>{
  const сервер=(ui.status?.config?.servers||[]).find(item=>item.id===правимСервер);
  if(!await подтвердить(`Убрать сервер «${сервер?.name||'без названия'}» из списка?`,'Убрать','Ссылка через него перестанет работать. На самой машине ничего не изменится.'))return;
  try{
    const результат=await api(`/api/servers/${encodeURIComponent(правимСервер)}/remove`,{method:'POST',body:JSON.stringify({password:''})});
    закрытьДиалогСервера(); toast('Сервер убран из списка — на машине ничего не изменилось'); render(результат.status);
  }catch(error){ показатьОшибку($('#serverDialogError'),error.message); }
});
// Первое нажатие раскрывает поле пароля, второе — сносит. Раньше здесь стояло
// системное окно ввода, и его закрытие крестиком считалось за согласие: сервер
// исчезал из списка, хотя человек отказался.
$('#serverWipe').addEventListener('click',async()=>{
  if($('#wipeConfirm').hidden){
    $('#wipeConfirm').hidden=false;
    $('#serverWipe').textContent='Снести';
    $('#wipePassword').focus();
    return;
  }
  const пароль=$('#wipePassword').value;
  if(!пароль)return показатьОшибку($('#serverDialogError'),'Введите пароль root — без него удалить с машины нельзя.');
  const кнопка=$('#serverWipe'); кнопка.disabled=true; кнопка.textContent='Сношу…';
  try{
    const результат=await api(`/api/servers/${encodeURIComponent(правимСервер)}/remove`,{method:'POST',body:JSON.stringify({password:пароль})});
    закрытьДиалогСервера();
    toast(результат.cleaned?'Сервер очищен и убран из списка':'Убран из списка, но на машине не очистился');
    render(результат.status);
  }catch(error){ показатьОшибку($('#serverDialogError'),error.message); }
  finally{ кнопка.disabled=false; кнопка.textContent='Снести'; }
});
serverDialog.addEventListener('close',()=>{ $('#serverWipe').textContent='Снести с машины…'; $('#wipeConfirm').hidden=true; });

// Откуда ролик — по адресу: человеку понятнее «YouTube», чем «медиа по ссылке».
function источник(item){
  if(item.local)return 'Файл';
  const адрес=String(item.sourceUrl||'').toLowerCase();
  if(/youtu\.?be/.test(адрес))return 'YouTube';
  if(/vk\.(com|ru)|vkvideo/.test(адрес))return 'VK Видео';
  if(/rutube/.test(адрес))return 'Rutube';
  if(/twitch/.test(адрес))return 'Twitch';
  if(/animelib|anilib/.test(адрес))return 'AnimeLib';
  if(/kodik|aniqit/.test(адрес))return 'Kodik';
  try{ return new URL(item.sourceUrl).hostname.replace(/^www\./,''); }catch{ return 'Ссылка'; }
}
function queueRowHtml(item,index,state,{готовые,качаются,подсказкаТрека,фокус}){
  const играет=state.currentId===item.id&&state.running, смотрим=ui.localPreviewId===item.id&&!state.running;
  // Выбранный без эфира ролик — с него начнётся эфир.
  const выбран=!state.running&&ui.selectedId===item.id;
  // Подпись — только то, что отличает ролик от остальных. «Готово» у каждого
  // файла и «Идёт показ» рядом с эквалайзером и рамкой ничего не добавляли.
  const метка=item.unavailable?'<span class="q-bad">недоступен — пропускается</span>'
    :играет?''
    :выбран?'<span class="q-live">Начнётся с него</span>'
    :смотрим?'<span class="q-ready">Смотрите здесь</span>'
    :качаются.has(item.id)?'<span class="q-load">Скачиваю…</span>'
    :найденыСубтитры(item)?`<span class="q-ready" title="${escapeHtml(найденыСубтитры(item))}">${icon('check')}${краткоСубтитры(item)}</span>`
    :'';
  const длина=item.duration?formatTime(item.duration):'';
  const безИсточника=Boolean(!item.unavailable&&!играет&&!выбран&&!смотрим&&!качаются.has(item.id)&&найденыСубтитры(item));
  const классы=['queue-item',играет?'playing':'',выбран?'selected':'',item.unavailable?'unavailable':''].filter(Boolean).join(' ');
  return `<div class="${классы}" data-id="${escapeHtml(item.id)}"${item.unavailable?' data-unavailable="1"':''}>`
    +`<button type="button" class="queue-pick" title="${подсказкаТрека}">`
    +(играет?'<span class="q-bars" aria-label="Идёт показ"><i></i><i></i><i></i></span>':`<span class="q-index">${index+1}</span>`)
    +`<span class="q-grip" aria-hidden="true">${icon('grip')}</span>`
    // При наведении поверх превью — кнопка «играть»: сразу видно, что клик включит ролик.
    +`<span class="queue-art">${icon('note')}${item.thumbnail?`<img src="${escapeHtml(item.thumbnail)}" alt="" loading="lazy" decoding="async" onerror="this.remove()">`:''}${длина?`<span class="q-dur">${длина}</span>`:''}${играет?'':`<span class="q-play">${icon('play')}</span>`}</span>`
    +`<span class="queue-title"><b translate="no" title="${escapeHtml(item.title)}">${escapeHtml(item.title)}</b><small>${безИсточника?'':`<span>${escapeHtml(источник(item))}</span>`}${метка&&!безИсточника?'<i></i>':''}${метка}</small></span></button>`
    +`<button type="button" class="remove-item" aria-label="Убрать из очереди" title="Убрать из очереди">${icon('close')}</button>${item.id===фокус?панельДорожек(item):''}</div>`;
}
// Пустая очередь — приглашение, а не пустота: куда перетащить и что можно вставить.
function queueEmptyHtml(){
  return `<div class="queue-empty"><div class="deck-icon">${icon('note')}</div><small>Ролики из ссылок и файлов встанут сюда по порядку</small></div>`;
}

// ─── Дорожки: звук, субтитры, размер ───────────────────────────────────────────
// Для выбранного или играющего ролика список дорожек приходит с сервера
// (GET /api/queue/:id/tracks); тот же ответ говорит, нашлись ли субтитры рядом с файлом.
const ЯЗЫКИ={ru:['Русский','Русские'],en:['Английский','Английские'],ja:['Японский','Японские'],uk:['Украинский','Украинские'],de:['Немецкий','Немецкие'],fr:['Французский','Французские'],es:['Испанский','Испанские'],zh:['Китайский','Китайские'],ko:['Корейский','Корейские'],it:['Итальянский','Итальянские']};
const ПСЕВДОНИМЫ={rus:'ru',russian:'ru','ru-ru':'ru',eng:'en',english:'en',jpn:'ja',jap:'ja',ukr:'uk',deu:'de',ger:'de',fra:'fr',fre:'fr',spa:'es',zho:'zh',chi:'zh',kor:'ko',ita:'it'};
function языкДорожки(lang){const код=String(lang||'').toLowerCase();return ЯЗЫКИ[ПСЕВДОНИМЫ[код]||код.slice(0,2)]||null;}
// В строке очереди места мало — там короткая подпись; полная («Русские субтитры найдены») — в панели дорожек.
function краткоСубтитры(item){
  const внешние=ui.tracks.get(item.id)?.external||[];
  if(!внешние.length)return '';
  const язык=языкДорожки(внешние[0].lang);
  return язык?`Есть ${язык[1].toLowerCase()} субтитры`:'Есть субтитры';
}
function найденыСубтитры(item){
  const внешние=ui.tracks.get(item.id)?.external||[];
  if(!внешние.length)return '';
  const язык=языкДорожки(внешние[0].lang);
  return язык?`${язык[1]} субтитры найдены`:'Субтитры найдены';
}
const имяФайла=path=>String(path||'').split(/[\\/]/).pop();
const тот_же_путь=(a,b)=>String(a||'').replace(/\\/g,'/').toLowerCase()===String(b||'').replace(/\\/g,'/').toLowerCase();
function названиеДорожки(track,index,запасное){
  const язык=языкДорожки(track.lang);
  const части=[язык?язык[0]:track.lang?track.lang.toUpperCase():`${запасное} ${index+1}`,track.title,track.codec?String(track.codec).toUpperCase():''].filter(Boolean);
  return `${index+1}. ${части.join(' · ')}`;
}
function панельДорожек(item){
  const info=ui.tracks.get(item.id); if(!info)return '';
  const audio=info.audio||[], встроенные=info.subtitles||[], внешние=info.external||[], выбор=info.subtitle;
  if(!item.local&&audio.length<2&&!встроенные.length&&!внешние.length&&!выбор)return '';
  let текущий='off', свой='';
  if(выбор?.kind==='external'){const i=внешние.findIndex(e=>тот_же_путь(e.path,выбор.path));текущий=i>=0?`ext:${i}`:'own';if(i<0)свой=`<option value="own" selected>Свой файл · ${escapeHtml(имяФайла(выбор.path))}</option>`;}
  else if(выбор?.kind==='embedded')текущий=`emb:${встроенные.findIndex(t=>t.index===выбор.index)}`;
  const варианты=[`<option value="off"${текущий==='off'?' selected':''}>Выключены</option>`,
    ...внешние.map((e,i)=>`<option value="ext:${i}"${текущий===`ext:${i}`?' selected':''}>${escapeHtml(`${e.lang&&языкДорожки(e.lang)?языкДорожки(e.lang)[1]+' · ':''}${e.name}`)}</option>`),
    ...встроенные.map((t,i)=>`<option value="emb:${i}"${текущий===`emb:${i}`?' selected':''}>${escapeHtml(`Встроенные · ${названиеДорожки(t,i,'Дорожка')}${t.bitmap?' (картинкой)':''}`)}</option>`),свой].join('');
  const строки=[];
  if(audio.length>1)строки.push(`<label class="trk"><span>Звук</span><select data-trk="audio" aria-label="Звуковая дорожка">${audio.map((t,i)=>`<option value="${i}"${i===(info.audioTrack||0)?' selected':''}>${escapeHtml(названиеДорожки(t,i,'Дорожка'))}</option>`).join('')}</select></label>`);
  if(встроенные.length||внешние.length||выбор||item.local)строки.push(`<label class="trk"><span>Субтитры</span><select data-trk="sub" aria-label="Субтитры">${варианты}</select></label>`);
  if(выбор)строки.push(`<div class="trk"><span>Размер</span><div class="seg" role="radiogroup" aria-label="Размер субтитров">${[['small','Мелкие'],['normal','Обычные'],['large','Крупные']].map(([v,t])=>`<button type="button" role="radio" aria-checked="${v===(info.subStyle||'normal')}" data-substyle="${v}">${t}</button>`).join('')}</div></div>`);
  const найдено=найденыСубтитры(item);
  if(найдено&&!выбор)строки.push(`<p class="trk-note found">${icon('check')}<span>${найдено}</span><button type="button" class="link" data-trk-on="ext:0">Включить</button></p>`);
  else if(найдено&&выбор?.kind==='external')строки.push(`<p class="trk-note found">${icon('check')}<span>${найдено}</span><em>включены</em></p>`);
  else if(!найдено&&!встроенные.length&&!выбор&&item.local)строки.push(`<p class="trk-note">Перетащите .srt, .ass или .vtt на ролик — субтитры привяжутся к нему.</p>`);
  return строки.length?`<div class="track-card">${строки.join('')}</div>`:'';
}
function фокусДорожек(state){return state.running&&state.activeKind==='queue'?state.currentId:(ui.selectedId||'');}
async function загрузитьДорожки(id){
  try{ui.tracks.set(id,await api(`/api/queue/${encodeURIComponent(id)}/tracks`));}
  catch{ui.tracks.set(id,{audio:[],subtitles:[],external:[]});}
  ui.tracksVersion++;
}
// Сначала выбранный ролик, потом остальные файлы по одному: ffprobe тяжёл, а «найдены субтитры» нужно видеть у всех.
async function подтянутьДорожки(state,фокус){
  const есть=new Set(state.queue.map(item=>item.id));
  for(const id of [...ui.tracks.keys()])if(!есть.has(id)){ui.tracks.delete(id);ui.tracksVersion++;}
  if(ui.tracksFocus!==фокус){ui.tracksFocus=фокус;if(фокус&&ui.tracks.has(фокус)&&!ui.tracksBusy){ui.tracks.delete(фокус);}}
  if(ui.tracksBusy)return;
  const нужные=[фокус,...state.queue.filter(item=>item.local&&!item.unavailable).map(item=>item.id)].filter((id,i,all)=>id&&all.indexOf(id)===i&&есть.has(id)&&!ui.tracks.has(id)).slice(0,24);
  if(!нужные.length)return;
  ui.tracksBusy=true;
  try{for(const id of нужные){if(!ui.status?.queue.some(item=>item.id===id))continue;await загрузитьДорожки(id);if(ui.status)render(ui.status);}}
  finally{ui.tracksBusy=false;}
}
async function отправитьДорожки(id,тело,сообщение){
  try{
    ui.tracks.set(id,await api(`/api/queue/${encodeURIComponent(id)}/tracks`,{method:'POST',body:JSON.stringify(тело)}));
    ui.tracksVersion++; if(ui.status)render(ui.status); toast(сообщение);
  }catch(error){toast(error.message,true);if(ui.status){ui.tracksVersion++;render(ui.status);}}
}
async function привязатьСубтитры(path,цель){
  const state=ui.status, id=(state?.queue||[]).some(item=>item.id===цель)?цель:фокусДорожек(state||{queue:[]});
  if(!id)return toast('Сначала выберите ролик в очереди, потом бросьте субтитры на него',true);
  ui.selectedId=state?.running?ui.selectedId:id;
  await отправитьДорожки(id,{subtitle:{kind:'external',path}},`Субтитры подключены: ${имяФайла(path)}`);
}
$('#queueList').addEventListener('change',event=>{
  const select=event.target.closest('select[data-trk]'); if(!select)return;
  const id=select.closest('.queue-item')?.dataset.id, info=ui.tracks.get(id); if(!id||!info)return;
  if(select.dataset.trk==='audio')return отправитьДорожки(id,{audioTrack:Number(select.value)},'Звук переключён');
  const value=select.value;
  if(value==='own')return;
  const subtitle=value==='off'?null:value.startsWith('ext:')?{kind:'external',path:info.external[Number(value.slice(4))]?.path}:{kind:'embedded',index:Number(value.slice(4))};
  отправитьДорожки(id,{subtitle},value==='off'?'Субтитры выключены':'Субтитры включены');
});
// Файл субтитров, брошенный на ролик, привязывается именно к нему: запоминаем, над чем он завис.
addEventListener('dragover',event=>{
  if(![...(event.dataTransfer?.types||[])].includes('Files'))return;
  const строка=event.target.closest?.('.queue-item'), id=строка?.dataset.id||'';
  if(id!==ui.dropTargetId){$$('.queue-item.drop-target').forEach(node=>node.classList.remove('drop-target'));ui.dropTargetId=id;строка?.classList.add('drop-target');}
  $('#queueList').classList.add('dropping');
},true);
for(const имя of ['drop','dragend'])addEventListener(имя,()=>{$('#queueList').classList.remove('dropping');setTimeout(()=>$$('.queue-item.drop-target').forEach(node=>node.classList.remove('drop-target')),400);},true);
addEventListener('dragleave',event=>{if(!event.relatedTarget)$('#queueList').classList.remove('dropping');},true);

// ─── Пустой экран ──────────────────────────────────────────────────────────────
$('#heroForm').addEventListener('submit',event=>{event.preventDefault();добавитьПоАдресу($('#heroUrl'),event.submitter);});
$('#tileFile').addEventListener('click',()=>{window.location.href='vrcast://pick-media';});
$('#tileScreen').addEventListener('click',()=>chooseSource('screen'));
$('#untrustedClose').addEventListener('click',()=>{ui.untrustedClosed=true;положить('untrustedHint','1');if(ui.status)paintStage(ui.status);});
// Ссылку можно просто вставить: Ctrl+V в любом месте окна, кроме полей ввода.
document.addEventListener('paste',event=>{
  if(event.target.closest?.('input,textarea,select,[contenteditable]'))return;
  const текст=(event.clipboardData?.getData('text')||'').trim();
  if(/^https?:\/\/\S+$/i.test(текст)){event.preventDefault();$('#mediaUrl').value=текст;добавитьПоАдресу($('#mediaUrl'),$('#addButton'));}
});

// Метки на кадре: красное «ЭФИР» — то, что видят в VRChat; жёлтое
// «ПРЕДПРОСМОТР» — источник, который ещё не в эфире.
// Канал наружу: сколько реально пролезает до своего сервера или через туннель,
// и предупреждение, если включён VPN — поток тогда идёт через него кругом.
// Напротив каждого сервиса быстрой ссылки — его средняя скорость по замерам.
const мбит=kbps=>`${(kbps/1000).toLocaleString('ru-RU',{maximumFractionDigits:1})} Мбит/с`;
// В режиме «Быстрая ссылка» все сервисы подняты сразу — показываем, какие
// реально работают сейчас; вне его — итог кнопки «Проверить» или прошлые замеры.
function paintTunnelSpeeds(state){
  const скорости=state.tunnel?.speeds||{}, проверка=state.tunnel?.test||{}, пул=state.tunnel?.options||[];
  for(const option of $('#tunnelProviderSelect').options){
    if(option.value==='auto')continue;
    option.dataset.base||=option.textContent;
    const итог=проверка.results?.[option.value], ссылка=пул.find(з=>з.key===option.value);
    const хвост=ссылка?(ссылка.state==='ready'?`${ссылка.active?' · сейчас':' · работает'}${ссылка.outside?' (снаружи)':ссылка.kbps?` ~${мбит(ссылка.kbps)}`:''}`
        :ссылка.state==='failed'?' · не работает':' · поднимается…')
      :проверка.running&&!итог?' · проверяю…':итог?.error?' · не отвечает':скорости[option.value]?` · ~${мбит(скорости[option.value])}`:'';
    setText(option,option.dataset.base+хвост);
  }
  // Cloudflare реально не пробился, а VPN включён и карта не выбрана — подсказка
  // с кнопкой «мимо VPN». Только по факту проверки: у кого через VPN работает,
  // тому не показываем.
  const cf=пул.find(з=>з.key==='cloudflare'), мимо=cf?.state==='failed'&&state.network?.vpn&&!state.network?.chosen;
  const заметка=$('#tunnelSpeedNote');
  setText(заметка,мимо?`Cloudflare не пробился через VPN (${state.network.vpn}) — нажмите, чтобы пустить ссылки мимо VPN`:'В «Авто» программа берёт самый быстрый из работающих');
  заметка.classList.toggle('link-like',Boolean(мимо));
  заметка.tabIndex=мимо?0:-1; заметка.setAttribute('role',мимо?'button':'note');
  const кнопка=$('#testTunnels');
  setDisabled(кнопка,Boolean(проверка.running||state.running));
  setText(кнопка,проверка.running?'Проверяю…':'Проверить');
  setTitle(кнопка,state.running?'Остановите эфир, чтобы проверить сервисы':'Поднять каждый сервис по очереди и измерить скорость');
}
$('#tunnelSpeedNote').addEventListener('click',()=>{ if($('#tunnelSpeedNote').classList.contains('link-like'))кМимоVpn(); });
$('#testTunnels').addEventListener('click',async()=>{try{render(await api('/api/tunnels/test',{method:'POST'}));toast('Проверяю сервисы по очереди — около минуты');}catch(error){toast(error.message,true);}});
// Выбор сетевой карты для потока на свой сервер. Перерисовываем только когда
// список карт или выбор поменялись, иначе открытый список закрывался бы сам.
// Карты мимо VPN с интернетом — выбор; VPN и карты без сети (VirtualBox,
// Hyper-V, WSL) видны серыми, выбрать их нельзя. Выбор помнится по имени карты.
const картаЖива=к=>к.online&&!к.vpn;
function paintAdapters(state,force=false){
  const select=$('#remoteAdapter'), выбрана=state.network?.chosen||'', имя=state.config.remoteBindName||'';
  const карты=(state.network?.adapters||[]).map(к=>({name:к.name,address:к.address,vpn:к.vpn,online:к.online||к.address===выбрана}))
    .sort((a,b)=>картаЖива(b)-картаЖива(a));
  const auto=state.config.routeAuto, bound=карты.find(к=>к.address===state.network?.bound);
  setText($('#adapterHint'),auto?(bound?`Авто · через ${bound.name}`:'Авто · при сбое попробует напрямую, мимо VPN')
    :имя?(выбрана?'Свой сервер и туннели через выбранную карту':'Карта отключена · как в системе'):'Только системный маршрут, включая VPN');
  const подпись=JSON.stringify([карты,выбрана,имя,auto]);
  if(!force&&(select.dataset.sig===подпись||document.activeElement===select||ui.savingAdapter))return;
  select.dataset.sig=подпись;
  const пропала=имя&&!выбрана;
  select.innerHTML=`<option value="__auto">Авто</option><option value="">Как в системе</option>`+карты.map(к=>`<option value="${escapeHtml(к.address)}"${картаЖива(к)?'':' disabled'}>${escapeHtml(к.name)} · ${escapeHtml(к.address)}${к.vpn?' · VPN':!к.online?' · без интернета':''}</option>`).join('')
    +(пропала?`<option value="__gone" disabled>${escapeHtml(имя)} · сейчас не подключена</option>`:'');
  select.value=выбрана||(пропала?'__gone':auto?'__auto':'');
}
$('#remoteAdapter').addEventListener('blur',()=>{if(ui.status)paintAdapters(ui.status);});
$('#remoteAdapter').addEventListener('change',event=>saveAdapter(event.target.value));
async function saveAdapter(value,message){
  if(ui.savingAdapter)return;
  ui.savingAdapter=true;
  $('#goLive').disabled=true;
  $('#remoteAdapter').disabled=true;
  try{
    const state=await api('/api/config',{method:'POST',body:JSON.stringify({remoteBindAddress:value})});
    render(state);
    if(value&&value!=='__auto'&&state.network?.chosen!==value)return toast('Карта недоступна. Проверьте подключение.',true);
    toast(message||(value==='__auto'?'Автовыбор маршрута включён':value?'Поток пойдёт через выбранную карту':'Поток пойдёт как решит система'));
  }
  catch(error){toast(error.message,true);}
  finally{
    ui.savingAdapter=false;
    $('#remoteAdapter').disabled=false;
    // При отказе подпись списка не меняется, а пользователь уже сменил выбор.
    if(ui.status){paintAdapters(ui.status,true);render(ui.status);}
  }
}
// «Через VPN» — кнопка в одно касание: выбирает карту с интернетом мимо VPN
// (самую быструю по отклику). Нет такой — открываем выбор карты.
async function кМимоVpn(){
  const карта=(ui.status?.network?.adapters||[]).filter(картаЖива).sort((a,b)=>(a.rttMs||1e9)-(b.rttMs||1e9))[0];
  if(!карта){
    открытьНастройки('setNet');
    $('#serverAdvanced').open=true;
    const select=$('#remoteAdapter');
    select.classList.remove('flash'); void select.offsetWidth; select.classList.add('flash');
    select.focus();
    return toast('Не нашёл карту с интернетом мимо VPN — выберите вручную',true);
  }
  await saveAdapter(карта.address,`Поток и ссылки пойдут мимо VPN — через «${карта.name}»`);
}
function paintServerSpeed(state){
  const замер=state.performance?.remoteSpeedTest, кбит=Number(state.performance?.remoteCapacityKbps)||0, кнопка=$('#serverSpeedTest');
  кнопка.disabled=Boolean(замер?.running||state.running||!state.config.activeServerId);
  setText(кнопка,замер?.running?'Меряю…':'Замерить');
  setTitle(кнопка,state.running?'Остановите эфир — замер займёт весь канал':'Шесть секунд гоним тестовое видео на сервер и считаем скорость');
  setText($('#serverSpeedHint'),замер?.running?'Гоню тестовое видео, секунд десять…'
    :замер?.error?замер.error
    :кбит?`~${(кбит/1000).toLocaleString('ru-RU',{maximumFractionDigits:1})} Мбит/с — битрейт «Авто» подстроится под это`
    :'Ещё не мерили');
}
$('#serverSpeedTest').addEventListener('click',async()=>{try{render(await api('/api/servers/speedtest',{method:'POST'}));}catch(error){toast(error.message,true);}});
function paintNetInfo(state){ paintServerSpeed(state); }
// Одна метка на кадре: первая из настоящих проблем. Цвет — по серьёзности,
// нажатие — только там, где есть что сделать сразу (VPN → обход).
function paintHealth(state,{streamReady,streamStalled,тяжело,perf,q,events,remote}){
  const chip=$('#healthChip');
  let проблема=null;
  if(state.running){
    const наружу=state.config.outputMode!=='local', маршрут=state.network?.route||'', vpn=наружу&&маршрут==='vpn'?state.network?.vpn:'';
    const ratio=Number(perf.realtimeRatio||0), туннельМбит=Number(state.tunnel?.metrics?.throughputMbps)||0;
    const congested=events.some(e=>e.kind==='remote-congestion'&&Date.now()-e.at<15000);
    const хвост=Number(perf.remoteBacklogSec)||0;
    const remoteMode=state.config.outputMode==='remote';
    if(streamStalled)проблема=['bad','Не успевает — снизьте качество'];
    else if(remoteMode&&remote.configured&&remote.reachable===false)проблема=['bad','Сервер не отвечает'];
    else if(remoteMode&&remote.channelRejected)проблема=['bad','Сервер принимает только постоянную ссылку'];
    else if(state.config.outputMode==='tunnel'&&state.tunnel?.serves===false)проблема=['bad',state.tunnel.error||'Ссылка не отдаёт поток'];
    else if(тяжело)проблема=['bad','Видеокарта не кодирует — поставьте 720p и 30 кадров'];
    else if(congested)проблема=['warn','Свой сервер не успевал — битрейт снижен автоматически'];
    else if(хвост>=1)проблема=['warn',`Свой сервер отстаёт на ${хвост.toFixed(1).replace('.',',')} с`];
    else if(state.config.outputMode==='tunnel'&&туннельМбит>0&&туннельМбит<1.2)проблема=['warn',`Туннель медленный (~${туннельМбит.toLocaleString('ru-RU')} Мбит/с) — нужен свой сервер`];
    else if(vpn)проблема=['warn',`Поток идёт через VPN (${vpn}) — нажмите, чтобы обойти`,'vpn'];
    else if(streamReady&&ratio&&ratio<0.97)проблема=['warn',`Отстаёт на ${Math.round((1-ratio)*100)}%`];
    else if(state.playback?.buffering)проблема=['warn','Загружаю видео'];
    else if(!streamReady)проблема=['warn','Запускаю показ'];
    if(проблема){
      const подробно=[`Фризов ${q.freezes||0} на ${q.freezeSeconds||0} с всего`,events.length?`Последнее: ${events[events.length-1].detail}`:''].filter(Boolean).join('\n');
      setTitle(chip,`${проблема[1]}\n${подробно}`);
    }
  }
  setHidden(chip,!проблема);
  if(!проблема)return;
  setClass(chip,`tag-chip soft health-chip ${проблема[0]}${проблема[2]?' action':''}`);
  chip.dataset.fix=проблема[2]||'';
  setText($('#healthChipText'),проблема[1]);
}
$('#healthChip').addEventListener('click',()=>{ if($('#healthChip').dataset.fix==='vpn')кМимоVpn(); });

// Метка на кадре — только там, где без неё легко ошибиться: что на экране не то,
// что видят в VRChat. «Идёт показ» кадр говорит рамкой, «Показ не идёт» — пустотой.
function paintMonitorTags(state){
  const кадр=$('#monitor'), метка=$('#monitorTag');
  let текст='', класс='';
  if(!$('#firstRun').hidden){ setHidden(метка,true); return; }
  if(state.running){
    if(ui.source!==(state.activeKind==='screen'?'screen':'queue')){ текст=`В эфире ${state.activeKind==='screen'?'экран':'видео'}`; класс='plain'; }
  } else if(кадр.classList.contains('source-preview')||кадр.classList.contains('window-paused')){
    текст='Не в показе'; класс='cue';
  } else if(ui.localPreviewId){
    текст='Только у вас'; класс='plain';
  }
  setHidden(метка,!текст);
  if(текст){ setText(метка,текст); setClass(метка,`tag-chip ${класс}`); }
}

// Кнопка под настройками экрана: начать эфир, переключить его на экран или
// применить изменения к уже идущему захвату. Подпись говорит, что именно будет.
// «Только я» не ждёт готовности: локальный канал поднимается вместе с эфиром,
// а запасная HLS-ссылка работает и без MediaMTX. Ждать надо туннель и свой сервер.
const ссылкаНеГотова=state=>state.config?.outputMode!=='local'&&!state.delivery?.ready;
function paintApply(state){
  // Старт — одна главная кнопка в панели над кадром. Здесь только «применить»:
  // она появляется, пока экран уже в показе и настройки источника поменялись.
  const экранВЭфире=state.running&&state.activeKind==='screen';
  setHidden($('#panelApply'),!экранВЭфире);
  setDisabled($('#applyCapture'),!ui.captureDirty||ui.startRequest||ui.stopping);
  const [вид,текст]=ui.captureDirty?['dirty','Изменения ещё не в показе']:['live','Экран в показе — изменения применятся по кнопке'];
  setClass($('#applyHint'),`apply-hint ${вид}`); setText($('#applyHintText'),текст);
}

// Нижняя карточка и первый запуск зависят от вкладки и от того, есть ли что вещать.
function paintStage(state){
  const первый=ui.source==='queue'&&!state.running&&!ui.localPreviewId&&!state.queue.length;
  setHidden($('#firstRun'),!первый); $('#monitor').classList.toggle('first',первый);
  // Панель плеера нужна, только когда есть что крутить: идёт видео или открыт
  // локальный просмотр. Без этого — ряд нулей и неактивных кнопок.
  const транспорт=ui.source==='queue'&&!первый&&((state.running&&state.activeKind==='queue')||Boolean(ui.localPreviewId&&!state.running));
  setHidden($('#playerUi'),!транспорт);
  $('#queuePanel').classList.toggle('first-empty',первый);
  setHidden($('#hintDeck'),!первый||ui.untrustedClosed);
  setHidden($('#screenDeck'),ui.source!=='screen');
  if(ui.source==='screen'){
    const режим=$('#captureMode').value;
    const окноВыбрано=Boolean($('#windowSource').value);
    setText($('#captureTitle'),режим==='window'?(окноВыбрано?`Окно «${captureLabel()}»`:'Окно не выбрано'):captureLabel());
    setText($('#captureSub'),режим==='window'?`${audioLabel()} · чужие окна поверх него в кадр не попадут`:audioLabel());
    setText($('#highlightSource').querySelector('span'),режим==='window'?'Подсветить окно':'Подсветить');
  }
}

function render(state) {
  // Любая отрисовка не из опроса (ответ на нажатие) сбрасывает сравнение:
  // следующий опрос обязан перерисовать, даже если совпал с прошлым опросом.
  ui.lastPollText='';
  ui.status=state; ui.progressAt=Date.now(); paintPairedList(); синхронТемы(state.config?.theme); const ready=state.tools.ffmpeg;
  if(ui.seekPending&&!state.playback?.busy&&Number(state.playback?.revision)>=ui.seekRevision)ui.seekPending=false;
  const streamReady=Boolean(state.stream?.ready), streamStalled=state.stream?.state==='stalled';
  // Связь с ядром пропала — старое «В эфире»/«Готово» было бы враньём.
  const нетСвязи=ui.pollFails>=2;
  const качаюИнструменты=Object.values(state.toolDownloads||{}).some(item=>item.state==='work');
  // Шапка молчит, пока всё в порядке: «Готово» и «Идёт показ» уже говорят кнопка,
  // рамка кадра и пилюля доставки. Здесь — только то, из-за чего показ не пойдёт.
  const проблемаШапки=нетСвязи?'Нет связи':state.disk?.low?`Мало места на диске · ${Math.max(0,Math.round(state.disk.freeMb/1024*10)/10)} ГБ`
    :!ready&&!качаюИнструменты?'Нужен FFmpeg':'';
  setHidden($('#statusPill'),!проблемаШапки); setClass($('#statusPill'),'status-pill error'); setClass($('#stateDot'),'state-dot error');
  setText($('#systemState'),проблемаШапки); setTitle($('#statusPill'),проблемаШапки); $('#statusPill').setAttribute('aria-label',проблемаШапки||'');
  const tunnelMode=state.config.outputMode==='tunnel', tunnelReady=tunnelMode&&state.tunnel?.ready;
  const tunnelBroken=tunnelMode&&state.tunnel?.serves===false;
  const remote=state.rtsp?.remote||{};
  let shownUrl='', linkError=false;
  if(state.config.outputMode==='remote'){
    shownUrl=remote.configured?remote.url:'';
    linkError=Boolean(remote.configured&&(remote.reachable===false||remote.channelRejected||(!remote.live&&state.running)));
  }
  else {
    shownUrl=tunnelReady?state.tunnel.url:tunnelMode?'':state.playbackUrl;
    linkError=streamStalled||state.tunnel?.state==='error'||tunnelBroken;
  }
  paintLinkChanged(state,tunnelMode&&tunnelReady?shownUrl:'');
  setText($('#playbackUrl'),shownUrl||(linkError?'Ссылка пока недоступна':'Подготовка ссылки…'));
  paintNetInfo(state); paintAdapters(state); paintTunnelSpeeds(state);
  document.documentElement.classList.toggle('on-air',Boolean(state.running));
  обновитьЭффекты();
  setDisabled($('#copyUrl'),!shownUrl);
  paintDelivery(state); paintParserWarn(state);
  const update=state.update||{};
  const качается=Object.values(state.toolDownloads||{}).find(item=>item.state==='work');
  setHidden($('#toolProgress'),!качается);
  if(качается){
    // Здесь стояла несуществующая функция «качества()»: при любой загрузке с
    // известным размером render падал, и весь интерфейс замирал до её конца.
    const мегабайты=качается.totalMb?` · ${качается.doneMb} из ${качается.totalMb} МБ`:'';
    setHtml($('#toolProgress'),`<i style="width:${качается.percent}%"></i><span>${escapeHtml(качается.label)} ${качается.percent}%${мегабайты}</span>`);
  }
  offerUpdate(update);
  setText($('#updateNote'),update.available?`Вышла ${update.version} — установлена ${state.appVersion}`
    :update.error?`Не удалось проверить: ${update.error}`
    :update.checked?`Установлена ${state.appVersion} — это последняя версия`:`Установлена ${state.appVersion}`);
  setHidden($('#updateButton'),!update.available);
  if(update.available)setText($('#updateButton'),update.installing?(update.ready?`Устанавливаю ${update.version}…`:`Скачиваю ${update.version} — ${Number(update.percent)||0}%`):`Обновить до ${update.version}`);
  setDisabled($('#updateButton'),Boolean(update.installing));
  const реж=state.performance?.encoderMode||'auto', гпу=state.performance?.gpuLabel||'';
  setText($('#encoderNote'),
    реж==='cpu'?'Процессор: нагрузка выше, видеокарта свободна для игры'
    :(гпу?`Сейчас: ${гпу}`:'Видеокарты не нашлось — считает процессор'));
  const слабый=state.performance&&state.performance.hardware===false;
  const profile=state.running?state.performance?.outputProfile:state.performance?.desiredProfile;
  const тяжело=слабый&&(profile?.quality==='1080p'||Number(profile?.fps)>30);
  const perf=state.performance||{}, q=perf.quality||{}, events=perf.events||[];
  // Метка на кадре — только когда что-то не так. Каждая строка ниже — измеренное
  // или настоящее состояние из /api/status; «всё хорошо» не пишем нигде:
  // об этом говорят красная рамка кадра и кнопка «Остановить показ».
  paintHealth(state,{streamReady,streamStalled,тяжело,perf,q,events,remote});
  paintCollections(state);
  // Журнал в сотню строк переписываем, только пока его окно открыто: иначе
  // это самая тяжёлая запись в DOM на каждом опросе, и её никто не видит.
  if($('#logDialog').open)paintLogs();
  syncConfigControls(state);
  const qualityInfo=window.vrcastQuality.status(state);
  setText($('#qualityLabel'),qualityInfo.label);
  setText($('#qualityStatus'),qualityInfo.caption);
  setText($('#qualityNotice'),qualityInfo.notice);
  setHidden($('#qualityNotice'),!qualityInfo.notice);
  setTitle($('#playerSettings'),[qualityInfo.caption,qualityInfo.notice].filter(Boolean).join('\n'));
  const monitor=$('#monitor');
  // Транспорт (перемотка, пауза, скорость) нужен только когда идёт живое
  // видео. На предпросмотре источника и при остановленном эфире управлять
  // нечем — панель тогда прячется, чтобы не всплывать пустыми кнопками.
  // Транспорт нужен и при живом видео, и при локальном предпросмотре трека.
  monitor.classList.toggle('live-video',Boolean(state.running&&state.activeKind==='queue'));
  monitor.classList.toggle('local-preview',Boolean(!state.running&&ui.localPreviewId));
  monitor.classList.toggle('tally-live',Boolean(state.running&&streamReady));
  monitor.classList.toggle('tally-cue',Boolean(state.running&&!streamReady));
  const list=$('#queueList');
  const подсказкаТрека=state.running?'Включить этот трек в эфире':'Посмотреть здесь, без эфира';
  const готовые=new Set(state.cache?.readyIds||[]), качаются=new Set(state.cache?.downloading||[]);
  // Выбранный ролик удалили — выбор снимается.
  if(ui.selectedId&&!state.queue.some(item=>item.id===ui.selectedId))ui.selectedId='';
  const фокус=фокусДорожек(state);
  подтянутьДорожки(state,фокус);
  const queueSignature=JSON.stringify([state.currentId,state.running,ui.localPreviewId,ui.selectedId,подсказкаТрека,[...качаются],[...готовые],ui.tracksVersion,фокус,state.queue.map(item=>[item.id,item.title,item.thumbnail,item.duration,item.unavailable,item.local])]);
  if(!ui.dragging&&queueSignature!==ui.queueSignature){ui.queueSignature=queueSignature;list.innerHTML=state.queue.length?state.queue.map((item,index)=>queueRowHtml(item,index,state,{готовые,качаются,подсказкаТрека,фокус})).join(''):queueEmptyHtml();}
  renderNowPlaying(state); renderProgress(); renderServers(state); renderLocalOutput(state); renderStorage(state); startPreview(state); paintMonitorPlaceholder(state);
  // Пуск и остановка — отдельная явная кнопка, и её название прямо говорит,
  // что именно начнётся или прекратится. Раньше кнопка пуска была спрятана
  // всегда, и запустить эфир экрана можно было только через «Показать экран
  // в эфире» в настройках источника — это находили не сразу.
  const экран=ui.source==='screen';
  // Эфир идёт с другой вкладки — кнопка переключает его сюда. Сервер меняет
  // источник внутри того же сеанса, плеер в мире не переподключается. Раньше
  // при идущем эфире кнопки пуска не было вовсе, и перейти с плейлиста на
  // захват (или обратно) можно было только через остановку эфира.
  const чужойЭфир=state.running&&state.activeKind!==(экран?'screen':'queue');
  setHidden($('#goLive'),state.running&&!чужойЭфир);
  $('#goLive').classList.toggle('switch',чужойЭфир);
  setText($('#goLiveLabel'),чужойЭфир?(экран?'Показать экран':'Показать видео'):!state.running&&ссылкаНеГотова(state)?'Готовлю ссылку…':'Показать в VRChat');
  // Пустая очередь — пускать нечего; кнопка честно неактивна, а не падает с ошибкой.
  setDisabled($('#goLive'),ui.savingDelivery||ui.savingAdapter||ui.savingProvider||ui.startRequest||ui.stopping||(!экран&&!state.queue.length)||(!state.running&&ссылкаНеГотова(state)));
  setTitle($('#goLive'),чужойЭфир?'Эфир не прервётся: зрители сразу увидят новый источник':ссылкаНеГотова(state)?(state.delivery?.error||'Ссылка ещё готовится — дождитесь готовности'):'');
  setHidden($('#stopLive'),!state.running);
  setText($('#stopLive').querySelector('span'),'Остановить показ');
  paintApply(state);
  // Режим ссылки во время эфира не меняем: зрители, вставившие адрес, остались бы без картинки.
  $$('#audienceMenu [data-output]').forEach(node=>setDisabled(node,state.running||ui.savingDelivery||ui.startRequest));
  setText($('#audienceCaption'),state.running?'Во время показа не меняется — сначала остановите показ':'Выбрать способ вручную');
  chooseOutput(state.config.outputMode||'local');
  paintCheck();
    schedulePlaybackClock(); paintStage(state); paintMonitorTags(state);
  // Эфир закончился, а открыта вкладка «Экран» — возвращаем живой кадр
  // источника. Раньше после остановки там оставалась пустая заглушка.
  if(ui.wasRunning&&!state.running&&ui.source==='screen')refreshCapturePreview(false).catch(()=>{});
  ui.wasRunning=state.running;
}

// Окно «Журнал»: записи берём из /api/logs (уровень «Важное» по умолчанию). Строка с
// кодом проблемы получает плашку «Что случилось / Что делать» из каталога диагностики.
const logUi={level:'important',sig:'',busy:false};
async function paintLogs(){
  if(!$('#logDialog').open||logUi.busy)return;
  logUi.busy=true;
  try{
    const lang=window.vrcastLang?.current==='en'?'en':'ru';
    const data=await (await fetch('/api/logs?level='+logUi.level+'&lang='+lang,{cache:'no-store'})).json();
    const sig=JSON.stringify(data.entries.map(e=>[e.time,e.event,e.count]))+lang;
    if(sig===logUi.sig)return;
    logUi.sig=sig;
    const box=$('#logs'), bottom=box.scrollTop+box.clientHeight>=box.scrollHeight-24;
    box.replaceChildren();
    if(!data.entries.length){box.textContent=logUi.level==='important'?'Ничего важного: проблем и предупреждений нет.':'Журнал пуст';return;}
    for(const e of data.entries){
      const row=document.createElement('div'); row.className='log-row '+e.level;
      row.textContent=e.time+'  '+e.component+'  '+e.message+(e.count>1?'  ×'+e.count:'')+(e.code?'  ['+e.code+']':'');
      box.appendChild(row);
      const p=e.code&&data.problems[e.code];
      if(p){
        const card=document.createElement('div'); card.className='log-help';
        const t=document.createElement('b'); t.textContent=p.title;
        const c=document.createElement('p'); c.textContent=p.cause;
        const f=document.createElement('p'); f.textContent=p.fix;
        card.append(t,c,f); box.appendChild(card);
      }
    }
    if(bottom)box.scrollTop=box.scrollHeight;
  }catch{}
  finally{logUi.busy=false;}
}

// Выбор на телефоне тоже обновляет меню. До ответа на сохранение у
// редактируемых полей приоритет перед пришедшим с сервера состоянием.
function syncConfigControls(state) {
  const c=state.config||{}, editing=Date.now()<ui.configEditUntil;
  syncQualityControls(c);
  for(const key of ['mediaVolume','captureVolume']){
    const field=$('#'+key);
    if(c[key]==null||field.dataset.editing)continue;
    const value=String(Math.round(c[key]*100));
    if(field.value!==value){field.value=value;paintVolume(field,$('#'+key+'Value'));}
  }
  syncSelects({localAppVolume:c.localAppVolume});
  const mute=$('#muteLocalApp');
  if(mute.checked!==Boolean(c.muteLocalApp)||ui.muteDevice!==c.muteDevice){
    mute.checked=Boolean(c.muteLocalApp);
    ui.muteDevice=c.muteDevice;
    if(ui.sourcesLoaded)paintMuteDevices();
  }
  if(editing)return;
  if(!ui.savingProvider)syncSelects({tunnelProviderSelect:c.tunnelProvider||'auto'});
  syncSelects({closeAction:c.closeToTray===false?'exit':'tray'});
  if(!$('#phoneAccess').disabled)syncSelects({phoneAccess:c.lanAccess?'on':'off'});
  setHidden($('#phoneCard'),!c.lanAccess);
}
function syncQualityControls(config) {
  const selected=qualitySaver.draft?{...config,...qualitySaver.draft}:config;
  const fields=window.vrcastQuality.settings(selected);
  syncSelects({...fields,encoderMode:selected.encoderMode||'auto'});
  paintPresets(presetOf(fields));
}
function syncSelects(значения) {
  for (const [id,value] of Object.entries(значения)) {
    if (value===undefined||value===null) continue;
    const select=document.getElementById(id);
    if (!select||select.value===String(value)||![...select.options].some(option=>option.value===String(value))) continue;
    select.value=String(value); paintSegments(select);
    if(id==='closeAction')paintCloseNote();
  }
}

function chooseSource(source) {
  ui.source=source;
  $$('.nav-item').forEach(button=>{const on=button.dataset.tab===source;button.classList.toggle('active',on);button.setAttribute('aria-selected',String(on));button.tabIndex=on?0:-1;});
  $('#queuePanel').hidden=source!=='queue'; $('#screenPanel').hidden=source!=='screen';
  if(source!=='screen'&&!ui.status?.running)$('#monitor').classList.remove('source-preview','window-paused');
  if (source==='screen'){refreshWindows().catch(()=>{});if(!ui.status?.running)refreshCapturePreview().catch(()=>{});}
  if(ui.status)render(ui.status);
}
// Кто откроет ссылку. Здесь только ручной выбор из «Дополнительно»; обычный путь —
// авто-выбор доставки на сервере, его состояние рисует paintDelivery.
function chooseOutput(output) {
  ui.output=output;
  for(const button of $$('#audienceMenu [data-output]')){const on=String(button.dataset.output===output);if(button.getAttribute('aria-checked')!==on)button.setAttribute('aria-checked',on);}
}
// auto=false — при загрузке настроек: сохранённый режим звука не трогаем.
// Раньше при каждом открытии программы с захватом окна звук молча менялся с
// «Всё, что слышно в Windows» на «звук окна», а подпись оставалась от прежнего.
function chooseCaptureMode(mode, auto=true) { for(const card of $$('[data-capture]'))card.setAttribute('aria-checked',String(card.dataset.capture===mode)); if(mode==='region'||mode==='desktop')$('#captureMore').open=true; $('#monitorFields').hidden=mode!=='monitor'; $('#windowFields').hidden=mode!=='window'&&$('#audioMode').value!=='process'; $('#regionFields').hidden=mode!=='region'; if(auto&&mode==='window'&&$('#audioMode').value==='system'){$('#audioMode').value='process';chooseAudioMode('process');} }
function chooseAudioMode(mode) {
  // Звук процесса привязан к выбранному окну — селектор окна нужен даже при захвате монитора/области.
  for(const card of $$('#audioCards [data-audio]'))card.setAttribute('aria-checked',String(card.dataset.audio===mode));
  if(['output','device','none'].includes(mode))$('#audioMore').open=true;
  $('#windowFields').hidden=$('#captureMode').value!=='window'&&mode!=='process';
  if(mode==='process')refreshWindows().catch(()=>{});
  $('#audioOutputFields').hidden=mode!=='output'; $('#audioDeviceFields').hidden=mode!=='device'; $('#localVolumeFields').hidden=mode!=='process';
  const text={process:'Звук выбранного окна и его дочерних процессов.',system:'Устройство вывода Windows по умолчанию.',output:'Колонки, наушники или HDMI-звук нужного монитора.',device:'Микрофон или виртуальный вход.',none:'Эфир без звука.'}; $('#audioHelp').textContent=text[mode]||'';
}
function captureLabel() { const mode=$('#captureMode').value; if(mode==='window')return $('#windowPickerButton').querySelector('b').textContent||'Окно'; if(mode==='monitor')return $('#monitorSource').selectedOptions[0]?.textContent||'Монитор'; if(mode==='region')return `Область ${$('#regionWidth').value}×${$('#regionHeight').value}`; return 'Все мониторы'; }
function audioLabel() { return $('#audioMode').selectedOptions[0]?.textContent||'Без звука'; }

// Список окон рисуем сами: в обычный выпадающий список картинку не положить, а
// без значка два десятка одинаковых заголовков глазом не разобрать.
function windowRowHtml(item, selected) {
  return `<button type="button" role="option" aria-selected="${item.handle===selected}" class="app-row${item.handle===selected?' on':''}" data-handle="${escapeHtml(item.handle)}" data-pid="${escapeHtml(item.id)}">`
    + (item.icon?`<img src="${escapeHtml(item.icon)}" alt="">`:'<i class="app-row-blank"></i>')
    + `<span><b>${escapeHtml(item.title)}</b><small>${escapeHtml(item.process)}${item.minimized?' · свёрнуто':''}</small></span></button>`;
}

function fillWindowPicker(items, value) {
  const выбран=items.find(item=>item.handle===String(value||''))||null;
  const кнопка=$('#windowPickerButton'), значок=кнопка.querySelector('img');
  кнопка.querySelector('b').textContent=выбран?выбран.title:'Выберите окно';
  значок.hidden=!выбран?.icon; if(выбран?.icon)значок.src=выбран.icon;
  $('#windowPickerList').innerHTML=items.length?items.map(item=>windowRowHtml(item,String(value||''))).join(''):'<p class="app-empty">Открытых окон не найдено</p>';
  $('#windowSource').value=выбран?выбран.handle:'';
}

function openWindowPicker(open) {
  $('#windowPickerList').hidden=!open;
  $('#windowPickerButton').setAttribute('aria-expanded',String(open));
}

$('#windowPickerButton').addEventListener('click',async()=>{
  const открыть=$('#windowPickerList').hidden;
  openWindowPicker(открыть);
  if(открыть)await refreshWindows().catch(()=>{});
});
$('#windowPickerList').addEventListener('click',event=>{
  const строка=event.target.closest('.app-row'); if(!строка)return;
  fillWindowPicker(ui.sources.windows,строка.dataset.handle);
  openWindowPicker(false);
  $('#windowSource').dispatchEvent(new Event('change'));
});
document.addEventListener('click',event=>{ if(!event.target.closest('#windowPicker'))openWindowPicker(false); });
// Стрелки по списку окон: у нативного списка это было бесплатно, свой список
// без этого хуже того, что заменил.
$('#windowPickerList').addEventListener('keydown',event=>{
  const шаг={ArrowDown:1,ArrowUp:-1}[event.key];
  if(шаг){
    event.preventDefault();
    const строки=[...$$('#windowPickerList .app-row')];
    if(!строки.length)return;
    const текущая=строки.indexOf(document.activeElement);
    строки[(текущая+шаг+строки.length)%строки.length].focus();
    return;
  }
  if(event.key==='Escape'){ openWindowPicker(false); $('#windowPickerButton').focus(); }
});

function fillSelect(select, items, value, placeholder, mapper) {
  select.innerHTML=`<option value="">${placeholder}</option>`+items.map(mapper).join(''); if(value&&[...select.options].some(option=>option.value===String(value)))select.value=String(value);
}
async function loadCaptureSources() {
  const revision=ui.sourcesRevision=(ui.sourcesRevision||0)+1;
  const sources=await api('/api/capture-sources');
  if(revision<ui.lastSourcesRevision)return;
  ui.lastSourcesRevision=revision;
  // Список окон обновляется и отдельно. Берём самый свежий успешный ответ.
  if(revision<ui.lastWindowsRevision)sources.windows=ui.sources.windows;
  else ui.lastWindowsRevision=revision;
  ui.sources=sources;
  // За время запроса пользователь мог выбрать другое окно или вернуть
  // монитор в «Авто» (пустая строка). Сохранённое нужно только при загрузке.
  const saved=ui.status?.config||{};
  const current=(selector,fallback)=>$(selector).value||(!ui.sourcesLoaded&&fallback)||'';
  fillSelect($('#monitorSource'),sources.monitors,current('#monitorSource',saved.captureMonitorId),'Автовыбор основного',item=>`<option value="${escapeHtml(item.id)}">${escapeHtml(item.name)} · ${item.width}×${item.height}</option>`);
  fillWindowPicker(sources.windows,current('#windowSource',saved.captureWindowHandle));
  fillSelect($('#audioOutput'),sources.audioOutputs,current('#audioOutput',saved.audioOutputId),'Выберите выход',item=>`<option value="${escapeHtml(item.id)}">${escapeHtml(item.name)}</option>`);
  fillSelect($('#audioDevice'),sources.audioDevices,current('#audioDevice',saved.captureAudioDevice),'Выберите вход',name=>`<option value="${escapeHtml(name)}">${escapeHtml(name)}</option>`);
  ui.sourcesLoaded=true;
  paintMuteDevices();
}

// «Не слышать у себя» уводит звук на выход, который никто не слушает. Своими
// наушниками (выход по умолчанию) он быть не может. Рекомендуем тот же, что
// выбрал бы помощник: Steam Streaming, VB-CABLE, Voicemeeter.
const БЕЗЗВУЧНЫЙ=/steam streaming|cable input|voicemeeter|vb-audio/i;
function muteTarget(){
  const выходы=ui.sources.audioOutputs||[], выбран=ui.status?.config?.muteDevice||'';
  const свой=выходы.find(item=>item.id===выбран&&!item.isDefault);
  return свой||выходы.find(item=>!item.isDefault&&БЕЗЗВУЧНЫЙ.test(item.name))||null;
}
function paintMuteDevices(){
  const выходы=ui.sources.audioOutputs||[], выбран=ui.status?.config?.muteDevice||'';
  const рекомендованный=выходы.find(item=>!item.isDefault&&БЕЗЗВУЧНЫЙ.test(item.name));
  fillSelect($('#muteDevice'),выходы.filter(item=>!item.isDefault),выбран,
    рекомендованный?`Авто — рекомендуется: ${escapeHtml(рекомендованный.name)}`:'Авто — подходящего выхода нет',
    item=>`<option value="${escapeHtml(item.id)}">${escapeHtml(item.name)}${БЕЗЗВУЧНЫЙ.test(item.name)?' — беззвучный':' — его может быть слышно'}</option>`);
  const цель=muteTarget(), загружено=ui.sourcesLoaded;
  // Некуда уводить — переключатель серый (если он не включён прямо сейчас),
  // и рядом прямой путь в настройки.
  setDisabled($('#muteLocalApp'),загружено&&!цель&&!$('#muteLocalApp').checked);
  setHidden($('#muteSetupNote'),!загружено||Boolean(цель));
  setText($('#muteDeviceNote'),цель?`Сейчас: ${цель.name}. Звук приложения уходит туда и в программу, а не в наушники`:'Подходящего выхода нет — установите VB-CABLE или выберите другой выход');
}
$('#openMuteSettings').addEventListener('click',()=>{ открытьНастройки('setApp'); $('#appAdvanced').open=true; $('#muteDevice').focus(); });
$('#refreshOutputs').addEventListener('click',()=>loadCaptureSources().then(()=>toast('Список выходов обновлён')).catch(error=>toast(error.message,true)));
$('#muteDevice').addEventListener('change',async()=>{try{const live=ui.status?.activeKind==='screen';render(await saveConfig({muteDevice:$('#muteDevice').value},live));paintMuteDevices();toast('Выход сохранён');}catch(error){toast(error.message,true);}});

async function refreshWindows() {
  const revision=ui.sourcesRevision=(ui.sourcesRevision||0)+1;
  const windows=await api('/api/windows');
  if(revision<ui.lastWindowsRevision)return;
  ui.lastWindowsRevision=revision;
  // Выбор читаем ПОСЛЕ ответа, а не до: запрос идёт через PowerShell 1–2 с, и
  // за это время загрузка источников успевала выставить сохранённое окно. Старое
  // (пустое) значение его затирало — при режиме «звук окна» выбранное окно
  // терялось на каждом запуске, и «Вещать экран» падало с «Выберите окно».
  const selected=$('#windowSource').value||(!ui.sourcesLoaded?ui.status?.config?.captureWindowHandle||'':'');
  ui.sources.windows=windows;
  fillWindowPicker(windows,selected);
}

// Черновик захвата нужен только для снимка и явного запуска экрана.
// Остальные настройки отправляют своё поле, даже если пульт изменил
// громкость или скорость после последнего опроса на ПК.
function configPayload() {
  // Пока списки окон и устройств не загрузились (PowerShell, пара секунд после
  // открытия), поля пустые. Раньше пустота уходила на сервер и затирала
  // сохранённое окно: «Начать эфир экрана» сразу после запуска падало с
  // «Выберите окно», а звук окна терял процесс. Пока списков нет — шлём сохранённое.
  const saved=ui.status?.config||{}, ждём=!ui.sourcesLoaded;
  const handle=$('#windowSource').value||(ждём?saved.captureWindowHandle||'':'');
  const selectedWindow=ui.sources.windows.find(item=>item.handle===handle);
  const processId=selectedWindow?selectedWindow.id:(ждём&&handle===saved.captureWindowHandle?saved.audioProcessId||'':'');
  const payload={
    captureMode:$('#captureMode').value, captureMonitorId:ждём?saved.captureMonitorId||'':$('#monitorSource').value,
    captureWindowHandle:handle, regionX:Number($('#regionX').value), regionY:Number($('#regionY').value),
    regionWidth:Number($('#regionWidth').value), regionHeight:Number($('#regionHeight').value),
    audioMode:$('#audioMode').value, audioOutputId:ждём?saved.audioOutputId||'':$('#audioOutput').value,
    audioProcessId:processId, captureAudioDevice:ждём?saved.captureAudioDevice||'':$('#audioDevice').value,
  };
  return Object.fromEntries(Object.entries(payload).filter(([key,value])=>value!==saved[key]));
}
async function saveConfig(patch, applyLive = false) {
  if(!Object.keys(patch).length)return ui.status;
  return api('/api/config',{method:'POST',body:JSON.stringify({...patch,applyLive})});
}

function selectedRect() {
  const mode=$('#captureMode').value;
  if(mode==='window')return ui.sources.windows.find(item=>item.handle===$('#windowSource').value)||null;
  if(mode==='monitor')return ui.sources.monitors.find(item=>item.id===$('#monitorSource').value)||ui.sources.monitors.find(item=>item.primary)||null;
  if(mode==='region')return{x:Number($('#regionX').value),y:Number($('#regionY').value),width:Number($('#regionWidth').value),height:Number($('#regionHeight').value)};
  if(mode==='desktop'&&ui.sources.monitors.length){const left=Math.min(...ui.sources.monitors.map(x=>x.x)),top=Math.min(...ui.sources.monitors.map(x=>x.y)),right=Math.max(...ui.sources.monitors.map(x=>x.x+x.width)),bottom=Math.max(...ui.sources.monitors.map(x=>x.y+x.height));return{x:left,y:top,width:right-left,height:bottom-top};} return null;
}
// force — явное нажатие «Обновить кадр»: один снимок даже при выключенном
// предпросмотре. Раньше кнопка при выключенном глазе молча ничего не делала.
async function refreshCapturePreview(save = true, force = false) {
  if (ui.source!=='screen'||ui.status?.running||(!previewAllowed()&&!force)) return;
  // Пока идёт прошлый запрос, новый не шлём, но и не теряем: сменили режим
  // посреди запроса — после него кадр запросится заново, уже для нового.
  if (ui.previewBusy) { if (save) ui.previewAgain=true; return; }
  ui.previewBusy=true; const номер=ui.captureRequest||0;
  try {
    if(save)await saveConfig(configPayload()); const result=await api('/api/capture-preview',{method:'POST'}); const monitor=$('#monitor');
    if(ui.source!=='screen'||ui.status?.running||номер!==(ui.captureRequest||0))return;
    monitor.classList.toggle('window-paused',Boolean(result.minimized||result.unavailable));
    if(result.minimized){monitor.classList.remove('source-preview');monitorPlaceholder('Окно свёрнуто','В эфире заглушка, звук продолжает идти','minus');}
    else if(result.unavailable){monitor.classList.remove('source-preview');monitorPlaceholder('Окно недоступно','Откройте приложение или обновите список','alert');}
    else{$('#capturePreview').src=`${result.url}&cache=${Date.now()}`;monitor.classList.add('source-preview');}
    ui.captureBadge=result.minimized?'Окно свёрнуто':result.unavailable?'Окно не найдено':'Показ не идёт';
    if(ui.status)paintMonitorTags(ui.status);
    scheduleCaptureFrames();
  } catch(error){
    if(номер===(ui.captureRequest||0)&&!$('#monitor').classList.contains('source-preview')){monitorPlaceholder('Нет предпросмотра',error.message||'Обновите список источников','alert');ui.captureBadge='Нет кадра';}
    throw error;
  } finally {
    ui.previewBusy=false;
    if(ui.previewAgain){ ui.previewAgain=false; refreshCapturePreview().catch(()=>{}); }
  }
}
function highlightSelected() { const rect=selectedRect(); if(!rect?.width||!rect?.height)return toast('Сначала выберите источник',true); window.location.href=`vrcast://highlight?x=${rect.x}&y=${rect.y}&width=${rect.width}&height=${rect.height}`; }

$$('.nav-item').forEach(button=>button.addEventListener('click',()=>chooseSource(button.dataset.tab)));
$('.tabs[role="tablist"]').addEventListener('keydown',event=>{
  if(event.altKey||event.ctrlKey||event.metaKey)return;
  const tabs=[...$$('.nav-item')], i=tabs.indexOf(event.target);
  if(i<0)return;
  const next={ArrowLeft:(i+tabs.length-1)%tabs.length,ArrowRight:(i+1)%tabs.length,Home:0,End:tabs.length-1}[event.key];
  if(next===undefined)return;
  event.preventDefault();
  if(next!==i){tabs[next].click(); tabs[next].focus();}
});
// Пока меняем адрес, старый маршрут больше нельзя использовать для старта.
async function saveDelivery(mode) {
  if(ui.savingDelivery || ui.startRequest || ui.status?.running)return;
  ui.savingDelivery=true;
  $('#goLive').disabled=true;
  $('#deliveryFix').disabled=true;
  for(const button of $$('#audienceMenu [data-output]'))button.disabled=true;
  if(mode)chooseOutput(mode);
  let state;
  try {
    if(mode){
      state=await api('/api/config',{method:'POST',body:JSON.stringify({outputMode:mode,deliveryAuto:false})});
    }else{
      await api('/api/delivery/auto',{method:'POST',body:JSON.stringify({auto:true})});
      state=await api('/api/status?logs=0');
      toast('Включаю ссылку для друзей');
    }
  }catch(error){ toast(error.message,true); }
  finally{
    ui.savingDelivery=false;
    if(state||ui.status)render(state||ui.status);
  }
}
$$('#audienceMenu [data-output]').forEach(button=>button.addEventListener('click',()=>{
  if(button.dataset.output==='remote'&&!(ui.status?.config?.servers||[]).length){ togglePopover('deliveryMenu',false); открытьНастройки('setNet'); открытьДобавление(true); return; }
  saveDelivery(button.dataset.output);
}));
$('#captureMode').addEventListener('change',event=>{
  chooseCaptureMode(event.target.value);
  // Новый режим — новый источник: «Окно недоступно» и старый кадр прошлого
  // источника здесь больше ни при чём. Ответ по старому режиму отбросится.
  ui.captureRequest=(ui.captureRequest||0)+1;
  if(!ui.status?.running){
    $('#monitor').classList.remove('window-paused','source-preview');
    if($('#capturePreview').hasAttribute('src'))$('#capturePreview').removeAttribute('src');
    if(ui.status)render(ui.status);
  }
  refreshCapturePreview().catch(error=>toast(error.message,true));
});
$('#audioMode').addEventListener('change',event=>chooseAudioMode(event.target.value));
$('#localAppVolume').addEventListener('change',async()=>{try{const live=ui.status?.activeKind==='screen';render(await saveConfig({localAppVolume:Number($('#localAppVolume').value)},live));toast(live?'Громкость изменена, в эфире прежняя':'Сохранено');}catch(error){toast(error.message,true);}});
$('#muteLocalApp').addEventListener('change',async()=>{try{const live=ui.status?.activeKind==='screen';render(await saveConfig({muteLocalApp:$('#muteLocalApp').checked},live));toast($('#muteLocalApp').checked?'У вас звук выключен, в эфире остался':'Звук приложения у вас возвращён');}catch(error){toast(error.message,true);}});
$('#monitorSource').addEventListener('change',()=>refreshCapturePreview().catch(error=>toast(error.message,true)));
$('#windowSource').addEventListener('change',()=>refreshCapturePreview().catch(error=>toast(error.message,true)));

$('#refreshSources').addEventListener('click',async()=>{try{await loadCaptureSources();toast('Список обновлён');}catch(error){toast(error.message,true);}});
$('#refreshPreview').addEventListener('click',()=>{
  if(ui.status?.running)return toast('Идёт эфир — картинка источника видна в самом эфире',true);
  refreshCapturePreview(true,true).catch(error=>toast(error.message,true));
});
// Координаты области, введённые руками, тоже должны сразу попадать в кадр.
for(const id of ['#regionX','#regionY','#regionWidth','#regionHeight'])$(id).addEventListener('change',()=>refreshCapturePreview().catch(error=>toast(error.message,true))); $('#highlightSource').addEventListener('click',highlightSelected);
$('#applyCapture').addEventListener('click',async()=>{
  if(ui.source!=='screen'||!ui.status?.running||ui.status.activeKind!=='screen'||!ui.captureDirty)return;
  if(await начатьЭфир())toast('Изменения применены в показе');
});
// Карточки режима и звука — это те же select, только нажимать удобнее.
for(const box of $$('#captureCards,#captureMoreCards'))box.addEventListener('click',event=>{const card=event.target.closest('[data-capture]');if(!card||card.dataset.capture===$('#captureMode').value)return;$('#captureMode').value=card.dataset.capture;$('#captureMode').dispatchEvent(new Event('change'));});
$('#audioCards').addEventListener('click',event=>{const card=event.target.closest('[data-audio]');if(!card||card.dataset.audio===$('#audioMode').value)return;$('#audioMode').value=card.dataset.audio;$('#audioMode').dispatchEvent(new Event('change'));});
// Что-то поменяли в источнике, пока экран в эфире, — честно говорим, что это ещё не в эфире.
for(const id of ['#captureMode','#monitorSource','#windowSource','#regionX','#regionY','#regionWidth','#regionHeight','#audioMode','#audioOutput','#audioDevice'])
  $(id).addEventListener('change',()=>{ ui.captureDirty=true; ui.captureRevision=(ui.captureRevision||0)+1; if(ui.status){ paintApply(ui.status); paintStage(ui.status); } });
$('#selectRegion').addEventListener('click',()=>{window.location.href='vrcast://select-region';}); $('#pickLocal').addEventListener('click',()=>{window.location.href='vrcast://pick-media';});
window.applySelectedRegion=region=>{$('#regionX').value=region.x;$('#regionY').value=region.y;$('#regionWidth').value=region.width;$('#regionHeight').value=region.height;refreshCapturePreview().catch(()=>{});toast(`Выбрано ${region.width}×${region.height}`);};
const ЭТО_СУБТИТРЫ=/\.(srt|ass|ssa|vtt)$/i;
window.addLocalFiles=async paths=>{
  const субтитры=paths.filter(item=>ЭТО_СУБТИТРЫ.test(item)), файлы=paths.filter(item=>!ЭТО_СУБТИТРЫ.test(item));
  const цель=ui.dropTargetId; ui.dropTargetId=''; $$('.queue-item.drop-target').forEach(node=>node.classList.remove('drop-target'));
  if(субтитры.length)await привязатьСубтитры(субтитры[0],цель);
  if(!файлы.length)return;
  try{const result=await api('/api/queue/local',{method:'POST',body:JSON.stringify({paths:файлы})});render(result.status);toast(`Добавлено: ${result.added.length}`);}catch(error){toast(error.message,true);}
};

// Окно выбора при добавлении. Возвращает нажатое действие (или null) и то,
// что выбрано внутри. Кнопки: [значение, подпись, класс].
function окноДобавления({title,sub='',cover='',body='',кнопки,начать}){
  const окно=$('#addDialog');
  setText($('#addDialogTitle'),title); setText($('#addDialogSub'),sub);
  $('#addCover').innerHTML=cover?`<img src="${escapeHtml(cover)}" alt="" onerror="this.remove()">`:icon('log');
  $('#addDialogBody').innerHTML=body;
  $('#addDialogActions').innerHTML=кнопки.map(([значение,подпись,класс=''])=>`<button class="btn ${класс}" type="button" data-add="${escapeHtml(значение)}">${escapeHtml(подпись)}</button>`).join('');
  начать?.(окно);
  return new Promise(resolve=>{
    const готово=значение=>{окно.removeEventListener('close',закрыли);$('#addDialogActions').onclick=null;if(окно.open)окно.close();resolve(значение);};
    const закрыли=()=>готово(null);
    окно.addEventListener('close',закрыли);
    $('#addDialogActions').onclick=event=>{const кнопка=event.target.closest('[data-add]');if(кнопка)готово(кнопка.dataset.add==='cancel'?null:кнопка.dataset.add);};
    окно.showModal();
    ($('#addDialogActions .primary')||$('#addDialogActions button')).focus();
  });
}

// Примерный размер серии на 24 минуты — чтобы выбор качества был понятен.
const РАЗМЕР_СЕРИИ={1080:'≈ 700 МБ',720:'≈ 350 МБ',480:'≈ 200 МБ',360:'≈ 130 МБ'};
async function выбратьСерии(info){
  const серии=info.episodes, много=серии.length>1;
  const номер=id=>серии.findIndex(e=>e.id===id);
  let scope=много&&!info.episode?'all':'one', quality=720;
  const озвучки=info.teams.map(t=>`<option value="${escapeHtml(t.id)}|${escapeHtml(t.translation)}"${t.id===info.team&&t.translation===info.translation?' selected':''}>${escapeHtml(t.name)}${t.kind?` · ${escapeHtml(t.kind.toLowerCase())}`:''}</option>`).join('');
  const body=(много?`<label class="field-label">Серия<select id="animeEpisode">${серии.map(e=>`<option value="${escapeHtml(e.id)}"${e.id===info.episode?' selected':''}>${escapeHtml(e.number)}${e.name?`. ${escapeHtml(e.name)}`:''}</option>`).join('')}</select></label>`
      +`<div class="field-label">Что добавить<div class="seg fill" id="animeScope" role="radiogroup" aria-label="Что добавить"></div></div>`:'')
    +(info.teams.length?`<label class="field-label">Озвучка<select id="animeTeam">${озвучки}</select><small class="field-hint">Если у какой-то серии этой озвучки нет — возьмётся похожая.</small></label>`:'')
    +`<div class="field-label">Качество<div class="seg fill" id="animeQuality" role="radiogroup" aria-label="Качество"></div><small class="field-hint" id="animeSize"></small></div>`;
  const сколько=()=>{if(!много)return 1;const i=Math.max(0,номер($('#animeEpisode').value));return scope==='all'?серии.length:scope==='from'?серии.length-i:1;};
  const рисовать=()=>{
    if(много){const i=Math.max(0,номер($('#animeEpisode').value));
      $('#animeScope').innerHTML=[['one','Эту серию'],['from',`С неё до конца · ${серии.length-i}`],['all',`Все · ${серии.length}`]].map(([v,t])=>`<button type="button" role="radio" data-value="${v}" aria-checked="${v===scope}">${t}</button>`).join('');}
    $('#animeQuality').innerHTML=[[1080,'Лучшее'],[720,'720p'],[480,'480p'],[360,'360p']].map(([v,t])=>`<button type="button" role="radio" data-value="${v}" aria-checked="${v===quality}">${t}</button>`).join('');
    setText($('#animeSize'),`${РАЗМЕР_СЕРИИ[quality]} за серию. Скачиваются только ближайшие серии, остальные играют прямо с сайта.`);
    const добавить=$('#addDialogActions [data-add="add"]'); if(добавить)setText(добавить,сколько()===1?'Добавить серию':`Добавить ${штук(сколько(),['серию','серии','серий'])}`);
  };
  const ответ=await окноДобавления({title:info.title,sub:`${info.site} · ${штук(серии.length,['серия','серии','серий'])}`,cover:info.cover,body,
    кнопки:[['cancel','Отмена'],['add','Добавить','primary']],
    начать:окно=>{
      рисовать();
      окно.querySelector('#animeEpisode')?.addEventListener('change',рисовать);
      окно.querySelector('#animeScope')?.addEventListener('click',e=>{const b=e.target.closest('[data-value]');if(b){scope=b.dataset.value;рисовать();}});
      окно.querySelector('#animeQuality').addEventListener('click',e=>{const b=e.target.closest('[data-value]');if(b){quality=Number(b.dataset.value);рисовать();}});
    }});
  if(ответ!=='add')return null;
  const [team,translation]=($('#animeTeam')?.value||'|').split('|');
  return {scope:много?scope:'one',episode:много?$('#animeEpisode').value:undefined,team,translation,quality};
}

async function добавитьСсылку(url){
  const info=await api('/api/queue/inspect',{method:'POST',body:JSON.stringify({url})});
  let запрос={url};
  if(info.kind==='anime'){const выбор=await выбратьСерии(info);if(!выбор)return null;запрос.anime=выбор;}
  let result=await api('/api/queue',{method:'POST',body:JSON.stringify(запрос)});
  // Много видео разом — спрашиваем, прежде чем забить очередь.
  if(result.ask){
    const {count,title,single}=result.ask;
    const ответ=await окноДобавления({title:`Добавить ${штук(count,['видео','видео','видео'])}?`,sub:title?`Плейлист «${title}»`:'Плейлист',
      body:`<p class="confirm-text">Все ролики встанут в очередь и начнут скачиваться по порядку — сначала ближайшие.</p>`,
      кнопки:[['cancel','Отмена'],...(single?[['single','Только это видео']]:[]),['all',`Добавить все ${count}`,'primary']]});
    if(!ответ)return null;
    result=await api('/api/queue',{method:'POST',body:JSON.stringify({url,confirm:ответ})});
  }
  return result;
}

async function добавитьПоАдресу(поле,кнопка){
  const url=поле.value.trim(); if(!url)return;
  const подпись=кнопка?.textContent; if(кнопка){кнопка.disabled=true;кнопка.textContent='…';}
  try{const result=await добавитьСсылку(url);if(result){поле.value='';render(result.status);toast(`Добавлено: ${result.added.length}`);}}
  catch(error){toast(error.message,true);}
  finally{if(кнопка){кнопка.disabled=false;кнопка.textContent=подпись;}}
}
$('#addForm').addEventListener('submit',event=>{event.preventDefault();добавитьПоАдресу($('#mediaUrl'),$('#addButton'));});
// Перетаскивание в очереди: схватил — строка едет за курсором, соседние
// плавно расступаются; отпустил — встаёт на место и порядок уходит на сервер.
// Пока тянем, список не перерисовывается из статуса, иначе строка «выпадет».
let тяга=null;
$('#queueList').addEventListener('pointerdown',event=>{
  if(event.button!==0||тяга)return;
  const row=event.target.closest('.queue-item');
  if(!row||event.target.closest('.remove-item,.track-card')||(ui.status?.queue?.length||0)<2)return;
  тяга={row,startY:event.clientY,y:event.clientY,started:false};
});
function тянуть(){
  const list=$('#queueList'), т=тяга;
  const сдвиг=т.y-т.startY+(list.scrollTop-т.scroll);
  // Высоты соседних строк различаются при открытой карточке дорожек.
  const шаг=Math.sign(сдвиг);
  т.to=т.from;
  for(let путь=Math.abs(сдвиг), i=т.from+шаг;шаг&&i>=0&&i<т.rows.length;i+=шаг){
    if(путь<т.sizes[i]/2)break;
    т.to=i; путь-=т.sizes[i];
  }
  т.row.style.transform=`translateY(${сдвиг}px)`;
  т.rows.forEach((r,i)=>{if(r===т.row)return;
    const место=т.from<i&&i<=т.to?-т.step:т.to<=i&&i<т.from?т.step:0;
    r.style.transform=место?`translateY(${место}px)`:'';});
}
addEventListener('pointermove',event=>{
  if(!тяга)return;
  тяга.y=event.clientY;
  if(!тяга.started){
    if(Math.abs(тяга.y-тяга.startY)<6)return;
    const list=$('#queueList');
    тяга.started=true; ui.dragging=true; list.classList.add('sorting');
    тяга.rows=[...list.querySelectorAll('.queue-item')]; тяга.from=тяга.to=тяга.rows.indexOf(тяга.row);
    if(тяга.from<0){тяга=null;ui.dragging=false;list.classList.remove('sorting');return;}
    const gap=parseFloat(getComputedStyle(list).rowGap)||0;
    тяга.sizes=тяга.rows.map(row=>row.offsetHeight+gap);
    тяга.step=тяга.sizes[тяга.from]; тяга.scroll=list.scrollTop;
    тяга.row.classList.add('dragging');
    // У краёв списка прокручиваем сами — иначе длинную очередь не протащить.
    тяга.timer=setInterval(()=>{if(!тяга?.started)return;const край=list.getBoundingClientRect();
      const d=тяга.y<край.top+40?-10:тяга.y>край.bottom-40?10:0;if(d){list.scrollTop+=d;тянуть();}},16);
  }
  тянуть();
});
// Колесо мыши во время перетаскивания: список едет, а курсор стоит — строку
// пересчитываем на каждую прокрутку, иначе она стояла и потом прыгала.
$('#queueList').addEventListener('scroll',()=>{if(тяга?.started)тянуть();},{passive:true});
async function отпустить(){
  const т=тяга; тяга=null;
  if(!т?.started)return;
  clearInterval(т.timer);
  ui.тянули=true; setTimeout(()=>{ui.тянули=false;},0);
  const list=$('#queueList');
  // Сразу ставим строку на новое место в DOM, чтобы не мигнуло до ответа сервера.
  for(const r of т.rows)r.style.transform='';
  list.classList.remove('sorting'); т.row.classList.remove('dragging');
  if(т.to!==т.from){const опора=т.rows[т.to];list.insertBefore(т.row,т.to>т.from?опора.nextSibling:опора);}
  try{ if(т.to!==т.from){ui.queueSignature=null;render(await api('/api/queue/move',{method:'POST',body:JSON.stringify({id:т.row.dataset.id,to:т.to})}));} }
  catch(error){toast(error.message,true);}
  finally{ui.dragging=false;ui.queueSignature=null;if(ui.status)render(ui.status);}
}
addEventListener('pointerup',отпустить);
addEventListener('pointercancel',отпустить);
$('#queueList').addEventListener('click',async event=>{
  if(ui.тянули){event.preventDefault();return;}
  if(event.target.closest('[data-pick-local]')){ window.location.href='vrcast://pick-media'; return; }
  const row=event.target.closest('.queue-item'); if(!row)return;
  const id=row.dataset.id;
  const включить=event.target.closest('[data-trk-on]');
  if(включить){const info=ui.tracks.get(id),файл=info?.external?.[Number(включить.dataset.trkOn.slice(4))];if(файл)отправитьДорожки(id,{subtitle:{kind:'external',path:файл.path}},'Субтитры включены');return;}
  const размер=event.target.closest('[data-substyle]');
  if(размер){отправитьДорожки(id,{subStyle:размер.dataset.substyle},'Размер субтитров изменён');return;}
  if(event.target.closest('.track-card'))return;
  try{
    if(event.target.closest('.remove-item')){ if(id===ui.localPreviewId)очиститьЛокальныйПредпросмотр(); ui.localNote=null; render(await api(`/api/queue/${encodeURIComponent(id)}`,{method:'DELETE'})); return; }
    // Эфир идёт — переключаемся на этот трек прямо в эфире.
    if(ui.status?.running){ await playback('jump',{id}); return; }
    // Эфира нет — ролик становится выбранным (подсвечен, эфир начнётся с него)
    // и открывается в предпросмотре, ничего не вещая.
    ui.selectedId=id;
    показатьЛокальныйПредпросмотр(id);
    if(ui.status)render(ui.status);
  }catch(error){toast(error.message,true);}
});
// Enter/пробел выбирают трек сами: выбор — настоящая кнопка .queue-pick рядом
// с кнопкой удаления, а не строка-«кнопка» с вложенной кнопкой внутри.
$('#exportQueue').addEventListener('click',async()=>{
  try{
    const response=await fetch('/api/queue/export'); if(!response.ok)throw new Error('Не удалось сохранить очередь');
    const link=document.createElement('a'); link.href=URL.createObjectURL(await response.blob()); link.download=`vrcast-queue-${new Date().toISOString().slice(0,10)}.json`;
    document.body.append(link); link.click(); link.remove(); setTimeout(()=>URL.revokeObjectURL(link.href),1000);
    toast('Очередь сохранена в файл');
  }catch(error){toast(error.message,true);}
});
$('#importQueue').addEventListener('click',()=>$('#importQueueFile').click());
$('#importQueueFile').addEventListener('change',async event=>{
  const file=event.target.files?.[0]; event.target.value=''; if(!file)return;
  try{
    const reply=await api('/api/queue/import',{method:'POST',body:await file.text()});
    render(reply.status); toast(`Добавлено: ${штук(reply.added,['ролик','ролика','роликов'])}`);
  }catch(error){toast(error.message,true);}
});
// Форма добавления: два ясных случая вместо одной анкеты на всё.
// «Уже настроен» — вставили адрес и ключ, который выдал сервер при установке.
// «Настроить с нуля» — пароль root, и программа сама всё поставит.
let режимДобавления='attach';

function выбратьРежим(режим){
  режимДобавления=режим;
  for(const кнопка of $$('#addMode button'))кнопка.setAttribute('aria-checked',String(кнопка.dataset.mode===режим));
  $('#attachFields').hidden=режим!=='attach';
  $('#deployFields').hidden=режим!=='deploy';
  $('#addServerSubmit').textContent=режим==='attach'?'Подключить':'Настроить сервер';
  показатьОшибку($('#addServerError'),'');
}

function открытьДобавление(открыть){
  const форма=$('#addServerForm');
  форма.hidden=!открыть;
  $('#addServerToggle').setAttribute('aria-expanded',String(открыть));
  $('#addServerToggle').hidden=открыть;
  if(открыть){ выбратьРежим('attach'); $('#serverHost').focus(); }
  else { показатьОшибку($('#addServerError'),''); $('#deployProgress').hidden=true; }
}

$('#addServerToggle').addEventListener('click',()=>открытьДобавление(true));
$('#addServerCancel').addEventListener('click',()=>открытьДобавление(false));
$('#addMode').addEventListener('click',event=>{
  const кнопка=event.target.closest('button[data-mode]');
  if(кнопка)выбратьРежим(кнопка.dataset.mode);
});

$('#addServerForm').addEventListener('submit',async event=>{
  event.preventDefault();
  const кнопка=$('#addServerSubmit');
  const адрес=$('#serverHost').value.trim();
  const имя=$('#serverName').value.trim();
  if(!адрес)return показатьОшибку($('#addServerError'),'Укажите адрес сервера.');
  показатьОшибку($('#addServerError'),'');
  кнопка.disabled=true;
  try{
    if(режимДобавления==='attach'){
      const ключ=$('#serverKey').value.trim();
      if(!ключ)throw new Error('Нужен ключ публикации. Его показывает приложение хозяина сервера в настройках этого сервера.');
      кнопка.textContent='Проверяю…';
      const результат=await api('/api/servers/attach',{method:'POST',body:JSON.stringify({host:адрес,name:имя,key:ключ})});
      render(результат.status); открытьДобавление(false);
      $('#serverHost').value=''; $('#serverName').value=''; $('#serverKey').value='';
      toast(`Сервер подключён: ${результат.server.name}`);
    } else {
      const пароль=$('#serverPassword').value;
      if(!пароль)throw new Error('Нужен пароль root — им программа поставит себя на машину.');
      кнопка.textContent='Настраиваю…';
      ui.deploying=true; $('#deployProgress').hidden=false;
      $('#deployProgress').textContent='Подключаюсь по SSH · обычно одна-две минуты';
      const результат=await api('/api/servers',{method:'POST',body:JSON.stringify({host:адрес,password:пароль,name:имя})});
      render(результат.status); открытьДобавление(false);
      $('#serverHost').value=''; $('#serverName').value=''; $('#serverPassword').value='';
      toast(`Сервер готов: ${результат.server.name}`);
    }
  }catch(error){ показатьОшибку($('#addServerError'),error.message); }
  finally{ ui.deploying=false; $('#deployProgress').hidden=true; кнопка.disabled=false;
    кнопка.textContent=режимДобавления==='attach'?'Подключить':'Настроить сервер'; }
});
// В WebView2 navigator.clipboard отказывает, когда окно не в фокусе, поэтому
// нужен запасной путь через скрытое поле — иначе кнопка молча ничего не делает.
async function copyText(value){
  try{ await navigator.clipboard.writeText(value); return true; }catch{}
  const field=document.createElement('textarea');
  field.value=value; field.setAttribute('readonly','');
  field.style.cssText='position:fixed;top:0;left:-9999px;opacity:0';
  document.body.appendChild(field); field.select(); field.setSelectionRange(0,value.length);
  let ok=false;
  try{ ok=document.execCommand('copy'); }catch{}
  field.remove();
  return ok;
}
// Адрес туннеля сменился (у быстрой ссылки новый процесс = новый адрес): друзьям
// нужна новая ссылка. Плашка висит, пока её не скопируют или не закроют.
function paintLinkChanged(state,url){
  const d=state.delivery?.tunnel, changedAt=Number(d?.changedAt)||0;
  const плашка=$('#linkChanged');
  if(!плашка.dataset.bound){
    плашка.dataset.bound='1';
    $('#linkChangedCopy').addEventListener('click',async()=>{const значение=$('#playbackUrl').textContent;if(!/^https?:\/\//.test(значение))return toast('Ссылка ещё создаётся',true);const ok=await copyText(значение);toast(ok?'Ссылка скопирована':'Не удалось скопировать',!ok);if(ok){положить('linkChangedSeen',плашка.dataset.at);плашка.hidden=true;}});
    $('#linkChangedClose').addEventListener('click',()=>{положить('linkChangedSeen',плашка.dataset.at);плашка.hidden=true;});
  }
  плашка.dataset.at=String(changedAt);
  setText($('#linkChangedWhy'),d?.friendsReason||'');
  setHidden(плашка,!(changedAt&&url&&changedAt>Number(взять('linkChangedSeen')||0)));
}
$('#copyUrl').addEventListener('click',async()=>{const value=$('#playbackUrl').textContent;if(!/^(https?|rtspt?):\/\//.test(value))return toast('Ссылка ещё создаётся',true);const ok=await copyText(value);toast(ok?'Ссылка скопирована':'Не удалось скопировать',!ok);});

async function playback(action,extra={}){try{render(await api('/api/playback',{method:'POST',body:JSON.stringify({action,...extra})}));return true;}catch(error){toast(error.message,true);return false;}}
$('#togglePause').addEventListener('click',()=>{
  if(!ui.status?.running){ переключитьЛокальнуюПаузу(); return; }
  return ui.status?.playback?.paused?playback('resume'):playback('pause',{position:ui.seekPending?ui.seekDraft:progressPosition(ui.status)});
});
$('#previousTrack').addEventListener('click',()=>playback('previous')); $('#nextTrack').addEventListener('click',()=>playback('next'));
$('#cacheRoot').addEventListener('change',async()=>{
  try{ render(await saveConfig({cacheRoot:$('#cacheRoot').value}));
    toast('Кеш переехал, треки перекачаются на новое место'); }
  catch(error){ toast(error.message,true); }
});
$('#previewToggle').addEventListener('click',()=>{
  ui.previewOn=!ui.previewOn;
  положить('previewOn',ui.previewOn?'1':'0');
  paintPreviewToggle();
  // Явное выключение закрывает и локальный трек целиком, а не только паузой.
  if (!ui.previewOn) { stopPreview(); if (ui.localPreviewId) очиститьЛокальныйПредпросмотр(); }
  else ui.localNote=null;
  if (ui.status) render(ui.status);
  if (ui.previewOn && ui.source==='screen' && !ui.status?.running) refreshCapturePreview(false).catch(()=>{});
  toast(ui.previewOn?'Предпросмотр включён':'Предпросмотр выключен — процессор свободнее');
});
// Свёрнутое окно программы не должно ничего декодировать, анимировать и
// часто опрашивать сервер. WebView2 при сворачивании не всегда скрывает
// страницу для браузера, поэтому оболочка шлёт свои vrcast-hidden/-shown.
// Окно свернули или ушли в другое окно — предпросмотр на паузу. Вернулись —
// всё поднимается одним путём: и эфир, и кадры захвата экрана, и локальный
// трек (если он играл). Раньше при возврате фокуса возвращалась только
// перерисовка, и кадр оставался пустым.
function приостановитьПредпросмотр(){
  const видео=$('#streamPreview');
  ui.локальныйИграл=Boolean(ui.localPreviewId&&!видео.paused);
  stopPreview();
  if(ui.status)paintMonitorPlaceholder(ui.status);
}
function возобновитьПредпросмотр(){
  if(!previewAllowed()||!ui.status)return;
  render(ui.status);
  if(ui.source==='screen'&&!ui.status.running)refreshCapturePreview(false).catch(()=>{});
  if(ui.localPreviewId&&ui.локальныйИграл)$('#streamPreview').play().catch(()=>{});
  scheduleCaptureFrames();
}
function setWindowHidden(hidden) {
  if (ui.windowHidden===hidden) return;
  ui.windowHidden=hidden;
  обновитьЭффекты();
  document.documentElement.classList.toggle('window-hidden',hidden);
  if (hidden) приостановитьПредпросмотр(); else возобновитьПредпросмотр();
  scheduleCaptureFrames();
  // Вернулись — сразу свежее состояние, а не через пять секунд.
  schedulePoll(hidden?undefined:0);
}
document.addEventListener('visibilitychange',()=>setWindowHidden(document.hidden));
function setWindowBlurred(blurred){
  if(ui.windowBlurred===blurred)return;
  ui.windowBlurred=blurred;
  обновитьЭффекты();
  if(blurred)приостановитьПредпросмотр(); else возобновитьПредпросмотр();
  scheduleCaptureFrames();
}
document.addEventListener('vrcast-blur',()=>setWindowBlurred(true));
document.addEventListener('vrcast-focus',()=>setWindowBlurred(false));
document.addEventListener('vrcast-hidden',()=>setWindowHidden(true));
document.addEventListener('vrcast-shown',()=>setWindowHidden(document.hidden));
$('#clearCache').addEventListener('click',async()=>{
  const мб=Number(ui.status?.cache?.sizeMb)||0;
  if(!await подтвердить(`Удалить скачанное — ${мб>=1024?`${(мб/1024).toFixed(1)} ГБ`:`${мб} МБ`}?`,'Удалить','Видео скачаются заново, когда понадобятся. Играющий трек не тронем.'))return;
  try{ render(await api('/api/cache/clear',{method:'POST'})); toast('Скачанное удалено — играющий трек не тронут'); }
  catch(error){ toast(error.message,true); }
});
const локальноеВидео=()=>Boolean(ui.localPreviewId&&!ui.status?.running);
for(const событие of ['timeupdate','loadedmetadata','seeked'])$('#streamPreview').addEventListener(событие,()=>{ if(локальноеВидео())renderProgress(); });
$('#seekBar').addEventListener('input',event=>{ui.seeking=true;event.target._step=undefined;const percent=Number(event.target.value)/10;event.target.style.setProperty('--seek',`${percent}%`);const total=локальноеВидео()?(Number($('#streamPreview').duration)||0):Number(ui.status?.progress?.duration)||0;ui.seekDraft=total*percent/100;setText($('#elapsedTime'),formatTime(ui.seekDraft));});
$('#seekBar').addEventListener('change',async event=>{
  if(локальноеВидео()){ const video=$('#streamPreview'); if(Number.isFinite(video.duration))video.currentTime=video.duration*Number(event.target.value)/1000; ui.seeking=false; renderProgress(); return; }
  const total=Number(ui.status?.progress?.duration)||0;ui.seekDraft=total*Number(event.target.value)/1000;ui.seeking=false;ui.seekPending=true;ui.seekRevision=Number(ui.status?.playback?.revision||0)+1;if(!await playback('seek',{position:ui.seekDraft})){ui.seekPending=false;renderProgress();}});
// Битрейт отправляем отдельно и сразу в действующий эфир. Раньше любое другое
// сохранение могло успеть отправить его без applyLive и кодер не менял режим.
const qualitySaver=window.vrcastQuality.createSaver(
  patch=>api('/api/config',{method:'POST',body:JSON.stringify(patch)}),
  (state,patch,last)=>{
    render(state);
    // В открытом меню результат уже виден над пресетами. Тост закрывал
    // нижние подсказки на небольших экранах.
    if(!last||!$('#playerMenu').hidden)return;
    const format='quality' in patch||'fps' in patch||'encoderMode' in patch;
    if(format&&state.performance?.pendingProfile)toast('Новый формат применится при следующем запуске эфира.');
    else if('videoBitrate' in patch&&state.performance?.bitrateLimited)toast('Битрейт снижен из-за скорости канала.');
    else toast('Сохранено');
  },
  error=>{ if(ui.status)syncQualityControls(ui.status.config); toast(error.message,true); }
);
function chooseQuality(patch){
  qualitySaver.edit(patch);
  syncQualityControls(ui.status?.config||{});
}
for(const id of ['quality','fps','videoBitrate','encoderMode']){
  document.getElementById(id).addEventListener('change',event=>chooseQuality({[id]:event.target.value}));
}
$('#tunnelProviderSelect').addEventListener('change',async event=>{
  const select=event.currentTarget;
  ui.savingProvider=true;
  select.disabled=true;
  $('#goLive').disabled=true;
  let state;
  try{
    state=await api('/api/config',{method:'POST',body:JSON.stringify({tunnelProvider:select.value})});
    toast(state.config.outputMode==='tunnel'?'Быстрая ссылка переподключается':'Сохранено');
  }catch(error){toast(error.message,true);}
  finally{
    ui.savingProvider=false;
    select.disabled=false;
    const current=state||ui.status;
    if(current){
      select.value=current.config.tunnelProvider||'auto';
      render(current);
    }
  }
});
// Скорость и повтор — выпадающий список над кнопкой: видно все варианты сразу
// и выбирается нужный, а не перебирается по кругу.
function открытьВыбор(кнопка,варианты,текущее,выбрать){
  закрытьВыбор();
  const меню=document.createElement('div');
  меню.className='menu pick-menu'; меню.setAttribute('role','menu');
  меню.innerHTML=варианты.map(([значение,подпись,значок])=>`<button type="button" role="menuitemradio" aria-checked="${String(значение)===String(текущее)}" data-value="${escapeHtml(String(значение))}">${значок?icon(значок):''}<span>${escapeHtml(подпись)}</span>${icon('check')}</button>`).join('');
  document.body.append(меню);
  const место=кнопка.getBoundingClientRect(), размер=меню.getBoundingClientRect();
  меню.style.left=`${Math.max(8,Math.min(innerWidth-размер.width-8,место.left+место.width/2-размер.width/2))}px`;
  меню.style.top=`${Math.max(8,место.top-размер.height-8)}px`;
  кнопка.setAttribute('aria-expanded','true');
  меню.addEventListener('click',event=>{const пункт=event.target.closest('button[data-value]');if(!пункт)return;закрытьВыбор();выбрать(пункт.dataset.value);});
  ui.выбор={меню,кнопка};
  (меню.querySelector('[aria-checked="true"]')||меню.querySelector('button')).focus();
}
function закрытьВыбор(){if(!ui.выбор)return;ui.выбор.меню.remove();ui.выбор.кнопка.setAttribute('aria-expanded','false');ui.выбор=null;}
document.addEventListener('pointerdown',event=>{if(ui.выбор&&!event.composedPath().some(el=>el===ui.выбор.меню||el===ui.выбор.кнопка))закрытьВыбор();},true);
document.addEventListener('keydown',event=>{if(event.key==='Escape'&&ui.выбор){const кнопка=ui.выбор.кнопка;закрытьВыбор();кнопка.focus();}});
addEventListener('resize',закрытьВыбор);
$('#speedSelect').addEventListener('click',()=>{if(ui.выбор?.кнопка===$('#speedSelect'))return закрытьВыбор();
  открытьВыбор($('#speedSelect'),SPEED_STEPS.map(value=>[value,value===1?'1× — обычная':`${String(value).replace('.',',')}×`]),$('#speedSelect').dataset.value,async value=>{
    const next=Number(value);paintSpeed(next);ui.speedPendingUntil=Date.now()+1500;const ok=await playback('speed',{speed:next});ui.speedPendingUntil=0;paintSpeed(ok?next:(ui.status?.playback?.speed||1));});});
$('#loopSelect').addEventListener('click',()=>{if(ui.выбор?.кнопка===$('#loopSelect'))return закрытьВыбор();
  открытьВыбор($('#loopSelect'),LOOP_STEPS.map(([value,значок,подпись])=>[value,подпись,value==='once'?'repeat-off':значок]),$('#loopSelect').dataset.value||'once',async next=>{
    paintLoop(next);ui.loopPendingUntil=Date.now()+1500;const ok=await playback('loop',{mode:next});ui.loopPendingUntil=0;paintLoop(ok?next:(ui.status?.playback?.loopMode||'once'));});});
// Tab переходит между группами. При ручном качестве может не быть
// выбранного пресета, тогда в группу попадаем через первый вариант.
function paintRadios(group, matches) {
  const buttons = [...group.children];
  const selected = buttons.find(matches);
  const entry = selected || buttons[0];
  for (const button of buttons) {
    const checked = String(button === selected);
    if (button.getAttribute('aria-checked') !== checked) button.setAttribute('aria-checked', checked);
    const index = button === entry ? 0 : -1;
    if (button.tabIndex !== index) button.tabIndex = index;
  }
}

// Сегменты: один клик — одно изменение, без второго выпадающего списка
// поверх первого. Значение продолжает жить в скрытом select, поэтому весь
// остальной код (сохранение настроек, восстановление при запуске) не менялся.
function paintSegments(select) {
  const box=document.querySelector(`.seg[data-for="${select.id}"]`);
  if(!box)return;
  paintRadios(box,button=>button.dataset.value===select.value);
  // Пояснение выбранного варианта — одной строкой под рядом, а не у каждого.
  if(select.id==='videoBitrate')setText($('#bitrateHint'),select.selectedOptions[0]?.dataset.hint||'В туннеле это верхний предел. Битрейт меняется во время показа.');
}

function buildSegments() {
  for(const box of $$('.seg[data-for]')){
    const select=document.getElementById(box.dataset.for);
    if(!select)continue;
    box.innerHTML=[...select.options].map(option=>
      `<button type="button" role="radio" aria-checked="false" data-value="${escapeHtml(option.value)}"${option.dataset.hint?` title="${escapeHtml(option.dataset.hint)}"`:''}>${escapeHtml(option.dataset.short||option.textContent)}</button>`).join('');
    box.addEventListener('click',event=>{
      const button=event.target.closest('button[data-value]');
      if(!button||button.dataset.value===select.value)return;
      select.value=button.dataset.value;
      paintSegments(select);
      select.dispatchEvent(new Event('change'));
    });
    paintSegments(select);
  }
}

function paintVolume(input, output) { const value=Number(input.value); output.value=`${value}%`; input.style.setProperty('--volume',`${value/input.max*100}%`); }
// В эфире громкость меняется прямо во время перетаскивания, а не когда
// отпустили ползунок. Шлём не чаще раза в 150 мс и только саму громкость.
function живаяГромкость(отправить){
  let таймер=null, последнее=0;
  const изменить=value=>{ clearTimeout(таймер); const ждать=Math.max(0,150-(Date.now()-последнее));
    таймер=setTimeout(()=>{ последнее=Date.now(); отправить(value).catch(()=>{}); },ждать); };
  изменить.cancel=()=>clearTimeout(таймер);
  return изменить;
}
const громкостьРолика=живаяГромкость(value=>api('/api/playback',{method:'POST',body:JSON.stringify({action:'volume',volume:value})}));
const громкостьЗахвата=живаяГромкость(value=>api('/api/config',{method:'POST',body:JSON.stringify({captureVolume:value,applyLive:true})}));
for(const [key,kind,liveVolume] of [['mediaVolume','queue',громкостьРолика],['captureVolume','screen',громкостьЗахвата]]){
  const field=$('#'+key);
  field.addEventListener('input',()=>{
    field.dataset.editing='1';
    paintVolume(field,$('#'+key+'Value'));
    if(ui.status?.activeKind===kind&&!ui.status?.playback?.paused)liveVolume(Number(field.value)/100);
  });
  field.addEventListener('change',async()=>{
    liveVolume.cancel();
    delete field.dataset.editing;
    const live=ui.status?.activeKind===kind, value=Number(field.value)/100;
    if(live&&kind==='queue')return playback('volume',{volume:value});
    try{
      render(await saveConfig({[key]:value},live));
      if(kind==='screen')toast(live?'Громкость эфира изменена':'Громкость сохранена');
    }catch(error){toast(error.message,true);if(ui.status)syncConfigControls(ui.status);}
  });
}

async function начатьЭфир(){
  if(ui.savingDelivery||ui.savingAdapter||ui.savingProvider||ui.startRequest||ui.stopping)return false;
  if(ui.status&&!ui.status.running&&ссылкаНеГотова(ui.status)){toast(ui.status?.delivery?.error||'Ссылка ещё готовится. Кнопка включится, когда она будет готова.',true);return false;}
  const source=ui.source, выбран=ui.selectedId||ui.localPreviewId, revision=ui.captureRevision;
  const request=ui.startRequest={cancelled:false};
  $('#goLive').disabled=true;$('#applyCapture').disabled=true;
  let state;
  try{
    if(!await qualitySaver.flush()||request.cancelled)return false;
    if(source==='screen')await saveConfig(configPayload());
    // Пока сохраняли параметры, могли выбрать другое видео или открыть экран.
    // Запускать новый источник без явного нажатия нельзя.
    if(request.cancelled)return false;
    if(source!==ui.source||(source==='queue'?выбран!==(ui.selectedId||ui.localPreviewId):revision!==ui.captureRevision)){
      toast('Источник изменился. Подтвердите показ ещё раз.');
      return false;
    }
    const body=source==='queue'&&выбран?JSON.stringify({id:выбран}):undefined;
    const result=await api(`/api/start/${source}`,{method:'POST',body});
    if(request.cancelled)return false;
    state=result;
    $('#monitor').classList.remove('source-preview','window-paused');
    if(ui.localPreviewId)очиститьЛокальныйПредпросмотр();
    ui.selectedId='';ui.localNote=null;
    if(source==='screen'&&revision===ui.captureRevision)ui.captureDirty=false;
    return true;
  }catch(error){toast(error.message,true);return false;}
  finally{ui.startRequest=null;if(state||ui.status)render(state||ui.status);}
}
// «Показать в VRChat»: запустить показ, скопировать ссылку и сразу проверить, что она открывается.
async function показатьВVRChat(){
  const запускали=Boolean(ui.status?.running);
  if(!await начатьЭфир())return;
  const запуск=ui.checkRun=(ui.checkRun||0)+1;
  ui.check={state:'wait',text:'Готовлю ссылку…'}; paintCheck();
  const адрес=()=>{const value=$('#playbackUrl').textContent;return /^(https?|rtspt?):\/\//.test(value)?value:'';};
  let попытка=false;
  for(let i=0;i<60&&запуск===ui.checkRun;i++){
    if(!попытка&&адрес()){
      попытка=true;
      const скопирована=await copyText(адрес());
      if(запуск!==ui.checkRun)return;
      toast(скопирована?(запускали?'Идёт показ — ссылка скопирована':'Идёт показ — ссылка скопирована, вставьте её в плеер'):'Идёт показ. Скопируйте ссылку кнопкой в шапке',!скопирована);
    }
    const state=ui.status;
    if(!state?.running)return;
    if(попытка&&state.stream?.ready&&state.linkReady)break;
    await new Promise(resolve=>setTimeout(resolve,700));
  }
  if(запуск!==ui.checkRun)return;
  await проверитьСсылку(запуск);
}
async function проверитьСсылку(запуск=ui.checkRun=(ui.checkRun||0)+1){
  ui.check={state:'wait',text:'Проверяю ссылку…'}; paintCheck();
  try{const result=await api('/api/link/check',{method:'POST'});if(запуск!==ui.checkRun)return;ui.check={state:result.ok?'ok':'bad',result};if(result.ok)toast('Ссылка проверена — открывается');}
  catch(error){if(запуск!==ui.checkRun)return;ui.check={state:'bad',error:error.message};}
  paintCheck();
}
// Чип рядом с главной кнопкой: итог проверки одной строкой, подробности и что исправить — в окошке.
function paintCheck(){
  const chip=$('#checkChip'), идёт=Boolean(ui.status?.running);
  document.documentElement.dataset.check=ui.check?.state||'';
  if(!идёт){
    if(ui.check){ui.check=null;ui.checkRun=(ui.checkRun||0)+1;}
    setHidden(chip,true); if(!$('#checkMenu').hidden)togglePopover('checkMenu',false); return;
  }
  // Результат «открывается» — тост: вечная зелёная плашка с числом советов лишняя.
  // Остаётся только идущая проверка и провал — их нужно видеть и открыть.
  const c=ui.check; if(c?.state!=='wait'&&c?.state!=='bad'){ setHidden(chip,true); if(!$('#checkMenu').hidden)togglePopover('checkMenu',false); return; }
  setHidden(chip,false);
  let вид='idle', текст='Проверить ссылку';
  if(c?.state==='wait'){вид='wait';текст=c.text||'Проверяю ссылку…';}
  else if(c?.state==='ok'){const советы=c.result.checks.filter(x=>!x.ok).length;вид=советы?'ok soft':'ok';текст=`Проверено: открывается${советы?` · ${штук(советы,['совет','совета','советов'])}`:''}`;}
  else if(c?.state==='bad'){const ошибки=c.result?c.result.checks.filter(x=>!x.ok&&x.level==='error').length:1;вид='bad';текст=c.result?`Не открывается · ${штук(ошибки,['проблема','проблемы','проблем'])}`:'Проверка не удалась';}
  setClass(chip,`check-chip ${вид}`); setText($('#checkChipText'),текст);
  const значок=вид.startsWith('ok')?'check':вид==='bad'?'alert':вид==='wait'?'refresh':'help';
  const use=chip.querySelector('use'); if(use.getAttribute('href')!==`#i-${значок}`)use.setAttribute('href',`#i-${значок}`);
  setTitle(chip,текст); chip.setAttribute('aria-label',текст);
  const список=c?.result?[...c.result.checks].sort((a,b)=>(a.ok-b.ok)||((a.level==='warn')-(b.level==='warn')))
      .map(x=>`<li class="${x.ok?'ok':x.level==='warn'?'warn':'bad'}">${icon(x.ok?'check':'alert')}<span>${escapeHtml(x.message)}${x.fix?`<small>${escapeHtml(x.fix)}</small>`:''}</span></li>`).join('')
    :c?.error?`<li class="bad">${icon('alert')}<span>${escapeHtml(c.error)}<small>Проверьте, что показ идёт, и нажмите «Проверить снова».</small></span></li>`
    :`<li class="wait"><span>${c?.state==='wait'?'Проверяю…':'Проверка ещё не запускалась.'}</span></li>`;
  setHtml($('#checkList'),список);
  setDisabled($('#checkAgain'),c?.state==='wait');
}
$('#checkChip').addEventListener('click',()=>togglePopover('checkMenu'));
$('#deliveryCheck').addEventListener('click',()=>{ togglePopover('deliveryMenu',false); проверитьСсылку(); });
$('#checkAgain').addEventListener('click',()=>проверитьСсылку());
$('#goLive').addEventListener('click',показатьВVRChat);
$('#stopLive').addEventListener('click',async()=>{
  if(ui.stopping)return;
  ui.stopping=true;
  if(ui.startRequest)ui.startRequest.cancelled=true;
  ui.checkRun=(ui.checkRun||0)+1;ui.check=null;
  let state;
  try{state=await api('/api/stop',{method:'POST'});toast('Показ остановлен');}
  catch(error){toast(error.message,true);}
  finally{ui.stopping=false;if(state||ui.status)render(state||ui.status);}
});
$('#updateButton').addEventListener('click',()=>{const update=ui.status?.update;if(!update?.available)return;ui.offeredVersion=update.version;paintUpdateDialog(update);if(!updateDialog.open||updateDialog.classList.contains('closing'))updateDialog.showModal();});
function открытьЖурнал(){закрытьНастройки(true);logUi.sig='';$('#logDialog').showModal();paintLogs().then(()=>{const журнал=$('#logs');журнал.scrollTop=журнал.scrollHeight;});schedulePoll(0);}
$('#logLevel').addEventListener('click',event=>{
  const b=event.target.closest('button[data-level]'); if(!b)return;
  logUi.level=b.dataset.level; logUi.sig='';
  for(const x of $('#logLevel').children)x.setAttribute('aria-checked',String(x===b));
  paintLogs();
});
$('#showLogs').addEventListener('click',открытьЖурнал); $('#showLogsBar').addEventListener('click',открытьЖурнал);
$('#untrustedHelp').addEventListener('click',()=>открытьНастройки('setHelp'));
// «Проверить» спрашивает GitHub сейчас, а не ждёт плановой проверки.
$('#checkUpdate').addEventListener('click',async()=>{
  const кнопка=$('#checkUpdate'); кнопка.disabled=true; setText($('#updateNote'),'Проверяю…');
  try{
    const state=await api('/api/update/check',{method:'POST'}); render(state);
    if(state.update?.available){ закрытьНастройки(true); ui.offeredVersion=state.update.version; paintUpdateDialog(state.update); updateDialog.showModal(); }
    else toast(state.update?.error?`Не удалось проверить: ${state.update.error}`:'Установлена последняя версия',Boolean(state.update?.error));
  }catch(error){ toast(error.message,true); }
  finally{ кнопка.disabled=false; }
});
$('#openLogFolder').addEventListener('click',async()=>{try{await api('/api/logs/open',{method:'POST'});}catch{window.location.href='vrcast://open-folder';}});
$('#closeLogs').addEventListener('click',()=>$('#logDialog').close());

// Опрос состояния подстраивается под то, что происходит. Раньше запрос шёл
// каждые 800 мс круглосуточно, а часы перемотки перерисовывались пять раз
// в секунду даже без эфира и на свёрнутом окне.
function pollDelay() {
  const s=ui.status;
  if (ui.windowHidden) return 5000;
  if (!s) return 1000;
  const занят=s.running||$('#logDialog').open||ui.deploying||ui.seekPending
    ||s.playback?.busy||s.playback?.buffering||s.update?.installing||(s.cache?.downloading||[]).length
    ||Object.values(s.toolDownloads||{}).some(item=>item.state==='work')
    ||(s.config?.outputMode==='tunnel'&&!(s.tunnel?.serves===true||s.tunnel?.serves===false))
    ||(s.config?.outputMode==='remote'&&s.rtsp?.remote?.reachable==null)
    ||s.stream?.state==='starting';
  return занят?1000:2500;
}
// Часы заставки и возраст сегмента меняются постоянно. Пока нет эфира,
// эти счётчики не показаны. Готовность потока и ошибки сравниваем всегда.
function idleViewKey(state){
  const {streamClock,edgeLagSec,realtimeRatio,segmentAge,...performance}=state.performance||{};
  const {segmentCount,...stream}=state.stream||{};
  return JSON.stringify({...state,performance,stream});
}
async function refresh(){
  const previous=ui.status;
  try{
    const response=await fetch('/api/status?logs=0',{cache:'no-store'});
    if(!response.ok)throw new Error(`Ошибка ${response.status}`);
    const text=await response.text();
    // Ответ на действие уже показан. Более старый опрос не должен его затереть.
    if(ui.status!==previous)return;
    ui.offline=false;
    // Связь вернулась — перерисовать обязательно, даже если состояние то же:
    // на индикаторе ещё висит «Нет связи».
    if(ui.pollFails>=2)ui.lastPollText='';
    ui.pollFails=0;
    const state=JSON.parse(text);
    const key=state.running||$('#logDialog').open?text:idleViewKey(state);
    if(key===ui.lastPollText&&ui.status&&!$('#logDialog').open){
      ui.status=state;
      return;
    }
    // Ошибка отрисовки — не обрыв связи: раньше она попадала в тот же catch,
    // и при живом сервере висело «Нет связи».
    // В период редактирования syncConfigControls пропускает поля формы.
    // После него нужен ещё один проход даже при неизменном состоянии сервера.
    const editing=Date.now()<ui.configEditUntil;
    try{ render(state); if(!editing)ui.lastPollText=key; }catch(error){ console.error(error); }
  }catch{
    if(ui.status!==previous)return;
    // Одно сообщение на обрыв, а не тост на каждый опрос.
    if(ui.status&&!ui.offline){ui.offline=true;toast('Нет связи с программой — она перезапускается. Подождите пару секунд.',true);}
    // Второй провал подряд — уже не мигание: индикатор честно пишет «Нет связи»
    // и держит это, пока опрос снова не ответит.
    ui.pollFails=(ui.pollFails||0)+1;
    if(ui.pollFails===2&&ui.status)render(ui.status);
  }
}
function schedulePoll(delay=pollDelay()) {
  clearTimeout(ui.pollTimer);
  const timer=ui.pollTimer=setTimeout(async()=>{ await refresh(); if(ui.pollTimer===timer)schedulePoll(); },delay);
}
// Часы и полоса перемотки идут сами между опросами, но только пока видео
// действительно играет и окно видно.
function schedulePlaybackClock() {
  const s=ui.status;
  const нужно=Boolean(s?.running&&s.activeKind==='queue'&&!s.playback?.paused&&s.progress&&!ui.windowHidden);
  if(нужно&&!ui.clockTimer)ui.clockTimer=setInterval(renderProgress,250);
  else if(!нужно&&ui.clockTimer){clearInterval(ui.clockTimer);ui.clockTimer=null;}
}
// Пока открыта вкладка «Экран», окно видно и эфир не идёт, сервер держит живой
// поток картинки источника. Следующий кадр просим, только когда пришёл
// предыдущий: раньше запрос уходил каждые 66 мс, сколько бы ни висело старых.
// Раз в две секунды просим сервер поддержать поток — иначе он гаснет сам.
function captureFramesWanted() {
  return ui.source==='screen'&&previewAllowed()&&!ui.status?.running&&$('#monitor').classList.contains('source-preview');
}
function scheduleCaptureFrames() {
  const нужно=captureFramesWanted();
  if(нужно&&!ui.keepAliveTimer)ui.keepAliveTimer=setInterval(()=>{ if(captureFramesWanted())refreshCapturePreview(false).catch(()=>{}); else scheduleCaptureFrames(); },2000);
  else if(!нужно&&ui.keepAliveTimer){clearInterval(ui.keepAliveTimer);ui.keepAliveTimer=null;}
}
$('#capturePreview').addEventListener('load',()=>{
  if(!captureFramesWanted())return;
  clearTimeout(ui.frameTimer);
  ui.frameTimer=setTimeout(()=>{ if(captureFramesWanted())$('#capturePreview').src=`/api/capture-preview?time=${Date.now()}`; },66);
});
$('#capturePreview').addEventListener('error',()=>{
  // Кадр ещё не готов — пробуем реже, а не долбим сервер 15 раз в секунду.
  if(!captureFramesWanted())return;
  clearTimeout(ui.frameTimer);
  ui.frameTimer=setTimeout(()=>{ if(captureFramesWanted())$('#capturePreview').src=`/api/capture-preview?time=${Date.now()}`; },1000);
});

async function init(){const state=await api('/api/status');ui.output=state.config.outputMode;chooseOutput(ui.output);$('#tunnelProviderSelect').value=state.config.tunnelProvider||'auto';$('#closeAction').value=state.config.closeToTray===false?'exit':'tray';paintCloseNote();$('#phoneAccess').value=state.config.lanAccess?'on':'off';$('#portInput').value=state.port||state.config.port||4717;paintPortNote(state);$('#captureMode').value=state.config.captureMode;$('#regionX').value=state.config.regionX;$('#regionY').value=state.config.regionY;$('#regionWidth').value=state.config.regionWidth;$('#regionHeight').value=state.config.regionHeight;$('#audioMode').value=state.config.audioMode;$('#localAppVolume').value=String(state.config.localAppVolume??1);$('#muteLocalApp').checked=Boolean(state.config.muteLocalApp);paintLoop(state.config.loopMode||'once');paintSpeed(state.config.playbackSpeed||1);$('#mediaVolume').value=String(Math.round((state.config.mediaVolume??1)*100));$('#captureVolume').value=String(Math.round((state.config.captureVolume??1.5)*100));paintVolume($('#mediaVolume'),$('#mediaVolumeValue'));paintVolume($('#captureVolume'),$('#captureVolumeValue'));chooseCaptureMode(state.config.captureMode,false);chooseAudioMode(state.config.audioMode);открытьДобавление(false);paintPreviewToggle();buildSegments();
  ui.windowHidden=document.hidden; document.documentElement.classList.toggle('window-hidden',document.hidden);
  if(state.config.whiteIp||(state.config.tunnelProvider||'auto')!=='auto')$('#netAdvanced').open=true;
  if((state.config.encoderMode||'auto')!=='auto')$('#appAdvanced').open=true;
  render(state);
  // Опрос запускаем до списка источников: тот идёт через PowerShell и может
  // упасть — раньше тогда интерфейс так и оставался без обновлений.
  schedulePoll();
  await loadCaptureSources().catch(error=>toast(error.message,true));
const stall={time:0,strikes:0};
setInterval(()=>{if(!ui.hls)return;const video=$('#streamPreview');
  if(video.paused||video.seeking||!ui.status?.running||ui.status?.stream?.state!=='ready'){stall.strikes=0;stall.time=video.currentTime;return;}
  if(video.currentTime===stall.time){if(++stall.strikes>=3){stall.strikes=0;ui.hls.destroy();ui.hls=null;ui.previewUrl='';startPreview(ui.status);}}
  else stall.strikes=0;
  stall.time=video.currentTime;},3000);}
init().catch(error=>toast(error.message,true));


// Предпросмотр по умолчанию беззвучный: звук уже идёт в наушниках напрямую,
// а вторая копия с задержкой сбивает. Одна кнопка — вкл/выкл, выбор помнится.
const preview=$('#streamPreview');
function paintPreviewSound(){
  const звук=взять('previewSound')==='1';
  preview.muted=!звук; preview.volume=звук?0.8:0;
  setHtml($('#previewMute'),icon(звук?'sound':'mute'));
  setTitle($('#previewMute'),звук?'Выключить звук предпросмотра (картинка снова без задержки)':'Включить звук предпросмотра (картинка отстанет на пару секунд)');
}
$('#previewMute').addEventListener('click',()=>{
  положить('previewSound',взять('previewSound')==='1'?'0':'1'); paintPreviewSound();
  // Звук есть только в HLS-предпросмотре — пересобираем показ под выбор.
  if(ui.status?.running){ ui.previewUrl=''; startPreview(ui.status); }
});
paintPreviewSound();

// ── Живой фон и подсветка плеера ────────────────────────────────────────────
// Всё по минимуму для видеокарты: пятна фона анимирует CSS (translate/scale),
// сюда приходит только «энергия» музыки раз в кадр и кадр 32×18 для подсветки
// десять раз в секунду. Окно свёрнуто или фон выключен — ничего не считается.
const фон=$('#ambient'), подсветка=$('#playerGlow'), кистьПодсветки=подсветка.getContext('2d',{willReadFrequently:false});
const меньшеДвижения=matchMedia('(prefers-reduced-motion: reduce)');
const фонВключён=()=>взять('ambient')==='1';
function paintAmbient(){
  const вкл=фонВключён();
  фон.classList.toggle('off',!вкл);

  $('#ambientToggle').checked=вкл;
  if(!вкл){ подсветка.classList.remove('on'); фон.style.setProperty('--energy','0'); }
}
$('#ambientToggle').addEventListener('change',event=>{ положить('ambient',event.target.checked?'1':'0'); paintAmbient(); обновитьЭффекты(); });
paintAmbient();

// Подсветка стоит точно за плеером и чуть шире него.
function поставитьПодсветку(){
  const m=$('#monitor'), запас=Math.round(m.offsetWidth*0.05);
  Object.assign(подсветка.style,{left:`${m.offsetLeft-запас}px`,top:`${m.offsetTop-запас}px`,width:`${m.offsetWidth+запас*2}px`,height:`${m.offsetHeight+запас*2}px`});
}
new ResizeObserver(поставитьПодсветку).observe($('#monitor'));
поставитьПодсветку();

function кадрПодсветки(){
  if(getComputedStyle(подсветка).display==='none'){подсветка.classList.remove('on');return;}
  const картинка=$('#capturePreview');
  const источник=preview.checkVisibility?.()&&preview.readyState>=2&&preview.videoWidth?preview
    :картинка.checkVisibility?.()&&картинка.complete&&картинка.naturalWidth?картинка:null;
  if(!источник){ подсветка.classList.remove('on'); return; }
  try{ кистьПодсветки.drawImage(источник,0,0,подсветка.width,подсветка.height); подсветка.classList.add('on'); }
  catch{ подсветка.classList.remove('on'); }
}

// Энергия музыки приходит с сервера: он сам слушает звук эфира (в WebRTC-
// предпросмотре звука нет — AAC туда не проходит). Подписка есть, только пока
// фон включён и окно на экране; значение — басы, 0…1, ~20 раз в секунду.
let энергия=0, цельЭнергии=0, показано=0, поток=null, таймерФона=null, кадрДождя=null;
function обновитьЭффекты(){
  const активны=Boolean(ui.status?.running)&&!ui.windowHidden&&!ui.windowBlurred&&!document.hidden
    &&!меньшеДвижения.matches&&!фон.classList.contains('off');
  фон.classList.toggle('still',!активны);
  if(активны&&!таймерФона){
    поток=new EventSource('/api/energy');
    поток.onmessage=e=>{цельЭнергии=Number(e.data)||0;};
    let подсветить=false;
    таймерФона=setInterval(()=>{
      тикФона();
      подсветить=!подсветить;
      if(подсветить)кадрПодсветки();
      if(document.documentElement.dataset.theme==='matrix')кадрДождя?.();
    },50);
  } else if(!активны&&таймерФона){
    clearInterval(таймерФона); таймерФона=null;
    поток.close(); поток=null; энергия=цельЭнергии=показано=0;
    фон.style.setProperty('--energy','0'); подсветка.classList.remove('on');
  }
}
меньшеДвижения.addEventListener('change',обновитьЭффекты);
обновитьЭффекты();
function тикФона(){
  // Огибающая, как у VU-метра: нарастает за ~0,1 с, спадает за ~1 с — фон
  // «дышит» вместе с музыкой, а не мигает на каждый удар.
  энергия+=(цельЭнергии-энергия)*(цельЭнергии>энергия?0.3:0.045);
  const округл=Math.round(энергия*100)/100;
  if(округл!==показано){ показано=округл; фон.style.setProperty('--energy',String(округл)); }
}


// Всплывающие окошки в шапке и над кадром: качество, кто видит ссылку, проверка.
// Открытое закрывает остальные; Escape и клик снаружи закрывают все.
const ПОПОВЕРЫ=[['playerMenu','playerSettings'],['deliveryMenu','deliveryButton'],['checkMenu','checkChip'],['collectionMenu','collectionButton']];
function togglePopover(menuId,open){
  const [,кнопкаId]=ПОПОВЕРЫ.find(item=>item[0]===menuId), меню=document.getElementById(menuId), кнопка=document.getElementById(кнопкаId);
  const было=!меню.hidden;
  меню.hidden=open===undefined?было:!open;
  const теперь=!меню.hidden;
  if(теперь)for(const [другое] of ПОПОВЕРЫ)if(другое!==menuId&&!document.getElementById(другое).hidden)togglePopover(другое,false);
  кнопка.setAttribute('aria-expanded',String(теперь));
  if(menuId==='playerMenu'){$('#monitor').classList.toggle('menu-open',теперь);кнопка.classList.toggle('on',теперь);}
  if(menuId==='collectionMenu'){кнопка.classList.toggle('on',теперь);if(теперь&&!было)открытьКоллекции();else if(!теперь)ui.collEdit='';}
  // Закрыли — фокус возвращается на кнопку, а не повисает в пустоте.
  if(было&&!теперь&&меню.contains(document.activeElement))кнопка.focus();
}
$('#playerSettings').addEventListener('click',()=>togglePopover('playerMenu'));
$('#deliveryButton').addEventListener('click',()=>togglePopover('deliveryMenu'));
$('#collectionButton').addEventListener('click',()=>togglePopover('collectionMenu'));
$('#manageServers').addEventListener('click',()=>{ togglePopover('deliveryMenu',false); открытьНастройки('setNet'); });
document.addEventListener('click',event=>{
  const путь=event.composedPath();
  if(путь.some(node=>node.tagName==='DIALOG'))return; // «Очистить?» поверх списка не должно закрывать сам список
  for(const [меню,кнопка] of ПОПОВЕРЫ)if(!путь.some(node=>node.id===меню||node.id===кнопка))togglePopover(меню,false);
});
document.addEventListener('keydown',event=>{ if(event.key==='Escape')for(const [меню] of ПОПОВЕРЫ)togglePopover(меню,false); });


// ─── Коллекции ─────────────────────────────────────────────────────────────────
// Очередь живёт в коллекции; переключатель в шапке панели называет активную.
// Всё остальное — в одном окошке: список, создание, переименование, копия,
// удаление, папка на диске, экспорт и импорт. Список и счётчики — из /api/status
// (state.collections), подробности (длительность) — из /api/collections.
const РОЛИКИ=['ролик','ролика','роликов'];
function paintCollections(state){
  const c=state.collections, есть=Boolean(c&&Array.isArray(c.collections)&&c.collections.length);
  setHidden($('#collectionButton').closest('.coll-anchor'),!есть); setHidden($('#queueTitle'),есть);
  if(!есть)return;
  const активная=c.collections.find(x=>x.id===c.active)||c.collections[0];
  if(ui.collActive!==undefined&&ui.collActive!==активная.id){
    // Другая коллекция — другой список: выбор и локальный просмотр прежней тут ни при чём.
    ui.selectedId=''; ui.localNote=null; ui.queueSignature='';
    if(ui.localPreviewId)очиститьЛокальныйПредпросмотр();
  }
  ui.collActive=активная.id;
  const кнопка=$('#collectionButton');
  setText($('#collectionName'),активная.name);
  кнопка.classList.toggle('single',c.collections.length<2);
  кнопка.setAttribute('aria-label',`Коллекция «${активная.name}»`);
  setTitle(кнопка,c.collections.length<2?'Коллекции — создать ещё одну':'Сменить коллекцию');
  const подпись=JSON.stringify([c.active,c.collections.map(x=>[x.id,x.name,x.count])]);
  if(ui.collSig!==подпись){ ui.collSig=подпись; if(!$('#collectionMenu').hidden&&!ui.collEdit)paintCollectionList(); }
  const подсказка=c.collections.length<2?'Например: Музыка, Фильмы':'Новая коллекция';
  $('#collectionNewName').placeholder=window.vrcastLang?.t(подсказка)||подсказка;
}
function подписьКоллекции(item){
  const длина=Number(ui.collFull?.get(item.id)?.durationSec)||0, ч=Math.floor(длина/3600), м=Math.round((длина%3600)/60);
  const время=длина?` · ${ч?`${ч} ч${м?` ${м} мин`:''}`:`${Math.max(1,м)} мин`}`:'';
  return `${штук(Number(item.count)||0,РОЛИКИ)}${время}`;
}
// Строка списка: обложка (превью первого ролика, иначе папка), название и число роликов.
// Пустая коллекция — без «0»: просто «пусто».
function collRowHtml(item,on,обложка){
  const имя=escapeHtml(item.name), число=Number(item.count)||0;
  const картинка=обложка?`<img src="${escapeHtml(обложка)}" alt="" loading="lazy" decoding="async" referrerpolicy="no-referrer" onerror="this.remove()">`:'';
  return `<li class="coll-row${on?' on':''}${число?'':' empty'}" data-id="${escapeHtml(item.id)}">`
    +`<button type="button" class="coll-pick" aria-current="${on}" title="${escapeHtml(число?подписьКоллекции(item):'пусто')}"><span class="coll-art">${icon('folder')}${картинка}</span><span class="coll-text"><b class="coll-name" translate="no" title="${имя}">${имя}</b><small class="coll-sub">${число?штук(число,РОЛИКИ):'пусто'}</small></span><span class="coll-check">${on?icon('check'):''}</span></button>`
    +`<span class="coll-acts"><button type="button" class="icon-btn coll-act" data-act="rename" aria-label="Переименовать «${имя}»" title="Переименовать">${icon('pencil')}</button>`
    +`<button type="button" class="icon-btn coll-act" data-act="duplicate" aria-label="Копировать «${имя}»" title="Копировать">${icon('copy')}</button>`
    +`<button type="button" class="icon-btn coll-act" data-act="clear" aria-label="Очистить «${имя}»" title="Очистить"${число?'':' disabled'}>${icon('clear')}</button>`
    +`<button type="button" class="icon-btn coll-act danger-icon" data-act="delete" aria-label="Удалить «${имя}»" title="Удалить">${icon('trash')}</button></span></li>`;
}
function paintCollectionList(){
  const c=ui.status?.collections; if(!c)return;
  const редактируем=ui.collEdit;
  // Перерисовка списка не должна сбрасывать фокус: иначе после подгрузки обложек стрелки перестают работать.
  const было=document.activeElement?.closest?.('#collectionList')?{id:document.activeElement.closest('.coll-row')?.dataset.id,act:document.activeElement.dataset?.act||''}:null;
  const html=c.collections.map(item=>{
    if(редактируем===item.id)return `<li class="coll-row editing" data-id="${escapeHtml(item.id)}"><form class="coll-edit"><input type="text" maxlength="60" value="${escapeHtml(item.name)}" aria-label="Новое название коллекции"><button class="icon-btn edge" type="submit" aria-label="Сохранить название" title="Сохранить">${icon('check')}</button></form></li>`;
    return collRowHtml(item,item.id===c.active,ui.collFull?.get(item.id)?.cover);
  }).join('');
  setHtml($('#collectionList'),html);
  if(было?.id&&!редактируем){ const строка=$(`#collectionList [data-id="${CSS.escape(было.id)}"]`); (строка?.querySelector(было.act?`[data-act="${было.act}"]:not(:disabled)`:'.coll-pick')||строка?.querySelector('.coll-pick'))?.focus(); }
  if(редактируем){ const поле=$('#collectionList .coll-edit input'); if(поле&&document.activeElement!==поле){ поле.focus(); поле.select(); } }
}
function открытьКоллекции(){
  paintCollectionList();
  // Длительность — по требованию: окошко открывается сразу и без неё.
  api('/api/collections').then(данные=>{
    ui.collFull=new Map((данные.collections||[]).map(x=>[x.id,x]));
    if(!$('#collectionMenu').hidden&&!ui.collEdit)paintCollectionList();
  }).catch(()=>{});
  ($('#collectionList .coll-pick[aria-current="true"]')||$('#collectionList .coll-pick')||$('#collectionNewName')).focus();
}
async function действиеКоллекции(путь,опции,сообщение){
  // Пока прошлое действие не закончилось, повторные нажатия игнорируются: двойной щелчок не делает дважды.
  if(ui.collBusy)return false;
  ui.collBusy=true; $('#collectionList').setAttribute('aria-busy','true');
  try{
    const ответ=await api(путь,опции);
    if(Array.isArray(ответ?.collections))ui.collFull=new Map(ответ.collections.map(x=>[x.id,x]));
    const state=await api('/api/status?logs=0'); ui.collSig=''; render(state);
    if(!$('#collectionMenu').hidden)paintCollectionList();
    if(сообщение)toast(сообщение);
    return true;
  }catch(error){ toast(error.message,true); return false; }
  finally{ ui.collBusy=false; $('#collectionList').removeAttribute('aria-busy'); }
}
$('#collectionList').addEventListener('click',async event=>{
  const строка=event.target.closest('.coll-row'); if(!строка||event.target.closest('form'))return;
  const id=строка.dataset.id, item=(ui.status?.collections?.collections||[]).find(x=>x.id===id); if(!item)return;
  const действие=event.target.closest('[data-act]')?.dataset.act;
  if(!действие){
    if(!event.target.closest('.coll-pick'))return;
    if(id===ui.status.collections.active){ togglePopover('collectionMenu',false); return; }
    if(await действиеКоллекции(`/api/collections/${encodeURIComponent(id)}/activate`,{method:'POST'},`Открыта коллекция «${item.name}»`))togglePopover('collectionMenu',false);
    return;
  }
  if(действие==='rename'){ ui.collEdit=id; paintCollectionList(); return; }
  if(действие==='duplicate'){ await действиеКоллекции(`/api/collections/${encodeURIComponent(id)}/duplicate`,{method:'POST'},`Копия «${item.name}» готова`); return; }
  if(действие==='clear'){
    // Очищается именно эта коллекция, без переключения на неё; файлы на диске остаются.
    if(Number(item.count)>0&&!await подтвердить(`Очистить «${item.name}» — ${штук(Number(item.count),РОЛИКИ)}?`,'Очистить','Список опустеет. Скачанные файлы останутся.'))return;
    if(id===ui.status.collections.active){ очиститьЛокальныйПредпросмотр(); ui.localNote=null; }
    await действиеКоллекции(`/api/collections/${encodeURIComponent(id)}/clear`,{method:'POST'},`Коллекция «${item.name}» очищена`);
    return;
  }
  if(действие==='delete'){
    const последняя=ui.status.collections.collections.length<2, число=Number(item.count)||0;
    if((число>0||последняя)&&!await подтвердить(`Удалить коллекцию «${item.name}»?`,'Удалить',последняя?'Это последняя коллекция — вместо неё появится новая пустая.':`В ней ${штук(число,РОЛИКИ)} — список будет удалён.`))return;
    await действиеКоллекции(`/api/collections/${encodeURIComponent(id)}`,{method:'DELETE'},`Коллекция «${item.name}» удалена`);
  }
});
$('#collectionList').addEventListener('submit',async event=>{
  event.preventDefault();
  const строка=event.target.closest('.coll-row'), имя=строка.querySelector('input').value.trim(), id=строка.dataset.id;
  const было=(ui.status?.collections?.collections||[]).find(x=>x.id===id)?.name;
  ui.collEdit='';
  if(имя&&имя!==было&&!await действиеКоллекции(`/api/collections/${encodeURIComponent(id)}`,{method:'PATCH',body:JSON.stringify({name:имя})},'Название изменено'))ui.collEdit=id;
  paintCollectionList();
});
$('#collectionList').addEventListener('keydown',event=>{
  if(event.key==='Escape'&&ui.collEdit){ event.stopPropagation(); const id=ui.collEdit; ui.collEdit=''; paintCollectionList(); $(`#collectionList [data-id="${CSS.escape(id)}"] [data-act="rename"]`)?.focus(); return; }
  const шаг={ArrowDown:1,ArrowUp:-1}[event.key], край={Home:0,End:-1}[event.key];
  if(!шаг&&край===undefined)return;
  const кнопки=$$('#collectionList .coll-pick'); if(!кнопки.length)return;
  event.preventDefault();
  const i=кнопки.indexOf(document.activeElement);
  кнопки[шаг?(Math.max(0,i)+шаг+кнопки.length)%кнопки.length:край<0?кнопки.length-1:0].focus();
});
$('#collectionNew').addEventListener('submit',async event=>{
  event.preventDefault();
  const поле=$('#collectionNewName'), имя=поле.value.trim();
  if(!имя)return поле.focus();
  if(await действиеКоллекции('/api/collections',{method:'POST',body:JSON.stringify({name:имя})},`Коллекция «${имя}» создана`)){ поле.value=''; togglePopover('collectionMenu',false); }
});
$('#collectionFolder').addEventListener('click',()=>действиеКоллекции('/api/collections/open-folder',{method:'POST'}));

// Пресеты качества: «Авто / Экономно / Максимум» раскладываются на те же чёткость,
// кадры и поток, что и тонкие настройки в «Дополнительно».
const ПРЕСЕТЫ={
  auto:{q:'720p',fps:30,b:0,hint:'720p, 30 кадров/с. Битрейт зависит от скорости канала.'},
  eco:{q:'480p',fps:30,b:1500,hint:'480p, 30 кадров/с, 1,5 Мбит/с. Для медленного интернета.'},
  max:{q:'1080p',fps:60,b:8000,hint:'1080p, 60 кадров/с, 8 Мбит/с. Для быстрого канала.'}};
function presetOf({quality,fps,videoBitrate}){
  return Object.keys(ПРЕСЕТЫ).find(key=>{const p=ПРЕСЕТЫ[key];return p.q===quality&&p.b===videoBitrate&&p.fps===fps;})||'custom';
}
function paintPresets(id){
  paintRadios($('#qualityPresets'),button=>button.dataset.preset===id);
  const hint=ПРЕСЕТЫ[id]?.hint||'Общие настройки для видео и экрана.';
  setText($('#presetHint'),window.vrcastLang?.t(hint)??hint);
}
$('#qualityPresets').addEventListener('click',event=>{
  const button=event.target.closest('[data-preset]'), p=ПРЕСЕТЫ[button?.dataset.preset]; if(!p)return;
  chooseQuality({quality:p.q,fps:p.fps,videoBitrate:p.b});
});
// У каждой группы свой набор кнопок, в том числе у дополнительных тем.
document.addEventListener('keydown',event=>{
    const group=event.target.closest?.('[role="radiogroup"]');
    if(!group||event.defaultPrevented)return;
    if(event.altKey || event.ctrlKey || event.metaKey)return;
    const step={ArrowRight:1,ArrowDown:1,ArrowLeft:-1,ArrowUp:-1}[event.key];
    if(!step && event.key!=='Home' && event.key!=='End')return;
    const options=[...group.querySelectorAll('button[role="radio"]')].filter(b=>
      !b.disabled&&!b.hidden&&b.closest('[role="radiogroup"]')===group&&b.getClientRects().length);
    const index=options.indexOf(event.target);
    if(index<0)return;
    event.preventDefault();
    const next=event.key==='Home'?options[0]:event.key==='End'?options.at(-1):options[(index+step+options.length)%options.length];
    if(next!==event.target){ next.focus(); next.click(); }
});

// Кто видит ссылку: состояние авто-доставки с сервера. Ручной выбор — в «Дополнительно».
function paintDelivery(state){
  const d=state.delivery||{}, quest=d.quest||{};
  const восстановление=d.tunnel?.state==='recovering';
  const готовится=восстановление||!d.friendsCanSee&&((d.mode!=='local'&&(d.phase==='preparing'||d.phase==='verifying'))||/^(Проверяю|Поднимаю)/.test(d.friendsReason||''));
  const вид=d.friendsCanSee?'ok':готовится?'wait':'warn';
  setClass($('#deliveryDot'),`state-dot ${вид}`);
  setClass($('#deliveryButton'),`btn delivery-pill ${вид}`);
  setText($('#deliveryLabel'),восстановление?'Восстанавливаю ссылку…':d.friendsCanSee?'Друзья видят':готовится?'Готовлю ссылку…':'Только вы — исправить');
  setText($('#deliveryTitle'),восстановление?'Восстанавливаю ссылку для друзей':d.friendsCanSee?'Друзья видят картинку':готовится?'Готовлю ссылку для друзей':'Друзья пока не видят картинку');
  setText($('#deliveryReason'),(!d.friendsCanSee&&d.error)||d.friendsReason||'');
  setHidden($('#deliveryFix'),d.friendsCanSee||готовится);
  setHidden($('#deliveryCheck'),!state.running);
  const delay=state.running&&state.config.outputMode==='tunnel'?window.vrcastQuality.tunnelDelay(state.tunnel?.metrics):'';
  setHidden($('#deliveryLatency'),!delay);
  setText($('#deliveryLatency'),delay);
  setDisabled($('#deliveryFix'),state.running||ui.savingDelivery||ui.startRequest);
  setTitle($('#deliveryFix'),state.running?'Во время показа способ не меняется — сначала остановите показ':'');
  setHidden($('#deliveryQuest'),!quest.available);
  if(quest.available){
    setText($('#questUrl'),quest.url); if($('#questCopy').dataset.url!==quest.url)$('#questCopy').dataset.url=quest.url;
    setHidden($('#questCopy'),false);
    setText($('#questNote'),String(quest.note||'').replace(/^Для Quest:\s*/,''));
  }
}
$('#deliveryFix').addEventListener('click',()=>saveDelivery());
$('#questCopy').addEventListener('click',async()=>{const ok=await copyText($('#questCopy').dataset.url||'');toast(ok?'Ссылка для Quest скопирована':'Не удалось скопировать — выделите её и нажмите Ctrl+C',!ok);});

// Если аниме-сайт сменил ответы, говорим спокойно и заранее: добавление серий может не сработать.
function paintParserWarn(state){
  const p=state.parsers||{}, плохо=p.kodik?.ok===false||p.animelib?.ok===false;
  setHidden($('#parserWarn'),!плохо);
  if(плохо){setText($('#parserWarn'),String(p.message||'').split(/(?<=\.)\s/)[0]);setTitle($('#parserWarn'),p.message||'');}
}

// Один файл для помощи: программа открывает папку с ним — остаётся отправить.
$('#saveReport').addEventListener('click',async()=>{
  try{
    const r=await api('/api/report',{method:'POST',body:JSON.stringify({lang:window.vrcastLang?.current==='en'?'en':'ru'})});
    const ok=await copyText(r.text||'');
    toast(ok?'Отчёт скопирован — вставьте его в чат (копия сохранена в папке журналов)':'Отчёт сохранён в папке журналов: vrcast-report.txt — отправьте этот файл',!ok);
  }catch(error){toast(error.message,true);}
});

// Обновление: окно появляется само, когда на GitHub вышла версия новее.
// «Позже» откладывает на сутки, «Пропустить» — до следующей версии.
const updateDialog=$('#updateDialog');
function updateBlocked(version){
  if(взять('skipVersion')===version)return true;
  const снова=Number(взять('updateSnooze')||0);
  return Date.now()<снова;
}

function paintUpdateDialog(update){
  setText($('#updateVersion'),update.version||'');
  setText($('#updateNotes'),(update.notes||'').replace(/^#{1,6}\s*/gm,'').replace(/\*\*(.+?)\*\*/g,'$1').replace(/`/g,'').trim()||'Исправления и улучшения.');
  // Качаем и ставим по кнопке. Загрузка не начинается сама — только после
  // нажатия «Обновить»; дальше видно проценты, потом установка и перезапуск.
  const процент=Number(update.percent)||0;
  const качается=update.installing&&!update.ready;
  const ставится=update.installing&&update.ready;
  // «Готова к установке» писалось и тогда, когда файл ещё даже не скачан.
  // На 100% ещё идёт проверка подписи файла — говорим об этом, а не молчим.
  const проверяется=качается&&процент>=100;
  const строка=update.error?`Не удалось: ${update.error}`
    :ставится?'Устанавливаю, программа перезапустится…'
    :проверяется?'Скачано. Проверяю подпись файла…'
    :качается?(update.totalMb?`Скачиваю ${update.version} — ${update.doneMb||0} из ${update.totalMb} МБ`:'Начинаю загрузку…')
    :update.ready?`Версия ${update.version} скачана и готова к установке.`
    :`Вышла версия ${update.version}. «Обновить» — скачаю и установлю, программа перезапустится.`;
  setText($('#updateProgress'),строка);
  setHidden($('#updateBar'),!качается);
  const ширина=`${качается?процент:0}%`, полоса=$('#updateBar').firstElementChild;
  if(полоса.style.width!==ширина)полоса.style.width=ширина;
  setDisabled($('#updateNow'),Boolean(update.installing));
  setText($('#updateNow'),update.error?'Повторить':ставится?'Устанавливаю…':проверяется?'Проверяю…':качается?`Скачиваю ${процент}%`:'Обновить');
}
// Файл скачан и подпись сошлась — подменяет его сама оболочка программы.
// Если оболочка не ответила, возвращаем возможность повторить установку.
function запуститьПодмену(){
  if(ui.подменаЗапрошена)return;
  ui.подменаЗапрошена=true;
  window.location.href='vrcast://apply-update';
  ui.таймерПодмены=setTimeout(async()=>{
    try { render(await api('/api/update/apply-script',{method:'POST'})); }
    catch { ui.подменаЗапрошена=false; }
  },20000);
}
function offerUpdate(update){
  if(update?.swapReady)запуститьПодмену();
  else if(ui.подменаЗапрошена){
    clearTimeout(ui.таймерПодмены);
    ui.подменаЗапрошена=false;
  }
  if(!update?.available||!update.version)return;
  // Закрытое окно не перерисовываем на каждом опросе — его никто не видит.
  if(updateDialog.open)paintUpdateDialog(update);
  // Закрыли Escape'ом — до следующего запуска не навязываемся. Раньше окно
  // через секунду выскакивало снова, и закрыть его можно было только «Позже».
  if(updateDialog.open||updateBlocked(update.version)||ui.updateDismissed===update.version)return;
  ui.offeredVersion=update.version;
  paintUpdateDialog(update);
  updateDialog.showModal();
}
updateDialog.addEventListener('close',()=>{ if(!ui.status?.update?.installing)ui.updateDismissed=ui.offeredVersion; });
$('#updateLater').addEventListener('click',()=>{
  положить('updateSnooze',String(Date.now()+24*60*60*1000));
  updateDialog.close(); toast('Напомню завтра');
});
$('#updateSkip').addEventListener('click',()=>{
  if(ui.offeredVersion)положить('skipVersion',ui.offeredVersion);
  updateDialog.close(); toast('Эта версия пропущена');
});
$('#updateNow').addEventListener('click',async()=>{
  $('#updateNow').disabled=true;
  // Запускаем скачивание+установку. Сервер отвечает сразу (202), прогресс
  // приходит в статусе и рисуется в этом же окне; когда файл готов — сервер
  // подменяет exe и перезапускается, поэтому под конец связь оборвётся, и это
  // норма, а не сбой.
  try{ const state=await api('/api/update/apply',{method:'POST'}); render(state); paintUpdateDialog(state.update||{}); schedulePoll(0); }
  catch(error){ if(!/fetch|network|Failed|Нет связи/i.test(String(error.message)))toast(error.message,true); $('#updateNow').disabled=false; }
});

// WHEP: браузер отправляет предложение, медиасервер отвечает — и картинка идёт
// напрямую, без нарезки на куски. Не получилось — откатываемся на HLS.
async function startWebrtcPreview(url, video, monitor, key){
  let rtc=null;
  try{
    ui.rtc?.close();
    rtc=new RTCPeerConnection({iceServers:[]});
    ui.rtc=rtc;
    rtc.addTransceiver('video',{direction:'recvonly'});
    rtc.addTransceiver('audio',{direction:'recvonly'});
    const поток=new MediaStream();
    rtc.ontrack=event=>{ if(ui.rtc!==rtc||ui.previewUrl!==key)return; поток.addTrack(event.track); video.srcObject=поток; monitor.classList.add('previewing'); video.play().catch(()=>{}); };
    rtc.onconnectionstatechange=()=>{
      // Только 'failed' — это конец. 'disconnected' WebRTC часто чинит сам за
      // пару секунд; если рвать и пересобирать предпросмотр на каждом таком
      // мигании, картинка как раз и дёргается. Не починится — станет 'failed'.
      if(rtc.connectionState==='failed'&&ui.rtc===rtc){
        ui.rtc=null; ui.previewUrl='';
        if(ui.status?.running)setTimeout(()=>startPreview(ui.status),1500);
      }
    };
    const offer=await rtc.createOffer();
    await rtc.setLocalDescription(offer);
    const ответ=await fetch(url,{method:'POST',headers:{'Content-Type':'application/sdp'},body:offer.sdp,signal:AbortSignal.timeout(6000)});
    if(!ответ.ok)throw new Error(`медиасервер ответил ${ответ.status}`);
    if(!previewAllowed()||ui.previewUrl!==key){ rtc.close(); if(ui.rtc===rtc)ui.rtc=null; return; }
    await rtc.setRemoteDescription({type:'answer',sdp:await ответ.text()});
  }catch(error){
    // Закрываем только своё соединение. Устаревшее рукопожатие (источник
    // сменили, глаз перещёлкнули) раньше закрывало уже новое и на минуту
    // запрещало WebRTC.
    rtc?.close();
    if(ui.previewUrl!==key||(rtc&&ui.rtc!==rtc))return;
    ui.rtc=null; ui.webrtcFailed=true;setTimeout(()=>{ui.webrtcFailed=false;},60000); ui.previewUrl='';
    console.warn('WebRTC-предпросмотр недоступен, перехожу на HLS:',error.message);
    if(ui.status)startPreview(ui.status);
  }
}

// Лимит кеша: сколько места программе разрешено занимать под скачанное видео.
$('#cacheLimit').addEventListener('change',async()=>{
  try{
    render(await saveConfig({cacheLimitGb:Number($('#cacheLimit').value)}));
    toast('Лимит сохранён');
  }catch(error){ toast(error.message,true); }
});

// ─── Настройки ──────────────────────────────────────────────────────────────
// Окно со всем редким: тема, крестик окна, кодировщик, туннель, место на
// диске и журнал. Всё это раньше занимало основной экран и мешало найти
// плейлист. Окно раскрывается и закрывается с короткой анимацией; при
// системной настройке «меньше движения» — мгновенно.
const settingsDialog=$('#settingsDialog');
const ТЕМЫ={midnight:'#03040a',minimal:'#000000','minimal-light':'#ffffff',stage:'#000000',terminal:'#101010',matrix:'#010a04',night:'#0e0c18',broadcast:'#0d0d0d',projector:'#262624'};

function применитьТему(тема){
  if(!ТЕМЫ[тема])тема='midnight';
  if(тема==='night')delete document.documentElement.dataset.theme;
  else document.documentElement.dataset.theme=тема;
  document.querySelector('meta[name="theme-color"]')?.setAttribute('content',ТЕМЫ[тема]);
  for(const group of $$('.theme-picker'))paintRadios(group,b=>b.dataset.themeChoice===тема);
  if(!['midnight','minimal','minimal-light'].includes(тема))$('#moreLook').open=true;
}
применитьТему(document.documentElement.dataset.theme||'night');
// «Цифровой дождь» для темы «Матрица». Холст маленький и рисуется 18 раз в
// секунду — нагрузки почти нет; в других темах и в свёрнутом окне стоит.
(function дождь(){
  const холст=$('#rain'); if(!холст)return;
  const ctx=холст.getContext('2d'), знаки='アイウエオカキクケコサシスセソタチツテトナニヌネノ0123456789VRCAST{}<>/=+*';
  let колонки=[], шаг=16, таймер=0;
  const размер=()=>{ холст.width=Math.ceil(innerWidth/2); холст.height=Math.ceil(innerHeight/2); колонки=Array.from({length:Math.ceil(холст.width/(шаг/2))},()=>Math.random()*-50); };
  const кадр=()=>{
    if(!колонки.length)размер();
    ctx.fillStyle='rgba(1,10,4,.16)'; ctx.fillRect(0,0,холст.width,холст.height);
    ctx.font=`${шаг/2}px JetBrains Mono, monospace`;
    колонки.forEach((y,i)=>{
      const x=i*шаг/2, ch=знаки[Math.floor(Math.random()*знаки.length)];
      ctx.fillStyle=Math.random()<.04?'#eaffef':'#00ff6a'; ctx.fillText(ch,x,y*шаг/2);
      колонки[i]=y*шаг/2>холст.height&&Math.random()>.975?0:y+1;
    });
  };
  addEventListener('resize',()=>{ if(колонки.length){clearTimeout(таймер); таймер=setTimeout(()=>{колонки=[];},200);} });
  кадрДождя=кадр;
})();

// Тема, шрифт и размер живут в настройках программы: пульт в браузере телефона берёт их оттуда.
async function сохранитьВид(поля){
  try { await api('/api/config',{method:'POST',body:JSON.stringify(поля)}); return true; }
  catch(error) { toast(error.message,true); return false; }
}
const сохранитьТему=тема=>сохранитьВид({theme:тема});
const ШРИФТЫ=['','unbounded','exo','rubik','comfortaa','serif','lora','mono','pixel'], МАСШТАБЫ=[0.9,1,1.1,1.2];
function применитьШрифт(шрифт){
  if(!ШРИФТЫ.includes(шрифт))шрифт='';
  if(шрифт)document.documentElement.dataset.font=шрифт; else delete document.documentElement.dataset.font;
  paintRadios($('.font-picker'),b=>b.dataset.fontChoice===шрифт);
  if(шрифт)$('#moreLook').open=true;
}
function применитьМасштаб(масштаб){
  масштаб=МАСШТАБЫ.includes(Number(масштаб))?Number(масштаб):1;
  document.documentElement.style.setProperty('--ui-scale',масштаб);
  if(масштаб!==1)$('#moreLook').open=true;
  paintRadios($('#uiScale'),b=>Number(b.dataset.scale)===масштаб);
}
применитьШрифт(document.documentElement.dataset.font||'');
применитьМасштаб(Number(getComputedStyle(document.documentElement).getPropertyValue('--ui-scale'))||1);
function синхронВида(config){
  if(Date.now()<=(синхронТемы.ждать||0))return;
  const шрифт=config?.uiFont??'', масштаб=Number(config?.uiScale)||1;
  if(шрифт!==(document.documentElement.dataset.font||'')){ применитьШрифт(шрифт); положить('ui-font',шрифт); }
  if(масштаб!==(Number(getComputedStyle(document.documentElement).getPropertyValue('--ui-scale'))||1)){ применитьМасштаб(масштаб); положить('ui-scale',масштаб); }
}
// Язык: «Авто» — по Windows. Выбор хранится в окне и в настройках (для пульта телефона).
function рисоватьЯзык(выбор=window.vrcastLang?.choice||'auto'){
  paintRadios($('#uiLang'),b=>b.dataset.lang===выбор);
}
рисоватьЯзык();
let выбранныйЯзык=null;
$('#uiLang').addEventListener('click',async event=>{
  const кнопка=event.target.closest('[data-lang]'); if(!кнопка)return;
  const saving=выбранныйЯзык!==null;
  выбранныйЯзык=кнопка.dataset.lang;
  рисоватьЯзык(выбранныйЯзык);
  if(saving)return;
  try {
    // Смена языка может перезагрузить страницу и потерять недавний выбор качества.
    if(!await qualitySaver.flush())return;
    while(true){
      const lang=выбранныйЯзык;
      const ok=await сохранитьВид({uiLang:lang});
      if(lang!==выбранныйЯзык)continue;
      if(ok)window.vrcastLang?.set(lang);
      return;
    }
  } finally { выбранныйЯзык=null; рисоватьЯзык(); }
});
$('.font-picker').addEventListener('click',event=>{
  const кнопка=event.target.closest('[data-font-choice]'); if(!кнопка)return;
  применитьШрифт(кнопка.dataset.fontChoice); положить('ui-font',кнопка.dataset.fontChoice);
  синхронТемы.ждать=Date.now()+4000; сохранитьВид({uiFont:кнопка.dataset.fontChoice});
});
$('#uiScale').addEventListener('click',event=>{
  const кнопка=event.target.closest('[data-scale]'); if(!кнопка)return;
  применитьМасштаб(кнопка.dataset.scale); положить('ui-scale',кнопка.dataset.scale);
  синхронТемы.ждать=Date.now()+4000; сохранитьВид({uiScale:Number(кнопка.dataset.scale)});
});
function синхронТемы(тема){
  const своя=document.documentElement.dataset.theme||'night';
  if(!тема){ if(!синхронТемы.отправлена){ синхронТемы.отправлена=true; сохранитьТему(своя); } return; }
  синхронВида(ui.status?.config);
  // Пока выбор только что сделан и ещё летит на сервер, старый статус его не откатывает.
  if(тема!==своя&&ТЕМЫ[тема]&&Date.now()>(синхронТемы.ждать||0)){ применитьТему(тема); положить('theme',тема); }
}
for(const picker of $$('.theme-picker'))picker.addEventListener('click',event=>{
  const кнопка=event.target.closest('[data-theme-choice]'); if(!кнопка)return;
  применитьТему(кнопка.dataset.themeChoice);
  положить('theme',кнопка.dataset.themeChoice);
  синхронТемы.ждать=Date.now()+4000; сохранитьТему(кнопка.dataset.themeChoice);
});

function paintCloseNote(){
  setText($('#closeActionNote'),$('#closeAction').value==='exit'
    ?'Программа закроется, эфир остановится'
    :'Эфир продолжится, значок будет у часов');
}
$('#closeAction').addEventListener('change',async()=>{
  paintCloseNote(); ui.configEditUntil=Date.now()+2500;
  try{ render(await saveConfig({closeToTray:$('#closeAction').value!=='exit'})); toast($('#closeAction').value==='exit'?'Крестик закрывает программу':'Крестик прячет окно в трей'); }
  catch(error){ ui.configEditUntil=0; if(ui.status)syncConfigControls(ui.status); toast(error.message,true); }
});

// ─── Телефон ────────────────────────────────────────────────────────────────
// QR-код, адрес пульта и код. Доступ из сети включается сам, когда раздел
// открыт: без привязки по коду из сети всё равно видны только имя ПК и поток.
let phoneQrUrl='';
function clearPhone(message){
  if(phoneQrUrl)$('#phoneQr').innerHTML='';
  phoneQrUrl='';
  setText($('#phonePin'),'--- ---');
  setText($('#phoneLink'),message);
  $('#phoneLinkCopy').dataset.url='';
  setDisabled($('#phoneLinkCopy'),true);
}
async function paintPhone(open=false){
  if(!settingsDialog.open||ui.settingsSection!=='setPhone')return;
  paintPairedList();
  if(!ui.status?.config?.lanAccess){
    ui.phoneRequest=null;
    return clearPhone('Доступ с телефона выключен');
  }
  const request=ui.phoneRequest={};
  if(open)clearPhone('Проверяю адрес…');
  try{
    const [info,pin]=await Promise.all([api('/api/lan-info'),api('/api/pair/pin')]);
    if(request!==ui.phoneRequest||!settingsDialog.open||ui.settingsSection!=='setPhone')return;
    const address=(info.addresses||[])[0]||'';
    if(info.lanAccess===false)return clearPhone('Доступ с телефона выключен');
    if(!address)return clearPhone('Нет сети Wi-Fi');
    setText($('#phonePin'),`${pin.pin.slice(0,3)} ${pin.pin.slice(3)}`);
    setText($('#phoneLink'),`${address}/m`);
    $('#phoneLinkCopy').dataset.url=`${address}/m`;
    setDisabled($('#phoneLinkCopy'),false);
    const url=`${address}/m#${pin.pin}`;
    if(url!==phoneQrUrl&&typeof qrcode==='function'){
      const qr=qrcode(0,'M'); qr.addData(url); qr.make();
      $('#phoneQr').innerHTML=qr.createSvgTag({cellSize:4,margin:0,scalable:true});
      phoneQrUrl=url;
    }
  }catch(error){
    if(request!==ui.phoneRequest)return;
    clearPhone('Не удалось получить адрес');
    if(open)toast(error.message,true);
  }finally{if(request===ui.phoneRequest)ui.phoneRequest=null;}
}
$('#phoneAccess').addEventListener('change',async event=>{
  const control=event.currentTarget, lanAccess=control.value==='on';
  control.disabled=true;
  ui.phoneRequest=null;
  try{
    render(await saveConfig({lanAccess}));
    await paintPhone(true);
  }catch(error){toast(error.message,true);}
  finally{
    control.disabled=false;
    control.value=ui.status?.config?.lanAccess?'on':'off';
  }
});
setInterval(()=>{ if(ui.status?.config?.lanAccess&&!ui.phoneRequest&&settingsDialog.open&&ui.settingsSection==='setPhone')paintPhone(); },4000);
function paintPairedList(){
  const phones=ui.status?.config?.pairedPhones||[], box=$('#pairedList');
  setHidden($('#pairedEmpty'),phones.length>0); setHidden($('#phoneUnpair'),phones.length<2);
  const подпись=JSON.stringify(phones.map(p=>[p.id,p.name]));
  if(box.dataset.sig===подпись)return; box.dataset.sig=подпись; box.textContent='';
  for(const phone of phones){
    const row=document.createElement('div'); row.className='paired-row';
    const name=document.createElement('span'); name.className='paired-name'; name.textContent=phone.name; name.title=`Привязано ${new Date(phone.at).toLocaleString('ru-RU')}`;
    const rename=document.createElement('button'); rename.className='btn text small'; rename.type='button'; rename.textContent='Переименовать';
    rename.addEventListener('click',()=>{
      const input=document.createElement('input');
      input.className='paired-name'; input.maxLength=40; input.value=phone.name;
      input.setAttribute('aria-label','Имя устройства');
      const save=document.createElement('button'); save.type='button'; save.className=rename.className; save.textContent='Сохранить';
      const cancel=document.createElement('button'); cancel.type='button'; cancel.className=rename.className; cancel.textContent='Отмена';
      const close=()=>{row.replaceChildren(name,rename,remove);rename.focus();};
      cancel.addEventListener('click',close);
      input.addEventListener('keydown',event=>{
        if(event.isComposing)return;
        if(event.key==='Escape'){event.preventDefault();event.stopPropagation();if(!save.disabled)close();}
        if(event.key==='Enter'){event.preventDefault();save.click();}
      });
      save.addEventListener('click',async()=>{
        const value=input.value.trim();
        if(!value){input.focus();return;}
        if(value===phone.name)return close();
        input.disabled=save.disabled=cancel.disabled=true;
        try{
          await api('/api/pair/rename',{method:'POST',body:JSON.stringify({id:phone.id,name:value})});
          render(await api('/api/status'));
          if(input.isConnected)close();
        }catch(error){input.disabled=save.disabled=cancel.disabled=false;toast(error.message,true);input.focus();}
      });
      row.replaceChildren(input,save,cancel);input.focus();input.select();
    });
    const remove=document.createElement('button'); remove.className='btn text small danger-text'; remove.type='button'; remove.textContent='Забыть';
    remove.addEventListener('click',async()=>{ try{ await api('/api/pair/remove',{method:'POST',body:JSON.stringify({id:phone.id})}); render(await api('/api/status')); toast(`«${phone.name}» больше не управляет программой`); }catch(error){ toast(error.message,true); } });
    row.append(name,rename,remove); box.append(row);
  }
}
$('#phoneLinkCopy').addEventListener('click',async()=>{
  const url=$('#phoneLinkCopy').dataset.url;
  if(!url)return;
  const ok=await copyText(url);
  toast(ok?'Адрес пульта скопирован':'Не удалось скопировать адрес пульта',!ok);
});
$('#phonePinNew').addEventListener('click',async()=>{ try{ await api('/api/pair/pin/rotate',{method:'POST',body:'{}'}); clearPhone('Обновляю код…'); paintPhone(); toast('Код сменился'); }catch(error){ toast(error.message,true); } });
$('#phoneUnpair').addEventListener('click',async()=>{ try{ await api('/api/pair/clear',{method:'POST',body:'{}'}); render(await api('/api/status')); toast('Все устройства забыты'); }catch(error){ toast(error.message,true); } });

function paintPortNote(state){
  const running=state?.port||ui.status?.port, chosen=Number($('#portInput').value);
  setText($('#portNote'),running&&chosen&&chosen!==running
    ?`Сейчас ${running}. Переключаюсь на ${chosen}…`
    :`Сейчас ${running||4717}. Менять нужно редко: от порта считаются и быстрые ссылки`);
}
$('#portInput').addEventListener('change',async event=>{
  const input=event.currentTarget;
  if(input.disabled)return;
  const value=Number(input.value), previous=ui.status?.port||ui.status?.config?.port||4717;
  if(value===previous)return;
  input.disabled=true;
  try{
    if(!Number.isInteger(value)||value<1024||value>65400)throw new Error('Порт — число от 1024 до 65400');
    // Смена порта — отдельное действие. Черновик и отклонённое значение
    // не должны попадать в обычное сохранение настроек и запуск эфира.
    paintPortNote(ui.status);
    render(await api('/api/config',{method:'POST',body:JSON.stringify({port:value})}));
    // Сервер отвечает до смены слушателя. Если другой процесс успел занять
    // порт или он задан при запуске, программа останется на старом адресе.
    await new Promise(resolve=>setTimeout(resolve,900));
    const current=await fetch('/api/status?logs=0',{cache:'no-store',signal:AbortSignal.timeout(2000)})
      .then(response=>response.ok?response.json():null).catch(()=>null);
    if(current?.port===previous){
      render(current);
      throw new Error(`Порт не изменился. Программа работает на порту ${previous}.`);
    }
    location.href=`${location.protocol}//${location.hostname}:${value}/`;
  }catch(error){
    input.value=previous;
    paintPortNote(ui.status);
    toast(error.message,true);
  }finally{input.disabled=false;}
});


function открытьНастройки(раздел){
  if(!settingsDialog.open){
    settingsDialog.classList.remove('closing');
    settingsDialog.showModal();
  }
  показатьРаздел(typeof раздел==='string'&&document.getElementById(раздел)?раздел:(ui.settingsSection||'setNet'));
  settingsDialog.querySelector('.settings-nav [aria-current="page"]')?.focus();
}
// Справа виден только выбранный раздел: раньше всё шло одной лентой и терялось.
function показатьРаздел(id){
  ui.settingsSection=id;
  for(const раздел of $$('.settings-group'))раздел.hidden=раздел.id!==id;
  for(const кнопка of $$('.settings-nav [data-section]')){ const on=кнопка.dataset.section===id; кнопка.classList.toggle('on',on); кнопка.setAttribute('aria-current',on?'page':'false'); }
  $('#settingsBody').scrollTop=0;
  if(id==='setPhone')paintPhone(true);
}
$('.settings-nav').addEventListener('click',event=>{
  const кнопка=event.target.closest('[data-section]'); if(кнопка)показатьРаздел(кнопка.dataset.section);
});
function закрытьНастройки(сразу=false){
  if(!settingsDialog.open)return;
  if(сразу||меньшеДвижения.matches){ settingsDialog.classList.remove('closing'); settingsDialog.close(); return; }
  settingsDialog.classList.add('closing');
  // Страховка по таймеру: animationend не придёт, если окно свёрнуто.
  let таймер=0;
  const готово=()=>{ clearTimeout(таймер); settingsDialog.removeEventListener('animationend',готово); settingsDialog.classList.remove('closing'); if(settingsDialog.open)settingsDialog.close(); };
  таймер=setTimeout(готово,220);
  settingsDialog.addEventListener('animationend',готово);
}
$('#openSettings').addEventListener('click',()=>открытьНастройки());
$('#closeSettings').addEventListener('click',()=>закрытьНастройки());
settingsDialog.addEventListener('cancel',event=>{ event.preventDefault(); закрытьНастройки(); });
// Остальные окна (журнал, сервер, обновление) закрываются так же плавно, как
// настройки: их close() и Escape сначала проигрывают затухание. Раньше они
// исчезали мгновенно, и окна программы вели себя по-разному.
for(const окно of document.querySelectorAll('dialog')){
  if(окно===settingsDialog)continue;
  const закрыть=окно.close.bind(окно), показать=окно.showModal.bind(окно);
  окно.close=()=>{
    if(!окно.open||окно.classList.contains('closing'))return;
    if(меньшеДвижения.matches){ закрыть(); return; }
    окно.classList.add('closing');
    let таймер=0;
    const готово=()=>{ clearTimeout(таймер); окно.removeEventListener('animationend',готово); if(!окно.classList.contains('closing'))return; окно.classList.remove('closing'); if(окно.open)закрыть(); };
    таймер=setTimeout(готово,220);
    окно.addEventListener('animationend',готово);
  };
  // Открыли снова, пока идёт затухание, — довести закрытие мгновенно, иначе showModal упадёт.
  окно.showModal=()=>{ if(окно.classList.contains('closing')){ окно.classList.remove('closing'); закрыть(); } показать(); };
  окно.addEventListener('cancel',event=>{ event.preventDefault(); окно.close(); });
}
let настройкиНажалиНаФон=false;
settingsDialog.addEventListener('mousedown',event=>{ настройкиНажалиНаФон=(event.target===settingsDialog); });
settingsDialog.addEventListener('click',event=>{ if(event.target===settingsDialog&&настройкиНажалиНаФон)закрытьНастройки(); });

// ─── Подтверждение ──────────────────────────────────────────────────────────
// Для того, что не вернуть: очередь, сервер, сохранённый список, скачанное.
// Окно то же, что остальные, с тем же затуханием; фокус — на «Отмена», чтобы
// случайный Enter ничего не удалил. Escape, фон и «Отмена» — это «нет».
const confirmDialog=$('#confirmDialog');
let ответитьПодтверждению=null;
function подтвердить(вопрос, действие='Удалить', пояснение=''){
  ответитьПодтверждению?.(false);
  setText($('#confirmTitle'),вопрос);
  setText($('#confirmText'),пояснение); setHidden($('#confirmText'),!пояснение);
  setText($('#confirmOk'),действие);
  return new Promise(resolve=>{
    ответитьПодтверждению=resolve;
    confirmDialog.showModal();
    $('#confirmCancel').focus();
  });
}
function ответПодтверждения(да){ const ответ=ответитьПодтверждению; ответитьПодтверждению=null; ответ?.(да); }
$('#confirmOk').addEventListener('click',()=>{ ответПодтверждения(true); confirmDialog.close(); });
$('#confirmCancel').addEventListener('click',()=>{ ответПодтверждения(false); confirmDialog.close(); });
// Запоздалое close от прошлого закрытия приходит, когда окно уже открыто
// заново, — на новый вопрос оно отвечать не должно.
confirmDialog.addEventListener('close',()=>{ if(!confirmDialog.open)ответПодтверждения(false); });
let подтверждениеНажалиНаФон=false;
// Фон — только то, что снаружи рамки окна: у dialog нет внутренней обёртки,
// и event.target===confirmDialog срабатывал и на его внутренних отступах —
// промах мимо «Удалить» превращался в «Отмену».
const наФоне=event=>{ const r=confirmDialog.getBoundingClientRect(); return event.target===confirmDialog&&(event.clientX<r.left||event.clientX>r.right||event.clientY<r.top||event.clientY>r.bottom); };
confirmDialog.addEventListener('mousedown',event=>{ подтверждениеНажалиНаФон=наФоне(event); });
confirmDialog.addEventListener('click',event=>{ if(подтверждениеНажалиНаФон&&наФоне(event)){ ответПодтверждения(false); confirmDialog.close(); } });
// «1 ролик», «2 ролика», «5 роликов».
function штук(n, формы){ const d=n%10, dd=n%100; return `${n} ${формы[d===1&&dd!==11?0:d>=2&&d<=4&&(dd<12||dd>14)?1:2]}`; }
