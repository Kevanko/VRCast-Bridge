//! Opt-in visual test driver. It is not in the distributed binary. A test
//! sequence uses normal UI actions and the actual window, never a saved frame.
use crate::{Bridge,model::Ui,painting::Frame};
use gpui::{Context,Window,px,size};
use serde_json::{Value,json};
use std::io::{BufRead,Write};

const EDIT_WORDS:&str="Кино 👩‍🚀 се\u{301}рия";
const EDIT_LAST_WORD:&str="се\u{301}рия";
const EDIT_LONG_PREFIX:&str=concat!("https://example.invalid/",
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "/");
const EDIT_LONG_WORD:&str="tailcheck";

pub fn require_disposable_profile()->anyhow::Result<()>{
    use std::{env,path::PathBuf};
    anyhow::ensure!(env::var("GITHUB_ACTIONS").as_deref()==Ok("true")
        && env::var("RUNNER_ENVIRONMENT").as_deref()==Ok("github-hosted")
        && env::var("VRCAST_OFFLINE").as_deref()==Ok("1"),"A hosted offline runner is required.");
    let profile=PathBuf::from(env::var("VRCAST_DATA_DIR")?).canonicalize()?;
    let temp=PathBuf::from(env::var("RUNNER_TEMP")?).canonicalize()?;
    anyhow::ensure!(profile.starts_with(temp) && profile.ends_with("vrcast-ui-profile"),"Expected disposable profile.");
    Ok(())
}

pub struct Probe{
    requests:async_channel::Receiver<Value>,
    pending:Option<(String,u32,u32,u8)>,
    renders:u64,
    pub updates:u64,
    pub pointer_time:Option<f32>,
}
impl Probe{
    pub fn new()->Self{
        let (tx,rx)=async_channel::bounded(1);
        std::thread::spawn(move||{
            for line in std::io::stdin().lock().lines().map_while(Result::ok){
                let Ok(cmd)=serde_json::from_str::<Value>(&line)else{break};
                if tx.send_blocking(cmd).is_err(){break;}
            }
        });
        Self{requests:rx,pending:None,renders:0,updates:0,pointer_time:None}
    }
}
impl Bridge{
    pub fn next_case(&mut self,w:&mut Window,cx:&mut Context<Self>){
        let Some(probe)=self.probe.as_ref()else{return};
        let rx=probe.requests.clone();
        cx.spawn_in(w,async move |view,cx|{
            let next=rx.recv().await;
            let _=cx.update(|w,cx|{
                let _=view.update(cx,|v,cx|{
                    let Ok(cmd)=next else{w.remove_window();return;};
                    let width=cmd["w"].as_u64().unwrap_or(1180) as u32;
                    let height=cmd["h"].as_u64().unwrap_or(760) as u32;
                    let stem=cmd["stem"].as_str().unwrap_or("idle").to_owned();
                    let desired=size(px(width as f32),px(height as f32));
                    if width>0 && height>0 && v.setup.is_none() && w.viewport_size()!=desired {w.resize(desired);}
                    if v.desktop.is_some(){
                        if let Some(i)=cmd["paste_example"].as_u64().filter(|n|*n<=24){
                            let text=format!("  HtTp://127.0.0.1:9/track-{i}.m3u8\r\n");
                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
                        }
                        let edit_fixture=match cmd["edit_fixture"].as_str(){
                            Some("words")=>Some(EDIT_WORDS.to_owned()),
                            Some("link-one")=>Some("https://www.youtube.com/watch?v=vrcTest001a".to_owned()),
                            Some("link-two")=>Some("https://music.youtube.com/watch?v=vrcTest002b".to_owned()),
                            Some("link-list")=>Some("https://www.youtube.com/watch?v=vrcTest002b&list=PLvrcSynthetic".to_owned()),
                            Some("link-audio")=>Some("https://youtu.be/vrcTest003c".to_owned()),
                            Some("link-expired")=>Some("https://www.youtube.com/watch?v=vrcTest004d".to_owned()),
                            Some("long")=>Some(format!("{EDIT_LONG_PREFIX}{EDIT_LONG_WORD}")),
                            Some("clear")=>Some(String::new()),
                            _=>None,
                        };
                        if let Some(text)=edit_fixture{
                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
                        }
                        if cmd["import_test_clip"]==true{
                            let dir=vrcast_bridge::library::default_data_dir();
                            v.request("POST","/api/queue/local",json!({"paths":[dir.join("clip.mp4"),dir.join("next.mp4")]}));
                        }
                    }else if cmd["keep"]==true && cmd["status_event"].is_object(){
                        // Exercise the same live update path with a preserved
                        // first-run view. Only the offline visual probe can
                        // supply a synthetic status.
                        v.ui.on_status(cmd["status_event"].clone());
                        v.ui.offer_update();
                    }else if cmd["keep"]!=true{
                        v.ui=Ui::initial();
                        v.checks.fixture(&cmd["fixture"]["check"]);
                        v.inputs.clear();
                        let fixture=&cmd["fixture"];
                        let status=if fixture["status"].is_object(){fixture["status"].clone()}
                            else{serde_json::from_str(include_str!("../qa/idle.json")).unwrap()};
                        v.ui.prefs.lang=fixture["lang"].as_str().unwrap_or("ru").into();
                        v.ui.prefs.theme=status["config"]["theme"].as_str().unwrap_or("midnight").into();
                        v.ui.prefs.font=status["config"]["uiFont"].as_str().unwrap_or_default().into();
                        v.ui.prefs.scale=status["config"]["uiScale"].as_f64().unwrap_or(1.) as f32;
                        v.ui.prefs.ambient=fixture["ambient"]==true;
                        v.ui.data["tracks"]=fixture["tracks"].clone();
                        v.ui.on_status(status);
                        v.phone.fixture(&mut v.ui,&fixture["pairing"]);
                        v.ui.sources=fixture["sources"].clone();
                        let time=cmd["ms"].as_f64().unwrap_or(250.) as f32;
                        let pointer=fixture["pointer"].as_str().unwrap_or_default();
                        v.probe.as_mut().unwrap().pointer_time=(!pointer.is_empty()).then_some(time);
                        v.ui.animation_ms=Some(if pointer.is_empty(){time}else{250.});
                        for action in cmd["actions"].as_array().into_iter().flatten().filter_map(Value::as_str){
                            v.activate(action,w,cx);
                        }
                        if fixture["closing"]==true {
                            v.ui.animation_ms=None;
                            v.ui.close();
                            v.ui.animation_ms=Some(time);
                        }
                        v.ui.hover=pointer.to_owned();
                        if fixture["press"]==true {v.ui.pressed=pointer.to_owned();}
                    }
                    v.probe.as_mut().unwrap().pending=Some((stem,width,height,0));
                    cx.notify();
                });
            });
        }).detach();
    }

    pub fn probe_frame(&mut self,frame:&Frame,w:&mut Window,cx:&mut Context<Self>){
        let queue_dragging=self.dragging_queue_row().is_some();
        let Some(probe)=self.probe.as_mut()else{return};
        probe.renders+=1;
        let Some((stem,width,height,attempt))=probe.pending.take()else{return};
        if attempt<1 || (width>0 && height>0 && attempt<12 && (frame.window.w!=width as f32 || frame.window.h!=height as f32)){
            probe.pending=Some((stem,width,height,attempt+1));
            w.request_animation_frame();
            return;
        }
        let mut marks:std::collections::BTreeMap<_,_>=frame.marks.iter().map(|(k,r)|{
            // In a visual comparison the row includes its expanded tracks.
            // In the interactive probe only the row itself selects a file.
            // The center of an expanded outline can be a subtitle selector.
            let r=if self.desktop.is_some() && k.starts_with("item:"){
                self.hits.iter().find(|h|h.id==*k).map_or(r,|h|&h.area)
            }else{r};
            (k.as_str(),[r.x,r.y,r.w,r.h])
        }).collect();
        let s=&self.ui.status;
        let groups=s["collections"]["collections"].as_array().map(Vec::as_slice).unwrap_or_default();
        let active=groups.iter().find(|row|row["id"]==s["collections"]["active"]);
        // Never expose clipboard text to the probe. Check equality only in a
        // disposable profile after starting the local synthetic stream.
        let copied=self.desktop.is_some() && self.ui.running() && !self.ui.link().is_empty()
            && cx.read_from_clipboard().and_then(|item|item.text()).as_deref()==Some(self.ui.link());
        #[cfg(windows)]
        let icon=self.tray.as_ref().is_some_and(|t|t.icon_present());
        #[cfg(not(windows))]
        let icon=false;
        let mut info=json!({"running":self.ui.running(),"ready":self.ui.ready(),"busy":self.ui.busy,
            "collectionCount":groups.len(),"collectionBusy":self.ui.data["collBusy"]==true,
            "testName":active.is_some_and(|row|row["name"]=="123"),
            "renamed":active.is_some_and(|row|row["name"]=="456"),
            "editingCollection":self.ui.data["collEdit"].is_string(),
            "cacheLimit":self.ui.config()["cacheLimitGb"],"mediaVolume":self.ui.config()["mediaVolume"],
            "renders":probe.renders,"updates":probe.updates,"software":self.software,
            "linkVerified":self.checks.passed(),"checking":self.checks.pending(),"linkCopied":copied,
            "logLevel":s["logs"]["level"],"logCount":s["logs"]["entries"].as_array().map(Vec::len),
            "queue":self.ui.queue().len(),"frame":self.preview.is_some(),"preview":self.ui.prefs.preview,
            "hasLocal":!self.ui.local_preview.is_empty(),"paused":s["playback"]["paused"],
            "track":self.ui.data["tracks"]["audioTrack"],"subtitles":self.ui.data["tracks"]["subtitle"]["kind"],
            "subStyle":self.ui.data["tracks"]["subStyle"],"art":self.pictures.len(),
            "tracksPending":self.ui.data["trackSaving"]==true,
            "elapsed":s["progress"]["elapsed"],"height":self.ui.quality().height,
            "kbps":self.ui.quality().kbps,"fps":self.ui.quality().fps,"profile":s["performance"]["outputProfile"],
            "current":self.ui.queue().iter().position(|q|q["id"]==s["currentId"]),
            "active":w.is_window_active(),"visible":w.is_visible(),
            "pending":!self.ui.pending_config.is_null() || self.ui.port_change.is_some(),
            "error":self.ui.notification.as_ref().is_some_and(|n|n.1),"startup":s["appVersion"].is_string()});
        info["subtitleBadges"]=json!(self.track_labels.len());
        info["queueOrder"]=json!(self.ui.queue().iter().take(32).map(|row|&row["id"]).collect::<Vec<_>>());
        info["queueScroll"]=json!(self.ui.scroll.get("queueScroll").copied().unwrap_or_default());
        info["queueEnd"]=json!(self.scroll_limits.get("queueScroll").copied().unwrap_or_default());
        info["queueDragging"]=json!(queue_dragging);
        info["trayAttached"]=json!(self.tray.is_some());
        if let Some(setup)=self.setup.as_ref(){
            info["setup"]=setup.probe();
            info["viewport"]=json!([frame.window.w,frame.window.h]);
        }
        info["ambient"]=json!(self.ui.prefs.ambient);
        info["reduced"]=json!(cx.reduce_motion());
        info["meter"]=json!(self.desktop.as_ref().is_some_and(|d|d.view.borrow().meter));
        info["energy"]=json!(self.desktop.as_ref().map_or(0,|d|*d.energy.borrow()));
        info["localReady"]=s["localPreview"]["ready"].clone();
        info["localVideo"]=s["localPreview"]["hasVideo"].clone();
        info["localDecodeFailure"]=s["localPreview"]["decodeFailure"].clone();
        info["localIndex"]=json!(self.ui.queue().iter().position(|q|q["id"]==self.ui.local_preview));
        info["selectedIndex"]=json!(self.ui.queue().iter().position(|q|q["id"]==self.ui.selected));
        info["previewError"]=json!(s["previewError"].is_string());
        info["capturePreview"]=s["capturePreview"].clone();
        info["sourceRequest"]=self.source_revision.into();
        info["sourceReply"]=self.ui.data["appliedSources"].clone();
        info["trayIcon"]=json!(icon);
        info["closeToTray"]=self.ui.config()["closeToTray"].clone();
        info["encoderChoice"]=self.ui.config()["encoderMode"].clone();
        info["sourceKind"]=s["activeKind"].clone();
        info["opening"]=s["playback"]["busy"].clone();
        info["adding"]=json!(self.ui.data["adding"]==true);
        info["failedSource"]=json!(s["stream"]["error"].as_str().is_some_and(|s|!s.is_empty()));
        info["queueIssue"]=s["stream"]["queueIssue"].clone();
        info["captureAudio"]=self.ui.config()["audioMode"].clone();
        info["hwEncoder"]=s["performance"]["hardware"].clone();
        info["encoder"]=s["performance"]["encoder"].clone();
        info["manualRestarts"]=s["performance"]["quality"]["manualRestarts"].clone();
        info["handoffs"]=s["performance"]["quality"]["handoffApplied"].clone();
        info["edgeLagSec"]=s["performance"]["edgeLagSec"].clone();
        info["replacing"]=s["playback"]["busy"].clone();
        info["loopMode"]=s["playback"]["loopMode"].clone();
        info["playbackSpeed"]=s["playback"]["speed"].clone();
        info["font"]=json!(self.ui.prefs.font);
        if self.desktop.is_some() && self.ui.section=="setDisk" {
            let root=self.ui.config()["cacheRoot"].as_str().unwrap_or_default();
            let choices=crate::choices::cache_options(&self.ui);
            let label=crate::choices::cache_label(&self.ui);
            let test=std::env::var("VRCAST_QA_DRIVE").unwrap_or_default();
            info["storage"]=json!({
                "default":root.is_empty(),
                "label":!label.is_empty() && choices.iter().any(|c|c["label"]==label && c["patch"]["cacheRoot"]==root),
                "testChoice":choices.iter().position(|c|!test.is_empty() && c["patch"]["cacheRoot"]==test),
                "selected":!test.is_empty() && root==test && s["cache"]["root"]==test
            });
        }
        if self.desktop.is_some() && let Some(edit)=self.inputs.get("heroUrl").filter(|edit|!edit.secret){
            // Report only matches against the known fixture. The input and
            // clipboard contents themselves never enter diagnostic output.
            let selected=edit.value.get(edit.selection());
            let suffix=edit.value.strip_prefix(EDIT_LONG_PREFIX);
            info["editFixture"]=json!({"empty":edit.value.is_empty(),"words":edit.value==EDIT_WORDS,
                "lastWord":selected==Some(EDIT_LAST_WORD),"wordRemoved":edit.value=="Кино 👩‍🚀 ",
                "emojiRemoved":edit.value=="Кино ","longWord":selected==Some(EDIT_LONG_WORD),
                "longWordRemoved":suffix==Some(""),"cursorStart":edit.caret==0 && edit.anchor==0});
            if self.ui.focus=="heroUrl" && edit.offset>0. && suffix==Some(EDIT_LONG_WORD)
                && let Some((r,line))=self.edit_line.as_ref(){
                let left=f32::from(line.x_for_index(EDIT_LONG_PREFIX.len()));
                let right=f32::from(line.width);
                marks.insert("editProbeWord",[r.x+left,r.y,right-left,r.h]);
            }
        }
        if width==0 && height==0 {
            if self.desktop.is_none(){
                info["updateSnoozed"]=json!(self.ui.prefs.snooze_until>chrono::Utc::now().timestamp());
                info["updateSkipped"]=json!(self.ui.prefs.skip_version==self.ui.status["update"]["version"].as_str().unwrap_or("-"));
            }
            info["hits"]=Value::Array(self.hits.iter().filter(|h|h.area.visible()).map(|h|{
                let r=h.area;
                json!([h.id,r.x,r.y,r.w,r.h,h.enabled])
            }).collect());
        }
        if self.desktop.is_none() && stem=="idle" {
            // Same short, fixed sample as the browser reference. Do not
            // collect text, inputs or glyph IDs from any user-facing row.
            info["typeMetrics"]=json!((10..=18).map(|size|{
                let line=frame.line("Ящик 146",frame.font,size as f32,400.,frame.palette.text);
                [size as f32,f32::from(line.ascent),f32::from(line.descent)]
            }).collect::<Vec<_>>());
        }
        let data=json!({"name":stem,"rects":marks,"theme":self.ui.prefs.theme,"state":info,
            "focus":self.ui.focus,"section":self.ui.section,"panel":format!("{:?}",self.ui.panel),
            "tab":format!("{:?}",self.ui.tab),"dpi":w.scale_factor()});
        cx.on_next_frame(w,move|v,w,cx|{
            println!("VRCAST_FRAME {data}");
            let _=std::io::stdout().flush();
            v.next_case(w,cx);
        });
    }
}
