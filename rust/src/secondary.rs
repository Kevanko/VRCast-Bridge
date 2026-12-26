use crate::{
    Bridge,geometry::{Layout,rect},model::{Panel,string},painting::{Frame,Role},
};
use gpui::{Context,TextAlign};
use serde_json::{Value,json};

fn row_size(id:&str)->(f32,f32){
    if id=="windowPickerButton"{(46.,300.)}else{(36.,320.)}
}

fn select_target(count:usize,focus:usize,key:&str,wrap:bool)->Option<usize>{
    if count==0{return None;}
    let last=count-1;
    Some(match key{
        "home"=>0,"end"=>last,
        "up"|"left" if wrap && focus==0=>last,
        "up"|"left"=>focus.saturating_sub(1),
        "down"|"right" if wrap && focus>=last=>0,
        "down"|"right"=>(focus+1).min(last),
        "pageup"=>focus.saturating_sub(7),
        "pagedown"=>(focus+7).min(last),
        _=>focus.min(last)
    })
}

fn selected_row(id:&str,choices:&[Value],ui:&crate::model::Ui)->usize{
    let config=ui.config();
    let matches=|item:&Value|{
        let patch=&item["patch"];
        match id{
            "trackAudio"|"trackSubtitle"=>patch["_active"]==true,
            "windowPickerButton"=>patch["captureWindowHandle"]==config["captureWindowHandle"],
            "remoteAdapter"=>{
                let address=string(&ui.status["network"]["chosen"],"");
                if config["routeAuto"]==true{patch["routeAuto"]==true}
                else if !address.is_empty(){patch["remoteBindAddress"]==address}
                else if !string(&config["remoteBindName"],"").is_empty(){item["missing"]==true}
                else{patch["routeAuto"]==false && patch["remoteBindAddress"]==""}
            }
            "animeTeam"=>patch["team"]==ui.data["choice"]["team"],
            "animeEpisode"=>patch["episode"]==ui.data["choice"]["episode"],
            _=>patch.as_object().is_some_and(|p|p.iter().all(|(k,v)|v==&config[k.as_str()])),
        }
    };
    choices.iter().position(matches).unwrap_or_default()
}

fn window_rows(windows:&Value)->Vec<Value>{
    windows.as_array().into_iter().flatten().map(|row|{
        let process=string(&row["process"],"");
        let suffix=if row["minimized"]==true{" · свёрнуто"}else{""};
        json!({"label":string(&row["title"],"Окно"),"detail":format!("{process}{suffix}"),
            "patch":{"captureWindowHandle":row["handle"],"audioProcessId":row["pid"].as_u64().or_else(||row["id"].as_u64())}})
    }).collect()
}

impl Bridge{
    pub fn refresh_sources(&mut self,windows_only:bool){
        self.source_revision=self.source_revision.wrapping_add(1);
        let path=if windows_only{"/api/windows"}else{"/api/capture-sources"};
        self.request("GET",path,json!({"_revision":self.source_revision}));
    }

    pub fn apply_sources(&mut self,full:bool,revision:u64,mut result:Value,cx:&mut Context<Self>){
        let mut windows=if full{
            let rows=result["windows"].take();
            if self.ui.data["appliedSources"].as_u64().unwrap_or_default()<=revision{
                self.ui.data["appliedSources"]=revision.into();
                result["windows"]=self.ui.sources["windows"].take();
                self.ui.sources=result;
            }
            rows
        }else{result};
        if revision<self.windows_revision || !windows.is_array(){return;}
        self.windows_revision=revision;
        let mut icons=Vec::new();
        for row in windows.as_array_mut().into_iter().flatten(){
            let icon=row["icon"].take();
            if let (Some(id),Some(data))=(row["handle"].as_str(),icon.as_str())
                && !data.is_empty() && data.len()<=16384 && icons.len()<128{
                icons.push((id.to_owned(),data.to_owned()));
            }
        }
        if self.ui.panel==Panel::Select && self.ui.data["select"]["id"]=="windowPickerButton"{
            let rows=window_rows(&windows);
            let current=selected_row("windowPickerButton",&rows,&self.ui);
            let at=self.ui.focus.strip_prefix("option:").and_then(|v|v.parse::<usize>().ok());
            let prev=at.map(|i|&self.ui.data["select"]["options"][i]["patch"]["captureWindowHandle"]);
            let active=rows.iter().position(|row|Some(&row["patch"]["captureWindowHandle"])==prev).unwrap_or(current);
            self.ui.data["select"]["selected"]=current.into();
            self.ui.data["select"]["options"]=Value::Array(rows);
            // A refreshed list must never redirect an in-progress mouse click
            // onto a different application which took the same row.
            if self.ui.pressed.starts_with("option:"){self.ui.pressed.clear();}
            self.ui.focus=format!("option:{active}");
            self.focus_option("current");
        }
        self.ui.sources["windows"]=windows;
        self.window_icons.retain(|id,image|{
            let present=self.ui.sources["windows"].as_array().into_iter().flatten().any(|r|r["handle"]==id.as_str());
            if !present{cx.drop_image(image.clone(),None);}
            present
        });
        if icons.is_empty(){return;}
        let load=cx.background_executor().spawn(async move{
            icons.into_iter().filter_map(|(id,data)|Some((id,crate::desktop::window_icon(&data)?))).collect::<Vec<_>>()
        });
        cx.spawn(async move|weak,cx|{
            let loaded=load.await;
            let _=weak.update(cx,|v,cx|{
                if v.windows_revision!=revision{return;}
                for (id,image) in loaded{
                    if let Some(old)=v.window_icons.insert(id,image){cx.drop_image(old,None);}
                }
                cx.notify();
            });
        }).detach();
    }

    pub fn open_select(&mut self,id:&str){
        let Some(anchor)=self.hits.iter().find(|h|h.id==id).map(|h|h.area)else{return};
        let mut choices=Vec::new();
        let mut add=|name:&str,patch:Value|choices.push(json!({"label":name,"patch":patch}));
        let list=|key:&str|self.ui.sources[key].as_array().map(Vec::as_slice).unwrap_or_default();
        match id{
            "trackAudio"|"trackSubtitle"=>{
                for (title,mut patch,selected) in crate::tracks::options(&self.ui.data["tracks"],id){
                    patch["_active"]=selected.into();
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
            "remoteAdapter"=>choices=crate::choices::adapter_options(&self.ui),
            "tunnelProviderSelect"=>for value in crate::choices::PROVIDERS{
                add(&crate::choices::provider_label(&self.ui.status["tunnel"],value),json!({"tunnelProvider":value}));
            },
            "windowPickerButton"=>choices=window_rows(&self.ui.sources["windows"]),
            "monitorSource"=>{
                add("Автовыбор основного",json!({"captureMonitorId":""}));
                for row in list("monitors"){
                    let text=format!("{} · {}×{}",string(&row["name"],""),row["width"],row["height"]);
                    add(&text,json!({"captureMonitorId":row["id"]}));
                }
            },
            "muteDevice"=>choices=crate::choices::mute_options(&self.ui),
            "audioOutput"=>{
                add("Выберите выход",json!({"audioOutputId":""}));
                for row in list("audioOutputs"){add(string(&row["name"],"Выход"),json!({"audioOutputId":row["id"]}));}
            },
            "audioDevice"=>for row in list("audioDevices"){
                let name=string(row,string(&row["name"],""));
                add(name,json!({"captureAudioDevice":name}));
            },
            _=>return,
        }
        let parent=match self.ui.panel{Panel::Settings=>"settings",Panel::Add=>"add",_=>"main"};
        let current=selected_row(id,&choices,&self.ui);
        self.ui.data["select"]=json!({"id":id,"options":choices,"parent":parent,"x":anchor.x,"y":anchor.y,"w":anchor.w,"h":anchor.h,"selected":current});
        self.ui.scroll.remove("selectScroll");
        self.ui.open(Panel::Select);
        self.focus_option("current");
        if id=="windowPickerButton"{self.refresh_sources(true);}
    }

    pub fn focus_option(&mut self,key:&str){
        let data=&self.ui.data["select"];
        let count=data["options"].as_array().map_or(0,Vec::len);
        let current=data["selected"].as_u64().unwrap_or_default() as usize;
        let here=self.ui.focus.strip_prefix("option:").and_then(|v|v.parse().ok()).unwrap_or(current);
        let id=string(&data["id"],"");
        let Some(mut next)=select_target(count,here,key,id=="windowPickerButton")else{self.ui.focus.clear();return};
        if data["options"][next]["disabled"]==true{
            let enabled=|i:&usize|data["options"][*i]["disabled"]!=true;
            next=match key{
                "down"|"right"|"pagedown"=>(next..count).find(enabled).unwrap_or(here),
                "home"=>(0..count).find(enabled).unwrap_or(here),
                _=>(0..=next).rev().find(enabled).unwrap_or(here),
            };
        }
        let (height,maximum)=row_size(id);
        let available=maximum-14.;
        let top=next as f32*height;
        let offset=self.ui.scroll.entry("selectScroll".into()).or_default();
        *offset=offset.min(top).max(top+height-available);
        self.ui.focus=format!("option:{next}");
        if key!="current"{self.ui.keyboard=true;}
    }
    pub fn close_select(&mut self){
        let anchor=string(&self.ui.data["select"]["id"],"").to_owned();
        let parent=match string(&self.ui.data["select"]["parent"],""){
            "settings"=>Panel::Settings,"add"=>Panel::Add,_=>Panel::None,
        };
        self.ui.open(parent);
        self.ui.panel_since=None;
        self.ui.focus=anchor;
        self.ui.data["select"]=Value::Null;
    }
    pub fn selected_option(&mut self,key:&str,cx:&mut Context<Self>){
        let Ok(i)=key.parse::<usize>()else{return};
        if self.ui.data["select"]["options"][i]["disabled"]==true{return;}
        let mut value=self.ui.data["select"]["options"][i]["patch"].clone();
        if let Some(fields)=value.as_object_mut(){fields.remove("_active");}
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
        }else if value.is_object(){
            let immediate=matches!(self.ui.data["select"]["id"].as_str(),Some("remoteAdapter"|"tunnelProviderSelect"|"phoneAccess"|"muteDevice"));
            self.configure(value,cx);
            if immediate{self.flush();}
        }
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
            let picker=data["id"]=="windowPickerButton";
            let (step,max)=row_size(string(&data["id"],""));
            let h=(rows.len().max(1) as f32*step+14.).min(max);
            let y=if val("y")+val("h")+6.+h>l.window.h{val("y")-h-6.}else{val("y")+val("h")+6.};
            let label_width=if picker{val("w")}else{
                rows.iter().take(100).map(|row|f.measure(string(&row["label"],""),13.,500.)+42.)
                    .fold(val("w"),f32::max).min((l.window.w-16.).min(520.))
            };
            let r=rect(val("x").min(l.window.w-label_width-8.).max(8.),y.max(8.),label_width,h);
            f.edit_line=None;
            f.popup(if picker{"windowPickerList"}else{"selectMenu"},r,panel,self.ui.panel_elapsed(),false);
            f.hit("selectScroll",r,Role::Scroll,true,"");
            self.scroll_limits.insert("selectScroll".into(),(rows.len() as f32*step+14.-h).max(0.));
            let dy=self.ui.scroll.get("selectScroll").copied().unwrap_or_default();
            f.clip=r.inset(1.,1.);
            if rows.is_empty(){f.center(r,if picker{"Открытых окон не найдено"}else{"Список пуст"},12.,400.,p.muted);}
            for (i,item) in rows.iter().enumerate(){
                let row=r.row(7.+step*i as f32-dy,step).inset(7.,0.);
                if !row.intersect(r).visible(){continue;}
                let id=format!("option:{i}");
                let enabled=item["disabled"]!=true;
                f.hit(&id,row,Role::Button,enabled,"");
                let outer=f.press(&id,row,0.985);
                if data["selected"]==i{f.fill(row,8.,p.accent_soft);}
                else if enabled && f.hover==id{f.fill(row,8.,p.raise);}
                if picker{
                    let handle=string(&item["patch"]["captureWindowHandle"],"");
                    let icon=row.col(8.,20.).square(20.);
                    if let Some(image)=self.window_icons.get(handle){f.image(icon,4.,image.clone(),false);}
                    else{f.border(icon,5.,1.,p.edge);}
                    let area=row.skip(38.).trim(8.);
                    f.verbatim(area.row(8.,16.),string(&item["label"],""),f.font,13.,500.,p.text,TextAlign::Left);
                    f.verbatim(area.row(24.,14.),string(&item["detail"],""),f.font,11.,400.,p.muted,TextAlign::Left);
                }else{f.text(row.inset(8.,0.),string(&item["label"],""),13.,500.,if enabled{p.text}else{p.faint});}
                f.transform=outer;
            }
            return;
        }
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn native_picker_uses_the_configured_option_and_windows_wrap(){
        let mut ui=crate::model::Ui::default();
        ui.on_status(json!({"config":{"captureWindowHandle":"y","cacheLimitGb":4}}));
        let rows=window_rows(&json!([
            {"handle":"x","pid":10,"title":"Same","process":"first"},
            {"handle":"y","pid":11,"title":"Same","process":"second","minimized":true}
        ]));
        assert_eq!(selected_row("windowPickerButton",&rows,&ui),1);
        assert_eq!(rows[1]["detail"],"second · свёрнуто");
        assert_eq!(rows[1]["patch"]["audioProcessId"],11);
        assert_eq!(select_target(2,1,"down",true),Some(0));
        assert_eq!(select_target(2,0,"up",true),Some(1));
        assert_eq!(select_target(2,0,"up",false),Some(0));
        assert_eq!(select_target(0,0,"end",true),None);
        assert_eq!(select_target(42,38,"pagedown",false),Some(41));
        let options=[0,1,2,4,8].map(|n|json!({"patch":{"cacheLimitGb":n}}));
        assert_eq!(selected_row("cacheLimit",&options,&ui),3);
    }
}
