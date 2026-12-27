//! Track controls stay inside the active queue row. Only the focused item
//! needs a full probe. Visible sidecar hints share a directory scan.
use crate::{
    Bridge, geometry::Rect, model::{Tab, Ui, string}, painting::{Button, Frame, Role},
};
use serde_json::{Value,json};
use std::path::Path;

fn list<'a>(info:&'a Value,name:&str)->&'a [Value]{
    info[name].as_array().map(Vec::as_slice).unwrap_or_default()
}

fn label(lang:&str,plural:bool)->Option<&'static str>{
    let lower=lang.to_ascii_lowercase();
    let code=lower.split(['-','_']).next()?;
    let forms=match code{
        "rus"|"russian"|"ru"=>["Русский","Русские"],
        "eng"|"english"|"en"=>["Английский","Английские"],
        "jpn"|"jap"|"ja"=>["Японский","Японские"],
        "ukr"|"uk"=>["Украинский","Украинские"],
        "ger"|"deu"|"de"=>["Немецкий","Немецкие"],
        "fra"|"fre"|"fr"=>["Французский","Французские"],
        "spa"|"es"=>["Испанский","Испанские"],
        "zho"|"chi"|"zh"=>["Китайский","Китайские"],
        "kor"|"ko"=>["Корейский","Корейские"],
        "ita"|"it"=>["Итальянский","Итальянские"],
        _=>return None,
    };
    Some(forms[usize::from(plural)])
}

pub fn subtitle_badge(info:&Value)->Option<String>{
    let first=list(info,"external").first()?;
    Some(match label(string(&first["lang"],""),true){
        Some(language)=>format!("Есть {} субтитры",language.to_lowercase()),
        None=>"Есть субтитры".into(),
    })
}

fn name(item:&Value,index:usize)->String{
    let lang=string(&item["lang"],"");
    let display=if let Some(language)=label(lang,false){language.to_owned()}
        else if lang.is_empty(){format!("Дорожка {}",index+1)}else{lang.to_uppercase()};
    let parts=[display,string(&item["title"],"").to_owned(),string(&item["codec"],"").to_uppercase()];
    format!("{}. {}",index+1,parts.into_iter().filter(|v|!v.is_empty()).collect::<Vec<_>>().join(" · "))
}

fn path_eq(a:&Value,b:&Value)->bool{
    let (Some(a),Some(b))=(a.as_str(),b.as_str())else{return false;};
    if cfg!(windows){a.replace('\\',"/").to_lowercase()==b.replace('\\',"/").to_lowercase()}else{a==b}
}

pub fn subtitle_file(p:&Path)->bool{
    p.extension().and_then(|s|s.to_str()).is_some_and(|ext|
        ["srt","ass","ssa","vtt"].iter().any(|e|ext.eq_ignore_ascii_case(e)))
}

pub fn focus(ui:&Ui)->&str{
    if ui.running() && ui.status["activeKind"]=="queue"{string(&ui.status["currentId"],"")}
    else{&ui.selected}
}

pub fn source(item:&Value)->String{
    if item["local"]==true{return "Файл".into();}
    let url=string(&item["sourceUrl"],"");
    let Ok(url)=url::Url::parse(url) else{return "Ссылка".into();};
    let host=url.host_str().unwrap_or("").trim_start_matches("www.");
    for (needle,text) in [("youtube","YouTube"),("youtu.be","YouTube"),("vk.","VK Видео"),("vkvideo","VK Видео"),
        ("rutube","Rutube"),("twitch","Twitch"),("animelib","AnimeLib"),("anilib","AnimeLib"),("kodik","Kodik")]{
        if host.contains(needle){return text.into();}
    }
    if host.is_empty(){"Ссылка".into()}else{host.into()}
}

pub fn options(info:&Value,selector:&str)->Vec<(String,Value,bool)>{
    let mut out=Vec::new();
    if selector=="trackAudio"{
        for (i,t) in list(info,"audio").iter().enumerate(){
            let index=t["index"].as_u64().unwrap_or(i as u64);
            out.push((name(t,i),json!({"audioTrack":index}),info["audioTrack"].as_u64().unwrap_or(0)==index));
        }
    }else{
        let selected=&info["subtitle"];
        out.push(("Выключены".into(),json!({"subtitle":null}),selected.is_null()));
        for row in list(info,"external"){
            let name=string(&row["name"],"Файл");
            let title=label(string(&row["lang"],""),true).map_or_else(||name.to_owned(),|l|format!("{l} · {name}"));
            out.push((title,json!({"subtitle":{"kind":"external","path":row["path"]}}),
                     selected["kind"]=="external" && path_eq(&row["path"],&selected["path"])));
        }
        for (i,row) in list(info,"subtitles").iter().enumerate(){
            let extra=if row["bitmap"]==true{" (картинкой)"}else{""};
            out.push((format!("Встроенные · {}{extra}",name(row,i)),
                json!({"subtitle":{"kind":"embedded","index":row["index"]}}),
                selected["kind"]=="embedded" && selected["index"]==row["index"]));
        }
        if selected["kind"]=="external" && !out.iter().any(|item|item.2){
            let path=string(&selected["path"],"");
            out.push((format!("Свой файл · {}",path.rsplit(['\\','/']).next().unwrap_or("")),
                json!({"subtitle":selected}),true));
        }
    }
    out
}

fn selected(info:&Value,selector:&str)->String{
    let choices=options(info,selector);
    choices.iter().find(|row|row.2).or(choices.first()).map(|row|row.0.clone()).unwrap_or_default()
}

pub struct Card<'a>{
    info:&'a Value,
    pub index:usize,
    pub height:f32,
    audio:bool,
    sub:bool,
    note:String,
    found:bool,
}

impl<'a> Card<'a>{
    pub fn from(ui:&'a Ui)->Option<Self>{
        let id=focus(ui);
        let info=&ui.data["tracks"];
        if id.is_empty() || info["id"]!=id{return None;}
        let index=ui.queue().iter().position(|q|q["id"]==id)?;
        let local=ui.queue()[index]["local"]==true;
        let audio=list(info,"audio").len()>1;
        let subtitles=list(info,"subtitles");
        let external=list(info,"external");
        let has_choice=!info["subtitle"].is_null();
        let sub=local || !subtitles.is_empty() || !external.is_empty() || has_choice;
        if !audio && !sub{return None;}
        let found=!external.is_empty() && (!has_choice || info["subtitle"]["kind"]=="external");
        let mut height=23.;
        if audio{height+=42.;}
        if sub{height+=42.;}
        if has_choice{height+=42.;}
        let note=if found{
            height+=26.;
            label(string(&external[0]["lang"],""),true).map_or_else(
                ||"Субтитры найдены".to_owned(), |lang|format!("{lang} субтитры найдены"))
        }else if external.is_empty() && subtitles.is_empty() && !has_choice && local{
            height+=44.;
            "Перетащите .srt, .ass или .vtt на ролик — субтитры привяжутся к нему.".into()
        }else{String::new()};
        Some(Self{info,index,height:height-8.,audio,sub,note,found})
    }

    pub fn paint(&self,f:&mut Frame,r:Rect,enabled:bool){
        if !r.intersect(f.clip).visible(){return;}
        let p=f.palette;
        let old=f.clip;
        f.clip=r.intersect(f.clip);
        let row=r.skip(8.).trim(13.);
        f.fill(row.row(0.,1.),0.,p.edge);
        let mut y=11.;
        let left=(f.measure("Субтитры",12.,400.)+12.).max(60.);
        for (show,id,title) in [(self.audio,"trackAudio","Звук"),(self.sub,"trackSubtitle","Субтитры")]{
            if !show{continue;}
            let col=row.row(y,34.);
            f.text(col.left(left-8.),title,12.,400.,p.muted);
            let area=col.skip(left);
            let name=selected(self.info,id);
            f.hit(id,area,Role::Button,enabled,&name);
            f.field_bg(area,8.,f.hover==id,f.focus==id);
            f.text(area.skip(11.).trim(30.),&name,13.,400.,if enabled{p.text}else{p.muted});
            f.icon(area.end(30.),"chevron",14.,p.muted);
            y+=42.;
        }
        if !self.info["subtitle"].is_null(){
            let col=row.row(y,34.);
            f.text(col.left(left-8.),"Размер",12.,400.,p.muted);
            let area=col.skip(left);
            let active=string(&self.info["subStyle"],"normal");
            f.plate(area,9.,p.bg,1.,p.edge);
            let w=(area.w-12.)/3.;
            for (i,(key,label)) in [("small","Мелкие"),("normal","Обычные"),("large","Крупные")].iter().enumerate(){
                let id=format!("subStyle:{key}");
                let r=area.at(4.+(w+2.)*i as f32,4.,w,26.);
                f.hit(&id,r,Role::Button,enabled,label);
                if *key==active{f.fill(r,6.,p.sel);}
                f.center(r,label,12.,if *key==active{600.}else{500.},if *key==active{p.text}else{p.muted});
            }
            y+=42.;
        }
        if self.found{
            let col=row.row(y,18.);
            f.icon(col.left(14.),"check",14.,p.ok_text);
            f.text(col.skip(22.).trim(80.),&self.note,12.,400.,p.ok_text);
            if self.info["subtitle"].is_null(){
                f.button("enableSidecar",col.end(76.),"","Включить",Button::Plain,enabled,"Включить найденные субтитры");
            }else{
                f.text(col.end(68.),"включены",12.,400.,p.muted);
            }
        }else if !self.note.is_empty(){
            f.paragraph(row.row(y,36.),&self.note,12.,400.,18.,p.muted,false);
        }
        f.clip=old;
    }
}

#[derive(Default)]
pub struct BadgeScan{
    pub seen:std::collections::BTreeSet<String>,
    pub busy:bool,
    pub generation:u64,
}

impl Bridge{
    pub fn scan_subtitles(&mut self,rows:&[usize]){
        if self.subtitle_scan.busy || rows.is_empty(){return;}
        let Some(desktop)=self.desktop.as_ref() else{return};
        let ids:Vec<_>=rows.iter().take(24).filter_map(|&i|self.ui.queue().get(i)?["id"].as_str())
            .map(str::to_owned).collect();
        let body=json!({"ids":ids,"_revision":self.subtitle_scan.generation});
        if desktop.commands.try_send(("GET".into(),"/native/subtitle-badges".into(),body)).is_ok(){
            self.subtitle_scan.busy=true;
            self.subtitle_scan.seen.extend(ids);
        }
    }

    pub fn watch_tracks(&mut self){
        if self.desktop.is_none() || self.ui.tab!=Tab::Queue{return;}
        let id=focus(&self.ui);
        if self.ui.data["trackFocus"]==id || (id.is_empty() && !self.ui.data["trackFocus"].is_string()){return;}
        let id=id.to_owned();
        self.ui.data["trackFocus"]=id.clone().into();
        self.ui.data["tracks"]=Value::Null;
        if id.is_empty() || !self.ui.queue().iter().any(|i|i["id"]==id && i["unavailable"]!=true){return;}
        self.request("GET",&format!("/api/queue/{id}/tracks"),json!({}));
    }

    pub fn update_tracks(&mut self,id:&str,patch:Value){
        if id.is_empty() || self.ui.data["trackSaving"]==true{return;}
        self.ui.data["trackSaving"]=true.into();
        self.request("POST","/native/tracks",json!({"id":id,"changes":patch}));
    }

    pub fn drop_subtitle(&mut self,target:&str,path:&Path){
        let Some(id)=self.ui.queue().iter().find(|q|q["id"]==target)
            .and_then(|q|q["id"].as_str()).or_else(||Some(focus(&self.ui)).filter(|s|!s.is_empty()))
            .map(str::to_owned) else{
                self.ui.notice("Сначала выберите ролик в очереди, потом бросьте субтитры на него",true);
                return;
            };
        if !self.ui.running(){self.ui.selected=id.clone();}
        self.update_tracks(&id,json!({"subtitle":{"kind":"external","path":path}}));
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn language_and_external_paths(){
        let info=json!({"audio":[{"index":0,"lang":"eng","codec":"aac"},{"index":1,"lang":"ru-RU","title":"Стерео"}],
            "audioTrack":1,"external":[{"path":"one.srt","name":"one","lang":"jpn"}],
            "subtitles":[{"index":3,"lang":"rus","bitmap":true}],
            "subtitle":{"kind":"external","path":"two.srt"}});
        assert_eq!(selected(&info,"trackAudio"),"2. Русский · Стерео");
        assert_eq!(subtitle_badge(&info).as_deref(),Some("Есть японские субтитры"));
        assert_eq!(subtitle_badge(&json!({"external":[{}]})).as_deref(),Some("Есть субтитры"));
        assert_eq!(subtitle_badge(&Value::Null),None);
        assert_eq!(selected(&info,"trackSubtitle"),"Свой файл · two.srt");
        let items=options(&info,"trackSubtitle");
        assert_eq!(items[1].0,"Японские · one");
        assert_eq!(items[2].1["subtitle"]["index"],3);
        assert!(items[2].0.contains("картинкой"));
        assert!(subtitle_file(Path::new("one.ASS")));
        assert!(!subtitle_file(Path::new("one.mp4")));
    }

    #[test]
    fn old_track_info_never_follows_the_next_item(){
        let mut ui=Ui::default();
        ui.selected="old".into();
        ui.data["tracks"]=json!({"id":"old","audio":[{},{}],"external":[]});
        ui.on_status(json!({"queue":[{"id":"old","local":true},{"id":"new","local":true}]}));
        assert!(Card::from(&ui).is_some());
        ui.on_status(json!({"queue":[{"id":"old"},{"id":"new"}],"running":true,"activeKind":"queue","currentId":"new"}));
        assert!(Card::from(&ui).is_none());
    }
}
