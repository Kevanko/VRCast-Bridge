#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod ambient;
mod artwork;
mod choices;
mod collections_ui;
mod desktop;
mod dialogs;
mod bridge_io;
mod edit;
mod events;
mod geometry;
mod language;
mod links;
mod media_ui;
mod menus;
mod motion;
mod painting;
mod phone_panel;
mod secondary;
mod settings;
mod setup;
mod shell;
mod tray;
mod tracks;
#[cfg(feature="qa")]
mod probe;

use gpui::{
    App, Context, ElementInputHandler, FocusHandle, MouseButton, QuitMode, RenderImage,
    ShapedLine, TitlebarOptions, Window, WindowOptions, canvas, div, prelude::*, px, size,
};
use std::{collections::BTreeMap, sync::Arc, time::Instant};
use serde_json::json;
use vrcast_bridge::model::{self,Panel,Ui};
use painting::{Hit,Role};

fn software_renderer(specs:Option<gpui::GpuSpecs>)->bool{
    specs.is_none_or(|gpu| {
        if gpu.is_software_emulated {return true;}
        // A remote or Hyper-V display can have a DXGI display adapter that
        // does not advertise DXGI_ADAPTER_FLAG_SOFTWARE but still uses WARP.
        let name=gpu.device_name.to_ascii_lowercase();
        ["microsoft basic render driver","microsoft basic display adapter",
            "microsoft hyper-v video","microsoft remote display adapter",
            "llvmpipe","swiftshader"].iter().any(|adapter|name.contains(adapter))
    })
}

struct Bridge {
    ui:Ui,
    software:bool,
    ambient:ambient::Ambient,
    controls:motion::Controls,
    checks:links::Checks,
    phone:phone_panel::PhonePanel,
    handle:FocusHandle,
    hits:Vec<Hit>,
    inputs:BTreeMap<String,edit::Edit>,
    edit_line:Option<(geometry::Rect,ShapedLine)>,
    scroll_limits:BTreeMap<String,f32>,
    queue_drag:Option<events::QueueDrag>,
    queue_scroll_task:Option<gpui::Task<()>>,
    brand:Option<Arc<RenderImage>>,
    preview:Option<Arc<RenderImage>>,
    pictures:BTreeMap<String,Arc<RenderImage>>,
    track_labels:BTreeMap<String,String>,
    subtitle_scan:tracks::BadgeScan,
    window_icons:BTreeMap<String,Arc<RenderImage>>,
    source_revision:u64,
    windows_revision:u64,
    started:Instant,
    desktop:Option<desktop::Desktop>,
    tray:Option<tray::Tray>,
    setup:Option<setup::Setup>,
    notice_timer:Option<Instant>,
    tooltip:Option<Instant>,
    #[cfg(feature="qa")]
    probe:Option<probe::Probe>,
}

impl Bridge {
    fn new(window:&mut Window,cx:&mut Context<Self>,desktop:Option<desktop::Desktop>,install:Option<vrcast_bridge::update::Setup>)->Self{
        let handle=cx.focus_handle();
        window.focus(&handle,cx);
        let tray=desktop.as_ref().and_then(|d|tray::Tray::attach(window,cx,d.tray.clone()));
        let mut bridge=Self{
            software:software_renderer(window.gpu_specs()),
            ambient:Default::default(),
            controls:Default::default(),
            checks:Default::default(),
            phone:Default::default(),
            ui:Ui::default(),handle,hits:vec![],inputs:BTreeMap::new(),edit_line:None,
            scroll_limits:BTreeMap::new(),preview:None,pictures:BTreeMap::new(),track_labels:BTreeMap::new(),started:Instant::now(),
            queue_drag:None,queue_scroll_task:None,
            brand:artwork::brand(cx),
            subtitle_scan:Default::default(),
            window_icons:BTreeMap::new(),source_revision:0,windows_revision:0,
            desktop,tray,setup:install.as_ref().map(setup::Setup::new),notice_timer:None,tooltip:None,
            #[cfg(feature="qa")]
            probe:None,
        };
        bridge.ui.on_status(json!({"config":{},"queue":[],"running":false}));
        if let Some(setup)=install{
            bridge.inputs.insert("installFolder".into(),edit::Edit::from(setup.folder.to_string_lossy().into_owned()));
            let weak=cx.weak_entity();
            window.on_window_should_close(cx,move|_,cx|{
                weak.upgrade().is_none_or(|v|!v.read(cx).setup.as_ref().is_some_and(setup::Setup::busy))
            });
        }
        bridge.listen(window,cx);
        #[cfg(feature="qa")]
        if std::env::args().any(|arg|matches!(arg.as_str(),"--visual-probe"|"--pipeline-probe"|"--setup-probe")){
            bridge.probe=Some(probe::Probe::new());
            bridge.next_case(window,cx);
        }
        bridge
    }
}

impl Render for Bridge {
    fn render(&mut self, window:&mut Window, cx:&mut Context<Self>) -> impl IntoElement {
        if self.queue_drag.as_ref().is_some_and(|drag|!window.is_window_active() || !self.queue_drag_valid(drag)){
            self.cancel_queue_drag();
        }
        let ms=self.ui.panel_elapsed();
        if self.ui.closing && (ms>=140. || cx.reduce_motion()){self.ui.finish_close();}
        let animate=self.ui.panel!=Panel::None && ms<if self.ui.closing{140.}else if self.ui.panel.dialog(){180.}else{140.};
        let waiting=self.desktop.is_some() && self.ui.shared_queue.is_none();
        let starting=waiting && self.ui.data["startupError"].is_null();
        let is_button=|id:&str|self.ui.animation_ms.is_some() || (!id.is_empty() && self.hits.iter().any(|hit|
            hit.id==id && hit.enabled && matches!(hit.role,Role::Button|Role::Row)));
        let hover=if is_button(&self.ui.hover){&self.ui.hover[..]}else{""};
        let press=if is_button(&self.ui.pressed){&self.ui.pressed[..]}else{""};
        let frame_time=self.ui.animation_ms;
        #[cfg(feature="qa")]
        let frame_time=self.probe.as_ref().and_then(|p|p.pointer_time).or(frame_time);
        let buttons=self.controls.tick(hover,press,Instant::now(),cx.reduce_motion(),frame_time);
        if window.is_visible() && self.ui.animation_ms.is_none() && !cx.reduce_motion() && (animate || starting || buttons) {
            window.request_animation_frame();
        }
        self.push_view(window,cx);
        self.update_ambient(window,cx);
        self.watch_tracks();
        let mut frame=if self.setup.is_some(){self.setup_frame(window)}
            else if waiting{self.startup_frame(window,cx.reduce_motion())}
            else{self.compose(window,cx)};
        self.visible_pictures(std::mem::take(&mut frame.pictures),cx);
        if window.is_visible() && self.queue_drag.is_none(){
            self.scan_subtitles(&frame.subtitle_rows);
        }
        self.hits=std::mem::take(&mut frame.hits);
        // A collapsed group or a larger window can remove the content that
        // used to occupy the current scroll position. Repaint once at the
        // new end instead of waiting for an unrelated input event.
        for id in ["panelScroll","screenScroll"]{
            if let Some(at)=self.ui.scroll.get_mut(id) && let Some(max)=self.scroll_limits.get(id)
                && *at>*max && self.hits.iter().any(|h|h.id==id && h.role==Role::Scroll){
                *at=*max;
                cx.notify();
            }
        }
        self.edit_line=frame.edit_line.take();
        let cursor=self.hits.iter().rev().find(|h|h.id==self.ui.hover && h.enabled)
            .map_or(gpui::CursorStyle::Arrow,|h|match h.role{
                Role::Input=>gpui::CursorStyle::IBeam,
                Role::Button|Role::Slider|Role::Row=>gpui::CursorStyle::PointingHand,
                _=>gpui::CursorStyle::Arrow,
            });
        let input=self.edit_line.as_ref().map(|(r,_)|(r.bounds(),self.handle.clone(),cx.entity()));
        let pointer_owner=cx.weak_entity();
        #[cfg(feature="qa")]
        self.probe_frame(&frame,window,cx);
        div().size_full().track_focus(&self.handle).cursor(cursor)
            .on_mouse_move(cx.listener(Self::mouse_move))
            .on_mouse_down(MouseButton::Left,cx.listener(Self::mouse_down))
            .on_mouse_up(MouseButton::Left,cx.listener(Self::mouse_up))
            .on_mouse_up_out(MouseButton::Left,cx.listener(Self::mouse_up))
            .on_scroll(cx.listener(Self::scroll))
            .on_key_down(cx.listener(Self::key_down))
            .on_drop(cx.listener(Self::files_dropped))
            .child(canvas(|_,_,_|(),move |_,_,window,cx|{
                window.on_mouse_event(move |_:&gpui::MouseExitEvent,phase,_,cx|{
                    if phase.bubble(){
                        let _=pointer_owner.update(cx,|view,cx|{
                            if view.cancel_queue_drag(){cx.notify();}
                        });
                    }
                });
                if let Some((r,focus,entity))=input{
                    window.handle_input(&focus,ElementInputHandler::new(r,entity),cx);
                }
                frame.paint(window,cx);
            }).size_full())
    }
}

fn main() -> anyhow::Result<()> {
    if vrcast_bridge::update::startup()?{return Ok(());}
    #[cfg(feature="qa")]
    if std::env::args().any(|arg|matches!(arg.as_str(),"--pipeline-probe"|"--setup-probe")){
        probe::require_disposable_profile()?;
    }
    #[cfg(feature="qa")]
    let probe=std::env::args().any(|arg|arg=="--visual-probe");
    #[cfg(not(feature="qa"))]
    let probe=false;
    let install=if probe{None}else{vrcast_bridge::update::setup()?};
    // Exercise the real installation window in offline QA. The installer
    // itself remains disabled and must reject any attempt to write files.
    #[cfg(feature="qa")]
    let install=if std::env::args().any(|arg|arg=="--setup-probe"){
        Some(vrcast_bridge::update::Setup{
            folder:vrcast_bridge::library::default_data_dir().join("VRCast Bridge"),installed:false,
        })
    }else{install};
    let _instance=if !probe && install.is_none(){
        let Some(guard)=tray::instance()? else{return Ok(());};
        Some(guard)
    }else{None};
    let (_runtime,desktop)=if probe || install.is_some(){(None,None)}else{
        let (runtime,desktop)=desktop::start()?;
        (Some(runtime),Some(desktop))
    };
    let outcome = std::rc::Rc::new(std::cell::RefCell::new(Ok(())));
    let result = outcome.clone();
    gpui_platform::application()
        .with_assets(artwork::Assets)
        .with_quit_mode(QuitMode::LastWindowClosed)
        .run(move |cx: &mut App| {
            let fonts = artwork::FONTS.iter().map(|(_, f, _)| std::borrow::Cow::Borrowed(*f)).collect();
            if let Err(error) = cx.text_system().add_fonts(fonts) {
                eprintln!("Font registration: {error}");
            }
            let (bounds,title,min)=if let Some(installer)=install.as_ref(){
                (gpui::WindowBounds::centered(None,size(px(520.),px(270.)),cx),
                    if installer.installed{"Обновление VRCast Bridge"}else{"Установка VRCast Bridge"},size(px(520.),px(270.)))
            }else{
                let bounds=bridge_io::initial_bounds(desktop.as_ref(),cx);
                let min=size(px(980.),px(640.)).min(&bounds.get_bounds().size);
                (bounds,"VRCast Bridge",min)
            };
            let center=bounds.get_bounds().center();
            let display_id=cx.displays().into_iter()
                .find(|d|d.bounds().contains(&center)).map(|d|d.id());
            let opening = cx.open_window(
                WindowOptions {
                    display_id,
                    window_bounds: Some(bounds),
                    window_min_size: Some(min),
                    is_resizable:install.is_none(),
                    icon:image::load_from_memory(include_bytes!("../../launcher/assets/vrcast-icon.png")).ok().map(|img|Arc::new(img.to_rgba8())),
                    titlebar: Some(TitlebarOptions {
                        title: Some(title.into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                move |window, cx| cx.new(|cx| Bridge::new(window,cx,desktop,install)),
            );
            cx.spawn(async move |cx| match opening.await {
                Ok(_) => cx.update(|cx|{
                    vrcast_bridge::update::window_ready();
                    cx.activate(true);
                }),
                Err(error) => {
                    *result.borrow_mut() = Err(error.into());
                    cx.update(|cx| cx.quit());
                }
            }).detach();
        });
    outcome.replace(Ok(()))
}
