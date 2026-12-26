//! Only the visible pairing panel needs a periodic address and PIN refresh.
use crate::{Bridge, model::{Panel, Ui}};
use gpui::{Context, Task};
use serde_json::{Value,json};
use std::time::Duration;

#[derive(Default)]
pub struct PhonePanel {
    poll:Option<Task<()>>,
    generation:u64,
    pending:bool,
    port:Option<u64>,
    pub code:Option<qrcode::QrCode>,
}

fn visible(ui:&Ui,shown:bool)->bool{
    shown && ui.config()["lanAccess"]==true && ui.pending_config["lanAccess"].is_null()
        && ui.section=="setPhone" && !ui.closing
        && (ui.panel==Panel::Settings || ui.panel==Panel::Select && ui.data["select"]["parent"]=="settings")
}

impl PhonePanel {
    #[cfg(feature="qa")]
    pub fn fixture(&mut self,ui:&mut Ui,info:&Value){
        self.invalidate(ui);
        if info.is_object(){
            self.pending=true;
            self.apply(ui,Some(self.generation),Some(info.clone()));
        }
    }

    fn invalidate(&mut self,ui:&mut Ui) {
        self.poll=None;
        self.generation=self.generation.wrapping_add(1);
        self.pending=false;
        self.code=None;
        if let Some(fields)=ui.data.as_object_mut(){
            for name in ["phoneUrl","pin","phoneQr","phoneNote"]{fields.remove(name);}
        }
    }

    fn apply(&mut self,ui:&mut Ui,revision:Option<u64>,result:Option<Value>)->bool {
        if revision!=Some(self.generation) || !self.pending{return false;}
        self.pending=false;
        let result=result.as_ref();
        if let Some(info)=result && info["lanAccess"]!=false
            && let (Some(base),Some(pin))=(info["addresses"][0].as_str().filter(|s|!s.is_empty()),info["pin"].as_str())
            && pin.len()==6 && pin.as_bytes().iter().all(u8::is_ascii_digit){
            let text=format!("{base}/m#{pin}");
            if ui.data["phoneQr"]==text{return false;}
            self.code=qrcode::QrCode::new(text.as_bytes()).ok();
            ui.data["phoneUrl"]=format!("{base}/m").into();
            ui.data["phoneQr"]=text.into();
            ui.data["pin"]=format!("{} {}",&pin[..3],&pin[3..]).into();
            ui.data["phoneNote"]=Value::Null;
            return true;
        }
        let note=match result{
            None=>"Не удалось получить адрес",
            Some(info) if info["lanAccess"]==false=>"Доступ с телефона выключен",
            Some(_)=>"Нет сети Wi-Fi",
        };
        if ui.data["phoneNote"]==note{return false;}
        self.code=None;
        for key in ["phoneUrl","pin","phoneQr"]{ui.data[key]=Value::Null;}
        ui.data["phoneNote"]=note.into();
        true
    }
}

impl Bridge{
    pub fn clear_phone(&mut self){
        self.phone.invalidate(&mut self.ui);
    }

    fn fetch_phone(&mut self){
        if self.phone.pending{return;}
        self.phone.generation=self.phone.generation.wrapping_add(1);
        let body=json!({"_revision":self.phone.generation});
        if let Some(desktop)=&self.desktop{
            self.phone.pending=desktop.commands.try_send(("GET".into(),"/api/lan-info".into(),body)).is_ok();
        }
    }

    pub fn watch_phone(&mut self,cx:&mut Context<Self>){
        let Some(desktop)=self.desktop.as_ref() else{return};
        let shown=visible(&self.ui,desktop.view.borrow().visible);
        let port=self.ui.status["port"].as_u64();
        if self.phone.poll.is_some() && (!shown || self.phone.port!=port){
            self.clear_phone();
        }
        if !shown || self.phone.poll.is_some(){return;}
        self.phone.port=port;
        self.fetch_phone();
        self.phone.poll=Some(cx.spawn(async move|weak,cx|{
            loop{
                cx.background_executor().timer(Duration::from_secs(4)).await;
                if weak.update(cx,|v,_|v.fetch_phone()).is_err(){break;}
            }
        }));
    }

    pub fn receive_phone(&mut self,reply:crate::desktop::Reply,cx:&mut Context<Self>){
        if self.phone.apply(&mut self.ui,reply.revision,reply.result.ok()){cx.notify();}
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn only_a_visible_enabled_phone_panel_polls(){
        let mut ui=Ui::default();
        ui.on_status(json!({"config":{"lanAccess":true}}));
        ui.section="setPhone".into();
        assert!(!visible(&ui,true));
        ui.open(Panel::Settings);
        assert!(visible(&ui,true));
        assert!(!visible(&ui,false));
        ui.choose(json!({"lanAccess":false}));
        assert!(!visible(&ui,true));
    }
    #[test]
    fn stale_pin_and_repeated_address_do_not_repaint(){
        let mut ui=Ui::default();
        let data=||Some(json!({"addresses":["http://127.0.0.1:4717"],"pin":"000000"}));
        let mut panel=PhonePanel{generation:10,pending:true,..Default::default()};
        panel.invalidate(&mut ui);
        panel.pending=true;
        assert!(!panel.apply(&mut ui,Some(10),data()));
        assert!(panel.pending && panel.code.is_none());
        assert!(panel.apply(&mut ui,Some(11),data()));
        assert!(panel.code.is_some());
        assert_eq!(ui.data["phoneUrl"],"http://127.0.0.1:4717/m");
        panel.pending=true;
        assert!(!panel.apply(&mut ui,Some(11),data()));
        panel.pending=true;
        assert!(panel.apply(&mut ui,Some(11),Some(json!({"addresses":[]}))));
        assert!(panel.code.is_none() && ui.data["pin"].is_null() && ui.data["phoneUrl"].is_null());
    }
}
