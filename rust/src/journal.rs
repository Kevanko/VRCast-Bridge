//! Bounded diagnostics for the desktop. Only fixed messages, counters and
//! values chosen from the application vocabulary enter the support report.
//! Neither a media URL nor a command line is a valid event payload.
use anyhow::{Result,ensure,Context};
use serde_json::{json,Value};
use std::{
    collections::VecDeque, fs, io::{self,Write}, path::{Path,PathBuf},
    sync::Mutex, time::{Duration,Instant},
};
use tokio::sync::{mpsc,oneshot};
include!(concat!(env!("OUT_DIR"),"/diagnostics.rs"));

#[derive(Debug,Default,Clone,Copy,PartialEq,Eq)]
pub enum Filter{
    #[default] Important, All, Debug,
}

impl Filter{
    pub fn from_name(name:&str)->Self{match name{
        "debug"=>Self::Debug,"all"=>Self::All,_=>Self::Important
    }}
    pub fn name(self)->&'static str{match self{
        Self::Important=>"important",Self::All=>"all",Self::Debug=>"debug"
    }}
}

#[derive(Clone,Copy)]
struct Event{
    level:&'static str,
    component:&'static str,
    name:&'static str,
    text:&'static str,
    code:&'static str,
}
impl Event{
    fn accepted(self,filter:Filter)->bool{
        match filter{
            Filter::Debug=>true,
            Filter::All=>self.level!="debug",
            Filter::Important=>matches!(self.level,"warn"|"error") || matches!(self.name,
                "SESSION_START"|"AIR_START"|"AIR_STOP"|"SRC_PLAY"|"DLV_STATE"|"TUN_READY"|
                "TUN_URL_CHANGED"|"CFG_CHANGE"|"REPORT_BUILT"|"UPD_READY"|"ENC_READY"),
        }
    }
}

#[derive(Clone)]
struct Entry{
    stamp:String,
    first:Instant,
    count:u32,
    event:Event,
}
impl Entry{
    fn line(&self)->String{
        let e=self.event;
        let mut line=format!("{} {:5} {:9} {} — {}",self.stamp,e.level,e.component,e.name,e.text);
        if !e.code.is_empty(){line.push_str(&format!(" [{}]",e.code));}
        if self.count>1{line.push_str(&format!(" (×{} за {} с)",self.count,self.first.elapsed().as_secs().max(1)));}
        line
    }
}

pub struct Journal{
    history:Mutex<VecDeque<Entry>>,
    output:mpsc::Sender<Message>,
}

enum Message{Entry(Entry),Flush(oneshot::Sender<()>)}

fn local(metadata:&fs::Metadata)->bool{
    if metadata.is_symlink(){return false;}
    #[cfg(windows)] {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes()&0x400!=0 {return false;}
    }
    true
}

pub fn directory(data:&Path)->Result<PathBuf>{
    let logs=data.join("logs");
    match fs::create_dir(&logs){
        Err(e) if e.kind()!=io::ErrorKind::AlreadyExists=>return Err(e.into()),_=>{}
    }
    let meta=logs.symlink_metadata()?;
    ensure!(meta.is_dir() && local(&meta),"Папка журналов недоступна.");
    Ok(logs)
}

fn check_target(path:&Path)->Result<Option<u64>>{
    match path.symlink_metadata(){
        Ok(meta)=>{
            ensure!(meta.is_file() && local(&meta),"Файл журнала недоступен.");
            #[cfg(unix)]{
                use std::os::unix::fs::MetadataExt;
                ensure!(meta.nlink()==1,"Файл журнала уже используется.");
            }
            Ok(Some(meta.len()))
        }
        Err(e) if e.kind()==io::ErrorKind::NotFound=>Ok(None),
        Err(e)=>Err(e.into()),
    }
}

fn append(logs:&Path,name:&str,limit:u64,bytes:&[u8])->Result<()>{
    if bytes.is_empty(){return Ok(());}
    let path=logs.join(name);
    if check_target(&path)?.is_some_and(|len|len.saturating_add(bytes.len() as u64)>limit){
        for i in (0..3).rev(){
            let src=if i==0{path.clone()}else{logs.join(format!("{name}.{i}"))};
            let dest=logs.join(format!("{name}.{}",i+1));
            if check_target(&src)?.is_some(){
                check_target(&dest)?;
                fs::rename(src,dest)?;
            }
        }
    }
    let mut options=fs::OpenOptions::new();
    options.append(true).create(true);
    #[cfg(unix)]{
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file=options.open(&path)?;
    // Windows std metadata does not expose a link count on stable Rust.
    #[cfg(windows)]{
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION,GetFileInformationByHandle};
        let mut info=BY_HANDLE_FILE_INFORMATION::default();
        ensure!(unsafe{GetFileInformationByHandle(file.as_raw_handle(),&mut info)}!=0 && info.nNumberOfLinks==1,
            "Файл журнала уже используется.");
    }
    file.write_all(bytes)?;
    Ok(())
}

async fn writer(data:PathBuf,mut rx:mpsc::Receiver<Message>){
    let mut batch=Vec::with_capacity(32);
    while rx.recv_many(&mut batch,32).await>0{
        let mut main=Vec::new();
        let mut debug=Vec::new();
        let mut acks=Vec::new();
        for message in batch.drain(..){
            match message{
                Message::Flush(tx)=>acks.push(tx),
                Message::Entry(entry)=>{
                    let line=entry.line();
                    if entry.event.level!="debug"{let _=writeln!(main,"{line}");}
                    let _=writeln!(debug,"{line}");
                }
            }
        }
        if !debug.is_empty(){
            let root=data.clone();
            let _=tokio::task::spawn_blocking(move||{
                if let Ok(folder)=directory(&root){
                    let _=append(&folder,"vrcast.log",2<<20,&main);
                    let _=append(&folder,"vrcast-debug.log",4<<20,&debug);
                }
            }).await;
        }
        for ack in acks{let _=ack.send(());}
    }
}

impl Journal{
    pub(crate) fn new(data:PathBuf)->Self{
        let (output,rx)=mpsc::channel(128);
        tokio::spawn(writer(data,rx));
        Self{history:Mutex::new(VecDeque::with_capacity(600)),output}
    }

    fn emit(&self,event:Event){
        let now=Instant::now();
        let mut history=self.history.lock().unwrap();
        if let Some(last)=history.back_mut()
            && last.event.name==event.name && last.event.text==event.text && last.event.code==event.code
            && now.duration_since(last.first)<Duration::from_secs(120){
            last.count=last.count.saturating_add(1);
            // Bound file writes even during a repeating capture failure.
            if last.count.is_power_of_two(){let _=self.output.try_send(Message::Entry(last.clone()));}
            return;
        }
        if history.len()==600{history.pop_front();}
        let entry=Entry{stamp:chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f").to_string(),first:now,count:1,event};
        let _=self.output.try_send(Message::Entry(entry.clone()));
        history.push_back(entry);
    }

    pub(crate) fn info(&self,component:&'static str,name:&'static str,text:&'static str){
        self.emit(Event{level:"info",component,name,text,code:""});
    }
    pub(crate) fn debug(&self,component:&'static str,name:&'static str,text:&'static str){
        self.emit(Event{level:"debug",component,name,text,code:""});
    }
    pub(crate) fn warn(&self,component:&'static str,name:&'static str,text:&'static str,code:&'static str){
        self.emit(Event{level:"warn",component,name,text,code});
    }
    pub(crate) async fn flush(&self){
        let (tx,rx)=oneshot::channel();
        if self.output.send(Message::Flush(tx)).await.is_ok(){let _=rx.await;}
    }
    fn recent(&self,filter:Filter,limit:usize)->Vec<Entry>{
        let history=self.history.lock().unwrap();
        let mut entries:Vec<_>=history.iter().rev().filter(|e|e.event.accepted(filter))
            .take(limit.clamp(20,1000)).cloned().collect();
        entries.reverse();
        entries
    }
    pub(crate) fn snapshot(&self,filter:Filter,english:bool,limit:usize)->Value{
        let entries=self.recent(filter,limit);
        let mut problems=json!({});
        let entries=entries.iter().map(|entry|{
            let e=entry.event;
            if !e.code.is_empty() && problems.get(e.code).is_none()
                && let Some(help)=lookup(e.code,english){
                problems[e.code]=json!({"title":help[0],"cause":help[1],"fix":help[2]});
            }
            json!({"time":&entry.stamp[11..19],"level":e.level,"component":e.component,"event":e.name,
                "message":e.text,"code":e.code,"count":entry.count})
        }).collect::<Vec<_>>();
        json!({"level":filter.name(),"entries":entries,"problems":problems})
    }
}

fn lookup(code:&str,english:bool)->Option<[&'static str;3]>{
    CATALOG.iter().find(|row|row.0==code).map(|row|row.1.map(|pair|pair[english as usize]))
}

impl Journal{
    pub(crate) fn report(&self,state:&Value,queue:usize,english:bool)->String{
        use std::fmt::Write as _;
        let mut out=String::new();
        let tag=|ru:&'static str,en:&'static str|if english{en}else{ru};
        let _=writeln!(out,"VRCast Bridge {} • {} {} • {}",env!("CARGO_PKG_VERSION"),std::env::consts::OS,std::env::consts::ARCH,
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"));
        let _=writeln!(out,"\n== {}",tag("Сейчас","Current state"));
        let allowed=|v:&Value,options:&[&'static str]|options.iter().copied().find(|s|v==*s).unwrap_or("-");
        let perf=&state["performance"];
        let active=if state["running"]==true{&perf["outputProfile"]}else{&perf["desiredProfile"]};
        let mode=allowed(&state["delivery"]["mode"],&["remote","local","tunnel"]);
        let source=allowed(&state["activeKind"],&["screen","queue"]);
        let enc=allowed(&state["config"]["encoderMode"],&["auto","gpu","cpu"]);
        let quality=allowed(&active["quality"],&["480p","720p","1080p"]);
        let _=writeln!(out,"{} {} • {} {} • {} {} • {} {}",
            tag("Показ","Playing"),source, tag("Канал","Delivery"),mode, tag("Готов","Ready"),state["linkReady"]==true,tag("В очереди","Queue"),queue);
        let _=writeln!(out,"{} {} • {} • {} fps • {} kbps • HW {}",
            tag("Кодирование","Encoding"),enc,quality,active["fps"].as_u64().unwrap_or_default(),
            active["bitrateKbps"].as_u64().unwrap_or_default(),perf["hardware"]==true);
        let _=writeln!(out,"{} {} kbps • {} {} kbps",
            tag("Выбрано","Requested"),state["config"]["videoBitrate"].as_u64().unwrap_or_default(),
            tag("Бюджет канала","Channel budget"),perf["remoteBudgetKbps"].as_u64().unwrap_or_default());
        for key in ["liveLatencySec","maxLiveLatencySec","remoteBacklogSec","realtimeRatio"]{
            if let Some(value)=perf[key].as_f64(){let _=writeln!(out,"{key} {value:.3}");}
        }
        let _=writeln!(out,"\n== {}",tag("Компоненты","Components"));
        for tool in ["ffmpeg","ffprobe","ytdlp","mediamtx","cloudflared"]{
            let _=writeln!(out,"{tool} {}",state["tools"][tool]==true);
        }
        let entries=self.recent(Filter::All,300);
        let _=writeln!(out,"\n== {}",tag("Что случилось","Problems"));
        let mut shown=Vec::new();
        for entry in entries.iter().rev(){
            let code=entry.event.code;
            if shown.len()>=12{break;}
            if !code.is_empty() && !shown.contains(&code) && let Some(help)=lookup(code,english){
                shown.push(code);
                let _=writeln!(out,"{code} {}\n  {}\n  {}",help[0],help[1],help[2]);
            }
        }
        if shown.is_empty(){let _=writeln!(out,"{}",tag("Известных проблем в журнале нет.","No known problems in the log."));}
        let _=writeln!(out,"\n== {}",tag("Последние важные события","Recent events"));
        for entry in entries.iter().skip(entries.len().saturating_sub(80)){
            let _=writeln!(out,"{}",entry.line());
        }
        out
    }

    pub(crate) async fn save_report(&self,data:&Path,text:String)->Result<String>{
        let data=data.to_owned();
        let text=tokio::task::spawn_blocking(move||->Result<_>{
            let logs=directory(&data)?;
            let target=logs.join("vrcast-report.txt");
            check_target(&target)?;
            let mut file=tempfile::NamedTempFile::new_in(&logs)?;
            file.write_all(text.as_bytes())?;
            file.flush()?;
            file.as_file().sync_all()?;
            file.persist(target).map_err(|e|e.error)?;
            Ok(text)
        }).await?.context("Не удалось сохранить отчёт в папке журналов.")?;
        self.info("сервер","REPORT_BUILT","Отчёт для помощи собран");
        Ok(text)
    }
}

/// Turn changes in volatile service status into infrequent, fixed events.
/// Never log server responses, file paths or FFmpeg stderr.
#[derive(Default)]
pub(crate) struct Observer{
    quality:Vec<(i64,String)>,
    route:Option<(String,String,bool)>,
    tool_missing:Option<bool>,
    low_space:bool,
}

impl Observer{
    pub(crate) fn engine(&mut self,log:&Journal,state:&Value){
        let Some(events)=state["performance"]["events"].as_array() else{return};
        if events.is_empty(){self.quality.clear();return;}
        let latest=events.iter().rev().take(12).rev().filter_map(|row|
            Some((row["at"].as_i64()?,row["kind"].as_str()?.to_owned()))).collect::<Vec<_>>();
        for item in &latest{
            if self.quality.contains(item){continue;}
            match item.1.as_str(){
                "encoder"=>log.warn("кодировщик","ENC_FALLBACK","Продолжаю на процессоре","VRC-GPU-001"),
                "drift"|"degrade"=>log.warn("эфир","ENC_LAG","Не хватает времени на обработку кадров","VRC-PWR-001"),
                "restart"=>log.warn("эфир","ENC_RESTART","Восстанавливаю поток","VRC-FFM-011"),
                "remote-congestion"=>log.warn("канал","UPLINK_SLOW","Канал до сервера перегружен","VRC-SRV-003"),
                "remote-recovery"=>log.info("канал","UPLINK_READY","Канал стабилен. Возвращаю битрейт."),
                "pause"=>log.warn("эфир","PAUSE_FAILED","Не удалось подготовить паузу",""),
                "standby"=>log.warn("эфир","STANDBY_FAILED","Заставка недоступна",""),
                _=>log.debug("эфир","ENC_STATE","Изменились параметры потока"),
            }
        }
        self.quality=latest;
    }

    pub(crate) fn delivery(&mut self,log:&Journal,state:&Value){
        let d=&state["delivery"];
        let Some(mode)=d["mode"].as_str() else{return};
        let phase=d["phase"].as_str().unwrap_or_default();
        let key=(mode.to_owned(),phase.to_owned(),d["friendsCanSee"]==true);
        if self.route.as_ref()==Some(&key){return;}
        self.route=Some(key);
        match (mode,phase){
            ("tunnel","failed")=>log.warn("канал","TUN_FAILED","Туннель пока недоступен","VRC-TUN-004"),
            ("remote","failed")=>log.warn("канал","DLV_FAILED","Сервер пока недоступен",
                if state["rtsp"]["remote"]["channelRejected"]==true{"VRC-SRV-002"}else{""}),
            ("tunnel","ready")=>log.info("канал","TUN_READY","Туннель готов"),
            ("remote","ready")=>log.info("канал","DLV_STATE","Канал до сервера готов"),
            ("local","ready")=>log.info("канал","DLV_STATE","Локальный канал готов"),
            _=>log.debug("канал","DLV_CHECK","Проверяю доступность канала"),
        }
    }

    pub(crate) fn library(&mut self,log:&Journal,state:&Value){
        let missing=state["tools"]["ffmpeg"]==false;
        if missing && self.tool_missing!=Some(true){
            log.warn("программа","ENC_MISSING","Кодировщик пока не найден","VRC-FFM-001");
        }else if !missing && self.tool_missing==Some(true){
            log.info("программа","ENC_READY","Кодировщик готов");
        }
        self.tool_missing=Some(missing);
        let low=state["disk"]["low"]==true;
        if low && !self.low_space{log.warn("кэш","DISK_LOW","Мало места на диске","VRC-DSK-001");}
        self.low_space=low;
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn published_catalog_contains_both_languages_and_no_matchers(){
        assert!(CATALOG.len()>=60);
        let mut keys=std::collections::BTreeSet::new();
        for (code,info) in CATALOG{
            assert!(keys.insert(code));
            assert!(code.starts_with("VRC-") && code.len()==11);
            for pair in info{assert!(pair.iter().all(|text| !text.is_empty() && !text.contains('\n')),"{code}");}
        }
        assert_eq!(lookup("VRC-FFM-001",true).unwrap()[0],"ffmpeg is missing or will not start");
        assert_eq!(lookup("VRC-SRC-006",false).unwrap()[0],"Файл очереди не найден на диске");
        assert!(lookup("VRC-UNK-000",false).is_none());
    }
    #[tokio::test]
    async fn filters_deduplicate_and_do_not_mix_in_untrusted_fields()->Result<()>{
        let dir=tempfile::tempdir()?;
        let journal=Journal::new(dir.path().into());
        journal.info("программа","SESSION_START","Программа запущена");
        journal.info("видео","STATUS","Источник выбран");
        journal.debug("программа","LISTEN","Служба управления готова");
        let mut observer=Observer::default();
        let private="never-export-this";
        let state=json!({"tools":{"ffmpeg":true,"other":private},"disk":{"low":true},"activeKind":private,
            "delivery":{"mode":private,"phase":"ready"},"config":{"outputMode":private,"encoderMode":private},
            "performance":{"events":[{"kind":"encoder","detail":private,"at":1}],"desiredProfile":{"quality":private}}});
        for _ in 0..3{
            observer.engine(&journal,&state);
            observer.library(&journal,&state);
        }
        for (level,n) in [(Filter::Debug,5),(Filter::All,4),(Filter::Important,3)]{
            let view=journal.snapshot(level,true,100);
            assert_eq!(view["entries"].as_array().unwrap().len(),n);
            assert!(view["problems"]["VRC-GPU-001"]["fix"].is_string());
            assert!(!view.to_string().contains(private));
        }
        let text=journal.report(&state,2,true);
        assert!(text.contains("VRC-GPU-001") && text.contains("VRC-DSK-001"));
        assert!(!text.contains(private));
        let stored=journal.save_report(dir.path(),text).await?;
        journal.flush().await;
        let folder=dir.path().join("logs");
        assert_eq!(fs::read_to_string(folder.join("vrcast-report.txt"))?,stored);
        let main=fs::read_to_string(folder.join("vrcast.log"))?;
        assert!(main.contains("REPORT_BUILT") && !main.contains("LISTEN") && !main.contains(private));
        assert!(fs::read_to_string(folder.join("vrcast-debug.log"))?.contains("LISTEN"));
        Ok(())
    }
    #[test]
    fn append_does_not_follow_aliases_and_rotates_native_logs()->Result<()>{
        let dir=tempfile::tempdir()?;
        let path=dir.path().join("vrcast.log");
        let user=dir.path().join("untouched.txt");
        fs::write(&user,b"untouched")?;
        fs::hard_link(&user,&path)?;
        assert!(append(dir.path(),"vrcast.log",200,b"new message").is_err());
        assert_eq!(fs::read_to_string(&user)?,"untouched");
        fs::remove_file(path)?;
        for part in ["one","two","end"]{append(dir.path(),"vrcast.log",4,part.as_bytes())?;}
        for (file,value) in [("vrcast.log","end"),("vrcast.log.1","two"),("vrcast.log.2","one")]{
            assert_eq!(fs::read_to_string(dir.path().join(file))?,value);
        }
        Ok(())
    }
}
