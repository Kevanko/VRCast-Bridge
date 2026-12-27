use crate::{
    Bridge, edit::Edit, geometry::{Layout,Rect}, model::{Panel,elapsed,string},
    painting::{Button,Frame,Role,gradient,mix},
};
use gpui::{TextAlign,rgba};
use serde_json::Value;

pub const AUDIO:[(&str,&str,&str);5]=[
    ("process","Звук выбранного окна","Звук выбранного окна и его дочерних процессов."),
    ("system","Всё, что слышно в Windows","Устройство вывода Windows по умолчанию."),
    ("output","Отдельный выход звука","Колонки, наушники или HDMI-звук нужного монитора."),
    ("device","Микрофон","Микрофон или виртуальный вход."),
    ("none","Без звука","Эфир без звука."),
];

impl Frame {
    pub fn summary(&mut self,id:&str,r:Rect,text:&str,open:bool){
        let p=self.palette;
        self.fill(r.row(0.,1.),0.,p.edge);
        self.hit(id,r.row(1.,r.h-1.),Role::Button,true,text);
        let inline=id=="audioMoreSummary";
        let row=r.row(1.,r.h-1.).inset(if inline{12.}else{4.},0.);
        self.text(row.trim(22.),text,if r.h>=41.{14.}else{13.},if inline{500.}else{600.},
            if self.hover==id{p.text}else if inline{p.muted}else{p.soft});
        let i=row.end(14.);
        self.icon(i,if open{"chevron-up"}else{"chevron"},14.,p.muted);
    }
    pub fn slider(&mut self,id:&str,r:Rect,value:f32,buffered:f32,enabled:bool,tip:&str){
        self.hit(id,r,Role::Slider,enabled,tip);
        let p=self.palette;
        let bar=r.centered(r.w,4.);
        self.fill(bar,2.,p.edge);
        if buffered>value {self.fill(bar.left(r.w*buffered.clamp(0.,1.)),2.,mix(p.edge,p.text,0.3));}
        let width=(r.w-14.)*value.clamp(0.,1.);
        self.fill(bar.left(width+7.),2.,p.accent);
        let handle=r.col(width,14.).square(14.);
        self.shadow(handle,7.,1.,4.,0.,rgba(0x00000080));
        self.fill(handle,7.,if enabled {p.text}else{p.muted});
    }
    pub fn select(&mut self,id:&str,r:Rect,title:&str,enabled:bool){
        let p=self.palette;
        self.hit(id,r,Role::Button,enabled,title);
        self.field_bg(r,10.,self.hover==id,self.focus==id);
        self.text(r.skip(13.).trim(32.),title,14.,400.,if enabled{p.text}else{p.muted});
        self.icon(r.end(34.),"chevron",14.,p.muted);
    }
    pub fn switch(&mut self,id:&str,r:Rect,checked:bool,enabled:bool,title:&str,desc:&str){
        let p=self.palette;
        self.hit(id,r,Role::Button,enabled,title);
        let text=r.skip(48.);
        let opacity=self.transform.alpha;
        if !enabled{self.transform.alpha*=0.5;}
        let title_h=self.wrapped(title,text.w,14.,600.).len() as f32*19.59*self.scale;
        self.paragraph(text.row(0.,title_h),title,14.,600.,19.59*self.scale,p.text,false);
        self.paragraph(text.row(title_h+3.,r.h-title_h-3.),desc,12.,400.,18.*self.scale,p.muted,false);
        let b=r.at(0.,1.,36.,20.);
        self.mark(id,b);
        self.fill(b,10.,if checked {p.accent}else{p.edge_strong});
        self.fill(b.at(if checked{18.}else{2.},2.,16.,16.),8.,p.on_accent);
        self.transform.alpha=opacity;
    }
}

impl Bridge{
    pub fn capture_labels(&self)->(String,&'static str){
        let c=self.ui.config();
        let title=match c["captureMode"].as_str(){
            Some("window")=>self.source_for("windows","handle",&c["captureWindowHandle"]).map_or_else(
                ||"Окно не выбрано".into(),|item|format!("Окно «{}»",string(&item["title"],""))),
            Some("region")=>format!("Область {}×{}",c["regionWidth"],c["regionHeight"]),
            Some("desktop")=>"Все мониторы".into(),
            _=>self.source_for("monitors","id",&c["captureMonitorId"]).map_or_else(
                ||"Автовыбор основного".into(),|item|format!("{} · {}×{}",string(&item["name"],""),item["width"],item["height"])),
        };
        let sub=AUDIO.iter().find(|row|c["audioMode"]==row.0).unwrap_or(&AUDIO[1]).1;
        (title,sub)
    }
    fn source_for(&self,group:&str,key:&str,id:&Value)->Option<&Value>{
        if id.is_null() || id=="" {return None;}
        self.ui.sources[group].as_array()?.iter().find(|v|v[key]==*id)
    }
    pub fn screen_controls(&mut self,f:&mut Frame,r:Rect){
        let p=f.palette;
        let cfg=self.ui.config();
        let mode=string(&cfg["captureMode"],"monitor");
        let audio=string(&cfg["audioMode"],"system");
        let live=self.ui.running() && self.ui.status["activeKind"]=="screen";
        let dirty=self.ui.status["captureDirty"]==true;
        let hint=if dirty{"Изменения ещё не в показе"}else{"Экран в показе — изменения применятся по кнопке"};
        let hint_h=if live{16.*f.wrapped(hint,r.w-56.,13.,400.).len() as f32}else{0.};
        let footer=if live{77.+hint_h}else{0.};
        let scroll_area=r.row(0.,(r.h-footer).max(0.));
        let old=f.clip;
        f.clip=old.intersect(scroll_area);
        f.hit("screenScroll",scroll_area,Role::Scroll,true,"");
        f.scroll_scope=Some(("screenScroll",scroll_area));
        let scroll=self.ui.scroll.get("screenScroll").copied().unwrap_or(0.);
        let b=r.inset(20.,0.).offset(0.,-scroll);
        let mut y=0.;
        let extra=self.ui.expand.contains("captureMoreSummary");
        for (i,pair) in [[("monitor","Весь экран"),("window","Окно")],[("region","Область"),("desktop","Все мониторы")]].iter().enumerate(){
            if i==1{
                f.mark("captureMore",b.row(y,if extra{115.}else{37.}));
                f.summary("captureMoreSummary",b.row(y,37.),"Ещё",extra);
                y+=if extra{43.}else{53.};
                if !extra{break;}
            }
            f.mark(if i==0{"captureCards"}else{"captureMoreCards"},b.row(y,64.));
            for (j,(value,label)) in pair.iter().enumerate(){
                let card=b.at((b.w+8.)/2.*j as f32,y,(b.w-8.)/2.,64.);
                let selected=mode==*value;
                let id=format!("capture:{value}");
                f.hit(&id,card,Role::Button,true,label);
                let old=f.press(&id,card,0.985);
                f.plate(card,12.,if selected{p.accent_soft}else{p.surface},1.,
                    if selected{p.accent}else{mix(p.edge,p.edge_strong,f.heat(&id))});
                let label_box=card.inset(15.,0.);
                let lines=f.wrapped(label,label_box.w,14.,600.).len() as f32;
                f.paragraph(label_box.centered(label_box.w,18.*lines),label,14.,600.,18.,p.text,false);
                f.transform=old;
            }
            y+=if i==0{84.}else{88.};
        }
        let (monitor,_)=self.capture_labels();
        if mode=="monitor"{
            f.mark("monitorFields",b.row(y,64.));
            f.text(b.row(y,16.),"Какой монитор",13.,600.,p.soft);
            f.select("monitorSource",b.row(y+24.,40.),&monitor,true);
            y+=80.;
        }
        if mode=="window"||audio=="process"{
            f.mark("windowFields",b.row(y,64.));
            let selected=self.source_for("windows","handle",&cfg["captureWindowHandle"]);
            let value=selected.map_or("Выберите окно",|row|string(&row["title"],"Выберите окно"));
            f.text(b.row(y,16.),"Окно",13.,600.,p.soft);
            let button=b.row(y+24.,40.).trim(48.);
            f.hit("windowPickerButton",button,Role::Button,true,value);
            f.field_bg(button,10.,f.hover=="windowPickerButton",f.focus=="windowPickerButton");
            let mut title=button.skip(13.).trim(36.);
            if let Some(image)=self.window_icons.get(string(&cfg["captureWindowHandle"],"")){
                f.image(title.left(18.).square(18.),4.,image.clone(),false);
                title=title.skip(28.);
            }
            if selected.is_some(){f.verbatim(title,value,f.font,14.,500.,p.text,TextAlign::Left);}
            else{f.text(title,value,14.,500.,p.text);}
            f.icon(button.end(40.),"chevron",14.,p.muted);
            f.button("refreshSources",b.row(y+24.,40.).end(40.),"refresh","",Button::Normal,true,"Обновить список окон");
            y+=80.;
        }
        if mode=="region"{
            let label_h=16.8*f.scale;
            f.mark("regionFields",b.row(y,84.+label_h));
            f.button("selectRegion",b.row(y,36.),"target","Выделить область мышью",Button::Normal,true,"");
            let cell=(b.w-18.)/4.;
            for (i,(id,name)) in [("regionX","X"),("regionY","Y"),("regionWidth","Ш"),("regionHeight","В")].iter().enumerate(){
                let cell=b.at(i as f32*(cell+6.),y+44.,cell,40.+label_h);
                f.text(cell.row(0.,label_h),name,12.,400.,p.muted);
                self.inputs.entry(id.to_string()).or_insert_with(||Edit::from(cfg[id.to_owned()].to_string())).paint(f,id,cell.row(label_h+4.,36.),"",13.);
            }
            y+=100.+label_h;
        }
        f.text(b.row(y,16.),"Звук в эфире",13.,600.,p.soft);
        y+=24.;
        let extra=self.ui.expand.contains("audioMoreSummary");
        let cards=b.row(y,if extra{219.}else{111.});
        f.mark("audioCards",cards);
        f.plate(cards,12.,rgba(0),1.,p.edge);
        y+=1.;
        for (i,(value,label,_)) in AUDIO.iter().enumerate(){
            if i==2{
                f.mark("audioMore",b.row(y,if extra{145.}else{37.}).inset(1.,0.));
                f.summary("audioMoreSummary",b.row(y,37.).inset(1.,0.),"Ещё",extra);
                y+=37.;
                if !extra{break;}
            }
            let row=b.row(y,36.).inset(1.,0.);
            let id=format!("audio:{value}");
            f.hit(&id,row,Role::Button,true,label);
            let pressed=f.press(&id,row,0.985);
            let on=audio==*value;
            let heat=f.heat(&id);
            if on || heat>0.{f.fill(row,if i==0 || i==4{10.}else{0.},if on{p.accent_soft}else{p.surface.opacity(heat)});}
            if i>0{f.fill(row.row(0.,1.),0.,p.edge);}
            let row=if i>0{row.row(1.,35.)}else{row};
            let radio=row.col(12.,16.).square(16.);
            f.border(radio,8.,1.5,if on{p.accent}else{p.faint});
            if on{f.fill(radio.square(8.),4.,p.accent);}
            f.text(row.skip(40.).trim(12.),label,14.,if on{500.}else{400.},if on{p.text}else{mix(p.soft,p.text,heat)});
            f.transform=pressed;
            y+=36.;
        }
        y+=9.;
        f.mark("audioHelp",b.row(y,18.));
        f.text(b.row(y,18.),AUDIO.iter().find(|v|v.0==audio).unwrap_or(&AUDIO[1]).2,12.,400.,p.muted);
        y+=34.;
        if audio=="device"||audio=="output"{
            let (id,caption,value)=if audio=="output"{
                ("audioOutput","Какой выход",self.source_for("audioOutputs","id",&cfg["audioOutputId"]).map_or("Выберите выход",|row|string(&row["name"],"")))
            }else{("audioDevice","Какой микрофон",string(&cfg["captureAudioDevice"],"Выберите вход"))};
            f.text(b.row(y,16.),caption,13.,600.,p.soft);
            f.select(id,b.row(y+24.,40.),value,true);
            y+=80.;
        }
        let volume=(cfg["captureVolume"].as_f64().unwrap_or(1.5)*100.).round();
        f.text(b.row(y,16.),"Громкость в эфире",13.,500.,p.soft);
        f.label(b.row(y,16.),&format!("{volume}%"),"JetBrains Mono",12.,500.,p.muted,TextAlign::Right);
        f.slider("captureVolume",b.row(y+26.,14.),volume as f32/600.,0.,audio!="none","Громкость в эфире");
        y+=56.;
        if audio=="process"{
            f.text(b.row(y,16.),"У вас в наушниках",13.,600.,p.soft);
            let current=cfg["localAppVolume"].as_f64().unwrap_or(1.);
            f.segments(b.row(y+24.,38.),&[("localAppVolume:100","100%"),("localAppVolume:35","35%"),
                ("localAppVolume:15","15%"),("localAppVolume:5","5%")],
                &format!("localAppVolume:{}",(current*100.).round()),&[]);
            // Label, gap, segmented volume, field gap and mute-row margin.
            y+=16.+8.+38.+8.+12.;
            f.fill(b.row(y,1.),0.,p.edge);
            y+=13.;
            let checked=cfg["muteLocalApp"]==true;
            let missing=self.ui.sources["audioOutputs"].is_array() && crate::choices::mute_target(&self.ui).is_none();
            let title="Не слышать приложение у себя";
            let note="Звук приложения уходит в программу и не идёт в наушники, в эфире громкость прежняя. После остановки всё вернётся.";
            let height=3.+f.scale*(f.wrapped(title,b.w-48.,14.,600.).len() as f32*19.59
                +f.wrapped(note,b.w-48.,12.,400.).len() as f32*18.);
            f.switch("muteLocalApp",b.row(y,height),checked,checked||!missing,title,note);
            y+=height+8.;
            if missing{
                let info="Некуда увести звук: нужен беззвучный выход.";
                let line_h=18.;
                let lines=f.wrapped(info,b.w,12.,400.);
                let info_h=lines.len() as f32*line_h;
                let end=lines.last().map_or(0.,|s|f.measure(s,12.,400.))+f.measure(" ",12.,400.);
                let width=f.control_width("Настроить",12.,400.);
                let inline=end+width<=b.w;
                let h=if inline{info_h}else{info_h+line_h};
                f.mark("muteSetupNote",b.row(y,h));
                f.paragraph(b.row(y,info_h),info,12.,400.,line_h,p.muted,false);
                let area=b.row(y+h-line_h,line_h).skip(if inline{end}else{0.}).left(width);
                f.hit("openMuteSettings",area,Role::Button,true,"Настроить");
                f.text(area.inset(-1.,0.),"Настроить",12.,400.,p.accent_strong);
                f.fill(area.row(15.,1.),0.,p.accent_strong);
                y+=h;
            }
        }
        let limit=(y-scroll_area.h+24.).max(0.);
        self.scroll_limits.insert("screenScroll".into(),limit);
        f.scroll_scope=None;
        f.clip=old;
        if live{
            let area=r.row(r.h-footer,footer);
            f.mark("panelApply",area);
            f.fill(area,0.,p.surface);
            f.fill(area.row(0.,1.),0.,p.edge);
            let row=area.row(15.,hint_h).inset(20.,0.);
            f.mark("applyHint",row);
            f.fill(row.left(8.).square(8.),4.,if dirty{p.cue}else{p.live});
            let hint_text=row.skip(16.);
            f.mark("applyHintText",hint_text.left(f.measure(hint,13.,400.).min(hint_text.w)));
            f.paragraph(row.skip(16.),hint,13.,400.,16.,if dirty{p.cue}else{p.live_text},false);
            f.button("applyCapture",area.row(25.+hint_h,36.).inset(20.,0.),"","Применить в показе",Button::Primary,
                dirty && !self.ui.busy && self.ui.status["playback"]["busy"]!=true,"");
        }
    }

    pub fn thumbnail(&self,f:&mut Frame,uri:&Value,area:Rect,radius:f32)->bool{
        let Some(url)=uri.as_str().filter(|s|!s.is_empty() && s.len()<=4096) else{return false};
        if !area.intersect(f.clip).visible(){return false;}
        if !f.pictures.iter().any(|key|key==url) && f.pictures.len()<64{
            f.pictures.push(url.to_owned());
        }
        let Some(image)=self.pictures.get(url) else{return false};
        f.image(area,radius,image.clone(),true);
        true
    }

    pub fn queue_rows(&mut self,f:&mut Frame,r:Rect){
        let p=f.palette;
        let old=f.clip;
        f.clip=old.intersect(r);
        f.hit("queueScroll",r,Role::Scroll,true,"");
        let queue=self.ui.queue();
        let length=queue.len();
        let card=crate::tracks::Card::from(&self.ui);
        let extra=card.as_ref().map_or(0.,|c|c.height);
        let focus=card.as_ref().map_or(usize::MAX,|c|c.index);
        let limit=(length as f32*64.+extra+20.-r.h).max(0.);
        self.scroll_limits.insert("queueScroll".into(),limit);
        let drag=self.dragging_queue_row().and_then(|(id,pointer)|{
            let from=queue.iter().position(|item|item["id"]==id)?;
            let to=self.queue_drop_index(r,pointer)?;
            Some((from,to))
        });
        let scroll=self.ui.scroll.get("queueScroll").copied().unwrap_or(0.).min(limit);
        let first=((scroll-extra).max(0.)/64.) as usize;
        let count=((r.h+extra)/64.).ceil() as usize+2;
        for (i,item) in queue.iter().enumerate().skip(first).take(count){
            let id=string(&item["id"],"");
            let name=string(&item["title"],string(&item["url"],"Видео"));
            let y=12.+i as f32*64.-scroll+if i>focus{extra}else{0.};
            let block=r.inset(12.,0.).row(y,60.+if i==focus{extra}else{0.});
            if !block.intersect(f.clip).visible(){continue;}
            let row=block.row(0.,60.);
            let playing=self.ui.running() && self.ui.status["currentId"]==id;
            let selected=!self.ui.running() && self.ui.selected==id;
            if item["local"]==true && item["unavailable"]!=true && !playing && !selected
                && !self.subtitle_scan.seen.contains(id) && !self.track_labels.contains_key(id){
                f.subtitle_rows.push(i);
            }
            let key=format!("item:{id}");
            let hot=f.hover.ends_with(&format!(":{id}"));
            f.hit(&key,row,Role::Row,true,name);
            // The row receives the click. Its card and the row share the
            // same visual outline in the published client.
            f.mark(&key,block);
            if playing || selected{
                if f.midnight(){
                    f.plate(block,12.,gpui::linear_gradient(90.,
                        gpui::linear_color_stop(rgba(0x8a5cff29),0.),
                        gpui::linear_color_stop(rgba(0x8a5cff0a),1.)),1.,rgba(0xaa8cff47));
                }else{f.plate(block,12.,p.accent_soft,1.,p.accent_line);}
                if selected || f.midnight(){f.fill(block.left(3.).inset(0.,7.),1.5,p.accent);}
            }else if hot{f.plate(block,12.,if f.midnight(){rgba(0x9eacff0d)}else{p.surface},1.,p.edge);}
            let index=row.col(8.,16.);
            if hot{
                let grip=format!("grip:{id}");
                f.hit(&grip,index,Role::Row,true,"Переместить");
                f.icon(index,"grip",14.,p.muted);
            }else if playing{
                for (j,base) in [8.,14.,6.].iter().enumerate(){
                    let t=(self.started.elapsed().as_secs_f32()+j as f32*0.3)/0.9;
                    let h=base*(0.45+0.55*(t%2.-1.).abs());
                    f.fill(index.at(1.5+j as f32*5.,37.-h,3.,h),1.5,p.live);
                }
            }else{f.label(index,&(i+1).to_string(),"JetBrains Mono",12.,500.,p.faint,TextAlign::Center);}
            let art=row.at(36.,12.,64.,36.);
            f.fill(art,6.,gradient(p.raise,p.sel));
            if !self.thumbnail(f,&item["thumbnail"],art,6.){f.icon(art,"note",16.,p.accent_strong);}
            if let Some(duration)=item["duration"].as_f64().filter(|v|*v>0.){
                let time=elapsed(duration);
                let width=(time.len() as f32 * 6. * f.scale+8.).min(art.w-6.);
                let badge=art.at(3.,art.h-18.,width,15.);
                f.fill(badge,4.,rgba(0x000000cc));
                f.label(badge,&time,"JetBrains Mono",10.,600.,rgba(0xffffffff),TextAlign::Center);
            }
            if item["unavailable"]==true{f.fill(art,6.,p.side.opacity(0.55));}
            if !playing && (hot || f.keyboard && f.focus==key){
                f.fill(art,6.,rgba(0x00000080));
                let circle=art.square(26.);
                f.shadow(circle,13.,2.,8.,0.,rgba(0x00000073));
                f.fill(circle,13.,rgba(0xfffffff0));
                f.icon(circle.offset(1.,0.),"play",12.,rgba(0x14121aff));
            }
            let title=row.skip(112.).trim(40.);
            f.verbatim(title.row(11.,18.),name,f.font,14.,if playing{600.}else{500.},p.text,TextAlign::Left);
            let source=crate::tracks::source(item);
            let (badge,color)=if item["unavailable"]==true{("недоступен — пропускается",p.live_text)}
                else if playing{("",p.muted)}
                else if selected{("Начнётся с него",p.live_text)}
                else if self.ui.local_preview==id{("Смотрите здесь",p.ok_text)}
                else if self.ui.status["cache"]["downloading"].as_array().is_some_and(|ids|ids.iter().any(|entry|entry==id)){("Скачиваю…",p.cue)}
                else{("",p.muted)};
            let sub=title.row(33.,16.);
            if !playing && badge.is_empty() && let Some(label)=self.track_labels.get(id){
                f.icon(sub.left(13.),"check",13.,p.ok_text);
                f.text(sub.skip(16.),label,12.,400.,p.ok_text);
            }else if badge.is_empty(){f.text(sub,&source,12.,400.,p.muted);}
            else{
                let width=f.measure(&source,12.,400.).min((sub.w-f.measure(badge,12.,400.)-16.).max(0.));
                if width>10.{
                    f.text(sub.left(width),&source,12.,400.,p.muted);
                    f.fill(sub.col(width+6.,3.).square(3.),1.5,p.faint);
                    f.text(sub.skip(width+15.),badge,12.,400.,color);
                }else{f.text(sub,badge,12.,400.,color);}
            }
            f.button(&format!("remove:{id}"),row.end(37.).left(32.).square(32.),"close","",Button::Plain,true,"Убрать из очереди");
            if let Some(card)=&card && card.index==i{
                card.paint(f,block.row(59.,extra),self.ui.data["trackSaving"]!=true);
            }
            if let Some((from,to))=drag && from!=to && to==i{
                let edge=if to<from{block.y}else{block.bottom()-1.};
                f.fill(block.at(1.,edge-block.y,block.w-2.,2.),1.,p.accent);
            }
        }
        f.clip=old;
    }

    pub fn queue_drop_index(&self,bounds:Rect,pointer:gpui::Point<gpui::Pixels>)->Option<usize>{
        let last=self.ui.queue().len().checked_sub(1)?;
        if !bounds.contains(pointer){return None;}
        let limit=self.scroll_limits.get("queueScroll").copied().unwrap_or_default();
        let scroll=self.ui.scroll.get("queueScroll").copied().unwrap_or_default().min(limit);
        let mut y=f32::from(pointer.y)-bounds.y+scroll-12.;
        if let Some(card)=crate::tracks::Card::from(&self.ui){
            let card_start=card.index as f32*64.+60.;
            y-=(y-card_start).clamp(0.,card.height);
        }
        Some(((y/64.) as usize).min(last))
    }

    pub fn transport(&self,f:&mut Frame,r:Rect,l:Layout){
        let p=f.palette;
        f.mark("playerUi",l.deck);
        let s=&self.ui.status;
        let pos=s["progress"]["elapsed"].as_f64().unwrap_or(0.);
        let duration=s["progress"]["duration"].as_f64().unwrap_or(0.);
        let seek=r.row(0.,16.);
        f.mark("elapsedTime",seek.left(52.).centered(52.,17.*f.scale));
        f.mark("totalTime",seek.end(52.).centered(52.,17.*f.scale));
        f.label(seek.left(52.),&elapsed(pos),"JetBrains Mono",13.,500.,p.text,TextAlign::Left);
        f.label(seek.end(52.),&elapsed(duration),"JetBrains Mono",13.,500.,p.soft,TextAlign::Right);
        f.slider("seekBar",seek.inset(64.,1.),(pos/duration.max(1.)) as f32,s["progress"]["buffered"].as_f64().unwrap_or(0.) as f32,
            duration>0. && s["playback"]["busy"]!=true,"Перемотка");
        let row=r.row(if l.short{26.}else{30.},44.);
        if self.ui.running(){
            f.button("previousTrack",row.left(40.).square(40.),"prev","",Button::Plain,true,"Предыдущее");
            f.button("nextTrack",row.col(92.,40.).square(40.),"next","",Button::Plain,true,"Следующее");
        }
        let play=row.col(44.,44.);
        f.plate(play,12.,p.accent_soft,1.,p.accent_line);
        let paused=s["playback"]["paused"]==true;
        f.hit("togglePause",play,Role::Button,!self.ui.busy,if paused{"Продолжить"}else{"Пауза"});
        f.icon(play,if paused{"play"}else{"pause"},20.,p.accent_strong);
        let compact=l.window.w<=1320.;
        let gap=if compact{14.}else{20.};
        let width=if l.narrow{0.}else if compact{150.+gap}else{180.+gap};
        if self.ui.running(){
        let tempo=self.ui.playback_speed();
        let label=format!("{tempo}×");
        let speed_width=(f.control_face_width(&label,"JetBrains Mono",13.,500.)+22.).max(44.);
        let chips=row.trim(width).end(speed_width+44.).inset(0.,4.);
        let speed=chips.left(speed_width);
        let repeat=chips.end(36.);
        let loop_mode=self.ui.loop_mode();
        let loop_on=loop_mode!="once";
        let speed_open=self.ui.panel==Panel::Speed;
        let loop_open=self.ui.panel==Panel::Loop;
        f.hit("speedSelect",speed,Role::Button,true,&format!("Скорость воспроизведения: {label}"));
        let chip=|f:&mut Frame,r:Rect,active:bool,open:bool,hover:bool|{
            if active{f.fill(r,8.,p.accent_soft);}
            f.border(r,8.,1.,if open||hover&&!active{p.edge_strong}else if active{p.accent_line}else{p.edge});
            if open||hover&&!active{p.text}else if active{p.accent_strong}else{p.soft}
        };
        let hover=f.hover=="speedSelect";
        let color=chip(f,speed,tempo!=1.,speed_open,hover);
        f.label(speed,&label,"JetBrains Mono",13.,500.,color,TextAlign::Center);
        f.hit("loopSelect",repeat,Role::Button,true,match loop_mode{
            "one"=>"Повтор трека","all"=>"Повтор очереди",_=>"Без повтора"
        });
        let hover=f.hover=="loopSelect";
        let color=chip(f,repeat,loop_on,loop_open,hover);
        f.icon(repeat,if loop_mode=="one"{"repeat-one"}else{"repeat"},18.,color);
        let active=string(&s["currentId"],"");
        if let Some(i)=self.ui.queue().iter().position(|q|q["id"]==active)
            && let Some(next)=self.ui.queue().get(i+1).or_else(||if loop_mode=="all"{self.ui.queue().first()}else{None})
            && next["id"]!=active{
            let title=row.skip(132.+gap).trim(width+chips.w+gap);
            let title=title.centered(title.w,39.);
            f.mark("nowNext",title);
            f.text(title.row(0.,17.),"Дальше",13.,400.,p.soft.opacity(0.8));
            f.verbatim(title.row(19.,20.),string(&next["title"],"Видео"),f.font,14.,500.,p.text,TextAlign::Left);
        }
        }
        if !l.narrow{
            let area=row.end(width-gap);
            f.fill(area.left(1.).inset(0.,13.),0.,p.edge);
            let volume=area.skip(if compact{15.}else{21.});
            f.icon(volume.left(18.),"sound",18.,p.accent_strong);
            f.slider("mediaVolume",volume.skip(30.).inset(0.,15.),s["config"]["mediaVolume"].as_f64().unwrap_or(1.) as f32/4.,0.,true,"Громкость в эфире");
        }
    }
}
