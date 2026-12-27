use crate::{
    Bridge,edit::Edit,geometry::Rect,model::{Panel,string},painting::{Button,Frame,Role,mix},
};
use gpui::{TextAlign,rgb,rgba};

pub const SECTIONS:[(&str,&str,&str);6]=[
    ("setNet","link","Ссылки и серверы"),("setLook","palette","Оформление"),
    ("setPhone","phone","Телефон"),("setDisk","folder","Скачанные видео"),
    ("setApp","gear","Программа"),("setHelp","help","Помощь")
];
pub const THEMES:[(&str,&str);9]=[
    ("midnight","Полночь"),("minimal-light","Минимализм светлая"),("minimal","Минимализм"),
    ("stage","Сцена"),("terminal","Терминал"),("matrix","Матрица"),
    ("night","Ночной мир"),("broadcast","Эфирная"),("projector","Глина"),
];
pub const PRIMARY_THEME_COUNT:usize=3;
pub const FONTS:[(&str,&str);9]=[
    ("","Как в теме"),("unbounded","Unbounded"),("exo","Exo 2"),("rubik","Rubik"),
    ("comfortaa","Comfortaa"),("serif","Playfair"),("lora","Lora"),("mono","JetBrains Mono"),("pixel","VT323")
];

impl Frame{
    fn help_step(&mut self,area:Rect,index:usize,title:&str,body:&str)->f32{
        let p=self.palette;
        let h=20.15*self.scale;
        self.label(area.row(0.,h).left(16.),&format!("{index}."),self.font,13.,400.,p.muted,TextAlign::Right);
        let text=area.skip(20.);
        let mut y=0.;
        let mut x=0.;
        for (part,weight,color) in [(title,600.,p.text),(body,400.,p.muted)]{
            let translated=crate::language::translate(part,self.english);
            let mut line=String::new();
            for word in translated.split_whitespace(){
                let next=if line.is_empty(){word.to_owned()}else{format!("{line} {word}")};
                if self.measure(&next,13.,weight)>text.w-x && (!line.is_empty() || x>0.){
                    if !line.is_empty(){
                        self.verbatim(text.row(y,h).skip(x),&line,self.font,13.,weight,color,TextAlign::Left);
                    }
                    x=0.;
                    y+=h;
                    line=word.to_owned();
                }else{line=next;}
            }
            if !line.is_empty(){
                self.verbatim(text.row(y,h).skip(x),&line,self.font,13.,weight,color,TextAlign::Left);
                x+=self.measure(&line,13.,weight)+self.measure(" ",13.,400.);
            }
        }
        self.mark(&format!("help:{index}"),text.row(0.,y+h));
        y+h
    }

    // The original inline controls use 12 px of padding on each side.
    // Measure the selected weight too: Windows and X11 differ in how
    // fractional advances are rounded. Leave room for the description at
    // large text sizes, including when a translated label is much longer.
    fn choice_widths<const N:usize>(&self,area:Rect,items:&[(&str,&str);N],selected:&str,initial:[f32;N])->(f32,[f32;N]){
        // The Russian selector keeps the same intrinsic cells for an
        // explicit language choice and the matching system language.
        let widths=if self.default_linux_metrics() &&
            (selected=="lang:ru" || items.first().is_some_and(|(id,_)|*id==selected)){
            initial
        }else{
            items.map(|(id,label)|24.+self.control_width(label,13.,if id==selected{600.}else{500.}))
        };
        let extra=8.+N.saturating_sub(1) as f32*2.;
        let width=widths.iter().sum::<f32>();
        let factor=(((area.w*0.62)-extra).max(0.)/width.max(1.)).min(1.);
        (extra+width*factor,widths.map(|w|w*factor))
    }

    fn setting(&mut self,r:Rect,width:f32,title:&str,note:&str,separator:bool)->Rect{
        let p=self.palette;
        if separator{self.fill(r.row(0.,1.),0.,p.edge);}
        let text=r.trim(width+16.);
        let lines=if note.is_empty(){0.}else{self.wrapped(note,text.w,12.,400.).len() as f32};
        let line_h=17.39*self.scale;
        let title_h=19.59*self.scale;
        let h=if lines==0.{title_h}else{title_h+3.+lines*line_h};
        let body=text.centered(text.w,h);
        self.text(body.row(0.,title_h),title,14.,600.,p.text);
        self.paragraph(body.row(title_h+3.,lines*line_h),note,12.,400.,line_h,p.muted,false);
        r.end(width).centered(width,40.)
    }

    fn advanced_setting(&mut self,area:Rect,y:&mut f32,width:f32,title:&str,note:&str,separator:bool,control_h:f32)->Rect{
        let lines=self.wrapped(note,area.w-width-16.,12.,400.).len() as f32;
        let content=(19.59*self.scale+3.+lines*17.39*self.scale).max(control_h);
        let top=if separator{1.}else{0.};
        let height=(16.+content).max(48.);
        if separator{self.fill(area.row(*y,1.),0.,self.palette.edge);}
        let row=self.setting(area.row(*y+top,height),width,title,note,false);
        *y+=height+top+8.;
        row
    }

    fn theme_choices(&mut self,r:Rect,themes:&[(&str,&str)]){
        let p=self.palette;
        let width=(r.w-20.)/3.;
        let height=96.+18.2*self.scale;
        for (i,(theme,title)) in themes.iter().copied().enumerate(){
            let id=format!("theme:{theme}");
            let card=r.at((i%3) as f32*(width+10.),(i/3) as f32*(height+10.),width,height);
            let on=self.theme==theme;
            self.hit(&id,card,Role::Button,true,title);
            let outer=self.press(&id,card,0.985);
            let heat=self.heat(&id);
            self.plate(card,12.,if on{p.accent_soft}else{p.bg},1.,if on{p.accent}else{mix(p.edge,p.edge_strong,heat)});
            // These are fixed theme samples. The active theme only affects
            // the enclosing card and its selection ring.
            let (base,pane,accent)=match theme{
                "minimal-light"=>(0xffffff,0xe4e4e7,0x6d5ae6),
                "minimal"=>(0x000000,0x1c1c1f,0x9281f7),
                "stage"=>(0x000000,0x7a5cff,0xffb547),
                "terminal"=>(0x101010,0xeeeeee,0xff6a1f),
                "matrix"=>(0x010a04,0x0d3a20,0x00ff6a),
                "night"=>(0x0e0c18,0x1e1a36,0x8f6bff),
                "broadcast"=>(0x0d0d0d,0x212121,0x339cff),
                "projector"=>(0x262624,0x3a3936,0xd97757),
                _=>(0x03040a,0x141a30,0x8a5cff),
            };
            let swatch=card.inset(11.,0.).row(11.,64.);
            let inner=swatch.inset(8.,8.);
            let left=(inner.w-6.)*1.6/2.6;
            let right=inner.skip(left+6.);
            let midnight=theme=="midnight";
            if !midnight{self.fill(swatch,8.,rgb(base));}
            self.fill(inner.left(left),5.,rgb(if midnight{base}else{pane}));
            self.fill(right.row(0.,21.),4.,rgb(if midnight{pane}else{accent}));
            self.fill(right.row(27.,21.),4.,rgb(if midnight{accent}else{pane}));
            self.text(card.inset(13.,0.).row(85.,18.2*self.scale),title,13.,600.,if on{p.text}else{mix(p.soft,p.text,heat)});
            self.transform=outer;
        }
    }

    fn font_choices(&mut self,r:Rect,selected:&str){
        let p=self.palette;
        let width=(r.w-16.)/3.;
        let user=self.scale;
        self.scale=1.;
        for (i,(font,name)) in FONTS.into_iter().enumerate(){
            let row=r.at((i%3) as f32*(width+8.),(i/3) as f32*64.,width,if i>=6{64.}else{56.});
            let id=format!("font:{font}");
            self.hit(&id,row,Role::Button,true,name);
            let outer=self.press(&id,row,0.96);
            let on=selected==font;
            let heat=self.heat(&id);
            self.plate(row,12.,if on{p.accent_soft}else{p.bg},1.,if on{p.accent}else{mix(p.edge,p.edge_strong,heat)});
            let family=crate::painting::font_family(font,&self.theme);
            let pixel=font=="pixel";
            let size=if pixel{38.}else{30.};
            let sample=f32::from(self.line("Аа",family,size,500.,p.text).width)/self.transform.zoom;
            let cell=row.inset(15.,0.);
            let width=sample.clamp(46.,cell.w.max(46.));
            self.label(cell.left(width),"Аа",family,size,500.,p.text,TextAlign::Center);
            self.label(cell.skip(width+12.),name,family,if pixel{18.}else{13.},600.,
                if on{p.text}else{mix(p.soft,p.text,heat)},TextAlign::Left);
            self.transform=outer;
        }
        self.scale=user;
    }
}

impl Bridge{
    pub fn settings(&mut self,f:&mut Frame){
        let ui=&self.ui;
        let p=f.palette;
        let r=f.window.centered((f.window.w*0.94).min(920.),(f.window.h*0.90).min(800.));
        f.popup("settingsDialog",r,Panel::Settings,ui.panel_elapsed(),ui.closing);
        let inside=r.inset(1.,1.);
        let left=inside.left(220.);
        f.mark("settings-nav",left);
        f.fill(left,0.,if f.midnight(){rgba(0xffffff04)}else{p.side});
        f.fill(left.end(1.),0.,if f.midnight(){rgba(0xbecdff12)}else{p.edge});
        let nav=left.trim(1.).inset(12.,24.);
        f.mark("settingsTitle",nav.row(0.,41.19));
        f.text(nav.row(0.,25.19).skip(12.),"Настройки",18.,700.,p.text);
        let mut heading="";
        for (i,(id,icon,label)) in SECTIONS.into_iter().enumerate(){
            let button=nav.row(43.19+42.*i as f32,40.);
            f.hit(id,button,Role::Button,true,label);
            let outer=f.press(id,button,0.96);
            let on=ui.section==id;
            if on{heading=label;}
            let heat=f.heat(id);
            if on || heat>0.{f.fill(button,9.,if on{p.sel}else{p.raise.opacity(heat)});}
            f.icon(button.col(12.,16.),icon,16.,if on{p.accent_strong}else{p.muted});
            f.text(button.skip(38.),label,14.,if on{600.}else{400.},if on{p.text}else{mix(p.soft,p.text,heat)});
            f.transform=outer;
        }
        let body=inside.skip(220.);
        f.mark("settingsBody",body);
        f.hit("panelScroll",body,Role::Scroll,true,"");
        f.scroll_scope=Some(("panelScroll",body));
        f.clip=body;
        let scroll=ui.scroll.get("panelScroll").copied().unwrap_or(0.);
        let b=body.inset(32.,24.).offset(0.,-scroll);
        f.text(b.row(8.,28.),heading,22.,700.,p.text);
        let mut y=54.;
        let c=ui.config();
        match ui.section.as_str(){
            "setLook"=>{
                let languages=[("lang:auto","Авто · Auto"),("lang:ru","Русский"),("lang:en","English")];
                let selected=format!("lang:{}",ui.prefs.lang);
                let (width,cells)=f.choice_widths(b,&languages,&selected,[97.,79.,69.]);
                let lang=f.setting(b.row(y,56.),width,"Язык","«Авто» — как в Windows",false).inset(0.,1.);
                f.mark("uiLang",lang);
                f.segments(lang,&languages,&selected,&cells);
                y+=56.;
                let card_height=96.+18.19*f.scale;
                f.theme_choices(b.row(y,card_height),&THEMES[..PRIMARY_THEME_COUNT]);
                y+=card_height+39.;
                let ambient=b.row(y,40.);
                f.hit("ambientToggle",ambient,Role::Button,true,"Живой фон и подсветка плеера");
                let toggle=ambient.at(0.,1.,36.,20.);
                f.mark("ambientToggle",toggle);
                f.fill(toggle,10.,if ui.prefs.ambient{p.accent}else{p.edge_strong});
                f.fill(toggle.at(if ui.prefs.ambient{18.}else{2.},2.,16.,16.),8.,rgb(0xffffff));
                f.text(ambient.skip(48.).row(0.,20.),"Живой фон и подсветка плеера",14.,600.,p.text);
                f.text(ambient.skip(48.).row(23.,17.),"Фон темы двигается под музыку, вокруг плеера — продолжение картинки",12.,400.,p.muted);
                y+=58.58;
                let more=ui.expand.contains("moreLookSummary");
                f.summary("moreLookSummary",b.row(y,41.),"Ещё оформление",more);
                y+=41.;
                if more{
                    let line=18.19*f.scale;
                    f.text(b.row(y+4.,line),"Другие темы",13.,600.,p.muted);
                    y+=12.+line;
                    f.theme_choices(b.row(y,2.*card_height+10.),&THEMES[PRIMARY_THEME_COUNT..]);
                    y+=2.*card_height+36.;
                    f.text(b.row(y,line),"Шрифт",13.,600.,p.muted);
                    y+=line+16.;
                    f.font_choices(b.row(y,192.),&ui.prefs.font);
                    y+=218.;
                    let scale=f.setting(b.row(y,56.),190.,"Размер текста","Меняется только текст — кнопки и окно остаются прежними",false).inset(0.,1.);
                    f.mark("uiScale",scale);
                    f.segments(scale,&[("scale:0.9","А"),("scale:1","А"),("scale:1.1","А"),("scale:1.2","А")],&format!("scale:{}",ui.prefs.scale),&[]);
                    y+=64.;
                }
            },
            "setApp"=>{
                let closes=c["closeToTray"]==false;
                let actions=[("closeActiontray","Прячет в трей"),("closeActionexit","Закрывает")];
                let selected=if closes{"closeActionexit"}else{"closeActiontray"};
                let (width,cells)=f.choice_widths(b,&actions,selected,[116.,94.]);
                let row=f.setting(b.row(y,56.),width,"Крестик окна",if closes{"Программа закроется вместе с эфиром"}else{"Эфир продолжится, значок будет у часов"},false);
                f.segments(row.inset(0.,1.),&actions,selected,&cells);
                y+=56.;
                let version=string(&ui.status["appVersion"],env!("CARGO_PKG_VERSION"));
                let update=(54.+f.control_width("Проверить",13.,500.)).min(b.w*0.6);
                let row=f.setting(b.row(y,57.),update,"Обновления",&format!("Установлена {version}"),true);
                f.button("checkUpdate",row.inset(0.,2.).offset(0.,0.5),"refresh","Проверить",Button::Normal,true,"");
                y+=75.;
                let more=ui.expand.contains("appAdvancedSummary");
                f.summary("appAdvancedSummary",b.row(y,41.),"Дополнительно",more);
                y+=41.;
                if more{
                    y+=4.;
                    let mode=string(&c["encoderMode"],"auto");
                    let gpu=string(&ui.status["performance"]["gpuLabel"],"Видеокарты не нашлось — считает процессор");
                    let modes=[("encoderModeauto","Авто"),("encoderModegpu","Видеокарта"),("encoderModecpu","Процессор")];
                    let selected=format!("encoderMode{mode}");
                    let (width,cells)=f.choice_widths(b,&modes,&selected,[55.,102.,96.]);
                    let row=f.advanced_setting(b,&mut y,width,"Кто кодирует видео",if mode=="cpu"{"Процессор: нагрузка выше, видеокарта свободна для игры"}else{gpu},false,38.);
                    f.segments(row.inset(0.,1.),&modes,&selected,&cells);
                    let target=crate::choices::mute_target(ui);
                    let note=target.map_or_else(||"Подходящего выхода нет — установите VB-CABLE или выберите другой выход".into(),
                        |device|format!("Сейчас: {}. Звук приложения уходит туда и в программу, а не в наушники",string(&device["name"],"")));
                    let options=crate::choices::mute_options(ui);
                    let selected=options.iter().find(|row|row["patch"]["muteDevice"]==c["muteDevice"]).unwrap_or(&options[0]);
                    let row=f.advanced_setting(b,&mut y,238.,"Куда уводить звук при «Не слышать у себя»",&note,true,40.);
                    f.select("muteDevice",row.left(190.),string(&selected["label"],"Авто"),true);
                    f.button("refreshOutputs",row.end(40.),"refresh","",Button::Normal,true,"Обновить список");
                    let mut x=0.;
                    let h=18.*f.scale;
                    for (part,link) in [("Нет подходящего выхода? Поставьте бесплатный",false),("VB-CABLE",true),("и обновите список.",false)]{
                        let width=f.measure(part,12.,400.);
                        if x+width>b.w{x=0.;y+=h;}
                        let area=b.at(x,y,width,h);
                        if link{f.hit("vbCableLink",area,Role::Button,true,"https://vb-audio.com/Cable/");}
                        f.text(area,part,12.,400.,if link{p.accent_strong}else{p.muted});
                        x+=width+f.measure(" ",12.,400.);
                    }
                    y+=h+8.;
                    let logs=(54.+f.control_width("Открыть",13.,500.)).min(b.w*0.6);
                    let row=f.advanced_setting(b,&mut y,logs,"Журнал","Поможет разобраться, если что-то пошло не так",false,36.);
                    f.button("showLogs",row.inset(0.,2.),"log","Открыть",Button::Normal,true,"");
                    let port=ui.port();
                    let note=if let Some(chosen)=ui.port_change{
                        format!("Сейчас {port}. Переключаюсь на {chosen}…")
                    }else{
                        format!("Сейчас {port}. Менять нужно редко: от порта считаются и быстрые ссылки")
                    };
                    let row=f.advanced_setting(b,&mut y,260.,"Порт программы",&note,true,40.);
                    if let Some(chosen)=ui.port_change{
                        f.hit("portInput",row,Role::Input,false,"");
                        f.field_bg(row,10.,false,false);
                        f.text(row.inset(13.,0.),&chosen.to_string(),14.,400.,p.muted);
                    }else{
                        self.inputs.entry("portInput".into()).or_insert_with(||Edit::from(port.to_string())).paint(f,"portInput",row,"4717",14.);
                    }
                }
            },
            "setDisk"=>{
                let row=f.setting(b.row(y,56.),260.,"Где хранить","",false);
                f.select("cacheRoot",row,&crate::choices::cache_label(ui),true);
                y+=56.;
                let info=crate::choices::cache_info(ui);
                let lines=if info.is_empty(){0.}else{f.wrapped(&info,b.w-254.,12.,400.).len() as f32};
                let height=(17.+22.59*f.scale+lines*17.39*f.scale).max(57.);
                // The separator occupies the first pixel. Center controls
                // in the remaining content box, matching the first row.
                f.fill(b.row(y,1.),0.,p.edge);
                let row=f.setting(b.row(y+1.,height-1.),238.,"Сколько места занимать",&info,false);
                if lines>0.{
                    let label=b.row(y,height).trim(254.);
                    f.hit("cacheHint",label,Role::Block,true,string(&ui.status["cache"]["path"],""));
                }
                let limit=c["cacheLimitGb"].as_u64().unwrap_or(0);
                let label=if limit==0{"Авто".into()}else{format!("{limit} ГБ")};
                f.select("cacheLimit",row.left(190.),&label,true);
                f.button("clearCache",row.end(40.),"trash","",Button::Normal,!info.is_empty(),"Удалить скачанное");
                y+=height;
            },
            "setPhone"=>{
                let lan=c["lanAccess"]==true;
                let row=f.setting(b.row(y,73.4),260.,"Доступ с телефона","Пока пульт включён, в вашей сети можно смотреть эфир по ссылке без кода. Для управления нужен код.",false);
                f.select("phoneAccess",row,if lan{"Включён"}else{"Выключен"},true);
                y+=73.38;
                if lan{y+=self.phone_card(f,b.row(y,0.))+22.;}
                y+=self.paired_devices(f,b.row(y,0.));
            },
            "setHelp"=>{
                for (i,(title,body)) in [
                    ("Плеер в мире — AVPro.","Ссылка работает в видеоплеере VRChat на AVPro."),
                    ("Включите Untrusted URLs.","В VRChat: Settings → Comfort & Safety → Allow Untrusted URLs. Настройка своя у каждого аккаунта — друзьям тоже нужно включить."),
                    ("Вставьте ссылку один раз.","Пока программа открыта, адрес не меняется: можно переключать видео и экран, resync не нужен."),
                    ("Друзья не видят картинку?","Нажмите вверху «Только вы — исправить»: пока там так, ссылка открывается лишь на этом ПК и в вашей сети.")
                ].iter().enumerate(){
                    y+=f.help_step(b.row(y,0.),i+1,title,body)+12.;
                }
                y-=12.;
            },
            _=>{ y=self.network_settings(f,b,y); },
        }
        self.scroll_limits.insert("panelScroll".into(),(y+76.-body.h).max(0.));
        f.scroll_scope=None;
        let close=body.at(body.w-52.,24.,36.,36.);
        f.button("closeSettings",close,"close","",Button::Plain,true,"Закрыть");
    }

    fn network_settings(&mut self,f:&mut Frame,b:Rect,mut y:f32)->f32{
        let p=f.palette;
        let ui=&self.ui;
        let c=ui.config();
        let servers=c["servers"].as_array().map(Vec::as_slice).unwrap_or_default();
        let remote_mode=c["outputMode"]=="remote";
        let remote=&ui.status["rtsp"]["remote"];
        f.text(b.row(y,18.2),"Свой сервер",13.,600.,p.muted);
        y+=32.19;
        let empty="Сервера пока нет.\nОн даёт постоянную ссылку — раздать её можно один раз и больше не менять.";
        let text_h=20.14*f.scale;
        let list=b.row(y,if servers.is_empty(){
            30.+text_h*f.wrapped(empty,b.w-30.,13.,400.).len() as f32
        }else{70.28*servers.len() as f32});
        f.mark("serverList",list);
        if servers.is_empty(){
            f.dashed(list,12.,rgba(0),p.edge_strong);
            f.paragraph(list.inset(15.,15.),empty,13.,400.,text_h,p.muted,true);
        }
        for (i,s) in servers.iter().enumerate(){
            let id=string(&s["id"],"");
            let row=list.row(70.28*i as f32,64.);
            let selected=remote_mode && c["activeServerId"]==id;
            let (indicator,status)=match (s["reachable"].as_bool(),selected && remote["live"]==true){
                (Some(false),_) => (p.live,"Не отвечает"),
                (_,true) => (p.ok,"Идёт эфир"),
                (Some(true),false) => (p.ok.opacity(0.6),"На связи"),
                (None,false) => (p.cue,"Проверяю подключение"),
            };
            let tip=format!("Выбрать сервер · {status}");
            f.hit(&format!("server:{id}"),row,Role::Button,!ui.running() && ui.data["serverActivating"].is_null(),&tip);
            f.plate(row,10.,if selected{p.accent_soft}else{p.bg},1.,if selected{p.accent}else{p.edge});
            f.fill(row.col(12.,8.).row(10.,20.).square(8.),4.,indicator);
            let details=row.skip(30.).trim(92.);
            let name=details.row(10.,20.);
            let error_width=f.measure("Не отвечает",12.,400.);
            let name=if s["reachable"]==false && name.w>error_width+60.{
                f.text(name.end(error_width),"Не отвечает",12.,400.,p.live_text);
                name.trim(error_width+10.)
            }else{name};
            f.text(name,string(&s["name"],"Сервер"),14.,600.,p.text);
            f.text(details.row(34.,18.),string(&s["host"],""),12.,400.,p.muted);
            f.button(&format!("editServer:{id}"),row.col(row.w-82.,36.).square(36.),"pencil","",Button::Plain,true,"Изменить");
            f.button(&format!("removeServer:{id}"),row.end(44.).square(36.),"trash","",Button::Plain,!ui.running(),"Удалить");
        }
        y+=list.h+10.;
        let adding=ui.data["serverAdding"]==true;
        if !ui.expand.contains("addServerToggle"){
            let width=f.button_width("Добавить сервер",13.,500.,54.,165.).min(b.w);
            f.button("addServerToggle",b.row(y,36.).left(width),"plus","Добавить сервер",Button::Normal,!ui.running()&&!adding,"");
            y+=46.;
        }else{
            let deploy=ui.data["deploy"]==true;
            let card=b.row(y,330.);
            f.mark("addServerForm",card);
            f.plate(card,12.,p.bg,1.,p.edge);
            let form=card.inset(15.,15.);
            let modes=form.row(0.,38.);
            f.mark("addMode",modes);
            f.segments(modes,&[("attach","Уже настроен"),("deploy","Настроить с нуля")],if deploy{"deploy"}else{"attach"},&[]);
            let secret=if deploy{("serverPassword","Пароль root","нужен один раз, не сохраняем")}
                else{("serverKey","Ключ","выдал сервер при установке")};
            for (i,(id,label,placeholder)) in [("serverHost","Адрес","123.45.67.89"),
                    ("serverName","Название","придумаем сами"),secret].into_iter().enumerate(){
                let row=form.row(48.+72.*i as f32,62.);
                f.text(row.row(0.,16.),label,13.,600.,p.soft);
                let field=self.inputs.entry(id.into()).or_default();
                field.secret=matches!(id,"serverPassword"|"serverKey");
                field.paint(f,id,row.row(22.,40.),placeholder,14.);
            }
            let actions=form.row(264.,36.);
            let half=(form.w-8.)/2.;
            f.button("addServerCancel",actions.left(half),"","Отмена",Button::Normal,!adding,"");
            f.button("addServerSubmit",actions.end(half),"",if adding{"Подождите…"}else if deploy{"Настроить сервер"}else{"Подключить"},
                Button::Primary,!adding&&!ui.busy&&!ui.running(),"");
            y+=card.h+10.;
        }
        let delivery=&ui.status["delivery"];
        let route_change=delivery["routeChange"].as_str().unwrap_or_default();
        let hint=if matches!(route_change,"checking"|"failed"|"ready"){
            string(&delivery["friendsReason"],"").to_owned()
        }else if servers.is_empty(){
            "Есть свой VPS — подключите его, и ссылка перестанет меняться.".into()
        }else if remote["reachable"]==false{
            let port=servers.iter().find(|s|s["id"]==c["activeServerId"])
                .and_then(|s|s["rtspPort"].as_u64()).unwrap_or(8554);
            format!("Сервер не отвечает. Проверьте, что машина включена и порт {port} открыт.")
        }else if !remote_mode{
            "Выберите сервер, чтобы вещать через него.".into()
        }else{String::new()};
        if !hint.is_empty(){
            let hint_height=18.*(f.wrapped(&hint,b.w,12.,400.).len() as f32);
            let area=b.row(y,hint_height);
            f.mark("serverHint",area);
            f.paragraph(area,&hint,12.,400.,18.,if route_change=="failed" || remote["reachable"]==false{p.cue}else{p.muted},false);
            y+=28.+hint_height;
        }
        let advanced=ui.expand.contains("serverAdvancedSummary");
        f.summary("serverAdvancedSummary",b.row(y,41.),"Дополнительно",advanced);
        y+=41.;
        if advanced{
            y+=4.;
            let perf=&ui.status["performance"];
            let busy=perf["remoteSpeedTest"]["running"]==true;
            let label=if busy{"Меряю…"}else{"Замерить"};
            let width=f.button_width(label,13.,500.,30.,92.).min(b.w*0.5);
            let row=f.advanced_setting(b,&mut y,width,"Скорость до сервера",&crate::choices::speed_note(perf),false,36.);
            f.button("serverSpeedTest",row.inset(0.,2.),"",label,Button::Normal,
                !busy && !string(&c["activeServerId"],"").is_empty() && !ui.running(),
                if ui.running(){"Остановите эфир — замер займёт весь канал"}else{"Шесть секунд гоним тестовое видео на сервер и считаем скорость"});
            let (label,hint)=crate::choices::adapter_field(ui);
            let row=f.advanced_setting(b,&mut y,260.,"Сетевая карта",&hint,true,40.);
            f.select("remoteAdapter",row,&label,ui.pending_config.get("remoteBindAddress").is_none());
        }
        y+=12.;
        let heading=18.1875*f.scale;
        let hint="Все устройства в сети смогут смотреть без PIN. Для интернета нужен белый IP.";
        let lines=f.wrapped(hint,b.w-276.,12.,400.).len() as f32;
        let height=(16.+(22.59375+17.390625*lines)*f.scale).max(56.);
        f.text(b.row(y+17.,heading),"В вашей сети",13.,600.,p.muted);
        let row=f.setting(b.row(y+17.+heading+10.,height),260.,"Доступ по RTSP",hint,false);
        let checkbox=row.centered(row.w,13.).offset(-3.,0.);
        f.hit("directAccess",checkbox,Role::Button,true,"Доступ по RTSP");
        let control=checkbox.square(13.);
        f.plate(control,2.,p.surface,1.,p.muted);
        if c["directAccess"]==true{f.icon(control,"check",14.,p.accent);}
        y+=17.+heading+10.+height+30.;
        let advanced=ui.expand.contains("netAdvancedSummary");
        f.summary("netAdvancedSummary",b.row(y,41.),"Дополнительно",advanced);
        y+=41.;
        if advanced{
            y+=8.;
            f.text(b.row(y,18.),"Быстрая ссылка",13.,600.,p.muted);
            y+=26.;
            let tunnel=&ui.status["tunnel"];
            let busy=tunnel["test"]["running"]==true;
            let problem=crate::choices::tunnel_problem(&ui.status);
            let note=problem.map_or_else(||"В «Авто» программа берёт самый быстрый из работающих".into(),
                |vpn|format!("Cloudflare не пробился через VPN ({vpn}) — нажмите, чтобы пустить ссылки мимо VPN"));
            let before=y;
            let row=f.advanced_setting(b,&mut y,299.,"Сервис",&note,false,40.);
            if problem.is_some(){
                f.hit("tunnelSpeedNote",b.row(before+28.,y-before-44.).trim(315.),Role::Button,true,&note);
            }
            let label=crate::choices::provider_label(tunnel,string(&c["tunnelProvider"],"auto"));
            f.select("tunnelProviderSelect",row.left(190.),&label,!ui.running() && ui.pending_config.get("tunnelProvider").is_none());
            f.button("testTunnels",row.end(101.).inset(0.,2.),"",if busy{"Проверяю…"}else{"Проверить"},Button::Normal,
                !ui.running()&&!busy,if ui.running(){"Остановите эфир, чтобы проверить сервисы"}else{"Поднять каждый сервис по очереди и измерить скорость"});
            y+=6.;
            f.text(b.row(y,18.),"Выход в интернет из вашей сети",13.,600.,p.muted);
            y+=26.;
            let row=f.setting(b.row(y,56.),260.,"Белый IP","",false);
            self.inputs.entry("whiteIp".into()).or_insert_with(||Edit::from(string(&c["whiteIp"],"").into())).paint(f,"whiteIp",row,"",14.);
            y+=56.;
        }
        y
    }
}
