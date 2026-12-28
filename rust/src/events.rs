use crate::{
    Bridge,edit::Edit,geometry::Rect,model::{Panel,Quality,Tab,string},painting::{Hit,Role},
    settings::{PRIMARY_THEME_COUNT,SECTIONS,THEMES},
};
use gpui::{
    ClipboardItem,Context,ExternalPaths,KeyDownEvent,MouseButton,MouseDownEvent,MouseMoveEvent,
    MouseUpEvent,PathPromptOptions,Pixels,Point,ScrollEvent,Window,px,
};
use serde_json::{Value,json};
use std::time::{Duration,Instant};

fn pasted_link(text:&str)->Option<&str>{
    let url=text.trim();
    let (scheme,rest)=url.split_once("://")?;
    ((scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"))
        && !rest.is_empty() && !rest.chars().any(|c|c.is_whitespace() || c.is_control())).then_some(url)
}

#[test]
fn global_paste_accepts_only_one_complete_web_link(){
    assert_eq!(pasted_link(" \r\nHtTpS://example.invalid/a\t"),Some("HtTpS://example.invalid/a"));
    for bad in ["http://","http:thing","https://a https://b","https://a\nhttps://b","file://a","plain"]{
        assert!(pasted_link(bad).is_none());
    }
}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
enum AppearanceGroup {
    PrimaryThemes,
    MoreThemes,
    Fonts,
}

impl AppearanceGroup {
    fn for_control(id:&str)->Option<Self>{
        let (kind,key)=id.split_once(':')?;
        match kind {
            "theme"=>{
                let i=THEMES.iter().position(|(theme,_)|*theme==key)?;
                Some(if i<PRIMARY_THEME_COUNT{Self::PrimaryThemes}else{Self::MoreThemes})
            }
            "font"=>Some(Self::Fonts),
            _=>None,
        }
    }

    fn selected(self,id:&str,theme:&str,font:&str)->bool{
        let key=id.split_once(':').map_or("",|(_,key)|key);
        match self {
            Self::PrimaryThemes|Self::MoreThemes=>key==theme,
            Self::Fonts=>key==font,
        }
    }
}

fn radio_target<'a>(ids:&[&'a str],current:&str,key:&str)->Option<&'a str>{
    let i=ids.iter().position(|id|*id==current)?;
    let next=match key {
        "home"=>0,
        "end"=>ids.len()-1,
        "up"|"left"=>(i+ids.len()-1)%ids.len(),
        _=>(i+1)%ids.len(),
    };
    Some(ids[next])
}

#[test]
fn appearance_groups_keep_independent_keyboard_navigation(){
    assert_eq!(AppearanceGroup::for_control("theme:minimal"),Some(AppearanceGroup::PrimaryThemes));
    assert_eq!(AppearanceGroup::for_control("theme:stage"),Some(AppearanceGroup::MoreThemes));
    assert_eq!(AppearanceGroup::for_control("font:"),Some(AppearanceGroup::Fonts));
    assert_eq!(AppearanceGroup::for_control("font:mono"),Some(AppearanceGroup::Fonts));
    let basic=["theme:midnight","theme:minimal-light","theme:minimal"];
    assert_eq!(radio_target(&basic,"theme:midnight","left"),Some("theme:minimal"));
    assert_eq!(radio_target(&basic,"theme:minimal","home"),Some("theme:midnight"));
    assert_eq!(radio_target(&basic,"theme:stage","right"),None);
}

pub struct QueueDrag {
    id:String,
    collection:Value,
    start_y:Pixels,
    pointer:Point<Pixels>,
    started:bool,
}

impl Bridge{
    fn hit(&self,p:Point<Pixels>)->Option<&Hit>{
        self.hits.iter().rev().find(|h|h.area.contains(p))
    }

    fn popup_hit_start(&self)->usize{
        if self.ui.panel.popup_anchor().is_some(){
            return self.hits.iter().position(|h|h.id=="panel").unwrap_or(0);
        }
        0
    }

    fn keyboard_hits(&self)->&[Hit]{
        &self.hits[self.popup_hit_start()..]
    }

    pub fn mouse_down(&mut self,ev:&MouseDownEvent,w:&mut Window,cx:&mut Context<Self>){
        self.cancel_queue_drag();
        w.focus(&self.handle,cx);
        self.ui.keyboard=false;
        let hit=self.hit(ev.position).cloned().filter(|h|h.enabled);
        let id=hit.as_ref().map(|h|h.id.clone()).unwrap_or_default();
        let same=self.ui.focus==id;
        if !same{ self.commit_field(cx); }
        self.ui.pressed=id.clone();
        self.ui.focus=id.clone();
        if self.ui.panel==Panel::None && self.ui.tab==Tab::Queue && self.ui.queue().len()>1
            && let Some(item)=id.strip_prefix("item:").or_else(||id.strip_prefix("grip:")){
            self.queue_drag=Some(QueueDrag{
                id:item.to_owned(),collection:self.ui.status["collections"]["active"].clone(),
                start_y:ev.position.y,pointer:ev.position,started:false,
            });
        }
        if let Some(hit)=hit{
            if hit.role==Role::Slider{self.slider(&hit,ev.position,false,cx);}
            if hit.role==Role::Input{
                if let Some(e)=self.active_edit(){
                    e.pointer_down(ev.position,ev.click_count,same && ev.modifiers.shift);
                    w.notify_text_selection_changed(&self.handle);
                }
            }
        }
        cx.notify();
    }
    pub fn mouse_move(&mut self,ev:&MouseMoveEvent,w:&mut Window,cx:&mut Context<Self>){
        let key=self.hit(ev.position).map(|h|h.id.as_str()).unwrap_or("");
        if key!=self.ui.hover{
            self.ui.hover=key.to_owned();
            self.ui.hover_since=Some(Instant::now());
            cx.notify();
        }
        if let Some(drag)=self.queue_drag.as_mut(){
            if ev.pressed_button!=Some(MouseButton::Left){
                self.cancel_queue_drag();
                cx.notify();
            }else{
                drag.pointer=ev.position;
                drag.started|=f32::from(ev.position.y-drag.start_y).abs()>=6.;
                if drag.started{
                    self.schedule_queue_scroll(cx);
                    cx.notify();
                }
            }
            return;
        }
        if ev.pressed_button==Some(MouseButton::Left) && !self.ui.pressed.is_empty(){
            if let Some(h)=self.hits.iter().find(|h|h.id==self.ui.pressed && h.role==Role::Slider).cloned(){
                self.slider(&h,ev.position,false,cx);
            }else if self.ui.pressed==self.ui.focus && let Some(e)=self.active_edit(){
                e.pointer_drag(ev.position);
                w.notify_text_selection_changed(&self.handle);
                cx.notify();
            }
        }
    }
    pub fn mouse_up(&mut self,ev:&MouseUpEvent,w:&mut Window,cx:&mut Context<Self>){
        let down=std::mem::take(&mut self.ui.pressed);
        self.queue_scroll_task=None;
        if let Some(drag)=self.queue_drag.take() && drag.started{
            if w.is_window_active() && self.queue_drag_valid(&drag)
                && let Some(bounds)=self.queue_bounds()
                && let Some(to)=self.queue_drop_index(bounds,ev.position)
                && self.ui.queue()[to]["id"]!=drag.id{
                self.post("/api/queue/move",json!({"id":drag.id,"to":to}));
            }
            cx.notify();
            return;
        }
        if down.is_empty(){return;}
        let hit=self.hits.iter().rposition(|h|h.area.contains(ev.position))
            .filter(|&i|self.hits[i].enabled)
            .map(|i|(self.hits[i].clone(),i<self.popup_hit_start()));
        if let Some(h)=self.hits.iter().find(|h|h.id==down && h.role==Role::Slider).cloned(){
            self.slider(&h,ev.position,true,cx);
        }else if let Some((h,background))=hit{
            if h.id==down && matches!(h.role,Role::Button|Role::Row|Role::Dismiss){
                if background && h.role==Role::Button{
                    let opener=self.ui.panel.popup_anchor();
                    self.ui.close();
                    if opener==Some(h.id.as_str()){cx.notify();return;}
                    self.ui.focus=h.id.clone();
                }
                self.activate(&h.id,w,cx);
            }
        }
        cx.notify();
    }

    fn queue_bounds(&self)->Option<Rect>{
        self.hits.iter().find(|hit|hit.id=="queueScroll").map(|hit|hit.area)
    }

    pub fn queue_drag_valid(&self,drag:&QueueDrag)->bool{
        self.ui.panel==Panel::None && self.ui.tab==Tab::Queue
            && self.ui.status["collections"]["active"]==drag.collection
            && self.ui.queue().iter().any(|item|item["id"]==drag.id)
    }

    pub fn cancel_queue_drag(&mut self)->bool{
        self.queue_scroll_task=None;
        if self.queue_drag.take().is_none(){return false;}
        self.ui.pressed.clear();
        true
    }

    pub fn dragging_queue_row(&self)->Option<(&str,Point<Pixels>)>{
        self.queue_drag.as_ref().filter(|drag|drag.started)
            .map(|drag|(drag.id.as_str(),drag.pointer))
    }

    fn queue_edge_scroll(&self)->Option<f32>{
        let (_,point)=self.dragging_queue_row()?;
        let bounds=self.queue_bounds()?;
        if !bounds.contains(point){return None;}
        let y=f32::from(point.y);
        let edge=40f32.min(bounds.h/2.);
        let step=if y<bounds.y+edge{-10.}else if y>=bounds.bottom()-edge{10.}else{return None;};
        let limit=self.scroll_limits.get("queueScroll").copied().unwrap_or_default();
        let at=self.ui.scroll.get("queueScroll").copied().unwrap_or_default().min(limit);
        let next=(at+step).clamp(0.,limit);
        (at!=next).then_some(next)
    }

    fn schedule_queue_scroll(&mut self,cx:&mut Context<Self>){
        if self.queue_edge_scroll().is_none(){
            self.queue_scroll_task=None;
        }else if self.queue_scroll_task.is_none(){
            self.queue_scroll_task=Some(cx.spawn(async move|weak,cx|{
                cx.background_executor().timer(Duration::from_millis(16)).await;
                let _=weak.update(cx,|view,cx|{
                    if let Some(task)=view.queue_scroll_task.take(){task.detach();}
                    if let Some(next)=view.queue_edge_scroll(){
                        view.ui.scroll.insert("queueScroll".into(),next);
                        cx.notify();
                        view.schedule_queue_scroll(cx);
                    }
                });
            }));
        }
    }

    fn slider(&mut self,h:&Hit,pos:Point<Pixels>,commit:bool,cx:&mut Context<Self>){
        let fraction=((f32::from(pos.x)-h.area.x-7.)/(h.area.w-14.).max(1.)).clamp(0.,1.) as f64;
        match h.id.as_str(){
            "seekBar"=>{
                let at=fraction*self.ui.status["progress"]["duration"].as_f64().unwrap_or(0.);
                self.ui.status["progress"]["elapsed"]=json!(at);
                if commit{
                    let path=if self.ui.running(){"/api/playback"}else{"/native/control-local"};
                    self.post(path,json!({"action":"seek","position":at}));
                }
            },
            "mediaVolume"|"captureVolume"=>{
                let max=if h.id=="captureVolume"{6.}else{4.};
                let value=(fraction*max*20.).round()/20.;
                self.ui.status["config"][h.id.as_str()]=json!(value);
                if commit {self.configure(json!({(h.id.as_str()):value}),cx);}
            },
            _=>{}
        }
        cx.notify();
    }
    pub fn scroll(&mut self,ev:&ScrollEvent,_:&mut Window,cx:&mut Context<Self>){
        let Some(hit)=self.hits.iter().rev().find(|h|h.role==Role::Scroll && h.area.contains(ev.position))else{return};
        let id=hit.id.clone();
        let limit=self.scroll_limits.get(&id).copied().unwrap_or(0.);
        let y=f32::from(ev.delta.pixel_delta(px(36.)).y);
        let at=self.ui.scroll.entry(id.clone()).or_insert(if id=="logsScroll"{limit}else{0.});
        *at=(*at-y).clamp(0.,limit);
        cx.notify();
    }
    pub fn key_down(&mut self,ev:&KeyDownEvent,w:&mut Window,cx:&mut Context<Self>){
        let ks=&ev.keystroke;
        let key=ks.key.as_str();
        let ctrl=(ks.modifiers.control || ks.modifiers.platform) && !ev.prefer_character_input;
        let shift=ks.modifiers.shift;
        if let Some(setup)=self.setup.as_ref(){
            if setup.busy(){return;}
            if key=="escape"{w.remove_window();return;}
            if key=="enter" && self.ui.focus!="installBrowse"{
                self.setup_action("installNow",cx);
                cx.stop_propagation();
                return;
            }
        }
        if key=="escape" && self.cancel_queue_drag(){
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if key=="escape" && self.ui.panel==Panel::Settings && self.ui.section=="setPhone" && self.ui.data["phoneEdit"].is_string(){
            if self.ui.data["phoneSaving"]!=true{self.finish_phone_edit();}
        }else if key=="escape" && self.ui.panel==Panel::Collections && self.ui.data["collEdit"].is_string(){
            self.cancel_collection_edit();
        }else if key=="escape"{
            if self.ui.panel.popup_anchor().is_some(){self.ui.keyboard=true;}
            if self.ui.focus=="portInput"{self.commit_field(cx);}
            if self.ui.panel!=Panel::None{self.dismiss();}else{self.ui.focus.clear();}
        }else if self.ui.panel==Panel::Select && matches!(key,"up"|"down"|"left"|"right"|"home"|"end"|"pageup"|"pagedown"){
            self.focus_option(key);
        }else if key=="tab" && self.ui.panel==Panel::Select{
            self.ui.keyboard=true;
            self.close_select();
        }else if key=="tab"{
            self.commit_field(cx);
            let targets=self.tab_targets();
            if !targets.is_empty(){
                let n=targets.len();
                let i=targets.iter().position(|h|h.id==self.ui.focus)
                    .map(|j|if shift{(j+n-1)%n}else{(j+1)%n}).unwrap_or(if shift{n-1}else{0});
                self.ui.focus=targets[i].id.clone();
                self.ui.keyboard=true;
                self.reveal_focus();
            }
        }else if let Some(field)=self.active_edit(){
            match (ctrl,key){
                (true,"a"|"ф")=>field.all(),
                (true,"c"|"с"|"x"|"ч") if !field.secret=>{
                    let text=&field.value[field.selection()];
                    if !text.is_empty(){
                        cx.write_to_clipboard(ClipboardItem::new_string(text.to_owned()));
                        if key=="x"||key=="ч"{field.delete(true,false);}
                    }
                },
                (true,"v"|"м")=>{
                    if let Some(s)=cx.read_from_clipboard().and_then(|v|v.text()){
                        gpui::EntityInputHandler::replace_text_in_range(self,None,&s,w,cx);
                    }
                },
                (true,"z"|"я")=>field.undo(shift),
                (true,"y"|"н")=>field.undo(true),
                (_,"backspace")=>field.delete(false,ctrl),
                (_,"delete")=>field.delete(true,ctrl),
                (_,"left"|"right")=>field.step(key=="right",shift,ctrl),
                (_,"home")=>field.select(0,shift),
                (_,"end")=>field.select(field.value.len(),shift),
                (_,"enter")=>{
                    let id=self.ui.focus.clone();
                    match id.as_str(){
                        "heroUrl"|"mediaUrl"=>self.add_url(&id),
                        "collectionNewName"=>self.activate("newCollection",w,cx),
                        "collectionRename"=>self.commit_collection_name(),
                        "renameField"=>self.activate("confirmOk",w,cx),
                        "phoneName"=>self.activate("savePhone",w,cx),
                        "serverHost"|"serverName"|"serverPassword"|"serverKey" if self.ui.panel==Panel::Settings
                            && self.ui.section=="setNet" && self.ui.expand.contains("addServerToggle")=>{
                            self.activate("addServerSubmit",w,cx);
                        },
                        _=>self.commit_field(cx),
                    }
                },
                _=>return,
            }
            self.edited(w,cx);
        }else if key=="enter"||key=="space"{
            if let Some(id)=self.keyboard_hits().iter().find(|h|h.id==self.ui.focus && h.focusable()).map(|h|h.id.clone()){
                self.activate(&id,w,cx);
            }else if self.ui.transport() && self.ui.panel==Panel::None{self.activate("togglePause",w,cx);}
        }else if self.ui.panel==Panel::Collections && matches!(key,"up"|"down"|"home"|"end"){
            self.focus_collection(key);
        }else if matches!(key,"left"|"right"|"up"|"down"|"home"|"end"|"pageup"|"pagedown")
            && self.keyboard_hits().iter().any(|h|h.id==self.ui.focus && h.enabled && h.role==Role::Slider){
            self.slider_key(key,cx);
        }else if matches!(key,"left"|"right"|"up"|"down"|"home"|"end")
            && !(ks.modifiers.control || ks.modifiers.alt || ks.modifiers.platform){
            self.radio_key(key,w,cx);
        }else if ctrl && matches!(key,"v"|"м") && self.ui.panel==Panel::None{
            if self.desktop.is_some() && self.ui.data["adding"]!=true
                && let Some(s)=cx.read_from_clipboard().and_then(|v|v.text())
                && let Some(url)=pasted_link(&s){
                let id=if self.ui.first(){"heroUrl"}else{"mediaUrl"};
                self.inputs.insert(id.into(),Edit::from(url.to_owned()));
                self.add_url(id);
            }
        }else{return;}
        cx.stop_propagation();
        cx.notify();
    }
    fn reveal_focus(&mut self){
        if let Some((id,delta))=self.keyboard_hits().iter().find(|h|h.id==self.ui.focus).and_then(|h|h.reveal)
            && let Some(max)=self.scroll_limits.get(id){
            let at=self.ui.scroll.entry(id.into()).or_default();
            *at=(*at+delta).clamp(0.,*max);
        }
    }
    fn slider_key(&mut self,key:&str,cx:&mut Context<Self>){
        let id=self.ui.focus.clone();
        let seek=id=="seekBar";
        let maximum=if seek{self.ui.status["progress"]["duration"].as_f64().unwrap_or_default()}
            else if id=="captureVolume"{6.}else{4.};
        if maximum<=0.{return;}
        let current=if seek{self.ui.status["progress"]["elapsed"].as_f64().unwrap_or_default()}
            else{self.ui.config()[&id].as_f64().unwrap_or(if id=="captureVolume"{1.5}else{1.})};
        let step=if seek{maximum/1000.}else{0.05};
        let value=match key{
            "home"=>0.,"end"=>maximum,
            "pageup"=>current+maximum/10.,"pagedown"=>current-maximum/10.,
            "down"|"left"=>current-step,
            _=>current+step
        }.clamp(0.,maximum);
        self.ui.keyboard=true;
        if seek{
            self.ui.status["progress"]["elapsed"]=json!(value);
            let path=if self.ui.running(){"/api/playback"}else{"/native/control-local"};
            self.post(path,json!({"action":"seek","position":value}));
        }else{
            self.configure(json!({(id):(value*20.).round()/20.}),cx);
        }
    }

    fn tab_targets(&self)->Vec<&Hit>{
        let hits=self.keyboard_hits();
        let focus=self.ui.focus.as_str();
        let mut stops=[None;3];
        for hit in hits.iter().filter(|h|h.focusable()){
            if let Some(group)=AppearanceGroup::for_control(&hit.id){
                let stop=&mut stops[group as usize];
                if stop.is_none() || hit.id==focus || (*stop!=Some(focus)
                    && group.selected(&hit.id,&self.ui.prefs.theme,&self.ui.prefs.font)){
                    *stop=Some(hit.id.as_str());
                }
            }
        }
        hits.iter().filter(|hit|hit.focusable() && AppearanceGroup::for_control(&hit.id)
            .is_none_or(|group|stops[group as usize]==Some(hit.id.as_str()))).collect()
    }

    fn radio_key(&mut self,key:&str,w:&mut Window,cx:&mut Context<Self>){
        let focus=self.ui.focus.as_str();
        let members=if let Some(group)=AppearanceGroup::for_control(focus){
            self.keyboard_hits().iter().filter(|hit|hit.focusable() && AppearanceGroup::for_control(&hit.id)==Some(group))
                .map(|hit|hit.id.as_str()).collect::<Vec<_>>()
        }else{
            let Some(group)=[
                &["queueTab","screenTab"][..], &["auto","eco","max"],&["quality480p","quality720p","quality1080p"],
                &["fps30","fps60"],&["videoBitrate0","videoBitrate1500","videoBitrate2500","videoBitrate4500","videoBitrate8000"],
                &["capture:monitor","capture:window"],&["capture:region","capture:desktop"],
                &["audio:process","audio:system","audio:output","audio:device","audio:none"],
                &["lang:auto","lang:ru","lang:en"],&["closeActiontray","closeActionexit"],&["encoderModeauto","encoderModegpu","encoderModecpu"],
                &["scale:0.9","scale:1","scale:1.1","scale:1.2"],&["important","all","debug"],
                &["subStyle:small","subStyle:normal","subStyle:large"],&["scope:one","scope:from","scope:all"],
                &["animeQ:1080","animeQ:720","animeQ:480","animeQ:360"],&["localAppVolume:100","localAppVolume:35","localAppVolume:15","localAppVolume:5"],
                &["setNet","setLook","setPhone","setDisk","setApp","setHelp"],
            ].into_iter().find(|group|group.contains(&focus))else{return};
            group.iter().copied().filter(|id|self.keyboard_hits().iter().any(|h|h.id==*id && h.focusable())).collect()
        };
        let Some(next)=radio_target(&members,focus,key).filter(|next|*next!=focus).map(str::to_owned)else{return};
        self.ui.focus=next.clone();
        self.ui.keyboard=true;
        self.reveal_focus();
        self.activate(&next,w,cx);
    }
    pub fn files_dropped(&mut self,paths:&ExternalPaths,w:&mut Window,cx:&mut Context<Self>){
        if self.setup.is_some(){return;}
        if self.ui.panel==Panel::None{
            let (subtitles,video):(Vec<_>,Vec<_>)=paths.paths().iter().partition(|p|crate::tracks::subtitle_file(p));
            if let Some(subtitle)=subtitles.first(){
                let target=self.hits.iter().rev().find(|h|h.id.starts_with("item:") && h.area.contains(w.mouse_position()))
                    .and_then(|h|h.id.strip_prefix("item:")).unwrap_or("").to_owned();
                self.drop_subtitle(&target,subtitle);
            }
            if !video.is_empty(){self.post("/api/queue/local",json!({"paths":video}));}
            self.ui.tab=Tab::Queue;
            cx.notify();
        }
    }
    fn pick_files(&mut self,import:bool,cx:&mut Context<Self>){
        let pick=cx.prompt_for_paths(PathPromptOptions{
            files:true,directories:false,multiple:!import,prompt:Some(if import{"Импорт".into()}else{"Файлы".into()})
        });
        cx.spawn(async move|weak,cx|{
            let Ok(result)=pick.await else{return};
            let _=weak.update(cx,|v,cx|{
                match result{
                    Ok(Some(paths)) if !paths.is_empty()=>{
                        if import{v.post("/native/import",json!({"path":paths[0]}));}
                        else{v.ui.tab=Tab::Queue;v.post("/api/queue/local",json!({"paths":paths}));}
                        v.ui.open(Panel::None);
                    },
                    Err(e)=>v.ui.notice(e.to_string(),true),
                    _=>{}
                }
                cx.notify();
            });
        }).detach();
    }

    pub fn request(&mut self,method:&str,path:&str,body:Value){
        if let Some(desktop)=&self.desktop{
            let collection=path.starts_with("/api/collections") && method!="GET";
            if collection && self.ui.data["collBusy"]==true{return;}
            let server_add=matches!(path,"/api/servers"|"/api/servers/attach") && method=="POST";
            if server_add && self.ui.data["serverAdding"]==true{return;}
            let revision=body["_revision"].as_u64();
            let port=if path=="/api/config" && revision.is_none(){
                body["port"].as_u64().and_then(|n|u16::try_from(n).ok())
            }else{None};
            if desktop.commands.try_send((method.into(),path.into(),body)).is_err(){
                if path=="/api/config" && let Some(rev)=revision{self.ui.acknowledge(rev);}
                if path=="/api/link/check"{self.checks.reset();}
                if path.starts_with("/api/servers/") && path.ends_with("/activate"){
                    self.ui.data["serverActivating"]=Value::Null;
                }
                if path=="/native/tracks"{self.ui.data["trackSaving"]=false.into();}
                if matches!(path,"/api/queue/inspect"|"/api/queue"){self.ui.data["adding"]=false.into();}
                self.ui.notice("Пожалуйста, дождитесь завершения предыдущей команды.",true);
            }else if let Some(port)=port{
                self.ui.port_change=Some(port);
            }else if collection{
                self.ui.data["collBusy"]=true.into();
            }else if server_add{
                self.ui.data["serverAdding"]=true.into();
            }else if path=="/api/pair/rename"{
                self.ui.data["phoneSaving"]=true.into();
            }else if matches!(path,"/api/start/queue"|"/api/start/screen"){
                self.ui.busy=true;
            }
        }
    }
    fn post(&mut self,path:&str,body:Value){self.request("POST",path,body);}
    pub fn configure(&mut self,patch:Value,cx:&mut Context<Self>){
        self.ui.choose(patch);
        let rev=self.ui.config_revision;
        cx.spawn(async move |weak,cx|{
            cx.background_executor().timer(Duration::from_millis(250)).await;
            let _=weak.update(cx,|v,_|{if v.ui.config_revision==rev{v.flush();}});
        }).detach();
    }
    pub fn flush(&mut self){
        if self.ui.config_at.take().is_none(){return;}
        let mut patch=self.ui.pending_config.clone();
        patch["applyLive"]=json!(true);
        patch["_revision"]=json!(self.ui.config_revision);
        self.post("/api/config",patch);
    }
    fn commit_field(&mut self,cx:&mut Context<Self>){
        if self.ui.focus=="portInput"{
            if let Some(edit)=self.inputs.remove("portInput"){
                match self.ui.port_patch(&edit.value){
                    Ok(Some(patch))=>self.post("/api/config",patch),
                    Ok(None)=>{},
                    Err(error)=>self.ui.notice(error,true),
                }
            }
            return;
        }
        if let Some(patch)=self.pending_field(){self.configure(patch,cx);}
    }
    pub fn pending_field(&self)->Option<Value>{
        let id=self.ui.focus.as_str();
        let text=self.inputs.get(id)?.value.trim();
        match id{
            "regionX"|"regionY"|"regionWidth"|"regionHeight"=>{
                let value=text.parse::<i64>().ok()?;
                (self.ui.config()[id]!=value).then(||json!({(id):value}))
            },
            "whiteIp" if self.ui.config()["whiteIp"]!=text=>Some(json!({"whiteIp":text})),
            _=>None,
        }
    }
    pub fn value(&self,id:&str)->String{self.inputs.get(id).map(|e|e.value.trim().to_owned()).unwrap_or_default()}
    fn add_url(&mut self,id:&str){
        let url=self.value(id);
        if url.is_empty(){self.ui.focus=id.into();return;}
        if self.ui.data["adding"]==true{return;}
        self.ui.data["adding"]=true.into();
        self.ui.data["addField"]=json!(id);
        self.ui.data["addUrl"]=json!(url);
        self.post("/api/queue/inspect",json!({"url":url}));
    }
    fn dismiss(&mut self){
        if self.ui.panel==Panel::Select{self.close_select();return;}
        if self.ui.panel==Panel::Collections{self.cancel_collection_edit();}
        if self.ui.panel==Panel::Server{self.close_server();return;}
        if self.ui.panel==Panel::Add{self.ui.data["adding"]=false.into();}
        if self.ui.panel==Panel::Settings{self.finish_phone_edit();}
        self.clear_phone();
        for id in ["serverKey","serverPassword","renameField"]{self.inputs.remove(id);}
        self.ui.close();
    }
    fn copy(&mut self,text:String,cx:&mut Context<Self>){
        if !text.is_empty(){
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            self.ui.notice("Ссылка скопирована",false);
        }
    }
    pub fn confirm(&mut self,action:&str,title:&str,detail:&str,label:&str){
        self.ui.data["confirm"]=json!({"action":action,"title":title,"detail":detail,"ok":label});
        self.ui.open(Panel::Confirm);
    }
    fn confirmed(&mut self){
        let action=string(&self.ui.data["confirm"]["action"],"").to_owned();
        let name=self.value("renameField");
        let (kind,key)=action.split_once(':').unwrap_or((&action,""));
        match kind{
            "rename"=>self.request("PATCH",&format!("/api/collections/{key}"),json!({"name":name})),
            "delete"=>self.request("DELETE",&format!("/api/collections/{key}"),json!({})),
            "clear"=>self.post(&format!("/api/collections/{key}/clear"),json!({})),
            "clearCache"=>self.post("/api/cache/clear",json!({})),
            "phoneUnpair"=>self.post("/api/pair/clear",json!({})),
            "removeServer"=>self.post(&format!("/api/servers/{key}/remove"),json!({"password":""})),
            _=>{}
        }
        self.dismiss();
    }

    fn open_server_form(&mut self){
        if self.ui.running() || self.ui.data["serverAdding"]==true{return;}
        self.ui.expand.insert("addServerToggle".into());
        self.ui.data["deploy"]=false.into();
        self.ui.focus="serverHost".into();
    }

    pub fn activate(&mut self,id:&str,_w:&mut Window,cx:&mut Context<Self>){
        if self.setup.is_some(){self.setup_action(id,cx);return;}
        if let Some(patch)=Quality::patch(id){self.configure(patch,cx);return;}
        if id=="addServerToggle"{
            self.open_server_form();
            return;
        }
        if id.ends_with("Summary"){
            self.ui.toggle(id);
            if id=="appAdvancedSummary" && self.ui.expand.contains(id){self.refresh_sources(false);}
            return;
        }
        if SECTIONS.iter().any(|s|s.0==id){
            self.ui.section=id.into();
            self.ui.scroll.remove("panelScroll");
            if id=="setApp" && self.ui.expand.contains("appAdvancedSummary"){self.refresh_sources(false);}
            return;
        }
        let (prefix,key)=id.split_once(':').unwrap_or(("",id));
        match id{
            "retryStartup"=>{
                if self.desktop.as_ref().is_some_and(|d|!d.commands.is_closed()){
                    self.ui.data["startupError"]=Value::Null;
                    self.started=Instant::now();
                    self.post("/native/retry",json!({}));
                }
            }
            "exitStartup"=>cx.quit(),
            "addConfirm"|"addSingle"=>self.submit_add(id=="addSingle"),
            "animeEpisode"|"animeTeam"=>self.open_select(id),
            "serverDialogClose"|"serverPermanent"|"serverNewLink"|"serverForget"|"serverWipe"|"saveServer"|"revealServerKey"|"copyServerKey"=>self.server_action(id,cx),
            "outside"|"closeSettings"|"closeLogs"|"confirmCancel"|"addDialogClose"=>self.dismiss(),
            "updateLater"=>{self.ui.prefs.snooze_until=chrono::Utc::now().timestamp()+86400;self.dismiss();self.ui.notice("Напомню завтра",false);}
            "updateSkip"=>{self.ui.prefs.skip_version=string(&self.ui.status["update"]["version"],"").to_owned();self.dismiss();self.ui.notice("Эта версия пропущена",false);}
            "vbCableLink"=>{
                if self.desktop.is_some() && std::env::var_os("VRCAST_NO_OPEN").is_none(){
                    cx.open_url("https://vb-audio.com/Cable/");
                }
            }
            "openSettings"|"manageServers"|"untrustedHelp"|"openMuteSettings"=>{
                if id=="untrustedHelp"{self.ui.section="setHelp".into();}
                if id=="manageServers"{self.ui.section="setNet".into();}
                if id=="openMuteSettings"{self.ui.section="setApp".into();self.ui.expand.insert("appAdvancedSummary".into());}
                self.ui.open(Panel::Settings);
                if self.ui.section=="setApp" && self.ui.expand.contains("appAdvancedSummary"){self.refresh_sources(false);}
                if id=="openMuteSettings"{self.ui.focus="muteDevice".into();}
            },
            "showLogsBar"|"showLogs"=>{
                self.ui.open(Panel::Logs);
                self.ui.scroll.remove("logsScroll");
            },
            "important"|"all"|"debug"=>{self.ui.data["level"]=json!(id);self.ui.scroll.remove("logsScroll");}
            "openLogFolder"=>self.post("/api/logs/open",json!({})),
            "saveReport"=>self.post("/api/report",json!({"lang":self.ui.prefs.lang})),
            #[cfg(target_os="linux")]
            "checkUpdate"=>{
                // Linux distribution packages are upgraded by the package
                // manager or by replacing the AppImage, never by the PE loader.
                if self.desktop.is_some() && std::env::var_os("VRCAST_NO_OPEN").is_none(){
                    cx.open_url("https://github.com/Kevanko/VRCast-Bridge/releases/latest");
                }
            }
            #[cfg(not(target_os="linux"))]
            "checkUpdate"=>self.post("/api/update/check",json!({})),
            "updateButton"=>self.ui.open(Panel::Update),
            "retryComponents"=>self.post("/native/retry-components",json!({})),
            "applyUpdate"|"updateNow" if !self.ui.running()=>self.post("/api/update/apply",json!({})),
            "queueTab"=>{
                if self.ui.tab==Tab::Screen && !self.ui.running(){self.replace_image(None,cx);}
                self.ui.tab=Tab::Queue;
            }
            "screenTab"|"tileScreen"=>{
                self.ui.tab=Tab::Screen;
                if !self.ui.local_preview.is_empty(){self.post("/native/control-local",json!({"action":"stop"}));}
                self.refresh_sources(false);
            }
            "tileFile"|"pickLocal"=>self.pick_files(false,cx),
            "heroAdd"=>self.add_url("heroUrl"),
            "addButton"=>self.add_url("mediaUrl"),
            "copyUrl"=>self.copy(self.ui.link().to_owned(),cx),
            "linkChangedClose"|"linkChangedCopy"=>{
                if let Some(at)=crate::links::changed_link(&self.ui){
                    if id=="linkChangedCopy"{self.copy(self.ui.link().to_owned(),cx);}
                    self.ui.prefs.link_changed_seen=at;
                }
            }
            "questCopy"=>self.copy(string(&self.ui.status["delivery"]["quest"]["url"],"").into(),cx),
            "phoneLinkCopy"=>self.copy(string(&self.ui.data["phoneUrl"],"").into(),cx),
            "playerSettings"=>self.ui.toggle_panel(Panel::Quality),
            "deliveryButton"=>self.ui.toggle_panel(Panel::Delivery),
            "collectionButton"=>{
                self.cancel_collection_edit();
                self.ui.toggle_panel(Panel::Collections);
                if self.ui.panel==Panel::Collections{
                    self.focus_collection("current");
                    self.request("GET","/native/collections",Value::Null);
                }
            },
            "speedSelect"=>self.ui.toggle_panel(Panel::Speed),
            "loopSelect"=>self.ui.toggle_panel(Panel::Loop),
            "ambientToggle"=>self.ui.prefs.ambient=!self.ui.prefs.ambient,
            "untrustedClose"=>self.ui.prefs.hide_hint=true,
            "previewToggle"|"monitorPlaceholderAction"=>{
                self.ui.prefs.preview=if id=="monitorPlaceholderAction"{true}else{!self.ui.prefs.preview};
                self.replace_image(None,cx);
                if !self.ui.prefs.preview{
                    if !self.ui.local_preview.is_empty(){self.post("/native/control-local",json!({"action":"stop"}));}
                }else if !self.ui.running() && self.ui.tab==Tab::Queue && !self.ui.selected.is_empty(){
                    self.open_local();
                }
            }
            "previewMute"=>self.ui.prefs.muted=!self.ui.prefs.muted,
            "refreshSources"|"refreshOutputs"=>self.refresh_sources(false),
            "refreshPreview" if self.ui.running()=>self.ui.notice("Идёт эфир — картинка источника видна в самом эфире",true),
            "refreshPreview"=>{
                self.commit_field(cx);
                self.flush();
                if !self.ui.prefs.preview || self.ui.status["previewError"].is_string(){
                    self.post("/api/capture-preview",json!({}));
                }
            },
            "highlightSource"|"selectRegion"=>{
                self.commit_field(cx);
                self.flush();
                self.post(&format!("/native/{id}"),json!({"config":self.ui.config()}));
            }
            "goLive"|"applyCapture"=>{
                if self.ui.busy || !self.ui.data["serverActivating"].is_null(){return;}
                self.commit_field(cx);self.flush();
                if self.ui.tab==Tab::Screen{self.post("/api/start/screen",json!({}));}
                else{self.post("/api/start/queue",json!({"id":self.ui.selected}));}
                if id=="goLive" && self.ui.busy{self.checks.launch(self.ui.running());}
            },
            "stopLive"=>{self.checks.reset();self.post("/api/stop",json!({}));}
            "recoverVideo" if self.ui.running()=>{
                self.post("/native/recover-video",json!({"revision":self.ui.status["playback"]["revision"]}));
            }
            "togglePause" if !self.ui.running()=>self.post("/native/control-local",json!({"action":"toggle"})),
            "togglePause"=>self.post("/api/playback",json!({"action":if self.ui.status["playback"]["paused"]==true{"resume"}else{"pause"}})),
            "previousTrack"|"nextTrack" if !self.ui.running()=>{
                let i=self.ui.queue().iter().position(|q|q["id"]==self.ui.selected).unwrap_or(0);
                let direction=if id=="previousTrack"{-1}else{1};
                if let Some(item)=self.ui.queue().get(i.saturating_add_signed(direction)){
                    self.ui.selected=string(&item["id"],"").to_owned();
                    self.open_local();
                }
            }
            "previousTrack"|"nextTrack"=>self.post("/api/playback",json!({"action":if id=="previousTrack"{"previous"}else{"next"}})),
            "local"|"tunnel"|"remote"=>{
                if id=="remote"&& self.ui.config()["servers"].as_array().is_none_or(Vec::is_empty){
                    self.ui.section="setNet".into();
                    self.ui.open(Panel::Settings);
                    self.open_server_form();
                }else{self.configure(json!({"outputMode":id}),cx);self.ui.close();}
            },
            "deliveryFix"=>{self.post("/api/delivery/auto",json!({}));self.ui.close();}
            "healthChip"|"tunnelSpeedNote"=>{
                let adapter=self.ui.status["network"]["adapters"].as_array().into_iter().flatten()
                    .filter(|card|card["online"]==true && card["vpn"]!=true && card["address"].as_str().is_some_and(|s|!s.is_empty()))
                    .min_by(|a,b|{
                        let rtt=|v:&Value|v["rttMs"].as_f64().filter(|v|*v>0.).unwrap_or(f64::MAX);
                        rtt(a).total_cmp(&rtt(b))
                    });
                if let Some(card)=adapter{
                    let patch=json!({"routeAuto":false,"remoteBindAddress":card["address"],"remoteBindName":card["name"]});
                    self.configure(patch,cx);
                }else{
                    self.ui.section="setNet".into();
                    self.ui.expand.insert("serverAdvancedSummary".into());
                    self.ui.open(Panel::Settings);
                    self.ui.notice("Не нашёл карту с интернетом мимо VPN — выберите вручную",true);
                }
            }
            "deliveryCheck"|"checkAgain"=>{
                if id=="deliveryCheck"{self.ui.close();}
                self.check_now();
            }
            "checkChip"=>self.ui.toggle_panel(Panel::Check),
            "testTunnels"=>self.post("/api/tunnels/test",json!({})),
            "serverSpeedTest"=>self.post("/api/servers/speedtest",json!({})),
            "directAccess"|"muteLocalApp"=>self.configure(json!({(id):self.ui.config()[id]!=true}),cx),
            "closeActiontray"|"closeActionexit"=>self.configure(json!({"closeToTray":id=="closeActiontray"}),cx),
            "encoderModeauto"|"encoderModegpu"|"encoderModecpu"=>self.configure(json!({"encoderMode":&id[11..]}),cx),
            "newCollection"=>{
                let name=self.value("collectionNewName");
                if name.trim().is_empty(){self.ui.focus="collectionNewName".into();}
                else{self.post("/api/collections",json!({"name":name.trim()}));}
            },
            "saveCollectionName"=>self.commit_collection_name(),
            "collectionFolder"=>self.post("/api/collections/open-folder",json!({})),
            "importQueue"=>self.pick_files(true,cx),
            "exportQueue"=>self.export(cx),
            "phonePinNew"=>self.post("/api/pair/pin/rotate",json!({})),
            "cancelPhone"=>self.finish_phone_edit(),
            "savePhone"=>{
                if self.ui.data["phoneSaving"]==true{return;}
                let Some(key)=self.ui.data["phoneEdit"].as_str() else{return};
                let name=self.value("phoneName").chars().take(40).collect::<String>();
                if name.is_empty(){self.ui.focus="phoneName".into();return;}
                if self.ui.config()["pairedPhones"].as_array().is_some_and(|phones|
                    phones.iter().any(|phone|phone["id"]==key && phone["name"]==name)){
                    self.finish_phone_edit();
                }else{self.post("/api/pair/rename",json!({"id":key,"name":name}));}
            }
            "phoneUnpair"=>self.confirm(id,"Забыть все устройства?","Для управления понадобится новый код.","Забыть"),
            "clearCache"=>self.confirm(id,"Очистить кеш?","Скачанные видео придётся загрузить заново.","Очистить"),
            "confirmOk"=>self.confirmed(),
            "attach"|"deploy"=>{
                if self.ui.data["serverAdding"]==true{return;}
                self.ui.data["deploy"]=json!(id=="deploy");
                self.inputs.remove(if id=="deploy"{"serverKey"}else{"serverPassword"});
            }
            "addServerCancel"=>{
                self.ui.expand.remove("addServerToggle");
                self.inputs.remove("serverPassword");self.inputs.remove("serverKey");
                self.ui.focus="addServerToggle".into();
            }
            "addServerSubmit"=>{
                if self.ui.busy || self.ui.running() || self.ui.data["serverAdding"]==true{return;}
                if self.value("serverHost").is_empty(){
                    self.ui.focus="serverHost".into();
                    self.ui.notice("Укажите адрес сервера.",true);
                    return;
                }
                let deploy=self.ui.data["deploy"]==true;
                let mut body=json!({"name":self.value("serverName"),"host":self.value("serverHost")});
                if deploy{body["password"]=json!(self.inputs.remove("serverPassword").unwrap_or_default().value);}
                else{body["key"]=json!(self.inputs.remove("serverKey").unwrap_or_default().value);}
                self.post(if deploy{"/api/servers"}else{"/api/servers/attach"},body);
            },
            "enableSidecar"=>{
                let track=&self.ui.data["tracks"];
                if let Some(path)=track["external"][0]["path"].as_str(){
                    let id=crate::tracks::focus(&self.ui).to_owned();
                    self.update_tracks(&id,json!({"subtitle":{"kind":"external","path":path}}));
                }
            },
            "trackAudio"|"trackSubtitle"|"phoneAccess"|"cacheRoot"|"cacheLimit"|"muteDevice"|"remoteAdapter"|"tunnelProviderSelect"|"windowPickerButton"|"monitorSource"|"audioDevice"|"audioOutput"=>{
                self.open_select(id);
            },
            _=>match prefix{
                "scope"=>self.ui.data["choice"]["scope"]=key.into(),
                "animeQ"=>self.ui.data["choice"]["quality"]=json!(key.parse::<u64>().unwrap_or(720)),
                "theme"=>{self.ui.prefs.theme=key.into();self.configure(json!({"theme":key}),cx);}
                "lang"=>{self.ui.prefs.lang=key.into();self.configure(json!({"uiLang":key}),cx);}
                "font"=>{self.ui.prefs.font=key.into();self.configure(json!({"uiFont":key}),cx);}
                "scale"=>{self.ui.prefs.scale=key.parse().unwrap_or(1.);self.configure(json!({"uiScale":self.ui.prefs.scale}),cx);}
                "item"=>{
                    if self.ui.queue().iter().any(|q|q["id"]==key && q["unavailable"]==true){
                        self.ui.notice("Файл недоступен. Проверьте подключение диска.",true);
                        return;
                    }
                    if self.ui.running(){self.post("/api/playback",json!({"action":"jump","id":key}));}
                    else{self.ui.selected=key.into();self.open_local();}
                }
                "remove"=>self.request("DELETE",&format!("/api/queue/{key}"),json!({})),
                "collection"=>{self.post(&format!("/api/collections/{key}/activate"),json!({}));}
                "duplicate"=>self.post(&format!("/api/collections/{key}/duplicate"),json!({})),
                "rename"=>self.start_collection_edit(key),
                "renamePhone"=>self.edit_phone_name(key),
                "clear"=>self.confirm(id,"Очистить коллекцию?","Все ролики исчезнут из списка.","Очистить"),
                "delete"=>self.confirm(id,"Удалить коллекцию?","Файлы на компьютере сохранятся.","Удалить"),
                "removePhone"=>self.post("/api/pair/remove",json!({"id":key})),
                "speed"=>{self.post("/api/playback",json!({"action":"speed","speed":key.parse::<f64>().unwrap_or(1.)}));self.ui.close();}
                "loop"=>{self.post("/api/playback",json!({"action":"loop","mode":key}));self.ui.close();}
                "capture"=>{
                    let mut patch=json!({"captureMode":key});
                    if key=="window" && self.ui.config()["audioMode"]=="system"{patch["audioMode"]=json!("process");}
                    if key=="window"{self.refresh_sources(true);}
                    self.configure(patch,cx);
                },
                "subStyle"=>{
                    let id=crate::tracks::focus(&self.ui).to_owned();
                    self.update_tracks(&id,json!({"subStyle":key}));
                }
                "audio"=>{
                    if key=="process"{self.refresh_sources(true);}
                    self.configure(json!({"audioMode":key}),cx);
                }
                "localAppVolume"=>self.configure(json!({"localAppVolume":key.parse::<f64>().unwrap_or(100.)/100.}),cx),
                "server" if !self.ui.running() && !self.ui.busy && self.ui.data["serverActivating"].is_null()=>{
                    if self.ui.config()["activeServerId"]!=key || self.ui.config()["outputMode"]!="remote"{
                        self.ui.data["serverActivating"]=key.into();
                        self.post(&format!("/api/servers/{key}/activate"),json!({}));
                    }
                }
                "editServer"=>self.edit_server(key),
                "removeServer"=>self.confirm(id,"Убрать сервер из списка?","Настройка на сервере сохранится.","Убрать"),
                "option"=>self.selected_option(key,cx),
                _=>{}
            }
        }
        cx.notify();
    }
    fn open_local(&mut self){
        let id=self.ui.selected.clone();
        let local=self.ui.queue().iter().any(|q|q["id"]==id && q["local"]==true && q["unavailable"]!=true);
        if self.ui.prefs.preview && local{
            self.post("/native/select-local",json!({"id":id}));
        }else if !self.ui.local_preview.is_empty(){
            self.post("/native/control-local",json!({"action":"stop"}));
        }
    }

    fn export(&mut self,cx:&mut Context<Self>){
        let home=std::env::var_os("USERPROFILE").or_else(||std::env::var_os("HOME")).unwrap_or_default();
        let picker=cx.prompt_for_new_path(std::path::Path::new(&home),Some("VRCast Bridge.json"));
        cx.spawn(async move|weak,cx|{
            if let Ok(Ok(Some(path)))=picker.await{
                let _=weak.update(cx,|v,_|v.post("/native/export",json!({"path":path})));
            }
        }).detach();
    }
}
