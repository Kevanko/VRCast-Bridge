//! Single in-process controller for GPUI, the authenticated remote and tests.
//! No application commands are mounted on the public stream origin.
use crate::{
    delivery::Delivery,
    engine::{Engine,Event},
    journal::{Filter,Journal,Observer},
    library::{self,Library},
    model::string,
};
use anyhow::{Context,Result,bail,ensure};
use axum::{Router,body::Body,extract::Request,http::{Method,header},middleware::{self,Next},response::Response};
use serde_json::{Value,json};
use std::{
    net::{Ipv4Addr,SocketAddr},path::{Path,PathBuf},
    sync::{Arc,Mutex as StdMutex,atomic::{AtomicBool,AtomicU64,AtomicU16,Ordering}},time::Duration,
};
use tokio::{net::TcpListener,sync::{Mutex,broadcast},task::JoinHandle};
use tokio_util::sync::CancellationToken;

const IDLE_ROUTE_SETTINGS:[&str;7]=[
    "port","outputMode","activeServerId","tunnelProvider","deliveryAuto","directAccess","whiteIp",
];

#[derive(Clone)]
pub struct Service(Arc<Inner>);

struct Inner{
    library:Library,
    engine:Engine,
    delivery:Delivery,
    data:PathBuf,
    tools:PathBuf,
    port:AtomicU16,
    public_port:u16,
    events:broadcast::Sender<()>,
    shutdown:CancellationToken,
    settings:Mutex<Settings>,
    transport:Mutex<()>,
    updating:AtomicBool,
    generation:AtomicU64,
    selection:StdMutex<CancellationToken>,
    prefetch:StdMutex<Option<CancellationToken>>,
    playlist:StdMutex<Option<Playlist>>,
    logs:Arc<Journal>,
    downloading:StdMutex<Value>,
    local_server:Mutex<Option<Listener>>,
    phone:crate::phone::Phone,
    configuration:Mutex<()>,
}

struct Playlist{
    generation:u64,
    current:String,
    prepared:Option<String>,
    // Kept only until the first decoded candidate is confirmed. Never
    // change the persisted list or prevent a later explicit retry.
    failed:Arc<std::collections::HashSet<String>>,
}

struct Selection{
    generation:u64,
    cancelled:CancellationToken,
}

impl Playlist{
    fn new(generation:u64,current:String)->Self{
        Self{generation,current,prepared:None,failed:Arc::default()}
    }

    fn matches(&self,generation:u64,current:&str)->bool{
        self.generation==generation && self.current==current
    }
}

/// Reserving installation and starting a stream share a single decision
/// point. A failed or cancelled download must release the reservation.
pub struct InstallGuard(Option<Service>);
impl InstallGuard{
    pub fn handoff(mut self){self.0.take();}
}
impl Drop for InstallGuard{
    fn drop(&mut self){
        if let Some(app)=self.0.take(){
            app.0.updating.store(false,Ordering::Release);
            app.changed();
        }
    }
}

struct Settings{
    saved:Value,
    engine:Value,
    measurement_error:Option<std::time::Instant>,
}

struct Listener{
    addr:SocketAddr,
    cancel:CancellationToken,
    handle:JoinHandle<()>,
}

impl Listener{
    fn start(tcp:TcpListener,router:Router,shutdown:&CancellationToken)->Result<Self>{
        let addr=tcp.local_addr()?;
        let cancel=shutdown.child_token();
        let stop=cancel.clone();
        let handle=tokio::spawn(async move{
            let _=axum::serve(tcp,router.into_make_service_with_connect_info::<SocketAddr>())
                .with_graceful_shutdown(stop.cancelled_owned()).await;
        });
        Ok(Self{addr,cancel,handle})
    }
    async fn stop(mut self){
        self.cancel.cancel();
        if tokio::time::timeout(Duration::from_secs(2),&mut self.handle).await.is_err(){
            self.handle.abort();
            // Aborting only schedules cancellation. Wait until the old
            // accept loop has actually dropped its socket before rebinding.
            let _=self.handle.await;
        }
    }
}

async fn bind_replacement(address: SocketAddr) -> std::io::Result<TcpListener> {
    // A listener can still be releasing this address during a port change.
    // Retry only that specific error. Never choose a different port or
    // relax the requested interface if the address stays occupied.
    for delay in [10,30,80] {
        match TcpListener::bind(address).await {
            Err(error) if error.kind()==std::io::ErrorKind::AddrInUse => {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            result=>return result,
        }
    }
    TcpListener::bind(address).await
}

fn merge(dest:&mut Value,other:Value){
    if let Value::Object(map)=other{
        if !dest.is_object(){*dest=json!({});}
        dest.as_object_mut().unwrap().extend(map);
    }
}

fn reselect_high_fps(patch:&Value)->bool{
    // Both desktop FPS and preset buttons send these paired values.
    // A settings echo, volume edit or route refresh is not a request
    // to lift an active overload limit.
    patch["fps"]==60 && patch["mediaFps"]==60 && patch.as_object().is_some_and(|fields|
        fields.keys().all(|key|matches!(key.as_str(),"quality"|"mediaQuality"|"videoBitrate"|"fps"|"mediaFps")))
}

fn effective(config:&Value,overrides:Value,port:u16)->Value{
    let mut out=config.clone();
    merge(&mut out,overrides);
    // Only the push URL may contain a private publish key, and it is for
    // the in-process RTSP component exclusively.
    if let Some(fields)=out.as_object_mut(){
        for name in ["servers","pairedPhones","deviceId","accessPin","tunnelSpeeds"]{fields.remove(name);}
    }
    out["port"]=port.into();
    out
}

fn next_id(queue:&[Value],current:&str,mode:&str,direction:i8,automatic:bool)->Option<String>{
    let Some(i)=queue.iter().position(|row|row["id"]==current) else {
        // A collection change leaves the active media playing. The next
        // choice belongs to the new collection, including in repeat mode.
        let entry=if !automatic && direction<0 && mode=="all"{queue.last()?}else{queue.first()?};
        return entry["id"].as_str().map(str::to_owned);
    };
    if automatic && mode=="one"{return Some(current.into());}
    let n=queue.len() as isize;
    let at=i as isize + direction as isize;
    let at=if mode=="all"{at.rem_euclid(n)}else if automatic && !(0..n).contains(&at){return None;}else{at.clamp(0,n-1)};
    queue[at as usize]["id"].as_str().map(str::to_owned)
}

fn port_of(c:&Value)->u16{
    c["port"].as_u64().and_then(|v|v.try_into().ok()).filter(|v| (1024..=65400).contains(v)).unwrap_or(4717)
}

fn selected_port(config:&Value)->u16{
    std::env::var("VRCAST_PORT").ok().and_then(|v|v.parse::<u16>().ok())
        .filter(|v|(1024..=65400).contains(v)).unwrap_or_else(||port_of(config))
}

fn offline()->bool{std::env::var("VRCAST_OFFLINE").as_deref()==Ok("1")}

fn lan_enabled(c:&Value)->bool{
    !offline() && c["lanAccess"]==true
}

fn bind_address(port:u16,lan:bool)->SocketAddr{
    (if lan{Ipv4Addr::UNSPECIFIED}else{Ipv4Addr::LOCALHOST},port).into()
}

impl Service{
    pub async fn open(data:PathBuf,tools:PathBuf)->Result<Self>{
        let (library,(port,listener))={
            let (d,t)=(data.clone(),tools.clone());
            tokio::task::spawn_blocking(move||Library::open_after_config(d,t,|saved|{
                let port=selected_port(saved);
                let socket=std::net::TcpListener::bind(bind_address(port,lan_enabled(saved)))
                    .with_context(||format!("Порт {port} занят. Закройте второй экземпляр программы или выберите другой порт."))?;
                socket.set_nonblocking(true)?;
                Ok((port,socket))
            })).await??
        };
        let local=TcpListener::from_std(listener)?;
        let mut saved=library.config();
        saved["port"]=port.into();
        let public=TcpListener::bind((Ipv4Addr::LOCALHOST,0)).await?;
        let public_port=public.local_addr()?.port();
        let start_delivery=Delivery::prepare(data.clone(),tools.clone(),public_port,saved.clone())?;
        // Both listeners are bound, the profile is locked and migrated and
        // the HTTP clients are ready. Keep these reservations through commit.
        // A rejected trial is forcibly stopped, so no worker that can launch
        // SSH, FFmpeg or a queue probe may run until the installer accepts it.
        local.local_addr()?;
        crate::update::await_trial_selection().await?;
        library.start_maintenance();
        let delivery=start_delivery();
        let settings=effective(&saved,delivery.engine_overrides(),port);
        let engine=Engine::with_library(data.clone(),tools.clone(),settings.clone(),Some(library.clone()))?;
        let phone=crate::phone::Phone::new(library.clone(),port);
        let logs=Arc::new(Journal::new(data.clone()));
        let app=Self(Arc::new(Inner{
            library,engine,delivery,data,tools:tools.clone(),port:AtomicU16::new(port),public_port,
            events:broadcast::channel(16).0,shutdown:CancellationToken::new(),
            settings:Mutex::new(Settings{saved,engine:settings,measurement_error:None}),
            transport:Mutex::new(()),updating:AtomicBool::new(false),generation:AtomicU64::new(0),
            selection:StdMutex::new(CancellationToken::new()),
            prefetch:StdMutex::new(None),playlist:StdMutex::new(None),logs,
            downloading:StdMutex::new(json!({})),local_server:Mutex::new(None),
            phone,configuration:Mutex::new(()),
        }));
        let _public=Listener::start(public,app.public_routes(),&app.0.shutdown)?;
        // Dropping a Tokio join handle detaches the public task. Its own
        // cancellation token is a child of this service's lifetime.
        *app.0.local_server.lock().await=Some(Listener::start(local,app.local_routes(lan_enabled(&app.library().config())),&app.0.shutdown)?);
        app.connect();
        app.0.logs.info("программа","SESSION_START","Программа запущена");
        app.0.logs.debug("сервер","LISTEN","Служба управления готова");
        if !offline() && std::env::var("VRCAST_NO_TOOL_DOWNLOAD").as_deref()!=Ok("1"){
            let state=app.0.library.status_summary();
            if ["ffmpeg","ffprobe","mediamtx","ytdlp","cloudflared"].iter().any(|k|state["tools"][*k]!=true){
                app.prepare();
            }
        }
        Ok(app)
    }

    pub fn engine(&self)->&Engine{&self.0.engine}
    fn may_start(&self)->Result<()>{
        ensure!(!self.0.updating.load(Ordering::Acquire),"Дождитесь окончания обновления.");
        ensure!(!self.0.shutdown.is_cancelled(),"Программа закрывается.");
        Ok(())
    }
    fn require_link_ready(&self)->Result<()>{
        ensure!(self.0.delivery.status()["linkReady"]==true,"Ссылка ещё готовится. Дождитесь готовности канала.");
        Ok(())
    }
    pub async fn begin_update(&self)->Result<InstallGuard>{
        let _lock=self.0.transport.lock().await;
        self.may_start()?;
        ensure!(self.engine().status()["running"]!=true,"Сначала остановите показ.");
        self.0.updating.store(true,Ordering::Release);
        self.interrupt();
        self.changed();
        Ok(InstallGuard(Some(self.clone())))
    }
    pub fn library(&self)->&Library{&self.0.library}
    pub fn data_dir(&self)->&Path{&self.0.data}
    pub fn updater(&self)->crate::update::Updater{
        crate::update::Updater::with_journal(self.0.data.clone(),Some(self.0.logs.clone()))
    }
    pub fn port(&self)->u16{self.0.port.load(Ordering::Acquire)}
    pub fn origin_port(&self)->u16{self.0.public_port}
    pub fn subscribe(&self)->broadcast::Receiver<()>{self.0.events.subscribe()}
    pub fn changed(&self){let _=self.0.events.send(());}
    pub async fn capture_preview(&self)->Result<Vec<u8>>{self.engine().capture_preview().await}
    pub fn log_view(&self,filter:Filter,english:bool)->Value{
        self.0.logs.snapshot(filter,english,300)
    }

    pub async fn save_report(&self,english:bool)->Result<String>{
        let text=self.0.logs.report(&self.summary(),self.library().queue().len(),english);
        let result=self.0.logs.save_report(self.data_dir(),text).await?;
        self.changed();
        Ok(result)
    }

    fn local_routes(&self,lan:bool)->Router{
        let viewer=self.engine().routes();
        if lan{self.0.phone.protect(viewer.merge(self.0.phone.routes(self.clone())))}
        else{viewer.merge(crate::phone::viewer_routes())}
    }
    fn public_routes(&self)->Router{
        let delivery=self.0.delivery.clone();
        let viewer=self.engine().routes().merge(delivery.routes());
        let viewer=viewer.merge(crate::phone::viewer_routes());
        viewer.layer(middleware::from_fn(move|request:Request<Body>,next:Next|{
            let delivery=delivery.clone();
            async move{
                let segment=if request.method()==Method::GET &&
                    request.headers().get(header::USER_AGENT).and_then(|h|h.to_str().ok())!=Some("LibVLC/3.0 VRCast"){
                    request.uri().path().strip_prefix("/stream/segment-")
                        .and_then(|s|s.strip_suffix(".ts")).and_then(|s|s.parse::<u64>().ok())
                }else{None};
                let response:Response=next.run(request).await;
                if response.status().is_success() && let Some(n)=segment{delivery.on_segment(n);}
                response
            }
        }))
    }

    fn prepare(&self){
        if offline() || std::env::var_os("VRCAST_NO_TOOL_DOWNLOAD").is_some(){return;}
        {
            let mut active=self.0.downloading.lock().unwrap();
            if active["tools"]["state"]=="work"{return;}
            *active=json!({"tools":{"state":"work","percent":0,"label":"Компоненты"}});
        }
        self.changed();
        let v=self.clone();
        tokio::spawn(async move{
            let progress=v.clone();
            tokio::select!{
                _=v.0.shutdown.cancelled()=>return,
                result=library::prepare_tools_with_progress(&v.0.tools,move|info|{
                    if progress.0.shutdown.is_cancelled(){return;}
                    *progress.0.downloading.lock().unwrap()=json!({"tools":info});
                    progress.changed();
                })=>{
                    let report=if result.is_err(){
                        v.0.logs.warn("программа","TOOLS_MISSING","Не удалось установить часть компонентов","");
                        json!({"tools":{"state":"error","label":"Проверьте доступ к источнику загрузки"}})
                    }else{json!({})};
                    *v.0.downloading.lock().unwrap()=report;
                    v.library().refresh_tools();
                    let _=v.sync(true).await;
                    v.changed();
                }
            }
        });
    }

    pub fn retry_components(&self)->Result<()>{
        ensure!(!offline() && std::env::var_os("VRCAST_NO_TOOL_DOWNLOAD").is_none(),"Загрузка компонентов отключена.");
        ensure!(self.0.downloading.lock().unwrap()["tools"]["state"]=="error","Обновите состояние компонентов.");
        self.prepare();
        Ok(())
    }

    fn connect(&self){
        let mut engine=self.engine().subscribe();
        let mut delivery=self.0.delivery.subscribe();
        let mut library=self.library().subscribe();
        let app=self.clone();
        tokio::spawn(async move{
            let mut revision=app.library().playlist_revision();
            let mut observer=Observer::default();
            observer.library(&app.0.logs,&app.library().status_summary());
            observer.delivery(&app.0.logs,&app.0.delivery.status());
            app.0.delivery.on_engine_status(app.engine().status());
            loop{
                tokio::select!{
                    biased;
                    _=app.0.shutdown.cancelled()=>break,
                    msg=engine.recv()=>{
                        let state=app.engine().status();
                        observer.engine(&app.0.logs,&state);
                        app.0.delivery.on_engine_status(state.clone());
                        let active=state["currentId"].as_str().filter(|s|!s.is_empty());
                        app.library().set_broadcast_active(state["running"]==true);
                        app.library().set_playing(active.map(str::to_owned));
                        match msg{
                            Ok(Event::Advanced(id))=>{
                                let _lock=app.0.transport.lock().await;
                                if app.engine().status()["currentId"]==id{
                                    let generation=app.0.generation.load(Ordering::Acquire);
                                    let mut playlist=app.0.playlist.lock().unwrap();
                                    if let Some(intent)=playlist.as_mut().filter(|intent|intent.generation==generation
                                        && intent.prepared.as_deref()==Some(id.as_str())){
                                        *intent=Playlist::new(generation,id.clone());
                                        drop(playlist);
                                        app.0.logs.info("источник","SRC_PLAY","Следующий ролик в эфире");
                                        app.schedule_next(&id);
                                    }
                                }
                            }
                            Ok(Event::Ended(id))=>{
                                if active.is_none(){app.resolve_successor(&id,true,None);}
                            }
                            Ok(Event::Failed(id, _))=>{
                                app.0.logs.warn("источник","SRC_ERROR","Ошибка источника эфира","");
                                app.recover_failed_successor(id).await;
                            }
                            Err(broadcast::error::RecvError::Closed)=>break,
                            _=>{}
                        }
                    }
                    msg=delivery.recv()=>{
                        if matches!(msg,Err(broadcast::error::RecvError::Closed)){break;}
                        observer.delivery(&app.0.logs,&app.0.delivery.status());
                        if app.sync(false).await.is_err(){app.0.logs.warn("канал","DLV_FAILED","Не удалось применить настройки канала","");}
                    }
                    msg=library.recv()=>{
                        if matches!(msg,Err(broadcast::error::RecvError::Closed)){break;}
                        let updated=app.library().playlist_revision();
                        observer.library(&app.0.logs,&app.library().status_summary());
                        if revision!=updated{
                            revision=updated;
                            let state=app.engine().status();
                            if let Some(id)=state["currentId"].as_str().filter(|id|!id.is_empty()){
                                app.schedule_next(id);
                            }
                        }
                    }
                }
                app.changed();
            }
        });
    }

    fn cancel_preload(&self){
        if let Some(stop)=self.0.prefetch.lock().unwrap().take(){stop.cancel();}
    }

    fn adjacent(&self,id:&str,direction:i8,auto:bool)->Option<String>{
        self.library().with_config(|config|next_id(&self.library().queue(),id,string(&config["loopMode"],"once"),direction,auto))
    }

    fn schedule_next(&self,current:&str){
        self.resolve_successor(current,false,None);
    }

    fn remember_successor(&self,token:u64,current:&str,id:Option<String>){
        let mut playlist=self.0.playlist.lock().unwrap();
        if let Some(intent)=playlist.as_mut().filter(|intent|intent.matches(token,current)){
            intent.prepared=id;
        }
    }

    async fn recover_failed_successor(&self,failed:String){
        let _lock=self.0.transport.lock().await;
        let state=self.engine().status();
        let token=self.0.generation.load(Ordering::Acquire);
        if state["running"]==true{
            let failed_selection=self.0.playlist.lock().unwrap().as_ref()
                .is_some_and(|intent|intent.matches(token,&failed));
            if failed_selection{self.resume_interrupted_playlist(token,&failed,&state);}
            return;
        }
        let previous={
            let mut playlist=self.0.playlist.lock().unwrap();
            let Some(intent)=playlist.as_mut().filter(|intent|intent.generation==token
                && intent.prepared.as_deref()==Some(failed.as_str())) else {return;};
            intent.prepared=None;
            intent.current.clone()
        };
        self.0.logs.warn("источник","SRC_NEXT_FAILED","Подготовленный ролик не открылся. Ищу следующий доступный ролик","");
        self.resolve_successor(&previous,true,Some(failed));
    }

    fn resume_interrupted_playlist(&self,generation:u64,failed:&str,state:&Value){
        if state["activeKind"]=="queue" && state["playback"]["busy"]==false
            && let Some(active)=state["currentId"].as_str().filter(|id|!id.is_empty() && *id!=failed)
            && self.set_playlist(generation,active)
        {
            // The outgoing encoder stayed on air. Rebuild its queue plan,
            // excluding the source that just failed to open.
            self.resolve_successor(active,false,Some(failed.to_owned()));
        }
    }

    fn resolve_successor(&self,current:&str,ended:bool,failed:Option<String>){
        let mut job=self.0.prefetch.lock().unwrap();
        let token=self.0.generation.load(Ordering::Acquire);
        let excluded={
            let mut playlist=self.0.playlist.lock().unwrap();
            let Some(intent)=playlist.as_mut().filter(|intent|intent.matches(token,current)) else{return;};
            if let Some(id)=failed {Arc::make_mut(&mut intent.failed).insert(id);}
            intent.failed.clone()
        };
        if let Some(old)=job.take(){old.cancel();}
        let stop=self.0.shutdown.child_token();
        *job=Some(stop.clone());
        let app=self.clone();
        let current=current.to_owned();
        tokio::spawn(async move{
            if !ended{
                let _lock=app.0.transport.lock().await;
                let before=app.engine().status();
                if stop.is_cancelled() || token!=app.0.generation.load(Ordering::Acquire) || before["currentId"]!=current{return;}
                // Once sent, the actor command and its confirmation must finish
                // together even if a newer playlist update cancels this job.
                if app.engine().queue_next(String::new(),Value::Null).await.is_err(){return;}
                // A cut already taken by the actor still owns the prepared id.
                if app.engine().status()["playback"]["revision"]!=before["playback"]["revision"]{return;}
                app.remember_successor(token,&current,None);
            }
            let (candidate,_lock)=loop{
                if stop.is_cancelled() || token!=app.0.generation.load(Ordering::Acquire){return;}
                let revision=app.library().selection_revision();
                let candidate=tokio::select!{
                    _=stop.cancelled()=>return,
                    result=app.library().resolve_next_excluding(&current,&excluded)=>result,
                };
                let lock=app.0.transport.lock().await;
                if stop.is_cancelled() || token!=app.0.generation.load(Ordering::Acquire) || app.may_start().is_err(){return;}
                if revision==app.library().selection_revision(){break (candidate,lock);}
                if !ended{return;}
            };
            let (id,media)=match candidate{
                Ok(Some(next))=>next,
                Ok(None)=>return,
                Err(_)=>{app.0.logs.warn("источник","SRC_PREPARE","Не удалось подготовить следующий ролик","");return;}
            };
            let state=app.engine().status();
            if ended && state["running"]!=true{
                if app.engine().advance(id.clone(),media).await.is_err(){
                    app.0.logs.warn("источник","SRC_FAILED","Следующий ролик не запустился","");
                    return;
                }
                // An accepted open can still fail in FFmpeg. Keep the
                // original playlist cursor until Event::Advanced, just
                // like the normal preloaded path. Events take this same
                // transport lock before inspecting the prepared id.
                app.remember_successor(token,&current,Some(id));
            }else if !ended && state["currentId"]==current{
                let ready=media["cached"]==true;
                if app.engine().queue_next(id.clone(),media).await.is_err(){return;}
                app.remember_successor(token,&current,Some(id.clone()));
                if ready{return;}
                drop(_lock);
                loop{
                    let result=tokio::select!{
                        _=stop.cancelled()=>break,
                        result=app.library().watch_next(&id)=>result,
                    };
                    let Ok(Some(updated))=result else{break;};
                    let _lock=app.0.transport.lock().await;
                    if stop.is_cancelled() || token!=app.0.generation.load(Ordering::Acquire) || app.may_start().is_err(){break;}
                    let state=app.engine().status();
                    if state["currentId"]!=current{break;}
                    let progress=&state["progress"];
                    let end=progress["duration"].as_f64().unwrap_or_default();
                    let elapsed=progress["elapsed"].as_f64().unwrap_or_default();
                    let speed=state["playback"]["speed"].as_f64().unwrap_or(1.).max(0.1);
                    if end>0. && (end-elapsed)/speed<2.5{break;}
                    let cached=updated["cached"]==true;
                    if app.engine().queue_next(id.clone(),updated).await.is_err() || cached{break;}
                }
            }
        });
    }

    pub fn summary(&self)->Value{
        self.combine_summary(self.library().display_summary())
    }

    fn combine_summary(&self,mut status:Value)->Value{
        merge(&mut status,self.engine().status());
        let mut routing=self.0.delivery.status();
        let remote=routing["remotePerformance"].take();
        merge(&mut status["performance"],remote);
        status["config"]["servers"]=routing["servers"].take();
        if let Some(obj)=routing.as_object_mut(){obj.remove("servers");obj.remove("remotePerformance");}
        merge(&mut status,routing);
        status["config"]["outputMode"]=status["delivery"]["mode"].clone();
        if status["delivery"]["mode"]=="remote" && status["delivery"]["activeServerId"].is_string(){
            // Reflect the publisher selected by failover, without rewriting the
            // user's saved preference for the next launch.
            status["config"]["activeServerId"]=status["delivery"]["activeServerId"].clone();
        }
        status["config"]["port"]=self.port().into();
        status["appVersion"]=env!("CARGO_PKG_VERSION").into();
        status["port"]=self.port().into();
        status["toolDownloads"]=self.0.downloading.lock().unwrap().clone();
        status
    }
    pub fn status(&self)->Value{
        let mut s=self.combine_summary(self.library().status_summary());
        s["queue"]=Value::Array(self.library().queue().as_ref().clone());
        s
    }
    async fn sync(&self,force:bool)->Result<()>{
        self.sync_selection(force,false).await
    }

    async fn sync_selection(&self,force:bool,retry_fps:bool)->Result<()>{
        let mut settings=self.0.settings.lock().await;
        let mut current=self.library().config();
        if settings.measurement_error.is_none_or(|t|t.elapsed()>=Duration::from_secs(60))
            && self.0.delivery.measurement_patch(&current).is_some(){
            let delivery=self.0.delivery.clone();
            // Re-evaluate the diff after the profile writer has been acquired.
            // An interactive edit may have replaced the active server meanwhile.
            match self.library().save_measurements(move|cfg|delivery.measurement_patch(cfg)).await{
                Ok(_)=>settings.measurement_error=None,
                Err(_)=>{
                    settings.measurement_error=Some(std::time::Instant::now());
                    self.0.logs.warn("канал","SAMPLE_SAVE","Не удалось сохранить результат замера скорости.","");
                }
            }
            current=self.library().config();
        }
        current["port"]=self.port().into();
        if force || settings.saved!=current {
            self.0.delivery.configure(current.clone()).await?;
            settings.saved=current.clone();
        }
        let config=effective(&current,self.0.delivery.engine_overrides(),self.port());
        if force || retry_fps || settings.engine!=config{
            self.engine().configure_selection(config.clone(),retry_fps).await?;
            settings.engine=config;
        }
        Ok(())
    }

    async fn rebind(&self,address:SocketAddr)->Result<()>{
        let mut local=self.0.local_server.lock().await;
        let previous=local.as_ref().map(|l|l.addr);
        if previous==Some(address){return Ok(());}
        let reuse=previous.is_some_and(|old|old.port()==address.port());
        if reuse && let Some(old)=local.take(){self.0.phone.disconnect();old.stop().await;}
        let tcp=match bind_replacement(address).await{
            Ok(listener)=>listener,
            Err(error)=>{
                if reuse && let Some(old)=previous{
                    let tcp=bind_replacement(old).await.context("Не удалось восстановить прежний порт")?;
                    *local=Some(Listener::start(tcp,self.local_routes(old.ip().is_unspecified()),&self.0.shutdown)?);
                }
                return Err(error).context("Не удалось открыть выбранный порт");
            }
        };
        let new=Listener::start(tcp,self.local_routes(address.ip().is_unspecified()),&self.0.shutdown)?;
        self.0.port.store(address.port(),Ordering::Release);
        self.0.phone.set_port(address.port());
        if let Some(old)=local.replace(new){self.0.phone.disconnect();old.stop().await;}
        Ok(())
    }

    async fn configure(&self,mut patch:Value)->Result<()>{
        let _guard=self.0.configuration.lock().await;
        ensure!(patch.is_object(),"Неверный формат настроек.");
        let current=self.library().config();
        let old=bind_address(self.port(),lan_enabled(&current));
        let running=self.engine().status()["running"]==true;
        if running{
            if current["deliveryAuto"]==true{
                // Status exposes the live automatic choice. A client may
                // echo it while saving settings unrelated to delivery.
                let route=self.0.delivery.status();
                let route=&route["delivery"];
                let fields=patch.as_object_mut().unwrap();
                if fields.get("outputMode")==Some(&route["mode"]){fields.remove("outputMode");}
                if route["mode"]=="remote" && fields.get("activeServerId")==Some(&route["activeServerId"]){
                    fields.remove("activeServerId");
                }
            }
            for key in IDLE_ROUTE_SETTINGS{
                ensure!(patch.get(key).is_none_or(|v|current[key]==*v),"Сначала остановите показ.");
            }
        }else if patch.get("outputMode").is_some() && patch.get("deliveryAuto").is_none(){
            // While stopped, clicking Local explicitly pins it even when
            // the stored fallback behind the current auto route is Local.
            patch["deliveryAuto"]=false.into();
        }
        let desired_port=if let Some(value)=patch.get("port"){
            value.as_u64().and_then(|n|u16::try_from(n).ok()).filter(|n|(1024..=65400).contains(n))
                .context("Порт должен быть от 1024 до 65400.")?
        }else{old.port()};
        let mut desired=current.clone();
        merge(&mut desired,patch.clone());
        let address=bind_address(desired_port,lan_enabled(&desired));
        if address!=old{self.rebind(address).await?;}
        if let Err(error)=self.library().configure(patch.clone()).await{
            if address!=old{self.rebind(old).await?;}
            return Err(error);
        }
        let retry_fps=running && reselect_high_fps(&patch)
            && self.engine().status()["performance"]["quality"]["fpsLimited"]==true;
        if let Err(error)=self.sync_selection(false,retry_fps).await{
            if address!=old{self.rebind(old).await?;}
            let mut rollback=json!({});
            for key in patch.as_object().unwrap().keys(){rollback[key]=current[key].clone();}
            if patch.get("outputMode").is_some(){rollback["deliveryAuto"]=current["deliveryAuto"].clone();}
            self.library().configure(rollback).await?;
            self.sync(true).await?;
            return Err(error);
        }
        self.changed();
        Ok(())
    }
    async fn start_item(&self,id:&str,selection:Selection,position:f64,scan:bool)->Result<()>{
        self.may_start()?;
        let Selection{generation,cancelled}=selection;
        // Only the lookup may be cancelled. Once submitted to the media
        // actor, a play command and its acknowledgement must finish together.
        let resolved=tokio::select!{
            biased;
            _=cancelled.cancelled()=>return Ok(()),
            result=async{
                if scan {self.library().resolve_available(id).await}
                else {self.library().resolve(id).await.map(|media|(id.to_owned(),media))}
            }=>result
        };
        let (actual,media)=match resolved{
            Ok((actual,media))=>(actual,Ok(media)),
            Err(error)=>(id.to_owned(),Err(error)),
        };
        let id=actual.as_str();
        let _guard=self.0.transport.lock().await;
        if cancelled.is_cancelled(){return Ok(());}
        self.may_start()?;
        ensure!(generation==self.0.generation.load(Ordering::Acquire),"Выбран другой источник.");
        let started=async{
            let media=media?;
            ensure!(self.library().queue().iter().any(|item|item["id"]==id),"Ролик удалён из очереди.");
            if self.engine().status()["activeKind"]!="queue"{self.require_link_ready()?;}
            self.engine().play(id.into(),media,position).await
        }.await;
        if let Err(error)=started{
            let state=self.engine().status();
            let prepared=self.0.playlist.lock().unwrap().as_ref()
                .is_some_and(|intent|intent.generation==generation && intent.prepared.is_some());
            if !prepared{self.resume_interrupted_playlist(generation,id,&state);}
            return Err(error);
        }
        if !self.set_playlist(generation,id){return Ok(());}
        self.library().set_playing(Some(id.to_owned()));
        self.schedule_next(id);
        self.0.logs.info("источник","SRC_PLAY","Запуск ролика");
        Ok(())
    }
    fn set_playlist(&self,generation:u64,id:&str)->bool{
        let mut playlist=self.0.playlist.lock().unwrap();
        if self.0.generation.load(Ordering::Acquire)!=generation{return false;}
        *playlist=Some(Playlist::new(generation,id.to_owned()));
        true
    }

    fn interrupt(&self)->u64{
        let selection=self.0.selection.lock().unwrap();
        selection.cancel();
        let n=self.0.generation.fetch_add(1,Ordering::AcqRel)+1;
        self.0.playlist.lock().unwrap().take();
        self.cancel_preload();
        n
    }

    fn begin_queue_selection(&self)->Selection{
        // The resolver may wait on an origin. Keep the already prepared cut
        // eligible to advance until the replacement reaches the media actor.
        let mut selection=self.0.selection.lock().unwrap();
        selection.cancel();
        *selection=self.0.shutdown.child_token();
        let mut preload=self.0.prefetch.lock().unwrap();
        let mut playlist=self.0.playlist.lock().unwrap();
        let state=self.engine().status();
        let generation=self.0.generation.fetch_add(1,Ordering::AcqRel)+1;
        if let Some(intent)=playlist.as_mut().filter(|intent|{
            state["playback"]["busy"]==false && state["currentId"].as_str().is_some_and(|id|{
                id==intent.current || intent.prepared.as_deref()==Some(id)
            })
        }){
            intent.generation=generation;
        }else{
            playlist.take();
        }
        if let Some(old)=preload.take(){old.cancel();}
        Selection{generation,cancelled:selection.clone()}
    }

    /// Reserve the user's choice synchronously, in click order. Polling a
    /// previously queued future after Stop must never create a new intent.
    pub fn choose_playback(&self,body:&Value)->Result<impl std::future::Future<Output=Result<()>>+Send+'static+use<>>{
        let action=string(&body["action"],"");
        let (id,position,scan)=match action{
            "jump"=>(body["id"].as_str().context("Выберите ролик.")?.to_owned(),body["position"].as_f64().unwrap_or(0.),false),
            "previous"|"next"=>{
                let state=self.engine().status();
                let current=string(&state["currentId"],"");
                let direction=if action=="previous"{-1}else{1};
                (self.adjacent(current,direction,false).context("Очередь сейчас не играет.")?,0.,true)
            }
            _=>bail!("Недоступная команда воспроизведения."),
        };
        self.may_start()?;
        ensure!(self.library().queue().iter().any(|entry|entry["id"]==id),"Трек больше не найден в очереди.");
        if self.engine().status()["activeKind"]!="queue"{self.require_link_ready()?;}
        let selection=self.begin_queue_selection();
        let app=self.clone();
        Ok(async move {app.start_item(&id,selection,position,scan).await})
    }
    async fn stop(&self)->Result<()>{
        self.interrupt();
        let _guard=self.0.transport.lock().await;
        self.stop_transport().await
    }

    async fn stop_transport(&self)->Result<()>{
        self.engine().stop().await?;
        self.library().set_playing(None);
        self.0.logs.info("эфир","AIR_STOP","Показ остановлен");
        Ok(())
    }
    async fn playback(&self,body:Value)->Result<()>{
        let e=self.engine();
        let state=e.status();
        let id=string(&state["currentId"],"");
        match string(&body["action"],""){
            "loop"=>self.configure(json!({"loopMode":body["mode"]})).await?,
            "speed"=>self.configure(json!({"playbackSpeed":body["speed"]})).await?,
            "volume"=>{
                let volume=body["volume"].as_f64().or_else(||body["volume"].as_str()?.parse().ok())
                    .filter(|v|v.is_finite()).unwrap_or_default().clamp(0.,4.);
                self.configure(json!({"mediaVolume":volume})).await?;
            }
            "toggle" if !id.is_empty()=>{
                if state["playback"]["paused"]==true{e.resume().await?;}else{e.pause().await?;}
            }
            "pause" if !id.is_empty()=>e.pause().await?,
            "resume" if !id.is_empty()=>e.resume().await?,
            "seek" if !id.is_empty()=>e.seek(body["position"].as_f64().context("Укажите позицию.")?.max(0.)).await?,
            "jump"|"previous"|"next"=>self.choose_playback(&body)?.await?,
            _=>bail!("Недоступная команда воспроизведения."),
        }
        Ok(())
    }

    pub async fn request(&self,method:&str,path:&str,body:Value)->Result<Value>{
        self.dispatch(method,path,body,true).await
    }

    /// GPUI subscribes to the status separately and shares the queue by Arc.
    /// Avoid allocating an entire JSON copy on every slider or button edit.
    pub async fn desktop_command(&self,method:&str,path:&str,body:Value)->Result<Value>{
        self.dispatch(method,path,body,false).await
    }

    async fn dispatch(&self,method:&str,path:&str,body:Value,with_status:bool)->Result<Value>{
        ensure!(!self.0.shutdown.is_cancelled(),"Программа закрывается.");
        let path=path.split('?').next().unwrap_or("");
        let response=match (method,path){
            ("GET","/api/status")=>return Ok(self.status()),
            ("POST","/api/config")=>{
                ensure!(["servers","pairedPhones","deviceId","remotePushUrl"].iter()
                    .all(|k|body.get(*k).is_none()),"Параметр доступен только внутренней службе.");
                let _guard=if IDLE_ROUTE_SETTINGS.into_iter().chain(["routeAuto","remoteBindAddress","remoteBindName"])
                    .any(|key|body.get(key).is_some()){
                    Some(self.0.transport.lock().await)
                }else{None};
                self.configure(body).await?;
                if !lan_enabled(&self.library().config()){self.0.logs.info("программа","CFG_CHANGE","Настройки сохранены");}
                None
            },
            ("GET","/api/capture-sources")=>return self.engine().sources().await,
            ("GET","/api/windows")=>return self.engine().windows().await,
            ("GET","/api/logs")=>{
                let filter=Filter::from_name(string(&body["level"],"important"));
                let limit=body["limit"].as_u64().unwrap_or(300).min(1000) as usize;
                return Ok(self.0.logs.snapshot(filter,body["lang"]=="en",limit));
            },
            ("POST","/api/start/queue"|"/api/start/screen")=>{
                self.may_start()?;
                let requested=self.0.generation.load(Ordering::Acquire);
                let guard=self.0.transport.lock().await;
                self.may_start()?;
                ensure!(requested==self.0.generation.load(Ordering::Acquire),"Выбран другой источник.");
                self.require_link_ready()?;
                if path.ends_with("screen"){
                    self.interrupt();
                    self.engine().screen().await?;
                    self.0.logs.info("эфир","AIR_START","Запуск показа экрана");
                }else{
                    let list=self.library().queue();
                    let wanted=string(&body["id"],"");
                    let selected=if wanted.is_empty(){list.first().context("Очередь пуста.")?}
                        else{list.iter().find(|r|r["id"]==wanted).context("Трек больше не найден в очереди.")?};
                    let id=selected["id"].as_str().context("Выберите ролик.")?;
                    let selection=self.begin_queue_selection();
                    drop(guard);
                    self.start_item(id,selection,0.,wanted.is_empty()).await?;
                }
                None
            }
            ("POST","/api/skip")=>{self.playback(json!({"action":"next"})).await?;None}
            ("POST","/api/playback")=>{self.playback(body).await?;None}
            ("POST","/api/stop")=>{self.stop().await?;None}
            _ if path=="/api/lan-info" || path.starts_with("/api/pair/")=>{
                let mut out=self.0.phone.request(method,path,body).await?;
                if path=="/api/lan-info" && method=="GET" && self.library().with_config(|c|c["lanAccess"]==true){
                    merge(&mut out,self.0.phone.request("GET","/api/pair/pin",json!({})).await?);
                }
                self.changed();
                return Ok(out);
            },
            _ if path.starts_with("/api/servers")||matches!(path,"/api/link/check"|"/api/tunnels/test"|"/api/delivery/auto")=>{
                // Server operations return a replacement list from a snapshot.
                // Serialize reading and saving it with other edits and starts.
                let server_change=matches!(path,"/api/servers"|"/api/servers/attach")
                    || path.starts_with("/api/servers/") && path!="/api/servers/speedtest";
                let _guard=if method=="POST" && (server_change || path=="/api/delivery/auto"){
                    Some(self.0.transport.lock().await)
                }else{None};
                if method=="POST" && self.engine().status()["running"]==true{
                    ensure!(!matches!(path,"/api/servers"|"/api/servers/attach"),"Сначала остановите показ.");
                    if let Some(id)=path.strip_prefix("/api/servers/").and_then(|path|path.strip_suffix("/remove")){
                        let route=self.0.delivery.status();
                        let route=&route["delivery"];
                        let preferred=self.library().with_config(|config|config["activeServerId"]==id);
                        let wipe=body["password"].as_str().is_some_and(|password|!password.is_empty());
                        // Removing the current publisher via SSH is already
                        // irreversible by the time a config patch comes back.
                        // An SSH wipe must not also block the on-air Stop button.
                        ensure!(!wipe && !preferred && (route["mode"]!="remote" || route["activeServerId"]!=id),
                            "Сначала остановите показ.");
                    }
                }
                let mut reply=self.0.delivery.request(method,path,body).await?;
                if let Some(fields)=reply.as_object_mut() && let Some(patch)=fields.remove("configPatch"){
                    self.configure(patch).await?;
                    if path=="/api/delivery/auto"{return Ok(self.summary()["delivery"].take());}
                    if fields.is_empty() || path.ends_with("/channel") || path.ends_with("/linkmode"){
                        return Ok(if with_status{self.status()}else{Value::Null});
                    }
                    if with_status{fields.insert("status".into(),self.status());}
                }
                Some(reply)
            }
            _ if path.starts_with("/api/queue")||path.starts_with("/api/collections")||matches!(path,"/api/cache/clear"|"/api/parsers/check")=>{
                self.library_request(method,path,body,with_status).await?
            }
            _=>bail!("Неизвестная команда."),
        };
        self.changed();
        Ok(response.unwrap_or_else(||if with_status{self.status()}else{Value::Null}))
    }
    async fn library_request(&self,method:&str,path:&str,body:Value,with_status:bool)->Result<Option<Value>>{
        if method=="GET" || path=="/api/queue/inspect" {
            return Ok(Some(self.library().request(method,path,body).await?));
        }
        let route=path.split('?').next().unwrap_or_default().trim_end_matches('/');
        let clear_queue=method=="DELETE" && route=="/api/queue";
        let clear_collection=method=="POST" && route.starts_with("/api/collections/") && route.ends_with("/clear");
        // A cleared collection must cancel queued work even between two clips,
        // when the engine can temporarily report no active source.
        let clearing=if clear_queue || clear_collection{Some(self.0.transport.lock().await)}else{None};
        let state=self.engine().status();
        let playing=state["activeKind"]=="queue";
        let current=string(&state["currentId"],"").to_owned();
        let original=self.library().queue();
        let before=if playing && method=="DELETE" && path.starts_with("/api/queue/"){
            original.iter().position(|row|row["id"]==current)
        }else{None};
        let mut reply=self.library().request_for_service(method,path,body).await?;
        if method=="POST" && path.starts_with("/api/queue/") && path.ends_with("/tracks"){
            // Probing can take seconds. The media actor knows the position,
            // selected source and pause state at the instant of application.
            let id=reply["id"].as_str().context("Ролик удалён из очереди.")?;
            self.engine().replace_tracks(id.to_owned(),reply.clone()).await?;
            return Ok(Some(reply));
        }
        let queue=self.library().queue();
        if clearing.is_some(){
            let active_clear=clear_queue || route.split('/').nth(3)==reply["active"].as_str();
            let has_playlist=self.0.playlist.lock().unwrap().is_some();
            if active_clear && (playing || has_playlist) && !Arc::ptr_eq(&original,&queue){
                self.interrupt();
                self.stop_transport().await?;
            }
        }
        drop(clearing);
        if playing && !Arc::ptr_eq(&original,&queue) && self.engine().status()["currentId"]==current{
            if !queue.iter().any(|row|row["id"]==current){
                let removed=method=="DELETE" && path.starts_with("/api/queue/") && before.is_some();
                if removed && queue.is_empty(){
                    self.stop().await?;
                }else if removed{
                    let index=before.unwrap_or(0).min(queue.len()-1);
                    let next=string(&queue[index]["id"],"");
                    let selection=self.begin_queue_selection();
                    let generation=selection.generation;
                    if self.start_item(next,selection,0.,true).await.is_err(){
                        let _guard=self.0.transport.lock().await;
                        if self.0.generation.load(Ordering::Acquire)==generation{
                            self.interrupt();
                            self.stop_transport().await?;
                        }
                    }
                }
            }
        }
        if path.starts_with("/api/collections"){self.sync(false).await?;}
        if reply.get("status").is_some(){
            if with_status{reply["status"]=self.status();}
            else if let Some(fields)=reply.as_object_mut(){fields.remove("status");}
        }
        else if reply.get("queue").is_some() && reply.get("config").is_some(){return Ok(None);}
        Ok(Some(reply))
    }
    pub async fn shutdown(&self){
        if self.0.shutdown.is_cancelled(){return;}
        self.0.shutdown.cancel();
        self.library().shutdown();
        self.0.phone.disconnect();
        self.interrupt();
        if let Some(listener)=self.0.local_server.lock().await.take(){listener.stop().await;}
        let _=tokio::join!(self.engine().shutdown(),self.0.delivery.shutdown());
        self.0.logs.info("программа","SESSION_STOP","Программа закрыта");
        let _=tokio::time::timeout(Duration::from_secs(2),self.0.logs.flush()).await;
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    use std::fs;

    #[test]
    fn fps_selection_is_distinct_from_unrelated_settings_echoes(){
        assert!(reselect_high_fps(&json!({"fps":60,"mediaFps":60})));
        assert!(reselect_high_fps(&json!({"quality":"1080p","mediaQuality":"1080p","fps":60,"mediaFps":60,"videoBitrate":8000})));
        for patch in [json!({"fps":30,"mediaFps":30}),json!({"mediaFps":60}),
            json!({"fps":60,"mediaFps":60,"mediaVolume":0.8}),json!({"videoBitrate":4200})] {
            assert!(!reselect_high_fps(&patch));
        }
    }

    #[test]
    fn loop_selection_tracks_reorders_and_manual_boundaries(){
        let list=vec![json!({"id":"b"}),json!({"id":"a"})];
        assert_eq!(next_id(&list,"a","all",1,true).as_deref(),Some("b"));
        assert_eq!(next_id(&list,"a","once",1,true),None);
        assert_eq!(next_id(&list,"a","once",1,false).as_deref(),Some("a"));
        assert_eq!(next_id(&list,"a","one",1,true).as_deref(),Some("a"));
        assert_eq!(next_id(&list,"b","all",-1,false).as_deref(),Some("a"));
        assert_eq!(next_id(&list,"missing","all",1,false).as_deref(),Some("b"));
        assert_eq!(next_id(&list,"missing","all",-1,false).as_deref(),Some("a"));
        assert_eq!(next_id(&list,"missing","once",-1,false).as_deref(),Some("b"));
        assert_eq!(next_id(&list,"missing","one",1,true).as_deref(),Some("b"));
        assert_eq!(next_id(&[],"missing","once",1,true),None);
    }

    async fn test_listener()->Result<TcpListener>{
        // A Windows guest may assign a whole consecutive run of ephemeral
        // ports above the supported 65400 ceiling. Ask for eligible ports
        // explicitly, and retain the listener until the test needs it.
        for _ in 0..32 {
            let port=12000+(uuid::Uuid::new_v4().as_u128()%36000) as u16;
            match TcpListener::bind((Ipv4Addr::LOCALHOST,port)).await {
                Ok(socket)=>return Ok(socket),
                Err(e) if matches!(e.kind(),std::io::ErrorKind::AddrInUse|std::io::ErrorKind::PermissionDenied)=>continue,
                Err(e)=>return Err(e.into()),
            }
        }
        anyhow::bail!("no free application port")
    }

    async fn setup(dir:&Path)->Result<Service>{
        let available=test_listener().await?;
        let port=available.local_addr()?.port();
        drop(available);
        fs::write(dir.join("config.json"),serde_json::to_vec(&json!({
            "port":port,"outputMode":"local","deliveryAuto":false,"lanAccess":false,
            "quality":"480p","mediaQuality":"480p","fps":30,"mediaFps":30,"videoBitrate":1500,
            "servers":[{"id":"private","name":"Server","publishKey":"test-private-field","host":"server.invalid"}],
            "pairedPhones":[{"tokenHash":"private-phone-test-value","name":"Test","id":"a"}]
        }))?)?;
        Service::open(dir.to_owned(),dir.join("tools")).await
    }

    #[tokio::test]
    async fn desktop_uses_shared_status_while_http_preserves_its_reply()->Result<()>{
        if !offline(){return Ok(());}
        let dir=tempfile::tempdir()?;
        let service=setup(dir.path()).await?;
        let reply=service.desktop_command("POST","/api/config",json!({"mediaVolume":1.5})).await?;
        assert!(reply.is_null());
        assert_eq!(service.summary()["config"]["mediaVolume"],1.5);
        assert!(service.summary()["cache"].get("readyIds").is_none());
        let collection=service.desktop_command("POST","/api/collections",json!({"name":"Test"})).await?;
        assert!(collection.get("status").is_none());
        assert!(collection["collections"].is_array());
        let full=service.request("POST","/api/config",json!({"mediaVolume":0.5})).await?;
        assert_eq!(full["config"]["mediaVolume"],0.5);
        assert!(full["queue"].is_array());
        assert!(full["cache"]["readyIds"].is_array());
        service.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn phone_player_uses_the_desktop_volume_range_and_rejects_stale_items()->Result<()>{
        if !offline(){return Ok(());}
        let dir=tempfile::tempdir()?;
        let service=setup(dir.path()).await?;
        for (requested,expected) in [(json!(3.65),3.65),(json!(-1),0.),(json!("5"),4.),(json!(1.0),1.)]{
            let reply=service.request("POST","/api/playback",json!({"action":"volume","volume":requested})).await?;
            assert_eq!(reply["config"]["mediaVolume"].as_f64(),Some(expected));
        }
        let before=service.0.generation.load(Ordering::Acquire);
        let err=service.request("POST","/api/playback",json!({"action":"jump","id":"removed"})).await.unwrap_err();
        assert!(err.to_string().contains("не найден"));
        assert_eq!(service.0.generation.load(Ordering::Acquire),before);
        service.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn installation_and_remote_start_are_mutually_exclusive()->Result<()>{
        if !offline(){return Ok(());}
        let dir=tempfile::tempdir()?;
        let service=setup(dir.path()).await?;
        let guard=service.begin_update().await?;
        assert!(service.begin_update().await.is_err());
        for path in ["/api/start/screen","/api/start/queue"]{
            let error=service.request("POST",path,Value::Null).await.unwrap_err();
            assert!(error.to_string().contains("обновлен"));
        }
        drop(guard);
        service.may_start()?;
        service.begin_update().await?.handoff();
        assert!(service.may_start().is_err());
        service.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_server_edits_preserve_both_changes()->Result<()>{
        if !offline(){return Ok(());}
        let dir=tempfile::tempdir()?;
        let app=setup(dir.path()).await?;
        app.configure(json!({"outputMode":"local","deliveryAuto":true})).await?;
        app.request("POST","/api/config",json!({"outputMode":"local"})).await?;
        assert_eq!(app.library().config()["deliveryAuto"],false);
        let configuration=app.0.configuration.lock().await;
        let rename=app.request("POST","/api/servers/private/edit",json!({"name":"New display name"}));
        let channel=app.request("POST","/api/servers/private/channel",json!({"channel":"new-channel"}));
        tokio::pin!(rename,channel);
        tokio::select!{
            biased;
            _=&mut rename=>bail!("rename wrote settings while configuration was locked"),
            _=&mut channel=>bail!("channel wrote settings while configuration was locked"),
            _=std::future::ready(())=>{},
        }
        drop(configuration);
        let (renamed,changed)=tokio::join!(&mut rename,&mut channel);
        renamed?;
        changed?;
        let config=app.library().config();
        assert_eq!(config["servers"][0]["name"],"New display name");
        assert_eq!(config["servers"][0]["channel"],"new-channel");
        app.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn paired_launch_waits_for_desktop_server_selection()->Result<()>{
        if !offline(){return Ok(());}
        let dir=tempfile::tempdir()?;
        let app=setup(dir.path()).await?;

        // Pause the selection before persistence, after it has claimed the launch lock.
        let configuration=app.0.configuration.lock().await;
        let selection=app.desktop_command("POST","/api/servers/private/activate",Value::Null);
        tokio::pin!(selection);
        tokio::select!{
            biased;
            _=&mut selection=>bail!("selection completed before configuration was unlocked"),
            _=std::future::ready(())=>{},
        }
        assert!(app.0.transport.try_lock().is_err());

        let screen=app.request("POST","/api/start/screen",Value::Null);
        let queue=app.request("POST","/api/start/queue",Value::Null);
        tokio::pin!(screen,queue);
        tokio::select!{
            biased;
            _=&mut screen=>bail!("screen launch raced server selection"),
            _=&mut queue=>bail!("queue launch raced server selection"),
            _=std::future::ready(())=>{},
        }
        drop(configuration);
        let (selected,screen,queue)=tokio::time::timeout(Duration::from_secs(5),async{
            tokio::join!(&mut selection,&mut screen,&mut queue)
        }).await?;
        selected?;
        assert_eq!(app.summary()["delivery"]["activeServerId"],"private");
        assert_eq!(app.summary()["config"]["outputMode"],"remote");
        for result in [screen,queue]{
            assert!(result.unwrap_err().to_string().contains("Ссылка ещё готовится"));
        }
        assert_ne!(app.engine().status()["running"],true);
        app.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn public_origin_and_loopback_do_not_expose_desktop_controls()->Result<()>{
        if !offline(){return Ok(());}
        let dir=tempfile::tempdir()?;
        let service=setup(dir.path()).await?;
        let client=reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(3)).build()?;
        let serialized=service.status().to_string();
        assert!(!serialized.contains("test-private-field"));
        assert!(!serialized.contains("private-phone-test-value"));
        for port in [service.origin_port(),service.port()]{
            let base=format!("http://127.0.0.1:{port}");
            assert!(client.get(format!("{base}/stream/ping")).send().await?.status().is_success());
            for path in ["/api/status","/api/pair/pin","/api/config","/api/shutdown","/m/"]{
                assert_eq!(client.get(format!("{base}{path}")).send().await?.status(),404);
            }
        }
        assert!(service.request("POST","/api/config",json!({"pairedPhones":[]})).await.is_err());
        service.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn failed_start_cannot_migrate_legacy_queue_before_the_port_is_reserved()->Result<()>{
        if !offline(){return Ok(());}
        let dir=tempfile::tempdir()?;
        let path=dir.path();
        let conflict=test_listener().await?;
        let port=conflict.local_addr()?.port();
        let config=serde_json::to_vec(&json!({"port":port,"outputMode":"local","deliveryAuto":false}))?;
        let queue=br#"[{"id":"legacy","title":"from previous version","sourceUrl":"https://sample.invalid/a"}]"#;
        fs::write(path.join("config.json"),&config)?;
        fs::write(path.join("queue.json"),queue)?;
        let open=||Service::open(path.to_owned(),path.join("tools"));
        let error=open().await.err().context("unexpected service launch")?;
        assert!(error.to_string().contains(&port.to_string()));
        assert_eq!(fs::read(path.join("config.json"))?,config);
        assert_eq!(fs::read(path.join("queue.json"))?,queue);
        assert_eq!(fs::read_dir(path.join("collections"))?.count(),0);
        drop(conflict);
        let service=open().await?;
        assert_eq!(service.port(),port);
        assert!(path.join("collections/index.json").is_file());
        service.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn port_change_keeps_serving_while_a_transient_conflict_clears()->Result<()>{
        if !offline(){return Ok(());}
        let dir=tempfile::tempdir()?;
        let service=setup(dir.path()).await?;
        let conflict=test_listener().await?;
        let before=service.port();
        let target=conflict.local_addr()?.port();
        let change=service.request("POST","/api/config",json!({"port":target}));
        tokio::pin!(change);
        // Poll while the competing listener is still alive. Do not rely
        // on a timing race to exercise the first failed bind.
        tokio::select!{
            biased;
            _=&mut change=>bail!("port change completed before release"),
            _=std::future::ready(())=>{},
        }
        assert_eq!(service.port(),before);
        assert_eq!(port_of(&service.library().config()),before);
        let previous=tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST,before)).await?;
        drop(previous);
        drop(conflict);
        change.await?;
        assert_eq!(service.port(),target);
        assert_eq!(port_of(&service.library().config()),target);
        drop(tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST,target)).await?);
        service.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn port_conflict_does_not_replace_the_active_listener_or_settings()->Result<()>{
        if !offline(){return Ok(());}
        let dir=tempfile::tempdir()?;
        let service=setup(dir.path()).await?;
        let conflict=test_listener().await?;
        let before=service.port();
        let target=conflict.local_addr()?.port();
        let patch=json!({"port":target});
        assert!(service.request("POST","/api/config",patch.clone()).await.is_err());
        assert_eq!(service.port(),before);
        assert_eq!(port_of(&service.library().config()),before);
        drop(conflict);
        service.request("POST","/api/config",patch).await?;
        assert_eq!(service.port(),target);
        assert_eq!(port_of(&service.library().config()),target);
        service.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn stale_manual_choices_are_cancelled_before_lookup_even_when_polled_after_stop()->Result<()>{
        let dir=tempfile::tempdir()?;
        let app=setup(dir.path()).await?;
        let a=app.begin_queue_selection();
        let b=app.begin_queue_selection();
        assert!(a.cancelled.is_cancelled());
        assert!(!b.cancelled.is_cancelled());
        let pending=app.start_item("never-look-up",b,0.,true);
        app.stop().await?;
        let stopped=app.0.generation.load(Ordering::Acquire);
        pending.await?;
        app.start_item("also-stale",a,0.,false).await?;
        assert_eq!(app.0.generation.load(Ordering::Acquire),stopped);
        assert_ne!(app.summary()["running"],true);
        assert!(app.0.playlist.lock().unwrap().is_none());
        app.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn manual_stop_invalidates_prepared_source_before_actor_ack()->Result<()>{
        let dir=tempfile::tempdir()?;
        let app=setup(dir.path()).await?;
        let token=app.0.generation.load(Ordering::Acquire);
        assert!(app.set_playlist(token,"current"));
        app.remember_successor(token,"current",Some("prepared".into()));
        let transport=app.0.transport.lock().await;
        let stop=app.request("POST","/api/stop",Value::Null);
        tokio::pin!(stop);
        tokio::select!{
            biased;
            _=&mut stop=>bail!("stop returned while the transport was locked"),
            _=std::future::ready(())=>{},
        }
        assert_ne!(app.0.generation.load(Ordering::Acquire),token);
        assert!(app.0.playlist.lock().unwrap().is_none());
        drop(transport);
        let (stopped,())=tokio::join!(&mut stop,app.recover_failed_successor("prepared".into()));
        stopped?;
        assert!(app.0.prefetch.lock().unwrap().is_none());
        assert_ne!(app.summary()["running"],true);
        app.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor="multi_thread",worker_threads=2)]
    #[ignore="Synthetic clips and real MediaMTX on an isolated hosted runner"]
    async fn collection_playback_pipeline()->Result<()>{
        ensure!(offline() && std::env::var("RUNNER_ENVIRONMENT").as_deref()==Ok("github-hosted"));
        let dir=tempfile::tempdir()?;
        let a=dir.path().join("first clip.mp4");
        let gone=dir.path().join("missing clip.mp4");
        let unreadable=dir.path().join("second failed input.mp4");
        let b=dir.path().join("последний ролик.mp4");
        let code=tokio::process::Command::new("ffmpeg").args(["-v","error","-nostdin",
            "-f","lavfi","-i","testsrc2=size=480x270:rate=30","-f","lavfi","-i","sine=frequency=340:sample_rate=48000",
            "-t","5","-codec:v","libx264","-preset","ultrafast","-threads","2","-g","15","-codec:a","aac"])
            .arg(&a).status().await?;
        ensure!(code.success(),"synthetic clip");
        fs::copy(&a,&b)?;
        fs::copy(&a,&gone)?;
        fs::copy(&a,&unreadable)?;
        let app=setup(dir.path()).await?;
        let mut servers=app.library().config()["servers"].clone();
        servers.as_array_mut().context("server fixtures")?.push(json!({"id":"spare","name":"Spare","host":"spare.invalid"}));
        app.configure(json!({"servers":servers,"activeServerId":"private","deliveryAuto":true})).await?;
        let wait=|what:&'static str, test:Box<dyn Fn(&Value)->bool + Send>|{
            let app=app.clone();
            async move{
                for _ in 0..250{
                    if test(&app.summary()){return Ok::<(),anyhow::Error>(());}
                    tokio::time::sleep(Duration::from_millis(40)).await;
                }
                let state=app.summary();
                let logs=app.log_view(Filter::All,false);
                let source_stages=logs["entries"].as_array().into_iter().flatten().rev()
                    .filter_map(|row|row["event"].as_str().filter(|stage|stage.starts_with("SRC_")))
                    .take(8).collect::<Vec<_>>();
                bail!("timeout waiting for {what}; running={} paused={} busy={} elapsed={} duration={} loop={} stream={} latest source stages={source_stages:?}",
                    state["running"],state["playback"]["paused"],state["playback"]["busy"],
                    state["progress"]["elapsed"],state["progress"]["duration"],state["playback"]["loopMode"],state["stream"]["state"]);
            }
        };
        let primary=app.summary()["collections"]["active"].as_str().context("collection")?.to_owned();
        app.request("POST","/api/queue/local",json!({"paths":[a]})).await?;
        let first=app.library().queue()[0]["id"].clone();
        wait("link",Box::new(|s|s["linkReady"]==true)).await?;
        let link=app.summary()["playbackUrl"].clone();
        app.request("POST","/api/start/queue",json!({"id":first})).await?;
        wait("media",Box::new(|s|s["progress"]["elapsed"].as_f64().unwrap_or_default()>0.25)).await?;
        assert!(app.begin_update().await.is_err());
        app.request("POST","/api/playback",json!({"action":"pause"})).await?;
        wait("pause",Box::new(|s|s["playback"]["paused"]==true)).await?;
        // Echoing the displayed delivery mode is a live settings save, not
        // a request to change routing. Removing a spare is also independent.
        app.request("POST","/api/config",json!({"outputMode":"local","mediaVolume":1.25})).await?;
        let config=app.library().config();
        assert_eq!(config["deliveryAuto"],true);
        assert_eq!(config["mediaVolume"],1.25);
        let rejected=app.request("POST","/api/delivery/auto",json!({"auto":false})).await.unwrap_err();
        assert_eq!(rejected.to_string(),"Сначала остановите показ.");
        for (path,body) in [("/api/servers/private/remove",json!({})),
            ("/api/servers/spare/remove",json!({"password":"fixture"}))]{
            let rejected=app.request("POST",path,body).await.unwrap_err();
            assert_eq!(rejected.to_string(),"Сначала остановите показ.");
        }
        app.request("POST","/api/servers/private/edit",json!({"name":"Renamed while paused"})).await?;
        app.request("POST","/api/servers/spare/remove",json!({})).await?;
        let config=app.library().config();
        assert_eq!(config["servers"].as_array().map(Vec::len),Some(1));
        assert_eq!(config["servers"][0]["name"],"Renamed while paused");
        assert_eq!(app.summary()["playbackUrl"],link);
        let second=app.request("POST","/api/collections",json!({"name":"Вторая"})).await?;
        let other=second["active"].as_str().context("active collection")?.to_owned();
        assert_ne!(other,primary);
        app.request("POST","/api/playback",json!({"action":"loop","mode":"once"})).await?;
        app.request("POST","/api/queue/local",json!({"paths":[gone,unreadable,b]})).await?;
        let missing=app.library().queue()[0]["id"].as_str().context("next clip")?.to_owned();
        let last=app.library().queue()[2]["id"].clone();
        let scheduler=app.clone();
        let prepared=missing.clone();
        // Lose the file only after the actor accepts it as the next source.
        // Pausing prevents FFmpeg from opening the file ahead of the cut.
        wait("confirmed preload of the file that will disappear",Box::new(move |_|{
            scheduler.0.playlist.lock().unwrap().as_ref()
                .is_some_and(|intent|intent.prepared.as_deref()==Some(prepared.as_str()))
        })).await?;
        fs::rename(&gone,dir.path().join("detached.mp4"))?;
        // The second row still exists and was already inspected. Its real
        // decoder will fail only after an asynchronous play was accepted.
        fs::write(&unreadable,b"broken media after successful import")?;
        assert_eq!(app.summary()["currentId"],first);
        assert_eq!(app.summary()["playback"]["paused"],true);
        app.request("POST","/api/playback",json!({"action":"resume"})).await?;
        let expected=last.clone();
        wait("next playable entry from the new list",Box::new(move|s|s["currentId"]==expected && s["playback"]["busy"]!=true)).await?;
        let logs=app.log_view(Filter::All,false);
        let rejected=logs["entries"].as_array().unwrap().iter().filter(|e|e["event"]=="SRC_NEXT_FAILED")
            .filter_map(|e|e["count"].as_u64()).sum::<u64>();
        assert_eq!(rejected,2);
        println!("COLLECTION_ADVANCE decoder_failures={rejected} recovered=true");
        ensure!(app.summary()["playbackUrl"]==link,"playback link changed during collection recovery");
        app.request("POST",&format!("/api/collections/{primary}/clear"),json!({})).await?;
        assert_eq!(app.summary()["currentId"],last);
        app.request("POST",&format!("/api/collections/{other}/clear"),json!({})).await?;
        wait("active collection cleared",Box::new(|s|s["running"]!=true)).await?;
        assert!(app.0.playlist.lock().unwrap().is_none());
        app.recover_failed_successor(missing).await;
        tokio::time::sleep(Duration::from_millis(450)).await;
        assert_ne!(app.summary()["running"],true);

        // Re-selecting a broken source must not lose the old clip's prepared
        // successor. Exercise a missing file and one that reaches FFmpeg.
        let broken=dir.path().join("broken selection.mp4");
        fs::copy(&a,&broken)?;
        fs::copy(&a,&gone)?;
        app.request("POST","/api/queue/local",json!({"paths":[a,b,broken,gone]})).await?;
        let queue=app.library().queue();
        ensure!(queue.len()==4,"Missing manual selection fixture clips");
        let playing=queue[0]["id"].as_str().context("first selection")?.to_owned();
        let successor=queue[1]["id"].as_str().context("prepared selection")?.to_owned();
        let invalid=queue[2]["id"].as_str().context("broken selection")?.to_owned();
        let absent=queue[3]["id"].as_str().context("missing selection")?.to_owned();
        app.request("POST","/api/start/queue",json!({"id":playing})).await?;
        let scheduler=app.clone();
        let active=playing.clone();
        let prepared=successor.clone();
        wait("confirmed preload before manual jump",Box::new(move|s|{
            s["currentId"]==active && s["playback"]["busy"]==false
                && scheduler.0.playlist.lock().unwrap().as_ref()
                    .is_some_and(|intent|intent.prepared.as_deref()==Some(prepared.as_str()))
        })).await?;
        fs::rename(&gone,dir.path().join("absent selection.mp4"))?;
        let jump=|id:&str|app.request("POST","/api/playback",json!({"action":"jump","id":id}));
        assert!(jump(&absent).await.is_err());
        let scheduler=app.clone();
        let prepared=successor.clone();
        wait("preload restored after rejected selection",Box::new(move|_|{
            scheduler.0.playlist.lock().unwrap().as_ref()
                .is_some_and(|intent|intent.prepared.as_deref()==Some(prepared.as_str()))
        })).await?;
        fs::write(&broken,b"invalid media after probing")?;
        let mut events=app.engine().subscribe();
        jump(&invalid).await?;
        tokio::time::timeout(Duration::from_secs(5),async{
            loop{
                if matches!(events.recv().await?,Event::Failed(id,_) if id==invalid){break;}
            }
            Ok::<_,anyhow::Error>(())
        }).await.context("Broken manual selection did not fail in the media actor")??;
        let active=playing.clone();
        wait("previous clip stays on air after rejected IDR",Box::new(move|s|{
            s["currentId"]==active && s["playback"]["busy"]==false
        })).await?;
        wait("original successor takes over",Box::new(move|s|{
            s["currentId"]==successor && s["playback"]["busy"]==false
        })).await?;
        ensure!(app.summary()["playbackUrl"]==link,"playback link changed after failure to open a manual selection");
        app.shutdown().await;
        println!("COLLECTION paused switch, lost preload, rejected manual jumps, next playable source with same link, inactive clear, active clear, no restart");
        Ok(())
    }
}
