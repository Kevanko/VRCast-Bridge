//! Present native service events on GPUI's foreground executor.
use crate::{
    Bridge,desktop::{Desktop,Reply,Snapshot,View}, model::{Panel,Tab,string},
};
use gpui::{App,Bounds,ClipboardItem,Context,Pixels,RenderImage,Window,WindowBounds,point,px,size};
use serde_json::{Value,json};
use std::{sync::Arc,time::{Duration,Instant}};

// GPUI sizes the *client* to the requested bounds, then expands around
// their centre to add the OS caption and frame. On a 1024x720 work area
// centring a 1024x720 client placed the outer top at -19 on Windows.
#[cfg(windows)]
fn frame_size()->(f32,f32){
    use windows_sys::Win32::{Foundation::RECT,UI::{HiDpi::AdjustWindowRectExForDpi,
        WindowsAndMessaging::{WS_EX_APPWINDOW,WS_OVERLAPPEDWINDOW}}};
    let mut r=RECT::default();
    // Display bounds are already in logical pixels (96 logical DPI).
    if unsafe{AdjustWindowRectExForDpi(&mut r,WS_OVERLAPPEDWINDOW,0,WS_EX_APPWINDOW,96)}!=0{
        ((r.right-r.left) as f32,(r.bottom-r.top) as f32)
    }else{(16.,40.)}
}

#[cfg(not(windows))]
fn frame_size()->(f32,f32){(0.,0.)}

fn fit_window(work:Bounds<Pixels>,frame:(f32,f32),saved:Option<[f32;4]>)->Bounds<Pixels>{
    let axis=|origin:Pixels,extent:Pixels,border:f32,desired:f32,position:Option<f32>|{
        let margin=if border>0.{(border*0.5).ceil()+1.}else{0.};
        let start=f32::from(origin)+margin;
        let room=(f32::from(extent)-2.*margin).max(1.);
        let length=desired.min(room);
        let offset=(room-length).max(0.);
        let at=position.unwrap_or(start+offset*0.5).clamp(start,start+offset);
        (px(at),px(length))
    };
    let (x,w)=axis(work.origin.x,work.size.width,frame.0,saved.map_or(1180.,|r|r[2]),saved.map(|r|r[0]));
    let (y,h)=axis(work.origin.y,work.size.height,frame.1,saved.map_or(760.,|r|r[3]),saved.map(|r|r[1]));
    Bounds::new(point(x,y),size(w,h))
}

pub fn initial_bounds(desktop:Option<&Desktop>,cx:&App)->WindowBounds{
    let frame=frame_size();
    let area=|display:&dyn gpui::PlatformDisplay|{
        let work=display.visible_bounds();
        // Simulate the logical work area of 1024x720 at 125% on the
        // hosted 96 DPI desktop. Do not change any system display setting.
        #[cfg(all(windows,feature="qa"))]
        let work=if desktop.is_none() && std::env::var("VRCAST_QA_SMALL_WINDOW").as_deref()==Ok("1"){
            Bounds::new(work.origin,work.size.min(&size(px(819.),px(576.))))
        }else{work};
        // GPUI 0.3 uses WINDOWPLACEMENT for regular windows. Its origin
        // excludes a taskbar at the left/top of the monitor.
        if cfg!(windows){Bounds::new(display.bounds().origin,work.size)}else{work}
    };
    let default=cx.primary_display().map(|d|fit_window(area(d.as_ref()),frame,None))
        .unwrap_or_else(||Bounds::centered(None,size(px(1180.),px(760.)),cx));
    let Some(desktop)=desktop else{return WindowBounds::Windowed(default)};
    let prefs=desktop.preferences.borrow();
    let mut bounds=default;
    if let Some([x,y,w,h])=prefs.bounds{
        // If a monitor has disappeared don't restore an invisible title bar.
        for display in cx.displays(){
            let display=area(display.as_ref());
            let top=f32::from(display.origin.y);
            let left=f32::from(display.origin.x);
            let right=left+f32::from(display.size.width);
            let bottom=top+f32::from(display.size.height);
            if y>=top && y+44.<=bottom && x+w>=left+120. && x<=right-120.{
                bounds=fit_window(display,frame,Some([x,y,w,h]));
                break;
            }
        }
    }
    if prefs.maximized{WindowBounds::Maximized(bounds)}else{WindowBounds::Windowed(bounds)}
}

#[cfg(test)]
#[test]
fn cold_and_saved_windows_leave_room_for_the_caption(){
    let work=Bounds::new(point(px(0.),px(0.)),size(px(1024.),px(720.)));
    let cold=fit_window(work,(16.,39.),None);
    assert_eq!(cold,fit_window(work,(16.,39.),Some([0.,0.,1024.,720.])));
    assert!(cold.top()>=px(20.) && cold.bottom()+px(20.)<=work.bottom());
    assert!(cold.left()>=px(8.) && cold.right()+px(8.)<=work.right());
    assert!(cold.size.width>=px(980.) && cold.size.height>=px(640.));
    let secondary=Bounds::new(point(px(-1920.),px(-64.)),size(px(1920.),px(1040.)));
    let saved=fit_window(secondary,(16.,39.),Some([-1500.,60.,1180.,760.]));
    assert_eq!(saved.origin,point(px(-1500.),px(60.)));
    assert_eq!(saved.size,size(px(1180.),px(760.)));
    let smaller=fit_window(secondary,(16.,39.),Some([-1200.,500.,2400.,1600.]));
    assert!(smaller.right()+px(8.)<=secondary.right() && smaller.bottom()+px(20.)<=secondary.bottom());
}

impl Bridge{
    pub fn listen(&mut self,w:&mut Window,cx:&mut Context<Self>){
        let Some(desktop)=&self.desktop else{return};
        self.ui.prefs=desktop.preferences.borrow().clone();
        let updates=desktop.snapshots.clone();
        let replies=desktop.replies.clone();
        let images=desktop.images.clone();
        let art=desktop.pictures.clone();
        cx.spawn(async move|weak,cx|{
            while let Ok((uri,image))=art.recv().await{
                if weak.update(cx,|v,cx|{
                    let Some(desktop)=&v.desktop else{return};
                    if desktop.art.borrow().contains(&uri) && !v.pictures.contains_key(&uri){
                        v.pictures.insert(uri,image);
                        cx.notify();
                    }
                }).is_err(){break;}
            }
        }).detach();
        cx.spawn(async move|weak,cx|{
            while let Ok(next)=updates.recv().await{
                if weak.update(cx,|v,cx|v.snapshot(next,cx)).is_err(){break;}
            }
        }).detach();
        cx.spawn(async move|weak,cx|{
            while let Ok(reply)=replies.recv().await{
                if weak.update(cx,|v,cx|{
                    if reply.path=="/api/lan-info"{v.receive_phone(reply,cx);}
                    else{v.reply(reply,cx);cx.notify();}
                }).is_err(){break;}
            }
        }).detach();
        cx.spawn(async move|weak,cx|{
            while let Ok(frame)=images.recv().await{
                if weak.update(cx,|v,cx|{
                    if frame.is_none() || v.ui.prefs.preview || v.ui.tab==Tab::Screen{
                        v.replace_image(frame,cx);
                        cx.notify();
                    }
                }).is_err(){break;}
            }
        }).detach();
        cx.observe_window_visibility(w,|v,_,w,cx|{v.push_view(w,cx);if w.is_visible(){cx.notify();}}).detach();
        cx.observe_window_activation(w,|v,w,cx|{v.push_view(w,cx);cx.notify();}).detach();
        cx.observe_window_bounds(w,|v,w,cx|{
            let bounds=w.window_bounds();
            let r=bounds.get_bounds();
            if r.size.width>=px(980.) && r.size.height>=px(640.){
                v.ui.prefs.bounds=Some([r.origin.x.into(),r.origin.y.into(),r.size.width.into(),r.size.height.into()]);
                v.ui.prefs.maximized=matches!(bounds,WindowBounds::Maximized(_));
                v.push_view(w,cx);
            }
        }).detach();
        cx.on_release(|v,_|{
            if let Some(patch)=v.pending_field(){v.ui.choose(patch);}
            v.flush();
            if let Some(desktop)=&v.desktop{
                desktop.preferences.send_replace(v.ui.prefs.clone());
            }
        }).detach();
    }

    pub fn replace_image(&mut self,frame:Option<Arc<RenderImage>>,cx:&mut Context<Self>){
        if let Some(image)=std::mem::replace(&mut self.preview,frame){
            // Image data and its GPU atlas allocation have distinct lifetimes.
            cx.drop_image(image,None);
        }
    }

    pub fn visible_pictures(&mut self,mut wanted:Vec<String>,cx:&mut Context<Self>){
        let Some(desktop)=&self.desktop else{return};
        if !desktop.view.borrow().visible{wanted.clear();}
        if wanted==*desktop.art.borrow(){return;}
        self.pictures.retain(|uri,image|{
            if wanted.contains(uri){true}
            else{cx.drop_image(image.clone(),None);false}
        });
        desktop.art.send_replace(wanted);
    }

    pub fn push_view(&mut self,w:&Window,cx:&mut Context<Self>){
        if let Some(desktop)=&self.desktop{
            let hidden=self.tray.as_ref().is_some_and(crate::tray::Tray::hidden);
            let view=View{
                visible:!hidden && w.is_visible(),active:!hidden && w.is_window_active(),
                software:self.software,
                preview:self.ui.prefs.preview,screen:self.ui.tab==Tab::Screen,
                sound:!self.ui.prefs.muted,
                meter:self.reactive_background(!hidden && w.is_visible() && w.is_window_active(),cx.reduce_motion()),
                log:(self.ui.panel==Panel::Logs).then(||(
                    vrcast_bridge::journal::Filter::from_name(string(&self.ui.data["level"],"important")),
                    crate::language::english(&self.ui.prefs.lang))),
            };
            desktop.view.send_if_modified(|old|if *old==view{false}else{*old=view;true});
            desktop.preferences.send_if_modified(|old|if *old==self.ui.prefs{false}else{old.clone_from(&self.ui.prefs);true});
        }
        self.watch_phone(cx);
        let notice=self.ui.notification.as_ref().map(|n|n.2);
        if self.notice_timer!=notice{
            self.notice_timer=notice;
            if let Some(when)=notice{
                let duration=if self.ui.notification.as_ref().is_some_and(|n|n.1){6}else{3};
                cx.spawn(async move|weak,cx|{
                    cx.background_executor().timer(Duration::from_secs(duration)).await;
                    let _=weak.update(cx,|v,cx|{
                        if v.ui.notification.as_ref().is_some_and(|n|n.2==when){
                            v.ui.notification=None;
                            cx.notify();
                        }
                    });
                }).detach();
            }
        }
        if self.ui.hover_since!=self.tooltip{
            self.tooltip=self.ui.hover_since;
            if !self.ui.hover.is_empty() && let Some(since)=self.tooltip{
                cx.spawn(async move|weak,cx|{
                    cx.background_executor().timer(Duration::from_millis(560)).await;
                    let _=weak.update(cx,|v,cx|{if v.ui.hover_since==Some(since){cx.notify();}});
                }).detach();
            }
        }
    }

    fn snapshot(&mut self,update:Snapshot,cx:&mut Context<Self>){
        let old=self.ui.shared_queue.as_ref();
        let first=old.is_none();
        if first{self.ui.data["startupError"]=Value::Null;}
        let same=old.is_some_and(|q|Arc::ptr_eq(q,&update.queue));
        if same && update.state==self.ui.status{return;}
        if update.state["collections"]["active"]!=self.ui.status["collections"]["active"]{
            self.subtitle_scan.generation=self.subtitle_scan.generation.wrapping_add(1);
            self.subtitle_scan.seen.clear();
            self.track_labels.clear();
            self.ui.data["trackFocus"]=Value::Null;
            self.ui.data["tracks"]=Value::Null;
        }else if !same && (!self.track_labels.is_empty() || !self.subtitle_scan.seen.is_empty()){
            let ids=update.queue.iter().filter_map(|row|row["id"].as_str()).collect::<std::collections::BTreeSet<_>>();
            self.track_labels.retain(|id,_|ids.contains(id.as_str()));
            self.subtitle_scan.seen.retain(|id|ids.contains(id.as_str()));
        }
        #[cfg(feature="qa")]
        if let Some(probe)=self.probe.as_mut(){probe.updates+=1;}
        let running=self.ui.running();
        let port=self.ui.port();
        self.ui.on_snapshot(update.state,update.queue);
        if port!=self.ui.port() && (self.ui.focus!="portInput"
            || self.inputs.get("portInput").is_some_and(|edit|edit.value==port.to_string())){
            self.inputs.remove("portInput");
        }
        self.ui.local_preview=string(&self.ui.status["localPreview"]["id"],"").to_owned();
        if !self.ui.local_preview.is_empty() && self.ui.selected!=self.ui.local_preview
            && !self.ui.queue().iter().any(|q|q["id"]==self.ui.local_preview){
            self.request("POST","/native/control-local",json!({"action":"stop"}));
        }
        if first || self.ui.pending_config.is_null(){
            let c=&self.ui.status["config"];
            if let Some(theme)=c["theme"].as_str().filter(|s|!s.is_empty()){self.ui.prefs.theme=theme.to_owned();}
            if let Some(lang)=c["uiLang"].as_str(){self.ui.prefs.lang=lang.to_owned();}
            if let Some(face)=c["uiFont"].as_str(){self.ui.prefs.font=face.to_owned();}
            if let Some(scale)=c["uiScale"].as_f64(){self.ui.prefs.scale=(scale as f32).clamp(0.75,1.5);}
            if first && (!matches!(self.ui.prefs.theme.as_str(),"midnight"|"minimal"|"minimal-light")
                || !self.ui.prefs.font.is_empty() || self.ui.prefs.scale!=1.){
                self.ui.expand.insert("moreLookSummary".into());
            }
        }
        if running!=self.ui.running(){
            // PreviewUpdate owns frame invalidation. A paused frame can be
            // delivered before its coalesced status update and never repeat.
            self.started=Instant::now();
            if !self.ui.running(){
                self.checks.reset();
                if self.ui.panel==Panel::Check{self.ui.close();}
            }
        }
        self.check_progress(cx);
        let version=string(&self.ui.status["update"]["version"],"");
        if !self.ui.running() && self.ui.panel==Panel::None && self.ui.status["update"]["available"]==true
            && !version.is_empty() && version!=self.ui.prefs.skip_version
            && self.ui.prefs.snooze_until<=chrono::Utc::now().timestamp() && self.ui.data["prompted"]!=version{
            self.ui.data["prompted"]=version.into();
            self.ui.open(Panel::Update);
        }
        for (field,key) in [("regionX","regionX"),("regionY","regionY"),("regionWidth","regionWidth"),("regionHeight","regionHeight"),("whiteIp","whiteIp")]{
            if field!=self.ui.focus && let Some(edit)=self.inputs.get(field){
                let value=&self.ui.status["config"][key];
                if edit.value!=value.as_str().map(str::to_owned).unwrap_or_else(||value.to_string()){
                    self.inputs.remove(field);
                }
            }
        }
        cx.notify();
    }

    fn reply(&mut self,reply:Reply,cx:&mut Context<Self>){
        let path=reply.path.as_str();
        if path=="/native/subtitle-badges"{
            self.subtitle_scan.busy=false;
            if reply.revision==Some(self.subtitle_scan.generation) && let Ok(Value::Array(rows))=reply.result{
                for row in rows{
                    if let Some(id)=row["id"].as_str() && self.subtitle_scan.seen.contains(id)
                        && id!=crate::tracks::focus(&self.ui)
                        && let Some(label)=crate::tracks::subtitle_badge(&row){
                        self.track_labels.insert(id.to_owned(),label);
                    }
                }
            }
            return;
        }
        if path.strip_prefix("/api/servers/").is_some_and(|s|s.contains('/')){
            self.finish_server(path,reply.result,cx);
            return;
        }
        if path=="/api/link/check"{
            self.check_done(reply.revision,reply.result);
            return;
        }
        if path.starts_with("/api/start/"){
            self.ui.busy=false;
            if reply.result.is_ok(){
                if path=="/api/start/queue"{self.ui.selected.clear();}
                self.checks.accepted();
                self.check_progress(cx);
            }
            else{self.checks.reset();}
        }
        if path=="/native/tracks"{self.ui.data["trackSaving"]=false.into();}
        if path=="/api/pair/rename"{self.ui.data["phoneSaving"]=false.into();}
        if matches!(path,"/api/servers"|"/api/servers/attach"){self.ui.data["serverAdding"]=false.into();}
        if path.starts_with("/api/collections"){self.ui.data["collBusy"]=false.into();}
        if path=="/api/config"{
            if let Some(rev)=reply.revision{self.ui.acknowledge(rev);}
            else{self.ui.finish_port_change(reply.result.is_ok());}
        }
        let result=match reply.result{
            Ok(data)=>data,
            Err(error)=>{
                if path=="/native/start"{
                    self.ui.data["startupError"]=json!(error.to_string());
                    return;
                }
                if path=="/api/queue/inspect" || path=="/api/queue"{self.ui.data["adding"]=false.into();}
                self.ui.notice(error.to_string(),true);
                return;
            }
        };
        match path{
            "/native/recover-video" if self.ui.running()=>self.ui.notice("Восстанавливаю видео без смены ссылки",false),
            "/native/selectRegion" if result.is_object()=>{
                self.ui.notice(format!("Выбрано {}×{}",result["regionWidth"],result["regionHeight"]),false);
            }
            "/api/update/apply" if result["restart"]==true=>cx.quit(),
            "/api/update/check"=>{
                self.ui.status["update"]=result["update"].clone();
                if result["update"]["available"]==true{self.ui.open(Panel::Update);}
                else{self.ui.notice("Установлена последняя версия",false);}
            }
            "/api/capture-sources"|"/api/windows"=>self.apply_sources(path=="/api/capture-sources",reply.revision.unwrap_or_default(),result,cx),
            "/api/report"=>{
                let text=string(&result["text"],"");
                if !text.is_empty(){
                    cx.write_to_clipboard(ClipboardItem::new_string(text.to_owned()));
                    self.ui.notice("Отчёт скопирован — вставьте его в чат (копия сохранена в папке журналов)",false);
                }
            }
            "/api/pair/pin/rotate"=>{
                self.clear_phone();
                self.ui.notice("Код сменился",false);
            }
            "/api/pair/rename"=>self.finish_phone_edit(),
            "/api/pair/clear"=>{self.finish_phone_edit();self.ui.notice("Все устройства забыты",false);}
            "/api/queue/inspect"=>{
                if result["kind"]=="anime"{
                    self.begin_add(result);
                }else{
                    self.request("POST","/api/queue",json!({"url":self.ui.data["addUrl"]}));
                }
            }
            "/api/queue" if result["ask"].is_object()=>{
                self.begin_add(result["ask"].clone());
            }
            "/api/queue"|"/api/queue/local"|"/native/import" if !result["added"].is_null()=>{
                self.ui.data["adding"]=false.into();
                if path=="/api/queue"{
                    let field=string(&self.ui.data["addField"],"");
                    if self.value(field)==self.ui.data["addUrl"]{
                        self.inputs.remove(field);
                    }
                    self.ui.data["addUrl"]=Value::Null;
                }
                self.ui.tab=Tab::Queue;
                let count=result["added"].as_array().map(Vec::len).unwrap_or_else(||result["added"].as_u64().unwrap_or(0) as usize);
                self.ui.notice(format!("Добавлено в очередь: {count}"),false);
            }
            "/native/export"=>self.ui.notice("Очередь сохранена",false),
            "/native/collections"|"/api/collections"=>self.finish_collection(path,&result),
            path if path.starts_with("/api/collections/")=>self.finish_collection(path,&result),
            "/api/cache/clear"=>self.ui.notice("Кеш очищен",false),
            "/api/servers"|"/api/servers/attach"=>{
                self.ui.expand.remove("addServerToggle");
                if self.ui.panel==Panel::Settings && self.ui.section=="setNet"{
                    self.ui.focus="addServerToggle".into();
                }
                for key in ["serverName","serverHost","serverKey","serverPassword"]{self.inputs.remove(key);}
                self.ui.notice("Сервер подключён",false);
            }
            _ if path.ends_with("/tracks")=>{
                if let Some(id)=result["id"].as_str(){
                    if let Some(label)=crate::tracks::subtitle_badge(&result){self.track_labels.insert(id.to_owned(),label);}
                    else{self.track_labels.remove(id);}
                }
                if result["id"]!=crate::tracks::focus(&self.ui){return;}
                if path=="/native/tracks" || self.ui.data["tracks"]["id"]!=result["id"]{
                    self.ui.data["tracks"]=result;
                }
                if path=="/native/tracks"{self.ui.notice("Дорожки обновлены",false);}
            }
            _=>{}
        }
    }
}
