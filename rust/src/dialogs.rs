use crate::{
    Bridge, edit::Edit,geometry::{Layout,Rect},model::{string,Panel},painting::{Button,Frame,Role},
};
use gpui::{ClipboardItem,Context,TextAlign};
use serde_json::{Value,json};

fn clean_notes(source:&str)->String{
    let text=source.lines().map(|line|line.trim_start_matches('#').trim_start())
        .collect::<Vec<_>>().join("\n").replace("**","").replace('`',"");
    if text.trim().is_empty(){"Исправления и улучшения.".to_owned()}else{text.trim().to_owned()}
}

fn form(n:usize,words:[&'static str;3])->&'static str{
    if (11..=14).contains(&(n%100)){return words[2];}
    match n%10{1=>words[0],2..=4=>words[1],_=>words[2]}
}

impl Bridge{
    fn dialog_scroll(&mut self,f:&mut Frame,l:Layout,panel:Panel,id:&str,w:f32,h:f32)->Rect{
        let r=l.window.centered(w.min(l.window.w*0.92),h.min(l.window.h*0.88));
        f.popup(id,r,panel,self.ui.panel_elapsed(),self.ui.closing);
        let max=(h-r.h).max(0.);
        self.scroll_limits.insert("dialogScroll".into(),max);
        if max>0.{f.hit("dialogScroll",r,Role::Scroll,true,"");}
        let dy=self.ui.scroll.get("dialogScroll").copied().unwrap_or(0.).clamp(0.,max);
        r.inset(21.,0.).row(21.-dy,h-42.)
    }

    pub fn confirm_dialog(&mut self,f:&mut Frame,l:Layout){
        let p=f.palette;
        let data=&self.ui.data["confirm"];
        let rename=string(&data["action"],"").starts_with("rename");
        let heading=string(&data["title"],"Точно?");
        let detail=string(&data["detail"],"");
        let submit=string(&data["ok"],"Удалить");
        let title_h=f.wrapped(heading,378.,16.,700.).len() as f32*21.59;
        let detail_h=if rename{40.}else if detail.is_empty(){0.}else{f.wrapped(detail,378.,13.,400.).len() as f32*19.5};
        let r=l.window.centered(420.,42.+title_h+8.+detail_h+18.+36.);
        f.popup("confirmDialog",r,Panel::Confirm,self.ui.panel_elapsed(),self.ui.closing);
        let b=r.inset(21.,21.);
        f.mark("confirmTitle",b.row(0.,title_h));
        f.paragraph(b.row(0.,title_h),heading,16.,700.,21.59,p.text,false);
        let area=b.row(title_h+8.,detail_h);
        if rename{
            self.inputs.entry("renameField".into()).or_default().paint(f,"renameField",area,"Название",14.);
        }else{
            f.mark("confirmText",area);
            f.paragraph(area,detail,13.,400.,19.5,p.muted,false);
        }
        let actions=b.row(b.h-36.,36.);
        let width=(f.measure(submit,14.,500.)+30.).max(100.);
        f.button("confirmCancel",actions.end(width+108.).left(100.),"","Отмена",Button::Normal,true,"");
        f.button("confirmOk",actions.end(width),"",submit,if rename{Button::Primary}else{Button::Danger},true,"");
    }

    pub fn update_dialog(&mut self,f:&mut Frame,l:Layout){
        let p=f.palette;
        let update=&self.ui.status["update"];
        let version=string(&update["version"],"");
        let notes=clean_notes(string(&update["notes"],""));
        let installing=update["installing"]==true;
        let downloading=installing && update["ready"]!=true;
        let percent=update["percent"].as_f64().unwrap_or_default().clamp(0.,100.);
        let failure=string(&update["error"],"");
        let (state,label)=if !failure.is_empty(){
            (format!("Не удалось: {failure}"),"Повторить".to_owned())
        }else if installing && !downloading{
            ("Устанавливаю, программа перезапустится…".into(),"Устанавливаю…".into())
        }else if downloading && percent>=100.{
            ("Скачано. Проверяю подпись файла…".into(),"Проверяю…".into())
        }else if downloading{
            let total=update["totalMb"].as_f64().unwrap_or_default();
            let done=update["doneMb"].as_f64().unwrap_or_default();
            (if total>0.{format!("Скачиваю {version} — {done} из {total} МБ")}else{"Начинаю загрузку…".into()},
                format!("Скачиваю {percent:.0}%"))
        }else if self.ui.running(){
            ("Чтобы обновиться, остановите показ".into(),"Обновить".into())
        }else if update["ready"]==true{
            (format!("Версия {version} скачана и готова к установке."),"Обновить".into())
        }else{
            (format!("Вышла версия {version}. «Обновить» — скачаю и установлю, программа перезапустится."),"Обновить".into())
        };
        let lines=f.wrapped(&notes,438.,13.,400.);
        let line_h=20.14*f.scale;
        let state_h=(f.wrapped(&state,438.,13.,400.).len() as f32).clamp(1.,5.)*18.19*f.scale;
        let header=23.8*f.scale;
        let progress=if downloading{19.}else{0.};
        let now=(f.control_width(&label,13.,700.)+30.).min(438.);
        let skip=f.button_width("Пропустить версию",13.,500.,30.,159.).min(340.);
        let later=f.button_width("Позже",13.,500.,30.,74.).min(90.);
        let wrap=now+skip+later+16.>438.;
        let actions_h=if wrap{80.}else{36.};
        // Keep the action row visible at large text scales. Only the release
        // notes scroll, never the retry button or the verification status.
        let chrome=42.+header+10.+12.+state_h+progress+18.+actions_h;
        let height=(lines.len() as f32*line_h).min((l.window.h-chrome-24.).clamp(0.,200.));
        let r=l.window.centered(480.,chrome+height);
        f.popup("updateDialog",r,Panel::Update,self.ui.panel_elapsed(),self.ui.closing);
        let b=r.inset(21.,21.);
        let title=b.row(0.,header).left(f.measure("Новая версия",17.,700.).min(330.));
        f.mark("updateTitle",title);
        f.text(title,"Новая версия",17.,700.,p.text);
        let version_rect=b.row(header-18.*f.scale-0.8,18.*f.scale).skip(title.w+8.);
        f.mark("updateVersion",version_rect.left(version.len() as f32*8.4*f.scale));
        f.label(version_rect,version,"JetBrains Mono",14.,600.,p.accent_strong,TextAlign::Left);
        let area=b.row(header+10.,height);
        f.mark("updateNotes",area);
        let max=(lines.len() as f32*line_h-height).max(0.);
        if max>0.{
            self.scroll_limits.insert("updateScroll".into(),max);
            f.hit("updateScroll",area,Role::Scroll,true,"");
        }
        let top=self.ui.scroll.get("updateScroll").copied().unwrap_or_default().min(max);
        let clip=f.clip;
        f.clip=clip.intersect(area);
        for (i,line) in lines.iter().enumerate(){
            let row=area.row(i as f32*line_h-top,line_h);
            if row.intersect(f.clip).visible(){f.text(row,line,13.,400.,p.muted);}
        }
        f.clip=clip;
        let status=b.row(header+22.+height,state_h);
        f.mark("updateProgress",status);
        f.paragraph(status,&state,13.,400.,18.19*f.scale,p.soft,false);
        if downloading{
            let track=status.row(state_h+10.,5.);
            f.mark("updateBar",track);
            f.fill(track,3.,p.edge);
            f.fill(track.left(track.w*percent as f32/100.),3.,p.accent);
        }
        let actions=b.row(b.h-36.,36.);
        let options=if wrap{actions.offset(0.,-44.)}else{actions.trim(now+8.)};
        f.button("updateLater",options.end(later+skip+8.).left(later),"","Позже",Button::Normal,!installing,"");
        f.button("updateSkip",options.end(skip),"","Пропустить версию",Button::Normal,!installing,"");
        f.button("updateNow",actions.end(now),"",&label,Button::Primary,!installing&&!self.ui.running(),"");
    }

    pub fn begin_add(&mut self,info:Value){
        let episode=string(&info["episode"],string(&info["episodes"][0]["id"],""));
        let many=info["episodes"].as_array().is_some_and(|s|s.len()>1);
        let scope=if many && string(&info["episode"],"").is_empty(){"all"}else{"one"};
        self.ui.data["choice"]=json!({"quality":720,"scope":scope,"episode":episode,
            "team":info["team"],"translation":info["translation"]});
        self.ui.data["inspect"]=info;
        self.ui.scroll.remove("dialogScroll");
        self.ui.open(Panel::Add);
        self.ui.focus="addConfirm".into();
    }

    pub fn add_dialog(&mut self,f:&mut Frame,l:Layout){
        let p=f.palette;
        let info=&self.ui.data["inspect"];
        let anime=info["kind"]=="anime";
        let many=info["episodes"].as_array().is_some_and(|s|s.len()>1);
        let dub=info["teams"].as_array().is_some_and(|s|!s.is_empty());
        let h=if anime{102.8+if many{150.}else{0.}+if dub{99.4}else{0.}}else{39.};
        let b=self.dialog_scroll(f,l,Panel::Add,"addDialog",480.,42.+96.+h+18.+36.);
        let info=&self.ui.data["inspect"];
        let chosen=&self.ui.data["choice"];
        let title=string(&info["title"],"Плейлист");
        let head=b.row(0.,78.);
        let cover=head.left(56.);
        f.mark("addCover",cover);
        f.fill(cover,8.,p.raise);
        if !self.thumbnail(f,&info["cover"],cover,8.){f.icon(cover,"log",22.,p.accent_strong);}
        let episodes=info["episodes"].as_array().map(Vec::as_slice).unwrap_or_default();
        let length=episodes.len();
        let number=episodes.iter().position(|v|v["id"]==chosen["episode"]).unwrap_or(0);
        let count=if anime{
            match string(&chosen["scope"],"one"){"all"=>length,"from"=>length-number,_=>1}
        }else{info["count"].as_u64().unwrap_or(0) as usize};
        let heading=if anime{title.to_owned()}else{format!("Добавить {count} видео?")};
        let sub=if anime{format!("{} · {length} {}",string(&info["site"],""),form(length,["серия","серии","серий"]))}
            else if title=="Плейлист"{title.into()}else{format!("Плейлист «{title}»")};
        f.text(head.skip(70.).row(16.85,22.09),&heading,17.,700.,p.text);
        f.text(head.skip(70.).row(42.94,18.19),&sub,13.,400.,p.muted);
        f.mark("addDialogBody",b.row(96.,h));
        let mut y=96.;
        if many{
            let ep=&episodes[number];
            let label=format!("{}{}{}",string(&ep["number"],""),if string(&ep["name"],"").is_empty(){""}else{". "},string(&ep["name"],""));
            f.text(b.row(y,16.),"Серия",13.,600.,p.soft);
            f.select("animeEpisode",b.row(y+22.,40.),&label,true);
            y+=76.;
            f.text(b.row(y,16.),"Что добавить",13.,600.,p.soft);
            let remaining=format!("С неё до конца · {}",length-number);
            let all=format!("Все · {length}");
            f.segments(b.row(y+22.,38.),&[("scope:one","Эту серию"),("scope:from",&remaining),("scope:all",&all)],
                &format!("scope:{}",string(&chosen["scope"],"one")),&[122.,183.,121.]);
            y+=74.;
        }
        if dub{
            let team=info["teams"].as_array().unwrap().iter().find(|t|t["id"]==chosen["team"]&& t["translation"]==chosen["translation"])
                .unwrap_or(&info["teams"][0]);
            f.text(b.row(y,16.),"Озвучка",13.,600.,p.soft);
            f.select("animeTeam",b.row(y+22.,40.),&team_label(team),true);
            f.text(b.row(y+68.,17.4),"Если у какой-то серии этой озвучки нет — возьмётся похожая.",12.,400.,p.muted);
            y+=99.4;
        }
        if anime{
            let quality=chosen["quality"].as_u64().unwrap_or(720);
            let size=match quality{1080=>700,720=>350,480=>200,_=>130};
            f.text(b.row(y,16.),"Качество",13.,600.,p.soft);
            f.segments(b.row(y+22.,38.),&[("animeQ:1080","Лучшее"),("animeQ:720","720p"),("animeQ:480","480p"),("animeQ:360","360p")],
                &format!("animeQ:{quality}"),&[]);
            f.paragraph(b.row(y+66.,35.),&format!("≈ {size} МБ за серию. Скачиваются только ближайшие серии, остальные играют прямо с сайта."),12.,400.,17.4,p.muted,false);
        }else{
            f.paragraph(b.row(y,39.),"Все ролики встанут в очередь и начнут скачиваться по порядку — сначала ближайшие.",13.,400.,19.5,p.muted,false);
        }
        let ok=if !anime{format!("Добавить все {count}")}else if count==1{"Добавить серию".to_owned()}
            else{format!("Добавить {count} {}",form(count,["серию","серии","серий"]))};
        let actions=b.row(b.h-36.,36.);
        f.mark("addDialogActions",actions);
        let width=(f.measure(&ok,14.,500.)+30.).min(181.);
        let single=info["single"]==true;
        let left=if single{width+176.}else{width+8.};
        f.button("addDialogClose",actions.end(left+87.).left(87.),"","Отмена",Button::Normal,true,"");
        if single{f.button("addSingle",actions.end(width+168.).left(160.),"","Только это видео",Button::Normal,true,"");}
        f.button("addConfirm",actions.end(width),"",&ok,Button::Primary,true,"");
    }

    pub fn submit_add(&mut self,single:bool){
        if self.ui.panel!=Panel::Add || self.ui.closing{return;}
        let mut body=json!({"url":self.ui.data["addUrl"]});
        if self.ui.data["inspect"]["kind"]=="anime"{
            body["anime"]=self.ui.data["choice"].clone();
        }else{body["confirm"]=if single{"single"}else{"all"}.into();}
        self.ui.close();
        self.request("POST","/api/queue",body);
    }
}

pub fn team_label(item:&Value)->String{
    let name=string(&item["name"],"Без названия");
    let kind=string(&item["kind"],"");
    if kind.is_empty(){name.into()}else{format!("{name} · {}",kind.to_lowercase())}
}

impl Bridge{
    pub fn edit_server(&mut self,key:&str){
        let Some(server)=self.ui.config()["servers"].as_array().into_iter().flatten().find(|row|row["id"]==key).cloned()else{return};
        self.inputs.insert("serverRename".into(),Edit::from(string(&server["name"],"").to_owned()));
        self.inputs.insert("serverAddress".into(),Edit::from(string(&server["host"],"").to_owned()));
        self.inputs.remove("wipePassword");
        self.ui.data["server"]=json!({"id":key,"name":server["name"],"permanent":server["permanentLink"]!=false,
            "revealed":false,"wipe":false,"waiting":false,"secret":""});
        self.ui.scroll.remove("dialogScroll");
        self.ui.open(Panel::Server);
    }
    pub fn close_server(&mut self){
        self.ui.data["server"]=Value::Null;
        for key in ["serverRename","serverAddress","wipePassword"]{self.inputs.remove(key);}
        if self.ui.parent.is_some(){self.ui.finish_close();}else{self.ui.open(Panel::Settings);}
        self.ui.panel_since=None;
    }
    pub fn server_action(&mut self,id:&str,cx:&mut Context<Self>){
        if self.ui.panel!=Panel::Server{return;}
        if id=="serverDialogClose"{self.close_server();return;}
        let server=&self.ui.data["server"];
        let key=string(&server["id"],"").to_owned();
        if key.is_empty() || server["waiting"]==true{return;}
        let mut action=None;
        match id{
            "serverPermanent"=>self.ui.data["server"]["permanent"]=(server["permanent"]!=true).into(),
            "serverNewLink"=>action=Some(("linkmode",json!({"permanent":false,"regenerate":true}))),
            "saveServer"=>action=Some(("edit",json!({"name":self.value("serverRename"),
                "host":self.value("serverAddress"),"permanentLink":server["permanent"]==true}))),
            "serverForget"=>{
                let name=string(&server["name"],"без названия").to_owned();
                self.close_server();
                self.confirm(&format!("removeServer:{key}"),&format!("Убрать сервер «{name}» из списка?"),
                    "Ссылка через него перестанет работать. На самой машине ничего не изменится.","Убрать");
            }
            "serverWipe" if server["wipe"]!=true=>{
                self.ui.data["server"]["wipe"]=true.into();
                self.ui.focus="wipePassword".into();
                self.ui.scroll.insert("dialogScroll".into(),10000.);
            }
            "serverWipe"=>{
                let password=self.inputs.remove("wipePassword").unwrap_or_default().value;
                if password.is_empty(){
                    self.ui.data["server"]["error"]="Введите пароль root — без него удалить с машины нельзя.".into();
                    return;
                }
                action=Some(("remove",json!({"password":password})));
            }
            "revealServerKey" if server["revealed"]==true=>{
                self.ui.data["server"]["secret"]=Value::Null;
                self.ui.data["server"]["revealed"]=false.into();
            }
            "copyServerKey"|"revealServerKey"=>{
                self.ui.data["server"]["copy"]=json!(id=="copyServerKey");
                self.ui.data["server"]["waiting"]=true.into();
                self.request("GET",&format!("/api/servers/{key}/key"),json!({}));
            }
            _=>{}
        }
        if let Some((cmd,body))=action{
            self.ui.data["server"]["waiting"]=true.into();
            self.ui.data["server"]["error"]=Value::Null;
            self.request("POST",&format!("/api/servers/{key}/{cmd}"),body);
        }
        cx.notify();
    }
    pub fn finish_server(&mut self,path:&str,result:anyhow::Result<Value>,cx:&mut Context<Self>){
        let Some((key,command))=path.strip_prefix("/api/servers/").and_then(|v|v.split_once('/'))else{return};
        let same=self.ui.panel==Panel::Server && self.ui.data["server"]["id"]==key;
        if command=="activate"{self.ui.data["serverActivating"]=Value::Null;}
        if same{self.ui.data["server"]["waiting"]=false.into();}
        let data=match result{
            Err(error)=>{
                if same{self.ui.data["server"]["error"]=error.to_string().into();}
                else if command!="key"{self.ui.notice(error.to_string(),true);}
                return;
            }
            Ok(reply)=>reply
        };
        match command{
            "key" if same=>{
                let secret=string(&data["key"],"");
                if secret.is_empty(){self.ui.notice("Ключа нет",true);}
                else if self.ui.data["server"]["copy"]==true{
                    cx.write_to_clipboard(ClipboardItem::new_string(secret.to_owned()));
                    self.ui.notice("Ключ скопирован — можно отдать другу",false);
                }else{
                    self.ui.data["server"]["secret"]=secret.into();
                    self.ui.data["server"]["revealed"]=true.into();
                }
            }
            "edit"|"remove"=>{
                if same{self.close_server();}
                let text=match command{
                    "edit"=>"Сохранено",
                    _ if data["cleaned"]==true=>"Сервер очищен и убран из списка",
                    _=>"Сервер убран из списка — на машине ничего не изменилось"
                };
                self.ui.notice(text,false);
            }
            "linkmode"=>self.ui.notice("Новый адрес готов — старая ссылка больше не работает",false),
            "activate"=>self.ui.notice("Сервер выбран",false),
            _=>{}
        }
    }

    pub fn server_dialog(&mut self,f:&mut Frame,l:Layout){
        let p=f.palette;
        let server=&self.ui.data["server"];
        let permanent=server["permanent"]==true;
        let wipe=server["wipe"]==true;
        let waiting=server["waiting"]==true;
        let error=string(&server["error"],"");
        let err_h=if error.is_empty(){0.}else{f.wrapped(error,376.,12.,400.).len() as f32*17.4+30.};
        let mode_h=if permanent{59.}else{118.};
        let h=42.+48.+148.+mode_h+128.+80.+err_h+if wipe{100.}else{0.};
        let b=self.dialog_scroll(f,l,Panel::Server,"serverDialog",440.,h);
        let server=&self.ui.data["server"];
        let enabled=!waiting&&!self.ui.running();
        let head=b.row(0.,32.);
        f.text(head.trim(42.),string(&server["name"],"Сервер"),16.,700.,p.text);
        f.button("serverDialogClose",head.end(32.),"close","",Button::Plain,true,"Закрыть");
        let mut y=48.;
        for (id,name,hint) in [("serverRename","Название",""),("serverAddress","Адрес","123.45.67.89")]{
            f.text(b.row(y,16.),name,13.,600.,p.soft);
            self.inputs.entry(id.into()).or_default().paint(f,id,b.row(y+22.,40.),hint,14.);
            y+=74.;
        }
        let toggle=b.row(y,44.);
        f.hit("serverPermanent",toggle,Role::Button,enabled,"Постоянная ссылка");
        let track=toggle.at(0.,1.,36.,20.);
        f.fill(track,10.,if permanent{p.accent}else{p.edge_strong});
        f.fill(track.at(if permanent{18.}else{2.},2.,16.,16.),8.,gpui::rgb(0xffffff));
        f.text(toggle.row(0.,20.).skip(48.),"Постоянная ссылка",14.,600.,p.text);
        let note=if permanent{"Один адрес навсегда — раздайте его раз и не меняйте."}
            else{"Случайный адрес. Можно сменить в любой момент — старая ссылка перестанет открываться."};
        f.paragraph(toggle.row(23.,35.).skip(48.),note,12.,400.,17.4,p.muted,false);
        if !permanent{f.button("serverNewLink",b.row(y+66.,36.).left(150.),"","Сменить адрес",Button::Normal,enabled,"");}
        y+=mode_h;
        f.text(b.row(y,16.),"Ключ для друзей",13.,600.,p.soft);
        let code=b.row(y+22.,40.);
        f.plate(code,10.,p.bg,1.,p.edge);
        let visible=server["revealed"]==true;
        let key=if visible{string(&server["secret"],"")}else{"••••••••••••"};
        f.label(code.skip(12.).trim(80.),key,"JetBrains Mono",13.,500.,p.soft,TextAlign::Left);
        f.button("revealServerKey",code.end(76.).left(36.).square(32.),if visible{"eye-off"}else{"eye"},"",Button::Plain,!waiting,"Показать ключ");
        f.button("copyServerKey",code.end(38.).square(32.),"copy","",Button::Plain,!waiting,"Скопировать ключ");
        f.paragraph(b.row(y+74.,42.),"Передайте другу — он подключит ваш сервер у себя.",13.,400.,19.5,p.muted,false);
        y+=128.;
        if err_h>0.{
            f.paragraph(b.row(y,err_h-10.),string(&server["error"],""),12.,400.,17.4,p.live_text,false);
            y+=err_h;
        }
        if wipe{
            f.text(b.row(y,18.),"Программа трансляции будет удалена с машины.",13.,400.,p.muted);
            f.text(b.row(y+26.,16.),"Пароль root",13.,600.,p.soft);
            let input=self.inputs.entry("wipePassword".into()).or_default();
            input.secret=true;
            input.paint(f,"wipePassword",b.row(y+48.,40.),"",14.);
            y+=100.;
        }
        let actions=b.row(y,36.);
        f.button("serverForget",actions.end(337.).left(157.),"","Убрать из списка",Button::Danger,enabled,"");
        f.button("serverWipe",actions.end(172.),"",if wipe{"Снести"}else{"Снести с машины…"},Button::Danger,enabled,"");
        f.button("saveServer",b.row(y+44.,36.).end(115.),"","Сохранить",Button::Primary,enabled,"");
    }
}
