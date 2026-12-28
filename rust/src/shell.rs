use crate::{
    Bridge, geometry::{Layout,Rect,rect,ease_in_out}, model::{Panel,Tab,string},
    painting::{Button,Frame,Role,mix},
};
use gpui::{Context,TextAlign,Window,rgb,rgba};

const HINT_TITLE:&str="В VRChat включите Untrusted URLs";
const HINT:&str="Без этого плеер в мире не откроет ссылку. Настройка своя у каждого аккаунта";

impl Bridge {
    pub fn startup_frame(&self,window:&Window,reduced:bool)->Frame{
        let mut f=Frame::new(window,"midnight","",1.);
        f.feedback=self.controls.current();
        f.hover=self.ui.hover.clone();
        f.focus=self.ui.focus.clone();
        f.keyboard=self.ui.keyboard;
        f.fill(f.window,0.,rgb(0x0e0c18));
        let font=if cfg!(windows){"Segoe UI"}else{"Golos Text"};
        if let Some(error)=self.ui.data["startupError"].as_str(){
            let r=f.window.centered(560.,195.);
            f.label(r.row(0.,21.),"Сервер не запустился",font,16.,700.,rgb(0xf4f1ff),TextAlign::Left);
            f.fill(r.row(33.,100.),8.,rgb(0x16132a));
            f.border(r.row(33.,100.),8.,1.,rgb(0x332d55));
            f.paragraph(r.row(33.,100.).inset(10.,10.),error,13.,400.,18.,rgb(0xa8a0cc),false);
            let retry=self.desktop.as_ref().is_some_and(|d|!d.commands.is_closed());
            f.button("retryStartup",r.at(0.,150.,200.,40.),"refresh","Повторить запуск",Button::Primary,retry,"");
            f.button("exitStartup",r.at(210.,150.,116.,40.),"","Закрыть",Button::Normal,true,"");
        }else{
            let r=f.window.centered(480.,86.);
            f.spinner(r.row(0.,30.).square(30.),if reduced{0.}else{self.started.elapsed().as_secs_f32().fract()},
                rgb(0x332d55),rgb(0x8f6bff));
            f.label(r.row(40.,19.),"VRCast Bridge готовится к работе",font,15.,600.,rgb(0xf4f1ff),TextAlign::Center);
            f.label(r.row(69.,17.),"Подготовка к запуску",font,14.,400.,rgb(0xa8a0cc),TextAlign::Center);
        }
        f
    }

    pub fn compose(&mut self,window:&Window,cx:&mut Context<Self>)->Frame{
        let ui=&self.ui;
        let mut f=Frame::new(window,&ui.prefs.theme,&ui.prefs.font,ui.prefs.scale);
        f.english=crate::language::english(&ui.prefs.lang);
        f.hover=ui.hover.clone();f.focus=ui.focus.clone();f.feedback=self.controls.current();f.keyboard=ui.keyboard;
        let (w,h)=(f.window.w,f.window.h);
        let mut l=Layout::new(w,h,0.);
        let (deck_x,deck_y)=deck_padding(&f,l);
        let inner=l.toolbar.w-2.*deck_x;
        let copy_room=inner-deck_indent(inner);
        let deck_height=if ui.first() && !ui.prefs.hide_hint{
            let width=copy_room-64.-help_width(&f);
            let (title,body)=hint_heights(&f,width);
            (title+4.+body).max(44.)+2.*deck_y
        }else if ui.tab==Tab::Screen{
            let (sub,_,highlight,refresh)=self.screen_description(&f,copy_room);
            let width=copy_room-32.-highlight-refresh;
            let lines=f.wrapped(&sub,width,12.,400.).len() as f32;
            (24.+lines*16.).max(44.)+2.*deck_y
        }else if ui.transport(){
            if l.short{96.}else{108.}
        }else{0.};
        l=Layout::new(w,h,deck_height);
        let banner=crate::links::changed_link(ui).is_some();
        if banner{
            let shift=53.;
            l.toolbar=l.toolbar.offset(0.,shift);
            for area in [&mut l.stage,&mut l.side,&mut l.player]{
                area.y+=shift;
                area.h=(area.h-shift).max(0.);
            }
        }
        let p=f.palette;
        f.fill(l.window,0.,p.bg);
        if ui.prefs.ambient{self.ambient.paint(&mut f,l.player);}
        for (id,r) in [("app",l.window),("topbar",l.top),("stage",l.stage),("toolbar",l.toolbar),
                       ("monitor",l.player),("side",l.side),("statusbar",l.footer)]{
            f.mark(id,r);
        }
        let (bar,side,edge)=if f.theme=="stage"{(rgba(0),rgba(0),rgba(0))}
            else if f.midnight(){(rgba(0x0608128c),rgba(0x080a166b),rgba(0xbecdff12))}
            else if f.theme=="matrix"{(rgba(0x020d06d1),rgba(0x020d06d1),p.edge)}
            else if ui.prefs.ambient{(p.bar.opacity(0.82),p.side.opacity(0.84),p.edge)}
            else{(p.bar,p.side,p.edge)};
        f.fill(l.top,0.,bar);
        f.fill(l.top.row(l.top.h-1.,1.),0.,edge);
        f.fill(l.side,0.,side);
        f.fill(l.side.left(1.),0.,edge);
        f.fill(l.footer,0.,bar);
        f.fill(l.footer.row(0.,1.),0.,edge);
        let user_scale=f.scale;
        if f.midnight(){f.backdrop=crate::menus::backdrop_progress(ui);}
        f.scale=user_scale.min(1.);
        self.topbar(&mut f,l);
        self.toolbar(&mut f,l);
        f.scale=user_scale;
        if f.midnight() && (self.ui.running() || self.preview.is_some()){
            self.ambient.monitor_light(&mut f,l.player,cx);
        }
        self.monitor(&mut f,l);
        self.deck(&mut f,l);
        self.sidebar(&mut f,l);
        if banner{crate::links::changed_banner(&self.ui,&mut f,l.window.row(l.top.bottom(),53.));}
        f.scale=user_scale.min(1.);
        let logs_width=f.button_width("Журнал",12.,500.,42.,89.);
        let logs=rect(l.footer.right()-logs_width-12.,l.footer.cy()-12.5,logs_width,26.);
        f.hit("showLogsBar",logs,Role::Button,true,"Журнал");
        if f.hover=="showLogsBar" && !f.midnight(){f.fill(logs,8.,p.raise);}
        f.symbol_text(logs,"log",16.,"Журнал",12.,500.,p.muted,p.muted);
        f.scale=user_scale;
        self.overlay(&mut f,l);
        f.backdrop=0.;
        if self.ui.notification.is_none() && self.ui.pressed.is_empty() && window.is_window_active()
            && self.ui.hover_since.is_some_and(|start|start.elapsed().as_millis()>=550)
            && let Some(hit)=f.hits.iter().rev().find(|h|h.id==f.hover && !h.tip.is_empty()){
            let text=hit.tip.clone();
            let anchor=hit.area;
            let width=(f.measure(&text,12.,400.)+22.).min(440.).min(w-16.);
            let height=(f.wrapped(&text,width-20.,12.,400.).len().min(4) as f32)*17.+12.;
            let x=(anchor.cx()-width/2.).clamp(8.,(w-width-8.).max(8.));
            let y=if anchor.bottom()+height+14.<h{anchor.bottom()+7.}else{(anchor.y-height-7.).max(6.)};
            let r=rect(x,y,width,height);
            f.shadow(r,6.,2.,9.,0.,rgba(0x00000080));
            f.plate(r,6.,p.menu,1.,p.edge_strong);
            f.paragraph(r.inset(10.,6.),&text,12.,400.,17.,p.text,false);
        }
        if let Some((text,error,_))=&self.ui.notification{
            let r=rect(0.,h-74.,w,44.).centered((f.measure(text,13.,500.)+34.).min(w-100.),42.);
            f.shadow(r,12.,8.,30.,0.,rgba(0x00000088));
            f.plate(r,12.,p.menu,1.,if *error{p.live}else{p.edge_strong});
            f.center(r.inset(12.,0.),text,13.,500.,if *error{p.live_text}else{p.text});
        }
        f
    }

    fn topbar(&self,f:&mut Frame,l:Layout){
        let p=f.palette;
        let ui=&self.ui;
        let state=&ui.status;
        let (pad,gap)=if l.narrow{(14.,12.)}else{(20.,16.)};
        let row=l.top.inset(pad,0.).offset(0.,-0.5);
        let (face,weight,spacing)=match f.theme.as_str(){
            "minimal"|"minimal-light"=>("Playfair Display",600.,-0.01),
            "terminal"=>(f.font,400.,-0.03),
            "stage"=>(f.font,500.,-0.03),
            _=>(f.font,700.,-0.01),
        };
        let brand_size=if l.narrow{34.}else{44.+f.measure_face("VRCast Bridge",face,16.,weight,spacing)};
        let brand=row.left(brand_size).centered(brand_size,34.);
        f.mark("brand",brand);
        let logo=brand.left(34.);
        f.mark("brand-mark",logo);
        if let Some(image)=&self.brand{f.stretch(logo,image.clone());}
        else{f.icon(logo,"brand",34.,rgb(0x7a52f5));}
        let running=ui.running();
        let now=if running && ui.animation_ms.is_none(){self.started.elapsed().as_secs_f32()}else{0.};
        for (i,(height,delay,duration,live_duration,alpha)) in
            [(9.,0.8,2.9,1.8,0.8),(16.,2.2,3.6,2.1,1.),(12.,1.4,3.2,1.6,0.9)].into_iter().enumerate(){
            let phase=((now+delay)/if running{live_duration}else{duration}).fract()*5.;
            let keys=[0.5,1.1,0.7,1.,0.6,0.5];
            let j=(phase as usize).min(4);
            let height=height*(keys[j]+(keys[j+1]-keys[j])*ease_in_out(phase.fract()));
            let width=(34.-18.-6.)/3.;
            f.fill(logo.at(9.+i as f32*(width+3.),22.-height,width,height),2.,rgb(0xffffff).opacity(alpha));
        }
        if !l.narrow{f.tracked(brand.skip(44.),"VRCast Bridge",face,16.,weight,p.text,TextAlign::Left,spacing);}
        let settings=row.end(36.).square(36.);
        f.button("openSettings",settings,"gear","",Button::Normal,true,"Настройки");
        let mut end=settings.x-10.;
        let screen=ui.tab==Tab::Screen;
        let other=running && state["activeKind"]!=if screen{"screen"}else{"queue"};
        if running{
            let inset=if f.theme=="stage"{21.}else{23.};
            let width=if other {44.} else {2.*inset+f.button_width("Остановить показ",15.,700.,17.,155.)};
            let stop=rect(end-width,row.cy()-22.,width,44.);
            f.hit("stopLive",stop,Role::Button,true,"Остановить показ");
            let outer=f.press("stopLive",stop,0.96);
            let heat=f.heat("stopLive");
            if f.midnight(){f.button_bg(stop,12.,heat);}
            else{f.plate(stop,12.,p.live.opacity(0.1+heat*0.08),1.,p.live.opacity(0.5));}
            let x=if other{stop.cx()-4.5}else{stop.x+inset};
            f.fill(rect(x,stop.cy()-4.5,9.,9.),4.5,p.live);
            if !other{f.text(stop.skip(inset+17.),"Остановить показ",15.,700.,p.live_text);}
            f.transform=outer;
            end=stop.x-if other{10.}else{0.};
        }
        if !running || other{
            let activating_server=ui.data["serverActivating"].is_string();
            let waiting_link=activating_server || (ui.config()["outputMode"]!="local" && state["delivery"]["ready"]!=true);
            let label=if other {if screen{"Показать экран"}else{"Показать видео"}}else if waiting_link{"Готовлю ссылку…"}else{"Показать в VRChat"};
            let width=if f.theme=="stage"{70.}else{74.}+f.control_width(label,15.,700.);
            let go=rect(end-width,row.cy()-22.,width,44.);
            let routing=["routeAuto","remoteBindAddress","tunnelProvider","outputMode","deliveryAuto"]
                .iter().any(|key|ui.pending_config.get(*key).is_some());
            let enabled=!ui.busy && !activating_server && !routing && (screen || !ui.queue().is_empty()) && (running || ui.ready());
            f.hit("goLive",go,Role::Button,enabled,if other{"Эфир не прервётся: зрители сразу увидят новый источник"}else{label});
            let b=go;
            let outer=f.press("goLive",b,0.96);
            if enabled{f.primary_bg(b,12.,f.heat("goLive"));}else{
                f.fill(b,12.,p.raise);
                if f.midnight(){f.hair(b,12.,false);}
            }
            let ink=if enabled{p.on_accent}else{p.faint};
            f.icon(b.col(21.,20.),"broadcast",20.,ink);
            let text=b.skip(49.).trim(if f.theme=="stage"{21.}else{25.});
            f.mark("goLiveLabel",text.centered(text.w,15.*f.scale));
            f.text(text.at(0.,0.,text.w+4.,text.h),label,15.,700.,ink);
            f.transform=outer;
            end=go.x;
        }
        let task=state["toolDownloads"].as_object().and_then(|o|o.values().find(|t|t["state"]=="work"));
        let retry=state["toolDownloads"]["tools"]["state"]=="error";
        let issue=if state["disk"]["low"]==true{
                let free=(state["disk"]["freeMb"].as_f64().unwrap_or_default().max(0.)/102.4).round()/10.;
                format!("Мало места на диске · {free} ГБ")
            }else if state["tools"]["ffmpeg"]==false && task.is_none(){"Нужен FFmpeg".into()}
            else if retry{"Компоненты не загружены".into()}else{String::new()};
        if !issue.is_empty(){
            let width=if l.narrow{32.}else{44.+f.measure(&issue,13.,600.)};
            let status=rect(end-10.-width,row.cy()-18.,width,36.);
            f.mark("statusPill",status);
            let tip=if retry{format!("{issue}. Нажмите, чтобы повторить загрузку")}else{issue.clone()};
            f.hit(if retry{"retryComponents"}else{"componentStatus"},status,if retry{Role::Button}else{Role::Block},true,&tip);
            f.fill(status,18.,p.live.opacity(0.12));
            let dot=status.col(if l.narrow{12.}else{14.},8.).square(8.);
            f.mark("stateDot",dot);
            f.fill(dot,4.,p.danger);
            if !l.narrow{
                let label=status.skip(30.).trim(14.);
                f.mark("systemState",label.centered(label.w,18.19*f.scale));
                f.text(label.inset(-1.,0.),&issue,13.,600.,p.live_text);
            }
            end=status.x;
        }
        let update=&state["update"];
        if update["available"]==true{
            let version=string(&update["version"],"");
            let installing=update["installing"]==true;
            let label=if !installing{format!("Обновить до {version}")}
                else if update["ready"]==true{format!("Устанавливаю {version}…")}
                else if update["percent"].as_u64().unwrap_or(0)>=100{"Проверяю…".to_owned()}
                else{format!("Скачиваю {version} — {}%",update["percent"].as_u64().unwrap_or(0))};
            let available=(end-brand.right()-gap*2.-256.).max(36.);
            let width=(30.+f.measure(&label,13.,600.)).min(available);
            let r=rect(end-width-10.,row.cy()-18.,width,36.);
            f.hit("updateButton",r,Role::Button,!installing,&label);
            let outer=f.press("updateButton",r,0.96);
            f.button_bg(r,8.,f.heat("updateButton"));
            if !f.midnight(){f.border(r,8.,1.,p.accent);}
            if width<80.{f.icon(r,"refresh",16.,p.accent_strong);}
            else{f.center(r.inset(10.,0.),&label,13.,600.,p.text);}
            f.transform=outer;
            end=r.x;
        }
        if let Some(task)=task{
            let pct=task["percent"].as_f64().unwrap_or_default().clamp(0.,100.);
            let mut label=format!("{} {pct:.0}%",string(&task["label"],"Компоненты"));
            if task["totalMb"].as_f64().is_some_and(|n|n>0.){
                label.push_str(&format!(" · {} из {} МБ",task["doneMb"],task["totalMb"]));
            }
            let available=(end-brand.right()-gap*2.-240.).max(52.);
            let width=(26.+f.measure(&label,12.,400.)).max(220.).min(available);
            let r=rect(end-width-10.,row.cy()-14.,width,28.);
            f.hit("toolProgress",r,Role::Block,true,&label);
            f.plate(r,14.,p.raise,1.,p.edge);
            if pct>0.{f.fill(r.left(r.w*(pct as f32/100.)),14.,p.accent_soft);}
            if width<120.{f.center(r,&format!("{pct:.0}%"),12.,400.,p.accent_strong);}
            else{f.text(r.inset(13.,0.),&label,12.,400.,p.accent_strong);}
            end=r.x;
        }
        let room=rect(brand.right()+gap,row.cy()-20.,(end-gap-brand.right()-gap).max(0.),40.);
        let bar=room.centered(room.w.min(720.),40.);
        f.mark("linkbar",bar);
        f.glass(bar,11.);
        let delivery=&state["delivery"];
        let ready=delivery["friendsCanSee"]==true;
        let recovering=delivery["tunnel"]["state"]=="recovering";
        let waiting=recovering || !ready && ((delivery["mode"]!="local" && matches!(delivery["phase"].as_str(),Some("preparing"|"verifying"))) ||
            string(&delivery["friendsReason"],"").starts_with("Проверяю") || string(&delivery["friendsReason"],"").starts_with("Поднимаю"));
        let (label,color,dot,bg,width)=if recovering {("Восстанавливаю ссылку…",p.soft,p.faint,rgba(0x9eacff0a),168.)}
            else if ready{("Друзья видят",p.ok_text,p.ok,p.ok.opacity(0.11),89.)}
            else if waiting{("Готовлю ссылку…",p.soft,p.faint,rgba(0x9eacff0a),117.)}
            else{("Только вы — исправить",p.cue,p.cue,p.cue.opacity(0.12),147.)};
        let width=f.button_width(label,13.,600.,0.,width);
        let pill=bar.inset(4.,4.).end((width+60.).min((bar.w-84.).max(32.)));
        f.hit("deliveryButton",pill,Role::Button,true,"Кто видит ссылку");
        f.plate(pill,8.,bg,1.,if f.midnight(){rgba(0)}else{p.edge});
        if f.midnight(){f.hair(pill,8.,f.hover=="deliveryButton");}
        let dot_rect=pill.col(11.,8.).square(8.);
        f.mark("deliveryDot",dot_rect);
        f.fill(dot_rect,4.,dot);
        let label_rect=pill.skip(27.).trim(33.);
        f.mark("deliveryLabel",label_rect.centered(label_rect.w,13.*f.scale));
        f.text(label_rect.left(label_rect.w+2.),label,13.,600.,color);
        f.icon(pill.col(pill.w-25.,14.),"chevron",14.,p.muted);
        let copy=rect(pill.x-36.,pill.y,32.,32.);
        f.button("copyUrl",copy,"copy","",Button::Plain,!ui.link().is_empty(),"Скопировать ссылку");
        f.icon(bar.col(14.,16.),"link",16.,p.accent_strong);
        let url=if ui.link().is_empty(){if delivery["phase"]=="failed"{"Ссылка пока недоступна"}else{"Подготовка ссылки…"}}else{ui.link()};
        let link=bar.skip(38.).left((copy.x-bar.x-52.).max(0.));
        let label_width=(url.chars().count() as f32*7.8*f.scale).min(link.w);
        let line_height=(17.*f.scale).ceil();
        let line=link.centered(link.w,line_height);
        f.mark("playbackUrl",line.left(label_width));
        f.label(line,url,"JetBrains Mono",13.,500.,p.text,TextAlign::Left);
    }

    fn toolbar(&self,f:&mut Frame,l:Layout){
        let p=f.palette;
        let perf=&self.ui.status["performance"];
        let active=if self.ui.running(){&perf["outputProfile"]}else{&perf["desiredProfile"]};
        let q=self.ui.quality();
        let label=format!("{} · {}",string(&active["quality"],&format!("{}p",q.height)),active["fps"].as_u64().unwrap_or(q.fps));
        let small=l.narrow || (l.window.w<=1400. && self.ui.running() && self.checks.visible());
        let extra=if small{0.}else{f.control_width("Качество",13.,500.)+8.};
        let width=f.control_width(&label,13.,600.)+extra+52.;
        let reserved=if !self.ui.running(){8.}else if self.checks.visible(){104.}else{56.};
        let room=l.toolbar.w-width-reserved;
        let tab_width=|name,tab|f.control_width(name,14.,if self.ui.tab==tab{600.}else{500.});
        let video=tab_width("Видео",Tab::Queue);
        let screen=tab_width("Экран",Tab::Screen);
        let with_icons=video+screen+122.<=room;
        let icons_only=video+screen+58.>room;
        let tab=|label:f32|if icons_only{40.}else{label+if with_icons{56.}else{24.}};
        let (video,screen)=(tab(video),tab(screen));
        let size=video+screen+10.;
        let tabs=l.toolbar.left(size).centered(size,40.);
        f.mark("tabs",tabs);
        f.plate(tabs,11.,p.surface,1.,p.edge);
        for (id,icon,label,tab,x,w) in [("queueTab","note","Видео",Tab::Queue,4.,video),
            ("screenTab","display","Экран",Tab::Screen,video+6.,screen)]{
            let b=tabs.at(x,4.,w,32.);
            f.hit(id,b,Role::Button,true,label);
            let outer=f.press(id,b,0.96);
            let active=self.ui.tab==tab;
            if active{f.fill(b,8.,p.sel);}
            let color=if active{p.text}else{mix(p.muted,p.text,f.heat(id))};
            let ink=if active{p.accent_strong}else{color};
            let weight=if active{600.}else{500.};
            if icons_only{f.icon(b,icon,16.,ink);}
            else if with_icons{f.symbol_text(b,icon,16.,label,14.,weight,color,ink);}
            else{f.center(b,label,14.,weight,color);}
            f.transform=outer;
        }
        let b=l.toolbar.end(width).centered(width,40.);
        f.hit("playerSettings",b,Role::Button,true,"Что уходит в эфир");
        let outer=f.press("playerSettings",b,0.96);
        f.button_bg(b,10.,f.heat("playerSettings"));
        if !small{f.text(b.col(15.,extra),"Качество",13.,500.,p.muted);}
        let text=b.skip(15.+extra).trim(37.);
        f.mark("qualityLabel",text.centered(text.w,13.*f.scale));
        f.text(text.at(0.,0.,text.w+3.,text.h),&label,13.,600.,p.text);
        f.icon(b.col(width-29.,14.),"chevron",14.,p.muted);
        f.transform=outer;
        self.check_toggle(f,l,b,tabs.right());
        if self.ui.running(){
            let right=f.marks.get("checkChip").map_or(b.x,|r|r.x)-8.;
            let available=right-tabs.right()-8.;
            let (mut text,tip)=("Перезапустить видео","Перезапустить видео без смены ссылки и очереди");
            let mut width=48.+f.measure(text,13.,500.);
            if width>available{
                text="Перезапустить";
                width=48.+f.measure(text,13.,500.);
            }
            if width>available { text=""; width=40.; }
            let recover=rect(right-width,l.toolbar.cy()-20.,width,40.);
            f.button("recoverVideo",recover,"refresh",text,Button::Normal,!self.ui.busy,tip);
        }
    }

    fn monitor(&mut self,f:&mut Frame,l:Layout){
        let p=f.palette;
        let r=l.player;
        let ui=&self.ui;
        let idle=!ui.running() && self.preview.is_none();
        f.fill(r,16.,match (f.midnight(),idle){
            (true,true)=>rgba(0x02030a73),(true,false)=>rgb(0x010207),
            (false,true)=>p.bg,(false,false)=>rgb(0),
        });
        if ui.first(){
            f.mark("firstRun",r);
            let light=f.theme=="minimal-light";
            f.dashed(r,16.,if light{p.bg}else{mix(rgb(0),p.bg,0.70)},if light{p.edge}else{p.edge_strong});
            let width=(r.w-50.).clamp(0.,620.);
            // A work area smaller than the normal window minimum can leave
            // very little height after the first-use hint and link banner.
            let compact=(l.window.w<980. || l.window.h<640.) && r.h<274.*f.scale;
            let font_size=if compact{20.}else{24.};
            let (face,weight,spacing)=match f.theme.as_str(){
                "minimal"|"minimal-light"=>("Playfair Display",600.,-0.01),
                "terminal"=>(f.font,400.,-0.03),
                _=>(f.font,700.,-0.01),
            };
            let line_height=font_size*1.25*f.scale;
            let title_text="Вставьте ссылку или перетащите файл";
            #[cfg(feature="qa")]
            {
                let text=crate::language::translate(title_text,f.english);
                let advance=f.measure_face(&text,face,font_size,weight,spacing);
                f.mark("headingAdvance",rect(0.,0.,advance,line_height));
                let heading=f.line(&text,face,font_size,weight,p.text);
                f.mark("headingMetrics",rect(0.,0.,f32::from(heading.ascent),f32::from(heading.descent)));
            }
            let title_width=if compact{width.min((r.w-92.).max(1.))}else{width};
            let lines=f.wrap_face(title_text,title_width,face,font_size,weight,spacing);
            let mut title_height=line_height*lines.len().max(1) as f32;
            let tile_height=74.+37.8*f.scale;
            let gap=if compact{8.}else{18.};
            let form_height=if compact && r.h<190.{40.}else{48.};
            let inline=compact && title_height+form_height+2.*gap+tile_height+12.>r.h;
            let tile_height=if inline{44.}else{tile_height};
            // In the smallest viewport keep all three primary actions
            // reachable even if the heading must use one line.
            let brief=inline && title_height+form_height+2.*gap+tile_height+8.>r.h;
            if brief{title_height=(r.h-form_height-2.*gap-tile_height-8.).clamp(0.,line_height);}
            let hero=r.centered(width,title_height+gap+form_height+gap+tile_height);
            f.mark("dropHero",hero);
            let title=hero.row(0.,title_height);
            f.mark("H1",title);
            if brief{
                if title_height>=16.{f.center(title.centered(title_width,title_height),title_text,14.,weight,p.text);}
            }else{
                for (i,line) in lines.iter().enumerate(){
                    f.tracked(title.row(i as f32*line_height,line_height),line,face,font_size,weight,p.text,TextAlign::Center,spacing);
                }
            }
            let form=hero.row(title_height+gap,form_height);
            f.mark("heroForm",form);
            let submit=form.end(46.+f.control_width("Добавить",15.,500.));
            self.inputs.entry("heroUrl".into()).or_default().paint(f,"heroUrl",form.trim(submit.w+8.),"Ссылка на видео, плейлист или аниме",15.);
            f.hit("heroAdd",submit,Role::Button,true,"Добавить");
            let outer=f.press("heroAdd",submit,0.96);
            let heat=f.heat("heroAdd");
            f.button_bg(submit,12.,heat);
            f.center(submit,"Добавить",15.,500.,mix(p.soft,p.text,heat));
            f.transform=outer;
            let tiles=hero.row(title_height+gap*2.+form_height,tile_height);
            f.mark("hero-tiles",tiles);
            let tile_width=(tiles.w-12.)/2.;
            for (id,tile,icon,title,sub) in [
                ("tileFile",tiles.left(tile_width),"folder-plus","Файл","Видео или звук с компьютера"),
                ("tileScreen",tiles.end(tile_width),"display","Экран","Монитор или окно программы")
            ]{
                f.hit(id,tile,Role::Button,true,sub);
                let r=tile;
                let outer=f.press(id,r,0.96);
                let heat=f.heat(id);
                f.dashed(r,14.,p.surface.opacity(heat),mix(p.edge_strong,p.accent_line,heat));
                if inline{
                    f.symbol_text(r,icon,20.,title,15.,600.,p.text,p.accent_strong);
                }else{
                    f.icon(r.row(19.,24.),icon,24.,p.accent_strong);
                    f.center(r.row(49.,21.*f.scale),title,15.,600.,p.text);
                    f.center(r.row(55.+21.*f.scale,16.8*f.scale),sub,12.,400.,p.muted);
                }
                f.transform=outer;
            }
        }else if let Some(image)=&self.preview{
            f.image(r,16.,image.clone(),false);
        }else{
            let background=self.desktop.as_ref().is_some_and(|d|!d.view.borrow().active);
            self.placeholder(f,r,background);
        }
        if idle && !ui.first(){f.border(r,16.,1.,p.edge);}
        if f.midnight(){f.border(r,16.,1.,rgba(0xc4d4ff1a));}
        if ui.running(){f.border(r,16.,2.,p.live);}
        let eye=r.at(r.w-42.,16.,26.,26.);
        let preview=ui.prefs.preview;
        f.hit("previewToggle",eye,Role::Button,true,if preview{"Выключить предпросмотр — разгрузит процессор"}else{"Включить предпросмотр"});
        f.fill(eye,7.,p.shade);
        f.icon(eye,if preview{"eye"}else{"eye-off"},16.,if preview{p.soft}else{p.cue});
        if preview && (ui.running()||!ui.local_preview.is_empty()){
            let sound=eye.offset(-34.,0.);
            f.hit("previewMute",sound,Role::Button,true,"Звук предпросмотра");
            f.fill(sound,7.,p.shade);
            f.icon(sound,if ui.prefs.muted{"mute"}else{"sound"},16.,p.soft);
        }
        if let Some((text,severe,action))=health(&ui.status){
            let right=eye.x-if preview && ui.running(){42.}else{8.};
            let width=(f.control_width(&text,12.,600.)+32.).min(520.).min(l.window.w*0.62);
            let width=width.min((right-r.x-16.).max(0.));
            let chip=rect(right-width,eye.y,width,26.);
            let color=if severe{p.live_text}else{p.cue};
            let details=&ui.status["performance"]["quality"];
            let tip=format!("{text}\nФризов {} на {} с всего",details["freezes"].as_u64().unwrap_or(0),details["freezeSeconds"].as_f64().unwrap_or(0.));
            f.hit("healthChip",chip,Role::Button,action,&tip);
            f.fill(chip,7.,p.shade);
            f.fill(chip.col(10.,6.).square(6.),3.,color);
            let label=chip.skip(22.).trim(10.);
            f.mark("healthChipText",label.centered(label.w,12.*f.scale));
            f.text(label.left(label.w+2.),&text,12.,600.,color);
        }
    }

    fn placeholder(&self,f:&mut Frame,r:Rect,background:bool){
        let p=f.palette;
        let screen=self.ui.tab==Tab::Screen;
        let (icon,title,sub,action)=if self.ui.prefs.preview && background{
            ("eye-off","Предпросмотр на паузе",if self.ui.running(){"Показ идёт — картинка вернётся, когда откроете окно"}else{"Окно не в фокусе — так не тратится процессор"},"")
        }else if self.ui.running() && !self.ui.prefs.preview{
            ("eye-off","Показ идёт","Картинка в окне выключена — так не тратится процессор","Включить")
        }else if self.ui.running(){
            ("broadcast","Показ идёт","Картинка появится через пару секунд","")
        }else if screen && !self.ui.prefs.preview{
            ("eye-off","Предпросмотр выключен","Так окно не тратит процессор","Включить")
        }else if screen{
            ("display","Выберите экран или окно","","")
        }else{("broadcast","Выберите видео","Нажмите на ролик справа","")};
        let standard=!f.english && f.font=="Golos Text" && f.scale==1.;
        let title_width=match title{
            "Предпросмотр выключен" if standard=>202.66,
            "Выберите видео" if standard=>130.36,
            "Показ идёт" if standard=>89.56,
            _=>f.measure(title,16.,600.),
        };
        let sub_width=if standard && sub=="Картинка в окне выключена — так не тратится процессор"{369.14}
            else if standard && sub=="Нажмите на ролик справа"{167.31}
            else{f.measure(sub,13.,400.)};
        let width=(r.w-48.).max(1.).min(title_width.max(sub_width.min(420.)).max(56.));
        let line_height=19.5*f.scale;
        let sub_h=if sub.is_empty(){0.}else if sub_width<=width+0.5{line_height}else{line_height*f.wrapped(sub,width,13.,400.).len() as f32};
        let sub_y=64.+22.39*f.scale+if sub.is_empty(){0.}else{8.};
        let row=r.centered(width,sub_y+sub_h+if action.is_empty(){0.}else{46.});
        f.mark("monitorPlaceholder",row.inset(-24.,-24.));
        let tile=row.row(0.,56.).square(56.);
        f.mark("monitorPlaceholderIcon",tile);
        f.fill(tile,16.,p.raise);
        f.icon(tile,icon,24.,p.accent_strong);
        let heading=row.row(64.,22.39*f.scale);
        f.mark("monitorPlaceholderTitle",heading.centered(title_width,heading.h));
        f.center(heading.inset(-4.,0.),title,16.,600.,p.text);
        if !sub.is_empty(){
            let text=row.row(sub_y,sub_h).centered(sub_width.min(width),sub_h);
            f.mark("monitorPlaceholderText",text);
            f.paragraph(text.inset(-4.,0.),sub,13.,400.,line_height,p.muted,true);
        }
        if !action.is_empty(){
            let button_width=(22.+f.control_width(action,13.,500.)).min((r.w-16.).max(1.));
            let b=row.row(sub_y+sub_h+14.,32.).centered(button_width,32.);
            f.button("monitorPlaceholderAction",b,"",action,Button::Normal,true,"");
        }
    }

    fn deck(&self,f:&mut Frame,l:Layout){
        let p=f.palette;
        if !l.deck.visible(){return;}
        if f.midnight(){
            f.shadow(l.deck,16.,30.,60.,-30.,rgba(0x000000cc));
            f.fill(l.deck,16.,crate::painting::gradient(rgba(0x0e1122e6),rgba(0x080a16e6)));
            f.hair(l.deck,16.,false);
        }else if f.theme=="terminal"{
            f.palette.text=rgb(0x101010);f.palette.soft=rgb(0x2b2b2b);f.palette.muted=rgb(0x5d5d5d);
            f.palette.edge=rgb(0xcfcfcf);f.palette.raise=rgb(0xe1e1e1);f.palette.sel=rgb(0xd6d6d6);
            f.palette.accent=rgb(0x101010);f.palette.accent_strong=rgb(0x101010);f.palette.surface=rgb(0xeeeeee);
            f.fill(l.deck,4.,f.palette.surface);
        }else if f.theme=="matrix"{f.plate(l.deck,16.,rgba(0x03140adb),1.,p.edge);}
        else if f.theme!="stage"{f.glass(l.deck,16.);}
        self.deck_content(f,l);
        f.palette=p;
    }

    fn screen_description(&self,f:&Frame,room:f32)->(String,&'static str,f32,f32){
        let window=self.ui.config()["captureMode"]=="window";
        let (_,audio)=self.capture_labels();
        let sub=if window{format!("{audio} · чужие окна поверх него в кадр не попадут")}else{audio.to_string()};
        let label=if window{"Подсветить окно"}else{"Подсветить"};
        let default=!cfg!(windows) && !f.english && f.font=="Golos Text" && f.scale==1.;
        let highlight=if default{if window{166.}else{131.}}else{54.+f.measure(label,13.,500.)};
        let refresh=if default{151.}else{54.+f.measure("Обновить кадр",13.,500.)};
        if f.window.w<980. && room-highlight-refresh-32.<150. {
            return (sub,label,40.,40.);
        }
        (sub,label,highlight,refresh)
    }

    fn deck_content(&self,f:&mut Frame,l:Layout){
        let p=f.palette;
        let (x,y)=deck_padding(f,l);
        let r=l.deck.inset(x,y);
        if self.ui.transport(){self.transport(f,r,l);return;}
        let screen=self.ui.tab==Tab::Screen;
        f.mark(if screen{"screenDeck"}else{"hintDeck"},l.deck);
        let indent=deck_indent(r.w);
        if indent>0. {
            let tile=r.left(44.).square(44.);
            f.fill(tile,10.,p.raise);
            f.icon(tile,if screen{"display"}else{"link"},20.,p.accent_strong);
        }
        let help=help_width(f);
        if screen{
            let (title,_)=self.capture_labels();
            let (sub,label,highlight,refresh)=self.screen_description(f,r.w-indent);
            let copy=r.skip(indent).trim(highlight+refresh+32.);
            let height=f.wrapped(&sub,copy.w,12.,400.).len() as f32*16.;
            let text=copy.centered(copy.w,24.+height);
            f.mark("deck-copy",text);
            f.mark("captureTitle",text.row(0.,20.));
            f.text(text.row(0.,20.),&title,15.,600.,p.text);
            f.mark("captureSub",text.row(24.,height));
            f.paragraph(text.row(24.,height),&sub,12.,400.,16.,p.muted,false);
            let action=|s|if refresh==40.{("",s)}else{(s,"")};
            let (text,tip)=action(label);
            f.button("highlightSource",r.trim(refresh+16.).end(highlight).centered(highlight,36.),"target",text,Button::Normal,true,tip);
            let (text,tip)=action("Обновить кадр");
            f.button("refreshPreview",r.end(refresh).centered(refresh,36.),"refresh",text,Button::Normal,true,tip);
        }else{
            let copy=r.skip(indent).trim(help+64.);
            let (title,body)=hint_heights(f,copy.w);
            let text=copy.centered(copy.w,title+4.+body);
            f.mark("deck-copy",text);
            f.paragraph(text.row(0.,title),HINT_TITLE,15.,600.,20.,p.text,false);
            f.paragraph(text.row(title+4.,body),HINT,12.,400.,16.,p.muted,false);
            f.button("untrustedHelp",r.col(r.w-48.-help,help).centered(help,36.),"","Как включить",Button::Normal,true,"");
            f.button("untrustedClose",r.end(32.).square(32.),"close","",Button::Plain,true,"Больше не показывать");
        }
    }

    fn sidebar(&mut self,f:&mut Frame,l:Layout){
        let p=f.palette;
        let user_scale=f.scale;
        f.scale=user_scale.min(1.);
        let panel=l.side.skip(1.);
        let head=panel.row(0.,l.side_head);
        // The tall header in the reference has 14px above and 12px
        // below its contents. All children share that same centerline.
        let aligned=head.offset(0.,if l.short{0.}else{1.});
        if self.ui.tab==Tab::Screen{
            f.mark("screenPanel",panel);
            f.text(aligned.inset(20.,0.),"Что показывать",18.,700.,p.text);
            f.scale=user_scale;
            self.screen_controls(f,panel.row(head.h,panel.h-head.h));
            return;
        }
        f.mark("queuePanel",panel);
        let collections=&self.ui.status["collections"];
        let active=collections["collections"].as_array().and_then(|list|list.iter().find(|c|c["id"]==collections["active"]).or(list.first()));
        let title=active.map(|c|string(&c["name"],"Очередь")).unwrap_or("Очередь");
        // The name is user content (translate=no), even when it happens to
        // match a translated command. Use the actual face and weight.
        let multiple=collections["collections"].as_array().is_some_and(|c|c.len()>1);
        let weight=if multiple{700.}else{600.};
        let width=(70.+f.control_face_width(title,f.font,16.,weight)).min(head.w-145.);
        let b=aligned.skip(14.).left(width).centered(width,40.);
        f.hit("collectionButton",b,Role::Button,true,"Коллекции");
        if f.hover=="collectionButton"||self.ui.panel==Panel::Collections || multiple{
            f.plate(b,10.,p.surface,1.,p.edge);
        }
        f.icon(b.col(13.,16.),"folder",16.,if multiple{p.accent_strong}else{p.muted});
        f.icon(b.col(b.w-25.,14.),"chevron",14.,p.muted);
        let label=b.skip(37.).trim(33.);
        f.mark("collectionName",label.centered(label.w,22.4*f.scale));
        f.verbatim(label.at(0.,0.,label.w+2.,label.h),title,f.font,16.,weight,
            if multiple{p.text}else{p.soft},TextAlign::Left);
        let mut list=panel.row(head.h,panel.h-head.h);
        if !self.ui.first(){
            let pick_width=if f.english || f.scale!=1.{46.+f.measure("Файлы",13.,500.)}else{90.};
            f.button("pickLocal",aligned.trim(12.).end(pick_width).centered(pick_width,32.),"folder-plus","Файлы",Button::Plain,true,"Выбрать файлы — или просто перетащите их в окно");
            f.scale=user_scale;
            let row=list.row(0.,40.).inset(20.,0.);
            f.mark("addForm",row);
            let add_width=if f.english || f.scale!=1.{34.+f.measure("Добавить",14.,500.)}else{100.};
            self.inputs.entry("mediaUrl".into()).or_default().paint(f,"mediaUrl",row.trim(add_width+8.),"Ссылка на видео",14.);
            f.button("addButton",row.end(add_width),"","Добавить",Button::Normal,true,"");
            list=list.row(57.,list.h-57.);
        }
        f.scale=user_scale;
        f.mark("queueList",list);
        if self.ui.queue().is_empty(){
            let r=list.inset(20.,20.);
            f.mark("queue-empty",r);
            f.dashed(r,16.,rgba(0),p.edge_strong);
            let tile=r.square(56.).offset(0.,-27.);
            f.fill(tile,16.,p.raise);
            f.icon(tile,"note",20.,p.accent_strong);
            f.paragraph(r.centered((r.w-50.).min(260.),40.).offset(0.,35.),"Ролики из ссылок и файлов встанут сюда по порядку",13.,400.,20.,p.muted,true);
        }else{
            self.queue_rows(f,list);
        }
    }
}

// The measured height and the painted rows must use the same content width.
fn deck_padding(f:&Frame,l:Layout)->(f32,f32){
    (if f.theme=="stage"{5.}else if l.short{17.}else{21.},if l.short{13.}else{17.})
}
fn deck_indent(inner:f32)->f32{if inner<495.{0.}else{60.}}

fn help_width(f:&Frame)->f32{
    if !cfg!(windows) && !f.english && f.font=="Golos Text" && f.scale==1.{119.}
    else{30.+f.control_width("Как включить",13.,500.)}
}

fn hint_heights(f:&Frame,width:f32)->(f32,f32){
    let rows=|s,size,weight|f.wrapped(s,width,size,weight).len() as f32;
    (20.*rows(HINT_TITLE,15.,600.),16.*rows(HINT,12.,400.))
}

// Show one actionable diagnosis, preserving the release's order. A backlog
// or an unverified route must not be hidden behind a generic startup message.
fn health(state:&serde_json::Value)->Option<(String,bool,bool)>{
    if state["running"]!=true{return None;}
    let remote=&state["rtsp"]["remote"];
    let perf=&state["performance"];
    let profile=&perf["outputProfile"];
    let output=string(&state["config"]["outputMode"],"local");
    let vpn=string(&state["network"]["vpn"],"");
    let speed=state["tunnel"]["metrics"]["throughputMbps"].as_f64().unwrap_or_default();
    let lag=perf["remoteBacklogSec"].as_f64().unwrap_or_default();
    let ratio=perf["realtimeRatio"].as_f64().unwrap_or_default();
    let ready=state["stream"]["ready"]==true || state["stream"]["serving"]==true;
    let bad=|s:&str|Some((s.to_owned(),true,false));
    let warning=|s:&str|Some((s.to_owned(),false,false));
    if state["stream"]["state"]=="stalled"{return bad("Не успевает — снизьте качество");}
    if output=="remote" && remote["configured"]==true && remote["reachable"]==false{return bad("Сервер не отвечает");}
    if output=="remote" && remote["channelRejected"]==true{return bad("Сервер принимает только постоянную ссылку");}
    if output=="tunnel" && state["tunnel"]["serves"]==false{
        let error=string(&state["tunnel"]["error"],"");
        return bad(if error.is_empty(){"Ссылка не отдаёт поток"}else{error});
    }
    if output=="remote" && perf["events"].as_array().is_some_and(|events|events.iter().any(|e|e["kind"]=="remote-congestion" &&
        e["at"].as_i64().is_some_and(|ms|(0..15000).contains(&(chrono::Utc::now().timestamp_millis().saturating_sub(ms)))))){
        if perf["remoteRateLimited"]!=true{return warning("Канал до сервера перегружен — снизьте битрейт");}
        if perf["pendingProfile"]==true{return warning("Канал до сервера перегружен — снижаю битрейт");}
        return warning("Свой сервер не успевал — битрейт снижен автоматически");
    }
    if output=="remote" && lag>=1.{return warning(&format!("Свой сервер отстаёт на {lag:.1} с").replace('.',","));}
    if perf["quality"]["fpsLimited"]==true && profile["fps"]==30 && perf["hardware"]==false {
        return warning("Процессор загружен — временно 30 к/с");
    }
    if state["config"]["encoderMode"]!="cpu" && perf["hardware"]==false
        && (profile["quality"]=="1080p" || profile["fps"].as_u64().unwrap_or(0)>30){
        return bad("Видеокарта не кодирует — поставьте 720p и 30 кадров");
    }
    if output=="tunnel" && speed>0. && speed<1.2{return warning(&format!("Туннель медленный (~{speed} Мбит/с) — нужен свой сервер").replace('.',","));}
    if output!="local" && state["network"]["route"]=="vpn" && !vpn.is_empty(){
        return Some((format!("Поток идёт через VPN ({vpn}) — нажмите, чтобы обойти"),false,true));
    }
    if ready && ratio>0. && ratio<0.97{return warning(&format!("Отстаёт на {:.0}%",(1.-ratio)*100.));}
    if state["playback"]["buffering"]==true{return warning("Загружаю видео");}
    if !ready{return warning("Запускаю показ");}
    None
}

#[test]
fn health_distinguishes_manual_cpu_and_rate_protection_from_failures(){
    let mut state=serde_json::json!({
        "running":true,"config":{"outputMode":"local","encoderMode":"cpu"},
        "stream":{"ready":true},
        "performance":{"hardware":false,"outputProfile":{"quality":"1080p","fps":60},
            "events":[{"kind":"remote-congestion","at":chrono::Utc::now().timestamp_millis()}]}
    });
    assert_eq!(health(&state),None);
    state["config"]["outputMode"]="remote".into();
    assert_eq!(health(&state).unwrap().0,"Канал до сервера перегружен — снизьте битрейт");
    state["performance"]["remoteRateLimited"]=true.into();
    state["performance"]["pendingProfile"]=true.into();
    assert_eq!(health(&state).unwrap().0,"Канал до сервера перегружен — снижаю битрейт");
    state["performance"]["pendingProfile"]=false.into();
    assert_eq!(health(&state).unwrap().0,"Свой сервер не успевал — битрейт снижен автоматически");
    state["config"]["outputMode"]="tunnel".into();
    assert_eq!(health(&state),None);
    state["performance"]["quality"]["fpsLimited"]=true.into();
    state["performance"]["outputProfile"]["fps"]=30.into();
    assert_eq!(health(&state).unwrap().0,"Процессор загружен — временно 30 к/с");
}

#[test]
fn health_prioritizes_remote_link_failures_over_buffering(){
    let mut state=serde_json::json!({
        "running":true,
        "config":{"outputMode":"remote"},
        "stream":{"ready":true},
        "playback":{"buffering":true},
        "rtsp":{"remote":{"configured":true,"reachable":false}}
    });
    assert_eq!(health(&state),Some(("Сервер не отвечает".to_owned(),true,false)));

    state["rtsp"]["remote"]["reachable"]=true.into();
    state["rtsp"]["remote"]["channelRejected"]=true.into();
    assert_eq!(health(&state),Some(("Сервер принимает только постоянную ссылку".to_owned(),true,false)));

    state["stream"]["state"]="stalled".into();
    assert_eq!(health(&state),Some(("Не успевает — снизьте качество".to_owned(),true,false)));
}
