//! Device and route choices used by both the closed field and the open list.
use crate::model::{Ui,decimal,string};
use serde_json::{Value,json};

fn rows(value:&Value)->&[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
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
    let available=|a:&Value|a["vpn"]!=true && (a["online"]==true || net["chosen"]==a["address"])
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
        "cloudflare"=>"Cloudflare","serveo"=>"Serveo","pinggy"=>"Pinggy — ссылка на час",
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
    if !string(&net["chosen"],"").is_empty(){return None;}
    rows(&status["tunnel"]["options"]).iter().any(|row|row["key"]=="cloudflare" && row["state"]=="failed")
        .then_some(vpn)
}

#[cfg(test)]
mod tests{
    use super::*;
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
        assert_eq!(tunnel_problem(&ui.status),Some("test"));
        ui.status["network"]["chosen"]="127.0.0.1".into();
        assert!(tunnel_problem(&ui.status).is_none());
        assert!(speed_note(&json!({"remoteCapacityKbps":6456})).contains("6,5"));
    }
}
