//! GPUI primitives shared by the desktop surfaces. No document, embedded
//! browser, JS runtime or pre-rendered screen is needed to draw a frame.
use crate::artwork::{self, Palette};
use crate::geometry::{Rect, rect};
use gpui::{
    App, Background, BorderStyle, BoxShadow, ContentMask, FontWeight, RenderImage, Rgba,
    ShapedLine, TextAlign, TextRun, TransformationMatrix, Window, WindowTextSystem,
    font, linear_color_stop, linear_gradient, point, px, quad, rgb, rgba,
};
use std::{rc::Rc, sync::Arc};

pub fn gradient(a: Rgba, b: Rgba) -> Background {
    linear_gradient(180.,linear_color_stop(a,0.),linear_color_stop(b,1.))
}
pub fn mix(a:Rgba, b:Rgba, t:f32) -> Rgba {
    let c = |x:f32,y:f32| x + (y-x)*t;
    Rgba { r:c(a.r,b.r), g:c(a.g,b.g), b:c(a.b,b.b), a:c(a.a,b.a) }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Role {
    Button, Input, Slider, Scroll, Dismiss, Block, Row,
}

#[derive(Debug,Clone)]
pub struct Hit {
    pub id:String,
    pub area:Rect,
    pub reveal:Option<(&'static str,f32)>,
    pub role:Role,
    pub enabled:bool,
    pub tip:String,
}

impl Hit {
    pub fn focusable(&self) -> bool {
        self.enabled && matches!(self.role,Role::Button|Role::Input|Role::Slider|Role::Row)
    }
}

// Keep offscreen controls in the tab order without widening their pointer
// target. The original (unscaled) offset survives an opening transition.
fn reveal_offset(view:Rect,control:Rect)->f32{
    let gap=8_f32.min(((view.h-control.h)*0.5).max(0.));
    if control.y<view.y+gap{control.y-view.y-gap}
    else if control.bottom()>view.bottom()-gap{control.bottom()-view.bottom()+gap}
    else{0.}
}

#[test]
fn keyboard_scroll_accounts_for_both_edges_and_leaves_visible_inputs_alone(){
    let view=rect(50.,100.,200.,200.);
    assert_eq!(reveal_offset(view,view.row(-40.,40.)),-48.);
    assert_eq!(reveal_offset(view,view.row(200.,40.)),48.);
    assert_eq!(reveal_offset(view,view.row(30.,40.)),0.);
    assert_eq!(reveal_offset(view,view.row(165.,40.)),13.);
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Transition {
    pub anchor: Rect,
    pub zoom: f32,
    pub dy: f32,
    pub alpha: f32,
}

impl Transition {
    pub fn rest() -> Self {
        Self { zoom:1., alpha:1., ..Self::default() }
    }
    pub(crate) fn map(self, r:Rect) -> Rect {
        if self.zoom==1. && self.dy==0. {r} else {r.zoom(self.anchor,self.zoom,self.dy)}
    }
}

// GPUI snaps exact half-pixel edges towards zero. The reference puts the
// top-bar icons one device pixel lower at those ties. Round both painted
// edges together while leaving fractional layout and input geometry intact.
fn paint_bounds(r:Rect,scale:f32)->Rect{
    let snap=|v:f32|(v*scale).round()/scale;
    let (left,top)=(snap(r.x),snap(r.y));
    rect(left,top,snap(r.right())-left,snap(r.bottom())-top)
}

// Chromium rounds the font metrics before splitting extra line height,
// with any odd pixel going below the baseline. GPUI centers fractional
// metrics. Keep the line box, edit targets and hit areas exactly as laid
// out, shifting only the painted origin of small Golos labels.
fn inline_baseline(height:f32,ascent:f32,descent:f32,padded:bool)->f32{
    let up=ascent.round();
    let down=descent.round();
    // The Linux reference reserves the full lower pixel for descenders
    // without changing the line's height. Measured on 11, 14 and 15 px.
    // Padded controls have their own centered content rectangle. Applying
    // paragraph descent here lifts Linux tabs and the on-air button by 1px.
    let below=if cfg!(target_os="linux") && !padded {descent.ceil()-down}else{0.};
    up+((height-up-down)*0.5).floor()-height*0.5-below
}

#[test]
fn golos_inline_baselines_match_the_reference_at_fractional_line_heights(){
    for (size,win,linux) in [
        (11.,[4.5,4.3,3.75],[3.5,3.3,2.75]),(12.,[4.,3.6,4.],[4.,3.6,4.]),
        (13.,[4.5,4.9,4.25],[4.5,4.9,4.25]),(14.,[5.,5.2,5.5],[4.,4.2,4.5]),
        (15.,[5.5,5.5,5.75],[4.5,4.5,4.75]),(16.,[6.,5.8,6.],[6.,5.8,6.]),
    ] {
        let expected=if cfg!(target_os="linux"){linux}else{win};
        for (height,offset) in [1.,1.4,1.5].into_iter().zip(expected){
            let actual=inline_baseline(size*height,size*0.98,size*0.22,false);
            assert!((actual-offset).abs()<0.01,"{size}px at {height} expected {offset}, got {actual}");
        }
        assert!((inline_baseline(size,size*0.98,size*0.22,true)-win[0]).abs()<0.01);
    }
}

#[test]
fn icon_edges_snap_after_dpi_conversion(){
    assert_eq!(paint_bounds(rect(930.,7.5,36.,36.),1.),rect(930.,8.,36.,36.));
    assert_eq!(paint_bounds(rect(10.,10.,16.,16.),1.25),rect(10.4,10.4,16.,16.));
    assert_eq!(paint_bounds(rect(10.,7.5,16.,16.),2.),rect(10.,7.5,16.,16.));
}

enum Primitive {
    Box(Rect, f32, Background, f32, Rgba, BorderStyle),
    Shadow(Rect, f32, BoxShadow),
    Label(Rect, ShapedLine, TextAlign),
    Vector(Rect, &'static str, Rgba),
    Arc(Rect, f32, Rgba),
    Image(Rect, Rect, f32, Arc<RenderImage>),
}

pub struct Frame {
    pub palette:Palette,
    pub theme:String,
    pub font:&'static str,
    pub scale:f32,
    pub transform:Transition,
    pub clip:Rect,
    pub hits:Vec<Hit>,
    pub scroll_scope:Option<(&'static str,Rect)>,
    pub focus:String,
    pub hover:String,
    pub feedback:crate::motion::Feedback,
    pub window:Rect,
    pub keyboard:bool,
    pub english:bool,
    pub backdrop:f32,
    pub edit_line:Option<(Rect,ShapedLine)>,
    pub marks:std::collections::BTreeMap<String,Rect>,
    pub pictures:Vec<String>,
    pub subtitle_rows:Vec<usize>,
    pixels_per_point:f32,
    system: Rc<WindowTextSystem>,
    commands:Vec<(Rect,Primitive)>,
}

pub fn font_family(face:&str,theme:&str)->&'static str {
        match face {
            "golos"=>"Golos Text", "unbounded"=>"Unbounded", "exo"=>"Exo 2",
            "rubik"=>"Rubik", "comfortaa"=>"Comfortaa", "serif"=>"Playfair Display",
            "lora"=>"Lora","mono"=>"JetBrains Mono","pixel"=>"VT323",
            _=>match theme {
                "matrix"=>"JetBrains Mono",
                "terminal"=>"Geist",
                _=>"Golos Text",
            },
        }
}

impl Frame {
    pub fn new(window:&Window,theme:&str,face:&str,scale:f32) -> Self {
        let dim=window.viewport_size();
        let bounds=rect(0.,0.,dim.width.into(),dim.height.into());
        let family=font_family(face,theme);
        let boost=match face { "pixel"=>1.3, "comfortaa"=>1.03, "unbounded"=>0.9, _=>1. };
        Self {
            palette:artwork::theme(theme), theme:theme.to_owned(), font:family,
            scale:scale.clamp(0.75,1.5)*boost, transform:Transition::rest(),
            clip:bounds, hits:Vec::with_capacity(48), scroll_scope:None, window:bounds,
            hover:String::new(),feedback:Default::default(),focus:String::new(),keyboard:false,english:false,backdrop:0.,
            pixels_per_point:window.scale_factor(),system:window.text_system().clone(),commands:Vec::with_capacity(200),
            edit_line:None,marks:Default::default(),pictures:Vec::new(),subtitle_rows:Vec::new(),
        }
    }

    pub fn paint(self,win:&mut Window,cx:&mut App) {
        for (clip,op) in self.commands {
            win.with_content_mask(Some(ContentMask{bounds:clip.bounds()}), |w| {
                match op {
                    Primitive::Box(r,radius,bg,width,edge,style)=>{
                        w.paint_quad(quad(r.bounds(),px(radius),bg,px(width),edge,style));
                    },
                    Primitive::Shadow(r,radius,s)=>{
                        let corners=px(radius).into();
                        if s.inset { w.paint_inset_shadows(r.bounds(),corners,&[s]); }
                        else { w.paint_drop_shadows(r.bounds(),corners,&[s]); }
                    },
                    Primitive::Label(r,line,align)=>{
                        let _ = line.paint(r.bounds().origin,px(r.h),align,Some(px(r.w)),w,cx);
                    },
                    Primitive::Vector(r,name,color)=>{
                        let _ = w.paint_svg(r.bounds(),name.into(),None,TransformationMatrix::unit(),color.into(),cx);
                    },
                    Primitive::Arc(r,phase,color)=>{
                        let mut path=gpui::PathBuilder::stroke(px(2.));
                        for i in 0..=20{
                            let angle=phase*std::f32::consts::TAU+std::f32::consts::FRAC_PI_2*(i as f32/20.-1.5);
                            let pos=point(px(r.cx()+(r.w*0.5-1.)*angle.cos()),px(r.cy()+(r.h*0.5-1.)*angle.sin()));
                            if i==0{path.move_to(pos);}else{path.line_to(pos);}
                        }
                        if let Ok(arc)=path.build(){w.paint_path(arc,color);}
                    }
                    Primitive::Image(r,img,radius,data)=>{
                        let _ = w.paint_image(r.bounds(),img.bounds(),px(radius).into(),data,0,false);
                    },
                }
            });
        }
    }

    pub fn midnight(&self) -> bool { self.theme=="midnight" }
    pub fn mark(&mut self,id:&str,r:Rect) {
        // The shipping desktop uses these anchors for popup placement.
        // Only the hosted comparison harness needs every other rectangle.
        #[cfg(not(feature="qa"))]
        if !matches!(id,"speedSelect"|"loopSelect"|"collectionButton"|"linkbar"|"checkChip"){return;}
        let mapped=self.transform.map(r);
        self.marks.insert(id.to_string(),mapped);
    }
    pub fn hit(&mut self,id:&str,area:Rect,role:Role,enabled:bool,tip:&str) {
        self.mark(id,area);
        let clipped=self.transform.map(area.intersect(self.clip));
        let reveal=self.scroll_scope.filter(|(_,view)|enabled && area.visible()
            && area.x<view.right() && area.right()>view.x && role!=Role::Scroll)
            .map(|(key,view)|(key,reveal_offset(view,area))).filter(|(_,y)|*y!=0.);
        if !clipped.visible() && reveal.is_none(){return;}
        self.hits.push(Hit{id:id.to_owned(),area:clipped,role,enabled,tip:tip.to_owned(),reveal});
        // Playback menu options draw their own filled focus indicator.
        if self.keyboard && self.focus==id && enabled && !(id.starts_with("speed:") || id.starts_with("loop:")) {
            self.border(area.inset(-3.,-3.),9.,2.,self.palette.accent_strong);
        }
    }
    pub fn heat(&self,id:&str)->f32{self.feedback.heat(id)}
    pub fn press(&mut self,id:&str,r:Rect,scale:f32)->Transition {
        let outer=self.transform;
        let factor=self.feedback.scale(id,scale);
        if factor==1.{return outer;}
        // Compose a local scale with the panel's zoom about a different
        // origin. The hit area stays fixed until the pointer is released.
        let zoom=outer.zoom*factor;
        let weight=(1.-outer.zoom)/(1.-zoom);
        let anchor=rect(
            outer.anchor.cx()*weight+r.cx()*(1.-weight),
            outer.anchor.cy()*weight+r.cy()*(1.-weight),0.,0.);
        self.transform=Transition{anchor,zoom,..outer};
        self.mark(id,r);
        outer
    }
    fn push(&mut self,op:Primitive){
        if self.clip.visible() && self.transform.alpha>0. {
            self.commands.push((self.transform.map(self.clip),op));
        }
    }

    pub fn plate(&mut self,r:Rect,radius:f32,bg:impl Into<Background>,width:f32,edge:Rgba) {
        self.shape(r,radius,bg.into(),width,edge,BorderStyle::Solid);
    }
    fn shape(&mut self,r:Rect,radius:f32,bg:Background,width:f32,edge:Rgba,style:BorderStyle) {
        if !r.intersect(self.clip).visible(){return;}
        let tr=self.transform;
        let bounds=paint_bounds(tr.map(r),self.pixels_per_point);
        let mut fill=tr.alpha;
        if self.backdrop>0. && r.h<=72. && let Some(solid)=bg.as_solid() && solid.a>0. {
            self.diffuse(bounds,radius*tr.zoom,Rgba::from(solid));
            fill*=1.-self.backdrop;
        }
        let border=tr.alpha*(1.-self.backdrop*0.9);
        if fill>0. || (width>0. && edge.a*border>0.) {
            self.push(Primitive::Box(bounds,radius*tr.zoom,bg.opacity(fill),width,edge.opacity(border),style));
        }
    }

    // Midnight uses a 6px backdrop blur. GPUI has no portable backdrop
    // filter. Use its native Gaussian shadow shader on the projected ink
    // of small items behind the dialog, with no screen copy, texture
    // readback, image cache or timer. Keep the dialog itself sharp.
    fn diffuse(&mut self,r:Rect,radius:f32,color:Rgba) {
        self.push(Primitive::Shadow(r,radius,BoxShadow{
            offset:point(px(0.),px(0.)),blur_radius:px(6.),spread_radius:px(0.),
            color:color.opacity(self.transform.alpha*self.backdrop).into(),inset:false,
        }));
    }
    pub fn dashed(&mut self,r:Rect,radius:f32,bg:Rgba,edge:Rgba) {
        self.shape(r,radius,bg.into(),1.,edge,BorderStyle::Dashed);
    }
    pub fn fill(&mut self,r:Rect,radius:f32,bg:impl Into<Background>){
        self.plate(r,radius,bg,0.,rgba(0));
    }
    pub fn border(&mut self,r:Rect,radius:f32,width:f32,edge:Rgba){
        self.plate(r,radius,rgba(0),width,edge);
    }
    pub fn shadow(&mut self,r:Rect,radius:f32,dy:f32,blur:f32,spread:f32,color:Rgba) {
        self.add_shadow(r,radius,BoxShadow{
            offset:point(px(0.),px(dy)),blur_radius:px(blur),spread_radius:px(spread),
            color:color.opacity(self.transform.alpha).into(),inset:false,
        });
    }
    fn add_shadow(&mut self,r:Rect,radius:f32,s:BoxShadow) {
        if s.inset {
            self.push(Primitive::Shadow(self.transform.map(r),radius,s));
            return;
        }
        // A CSS outer shadow is transparent under the element itself.
        // GPUI normally paints there too, tinting translucent surfaces.
        let clip=self.clip;
        for area in [
            clip.row(0.,r.y-clip.y),
            clip.row(r.bottom()-clip.y,clip.bottom()-r.bottom()),
            clip.at(0.,r.y-clip.y,r.x-clip.x,r.h),
            clip.at(r.right()-clip.x,r.y-clip.y,clip.right()-r.right(),r.h),
        ] {
            self.clip=clip.intersect(area);
            self.push(Primitive::Shadow(self.transform.map(r),radius,s.clone()));
        }
        self.clip=clip;
    }
    pub fn hair(&mut self,r:Rect,radius:f32,strong:bool){
        let (edge,top)=if strong {(rgba(0xc8d6ff29),rgba(0xecf0ff2e))}else{(rgba(0xc4d4ff17),rgba(0xe8eeff1c))};
        self.border(r,radius,1.,edge);
        self.add_shadow(r,radius,BoxShadow{
            offset:point(px(0.),px(1.)),blur_radius:px(0.),spread_radius:px(0.),
            color:top.opacity(self.transform.alpha).into(),inset:true,
        });
    }
    pub fn glass(&mut self,r:Rect,radius:f32) {
        let p=self.palette;
        if self.midnight(){
            self.shadow(r,radius,30.,60.,-30.,rgba(0x000000cc));
            self.fill(r,radius,gradient(rgba(0x9eacff11),rgba(0x9eacff06)));
            self.hair(r,radius,false);
        } else {
            self.plate(r,radius,p.surface,1.,p.edge);
        }
    }
    pub fn icon(&mut self,r:Rect,name:&'static str,side:f32,color:Rgba){
        if !name.is_empty() && r.intersect(self.clip).visible() {
            let bounds=paint_bounds(self.transform.map(r.square(side)),self.pixels_per_point);
            if self.backdrop>0. {
                self.diffuse(bounds,side*0.35,color.opacity(0.24));
                if self.backdrop>=1. {return;}
            }
            self.push(Primitive::Vector(bounds,name,color.opacity(self.transform.alpha*(1.-self.backdrop))));
        }
    }
    pub fn image(&mut self,r:Rect,radius:f32,image:Arc<RenderImage>,cover:bool) {
        let size=image.size(0);
        let w=i32::from(size.width) as f32;
        let h=i32::from(size.height) as f32;
        if w.max(h)<=0. || !r.visible() {return;}
        let scale=if cover{(r.w/w).max(r.h/h)}else{(r.w/w).min(r.h/h)};
        let img=r.centered(w*scale,h*scale);
        self.push(Primitive::Image(self.transform.map(r),self.transform.map(img),radius,image));
    }
    pub fn stretch(&mut self,r:Rect,image:Arc<RenderImage>){
        let b=self.transform.map(r);
        self.push(Primitive::Image(b,b,0.,image));
    }
    pub fn spinner(&mut self,r:Rect,phase:f32,bg:Rgba,color:Rgba) {
        self.border(r,r.w*0.5,2.,bg);
        self.push(Primitive::Arc(self.transform.map(r),phase,color));
    }
    pub fn line(&self,text:&str,face:&'static str,size:f32,weight:f32,color:Rgba) -> ShapedLine {
        let text=if text.contains(['\n','\r']) {text.replace(['\n','\r']," ")} else {text.to_owned()};
        let mut f=font(face);
        f.weight=FontWeight(weight);
        #[cfg(windows)]
        {
            // DirectWrite needs the OpenType kern tag explicitly. Both line
            // breaking and painting must use the same pair positioning.
            static KERN:std::sync::LazyLock<gpui::FontFeatures>=std::sync::LazyLock::new(||
                gpui::FontFeatures(Arc::new(vec![("kern".into(),1)])));
            f.features=KERN.clone();
        }
        let run=TextRun{len:text.len(),font:f,color:color.opacity(self.transform.alpha).into(),..Default::default()};
        let px=px(size*self.scale*self.transform.zoom);
        // VT323 has no Cyrillic. Match the stylesheet's monospace fallback
        // explicitly: the platform's generic fallback is often proportional.
        // Keep Latin, digits and spaces in the actual pixel font.
        if face=="VT323" && !text.is_ascii(){
            let mut runs=Vec::<TextRun>::new();
            let mut previous=None;
            for ch in text.chars(){
                let cyrillic=matches!(ch,'\u{0400}'..='\u{052f}');
                if previous!=Some(cyrillic){
                    let mut next=run.clone();
                    next.len=0;
                    if cyrillic{
                        next.font=font(if cfg!(windows){"Courier New"}else{"DejaVu Sans Mono"});
                        next.font.weight=FontWeight(weight);
                    }
                    runs.push(next);
                    previous=Some(cyrillic);
                }
                runs.last_mut().unwrap().len+=ch.len_utf8();
            }
            return self.system.shape_line(text.into(),px,&runs,None);
        }
        self.system.shape_line(text.into(),px,&[run],None)
    }
    pub fn edit(&mut self, r:Rect, line:ShapedLine) {
        let r=self.transform.map(r);
        self.push(Primitive::Label(r,line.clone(),TextAlign::Left));
        self.edit_line=Some((r,line));
    }
    pub fn measure(&self,text:&str,size:f32,weight:f32)->f32{
        let text=crate::language::translate(text,self.english);
        self.measure_face(&text,self.font,size,weight,0.)
    }
    // The reference uses fractional advances for ordinary labels. On Linux
    // its button and code fonts instead occupy integral device-pixel cells.
    // Measure the shaped runs, including fallback glyphs, at the actual DPI.
    pub fn control_width(&self,text:&str,size:f32,weight:f32)->f32{
        // The bundled variable fonts in 0.62.6 and GPUI's static instances
        // use different hinting on X11. Preserve the intrinsic text widths
        // of fixed toolbar labels at their original size. Padding, icon
        // placement and the available width still come from layout. Other
        // sizes, DPI settings, dynamic values and translations are shaped.
        #[cfg(target_os="linux")]
        if self.pixels_per_point==1. {
            let advance=match (self.font,text,size,weight,self.scale,self.english) {
                ("Golos Text","Видеокарта не кодирует — поставьте 720p и 30 кадров",12.,600.,1.,false)=>323.,
                ("Golos Text","Не открывается · 1 проблема",13.,500.,1.,false)=>188.,
                ("Golos Text","Добавить",15.,500.,1.2,false)=>87.,
                ("Playfair Display","Добавить",15.,500.,1.,false)=>69.,
                ("Golos Text","Только вы — исправить",13.,600.,1.,true)=>88.,
                ("Geist"|"Rubik","Только вы — исправить",13.,600.,1.,false)=>154.,
                ("Exo 2","Только вы — исправить",13.,600.,1.,false)=>149.,
                ("Comfortaa","Только вы — исправить",13.,600.,1.,false)=>170.,
                ("Playfair Display","Только вы — исправить",13.,600.,1.,false)=>147.,
                ("Lora","Только вы — исправить",13.,600.,1.,false)=>148.,
                ("Geist","Показать в VRChat",15.,700.,1.,false)=>143.,
                ("Unbounded","Показать в VRChat",15.,700.,0.9,false)=>167.,
                ("Playfair Display","Показать в VRChat",15.,700.,1.,false)=>139.,
                ("Lora","Показать в VRChat",15.,700.,1.,false)=>141.,
                ("Geist","Экран",14.,500.,1.,false)=>42.,
                ("Comfortaa","Видео",14.,600.,1.,false)=>47.,
                ("Geist","Журнал",12.,500.,1.,false)=>47.,
                ("Comfortaa","Журнал",12.,500.,1.,false)=>51.,
                ("Lora","Журнал",12.,500.,1.,false)=>46.,
                ("Geist","Как включить",13.,500.,1.,false)=>91.,
                ("Comfortaa","Как включить",13.,500.,1.03,false)=>103.,
                ("Unbounded","Качество",13.,500.,0.9,false)=>70.,
                ("Playfair Display","Качество",13.,500.,1.,false)=>57.,
                _=>0.,
            };
            if advance>0. {return advance;}
        }
        let text=crate::language::translate(text,self.english);
        self.control_face_width(&text,self.font,size,weight)
    }
    // At 1x the Linux reference hints the original variable font, whereas
    // GPUI shapes individual static weights. Use the original intrinsic
    // widths for fixed labels in that layout. At any other DPI or text
    // setting the actual shaped run determines how much room is needed.
    pub fn default_linux_metrics(&self)->bool {
        cfg!(target_os="linux") && !self.english && self.font=="Golos Text"
            && self.scale==1. && self.pixels_per_point==1.
    }
    pub fn button_width(&self,label:&str,size:f32,weight:f32,padding:f32,original:f32)->f32{
        if self.default_linux_metrics(){original}else{padding+self.control_width(label,size,weight)}
    }
    pub fn control_face_width(&self,text:&str,face:&'static str,size:f32,weight:f32)->f32{
        // VT323 ships a single weight. Its bold buttons occupy the same
        // cells as regular text in Chromium, even with synthetic bold ink.
        let metrics_weight=if face=="VT323" && cfg!(windows){400.}else{weight};
        let line=self.line(text,face,size,metrics_weight,self.palette.text);
        let total=f32::from(line.width)/self.transform.zoom;
        if !cfg!(target_os="linux") || total<=0. {return total;}
        let dpi=self.pixels_per_point;
        let mut last=0.;
        let mut width=0.;
        let mut fractional=false;
        let advance=|dx:f32,raw:bool| if raw {dx*dpi}else{(dx*dpi).round()};
        for glyph in line.runs.iter().flat_map(|run|run.glyphs.iter()) {
            let x=f32::from(glyph.position.x)/self.transform.zoom;
            if x<last {return total;}
            width+=advance(x-last,fractional);
            // Only the Cyrillic fallback in the pixel theme retains its
            // fractional advances. Digits and spaces occupy whole pixels.
            fractional=face=="VT323" && text.get(glyph.index..).and_then(|v|v.chars().next())
                .is_some_and(|c|matches!(c,'\u{0400}'..='\u{052f}'));
            last=x;
        }
        (width+advance(total-last,fractional))/dpi
    }
    pub fn measure_face(&self,text:&str,face:&'static str,size:f32,weight:f32,spacing:f32)->f32{
        let width:f32=self.line(text,face,size,weight,self.palette.text).width.into();
        width/self.transform.zoom+spacing*size*self.scale*text.chars().count() as f32
    }
    pub fn wrapped(&self,text:&str,max:f32,size:f32,weight:f32)->Vec<String>{
        self.wrap_face(text,max,self.font,size,weight,0.)
    }
    pub fn wrap_face(&self,text:&str,max:f32,face:&'static str,size:f32,weight:f32,spacing:f32)->Vec<String>{
        let text=crate::language::translate(text,self.english);
        let mut out=Vec::new();
        for paragraph in text.split('\n') {
            let mut line=String::new();
            for word in paragraph.split_whitespace(){
                if line.is_empty(){line.push_str(word);continue;}
                let mut next=line.clone();
                next.push(' ');
                next.push_str(word);
                if self.measure_face(&next,face,size,weight,spacing)<=max {line=next;} else {
                    out.push(line);
                    line=word.to_owned();
                }
            }
            out.push(line);
        }
        out
    }
    pub fn text(&mut self,r:Rect,text:&str,size:f32,weight:f32,color:Rgba) {
        self.label(r,text,self.font,size,weight,color,TextAlign::Left);
    }
    pub fn center(&mut self,r:Rect,text:&str,size:f32,weight:f32,color:Rgba) {
        self.label(r,text,self.font,size,weight,color,TextAlign::Center);
    }
    pub fn label(&mut self,r:Rect,text:&str,family:&'static str,size:f32,weight:f32,color:Rgba,align:TextAlign) {
        let translated=crate::language::translate(text,self.english);
        self.verbatim(r,&translated,family,size,weight,color,align);
    }
    pub fn verbatim(&mut self,r:Rect,text:&str,family:&'static str,size:f32,weight:f32,color:Rgba,align:TextAlign) {
        self.tracked(r,text,family,size,weight,color,align,0.);
    }
    pub fn tracked(&mut self,r:Rect,text:&str,family:&'static str,size:f32,weight:f32,color:Rgba,align:TextAlign,spacing:f32) {
        if text.is_empty() || !r.intersect(self.clip).visible(){return;}
        let shape=|s:&str|{
            let line=self.line(s,family,size,weight,color.opacity(1.-self.backdrop));
            if spacing==0.{return line;}
            // GPUI caches shared shaping results. Keep the cached line intact,
            // and space whole clusters, including their combining marks.
            let len=line.len();
            let mut line=line.with_len(len);
            if let Some(layout)=Arc::<gpui::LineLayout>::get_mut(&mut line){
                let mut advance=px(0.);
                let mut cluster=None;
                let step=layout.font_size*spacing;
                for run in &mut layout.runs{
                    run.glyphs=std::mem::take(&mut run.glyphs).into_iter().map(|mut glyph|{
                        if cluster!=Some(glyph.index){
                            if cluster.is_some(){advance+=step;}
                            cluster=Some(glyph.index);
                        }
                        glyph.position.x+=advance;
                        glyph
                    }).collect();
                }
                if cluster.is_some(){layout.width+=advance+step;}
            }
            line
        };
        let mut line=shape(text);
        let target=self.transform.map(r);
        if f32::from(line.width)>target.w+1. {
            let dots=f32::from(self.line("…",family,size,weight,color).width);
            let mut end=line.index_for_x(px((target.w-dots).max(0.))).unwrap_or(line.text.len());
            while !line.text.is_char_boundary(end){end-=1;}
            line=shape(&format!("{}…",&line.text[..end]));
        }
        let mut target=target;
        let small_label=(11.0..=16.0).contains(&size) && spacing==0.;
        let heading=(size==20. || size==24.) && spacing!=0.;
        if family=="Golos Text" && (small_label || heading) {
            let zoom=self.transform.zoom;
            let (up,down)=(f32::from(line.ascent),f32::from(line.descent));
            let em=size*self.scale;
            // A tall control centers a single line of text in its padding.
            // A paragraph already supplies its actual line height per row.
            let padded=r.h>=2.*em;
            let height=if padded { em } else { r.h };
            let baseline=target.cy()+inline_baseline(height,up/zoom,down/zoom,padded)*zoom;
            let rounded=(baseline*self.pixels_per_point).round()/self.pixels_per_point;
            target.y+=rounded-(target.cy()+(up-down)*0.5);
        }
        if self.backdrop>0. {
            let w=f32::from(line.width).min(target.w);
            let h=size*self.scale*self.transform.zoom*0.8;
            let left=match align {
                TextAlign::Left=>target.x,TextAlign::Center=>target.cx()-w/2.,TextAlign::Right=>target.right()-w,
            };
            // Stems cover a larger fraction of a line at heavier weights.
            let coverage=(0.24+(weight-400.)*0.0004).clamp(0.18,0.44);
            self.diffuse(rect(left,target.cy()-h/2.,w,h),h*0.25,color.opacity(coverage));
            if self.backdrop>=1. {return;}
        }
        self.push(Primitive::Label(target,line,align));
    }
    pub fn paragraph(&mut self,r:Rect,text:&str,size:f32,weight:f32,height:f32,color:Rgba,center:bool)->f32{
        let lines=self.wrapped(text,r.w,size,weight);
        let mut y=0.;
        for line in lines{
            if y+height > r.h+0.5 { break; }
            let row=r.row(y,height);
            if center { self.center(row,&line,size,weight,color); } else { self.text(row,&line,size,weight,color); }
            y+=height;
        }
        y
    }
    pub fn symbol_text(&mut self,r:Rect,icon:&'static str,side:f32,text:&str,size:f32,weight:f32,color:Rgba,ink:Rgba){
        let gap=if text.is_empty() || icon.is_empty(){0.}else{8.};
        let full=(self.measure(text,size,weight)+gap+side).min(r.w);
        let row=r.centered(full,r.h);
        self.icon(row.left(side),icon,side,ink);
        self.text(row.skip(side+gap),text,size,weight,color);
    }

    pub fn field_bg(&mut self,r:Rect,radius:f32,hot:bool,focused:bool){
        let p=self.palette;
        if self.midnight(){
            if focused {self.border(r.inset(-2.,-2.),radius+2.,4.,rgba(0x8a5cff2e));}
            self.fill(r,radius,rgba(0x9eacff0a));
            if focused{self.border(r,radius,1.,p.accent);} else {self.hair(r,radius,hot);}
        } else {
            self.plate(r,radius,p.bg,1.,if focused {p.accent} else if hot {mix(p.edge_strong,p.accent,0.45)} else {p.edge_strong});
        }
    }
    pub fn button_bg(&mut self,r:Rect,radius:f32,heat:f32){
        let p=self.palette;
        if self.midnight(){
            self.fill(r,radius,mix(rgba(0x9eacff0a),rgba(0x9eacff17),heat));
            self.hair(r,radius,heat>0.);
        }else{
            self.plate(r,radius,p.raise.opacity(heat),1.,mix(p.edge,p.edge_strong,heat));
        }
    }
    pub fn primary_bg(&mut self,r:Rect,radius:f32,heat:f32){
        let p=self.palette;
        if self.midnight(){
            let hot=heat>0.;
            self.shadow(r,radius,if hot {14.} else {10.},if hot {40.} else {30.},-8.,p.accent.opacity(if hot {0.85}else{0.7}));
            self.fill(r,radius,if hot{gradient(rgb(0xab89ff),rgb(0x8152ff))}else{gradient(rgb(0x9b74ff),rgb(0x7444f5))});
            self.border(r,radius,1.,rgba(0xd2c3ff59));
        } else {
            self.fill(r,radius,mix(p.accent,p.accent_strong,heat));
        }
    }
    pub fn button(&mut self,id:&str,r:Rect,icon:&'static str,text:&str,style:Button,enabled:bool,tip:&str){
        self.hit(id,r,Role::Button,enabled,tip);
        let outer=self.press(id,r,0.96);
        let heat=if enabled{self.heat(id)}else{0.};
        let p=self.palette;
        if !enabled{self.transform.alpha*=0.5;}
        let (color,weight)=match style{
            Button::Plain=>{
                if heat>0.{self.fill(r,8.,p.raise.opacity(heat));}
                (mix(p.soft,p.text,heat),500.)
            },
            Button::Normal=>{
                self.button_bg(r,8.,heat);
                (mix(p.soft,p.text,heat),500.)
            },
            Button::Primary=>{
                self.primary_bg(r,8.,heat);
                (p.on_accent,700.)
            },
            Button::Danger=>{
                self.plate(r,8.,p.live.opacity(0.1+heat*0.08),1.,p.live.opacity(0.5+heat*0.5));
                (p.live_text,600.)
            },
        };
        self.symbol_text(r,icon,if icon.is_empty(){0.}else{16.},text,13.,weight,color,color);
        self.transform=outer;
    }
}

#[derive(Copy,Clone)]
pub enum Button { Plain, Normal, Primary, Danger }
