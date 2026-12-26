use crate::{
    Bridge,geometry::{Layout,rect},model::{Panel,string},painting::{Button,Frame,Role},
};
use gpui::Context;
use serde_json::{Value,json};

impl Bridge{
    pub fn open_select(&mut self,id:&str){
        let Some(anchor)=self.hits.iter().find(|h|h.id==id).map(|h|h.area)else{return};
        let mut choices=Vec::new();
        let mut add=|name:&str,patch:Value|choices.push(json!({"label":name,"patch":patch}));
        let list=|key:&str|self.ui.sources[key].as_array().map(Vec::as_slice).unwrap_or_default();
        match id{
            "trackAudio"|"trackSubtitle"=>{
                for (title,mut patch,_) in crate::tracks::options(&self.ui.data["tracks"],id){
                    patch["_item"]=self.ui.data["tracks"]["id"].clone();
                    add(&title,patch);
                }
            }
            "animeEpisode"=>{
                for episode in self.ui.data["inspect"]["episodes"].as_array().into_iter().flatten(){
                    let name=string(&episode["name"],"");
                    let label=format!("{}{}{}",string(&episode["number"],""),if name.is_empty(){""}else{". "},name);
                    add(&label,json!({"episode":episode["id"]}));
                }
            }
            "animeTeam"=>{
                for team in self.ui.data["inspect"]["teams"].as_array().into_iter().flatten(){
                    add(&crate::dialogs::team_label(team),json!({"team":team["id"],"translation":team["translation"]}));
                }
            }
            "phoneAccess"=>for (text,val) in [("Выключен",false),("Включён",true)]{add(text,json!({"lanAccess":val}));},
            "cacheLimit"=>for limit in [0,1,2,4,8,16]{
                let text=if limit==0{"Авто".into()}else{format!("{limit} ГБ")};
                add(&text,json!({"cacheLimitGb":limit}));
            },
            "cacheRoot"=>{
                add("Авто",json!({"cacheRoot":""}));
                for drive in self.ui.status["cache"]["drives"].as_array().into_iter().flatten(){
                    let root=string(&drive["root"],string(&drive["path"],""));
                    add(string(&drive["label"],root),json!({"cacheRoot":root}));
                }
            },
            "remoteAdapter"=>{
                add("Авто",json!({"routeAuto":true,"remoteBindAddress":"","remoteBindName":""}));
                add("Как в системе",json!({"routeAuto":false,"remoteBindAddress":"","remoteBindName":""}));
                for a in self.ui.status["network"]["adapters"].as_array().into_iter().flatten(){
                    add(string(&a["name"],"Адаптер"),json!({"routeAuto":false,"remoteBindAddress":a["address"],"remoteBindName":a["name"]}));
                }
            },
            "tunnelProviderSelect"=>for (name,value) in [("Авто — самый быстрый","auto"),("Cloudflare","cloudflare"),("Serveo","serveo"),("Pinggy — ссылка на час","pinggy")]{
                add(name,json!({"tunnelProvider":value}));
            },
            "windowPickerButton"=>for row in list("windows"){
                add(string(&row["title"],"Окно"),json!({"captureWindowHandle":row["handle"],"audioProcessId":row["pid"]}));
            },
            "monitorSource"=>{
                add("Автовыбор основного",json!({"captureMonitorId":""}));
                for row in list("monitors"){
                    let text=format!("{} · {}×{}",string(&row["name"],""),row["width"],row["height"]);
                    add(&text,json!({"captureMonitorId":row["id"]}));
                }
            },
            "audioOutput"|"muteDevice"=>{
                let key=if id=="audioOutput"{"audioOutputId"}else{"muteDevice"};
                add("Авто",json!({(key):""}));
                for row in list("audioOutputs"){add(string(&row["name"],"Выход"),json!({(key):row["id"]}));}
            },
            "audioDevice"=>for row in list("audioDevices"){
                let name=string(row,string(&row["name"],""));
                add(name,json!({"captureAudioDevice":name}));
            },
            _=>return,
        }
        let parent=match self.ui.panel{Panel::Settings=>"settings",Panel::Add=>"add",_=>"main"};
        self.ui.data["select"]=json!({"id":id,"options":choices,"parent":parent,"x":anchor.x,"y":anchor.y,"w":anchor.w,"h":anchor.h});
        self.ui.scroll.remove("selectScroll");
        self.ui.open(Panel::Select);
    }
    pub fn close_select(&mut self){
        let parent=match string(&self.ui.data["select"]["parent"],""){
            "settings"=>Panel::Settings,"add"=>Panel::Add,_=>Panel::None,
        };
        self.ui.open(parent);
        self.ui.panel_since=None;
        self.ui.data["select"]=Value::Null;
    }
    pub fn selected_option(&mut self,key:&str,cx:&mut Context<Self>){
        let Ok(i)=key.parse::<usize>()else{return};
        let mut value=self.ui.data["select"]["options"][i]["patch"].clone();
        if let Some(id)=value.as_object_mut().and_then(|fields|fields.remove("_item")){
            if id==crate::tracks::focus(&self.ui){
                self.update_tracks(string(&id,""),value);
            }else{
                self.ui.notice("Сейчас выбран другой ролик.",true);
            }
        }else if self.ui.data["select"]["parent"]=="add"{
            if let Some(fields)=value.as_object(){
                for (name,val) in fields{self.ui.data["choice"][name]=val.clone();}
            }
        }else if value.is_object(){self.configure(value,cx);}
        self.close_select();
    }

    pub fn secondary(&mut self,f:&mut Frame,l:Layout){
        let p=f.palette;
        let panel=self.ui.panel;
        match panel{
            Panel::Add=>return self.add_dialog(f,l),
            Panel::Confirm=>return self.confirm_dialog(f,l),
            Panel::Update=>return self.update_dialog(f,l),
            Panel::Server=>return self.server_dialog(f,l),
            _=>{}
        }
        if panel==Panel::Select{
            if self.ui.data["select"]["parent"]=="settings" || self.ui.data["select"]["parent"]=="add"{
                let stamp=self.ui.panel_since.take();
                if self.ui.data["select"]["parent"]=="add"{self.add_dialog(f,l);}else{self.settings(f);}
                self.ui.panel_since=stamp;
                f.transform=crate::painting::Transition::rest();
                f.clip=l.window;
            }
            let data=&self.ui.data["select"];
            let val=|key:&str|data[key].as_f64().unwrap_or_default() as f32;
            let rows=data["options"].as_array().map(Vec::as_slice).unwrap_or_default();
            let h=(rows.len().max(1) as f32*36.+12.).min(320.);
            let y=if val("y")+val("h")+6.+h>l.window.h{val("y")-h-6.}else{val("y")+val("h")+6.};
            let r=rect(val("x"),y.max(8.),val("w"),h);
            f.popup("selectMenu",r,panel,self.ui.panel_elapsed(),false);
            f.hit("selectScroll",r,Role::Scroll,true,"");
            self.scroll_limits.insert("selectScroll".into(),(rows.len() as f32*36.+12.-h).max(0.));
            let dy=self.ui.scroll.get("selectScroll").copied().unwrap_or_default();
            if rows.is_empty(){f.center(r,"Список пуст",13.,400.,p.muted);}
            for (i,item) in rows.iter().enumerate(){
                let row=r.row(6.+36.*i as f32-dy,36.).inset(5.,0.);
                if !row.intersect(r).visible(){continue;}
                let id=format!("option:{i}");
                f.hit(&id,row,Role::Button,true,"");
                if f.hover==id{f.fill(row,7.,p.sel);}
                f.text(row.inset(8.,0.),string(&item["label"],""),13.,500.,p.text);
            }
            return;
        }
        let data=&self.ui.data;
        let rename=string(&data["confirm"]["action"],"").starts_with("rename");
        let (id,heading,desc,ok,cancel,submit)=match panel{
            Panel::Confirm=>("confirmDialog",string(&data["confirm"]["title"],"Точно?"),string(&data["confirm"]["detail"],""),
                string(&data["confirm"]["ok"],"Удалить"),"Отмена","confirmOk"),
            Panel::Update=>("updateDialog","Новая версия",string(&self.ui.status["update"]["notes"],""),"Обновить","Позже","applyUpdate"),
            Panel::Server=>("serverDialog","Сервер","Постоянная ссылка","Сохранить","Отмена","saveServer"),
            Panel::Add=>("addDialog",string(&data["inspect"]["title"],"Добавить в очередь"),string(&data["inspect"]["message"],""),"Добавить","Отмена","addConfirm"),
            _=>("checkMenu","Проверка ссылки",string(&data["message"],""),"Проверить снова","Закрыть","deliveryCheck"),
        };
        let r=l.window.centered(480.,if rename{198.}else{178.});
        f.popup(id,r,panel,self.ui.panel_elapsed(),self.ui.closing);
        let b=r.inset(21.,21.);
        f.text(b.row(0.,24.),heading,16.,700.,p.text);
        if rename{
            self.inputs.entry("renameField".into()).or_default().paint(f,"renameField",b.row(42.,40.),"Название",14.);
        }else{f.paragraph(b.row(36.,54.),desc,13.,400.,18.,p.soft,false);}
        let actions=b.row(b.h-36.,36.);
        f.button("confirmCancel",actions.col(b.w-252.,112.),"",cancel,Button::Normal,true,"");
        f.button(submit,actions.end(132.),"",ok,if panel==Panel::Confirm&&!rename{Button::Danger}else{Button::Primary},true,"");
    }
}
