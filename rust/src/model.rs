use serde::{Deserialize,Serialize};
use serde_json::{Value,json};
use std::collections::{BTreeMap,BTreeSet};
use std::sync::Arc;
use std::time::Instant;

pub fn string<'a>(v:&'a Value,default:&'a str)->&'a str{
    v.as_str().filter(|s|!s.is_empty()).unwrap_or(default)
}
pub fn decimal(n:f64)->String{
    format!("{}",(n*100.).round()/100.).replace('.',",")
}
pub fn elapsed(seconds:f64)->String{
    let seconds=seconds.max(0.) as u64;
    let (h,m,s)=(seconds/3600,seconds/60%60,seconds%60);
    if h>0{format!("{h}:{m:02}:{s:02}")}else{format!("{m}:{s:02}")}
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Tab { #[default] Queue, Screen }

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Panel {
    #[default] None,
    Quality, Delivery, Collections, Settings, Logs, Add, Confirm, Update,
    Speed, Loop, Server, Select, Check, Tracks,
}

impl Panel {
    pub fn dialog(self)->bool{
        matches!(self,Self::Settings|Self::Logs|Self::Add|Self::Confirm|Self::Server|Self::Update)
    }
    pub fn popup_anchor(self)->Option<&'static str>{
        match self{
            Self::Quality=>Some("playerSettings"),
            Self::Delivery=>Some("deliveryButton"),
            Self::Speed=>Some("speedSelect"),
            Self::Loop=>Some("loopSelect"),
            _=>None,
        }
    }
}

#[derive(Clone,Debug,Deserialize,Serialize,PartialEq)]
#[serde(default,rename_all="camelCase")]
pub struct Preferences {
    pub theme:String, pub font:String,pub scale:f32,pub lang:String,
    pub ambient:bool,pub preview:bool,pub muted:bool,pub hide_hint:bool,
    pub bounds:Option<[f32;4]>,pub maximized:bool,
    pub skip_version:String,pub snooze_until:i64,
    pub link_changed_seen:u64,
}

impl Default for Preferences {
    fn default()->Self{
        Self{
            theme:"midnight".into(),font:String::new(),scale:1., lang:"auto".into(),
            ambient:false,preview:false,muted:true,hide_hint:false,bounds:None,maximized:false,
            skip_version:String::new(),snooze_until:0,link_changed_seen:0,
        }
    }
}

#[derive(PartialEq,Eq,Clone,Copy,Debug)]
pub struct Quality {
    pub height:u64, pub fps:u64, pub kbps:u64,
}

impl Quality {
    pub fn read(c:&Value)->Self{
        let resolution=|v:&Value| v.as_str().unwrap_or("720p").trim_end_matches('p').parse::<u64>().unwrap_or(720);
        Self{
            height:resolution(&c["quality"]).max(resolution(&c["mediaQuality"])),
            fps:c["fps"].as_u64().unwrap_or(30).max(c["mediaFps"].as_u64().unwrap_or(30)),
            kbps:c["videoBitrate"].as_u64().unwrap_or(0),
        }
    }
    pub const PRESETS:[(&'static str,Self,&'static str);3]=[
        ("auto",Self{height:720,fps:30,kbps:0},"720p, 30 кадров/с. Битрейт зависит от скорости канала."),
        ("eco",Self{height:480,fps:30,kbps:1500},"480p, 30 кадров/с, 1,5 Мбит/с. Для медленного интернета."),
        ("max",Self{height:1080,fps:60,kbps:8000},"1080p, 60 кадров/с, 8 Мбит/с. Для быстрого канала."),
    ];
    pub fn preset(self)->(&'static str,&'static str) {
        Self::PRESETS.iter().find(|r|r.1==self).map(|r|(r.0,r.2))
            .unwrap_or(("custom","Общие настройки для видео и экрана."))
    }
    pub fn patch(id:&str)->Option<Value> {
        if let Some((_,q,_))=Self::PRESETS.iter().find(|r|r.0==id){
            let h=format!("{}p",q.height);
            return Some(json!({"quality":h,"mediaQuality":h,"fps":q.fps,"mediaFps":q.fps,"videoBitrate":q.kbps}));
        }
        if let Some(h @ ("480p"|"720p"|"1080p"))=id.strip_prefix("quality"){
            return Some(json!({"quality":h,"mediaQuality":h}));
        }
        if let Some(f @ (30|60))=id.strip_prefix("fps").and_then(|v|v.parse::<u64>().ok()){
            return Some(json!({"fps":f,"mediaFps":f}));
        }
        let b=id.strip_prefix("videoBitrate")?.parse::<u64>().ok()?;
        matches!(b,0|1500|2500|4500|8000).then(||json!({"videoBitrate":b}))
    }
}

#[derive(Default,Debug)]
pub struct Ui {
    pub status:Value,
    pub shared_queue:Option<Arc<Vec<Value>>>,
    pub prefs:Preferences,
    pub tab:Tab,
    pub panel:Panel,
    pub parent:Option<(Panel,String,bool)>,
    pub panel_since:Option<Instant>,
    pub closing:bool,
    pub section:String,
    pub expand:BTreeSet<String>,
    pub scroll:BTreeMap<String,f32>,
    pub selected:String,
    pub local_preview:String,
    pub hover:String,
    pub pressed:String,
    pub focus:String,
    pub keyboard:bool,
    pub hover_since:Option<Instant>,
    pub notification:Option<(String,bool,Instant)>,
    pub pending_config:Value,
    pub port_change:Option<u16>,
    pub config_revision:u64,
    pub config_at:Option<Instant>,
    pub sources:Value,
    pub data:Value,
    pub busy:bool,
    pub animation_ms:Option<f32>,
}

impl Ui {
    /// Until the first physical pointer event, programmatic focus has the
    /// same visible treatment as keyboard navigation in the reference.
    pub fn initial()->Self {Self{keyboard:true,..Self::default()}}
    pub fn running(&self)->bool { self.status["running"]==true }
    pub fn queue(&self)->&[Value] {
        self.shared_queue.as_deref().or_else(||self.status["queue"].as_array()).map(Vec::as_slice).unwrap_or_default()
    }
    pub fn first(&self)->bool{
        self.tab==Tab::Queue && !self.running() && self.local_preview.is_empty() && self.queue().is_empty()
    }
    pub fn transport(&self)->bool{
        self.tab==Tab::Queue && !self.first() &&
            ((self.running() && self.status["activeKind"]=="queue") || (!self.running() && !self.local_preview.is_empty()))
    }
    pub fn config(&self)->&Value { &self.status["config"] }
    pub fn port(&self)->u64 {
        self.status["port"].as_u64().or_else(||self.config()["port"].as_u64()).unwrap_or(4717)
    }
    pub fn port_patch(&self,draft:&str)->Result<Option<Value>,&'static str>{
        let port=draft.trim().parse::<u16>().ok().filter(|n|(1024..=65400).contains(n))
            .ok_or("Порт — число от 1024 до 65400")?;
        Ok((u64::from(port)!=self.port()).then(||json!({"port":port})))
    }
    pub fn finish_port_change(&mut self,accepted:bool){
        if let Some(port)=self.port_change.take() && accepted{
            self.status["port"]=port.into();
            self.status["config"]["port"]=port.into();
        }
    }
    pub fn quality(&self)->Quality{Quality::read(self.config())}
    pub fn playback_speed(&self)->f64{
        self.status["playback"]["speed"].as_f64().or_else(||self.config()["playbackSpeed"].as_f64()).unwrap_or(1.)
    }
    pub fn loop_mode(&self)->&str{
        string(&self.status["playback"]["loopMode"],string(&self.config()["loopMode"],"once"))
    }
    pub fn playback_choice(&self)->String{
        match self.panel{
            Panel::Speed=>format!("speed:{}",self.playback_speed()),
            Panel::Loop=>format!("loop:{}",self.loop_mode()),
            _=>String::new(),
        }
    }
    pub fn link(&self)->&str{
        let s=&self.status;
        match self.config()["outputMode"].as_str(){
            Some("remote") if s["rtsp"]["remote"]["configured"]==true => string(&s["rtsp"]["remote"]["url"],""),
            Some("remote")=>"",
            Some("tunnel") if s["tunnel"]["ready"]==true => string(&s["tunnel"]["url"],""),
            Some("tunnel")=>"",
            _=>string(&s["playbackUrl"],""),
        }
    }
    pub fn ready(&self)->bool{self.status["linkReady"]==true && !self.link().is_empty()}
    pub fn on_status(&mut self,status:Value){
        self.shared_queue=None;
        self.accept(status,true);
    }
    pub fn on_snapshot(&mut self,status:Value,queue:Arc<Vec<Value>>){
        let changed=self.shared_queue.as_ref().is_none_or(|old|!Arc::ptr_eq(old,&queue));
        // A successful POST acknowledges selection. The asynchronous open
        // can still fail later. Report each failed attempt once, even if
        // polling coalesced the intervening busy state. Do not echo stderr.
        let last=queue_issue(&self.status);
        let next=queue_issue(&status);
        if next!=last || self.status["playback"]["revision"]!=status["playback"]["revision"] {
            if let Some(message)=next {
                self.notice(message,true);
            } else if self.notification.as_ref().is_some_and(|(text,error,_)|
                *error && Some(text.as_str())==last) {
                self.notification=None;
            }
        }
        self.shared_queue=Some(queue);
        self.accept(status,changed);
    }
    pub fn acknowledge(&mut self,revision:u64){
        if revision==self.config_revision{
            self.pending_config=Value::Null;
            self.config_at=None;
        }
    }
    fn accept(&mut self,mut status:Value,queue_changed:bool){
        if let (Some(patch),Some(config))=(self.pending_config.as_object(),status["config"].as_object_mut()){
            config.extend(patch.clone());
        }
        if !self.pressed.is_empty(){
            match self.pressed.as_str(){
                "mediaVolume"|"captureVolume"=>status["config"][&self.pressed]=self.status["config"][&self.pressed].clone(),
                "seekBar"=>status["progress"]["elapsed"]=self.status["progress"]["elapsed"].clone(),
                _=>{}
            }
        }
        // A saved choice must be visible the first time its controls are
        // opened. Do not reopen a manually collapsed section on every poll.
        self.reveal_modes(&status["config"]);
        if self.status["update"]["version"] != status["update"]["version"] {
            self.scroll.remove("updateScroll");
            if self.panel==Panel::Update {
                self.pressed.clear();
                if status["update"]["available"]!=true {
                    self.finish_close();
                }else{
                    self.data["prompted"]=status["update"]["version"].clone();
                }
            }
        }
        self.status=status;
        if matches!(self.panel,Panel::Speed|Panel::Loop) && !(self.running() && self.transport()){
            self.close();
            self.focus.clear();
        }
        if queue_changed && !self.selected.is_empty() && !self.queue().iter().any(|row| row["id"]==self.selected) {
            self.selected.clear();
        }
    }
    pub fn snooze_update(&mut self){
        self.prefs.snooze_until=chrono::Utc::now().timestamp()+86400;
        // The same version is allowed to prompt again after the deadline
        // without requiring a restart of the desktop.
        self.data["prompted"]=Value::Null;
    }
    pub fn skip_update(&mut self){
        self.prefs.skip_version=string(&self.status["update"]["version"],"").to_owned();
        self.prefs.snooze_until=0;
    }
    pub fn offer_update(&mut self){
        let version=string(&self.status["update"]["version"],"");
        if !self.running() && self.panel==Panel::None && self.status["update"]["available"]==true
            && !version.is_empty() && version!=self.prefs.skip_version
            && self.prefs.snooze_until<=chrono::Utc::now().timestamp() && self.data["prompted"]!=version{
            self.data["prompted"]=version.into();
            self.open(Panel::Update);
        }
    }
    pub fn choose(&mut self,patch:Value){
        if !self.pending_config.is_object(){self.pending_config=json!({});}
        self.reveal_modes(&patch);
        if let Some(patch)=patch.as_object(){
            self.pending_config.as_object_mut().unwrap().extend(patch.clone());
            if let Some(config)=self.status["config"].as_object_mut(){config.extend(patch.clone());}
            self.config_revision+=1;
            self.config_at=Some(Instant::now());
        }
    }
    fn reveal_modes(&mut self, config:&Value){
        if matches!(config["captureMode"].as_str(),Some("region"|"desktop"))
            && self.config()["captureMode"]!=config["captureMode"]{
            self.expand.insert("captureMoreSummary".into());
        }
        if matches!(config["audioMode"].as_str(),Some("output"|"device"|"none"))
            && self.config()["audioMode"]!=config["audioMode"]{
            self.expand.insert("audioMoreSummary".into());
        }
    }
    pub fn notice(&mut self,text:impl Into<String>,error:bool){
        self.notification=Some((text.into(),error,Instant::now()));
    }
    pub fn open(&mut self,panel:Panel){
        let nested=matches!((self.panel,panel),
            (Panel::Settings,Panel::Confirm|Panel::Server|Panel::Logs|Panel::Update)
            | (Panel::Collections,Panel::Confirm));
        if nested{
            self.parent=Some((self.panel,self.focus.clone(),self.keyboard));
        }else if panel!=Panel::Select{
            self.parent=None;
        }
        if panel==Panel::Settings && !matches!(self.panel,Panel::Select|Panel::Server){
            self.scroll.remove("panelScroll");
        }
        self.panel=panel;
        self.panel_since=Some(Instant::now());
        self.closing=false;
        self.pressed.clear();
        self.hover.clear();
        if self.section.is_empty(){self.section="setNet".into();}
        self.focus=if panel==Panel::Settings{self.section.clone()}else{self.playback_choice()};
    }
    pub fn finish_close(&mut self){
        if let Some((parent,focus,keyboard))=self.parent.take(){
            self.panel=parent;
            self.focus=focus;
            self.keyboard=keyboard;
            self.closing=false;
            self.pressed.clear();
            self.hover.clear();
            self.panel_since=None;
        }else{
            let anchor=self.panel.popup_anchor();
            self.open(Panel::None);
            if let Some(anchor)=anchor{self.focus=anchor.into();}
        }
    }
    pub fn close(&mut self){
        if self.panel.dialog() && !self.closing && self.animation_ms.is_none(){
            self.closing=true;
            self.panel_since=Some(Instant::now());
        } else {
            self.finish_close();
        }
    }
    pub fn toggle(&mut self,id:&str){
        if !self.expand.remove(id){self.expand.insert(id.into());}
    }
    pub fn toggle_panel(&mut self,panel:Panel) {
        if self.panel==panel {self.close();} else {self.open(panel);}
    }
    pub fn panel_elapsed(&self)->f32{
        self.animation_ms.unwrap_or_else(||self.panel_since.map(|i|i.elapsed().as_secs_f32()*1000.).unwrap_or(1000.))
    }
    pub fn advance_panel(&mut self,reduced:bool)->bool{
        // Reduced motion suppresses the next animation frame. Render the
        // finished popup immediately, not a transparent first frame with
        // active hit targets. Explicit reference samples keep their clock.
        if reduced && self.animation_ms.is_none(){
            if self.closing{self.finish_close();}
            self.panel_since=None;
            return false;
        }
        let ms=self.panel_elapsed();
        if self.closing && ms>=140.{
            self.finish_close();
            return false;
        }
        self.panel!=Panel::None && ms<if self.panel.dialog() && !self.closing{180.}else{140.}
    }
}

fn queue_issue(state:&Value)->Option<&'static str>{
    let playing=state["activeKind"]=="queue" && state["running"]==true;
    Some(match (state["stream"]["queueIssue"].as_str()?,playing) {
        ("denied",true)=>"Нет доступа к ролику. Предыдущий ролик остался в эфире",
        ("denied",false)=>"Нет доступа к ролику. Проверьте ссылку",
        ("timeout",true)=>"Сервер не ответил. Предыдущий ролик остался в эфире",
        ("timeout",false)=>"Сервер ролика не ответил. Проверьте соединение",
        ("limited",_)=>"Сервис ограничил число запросов. Попробуйте позже",
        ("open",true)=>"Ролик не открылся. Предыдущий ролик остался в эфире",
        ("open",false)=>"Ролик не открылся. Проверьте ссылку или файл",
        ("stopped",_)=>"Ролик перестал воспроизводиться. Выберите его заново",
        _=>return None,
    })
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn reminder_and_skip_do_not_suppress_new_offers_or_interrupt_playback(){
        let mut ui=Ui::default();
        let update=|v:&str|json!({"update":{"available":!v.is_empty(),"version":v}});
        ui.on_snapshot(update("0.64.0"),Arc::default());
        ui.offer_update();
        assert_eq!(ui.panel,Panel::Update);
        ui.snooze_update();
        ui.finish_close();
        ui.offer_update();
        assert_eq!(ui.panel,Panel::None);
        ui.prefs.snooze_until=chrono::Utc::now().timestamp()-1;
        ui.status["running"]=true.into();
        ui.offer_update();
        assert_eq!(ui.panel,Panel::None);
        ui.status["running"]=false.into();
        ui.offer_update();
        assert_eq!(ui.panel,Panel::Update);
        ui.snooze_update();
        ui.skip_update();
        ui.finish_close();
        ui.offer_update();
        assert_eq!(ui.panel,Panel::None);
        ui.scroll.insert("updateScroll".into(),88.);
        ui.on_snapshot(update("0.64.1"),Arc::default());
        ui.offer_update();
        assert_eq!(ui.panel,Panel::Update);
        assert!(!ui.scroll.contains_key("updateScroll"));
        ui.on_snapshot(update(""),Arc::default());
        assert_eq!(ui.panel,Panel::None);
    }
    #[test]
    fn late_queue_failure_notifies_once_per_selection_without_revealing_the_address(){
        let mut ui=Ui::default();
        let items=Arc::new(vec![]);
        let mut state=json!({"activeKind":"queue","running":true,"playback":{"revision":3},
            "stream":{"queueIssue":"denied","error":"https://example.invalid/signed"}});
        ui.on_snapshot(state.clone(),items.clone());
        assert_eq!(ui.notification.as_ref().unwrap().0,"Нет доступа к ролику. Предыдущий ролик остался в эфире");
        ui.notification=None;
        ui.on_snapshot(state.clone(),items.clone());
        assert!(ui.notification.is_none());
        state["playback"]["revision"]=json!(4);
        ui.on_snapshot(state.clone(),items.clone());
        assert!(ui.notification.as_ref().unwrap().1);
        state["stream"]["queueIssue"]=Value::Null;
        ui.on_snapshot(state,items);
        assert!(ui.notification.is_none());
    }
    #[test]
    fn port_edit_is_independent_of_pending_settings_and_only_commits_on_success(){
        let mut ui=Ui::default();
        ui.on_status(json!({"port":4717,"config":{"port":4717,"mediaVolume":1.0}}));
        ui.choose(json!({"mediaVolume":1.5}));
        for draft in ["","1023","65401","4717.5","other"]{
            assert!(ui.port_patch(draft).is_err());
        }
        assert_eq!(ui.port_patch("4717"),Ok(None));
        for port in [1024,65400]{
            assert_eq!(ui.port_patch(&port.to_string()),Ok(Some(json!({"port":port}))));
        }
        assert_eq!(ui.port_patch(" 4800 "),Ok(Some(json!({"port":4800}))));
        ui.port_change=Some(4800);
        assert_eq!(ui.port(),4717);
        ui.finish_port_change(false);
        assert_eq!(ui.port_change,None);
        assert_eq!(ui.port(),4717);
        assert_eq!(ui.config()["port"],4717);
        assert_eq!(ui.pending_config,json!({"mediaVolume":1.5}));
        ui.port_change=Some(4800);
        ui.finish_port_change(true);
        assert_eq!(ui.port_change,None);
        assert_eq!(ui.port(),4800);
        assert_eq!(ui.config()["port"],4800);
        assert_eq!(ui.pending_config,json!({"mediaVolume":1.5}));
    }
    #[test]
    fn opening_settings_focuses_the_current_section(){
        let mut ui=Ui::initial();
        ui.open(Panel::Settings);
        assert_eq!(ui.focus,"setNet");
        ui.finish_close();
        ui.section="setDisk".into();
        ui.open(Panel::Settings);
        assert_eq!(ui.focus,"setDisk");
    }
    #[test]
    fn playback_popup_follows_the_live_selection_and_never_outlives_the_queue(){
        let mut ui=Ui::initial();
        ui.on_status(json!({"running":true,"activeKind":"queue","playback":{"loopMode":"one","speed":1.25},
            "config":{"loopMode":"all","playbackSpeed":1}}));
        ui.open(Panel::Loop);
        assert!(ui.keyboard);
        assert_eq!(ui.focus,"loop:one");
        ui.close();
        assert_eq!(ui.focus,"loopSelect");
        ui.keyboard=false;
        ui.open(Panel::Speed);
        assert!(!ui.keyboard);
        assert_eq!(ui.focus,"speed:1.25");
        ui.on_status(json!({"running":true,"activeKind":"screen"}));
        assert_eq!(ui.panel,Panel::None);
        assert!(ui.focus.is_empty());
    }
    #[test]
    fn nested_settings_keep_the_scroll_position_and_return_focus(){
        let mut ui=Ui::default();
        ui.open(Panel::Settings);
        ui.section="setApp".into();
        ui.scroll.insert("panelScroll".into(),148.);
        ui.focus="showLogs".into();
        ui.keyboard=true;
        ui.open(Panel::Logs);
        ui.close();
        assert!(ui.closing);
        ui.finish_close();
        assert_eq!(ui.panel,Panel::Settings);
        assert_eq!(ui.section,"setApp");
        assert_eq!(ui.focus,"showLogs");
        assert!(ui.keyboard);
        assert_eq!(ui.scroll["panelScroll"],148.);
        ui.open(Panel::Select);
        ui.open(Panel::Settings);
        assert_eq!(ui.scroll["panelScroll"],148.);
        ui.open(Panel::None);
        ui.open(Panel::Settings);
        assert!(!ui.scroll.contains_key("panelScroll"));
    }
    #[test]
    fn closing_quality_or_delivery_returns_keyboard_focus_to_its_button(){
        let mut ui=Ui::default();
        for (panel,anchor) in [(Panel::Quality,"playerSettings"),(Panel::Delivery,"deliveryButton")]{
            ui.open(panel);
            ui.focus="menuChild".into();
            ui.keyboard=true;
            ui.close();
            assert_eq!(ui.panel,Panel::None);
            assert_eq!(ui.focus,anchor);
            assert!(ui.keyboard);
        }
    }
    #[test]
    fn quality_changes_only_the_chosen_field_and_synchronizes_sources(){
        for value in [0,1500,2500,4500,8000]{
            assert_eq!(Quality::patch(&format!("videoBitrate{value}")),Some(json!({"videoBitrate":value})));
        }
        assert!(Quality::patch("videoBitrate3333").is_none());
        assert_eq!(Quality::patch("fps60"),Some(json!({"fps":60,"mediaFps":60})));
        for (id,q,_) in Quality::PRESETS{assert_eq!(Quality::read(&Quality::patch(id).unwrap()),q);}
    }
    #[test]
    fn restored_advanced_modes_are_shown_without_overriding_subsequent_collapse(){
        let status=json!({"config":{"captureMode":"region","audioMode":"device"}});
        let mut ui=Ui::default();
        ui.on_status(status.clone());
        assert!(ui.expand.remove("captureMoreSummary"));
        assert!(ui.expand.remove("audioMoreSummary"));
        ui.on_status(status.clone());
        assert!(ui.expand.is_empty());
        ui.choose(json!({"audioMode":"none"}));
        ui.on_status(status);
        assert!(!ui.expand.contains("captureMoreSummary"));
        assert!(ui.expand.contains("audioMoreSummary"));
    }
    #[test]
    fn stale_status_cannot_undo_pending_quality_changes(){
        let status=json!({"config":{"mediaQuality":"720p","quality":"720p","fps":60,"videoBitrate":0}});
        let mut ui=Ui::default();
        ui.on_status(status.clone());
        ui.choose(Quality::patch("eco").unwrap());
        ui.choose(Quality::patch("videoBitrate2500").unwrap());
        ui.on_status(status);
        assert_eq!(ui.quality(),Quality{height:480,fps:30,kbps:2500});
    }
    #[test]
    fn snapshots_keep_large_queues_shared_and_ignore_late_acknowledgements(){
        let queue=Arc::new((0..2000).map(|id|json!({"id":id.to_string()})).collect::<Vec<_>>());
        let mut ui=Ui::default();
        let status=json!({"config":{"mediaQuality":"720p","quality":"720p"}});
        ui.on_snapshot(status.clone(),queue.clone());
        ui.selected="1999".into();
        ui.choose(Quality::patch("eco").unwrap());
        ui.choose(Quality::patch("max").unwrap());
        ui.acknowledge(1);
        ui.on_snapshot(status.clone(),queue.clone());
        assert_eq!(ui.quality().height,1080);
        assert!(std::ptr::eq(ui.queue(),queue.as_slice()));
        ui.acknowledge(2);
        ui.on_snapshot(status,Arc::new(vec![]));
        assert_eq!(ui.quality().height,720);
        assert!(ui.selected.is_empty());
    }
    #[test]
    fn a_tunnel_address_alone_is_not_a_ready_viewer_link(){
        let mut ui=Ui::default();
        ui.on_status(json!({"config":{"outputMode":"tunnel"},"tunnel":{"ready":false,"url":"https://example.test/stream/live.m3u8"},"linkReady":false}));
        assert_eq!(ui.link(),"");
        assert!(!ui.ready());
    }
}
