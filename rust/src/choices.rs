//! Device and route choices used by both the closed field and the open list.
use crate::model::{Ui,decimal,string};
use serde_json::{Value,json};

fn rows(value:&Value)->&[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn cache_default()->&'static str{
    if cfg!(windows){"Диск с Windows"}else{"Папка данных программы"}
}

fn drive(value:&str)->Option<char>{
    let b=value.trim_end_matches(['\\','/']).as_bytes();
    (b.len()==2 && b[1]==b':' && b[0].is_ascii_alphabetic()).then(||b[0].to_ascii_uppercase() as char)
}
fn drive_label(ui:&Ui,letter:char)->String{
    if crate::language::english(&ui.prefs.lang){format!("Drive {letter}:")}else{format!("{letter}: диск")}
}

pub fn cache_options(ui:&Ui)->Vec<Value>{
    let mut options=vec![json!({"label":cache_default(),"patch":{"cacheRoot":""}})];
    for row in rows(&ui.status["cache"]["drives"]){
        // The disk scan returns drive names such as D:, not option records.
        // D: on its own is drive-relative, while the setting needs a root.
        let Some(letter)=row.as_str().and_then(drive)else{continue};
        options.push(json!({"label":drive_label(ui,letter),"patch":{"cacheRoot":format!("{letter}:\\")}}));
    }
    let selected=string(&ui.config()["cacheRoot"],"");
    if !selected.is_empty() && !options.iter().any(|o|o["patch"]["cacheRoot"]==selected){
        // Show a configured custom location even when its disk is offline.
        options.push(json!({"label":cache_label(ui),"patch":{"cacheRoot":selected}}));
    }
    options
}

pub fn cache_label(ui:&Ui)->String{
    let selected=string(&ui.config()["cacheRoot"],"");
    if selected.is_empty(){return cache_default().into();}
    if let Some(letter)=drive(selected){return drive_label(ui,letter);}
    short_path(selected)
}

fn short_path(path:&str)->String{
    let parts=path.split(['\\','/']).filter(|p|!p.is_empty()).collect::<Vec<_>>();
    let private=parts.iter().position(|dir|dir.eq_ignore_ascii_case("users") || *dir=="home");
    if parts.len()<=3 && private.is_none(){return path.to_owned();}
    let sep=if path.contains('\\'){"\\"}else{"/"};
    let root=if path.starts_with('/') { "" } else {parts[0]};
    let start=private.map_or(0,|i|i+2).max(parts.len().saturating_sub(2));
    if start>=parts.len(){return format!("{root}{sep}…");}
    format!("{root}{sep}…{sep}{}",parts[start..].join(sep))
}

pub fn cache_info(ui:&Ui)->String{
    let cache=&ui.status["cache"];
    let used=cache["sizeMb"].as_u64().unwrap_or(0);
    if used==0{return String::new();}
    let english=crate::language::english(&ui.prefs.lang);
    let limit=ui.config()["cacheLimitGb"].as_u64().unwrap_or(0);
    let unit=if english{"GB"}else{"ГБ"};
    let cap=if limit>0{format!("{limit} {unit}")}else if english{"auto".into()}else{"авто".into()};
    let mut text=if english{format!("Used {used} MB of {cap}")}else{format!("Занято {used} МБ из {cap}")};
    let path=string(&cache["path"],"");
    if path.is_empty(){return text;}
    text.push(' ');
    text.push_str(&short_path(path));
    let disk=&ui.status["disk"];
    if let (Some(free),Some(total))=(disk["freeMb"].as_f64(),disk["totalMb"].as_f64()) && total>0.{
        let (free,total)=(free/1024.,total/1024.);
        text.push_str(&if english{format!(" · {free:.1} of {total:.0} GB free")}
            else{format!(" · свободно {free:.1} из {total:.0} ГБ")});
    }
    text
}

fn silent(name:&str)->bool{
    let name=name.to_ascii_lowercase();
    ["steam streaming","cable input","voicemeeter","vb-audio"].iter().any(|key|name.contains(key))
}

fn eligible(row:&Value)->bool{
    row["isDefault"]!=true && row["id"].as_str().is_some_and(|id|!id.is_empty())
}

pub fn mute_target(ui:&Ui)->Option<&Value>{
    let outputs=rows(&ui.sources["audioOutputs"]);
    outputs.iter().find(|row|eligible(row) && row["id"]==ui.config()["muteDevice"])
        .or_else(||outputs.iter().find(|row|eligible(row) && silent(string(&row["name"],""))))
}

pub fn mute_options(ui:&Ui)->Vec<Value>{
    let outputs=rows(&ui.sources["audioOutputs"]);
    let suggested=outputs.iter().find(|row|eligible(row) && silent(string(&row["name"],"")));
    let default=suggested.map_or_else(||"Авто — подходящего выхода нет".to_owned(),
        |row|format!("Авто — рекомендуется: {}",string(&row["name"],"")));
    let mut list=vec![json!({"label":default,"patch":{"muteDevice":""}})];
    for row in outputs.iter().filter(|row|eligible(row)){
        let name=string(&row["name"],"Выход");
        let suffix=if silent(name){"беззвучный"}else{"его может быть слышно"};
        list.push(json!({"label":format!("{name} — {suffix}"),"patch":{"muteDevice":row["id"]}}));
    }
    list
}

pub fn adapter_options(ui:&Ui)->Vec<Value>{
    let net=&ui.status["network"];
    let mut list=vec![
        json!({"label":"Авто","patch":{"routeAuto":true,"remoteBindAddress":"","remoteBindName":""}}),
        json!({"label":"Как в системе","patch":{"routeAuto":false,"remoteBindAddress":"","remoteBindName":""}}),
    ];
    // The optional RTT target can be unavailable while this same adapter
    // is already serving verified media. Keep that working choice usable.
    let available=|a:&Value|a["vpn"]!=true && (a["online"]==true || net["chosen"]==a["address"]
            || (net["bound"]==a["address"] && ui.status["delivery"]["friendsCanSee"]==true))
        && a["address"].as_str().is_some_and(|s|!s.is_empty());
    let mut cards:Vec<_>=rows(&net["adapters"]).iter().collect();
    cards.sort_by_key(|card|!available(card));
    for card in cards {
        let name=string(&card["name"],"Адаптер");
        let address=string(&card["address"],"");
        let suffix=if card["vpn"]==true{" · VPN"}else if !available(card){" · без интернета"}else{""};
        list.push(json!({"label":format!("{name} · {address}{suffix}"),"disabled":!available(card),
            "patch":{"routeAuto":false,"remoteBindAddress":address,"remoteBindName":name}}));
    }
    let name=string(&ui.config()["remoteBindName"],"");
    if !name.is_empty() && ui.config()["routeAuto"]==false && string(&net["chosen"],"").is_empty(){
        list.push(json!({"label":format!("{name} · сейчас не подключена"),"disabled":true,"missing":true}));
    }
    list
}

pub fn adapter_field(ui:&Ui)->(String,String){
    let net=&ui.status["network"];
    let name=string(&ui.config()["remoteBindName"],"");
    let chosen=string(&net["chosen"],"");
    let bound=rows(&net["adapters"]).iter().find(|a|a["address"]==net["bound"] && a["address"].is_string());
    let label=if ui.config()["routeAuto"]==true{"Авто".into()}
        else if !chosen.is_empty(){
            let row=rows(&net["adapters"]).iter().find(|a|a["address"]==chosen);
            format!("{} · {chosen}",row.map_or(name,|a|string(&a["name"],name)))
        }else if !name.is_empty(){format!("{name} · сейчас не подключена")}
        else{"Как в системе".into()};
    let note=if ui.config()["routeAuto"]==true{
        bound.map_or_else(||"Авто · при сбое попробует напрямую, мимо VPN".into(),
            |a|format!("Авто · через {}",string(&a["name"],"")))
    }else if !name.is_empty() && chosen.is_empty(){"Карта отключена · как в системе".into()}
    else if !chosen.is_empty(){"Свой сервер и туннели через выбранную карту".into()}
    else{"Только системный маршрут, включая VPN".into()};
    (label,note)
}

pub const PROVIDERS:[&str;4]=["auto","cloudflare","serveo","pinggy"];

fn rate(kbps:f64)->String{
    format!("{} Мбит/с",decimal((kbps/100.).round()/10.))
}

pub fn provider_label(tunnel:&Value,key:&str)->String{
    let name=match key{
        "cloudflare"=>"Cloudflare","serveo"=>"Serveo — 10 минут","pinggy"=>"Pinggy — ссылка на час",
        _=>return "Авто — самый быстрый".into(),
    };
    let test=&tunnel["test"];
    let measured=&test["results"][key];
    let detail=if let Some(row)=rows(&tunnel["options"]).iter().find(|v|v["key"]==key){
        match row["state"].as_str(){
            Some("ready")=>{
                let mut status=if row["active"]==true{"сейчас"}else{"работает"}.to_owned();
                if row["outside"]==true{status.push_str(" (снаружи)");}
                else if let Some(kbps)=row["kbps"].as_f64().filter(|n|*n>0.){
                    status.push_str(&format!(" ~{}",rate(kbps)));
                }
                status
            },
            Some("failed")=>"не работает".into(),
            _=>"поднимается…".into()
        }
    }else if test["running"]==true && measured.is_null(){"проверяю…".into()}
    else if !string(&measured["error"],"").is_empty(){"не отвечает".into()}
    else if let Some(kbps)=tunnel["speeds"][key].as_f64().filter(|n|*n>0.){format!("~{}",rate(kbps))}
    else{return name.into();};
    format!("{name} · {detail}")
}

pub fn speed_note(performance:&Value)->String{
    let test=&performance["remoteSpeedTest"];
    if test["running"]==true{"Гоню тестовое видео, секунд десять…".into()}
    else if let Some(error)=test["error"].as_str().filter(|s|!s.is_empty()){error.into()}
    else if let Some(kbps)=performance["remoteCapacityKbps"].as_f64().filter(|n|*n>0.){
        format!("~{} — битрейт «Авто» подстроится под это",rate(kbps))
    }else{"Ещё не мерили".into()}
}

pub fn tunnel_problem(status:&Value)->Option<&str>{
    let net=&status["network"];
    let vpn=net["vpn"].as_str().filter(|name|!name.is_empty())?;
    if !string(&net["chosen"],"").is_empty() || !string(&net["bound"],"").is_empty()
        || net["route"]=="direct" {return None;}
    rows(&status["tunnel"]["options"]).iter().any(|row|row["key"]=="cloudflare" && row["state"]=="failed")
        .then_some(vpn)
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn storage_choices_keep_absolute_drives_and_private_paths_short(){
        let mut ui=Ui::default();
        ui.prefs.lang="ru".into();
        ui.on_status(json!({"cache":{"drives":["C:","D:",null,"invalid"]},"config":{"cacheRoot":""}}));
        let choices=cache_options(&ui);
        assert_eq!(choices.len(),3);
        assert_eq!(choices[0]["label"],cache_label(&ui));
        assert_eq!(choices[2]["patch"]["cacheRoot"],"D:\\");
        assert_eq!(cache_info(&ui),"");
        ui.on_status(json!({"config":{"cacheRoot":"D:\\","cacheLimitGb":4},
            "cache":{"sizeMb":300,"path":"D:\\Users\\Private\\AppData\\Bridge\\media-cache","drives":["D:"]},
            "disk":{"freeMb":1536,"totalMb":16384}}));
        assert_eq!(cache_label(&ui),"D: диск");
        assert_eq!(cache_info(&ui),"Занято 300 МБ из 4 ГБ D:\\…\\Bridge\\media-cache · свободно 1.5 из 16 ГБ");
        assert_eq!(short_path("/home/private/Bridge/media-cache"),"/…/Bridge/media-cache");
        assert_eq!(short_path("C:\\Users\\Private\\media-cache"),"C:\\…\\media-cache");
        ui.status["config"]["cacheRoot"]=json!("E:\\");
        assert_eq!(cache_options(&ui).last().unwrap()["patch"]["cacheRoot"],"E:\\");
    }
    #[test]
    fn default_headphones_never_receive_a_muted_app(){
        let mut ui=Ui::default();
        ui.on_status(json!({"config":{"muteDevice":"headphones"}}));
        ui.sources=json!({"audioOutputs":[
            {"id":"headphones","name":"VB-Audio headphones","isDefault":true},
            {"id":"speaker","name":"Speakers"}
        ]});
        assert!(mute_target(&ui).is_none());
        assert_eq!(mute_options(&ui).len(),2);
        ui.sources["audioOutputs"].as_array_mut().unwrap().push(json!({"id":"spare","name":"CABLE Input"}));
        assert_eq!(mute_target(&ui).unwrap()["id"],"spare");
        ui.choose(json!({"muteDevice":"speaker"}));
        assert_eq!(mute_target(&ui).unwrap()["id"],"speaker");
    }

    #[test]
    fn require_real_failure_and_expose_measured_values(){
        let mut ui=Ui::default();
        ui.on_status(json!({"config":{"routeAuto":true},"network":{"vpn":"test","chosen":"","bound":"127.0.0.1",
            "adapters":[{"name":"tun","vpn":true,"online":true,"address":"127.0.0.3"},
                {"name":"wired","online":true,"address":"127.0.0.1"},{"name":"unplugged","online":false,"address":"127.0.0.2"}]},
            "tunnel":{"options":[{"key":"cloudflare","state":"ready","active":true,"kbps":3380}]}}));
        let list=adapter_options(&ui);
        assert!(list[2]["disabled"]==false && list[3]["disabled"]==true && list[4]["disabled"]==true);
        assert_eq!(adapter_field(&ui).1,"Авто · через wired");
        assert!(tunnel_problem(&ui.status).is_none());
        assert_eq!(provider_label(&ui.status["tunnel"],"cloudflare"),"Cloudflare · сейчас ~3,4 Мбит/с");
        ui.status["tunnel"]["options"][0]["state"]="failed".into();
        assert!(tunnel_problem(&ui.status).is_none());
        ui.status["network"]["adapters"][1]["online"]=false.into();
        ui.status["delivery"]=json!({"friendsCanSee":true});
        assert_eq!(adapter_options(&ui)[2]["disabled"],false);
        ui.status["network"]["bound"]="".into();
        ui.status["network"]["route"]="direct".into();
        assert!(tunnel_problem(&ui.status).is_none());
        ui.status["network"]["route"]="vpn".into();
        assert_eq!(tunnel_problem(&ui.status),Some("test"));
        ui.status["network"]["chosen"]="127.0.0.1".into();
        assert!(tunnel_problem(&ui.status).is_none());
        assert!(speed_note(&json!({"remoteCapacityKbps":6456})).contains("6,5"));
    }
}
