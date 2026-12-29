use crate::{
    Bridge, geometry::{Layout,Rect,ease,rect}, model::{Panel,decimal,string},
    painting::{Button,Frame,Role,Transition,gradient,mix},
};
use gpui::{rgb,rgba};

fn panel_progress(modal:bool,ms:f32,closing:bool)->f32{
    let k=ease(ms/if modal&&!closing{180.}else{140.});
    if closing{1.-k}else{k}
}

pub fn backdrop_progress(ui:&crate::model::Ui)->f32{
    if ui.parent.as_ref().is_some_and(|p|p.0.dialog()) ||
        (ui.panel==Panel::Select && matches!(ui.data["select"]["parent"].as_str(),Some("settings"|"add"))) {
        return 1.;
    }
    if ui.panel.dialog(){panel_progress(true,ui.panel_elapsed(),ui.closing)}else{0.}
}

impl Frame {
    pub fn popup(&mut self, id:&str,r:Rect,panel:Panel,ms:f32,closing:bool){
        let modal=panel.dialog();
        let p=self.palette;
        let progress=panel_progress(modal,ms,closing);
        if panel.popup_anchor().is_some(){
            self.hits.retain(|h|h.role==Role::Button && h.enabled);
        }else{
            self.hits.clear();
        }
        self.hit("outside",self.window,Role::Dismiss,true,"");
        if self.hits.last().is_some_and(|h|h.id=="outside"){
            // Background buttons take priority over dismissal. The panel is added last.
            self.hits.rotate_right(1);
        }
        if modal{
            self.backdrop=0.;
            let backdrop=if self.midnight(){rgba(0x03040a99)}else{p.shade};
            self.fill(self.window,0.,backdrop.opacity(progress));
        }
        let offset=if modal {r.h*if closing{0.01}else{0.02}} else {-4.};
        self.transform=Transition{anchor:r,zoom:0.98+progress*0.02,dy:offset*(1.-progress),alpha:progress};
        self.mark(id,r);
        self.hit("panel",r,Role::Block,true,"");
        let radius=if modal{20.}else{14.};
        if self.midnight(){
            self.shadow(r,radius,40.,100.,0.,rgba(0x000000b3));
            self.fill(r,radius,rgb(0x0c0f20));
            self.hair(r,radius,true);
        }else{
            self.shadow(r,radius,24.,64.,0.,rgba(0x0000008c));
            self.plate(r,radius,p.menu,1.,p.edge_strong);
        }
        self.clip=r.inset(1.,1.);
    }

    fn quality_cells<const N:usize>(&self,labels:&[(&str,&str);N],selected:&str,
        running:bool,reference:[f32;N],space:f32,padding:f32)->(f32,[f32;N])
    {
        let edge=8.+2.*N.saturating_sub(1) as f32;
        // Use the same intrinsic widths as the reference buttons. During
        // a broadcast reserve room for the bold state in every cell.
        let cells=if self.default_linux_metrics(){reference}else{
            labels.map(|(id,label)|padding+self.control_width(label,13.,if running||id==selected{600.}else{500.}))
        };
        let total=cells.iter().sum::<f32>();
        let available=(space-edge).max(0.);
        let factor=(available/total.max(1.)).min(1.);
        // The stacked bitrate selector distributes leftover space evenly.
        let extra=if padding==0.{(available-total).max(0.)/N as f32}else{0.};
        let widths=cells.map(|w|w*factor+extra);
        (edge+widths.iter().sum::<f32>(),widths)
    }

    pub fn segments(&mut self,r:Rect,items:&[(&str,&str)],selected:&str,widths:&[f32]){
        let p=self.palette;
        if self.midnight(){self.fill(r,10.,rgba(0x9eacff0a));self.hair(r,10.,false);}
        else{self.plate(r,10.,p.bg,1.,p.edge);}
        let cell=(r.w-8.-(items.len() as f32-1.)*2.)/items.len() as f32;
        let mut x=4.;
        for (i,(id,label)) in items.iter().copied().enumerate(){
            let width=widths.get(i).copied().unwrap_or(cell);
            let b=r.at(x,4.,width,r.h-8.);
            self.hit(id,b,Role::Button,true,label);
            let outer=self.press(id,b,0.94);
            let on=id==selected;
            if on{
                if self.midnight(){self.fill(b,7.,rgba(0x9eacff1f));self.hair(b,7.,true);}
                else{self.fill(b,7.,p.sel);}
            }
            let size=if id.starts_with("scale:"){(11.+i as f32*2.)/self.scale}else{13.};
            self.center(b,label,size,if on||id.starts_with("scale:"){600.}else{500.},if on{p.text}else{crate::painting::mix(p.muted,p.text,self.heat(id))});
            self.transform=outer;
            x+=width+2.;
        }
    }
}

fn popup_view(window:Rect,menu:Rect,max_height:f32)->Rect{
    let right=(window.right()-menu.w-8.).max(window.x+8.);
    let bottom=(window.bottom()-8.).max(window.y);
    let x=menu.x.clamp(window.x+8.,right);
    let y=menu.y.clamp(window.y,bottom);
    rect(x,y,menu.w,menu.h.min(max_height.max(0.)).min(bottom-y))
}

#[cfg(test)]
mod tests{
    use super::*;

    #[test]
    fn reduced_motion_opens_real_panels_on_the_first_frame_and_returns_to_the_parent(){
        let mut ui=crate::model::Ui::default();
        for panel in [Panel::Quality,Panel::Delivery,Panel::Settings,Panel::Update] {
            ui.open(panel);
            assert!(!ui.advance_panel(true));
            assert_eq!(panel_progress(panel.dialog(),ui.panel_elapsed(),ui.closing),1.);
            assert_eq!(backdrop_progress(&ui),if panel.dialog(){1.}else{0.});
            assert!(!ui.advance_panel(false));
            ui.close();
            assert!(!ui.advance_panel(true));
            assert_eq!(ui.panel,Panel::None);
            assert_eq!(backdrop_progress(&ui),0.);
        }
        ui.open(Panel::Settings);
        ui.advance_panel(true);
        ui.open(Panel::Update);
        ui.advance_panel(true);
        ui.close();
        assert!(!ui.advance_panel(true));
        assert_eq!(ui.panel,Panel::Settings);
        assert_eq!(backdrop_progress(&ui),1.);
        ui.animation_ms=Some(17.);
        ui.advance_panel(true);
        assert_eq!(backdrop_progress(&ui),ease(17./180.));
    }

    #[test]
    fn backdrop_follows_the_dialog_and_remains_while_a_child_closes(){
        let mut ui=crate::model::Ui::default();
        ui.open(Panel::Quality);
        assert_eq!(backdrop_progress(&ui),0.);
        ui.open(Panel::Settings);
        ui.animation_ms=Some(0.);
        assert_eq!(backdrop_progress(&ui),0.);
        ui.animation_ms=Some(17.);
        assert_eq!(backdrop_progress(&ui),ease(17./180.));
        ui.open(Panel::Confirm);
        ui.closing=true;
        ui.animation_ms=Some(140.);
        assert_eq!(backdrop_progress(&ui),1.);
        ui.finish_close();
        assert_eq!(ui.panel,Panel::Settings);
        ui.closing=true;
        ui.animation_ms=Some(140.);
        assert_eq!(backdrop_progress(&ui),0.);
    }

    #[test]
    fn popup_view_keeps_the_anchor_and_limits_content_to_the_window(){
        let window=rect(0.,0.,980.,640.);
        let quality=rect(282.,167.,340.,196.);
        assert_eq!(popup_view(window,quality,496.),quality);
        let expanded=rect(282.,167.,340.,502.);
        assert_eq!(popup_view(window,expanded,496.),rect(282.,167.,340.,465.));

        let delivery=rect(-20.,52.5,420.,668.);
        assert_eq!(popup_view(window,delivery,668.),rect(8.,52.5,420.,579.5));
    }
}

impl Bridge {
    fn popup_scroll(&mut self,f:&mut Frame,id:&'static str,view:Rect,content_height:f32)->f32{
        let limit=(content_height-view.h).max(0.);
        self.scroll_limits.insert(id.into(),limit);
        let offset=self.ui.scroll.entry(id.into()).or_default();
        *offset=(*offset).clamp(0.,limit);
        if limit>0.{
            f.hit(id,view,Role::Scroll,true,"");
            f.clip=f.clip.intersect(view);
            f.scroll_scope=Some((id,view));
        }
        *offset
    }

    pub fn overlay(&mut self,f:&mut Frame,l:Layout){
        if let Some(parent)=self.ui.parent.as_ref().map(|p|p.0){
            let top=std::mem::replace(&mut self.ui.panel,parent);
            let closing=std::mem::take(&mut self.ui.closing);
            let stamp=self.ui.panel_since.take();
            let time=self.ui.animation_ms.take();
            match parent{
                Panel::Settings=>self.settings(f),
                Panel::Collections=>self.collection_menu(f),
                _=>{}
            }
            self.ui.panel=top;
            self.ui.closing=closing;
            self.ui.panel_since=stamp;
            self.ui.animation_ms=time;
            f.edit_line=None;
            f.transform=Transition::rest();
            f.clip=l.window;
        }
        let ui=&self.ui;
        let p=f.palette;
        let ms=ui.panel_elapsed();
        match ui.panel{
            Panel::None=>return,
            Panel::Quality=>self.quality_menu(f,l),
            Panel::Delivery=>self.delivery_menu(f,l),
            Panel::Collections=>self.collection_menu(f),
            Panel::Check=>self.check_menu(f,l),
            Panel::Settings=>self.settings(f),
            Panel::Logs=>{
                let filter=string(&ui.data["level"],"important");
                let logs=&ui.status["logs"];
                let ready=logs["level"]==filter;
                let entries=logs["entries"].as_array().filter(|_|ready);
                let width=820f32.min(l.window.w*0.86);
                let height=18.*f.scale;
                let line_width=width-64.;
                let columns=(line_width/(7.2*f.scale)).floor().max(1.) as usize;
                let mut lines=Vec::new();
                let mut content=0.;
                if let Some(entries)=entries {
                    for entry in entries{
                        let code=string(&entry["code"],"");
                        let mut text=format!("{}  {}  {}",string(&entry["time"],""),string(&entry["component"],""),
                            crate::language::translate(string(&entry["message"],""),f.english));
                        if let Some(count)=entry["count"].as_u64().filter(|n|*n>1){text.push_str(&format!("  ×{count}"));}
                        if !code.is_empty(){text.push_str(&format!("  [{code}]"));}
                        let ink=match entry["level"].as_str(){
                            Some("error")=>p.danger,Some("warn")=>p.cue,
                            Some("debug")=>p.soft.opacity(0.65),_=>p.soft,
                        };
                        let card=&logs["problems"][code];
                        let note=if card.is_object(){
                            let mut rows=Vec::new();
                            for (key,weight) in [("title",700.),("cause",400.),("fix",400.)]{
                                rows.extend(f.wrapped(string(&card[key],""),line_width-37.,12.5,weight)
                                    .into_iter().map(|line|(line,weight)));
                            }
                            Some(rows)
                        }else{None};
                        let rows=text.chars().count().div_ceil(columns).max(1) as f32;
                        content+=rows*height+note.as_ref().map_or(0.,|rows|22.+rows.len() as f32*18.125*f.scale);
                        lines.push((text,ink,note));
                    }
                }
                if lines.is_empty(){
                    let empty=if !ready{"Запуск…"}else if filter=="important"{"Ничего важного: проблем и предупреждений нет."}else{"Журнал пуст"};
                    lines.push((crate::language::translate(empty,f.english).into_owned(),p.soft,None));
                    content=height;
                }
                let display=(content+18.).min(l.window.h*0.6);
                let r=l.window.centered(width,96.+display);
                f.popup("logDialog",r,ui.panel,ms,ui.closing);
                let head=r.inset(21.,0.).row(21.,38.);
                let levels=[("important","Важное"),("all","Всё"),("debug","Подробно")];
                let mut widths=levels.map(|(id,label)|24.+f.control_width(label,13.,if id==filter{600.}else{500.}));
                let mut group=widths.iter().sum::<f32>()+12.;
                let folder=f.button_width("Папка",13.,500.,46.,86.);
                let report=f.button_width("Скопировать отчёт",13.,500.,46.,171.);
                let room=(head.w-f.measure("Журнал",16.,700.)-68.).max(0.);
                let full_folder=group+folder+report<=room;
                let folder=if full_folder{folder}else{32.};
                let full_report=group+folder+report<=room;
                let report=if full_report{report}else{32.};
                if group+folder+report>room{
                    let factor=((room-folder-report-12.)/(group-12.)).clamp(0.,1.);
                    widths=widths.map(|w|w*factor);
                    group=widths.iter().sum::<f32>()+12.;
                }
                let buttons=head.end(group+report+folder+60.);
                f.text(head.left((buttons.x-head.x-8.).max(0.)),"Журнал",16.,700.,p.text);
                f.mark("logLevel",buttons.left(group));
                f.segments(buttons.left(group),&levels,filter,&widths);
                f.button("saveReport",buttons.at(group+8.,3.,report,32.),"copy",if full_report{"Скопировать отчёт"}else{""},Button::Normal,true,"Скопировать отчёт");
                f.button("openLogFolder",buttons.at(group+report+16.,3.,folder,32.),"folder-plus",if full_folder{"Папка"}else{""},Button::Normal,true,"Папка");
                f.button("closeLogs",buttons.end(36.).square(36.),"close","",Button::Plain,true,"Закрыть");
                let body=r.inset(21.,0.).row(75.,r.h-96.);
                f.mark("logs",body);
                f.plate(body,10.,p.bg,1.,p.edge);
                f.hit("logsScroll",body,Role::Scroll,true,"");
                let max=(content+18.-body.h).max(0.);
                self.scroll_limits.insert("logsScroll".into(),max);
                let offset=ui.scroll.get("logsScroll").copied().unwrap_or(max).min(max);
                let pane=body.inset(11.,9.);
                f.clip=pane;
                let mut y= -offset;
                for (line,ink,card) in lines{
                    let mut rest=line.as_str();
                    while !rest.is_empty(){
                        let end=rest.char_indices().nth(columns).map_or(rest.len(),|t|t.0);
                        let row=pane.row(y,height);
                        f.verbatim(row,&rest[..end],"JetBrains Mono",12.,400.,ink,gpui::TextAlign::Left);
                        rest=&rest[end..];
                        y+=height;
                    }
                    if let Some(rows)=card{
                        let line=18.125*f.scale;
                        let card=pane.row(y+2.,12.+line*rows.len() as f32).skip(14.);
                        if card.intersect(pane).visible(){
                            f.fill(card,6.,p.sel);
                            f.fill(card.left(3.),1.5,p.accent);
                            for (i,(text,weight)) in rows.into_iter().enumerate(){
                                f.text(card.skip(13.).trim(10.).row(6.+line*i as f32,line),&text,12.5,weight,p.text);
                            }
                        }
                        y+=card.h+10.;
                    }
                    if y>=pane.h{break;}
                }
            },
            Panel::Speed|Panel::Loop=>{
                let speed=ui.panel==Panel::Speed;
                let id=if speed{"speedSelect"}else{"loopSelect"};
                let Some(anchor)=f.marks.get(id).copied() else{return};
                let rows:&[(&str,&str,&'static str)]=if speed{
                    &[("speed:0.5","0,5×",""),("speed:0.75","0,75×",""),("speed:1","1× — обычная",""),
                      ("speed:1.25","1,25×",""),("speed:1.5","1,5×",""),("speed:2","2×","")]
                }else{&[("loop:once","Без повтора","repeat-off"),("loop:all","Повтор очереди","repeat"),("loop:one","Повтор трека","repeat-one")]};
                let choice=ui.playback_choice();
                let h=rows.len() as f32*38.+12.;
                let width=rows.iter().map(|&(key,label,_)|{
                    f.control_width(label,14.,if key==choice{600.}else{400.})+if speed{62.}else{90.}
                }).fold(190_f32,f32::max).min(l.window.w-16.);
                // The original measures getBoundingClientRect on the first
                // frame of .menu:not([hidden]), at 98% of the final size.
                let left=(anchor.x+(anchor.w-width*0.98)/2.).clamp(8.,(l.window.w-width-8.).max(8.));
                let r=rect(left,(anchor.y-h*0.98-8.).max(8.),width,h);
                f.popup(if speed{"speedMenu"}else{"loopMenu"},r,ui.panel,ms,false);
                for (i,&(key,label,icon)) in rows.iter().enumerate(){
                    let row=r.inset(7.,0.).row(7.+i as f32*38.,36.);
                    let selected=key==choice;
                    let hover=f.hover==key || f.keyboard && f.focus==key;
                    let color=if hover||selected{p.text}else{p.soft};
                    f.hit(key,row,Role::Button,true,"");
                    if hover{f.fill(row,8.,p.sel);}
                    let line=row.inset(10.,0.);
                    if !speed{f.icon(line.left(18.),icon,18.,color);}
                    f.text(line.skip(if speed{0.}else{28.}).trim(28.),label,14.,if selected{600.}else{400.},color);
                    if selected{f.icon(line.end(18.),"check",18.,p.accent_strong);}
                }
            },
            _=>self.secondary(f,l),
        }
        f.clip=l.window;
        f.scroll_scope=None;
        f.transform=Transition::rest();
        if self.ui.closing{
            f.hits.clear();
            f.edit_line=None;
        }
    }

    fn quality_menu(&mut self,f:&mut Frame,l:Layout){
        let ui=&self.ui;
        let p=f.palette;
        let advanced=ui.expand.contains("qualityAdvancedSummary");
        let q=ui.quality();
        let (preset,hint)=q.preset();
        let perf=&ui.status["performance"];
        let running=ui.running() && perf["outputProfile"].is_object();
        let profile=if running{&perf["outputProfile"]}else{&perf["desiredProfile"]};
        let bitrate=if running{perf["targetBitrateKbps"].as_f64()}else{None}
            .or_else(||profile["bitrateKbps"].as_f64()).unwrap_or(q.kbps as f64);
        let mode=if running{"В эфире"}else{"Следующий эфир"};
        let h=string(&profile["quality"],&format!("{}p",q.height)).to_owned();
        let fps=profile["fps"].as_u64().unwrap_or(q.fps);
        let mut caption=format!("{mode} · {h} · {fps} к/с");
        if bitrate>0.{
            let actual=profile["bitrateKbps"].as_f64().unwrap_or(0.);
            let mb=decimal(bitrate/1000.);
            if running && actual>0. && actual!=bitrate{caption+=&format!(" · {} → {mb} Мбит/с",decimal(actual/1000.));}
            else{caption+=&format!(" · битрейт {mb} Мбит/с");}
        }
        let editing=running && ["quality","mediaQuality","fps","mediaFps","videoBitrate","encoderMode"]
            .iter().any(|key|ui.pending_config.get(*key).is_some());
        let mut notices=Vec::new();
        if editing || perf["pendingProfile"]==true {
            notices.push(if editing || ui.status["playback"]["busy"]==true {
                "Меняю качество без смены ссылки."
            } else {
                "Новый формат применится при следующем запуске эфира."
            });
        }
        if running && notices.is_empty() && perf["quality"]["fpsLimited"]==true && fps<q.fps {
            notices.push("Временно 30 к/с. Нажмите 60, чтобы повторить.");
        }
        else if perf["bitrateLimited"]==true && (!running || notices.is_empty()) {notices.push("Битрейт снижен из-за скорости канала.");}
        else if notices.is_empty() && (h.trim_end_matches('p').parse::<u64>().is_ok_and(|v|v<q.height) || fps<q.fps){
            notices.push("Программа снизила качество для стабильного эфира.");
        }
        let notice=notices.join(" ");
        let width=340_f32.min((l.window.w-16.).max(0.));
        // The user can change FPS, then bitrate before the first edit is
        // acknowledged. Keep every live target fixed throughout the handoff.
        let notice_h=if running || notice.is_empty(){0.}else{10.+18.*f.wrapped(&notice,(width-26.).max(1.),12.,400.).len() as f32};
        let extra=if !running && preset=="custom"{0.}else{18.};
        let height=178.59+notice_h+extra+if advanced{240.19}else{0.};
        let natural=rect(l.toolbar.right()-width,l.toolbar.bottom()+6.,width,height);
        let view=popup_view(l.window,natural,l.window.h-144.);
        f.popup("playerMenu",view,ui.panel,ui.panel_elapsed(),false);
        let scroll=self.popup_scroll(f,"qualityScroll",view,height);
        let b=rect(view.x,view.y,view.w,height).inset(9.,9.).offset(0.,-scroll);
        f.mark("qualityStatus",b.row(0.,41.59));
        let balanced=if caption.chars().count()>43{
            caption.replacen(&format!(" · {fps} к/с"),&format!(" · {fps} к/с\n"),1).replace("\n · "," ·\n")
        }else{caption};
        f.paragraph(b.row(4.,33.6).inset(4.,0.),&balanced,12.,600.,16.8,p.text,false);
        if notice_h>0.{
            f.paragraph(b.row(47.59,notice_h).inset(4.,0.),&notice,12.,400.,18.,p.cue,false);
        }
        let y=47.59+notice_h;
        let presets=b.row(y,38.);
        f.mark("qualityPresets",presets);
        f.segments(presets,&[("auto","Авто"),("eco","Экономно"),("max","Максимум")],preset,&[]);
        f.mark("presetHint",b.row(y+44.,22.+extra));
        let (hint,color)=if running && !notice.is_empty(){(notice.as_str(),p.cue)}else{(hint,p.muted)};
        f.paragraph(b.row(y+46.,18.+extra).inset(4.,0.),hint,12.,400.,18.,color,false);
        let y=y+76.+extra;
        f.mark("qualityAdvanced",b.row(y,if advanced{277.19}else{37.}));
        f.summary("qualityAdvancedSummary",b.row(y,37.),"Дополнительно",advanced);
        if advanced{
            let content=b.inset(8.,0.);
            let row=content.row(y+45.,38.);
            let sizes=[("quality480p","480p"),("quality720p","720p"),("quality1080p","1080p")];
            let selected=format!("quality{}p",q.height);
            let (width,cells)=f.quality_cells(&sizes,&selected,running,[48.,47.,54.],content.w-94.,16.);
            f.text(row.left(row.w-width-7.),"Разрешение",13.,400.,p.soft);
            f.segments(row.end(width),&sizes,&selected,&cells);
            let row=content.row(y+99.,38.);
            let rates=[("fps30","30"),("fps60","60")];
            let selected=format!("fps{}",q.fps);
            let (width,cells)=f.quality_cells(&rates,&selected,running,[40.,40.],content.w-138.,24.);
            f.text(row.left(row.w-width-7.),"Кадров в секунду",13.,400.,p.soft);
            f.segments(row.end(width),&rates,&selected,&cells);
            f.text(content.row(y+153.,18.2),"Битрейт видео, Мбит/с",13.,400.,p.soft);
            let bitrates=[
                ("videoBitrate0","Авто"),("videoBitrate1500","1,5"),("videoBitrate2500","2,5"),
                ("videoBitrate4500","4,5"),("videoBitrate8000","8")
            ];
            let selected=format!("videoBitrate{}",q.kbps);
            let (_,cells)=f.quality_cells(&bitrates,&selected,running,[69.6,56.6,58.6,58.6,46.6],content.w,0.);
            f.segments(content.row(y+179.19,38.),&bitrates,&selected,&cells);
            let note=content.row(y+225.19,40.);
            f.mark("bitrateHint",note);
            let hint=if q.kbps==0{"Программа подбирает битрейт по скорости канала."}else{"Чем выше битрейт, тем больше нагрузка на канал."};
            f.paragraph(note.inset(4.,2.),hint,12.,400.,18.,p.muted,false);
        }
    }

    fn delivery_menu(&mut self,f:&mut Frame,l:Layout){
        let p=f.palette;
        let ui=&self.ui;
        let state=&ui.status;
        let d=&state["delivery"];
        let advanced=ui.expand.contains("deliveryAdvancedSummary");
        let ready=d["friendsCanSee"]==true;
        let recovery=d["tunnel"]["state"]=="recovering";
        let waiting=recovery || (!ready && d["mode"]!="local" && matches!(d["phase"].as_str(),Some("preparing"|"verifying")));
        let title=if recovery{"Восстанавливаю ссылку для друзей"}else if ready{"Друзья видят картинку"}
            else if waiting{"Готовлю ссылку для друзей"}else{"Друзья пока не видят картинку"};
        let reason=(if matches!(d["routeChange"].as_str(),Some("checking"|"failed"|"ready")){
            string(&d["friendsReason"],string(&d["error"],""))
        }else{string(&d["error"],string(&d["friendsReason"],""))}).to_owned();
        let width=420_f32.min((l.window.w-16.).max(0.));
        let lines=f.wrapped(&reason,(width-30.).max(1.),13.,400.).len() as f32;
        let show_fix=!ready&&!waiting;
        let quest=d["quest"]["available"]==true;
        let buttons=(u8::from(show_fix)+u8::from(ui.running())) as f32*44.;
        let base=15.+25.+19.5*lines+12.+buttons+if quest{100.}else{0.};
        let h=base+52.+if advanced{337.17}else{0.};
        let anchor=f.marks["linkbar"];
        let natural=rect(anchor.right()-width-1.,anchor.bottom()+7.,width,h);
        let view=popup_view(l.window,natural,h);
        f.popup("deliveryMenu",view,ui.panel,ui.panel_elapsed(),false);
        let scroll=self.popup_scroll(f,"deliveryScroll",view,h);
        let ui=&self.ui;
        let d=&ui.status["delivery"];
        let b=rect(view.x,view.y,view.w,h).inset(15.,0.).offset(0.,-scroll);
        f.mark("deliveryTitle",b.row(15.,21.));
        f.text(b.row(15.,21.),title,15.,700.,p.text);
        f.mark("deliveryReason",b.row(40.,lines*19.5));
        f.paragraph(b.row(40.,19.5*lines),&reason,13.,400.,19.5,p.muted,false);
        let mut y=52.+19.5*lines;
        if show_fix{
            f.button("deliveryFix",b.row(y,32.),"","Включить для друзей",Button::Primary,!ui.running()&&!ui.busy,"");
            y+=44.;
        }
        if ui.running(){
            f.button("deliveryCheck",b.row(y,32.),"check","Проверить ссылку",Button::Normal,true,"");
            y+=44.;
        }
        if quest{
            f.text(b.row(y,18.),"Для Quest",13.,600.,p.soft);
            f.button("questCopy",b.row(y+22.,32.),"copy",string(&d["quest"]["url"],""),Button::Normal,true,"Скопировать ссылку для Quest");
            f.paragraph(b.row(y+58.,36.),string(&d["quest"]["note"],""),12.,400.,18.,p.muted,false);
        }
        f.mark("deliveryAdvanced",b.row(base,h-base-15.));
        f.summary("deliveryAdvancedSummary",b.row(base,37.),"Дополнительно",advanced);
        if advanced{
            let body=b.row(base+37.,337.17);
            f.mark("audienceMenu",body);
            f.mark("audienceCaption",body.row(4.,26.8));
            f.text(body.row(4.,26.8).inset(12.,0.),if ui.running(){"Во время показа не меняется — сначала остановите показ"}else{"Выбрать способ вручную"},12.,600.,p.muted);
            for (id,icon,label,sub,top,height) in [
                ("local","display","Этот ПК","Прямая ссылка для сети включается отдельно",34.8,67.59),
                ("tunnel","globe","Бесплатный туннель","Без настройки. Скорость нестабильна, адрес меняется при запуске",106.39,85.59),
                ("remote","server","Свой сервер","VPS с белым IP. Постоянный адрес и минимальная задержка",195.98,86.)
            ]{
                let b=body.row(top,height);
                let enabled=!ui.running()&&!ui.busy;
                f.hit(id,b,Role::Button,enabled,label);
                let outer=f.press(id,b,0.985);
                if !enabled {f.transform.alpha*=0.55;}
                let on=ui.config()["outputMode"]==id;
                if on{f.plate(b,10.,p.accent_soft,1.,p.accent_line);}
                else if f.hover==id{f.fill(b,10.,p.raise);}
                f.icon(b.col(13.,16.).row(15.,16.),icon,16.,if on{p.accent_strong}else{p.muted});
                let text=b.skip(41.).trim(13.);
                let header=text.row(13.,if id=="remote"{20.}else{19.59});
                f.text(header,label,14.,600.,p.text);
                if id=="remote" {
                    let start=f.measure(label,14.,600.)+8.;
                    let width=f.measure("лучше всего",11.,600.)+12.;
                    if start+width<=header.w {
                        let tag=header.col(start,width);
                        f.fill(tag,5.,p.ok.opacity(0.14));
                        f.center(tag,"лучше всего",11.,600.,p.ok);
                    }
                }
                f.paragraph(text.row(17.+header.h,36.),sub,12.,400.,18.,
                    if on{mix(p.text,p.accent_strong,0.7)}else{p.muted},false);
                f.transform=outer;
            }
            let link=body.row(289.98,39.19);
            f.hit("manageServers",link,Role::Button,true,"Серверы и ссылки");
            let outer=f.press("manageServers",link,0.985);
            let heat=f.heat("manageServers");
            if heat>0.{f.fill(link,8.,p.raise.opacity(heat));}
            f.fill(link.row(0.,1.),0.,p.edge);
            let ink=mix(p.soft,p.text,heat);
            f.icon(link.col(12.,16.),"gear",16.,ink);
            f.text(link.skip(36.).trim(12.),"Серверы и ссылки",13.,400.,ink);
            f.transform=outer;
        }
    }

    fn collection_menu(&mut self,f:&mut Frame){
        let ui=&self.ui;
        let p=f.palette;
        let anchor=f.marks["collectionButton"];
        let groups=&ui.status["collections"];
        let list=groups["collections"].as_array().map(Vec::as_slice).unwrap_or_default();
        let total=list.len().max(1) as f32*52.-2.;
        let items_h=total.min((f.window.h-310.).clamp(150.,340.));
        let r=rect(anchor.x-6.,anchor.bottom()+8.,318.,157.19+items_h);
        f.popup("collectionMenu",r,ui.panel,ui.panel_elapsed(),false);
        let b=r.inset(9.,9.);
        let rows=b.row(0.,items_h);
        f.mark("collectionList",rows);
        f.hit("collectionsScroll",rows,Role::Scroll,true,"");
        self.scroll_limits.insert("collectionsScroll".into(),(total-items_h).max(0.));
        let clip=f.clip;
        f.clip=rows;
        let scroll=ui.scroll.get("collectionsScroll").copied().unwrap_or(0.).min((total-items_h).max(0.));
        for (i,c) in list.iter().enumerate(){
            let row=rows.row(i as f32*52.-scroll,50.);
            if !row.intersect(rows).visible(){continue;}
            let key=string(&c["id"],"");
            let id=format!("collection:{key}");
            let name=string(&c["name"],"Очередь");
            if ui.data["collEdit"]==key{
                let area=row.inset(4.,6.);
                let field=self.inputs.entry("collectionRename".into()).or_default();
                field.paint(f,"collectionRename",area.trim(42.),"Новое название коллекции",14.);
                f.button("saveCollectionName",area.end(36.).square(36.),"check","",Button::Normal,
                    ui.data["collBusy"]!=true,"Сохранить название");
                continue;
            }
            let on=c["id"]==groups["active"];
            f.hit(&id,row,Role::Row,true,name);
            let is_row=|value:&str|value.split_once(':').is_some_and(|(_,v)|v==key);
            let actions=is_row(&f.hover)||is_row(&f.focus);
            if on || actions{f.fill(row,9.,if on{p.accent_soft}else{p.raise});}
            let art=row.at(8.,8.,34.,34.);
            f.fill(art,7.,gradient(p.raise,p.sel));
            let detail=ui.data["collFull"].as_array().into_iter().flatten().find(|entry|entry["id"]==key).unwrap_or(c);
            if !self.thumbnail(f,&detail["cover"],art,7.){f.icon(art,"folder",16.,if on{p.accent_strong}else{p.muted});}
            let text=row.skip(52.).trim(if actions{130.}else{36.});
            f.verbatim(text.row(7.5,18.),name,f.font,14.,if on{600.}else{500.},p.text,gpui::TextAlign::Left);
            let count=c["count"].as_u64().unwrap_or(0);
            let sub=if count==0{"пусто".into()}else{
                let word=match (count%100,count%10){(11..=14,_)=>"роликов",(_,1)=>"ролик",(_,2..=4)=>"ролика",_=>"роликов"};
                format!("{count} {word}")
            };
            f.text(text.row(26.5,16.),&sub,12.,400.,p.muted.opacity(if count==0{0.75}else{1.}));
            if actions{
                for (i,(kind,icon,tip)) in [("rename","pencil","Переименовать"),("duplicate","copy","Копировать"),("clear","clear","Очистить"),("delete","trash","Удалить")].iter().enumerate(){
                    f.button(&format!("{kind}:{key}"),row.col(176.+30.*i as f32,30.).square(30.),icon,"",Button::Plain,*kind!="clear"||count>0,tip);
                }
            }else if on{
                f.icon(row.end(26.).left(16.),"check",15.,p.accent_strong);
            }
        }
        f.clip=clip;
        let y=items_h+6.;
        f.mark("collectionNew",b.row(y,40.));
        let field=self.inputs.entry("collectionNewName".into()).or_default();
        field.limit=60;
        field.paint(f,"collectionNewName",b.at(2.,y+2.,252.,38.),"Новая коллекция",14.);
        f.button("newCollection",b.at(262.,y+2.,36.,36.),"plus","",Button::Normal,true,"Создать коллекцию");
        f.fill(b.row(y+50.,1.),0.,p.edge);
        let link=b.row(y+57.,36.19);
        f.hit("collectionFolder",link,Role::Button,true,"Открыть папку на диске");
        let outer=f.press("collectionFolder",link,0.985);
        let heat=f.heat("collectionFolder");
        if heat>0.{f.fill(link,8.,p.raise.opacity(heat));}
        let ink=mix(p.soft,p.text,heat);
        f.icon(link.col(10.,16.),"folder",16.,ink);
        f.text(link.skip(34.).trim(10.),"Открыть папку на диске",13.,400.,ink);
        f.transform=outer;
        let io=b.row(y+99.19,30.).inset(10.,0.);
        let export=f.button_width("Экспорт",13.,500.,22.,77.).min(io.w*0.4);
        let import=(22.+f.control_width("Импорт",13.,500.)).min(io.w*0.4);
        f.text(io.trim(import+export+16.),"Экспорт / Импорт",13.,400.,p.soft);
        f.button("exportQueue",io.trim(import+8.).end(export),"","Экспорт",Button::Normal,true,"Сохранить очередь в файл JSON");
        f.button("importQueue",io.end(import),"","Импорт",Button::Normal,true,"Добавить ролики из файла JSON в конец очереди");
    }
}
