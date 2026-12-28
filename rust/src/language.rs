//! Same translation data and fallback ordering as the published desktop.
use serde::Deserialize;
use std::{borrow::Cow,collections::HashMap,sync::LazyLock};
include!(concat!(env!("OUT_DIR"),"/translations.rs"));

#[derive(Deserialize)]
struct Dictionary{
    exact:HashMap<String,String>,
    patterns:Vec<(String,String)>,
}

struct Messages{
    exact:HashMap<String,String>,
    templates:Vec<(Vec<String>,String)>,
}

static EN:LazyLock<Messages>=LazyLock::new(||{
    let source=include_str!(concat!(env!("OUT_DIR"),"/english.json"));
    let Dictionary{mut exact,patterns}=serde_json::from_str(source).expect("translation table");
    exact.extend(ADDITIONS.iter().map(|(k,v)|(k.to_string(),v.to_string())));
    exact.extend([
        ("Папка данных программы","Application data folder"),
        ("Перезапустить видео","Restart video"),
        ("Временно 30 к/с. Нажмите 60, чтобы повторить.","Temporarily at 30 fps. Select 60 to try again."),
        ("Процессор загружен — временно 30 к/с","High CPU load — temporarily at 30 fps"),
        ("Процессор не успевает. Временно снижаю частоту до 30 к/с.","The CPU is falling behind. Temporarily reducing the frame rate to 30 fps."),
        ("Список обновлений изменился. Проверьте версию ещё раз.","The update changed. Check the version again."),
        ("Нет доступа к ролику. Предыдущий ролик остался в эфире","Access denied. The previous video is still playing"),
        ("Нет доступа к ролику. Проверьте ссылку","Access denied. Check the video link"),
        ("Сервер не ответил. Предыдущий ролик остался в эфире","The server timed out. The previous video is still playing"),
        ("Сервер ролика не ответил. Проверьте соединение","The video server timed out. Check your connection"),
        ("Сервис ограничил число запросов. Попробуйте позже","Too many requests. Try again later"),
        ("Ролик не открылся. Предыдущий ролик остался в эфире","Could not open the video. The previous video is still playing"),
        ("Ролик не открылся. Проверьте ссылку или файл","Could not open the video. Check the link or file"),
        ("Ролик перестал воспроизводиться. Выберите его заново","Playback stopped. Select the video again"),
        ("Меняю качество без смены ссылки.","Changing quality on the same link."),
        ("Восстанавливаю захват окна без остановки звука.","Restoring window capture while keeping audio playing."),
        ("Канал до сервера перегружен — снизьте битрейт","The server connection is congested. Lower the bitrate."),
        ("Канал до сервера перегружен — снижаю битрейт","Lowering the bitrate to relieve server congestion."),
        ("Перезапустить","Restart"),
        ("Перезапустить видео без смены ссылки и очереди","Restart video and keep the link and queue"),
        ("В очереди нет доступных роликов.","There are no playable videos in this queue."),
        ("Истекло время поиска доступного ролика.","Timed out looking for a playable video."),
        ("Очередь уже изменилась.","The queue has changed."),
        ("Копия ролика неполная. Воспроизведение продолжится из сети.","The cached copy is incomplete. Playback will use the online source."),
        ("Восстанавливаю видео без смены ссылки","Recovering video on the same link"),
        ("Восстанавливаю видео без смены ссылки.","Recovering video on the same link."),
        ("Звук идёт, но нет новых кадров видео.","Audio is playing, but no new video frames have arrived."),
        ("Запрошен перезапуск видео без смены ссылки.","Requested video recovery on the same link."),
        ("Видео уже запускается.","Video is already starting."),
        ("Источник уже изменился.","The source has already changed."),
        ("Ролик уже заканчивается.","This video is about to end."),
    ].into_iter().map(|(k,v)|(k.to_owned(),v.to_owned())));
    let templates=patterns.into_iter().map(|(ru,en)|(ru.split("{}").map(str::to_owned).collect(),en)).collect();
    Messages{exact,templates}
});

fn russian_locale(locale:&str)->bool{
    let base=locale.split(['-','_','.']).next().unwrap_or("");
    ["ru","uk","be","kk"].iter().any(|key|base.eq_ignore_ascii_case(key))
}

pub fn english(value:&str)->bool{
    static AUTO:LazyLock<bool>=LazyLock::new(||!russian_locale(&sys_locale::get_locale().unwrap_or_else(||"ru".into())));
    match value{"en"=>true,"ru"=>false,_=>*AUTO}
}

fn lookup<'a>(text:&'a str,level:usize)->Cow<'a,str>{
    if text.is_ascii() || !text.chars().any(|c|matches!(c,'А'..='я'|'Ё'|'ё')){return Cow::Borrowed(text);}
    let trimmed=text.trim();
    if trimmed.len()!=text.len(){
        let core=lookup(trimmed,level);
        return if core==trimmed{Cow::Borrowed(text)}else{Cow::Owned(text.replacen(trimmed,&core,1))};
    }
    if let Some(value)=EN.exact.get(trimmed){return Cow::Borrowed(value);}
    if level>2{return Cow::Borrowed(text);}
    let part=|s|lookup(s,level+1);
    if text.contains('\n'){
        return Cow::Owned(text.split('\n').map(part).collect::<Vec<_>>().join("\n"));
    }
    if let Some(base)=text.strip_suffix(['·','—',':']){
        return Cow::Owned(format!("{}{}",part(base),&text[base.len()..]));
    }
    for (parts,pattern) in &EN.templates{
        if parts.len()<2{continue;}
        let Some(middle)=text.strip_prefix(parts[0].as_str())
            .and_then(|s|s.strip_suffix(parts.last().unwrap().as_str()))else{continue;};
        let mut rest=middle;
        let mut slots=Vec::with_capacity(parts.len()-1);
        for fixed in &parts[1..parts.len()-1]{
            let Some((value,tail))=rest.split_once(fixed.as_str())else{break;};
            slots.push(value);
            rest=tail;
        }
        if slots.len()+2!=parts.len(){continue;}
        slots.push(rest);
        let mut output=String::new();
        let mut holes=slots.into_iter();
        for (i,piece) in pattern.split("{}").enumerate(){
            if i!=0{output.push_str(&part(holes.next().unwrap_or("")));}
            output.push_str(piece);
        }
        return Cow::Owned(output);
    }
    if text.contains(" · "){
        return Cow::Owned(text.split(" · ").map(part).collect::<Vec<_>>().join(" · "));
    }
    if let Some((n,label))=text.split_once(' ') && n.bytes().any(|b|b.is_ascii_digit())
        && n.chars().all(|c|c.is_ascii_digit()||matches!(c,','|'.'|'≥'|'≈'|'~'))
        && let Some(unit)=EN.exact.get(label){
        return Cow::Owned(format!("{n} {unit}"));
    }
    Cow::Borrowed(text)
}

pub fn translate(text:&str,enabled:bool)->Cow<'_,str>{
    if enabled{lookup(text,0)}else{Cow::Borrowed(text)}
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn original_labels_templates_and_locale_selection(){
        for lang in ["ru","RU-ru","uk_UA","be-BY","kk-KZ"]{assert!(russian_locale(lang));}
        assert!(!russian_locale("en-US"));
        assert!(!russian_locale("russian"));
        assert!(english("en"));
        assert!(!english("ru"));
        assert_eq!(translate("Доступ с телефона",true),"Phone access");
        assert_eq!(translate(" Доступ с телефона ",true)," Phone access ");
        assert_eq!(translate("14 МБ",true),"14 MB");
        assert_eq!(translate("14 МБ",false),"14 МБ");
        assert_eq!(translate("Имя файла 13579.mkv",true),"Имя файла 13579.mkv");
        assert_eq!(translate("720p · 30 к/с",true),"720p · 30 fps");
        assert!(EN.exact.len()>200 && EN.templates.len()>10);
    }
}
