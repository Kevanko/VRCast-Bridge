//! Opt-in visual test driver. It is not in the distributed binary. A test
//! sequence uses normal UI actions and the actual window, never a saved frame.
use crate::{Bridge,model::Ui,painting::Frame};
use gpui::{Context,Window,px,size};
use serde_json::{Value,json};
use std::io::{BufRead,Write};

pub struct Probe{
    requests:async_channel::Receiver<Value>,
    pending:Option<(String,u32,u32,u8)>,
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
        Self{requests:rx,pending:None}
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
                    if w.viewport_size()!=desired {w.resize(desired);}
                    if cmd["keep"]!=true{
                        v.ui=Ui::default();
                        v.inputs.clear();
                        let status=serde_json::from_str(include_str!("../qa/idle.json")).unwrap();
                        v.ui.on_status(status);
                        v.ui.animation_ms=Some(cmd["ms"].as_f64().unwrap_or(250.) as f32);
                        for action in cmd["actions"].as_array().into_iter().flatten().filter_map(Value::as_str){
                            v.activate(action,w,cx);
                        }
                    }
                    v.probe.as_mut().unwrap().pending=Some((stem,width,height,0));
                    cx.notify();
                });
            });
        }).detach();
    }

    pub fn probe_frame(&mut self,frame:&Frame,w:&mut Window,cx:&mut Context<Self>){
        let Some(probe)=self.probe.as_mut()else{return};
        let Some((stem,width,height,attempt))=probe.pending.take()else{return};
        if attempt<1 || (attempt<12 && (frame.window.w!=width as f32 || frame.window.h!=height as f32)){
            probe.pending=Some((stem,width,height,attempt+1));
            w.request_animation_frame();
            return;
        }
        let marks:std::collections::BTreeMap<_,_>=frame.marks.iter().map(|(k,r)|(k,[r.x,r.y,r.w,r.h])).collect();
        let data=json!({"name":stem,"rects":marks,"theme":self.ui.prefs.theme,
            "focus":self.ui.focus,"section":self.ui.section,"panel":format!("{:?}",self.ui.panel),
            "tab":format!("{:?}",self.ui.tab),"dpi":w.scale_factor()});
        cx.on_next_frame(w,move|v,w,cx|{
            println!("VRCAST_FRAME {data}");
            let _=std::io::stdout().flush();
            v.next_case(w,cx);
        });
    }
}
