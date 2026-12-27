//! Native background. One small texture for the blurred layers and crisp
//! vector strokes at device resolution. No video, timers or frame requests
//! are needed to keep the wallpaper visible while idle.
use crate::{Bridge,artwork::Palette,geometry::{ease_in_out,rect,Rect},painting::{Frame,mix,gradient}};
use gpui::{Context,RenderImage,Rgba,TextAlign,Window,rgba};
use std::{sync::Arc,time::{Duration,Instant}};

#[derive(Default)]
pub struct Ambient{
    wallpaper:Option<Arc<RenderImage>>,
    glow:Option<Arc<RenderImage>>,
    monitor_shadow:Option<(u32,u32,Arc<RenderImage>)>,
    cached:Option<(String,u32,u32,u64)>,
    pending:bool,
    last:Option<Instant>,
    elapsed:Duration,
    energy:f32,
    glow_tick:Option<u64>,
}

fn replace(slot:&mut Option<Arc<RenderImage>>,next:Option<Arc<RenderImage>>,cx:&mut Context<Bridge>){
    if let Some(previous)=std::mem::replace(slot,next){
        cx.drop_image(previous,None);
    }
}

fn alive(theme:&str)->bool{
    !matches!(theme,"minimal"|"minimal-light"|"terminal")
}

fn reflected_light(theme:&str)->bool{
    !matches!(theme,"minimal-light"|"terminal"|"projector"|"broadcast")
}

impl Bridge{
    pub(crate) fn reactive_background(&self,visible:bool,reduced:bool)->bool{
        visible && !reduced && self.ui.prefs.ambient && self.setup.is_none()
            && self.ui.running() && self.ui.status["playback"]["paused"]!=true
            && self.ui.animation_ms.is_none() && alive(&self.ui.prefs.theme)
    }

    pub fn update_ambient(&mut self,w:&Window,cx:&mut Context<Self>){
        let theme=self.ui.prefs.theme.as_str();
        let show=self.ui.prefs.ambient && self.setup.is_none();
        let visible=w.is_visible() && w.is_window_active()
            && !self.tray.as_ref().is_some_and(crate::tray::Tray::hidden);
        let animate=show && self.ui.running() && visible && !cx.reduce_motion()
            && self.ui.animation_ms.is_none();
        let glow=animate && reflected_light(theme) && self.preview.is_some();
        let a=&mut self.ambient;
        if (theme!="midnight" || (!self.ui.running() && self.preview.is_none()))
            && let Some((_,_,shadow))=a.monitor_shadow.take(){
            cx.drop_image(shadow,None);
        }
        let moving=animate && (alive(theme)||glow);
        let now=Instant::now();
        if moving{
            let dt=a.last.replace(now).map_or(0.,|last|now.duration_since(last).as_secs_f32());
            a.elapsed+=Duration::from_secs_f32(dt);
            let target=self.desktop.as_ref().map_or(0.,|d|f32::from(*d.energy.borrow())/100.);
            let decay:f32=if target>a.energy{0.70}else{0.955};
            a.energy+=(target-a.energy)*(1.-decay.powf(dt*20.));
        }else{
            a.last=None;
            a.energy=0.;
            if !show || !self.ui.running(){a.elapsed=Duration::ZERO;}
        }
        let tick=(a.elapsed.as_millis()/100) as u64;
        if glow{
            if a.glow_tick!=Some(tick){
                a.glow_tick=Some(tick);
                replace(&mut a.glow,self.preview.as_deref().and_then(reflection),cx);
            }
        }else if a.glow.is_some(){
            a.glow_tick=None;
            replace(&mut a.glow,None,cx);
        }
        if show && alive(theme) && theme!="matrix"{
            let size=w.viewport_size();
            let width=f32::from(size.width).round() as u32;
            let height=f32::from(size.height).round() as u32;
            let key=(theme.to_owned(),width,height,tick);
            if a.cached.as_ref()!=Some(&key) && width>0 && height>0{
                let p=crate::artwork::theme(theme);
                let texture=background(p,theme,width as f32,height as f32,a.elapsed.as_secs_f32(),a.energy);
                replace(&mut a.wallpaper,Some(render(texture)),cx);
                a.cached=Some(key);
            }
        }else if a.cached.take().is_some(){
            replace(&mut a.wallpaper,None,cx);
        }
        // GPUI repaints the complete window, so keep deliberate software
        // rendering fallbacks slow. A queued tick cannot restart a hidden UI.
        if moving && !a.pending{
            a.pending=true;
            let ms=if self.software{200}else{50};
            cx.spawn(async move|weak,cx|{
                cx.background_executor().timer(Duration::from_millis(ms)).await;
                let _=weak.update(cx,|v,cx|{
                    v.ambient.pending=false;
                    if v.ambient.last.is_some() && v.ui.running() && v.ui.prefs.ambient{cx.notify();}
                });
            }).detach();
        }
    }
}

impl Ambient{
    pub fn monitor_light(&mut self,f:&mut Frame,r:Rect,cx:&mut Context<Bridge>){
        let w=r.w.max(1.).round() as u32;
        let h=r.h.max(1.).round() as u32;
        if self.monitor_shadow.as_ref().is_none_or(|(x,y,_)|(*x,*y)!=(w,h)){
            let texture=render(shadow_map(w as f32,h as f32));
            if let Some((_,_,shadow))=self.monitor_shadow.replace((w,h,texture)){
                cx.drop_image(shadow,None);
            }
        }
        if let Some((_,_,texture))=&self.monitor_shadow{
            let old=f.clip;
            f.clip=f.clip.intersect(rect(0.,0.,r.right()+24.,f.window.h));
            f.stretch(r.inset(-160.,-160.).offset(0.,40.),texture.clone());
            f.clip=old;
        }
    }

    pub fn paint(&self,f:&mut Frame,player:Rect){
        let seconds=self.elapsed.as_secs_f32();
        if let Some(img)=&self.wallpaper{f.image(f.window,0.,img.clone(),true);}
        match f.theme.as_str(){
            "midnight"=>grid(f,seconds,self.energy),
            "stage"=>stars(f,seconds,self.energy),
            "matrix"=>rain(f,seconds,self.energy,player),
            _=>{}
        }
        if let Some(img)=&self.glow{
            let old=f.clip;
            f.clip=old.intersect(rect(0.,0.,player.right()+24.,f.window.h));
            f.stretch(player.inset(-120.,-120.),img.clone());
            f.clip=old;
        }
    }
}

fn render(image:image::RgbaImage)->Arc<RenderImage>{
    Arc::new(RenderImage::new(vec![image::Frame::new(image)]))
}

// The 120px CSS blur has a 60px standard deviation. Cache the convolution
// of the inset rectangle instead of running a drop-shadow shader over the
// full client on every seek-bar tick, including on software D3D.
fn shadow_map(width:f32,height:f32)->image::RgbaImage{
    let (w,h)=(width+320.,height+320.);
    let scale=160./w.max(h);
    let (nx,ny)=((w*scale).round().max(1.) as u32,(h*scale).round().max(1.) as u32);
    let kernel=|span:f32,pixels:u32|{
        let sigma=60.;
        let cdf=|x:f32|{
            let z=x/(std::f32::consts::SQRT_2*sigma);
            let v=1.-(-z*z*(4./std::f32::consts::PI+0.147*z*z)/(1.+0.147*z*z)).exp();
            0.5+0.5*z.signum()*v.max(0.).sqrt()
        };
        (0..pixels).map(|i|{
            let x=(i as f32+0.5)*span/pixels as f32;
            (cdf(x-200.)-cdf(x-(span-200.))).max(0.)
        }).collect::<Vec<_>>()
    };
    let horizontal=kernel(w,nx);
    let vertical=kernel(h,ny);
    image::RgbaImage::from_fn(nx,ny,|x,y|{
        let a=horizontal[x as usize]*vertical[y as usize]*0.45;
        image::Rgba([255,60,106,(a*255.+0.5) as u8])
    })
}

fn reflection(image:&RenderImage)->Option<Arc<RenderImage>>{
    let pixels=image.as_bytes(0)?;
    let size=image.size(0);
    let (width,height)=(i32::from(size.width) as usize,i32::from(size.height) as usize);
    if width==0 || height==0 || pixels.len()!=width.checked_mul(height)?.checked_mul(4)?{return None;}
    // Work on a 32x18 copy, never the source frame. Two transparent margins
    // define the falloff outside the player, approximately a 40px blur.
    let mut buffer=vec![rgba(0);40*26];
    for y in 0..18{
        for x in 0..32{
            let i=((2*y+1)*height/36*width+(2*x+1)*width/64)*4;
            let b=pixels[i] as f32/255.;
            let g=pixels[i+1] as f32/255.;
            let r=pixels[i+2] as f32/255.;
            let mean=0.2126*r+0.7152*g+0.0722*b;
            let sat=|v:f32|(mean+(v-mean)*1.3).clamp(0.,1.)*0.5;
            buffer[(y+4)*40+x+4]=Rgba{r:sat(r),g:sat(g),b:sat(b),a:0.5};
        }
    }
    blur(&mut buffer,40,26,2);
    Some(render(image::RgbaImage::from_fn(40,26,|x,y|{
        let p=buffer[(40*y+x) as usize];
        let k=if p.a>0.{255./p.a}else{0.};
        image::Rgba([(p.b*k) as u8,(p.g*k) as u8,(p.r*k) as u8,(p.a*255.) as u8])
    })))
}

// Three box passes approximate the original blur in bounded linear time.
fn blur(buf:&mut [Rgba],w:usize,h:usize,radius:usize){
    let mut tmp=vec![rgba(0);buf.len()];
    let scale=1./(radius*2+1) as f32;
    let pass=|input:&[Rgba],out:&mut [Rgba],rows:usize,cols:usize|{
        for row in 0..rows{
            let source=&input[row*cols..(row+1)*cols];
            let mut s=[0.;4];
            let add=|s:&mut [f32;4],p:Rgba,k:f32|{
                s[0]+=p.r*k;s[1]+=p.g*k;s[2]+=p.b*k;s[3]+=p.a*k;
            };
            add(&mut s,source[0],(radius+1) as f32);
            for i in 1..=radius{add(&mut s,source[i.min(cols-1)],1.);}
            for col in 0..cols{
                out[col*rows+row]=Rgba{r:s[0]*scale,g:s[1]*scale,b:s[2]*scale,a:s[3]*scale};
                add(&mut s,source[col.saturating_sub(radius)],-1.);
                add(&mut s,source[(col+radius+1).min(cols-1)],1.);
            }
        }
    };
    for _ in 0..3{
        pass(buf,&mut tmp,h,w);
        pass(&tmp,buf,w,h);
    }
}

fn motion(seconds:f32,period:f32,points:&[(f32,f32,f32)])->(f32,f32){
    let t=(seconds/period).fract();
    for pair in points.windows(2){
        let (start,x,y)=pair[0];
        let (end,u,v)=pair[1];
        if t<=end{
            let k=ease_in_out((t-start)/(end-start));
            return (x+(u-x)*k,y+(v-y)*k);
        }
    }
    (0.,0.)
}

fn background(p:Palette,theme:&str,width:f32,height:f32,seconds:f32,energy:f32)->image::RgbaImage{
    let max=width.max(height);
    let scale=160./max;
    let w=(width*scale).round().max(1.) as usize;
    let h=(height*scale).round().max(1.) as usize;
    let dark=theme=="midnight";
    let stage=theme=="stage";
    let mut pixels=vec![p.bg;w*h];
    let colors=[p.glow_a,p.glow_b,p.glow_c];
    let stops=[(0.,0,0.70),(0.18,1,0.38),(0.30,1,0.64),(0.46,2,0.22),
        (0.60,2,0.58),(0.76,0,0.16),(1.,0,0.70)];
    let strength=if dark{0.16+energy*0.18}else{0.55+energy*0.35};
    let radius=0.75*max*(1.+energy*0.14);
    if !stage{
        for y in 0..h{
            for x in 0..w{
                let dx=(x as f32+0.5)/scale-width*0.5;
                let dy=(y as f32+0.5)/scale-height*0.5;
                let t=(dx.atan2(-dy)/std::f32::consts::TAU-20./360.-seconds/48.).rem_euclid(1.);
                let d=(dx*dx+dy*dy).sqrt()/radius;
                let mask=if d<0.62{1.-0.45*((d-0.30)/0.32).max(0.)}else{0.55*((1.-d)/0.38).max(0.)};
                for pair in stops.windows(2){
                    let (t0,i,a)=pair[0];
                    let (t1,j,b)=pair[1];
                    if t<=t1{
                        let k=(t-t0)/(t1-t0);
                        let left=mix(p.bg,colors[i],a*colors[i].a);
                        let right=mix(p.bg,colors[j],b*colors[j].a);
                        pixels[y*w+x]=mix(p.bg,mix(left,right,k),mask*strength);
                        break;
                    }
                }
            }
        }
        blur(&mut pixels,w,h,((if dark{90.}else{70.})*scale).round().clamp(1.,24.) as usize);
    }
    let coords=if dark{
        [(0.20*max,height+0.04*max,0.55),(width-0.13*max,height+0.03*max,0.46),
            (width*0.34+0.2*max,height+0.02*max,0.40)]
    }else if stage{
        [(width-0.10*max,0.,0.48),(0.,0.,0.),(0.,0.,0.)]
    }else{
        [(0.12*max,0.06*max,0.48),(width-0.07*max,height-0.01*max,0.44),
            (width*0.30+0.2*max,height*0.4+0.2*max,0.36)]
    };
    let offsets=[
        motion(seconds,22.,&[(0.,0.,0.),(0.33,0.30,0.12),(0.66,0.12,0.34),(1.,0.,0.)]),
        motion(seconds,28.,&[(0.,0.,0.),(0.33,-0.26,-0.20),(0.66,-0.08,-0.36),(1.,0.,0.)]),
        motion(seconds,34.,&[(0.,0.,0.),(0.25,-0.28,-0.14),(0.5,-0.08,-0.30),(0.75,0.22,-0.08),(1.,0.,0.)]),
    ];
    for (i,(x,y,amount)) in coords.into_iter().enumerate(){
        if amount<=0.{continue;}
        let (cx,cy)=((x+offsets[i].0*width)*scale,(y+offsets[i].1*height)*scale);
        let r=[0.30,0.27,0.2][i]*scale*max*(1.+energy*0.22);
        let alpha=amount*colors[i].a*if stage{0.25+energy*0.3}
            else if dark && i==2{0.32+energy*0.4}else{0.5+energy*0.4};
        for row in 0..h{
            let dy=row as f32+0.5-cy;
            if dy.abs()>r{continue;}
            for col in 0..w{
                let dx=col as f32+0.5-cx;
                let d=(dx*dx+dy*dy).sqrt()/r;
                if d>=1.{continue;}
                let color=&mut pixels[row*w+col];
                *color=mix(*color,colors[i],alpha*(1.-d));
            }
        }
    }
    image::RgbaImage::from_fn(w as u32,h as u32,|x,y|{
        let p=pixels[y as usize*w+x as usize];
        image::Rgba([(p.b*255.+0.5) as u8,(p.g*255.+0.5) as u8,(p.r*255.+0.5) as u8,255])
    })
}

fn grid(f:&mut Frame,seconds:f32,energy:f32){
    let (w,h)=(f.window.w,f.window.h);
    let offset=(seconds/90.).fract()*240.;
    let phase=(seconds/26.).fract();
    let sweep=ease_in_out((phase/0.55).min(1.));
    let beam=if phase<0.12{ease_in_out(phase/0.12)}
        else if phase<0.55{1.-0.1*ease_in_out((phase-0.12)/0.43)}
        else{0.9*(1.-ease_in_out(((phase-0.55)/0.07).min(1.)))};
    let intensity=|x:f32,y:f32,major:bool|{
        let dx=((x+240.-offset)/(w+480.)-0.5)/0.70;
        let dy=((y+240.-offset)/(h+480.)-0.46)/0.62;
        let fade=((0.78-(dx*dx+dy*dy).sqrt())/0.58).clamp(0.,1.);
        let pos=(x+240.-offset+0.268*(y-h*0.5))/(w+480.)+2.4-2.8*sweep;
        let band=(1.-(pos/3.-0.5).abs()*10.).max(0.)*beam;
        let base=fade*if major{0.122}else{0.035}*(0.8+energy*0.4).min(1.);
        let mut color=mix(rgba(0x96aaffff),rgba(0xbeafffff),band);
        color.a=base+band*0.22;
        color
    };
    for vertical in [true,false]{
        let (limit,span)=if vertical{(w,h)}else{(h,w)};
        let mut i=-5;
        loop{
            let coord=48.*i as f32+offset;
            if coord>=limit{break;}
            if coord>=0.{
                let major=i%5==0;
                let step=span/8.;
                for j in 0..8{
                    let t=step*j as f32;
                    if vertical{
                        let a=intensity(coord,t,major);
                        let b=intensity(coord,t+step,major);
                        if a.a+b.a>0.003{f.fill(rect(coord,t,1.,step),0.,gradient(a,b));}
                    }else{
                        let c=intensity(t+step*0.5,coord,major);
                        if c.a>0.002{f.fill(rect(t,coord,step,1.),0.,c);}
                    }
                }
            }
            i+=1;
        }
    }
}

fn stars(f:&mut Frame,seconds:f32,energy:f32){
    let (w,h)=(f.window.w,f.window.h);
    for (i,(dx,dy,sx,sy,r,col)) in [
        (173.,149.,0.,0.,1.3,0xa995ffe6),(241.,211.,61.,37.,1.3,0xffb547d9),
        (97.,113.,23.,71.,1.,0xffffff80),(311.,277.,0.,0.,1.6,0x7a5cffcc),
        (199.,263.,0.,0.,1.4,0xffb547b3),
    ].into_iter().enumerate(){
        let near=i<3;
        let t=if near{(seconds/120.).fract()}else{1.-(seconds/200.).fract()};
        let (sn,cs)=(t*4f32.to_radians()).sin_cos();
        let mut yy=-300.+sy+dy*0.5;
        while yy<h+300.{
            let mut xx=-300.+sx+dx*0.5;
            while xx<w+300.{
                let x=(xx-w*0.5)*cs-(yy-h*0.5)*sn+w*0.5+t*173.;
                let y=(xx-w*0.5)*sn+(yy-h*0.5)*cs+h*0.5-t*149.;
                if x>=0. && y>=0. && x<w && y<h{
                    let x1=(xx+300.)/(w+600.);
                    let y1=(yy+300.)/(h+600.);
                    let a=if near{(x1-0.68)/0.45}else{(x1-0.65)/0.4};
                    let b=if near{(y1-0.45)/0.55}else{(y1-0.5)/0.5};
                    let k=if near{0.75}else{0.70};
                    let alpha=((k-(a*a+b*b).sqrt())/(k-0.1)).clamp(0.,1.);
                    let alpha=alpha*if near{0.55+energy*0.45}else{0.6};
                    if alpha>0.01{f.fill(rect(x-r,y-r,2.*r,2.*r),r,rgba(col).opacity(alpha));}
                }
                xx+=dx;
            }
            yy+=dy;
        }
    }
}

fn rain(f:&mut Frame,seconds:f32,energy:f32,player:Rect){
    let mut y=f.window.h-1.;
    while y>=0.{
        if y<=player.y || y>=player.bottom(){f.fill(f.window.row(y,1.),0.,rgba(0x00000038));}
        else{
            f.fill(rect(0.,y,player.x,1.),0.,rgba(0x00000038));
            f.fill(rect(player.right(),y,f.window.w-player.right(),1.),0.,rgba(0x00000038));
        }
        y-=3.;
    }
    if seconds<=0.{return;}
    // Derive a stable column sequence from time. No unbounded trail list and
    // no catch-up simulation after minimizing or changing the window size.
    let tick=(seconds*20.) as i32;
    let seed=|t:u32|t.wrapping_mul(2654435761).rotate_left(11).wrapping_mul(314159);
    let rows=(f.window.h/16.).ceil() as i32;
    let chars="アイウエオカキクケコサシスセソタチツテトナニヌネノ0123456789VRCAST{}<>/=+*".chars().collect::<Vec<_>>();
    for col in 0..(f.window.w/16.).ceil() as u32{
        let initial=seed(col)%50;
        let x=col as f32*16.;
        let period=rows+14+(seed(col+1)%47) as i32;
        for tail in 0..18.min(tick){
            let t=tick-tail-initial as i32;
            if t<0{break;}
            let y=((t%period)-1) as f32*16.;
            if y<0. || y>=f.window.h || (x>player.x && x+16.<player.right() &&
                y>player.y && y+16.<player.bottom()){continue;}
            let n=seed(t as u32^seed(col));
            let ch=chars[n as usize%chars.len()];
            let c=if n%25==0{rgba(0xeaffefff)}else{rgba(0x00ff6aff)};
            let alpha=(0.32+energy*0.35)*0.84f32.powi(tail);
            f.verbatim(rect(x,y,18.,16.),ch.encode_utf8(&mut [0;4]),"JetBrains Mono",16.,400.,c.opacity(alpha),TextAlign::Left);
        }
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn monitor_blur_has_bounded_cost_and_falls_off(){
        let map=shadow_map(960.,540.);
        let at=|x,y|map.get_pixel(x,y)[3];
        assert_eq!(map.width(),160);
        assert_eq!(at(0,0),0);
        assert!(at(80,54)>100);
        assert!(at(22,54)<at(28,54));
        assert_eq!(at(24,54),at(135,54));
    }
    #[test]
    fn small_texture_and_constant_preservation(){
        let mut solid=vec![rgba(0x101010ff);15];
        blur(&mut solid,5,3,7);
        assert!(solid.iter().all(|color|(color.r-16./255.).abs()<1e-5 && (color.a-1.).abs()<1e-5));
        for name in crate::artwork::THEMES{
            let palette=crate::artwork::theme(name);
            let image=background(palette,name,8192.,4320.,17.,0.75);
            assert!(image.width()<=160 && image.height()<=160);
            assert!(image.pixels().all(|p|p[3]==255));
        }
    }
    #[test]
    fn effects_are_optional_and_loops_are_continuous(){
        for name in ["terminal","minimal","minimal-light"]{assert!(!alive(name));}
        for name in ["terminal","projector","broadcast","minimal-light"]{assert!(!reflected_light(name));}
        let p=crate::artwork::theme("midnight");
        let a=background(p,"midnight",1180.,760.,0.,0.);
        let b=background(p,"midnight",1180.,760.,0.,0.);
        let c=background(p,"midnight",1180.,760.,12.,0.9);
        assert_eq!(a,b);
        assert_ne!(a,c);
        let path=[(0.,0.,0.),(0.5,2.,5.),(1.,0.,0.)];
        assert_eq!(motion(0.,22.,&path),motion(22.,22.,&path));
    }
}
