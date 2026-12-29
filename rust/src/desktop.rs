//! GPUI and the media service communicate in-process. The UI never waits on
//! the network, file probes, a child process, or the user's configuration.
use crate::model::{Preferences, string};
use anyhow::{Context,Result,bail,ensure};
use async_channel::{Receiver,Sender};
use gpui::RenderImage;
use serde_json::{Value,json};
use std::{
    fs,io::{Read,Write},path::{Path,PathBuf},sync::Arc,thread,time::Duration,
};
use tokio::{sync::watch,task::JoinSet,time::sleep};
use tokio_util::sync::CancellationToken;
use vrcast_bridge::{
    library::{default_data_dir,default_tools_dir},
    service::Service,
    update::Updater,
};

pub type Command=(String,String,Value);
pub struct Snapshot {
    pub state:Value,
    pub queue:Arc<Vec<Value>>,
}
pub struct Reply {
    pub path:String,
    pub revision:Option<u64>,
    pub result:Result<Value>,
}
#[derive(Clone,Copy,PartialEq,Default,Debug)]
pub struct View {
    pub visible:bool,
    pub active:bool,
    pub software:bool,
    pub preview:bool,
    pub screen:bool,
    pub sound:bool,
    pub meter:bool,
    pub log:Option<(vrcast_bridge::journal::Filter,bool)>,
}
pub struct Desktop {
    pub tray:crate::tray::Live,
    pub art:watch::Sender<Vec<String>>,
    pub pictures:Receiver<(String,Arc<RenderImage>)>,
    pub commands:Sender<Command>,
    pub preferences:watch::Sender<Preferences>,
    pub view:watch::Sender<View>,
    pub energy:watch::Receiver<u8>,
    pub snapshots:Receiver<Snapshot>,
    pub replies:Receiver<Reply>,
    pub images:Receiver<Option<Arc<RenderImage>>>,
}

pub struct Runtime {
    thread:Option<thread::JoinHandle<()>>,
    stop:CancellationToken,
}
impl Drop for Runtime{
    fn drop(&mut self){
        self.stop.cancel();
        if let Some(thread)=self.thread.take(){let _=thread.join();}
    }
}

struct Worker {
    tray:crate::tray::Live,
    art:watch::Receiver<Vec<String>>,
    pictures:Sender<(String,Arc<RenderImage>)>,
    commands:Receiver<Command>,
    preferences:watch::Receiver<Preferences>,
    view:watch::Receiver<View>,
    energy:watch::Sender<u8>,
    snapshots:Sender<Snapshot>,
    replies:Sender<Reply>,
    images:Sender<Option<Arc<RenderImage>>>,
    stop:CancellationToken,
}
const PREFERENCES:&str="native-ui.json";

pub fn preferences(data:&Path)->Preferences{
    let mut prefs=read(&data.join(PREFERENCES),65536)
        .and_then(|v|serde_json::from_value::<Preferences>(v).map_err(Into::into))
        .unwrap_or_else(|_|{
            let mut defaults=Preferences::default();
            if let Some((bounds,maximized))=vrcast_bridge::library::legacy_window(data){
                defaults.bounds=Some(bounds);
                defaults.maximized=maximized;
            }
            if let Some(appearance)=vrcast_bridge::library::legacy_appearance(data){
                defaults.theme=appearance.theme;
                defaults.font=appearance.font;
                defaults.scale=appearance.scale;
                defaults.lang=appearance.lang;
            }
            defaults
        });
    if let Some([x,y,w,h])=prefs.bounds
        && (![x,y,w,h].iter().all(|v|v.is_finite()) || !(980.0..=32768.).contains(&w) || !(640.0..=16384.).contains(&h)){
        prefs.bounds=None;
    }
    prefs.scale=prefs.scale.clamp(0.75,1.5);
    prefs
}

fn read(path:&Path,limit:u64)->Result<Value>{
    let file=fs::File::open(path)?;
    ensure!(file.metadata()?.is_file(),"Выберите файл.");
    let mut bytes=Vec::new();
    file.take(limit+1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64<=limit,"Слишком большой файл.");
    let raw=bytes.strip_prefix(&[0xef,0xbb,0xbf]).unwrap_or(&bytes);
    serde_json::from_slice(raw).context("Не удалось прочитать файл JSON.")
}
fn write(path:&Path,value:&Value)->Result<()>{
    let parent=path.parent().context("Укажите папку.")?;
    let mut file=tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer_pretty(file.as_file_mut(),value)?;
    file.flush()?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|e|e.error)?;
    #[cfg(unix)]
    if let Ok(dir)=fs::File::open(parent){let _=dir.sync_all();}
    Ok(())
}

pub fn start()->Result<(Runtime,Desktop)>{
    let data=default_data_dir();
    let tools=default_tools_dir(&data);
    let (commands,rx)=async_channel::bounded(32);
    let initial=preferences(&data);
    let (prefs,pr)=watch::channel(initial.clone());
    let (view,vr)=watch::channel(View{visible:true,active:true,..View::default()});
    let (levels,energy)=watch::channel(0);
    // Each of these channels owns at most one undisplayed frame. A slow
    // renderer can skip stale snapshots without dropping command replies.
    let (snap_tx,snapshots)=async_channel::bounded(1);
    let (out,replies)=async_channel::bounded(32);
    let (frame_tx,images)=async_channel::bounded(1);
    let stop=CancellationToken::new();
    let tray=crate::tray::Live::default();
    let (art,visible_art)=watch::channel(vec![]);
    let (art_tx,pictures)=async_channel::bounded(4);
    let worker=Worker{
        tray:tray.clone(),
        art:visible_art,pictures:art_tx,
        commands:rx,preferences:pr,view:vr,energy:levels,snapshots:snap_tx,
        replies:out.clone(),images:frame_tx,stop:stop.clone(),
    };
    let thread=thread::Builder::new().name("vrcast-controller".into()).spawn(move||{
        let result=tokio::runtime::Builder::new_multi_thread().worker_threads(2)
            .thread_name("vrcast-media").enable_all().build()
            .map_err(anyhow::Error::from)
            .and_then(|rt|{
                let result=rt.block_on(worker.run(data,tools,initial));
                rt.shutdown_timeout(Duration::from_secs(3));
                result
            });
        if let Err(error)=result{
            let _=out.try_send(Reply{path:"/native/start".into(),revision:None,result:Err(error)});
        }
    })?;
    Ok((Runtime{thread:Some(thread),stop},Desktop{tray,art,pictures,commands,preferences:prefs,view,energy,snapshots,replies,images}))
}

impl Worker {
    async fn run(self,data:PathBuf,tools:PathBuf,mut saved:Preferences)->Result<()>{
        // A transient data lock or busy port should not leave a dead window.
        // Wait for an explicit retry. The error screen consumes no timer.
        let service=loop{
            let opening=tokio::select!{
                _=self.stop.cancelled()=>return Ok(()),
                result=Service::open(data.clone(),tools.clone())=>result,
            };
            match opening{
                Ok(service)=>break service,
                Err(error)=>{
                    if self.replies.send(Reply{path:"/native/start".into(),revision:None,result:Err(error)}).await.is_err(){return Ok(());}
                    loop{
                        tokio::select!{
                            _=self.stop.cancelled()=>return Ok(()),
                            next=self.commands.recv()=>match next{
                                Ok((_,path,_)) if path=="/native/retry"=>break,
                                Ok(_)=>continue,
                                Err(_)=>return Ok(()),
                            }
                        }
                    }
                }
            }
        };
        self.tray.connect(&service);
        let updater=service.updater();
        let mut tasks=JoinSet::new();
        tasks.spawn(snapshots(service.clone(),updater.clone(),self.view.clone(),self.snapshots));
        tasks.spawn(thumbnails(service.clone(),self.art,self.pictures));
        tasks.spawn(meter(service.clone(),self.view.clone(),self.energy));
        tasks.spawn(images(service.clone(),self.view,self.images.clone()));
        let mut prefs=self.preferences;
        let mut pending_prefs=false;
        let mut saving=Box::pin(sleep(Duration::ZERO));
        let (serial,rx)=async_channel::bounded::<Command>(32);
        let ctrl=service.clone();
        let serial_updates=updater.clone();
        let responses=self.replies.clone();
        let picture=self.images.clone();
        let closing=self.stop.clone();
        let mut writer=tokio::spawn(async move{
            while let Ok(command)=rx.recv().await{
                if closing.is_cancelled() && command.1!="/api/config"{continue;}
                execute(&ctrl,&serial_updates,&responses,&picture,command).await;
            }
        });
        let mut pending=JoinSet::new();
        let mut jobs_active=true;
        loop{
            tokio::select! {
                biased;
                _=self.stop.cancelled()=>break,
                Ok(())=prefs.changed(), if jobs_active=>{
                    pending_prefs=true;
                    saving.as_mut().reset(tokio::time::Instant::now()+Duration::from_millis(450));
                }
                _=&mut saving,if pending_prefs=>{
                    pending_prefs=false;
                    let latest=prefs.borrow_and_update().clone();
                    if save(&data,&latest,&mut saved).await.is_err(){
                        let _=self.replies.try_send(Reply{path:"/native/prefs".into(),revision:None,result:Err(anyhow::anyhow!("Не удалось сохранить параметры окна."))});
                    }
                }
                Some(result)=tasks.join_next()=>{
                    if let Err(error)=result{
                        let _=self.replies.try_send(Reply{path:"/native/worker".into(),revision:None,result:Err(error.into())});
                    }
                }
                Some(_)=pending.join_next()=>{}
                command=self.commands.recv(), if jobs_active=>{
                    let Ok(command)=command else{jobs_active=false;continue};
                    let path=&command.1;
                    if path=="/api/playback" && matches!(command.2["action"].as_str(),Some("jump"|"next"|"previous")){
                        // Reserve in receive order, before spawning. Only the
                        // cancellable input lookup runs outside the writer.
                        // Pause, recovery and Stop stay responsive even if a
                        // remote extractor is waiting for its first response.
                        let choice=service.choose_playback(&command.2);
                        let (ctrl,replies)=(service.clone(),self.replies.clone());
                        pending.spawn(async move{
                            let result=match choice{
                                Ok(lookup)=>lookup.await.map(|()|Value::Null),
                                Err(error)=>Err(error),
                            };
                            let _=replies.send(Reply{path:command.1,revision:None,result}).await;
                            ctrl.changed();
                        });
                        continue;
                    }
                    // Independent, slow operations must never hold up Stop.
                    let free=matches!(path.as_str(),"/api/capture-sources"|"/api/windows"|"/api/capture-preview"
                        |"/api/queue/inspect"|"/api/queue"|"/api/queue/local"|"/api/link/check"|"/api/tunnels/test"
                        |"/api/servers/speedtest"|"/api/servers"|"/api/servers/attach"|"/api/parsers/check"
                        |"/api/update/check"|"/native/export"|"/native/import"|"/api/report"|"/api/stop"
                        |"/native/highlightSource"|"/native/selectRegion"|"/native/subtitle-badges")
                        || path.ends_with("/tracks")
                        || (path.starts_with("/api/servers/") && !path.ends_with("/activate"));
                    if free && (pending.len()<8 || path=="/api/stop"){
                        let (ctrl,replies,picture)=(service.clone(),self.replies.clone(),self.images.clone());
                        let updates=updater.clone();
                        pending.spawn(async move{execute(&ctrl,&updates,&replies,&picture,command).await;});
                    }else if let Err(err)=serial.try_send(command){
                        let (_,path,body)=err.into_inner();
                        let _=self.replies.try_send(Reply{path,revision:body["_revision"].as_u64(),
                            result:Err(anyhow::anyhow!("Предыдущие команды ещё выполняются."))});
                    }
                }
            }
        }
        // The last UI edit may still be queued when the final window closes.
        // Only settings should run after close. Never start a late broadcast.
        self.commands.close();
        self.replies.close();
        pending.shutdown().await;
        tasks.shutdown().await;
        let latest=prefs.borrow().clone();
        let _=save(&data,&latest,&mut saved).await;
        let drain=async {
            while let Ok(command)=self.commands.try_recv(){
                if command.1=="/api/config"{let _=serial.send(command).await;}
            }
            drop(serial);
            let _=(&mut writer).await;
        };
        if tokio::time::timeout(Duration::from_secs(3),drain).await.is_err(){
            writer.abort();
            let _=writer.await;
        }
        updater.shutdown();
        service.shutdown().await;
        Ok(())
    }
}

async fn save(data:&Path,latest:&Preferences,saved:&mut Preferences)->Result<()>{
    if latest==saved{return Ok(());}
    let path=data.join(PREFERENCES);
    let value=serde_json::to_value(latest)?;
    tokio::task::spawn_blocking(move||write(&path,&value)).await??;
    saved.clone_from(latest);
    Ok(())
}

fn clock_interval(view:View,state:&Value)->u64{
    // Transport commands, pointer input, transitions and video frames have
    // their own wake-ups. Only throttle the background clock here.
    if !view.active || state["playback"]["paused"]==true {return 1000;}
    if view.preview {return 250;}
    if view.software || view.screen || state["activeKind"]=="screen" {return 1000;}
    let duration=state["progress"]["duration"].as_f64().unwrap_or_default();
    // Even in a foreground window, advancing the playhead by a fraction
    // of one physical pixel does not warrant a complete repaint.
    let speed=state["playback"]["speed"].as_f64().unwrap_or(1.).clamp(0.25,4.);
    match duration/speed {
        length if length<=0. || length>900.=>1000,
        length if length>240.=>500,
        _=>250,
    }
}

async fn snapshots(service:Service,updater:Updater,mut view:watch::Receiver<View>,out:Sender<Snapshot>){
    let mut updates=service.subscribe();
    let mut releases=updater.subscribe();
    let mut first=true;
    loop{
        let current=*view.borrow_and_update();
        if !current.visible && !first {
            if view.changed().await.is_err(){break;}
            continue;
        }
        first=false;
        let mut state=service.summary();
        state["update"]=updater.status();
        if state["localPreview"].is_object() && state["running"]!=true{
            state["progress"]=state["localPreview"].clone();
            state["playback"]["paused"]=state["localPreview"]["paused"].clone();
        }
        let active=state["running"]==true || state["localPreview"]["paused"]==false && current.active;
        let cadence=clock_interval(current,&state);
        if let Some((filter,english))=current.log{
            state["logs"]=service.log_view(filter,english);
        }
        let snapshot=Snapshot{state,queue:service.library().queue()};
        if out.force_send(snapshot).is_err(){break;}
        tokio::select!{
            msg=updates.recv()=>{
                if matches!(msg,Err(tokio::sync::broadcast::error::RecvError::Closed)){break;}
                sleep(Duration::from_millis(if active{80}else{24})).await;
                while updates.try_recv().is_ok(){}
            }
            _=sleep(Duration::from_millis(cadence)),if active=>{}
            event=releases.recv()=>if matches!(event,Err(tokio::sync::broadcast::error::RecvError::Closed)){break;},
            changed=view.changed()=>if changed.is_err(){break;},
        }
    }
}

fn decode(data:Vec<u8>)->Result<Arc<RenderImage>>{
    Ok(render_image(image::load_from_memory(&data)?.into_rgba8()))
}

pub fn window_icon(data:&str)->Option<Arc<RenderImage>>{
    use base64::{Engine as _,engine::general_purpose::STANDARD};
    let data=data.strip_prefix("data:image/png;base64,")?;
    if data.len()>16384{return None;}
    let bytes=STANDARD.decode(data).ok()?;
    // The local window enumerator emits a fixed 32px RGBA icon.
    let reader=image::ImageReader::with_format(std::io::Cursor::new(&bytes),image::ImageFormat::Png);
    if reader.into_dimensions().ok()? != (32,32){return None;}
    decode(bytes).ok()
}

fn render_image(mut image:image::RgbaImage)->Arc<RenderImage>{
    for pixel in image.pixels_mut(){pixel.0.swap(0,2);}
    Arc::new(RenderImage::new(vec![image::Frame::new(image)]))
}

async fn thumbnails(service:Service,mut wanted:watch::Receiver<Vec<String>>,out:Sender<(String,Arc<RenderImage>)>){
    use std::collections::{BTreeMap,BTreeSet,VecDeque};
    let mut visible=BTreeSet::<String>::new();
    let mut queue=VecDeque::<String>::new();
    let mut loading=JoinSet::new();
    let mut requests=BTreeMap::new();
    loop{
        while loading.len()<2 && let Some(uri)=queue.pop_front(){
            let library=service.library().clone();
            let key=uri.clone();
            let task=loading.spawn(async move{
                let picture=library.load_thumbnail(&uri).await.ok().map(render_image);
                (uri,picture)
            });
            requests.insert(key,task);
        }
        tokio::select!{
            biased;
            event=wanted.changed()=>{
                if event.is_err(){break;}
                let demand=wanted.borrow_and_update();
                requests.retain(|uri,task|{
                    if demand.contains(uri){true}else{task.abort();false}
                });
                queue.retain(|uri|demand.contains(uri));
                visible.retain(|uri|demand.contains(uri));
                for uri in demand.iter(){
                    if visible.insert(uri.clone()){queue.push_back(uri.clone());}
                }
            },
            Some(finished)=loading.join_next_with_id(),if !loading.is_empty()=>{
                if let Ok((id,(uri,image)))=finished
                    && requests.get(&uri).is_some_and(|handle|handle.id()==id){
                    requests.remove(&uri);
                    if let Some(image)=image && visible.contains(&uri)
                        && out.send((uri,image)).await.is_err(){break;}
                }
            }
        }
    }
}

async fn meter(service:Service,mut view:watch::Receiver<View>,levels:watch::Sender<u8>){
    while view.wait_for(|v|v.meter).await.is_ok(){
        let engine=service.engine();
        tokio::select!{
            _=engine.monitor_energy(&levels)=>return,
            _=view.wait_for(|v|!v.meter)=>{levels.send_replace(0);}
        }
    }
}

async fn images(service:Service,mut view:watch::Receiver<View>,out:Sender<Option<Arc<RenderImage>>>){
    use vrcast_bridge::engine::PreviewUpdate;
    let mut events=service.subscribe();
    let mut presented=false;
    let mut polling=false;
    let mut capture=false;
    let mut options=None;
    loop{
        let current=*view.borrow_and_update();
        let enabled=current.preview && current.visible && current.active;
        let preferences=(enabled,enabled && current.sound,enabled && current.screen);
        if options!=Some(preferences){
            options=Some(preferences);
            service.engine().preview_options(preferences.0,preferences.1);
            service.engine().capture_options(preferences.2);
            let status=service.engine().status();
            (polling,capture)=frame_modes(&status);
        }
        let frame=if enabled{service.engine().poll_preview()}else{PreviewUpdate::Clear};
        match frame{
            PreviewUpdate::Frame(w,h,bytes)=>{
                // Move the decoded BGRA buffer directly to GPUI. The producer
                // keeps only the newest frame while rendering is behind.
                if let Some(image)=image::RgbaImage::from_raw(w,h,bytes){
                    let image=Arc::new(RenderImage::new(vec![image::Frame::new(image)]));
                    if out.force_send(Some(image)).is_err(){break;}
                    presented=true;
                }
            }
            PreviewUpdate::Clear if presented=>{
                presented=false;
                if out.force_send(None).is_err(){break;}
            }
            PreviewUpdate::Clear|PreviewUpdate::Unchanged=>{}
        }
        tokio::select!{
            _=sleep(Duration::from_millis(if capture{66}else{32})),if (polling||capture) && enabled=>{},
            v=view.changed()=>{if v.is_err(){break;}},
            event=events.recv()=>{
                if matches!(event,Err(tokio::sync::broadcast::error::RecvError::Closed)){break;}
                (polling,capture)=frame_modes(&service.engine().status());
            },
        }
    }
}

fn frame_modes(status:&Value)->(bool,bool){
    let live=status["running"]==true;
    let local=&status["localPreview"];
    (live && status["playback"]["paused"]!=true
        || !live && local["paused"]==false && local["hasVideo"]!=false,
     !live && status["capturePreview"]==true)
}

async fn execute(service:&Service,updater:&Updater,tx:&Sender<Reply>,images:&Sender<Option<Arc<RenderImage>>>,command:Command){
    let (method,path,mut body)=command;
    let revision=body.as_object_mut().and_then(|b|b.remove("_revision")).and_then(|v|v.as_u64());
    if let Some(fields)=body.as_object_mut(){fields.remove("applyLive");}
    let result=if path=="/api/update/apply"{
        match service.begin_update().await{
            Ok(guard)=>{
                let result=updater.request(&method,&path,body["version"].as_str()).await;
                if result.as_ref().is_ok_and(|v|v["restart"]==true){guard.handoff();}
                result
            }
            Err(error)=>Err(error),
        }
    }else if path.starts_with("/api/update/"){updater.request(&method,&path,None).await}else{
        run_command(service,images,&method,&path,body).await
    };
    let _=tx.send(Reply{path,revision,result}).await;
    service.changed();
}

fn picked(body:&Value)->Result<PathBuf>{
    let path=PathBuf::from(body["path"].as_str().context("Выберите файл.")?);
    ensure!(path.is_absolute(),"Выберите файл с полным путём.");
    Ok(path)
}

async fn run_command(service:&Service,images:&Sender<Option<Arc<RenderImage>>>,method:&str,path:&str,body:Value)->Result<Value>{
    match path{
        "/native/collections"=>service.library().request("GET","/api/collections",Value::Null).await,
        "/native/retry-components"=>{service.retry_components()?;Ok(Value::Null)}
        "/native/recover-video" if method=="POST"=>{
            let revision=body["revision"].as_u64().context("Источник уже изменился.")?;
            service.engine().recover_video(revision).await?;
            Ok(Value::Null)
        }
        "/native/selectRegion"=>{
            let Some(patch)=vrcast_bridge::region::select_region().await? else{return Ok(Value::Null);};
            service.desktop_command("POST","/api/config",patch.clone()).await?;
            Ok(patch)
        }
        "/native/highlightSource"=>{
            let sources=service.engine().sources().await?;
            let config=if body["config"].is_object(){body["config"].clone()}else{service.library().config()};
            vrcast_bridge::region::highlight_source(&config,&sources).await?;
            Ok(Value::Null)
        }
        "/native/import"=>{
            let path=picked(&body)?;
            let raw=tokio::task::spawn_blocking(move||read(&path,32*1024*1024)).await??;
            let items=if raw.is_array(){raw}else{raw["items"].clone()};
            service.desktop_command("POST","/api/queue/import",json!({
                "items":items,"asCollection":body["asCollection"]==true,"name":body["name"]
            })).await
        }
        "/native/export"=>{
            let mut path=picked(&body)?;
            if path.extension().is_none(){path.set_extension("json");}
            ensure!(path.extension().is_some_and(|s|s.eq_ignore_ascii_case("json")),"Сохраните список в файл JSON.");
            service.library().export_queue(&path).await?;
            Ok(json!({"ok":true}))
        }
        "/api/logs/open"=>{
            let data=service.data_dir().to_owned();
            let logs=tokio::task::spawn_blocking(move||vrcast_bridge::journal::directory(&data)).await??;
            open_folder(&logs)?;
            Ok(Value::Null)
        }
        "/api/report"=>{
            let text=service.save_report(crate::language::english(string(&body["lang"],"auto"))).await?;
            if body["open"]==true {open_folder(&service.data_dir().join("logs"))?;}
            Ok(json!({"ok":true,"text":text}))
        }
        "/native/select-local"=>{
            let id=string(&body["id"],"");
            let entry=service.library().queue();
            let item=entry.iter().find(|row|row["id"]==id).context("Ролик удалён из очереди.")?;
            ensure!(item["local"]==true && item["unavailable"]!=true,"Файл недоступен.");
            let media=service.library().resolve(id).await?;
            service.engine().local_open(id.to_string(),media).await?;
            Ok(Value::Null)
        }
        "/native/control-local"=>{
            service.engine().local_control(string(&body["action"],""),body["position"].as_f64().unwrap_or_default()).await?;
            Ok(Value::Null)
        }
        "/native/subtitle-badges"=>{
            let ids=body["ids"].as_array().context("Нет списка файлов.")?;
            Ok(service.library().subtitle_badges(ids).await)
        }
        "/native/tracks"=>{
            let id=body["id"].as_str().filter(|s|!s.is_empty() && !s.contains(['/', '?', '#'])).context("Выберите ролик.")?;
            service.desktop_command("POST",&format!("/api/queue/{id}/tracks"),body["changes"].clone()).await
        }
        "/api/capture-preview"=>{
            let bytes=service.capture_preview().await?;
            let frame=tokio::task::spawn_blocking(move||decode(bytes)).await??;
            let _=images.force_send(Some(frame));
            Ok(json!({"ok":true}))
        }
        _=>service.desktop_command(method,path,body).await,
    }
}

fn open_folder(path:&Path)->Result<()>{
    if std::env::var_os("VRCAST_NO_OPEN").is_some(){return Ok(());}
    if !path.is_dir(){bail!("Папка не найдена.");}
    let mut cmd=tokio::process::Command::new(if cfg!(windows){"explorer.exe"}else{"xdg-open"});
    #[cfg(windows)] cmd.creation_flags(0x08000000);
    cmd.arg(path).spawn()?;
    Ok(())
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn progress_clock_tracks_duration_and_visibility_without_throttling_video(){
        let mut view=View{active:true,visible:true,..Default::default()};
        let media=|duration:f64,speed:f64|json!({"progress":{"duration":duration},"playback":{"speed":speed}});
        assert_eq!(clock_interval(view,&media(75.,1.)),250);
        assert_eq!(clock_interval(view,&media(1200.,1.)),1000);
        assert_eq!(clock_interval(view,&media(1200.,2.)),500);
        view.software=true;
        assert_eq!(clock_interval(view,&media(75.,1.)),1000);
        view.preview=true;
        assert_eq!(clock_interval(view,&media(75.,1.)),250);
        view.active=false;
        assert_eq!(clock_interval(view,&media(75.,1.)),1000);
    }
    #[test]
    fn bounded_json_reads_bom_and_rejects_trailing_or_excess_data()->Result<()>{
        let dir=tempfile::tempdir()?;
        let path=dir.path().join("тест списка.json");
        fs::write(&path,b"\xef\xbb\xbf[1]")?;
        assert_eq!(read(&path,6)?,json!([1]));
        assert!(read(&path,5).is_err());
        fs::write(&path,b"[]extra")?;
        assert!(read(&path,40).is_err());
        assert!(picked(&json!({"path":"../config.json"})).is_err());
        Ok(())
    }
    #[tokio::test]
    async fn preference_changes_round_trip_without_unrelated_files()->Result<()>{
        let dir=tempfile::tempdir()?;
        let mut prefs=preferences(dir.path());
        let mut saved=prefs.clone();
        save(dir.path(),&prefs,&mut saved).await?;
        assert_eq!(dir.path().read_dir()?.count(),0);
        prefs.preview=true;
        prefs.scale=1.2;
        prefs.lang="ru".into();
        prefs.bounds=Some([-1920.,62.,1280.,760.]);
        save(dir.path(),&prefs,&mut saved).await?;
        assert_eq!(preferences(dir.path()),prefs);
        Ok(())
    }
}
