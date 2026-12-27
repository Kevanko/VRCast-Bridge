//! The launch button copies a viewer link once and checks that specific
//! broadcast. Stale results cannot reopen UI after stop or a route change.
use crate::{
    Bridge, geometry::{Layout,Rect,rect}, model::{Panel,Ui,string},
    painting::{Button,Frame,Role},
};
use gpui::{ClipboardItem,Context};
use serde_json::{Value,json};
use std::time::{Duration,Instant};

#[derive(Default)]
pub struct Checks{
    revision:u64,
    start:Option<Launch>,
    checking:Option<String>,
    result:Option<Value>,
}

struct Launch{
    switching:bool,
    accepted:bool,
    copied:bool,
    when:Instant,
}

fn viewer_url(url:&str)->bool{
    url::Url::parse(url).is_ok_and(|u|matches!(u.scheme(),"http"|"https"|"rtsp"|"rtspt")
        && u.host_str().is_some() && u.username().is_empty() && u.password().is_none())
}

fn problems(n:usize)->&'static str{
    if (11..=14).contains(&(n%100)){return "проблем";}
    match n%10{1=>"проблема",2..=4=>"проблемы",_=>"проблем"}
}

impl Checks{
    pub fn reset(&mut self){
        self.revision=self.revision.wrapping_add(1);
        self.start=None;
        self.checking=None;
        self.result=None;
    }
    pub fn launch(&mut self,switching:bool){
        self.reset();
        self.start=Some(Launch{switching,accepted:false,copied:false,when:Instant::now()});
    }
    pub fn accepted(&mut self){
        if let Some(start)=self.start.as_mut(){start.accepted=true;}
    }
    pub fn visible(&self)->bool{
        self.start.is_some() || self.checking.is_some() || self.result.as_ref().is_some_and(|s|s["ok"]!=true)
    }
    pub fn pending(&self)->bool{self.start.is_some() || self.checking.is_some()}
    pub fn label(&self)->String{
        if self.start.is_some(){return "Готовлю ссылку…".into();}
        if self.checking.is_some(){return "Проверяю ссылку…".into();}
        if let Some(checks)=self.result.as_ref().and_then(|v|v["checks"].as_array()){
            let n=checks.iter().filter(|v|v["ok"]!=true && v["level"]=="error").count();
            return format!("Не открывается · {n} {}",problems(n));
        }
        "Проверка не удалась".into()
    }
    #[cfg(feature="qa")]
    pub fn passed(&self)->bool{self.result.as_ref().is_some_and(|s|s["ok"]==true)}
    #[cfg(feature="qa")]
    pub fn fixture(&mut self,c:&Value){
        self.reset();
        if c.is_object(){self.result=Some(c.clone());}
    }
}

impl Bridge{
    pub fn check_now(&mut self){
        self.checks.reset();
        if !self.ui.running(){return;}
        self.checks.checking=Some(self.ui.link().to_owned());
        self.request("POST","/api/link/check",json!({"_revision":self.checks.revision}));
    }
    pub fn check_progress(&mut self,cx:&mut Context<Self>){
        if !self.ui.running(){return;}
        let Some(start)=&mut self.checks.start else{return};
        if !start.accepted{return;}
        let address=self.ui.link();
        if !start.copied && viewer_url(address){
            cx.write_to_clipboard(ClipboardItem::new_string(address.to_owned()));
            self.ui.notice(if start.switching{"Идёт показ — ссылка скопирована"}
                else{"Идёт показ — ссылка скопирована, вставьте её в плеер"},false);
            start.copied=true;
        }
        if (start.copied && self.ui.ready() && self.ui.status["stream"]["ready"]==true)
            || start.when.elapsed()>=Duration::from_secs(42){
            self.check_now();
        }
    }
    pub fn check_done(&mut self,revision:Option<u64>,result:anyhow::Result<Value>){
        if revision!=Some(self.checks.revision) || !self.ui.running(){return;}
        let Some(link)=self.checks.checking.take()else{return};
        if link!=self.ui.link(){
            if self.ui.ready(){self.check_now();}
            return;
        }
        let info=match result{
            Ok(data)=>data,
            Err(error)=>json!({"ok":false,"error":error.to_string()}),
        };
        if info["ok"]==true{
            self.ui.notice("Ссылка проверена — открывается",false);
            if self.ui.panel==Panel::Check{self.ui.close();}
        }
        self.checks.result=Some(info);
    }
    pub fn check_toggle(&self,f:&mut Frame,l:Layout,quality:Rect,tabs_end:f32){
        if !self.ui.running() || !self.checks.visible(){return;}
        let p=f.palette;
        let pending=self.checks.pending();
        let text=self.checks.label();
        // Reserve room for the independent video recovery action even if the
        // stream check returns a long diagnostic or the font is enlarged.
        let room=quality.x-tabs_end-40.-24.;
        let width=if l.narrow || room<100.{40.}else{(50.+f.control_width(&text,13.,500.)).min(room)};
        let r=rect(quality.x-width-8.,l.toolbar.cy()-20.,width,40.);
        f.hit("checkChip",r,Role::Button,true,&text);
        f.border(r,10.,1.,if self.ui.panel==Panel::Check{p.accent_line}else if pending{p.edge}else{p.live.opacity(0.45)});
        let color=if pending{p.soft}else{p.live_text};
        let icon=if pending{"refresh"}else{"alert"};
        if width<=40.{f.icon(r,icon,16.,color);}
        else{
            f.icon(r.col(13.,16.),icon,16.,color);
            let area=r.skip(37.).trim(13.);
            let line=area.centered(area.w,18.19*f.scale);
            f.mark("checkChipText",line);
            f.text(line.inset(-1.,0.),&text,13.,500.,color);
        }
    }

    pub fn check_menu(&mut self,f:&mut Frame,l:Layout){
        let Some(anchor)=f.marks.get("checkChip").copied() else{return};
        let p=f.palette;
        let data=self.checks.result.as_ref().unwrap_or(&Value::Null);
        let mut items=data["checks"].as_array().cloned().unwrap_or_default();
        items.sort_by_key(|item|(item["ok"]==true,item["level"]=="warn"));
        if items.is_empty(){
            let row=if let Some(error)=data["error"].as_str(){
                json!({"message":error,"fix":"Проверьте, что показ идёт, и нажмите «Проверить снова».","level":"error"})
            }else{json!({"message":"Проверяю…","level":"wait"})};
            items.push(row);
        }
        let mut lines=Vec::new();
        let mut total=0.;
        for item in &items{
            let msg=string(&item["message"],"");
            let fix=string(&item["fix"],"");
            let h1=f.wrapped(msg,316.,13.,400.).len() as f32*18.85*f.scale;
            let h2=if fix.is_empty(){0.}else{2.+f.wrapped(fix,316.,12.,400.).len() as f32*17.4*f.scale};
            total+=h1+h2+10.;
            lines.push((msg,fix,h1,h2));
        }
        let max_h=(l.window.h-anchor.bottom()-24.).max(150.);
        let y=anchor.bottom()+8.;
        let caption=10.+16.8*f.scale;
        let required=total+72.+caption;
        let height=required.min(max_h);
        let r=rect((anchor.right()-380.).max(8.),y,380.,height);
        f.popup("checkMenu",r,Panel::Check,self.ui.panel_elapsed(),false);
        let b=r.inset(15.,15.);
        f.hit("panelScroll",b,Role::Scroll,true,"");
        let limit=(required-height).max(0.);
        self.scroll_limits.insert("panelScroll".into(),limit);
        let b=b.offset(0.,-self.ui.scroll.get("panelScroll").copied().unwrap_or_default().min(limit));
        f.mark("checkTitle",b.row(0.,caption));
        f.text(b.row(6.,caption-10.).inset(12.,0.),"Проверка ссылки",12.,600.,p.muted);
        f.mark("checkList",b.row(caption+10.,total-10.));
        let mut y=caption+10.;
        for (item,(msg,fix,h1,h2)) in items.iter().zip(lines){
            let row=b.row(y,h1+h2).inset(4.,0.);
            let ok=item["ok"]==true;
            let bad=!ok && item["level"]=="error";
            let color=if ok{p.ok}else if bad{p.live_text}else{p.cue};
            if item["level"]!="wait"{f.icon(row.at(0.,2.,16.,16.),if ok{"check"}else{"alert"},16.,color);}
            let text=row.skip(26.);
            f.paragraph(text.row(0.,h1),msg,13.,400.,18.85*f.scale,if bad{p.text}else{p.soft},false);
            if h2>0.{f.paragraph(text.row(h1+2.,h2-2.),fix,12.,400.,17.4*f.scale,p.muted,false);}
            y+=h1+h2+10.;
        }
        let button=b.row(y,32.).left((46.+f.measure("Проверить снова",13.,500.)).min(b.w));
        f.button("checkAgain",button,"refresh","Проверить снова",Button::Normal,!self.checks.pending(),"");
    }
}

pub fn changed_link(ui:&Ui)->Option<u64>{
    let at=ui.status["delivery"]["tunnel"]["changedAt"].as_u64()?;
    let url=ui.link();
    (at>ui.prefs.link_changed_seen && ui.config()["outputMode"]=="tunnel"
        && url.starts_with("https://") && viewer_url(url)).then_some(at)
}

pub fn changed_banner(ui:&Ui,f:&mut Frame,area:Rect){
    let p=f.palette;
    f.mark("linkChanged",area);
    f.fill(area,0.,p.surface);
    f.fill(area.row(area.h-1.,1.),0.,p.live);
    let b=area.inset(16.,8.);
    let w=22.+f.measure("Скопировать",13.,500.);
    let text=b.trim(w+56.);
    f.text(text.row(0.,18.),"Ссылка для друзей обновилась — скопируйте её снова",13.,700.,p.text);
    f.mark("linkChangedWhy",text.row(18.,16.));
    f.text(text.row(18.,16.),string(&ui.status["delivery"]["tunnel"]["friendsReason"],""),11.,400.,p.muted);
    f.button("linkChangedCopy",b.trim(46.).end(w).centered(w,32.),"","Скопировать",Button::Primary,true,"");
    f.button("linkChangedClose",b.end(36.).square(36.),"close","",Button::Plain,true,"Закрыть");
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn changed_address_is_announced_only_once(){
        let mut ui=Ui::default();
        ui.on_status(json!({"config":{"outputMode":"tunnel"},"delivery":{"tunnel":{"changedAt":50}},
            "tunnel":{"ready":true,"url":"https://sample.invalid/stream/live.m3u8"}}));
        assert_eq!(changed_link(&ui),Some(50));
        ui.prefs.link_changed_seen=50;
        assert_eq!(changed_link(&ui),None);
        ui.status["delivery"]["tunnel"]["changedAt"]=51.into();
        assert_eq!(changed_link(&ui),Some(51));
        ui.status["tunnel"]["ready"]=false.into();
        assert_eq!(changed_link(&ui),None);
        assert!(viewer_url("rtspt://127.0.0.1:8554/live"));
        assert!(!viewer_url("file:///movie"));
    }
    #[test]
    fn cancelled_check_is_invalidated(){
        let mut checks=Checks::default();
        checks.launch(false);
        let rev=checks.revision;
        checks.reset();
        assert!(!checks.visible());
        assert_ne!(rev,checks.revision);
        assert_eq!(problems(12),"проблем");
        assert_eq!(problems(22),"проблемы");
    }
}
