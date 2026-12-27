//! Native installation surface. No data directory, background service or
//! link is opened by the installer before the user chooses the destination.
use crate::{Bridge,edit::Edit,geometry::rect,painting::{Frame,Role}};
use gpui::{Context,PathPromptOptions,Window,rgb};
use std::path::PathBuf;
use vrcast_bridge::update;

pub struct Setup{
    update:bool,
    desktop:bool,
    menu:bool,
    text:String,
    progress:Option<(u64,u64)>,
    failed:bool,
    warnings:Vec<String>,
}

impl Setup{
    pub fn new(info:&update::Setup)->Self{
        let text=if info.installed{"Программа уже установлена — обновлю её на месте.".into()}
        else{
            let mb=std::env::current_exe().ok().and_then(|path|path.metadata().ok())
                .map(|file|file.len().saturating_mul(2).div_ceil(1<<20)).unwrap_or(60);
            format!("Программа займёт около {mb} МБ.")
        };
        Self{update:info.installed,desktop:true,menu:true,text,progress:None,failed:false,warnings:Vec::new()}
    }
    pub fn busy(&self)->bool{self.progress.is_some()}

    #[cfg(feature="qa")]
    pub fn probe(&self)->serde_json::Value{
        serde_json::json!({"desktop":self.desktop,"menu":self.menu,"busy":self.busy(),"failed":self.failed})
    }
}

impl Bridge{
    pub fn setup_frame(&mut self,w:&Window)->Frame{
        let mut f=Frame::new(w,"night","",1.);
        let state=self.setup.as_ref().unwrap();
        let ink=rgb(0xf4f1ff);
        let dark=rgb(0x000000);
        let enabled=!state.busy();
        f.font=if cfg!(windows){"Segoe UI"}else{"Golos Text"};
        f.fill(f.window,0.,rgb(0x0e0c18));
        f.hover=self.ui.hover.clone();
        f.feedback=self.controls.current();
        f.focus=self.ui.focus.clone();
        f.keyboard=self.ui.keyboard;
        f.text(rect(20.,20.,480.,24.),"VRCast Bridge",16.,700.,ink);
        if !state.warnings.is_empty(){
            // The payload is running. Repeating the installation cannot
            // repair a read-only shortcut location or a profile warning.
            f.text(rect(20.,52.,480.,24.),"Программа установлена и запущена.",14.,600.,ink);
            for (i,warn) in state.warnings.iter().take(3).enumerate(){
                let area=rect(20.,84.+i as f32*40.,480.,38.);
                f.hit(&format!("installWarning{i}"),area,Role::Block,true,warn);
                f.paragraph(area,warn,12.,400.,17.,rgb(0xffda97),false);
            }
            let close=rect(380.,216.,120.,34.);
            f.hit("installNow",close,Role::Button,true,"");
            f.plate(close,2.,rgb(0xe5f1fb),1.,rgb(0x0078d7));
            f.center(close,"Закрыть",12.,400.,dark);
            return f;
        }
        f.text(rect(20.,50.,480.,20.),"Куда установить:",12.,400.,ink);
        let field=rect(20.,76.,380.,26.);
        f.hit("installFolder",field,Role::Input,enabled,"");
        f.plate(field,0.,if enabled{rgb(0xffffff)}else{rgb(0xededed)},1.,if f.focus=="installFolder"{rgb(0x0078d7)}else{rgb(0x7a7a7a)});
        let input=self.inputs.entry("installFolder".into()).or_default();
        let prev=f.clip;
        f.clip=field.inset(3.,1.);
        let line=f.line(&input.value,f.font,12.,400.,dark);
        let active=enabled && self.ui.focus=="installFolder";
        let x=f32::from(line.x_for_index(input.caret));
        if active{
            input.offset=input.offset.min(x).max(x-372.).max(0.);
            let left=f32::from(line.x_for_index(input.anchor));
            f.fill(field.at(3.+left.min(x)-input.offset,5.,(left-x).abs().max(1.),16.),0.,
                if x==left{dark}else{rgb(0x99ccff)});
        }
        f.edit(field.offset(3.-input.offset,0.),line);
        if !active{f.edit_line=None;}
        f.clip=prev;
        // The folder and its Browse button are adjacent in WinForms' tab
        // order. Register both before the optional shortcut checkboxes.
        let browse=rect(408.,75.,92.,28.);
        let submit=rect(380.,216.,120.,34.);
        f.hit("installBrowse",browse,Role::Button,enabled,"");
        for (id,label,y,selected) in [("installDesktop","Создать ярлык на рабочем столе",118.,state.desktop),
            ("installMenu","Добавить в меню «Пуск»",144.,state.menu)]{
            let row=rect(20.,y,480.,24.);
            f.hit(id,row,Role::Button,enabled,"");
            let check=row.left(13.).square(13.);
            f.plate(check,2.,if selected{rgb(0x0078d7)}else{rgb(0xffffff)},1.,rgb(0x797979));
            if selected{f.icon(check,"check",12.,rgb(0xffffff));}
            f.text(row.skip(17.),label,12.,400.,ink);
        }
        f.text(rect(20.,186.,480.,20.),&state.text,12.,400.,if state.failed{rgb(0xff9baf)}else{ink});
        if let Some((bytes,total))=state.progress{
            let bar=rect(20.,208.,340.,12.);
            f.fill(bar,0.,rgb(0xededed));
            f.fill(bar.left(bar.w*(bytes as f32/total.max(1) as f32).clamp(0.,1.)),0.,rgb(0x06b025));
        }
        f.hit("installNow",submit,Role::Button,enabled,"");
        for (id,area,label) in [
            ("installBrowse",browse,"Обзор…"),
            ("installNow",submit,if state.update{"Обновить"}else{"Установить"}),
        ]{
            let hot=enabled && (f.hover==id||f.focus==id);
            f.plate(area,2.,if hot{rgb(0xe5f1fb)}else{rgb(0xe1e1e1)},1.,
                if hot||id=="installNow"{rgb(0x0078d7)}else{rgb(0xadadad)});
            f.center(area,label,12.,400.,if enabled{dark}else{rgb(0x7a7a7a)});
        }
        f
    }

    pub fn setup_action(&mut self,id:&str,cx:&mut Context<Self>){
        let Some(state)=self.setup.as_mut()else{return};
        if state.busy(){return;}
        if !state.warnings.is_empty(){
            if id=="installNow"{cx.quit();}
            return;
        }
        match id{
            "installDesktop"=>state.desktop=!state.desktop,
            "installMenu"=>state.menu=!state.menu,
            "installBrowse"=>{
                let picker=cx.prompt_for_paths(PathPromptOptions{
                    files:false,directories:true,multiple:false,prompt:Some("Выбрать".into()),
                });
                cx.spawn(async move|weak,cx|{
                    let Ok(Ok(Some(paths)))=picker.await else{return};
                    let Some(parent)=paths.first()else{return};
                    let path=parent.join("VRCast Bridge");
                    let _=weak.update(cx,|v,cx|{
                        if v.setup.as_ref().is_none_or(Setup::busy){return;}
                        v.inputs.insert("installFolder".into(),Edit::from(path.to_string_lossy().into_owned()));
                        cx.notify();
                    });
                }).detach();
            }
            "installNow"=>{
                state.failed=false;
                state.text="Копирую программу…".into();
                state.progress=Some((0,1));
                self.ui.focus.clear();
                let (desktop,menu)=(state.desktop,state.menu);
                let folder=PathBuf::from(self.value("installFolder"));
                let (tx,rx)=async_channel::bounded(1);
                let job=cx.background_executor().spawn(async move{
                    update::install_report(folder,desktop,menu,move|n,total|{let _=tx.force_send((n,total));})
                });
                cx.spawn(async move|weak,cx|{
                    while let Ok((n,total))=rx.recv().await{
                        let _=weak.update(cx,|v,cx|{
                            if let Some(s)=v.setup.as_mut(){
                                s.progress=Some((n,total));
                                s.text=if n>=total{"Готово. Запускаю программу…".into()}
                                    else{format!("Копирую программу — {} МБ из {} МБ",n>>20,total>>20)};
                                cx.notify();
                            }
                        });
                    }
                    let outcome=job.await;
                    let _=weak.update(cx,|v,cx|{
                        let Some(s)=v.setup.as_mut() else{return};
                        s.progress=None;
                        match outcome{
                            Ok(report) if report.warnings.is_empty()=>{cx.quit();return;}
                            Ok(report)=>{
                                s.warnings=report.warnings;
                                v.ui.focus="installNow".into();
                            }
                            Err(error)=>{
                                s.failed=true;
                                s.text=format!("Не удалось установить: {error}");
                            }
                        }
                        cx.notify();
                    });
                }).detach();
            }
            _=>{}
        }
        cx.notify();
    }
}
