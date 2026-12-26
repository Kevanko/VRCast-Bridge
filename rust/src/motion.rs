//! Short-lived button transitions. Sampling happens on presented frames
//! only. A pointer that stays over a button must not keep the window awake.
use crate::geometry::ease;
use std::time::Instant;

const HOVER_MS:f32=150.;
const PRESS_MS:f32=120.;

#[derive(Default)]
pub struct Controls{
    hover:Vec<Tween>,
    press:Vec<Tween>,
    current:Feedback,
}

struct Tween{
    id:String,
    start:Instant,
    from:f32,
    to:f32,
}

#[derive(Default,Clone)]
pub struct Feedback{
    hover:Vec<(String,f32)>,
    press:Vec<(String,f32)>,
}

impl Tween{
    fn at(&self,now:Instant,ms:f32)->(f32,bool){
        // CSS shortens a reversing transition proportionally to the progress
        // made, so leaving a button after one frame cannot cause a jump.
        let span=ms*(self.to-self.from).abs();
        let elapsed=now.saturating_duration_since(self.start).as_secs_f32()*1000.;
        if span<=0. || elapsed>=span{return (self.to,false);}
        (self.from+(self.to-self.from)*ease(elapsed/span),true)
    }
}

fn update(track:&mut Vec<Tween>,next:&str,now:Instant,ms:f32,values:&mut Vec<(String,f32)>)->bool{
    let mut running=false;
    values.clear();
    let mut found=false;
    track.retain_mut(|step|{
        let target=if step.id==next {found=true;1.}else{0.};
        let (value,mut active)=step.at(now,ms);
        if step.to!=target{
            step.from=value;
            step.to=target;
            step.start=now;
            active=target!=value;
        }
        running|=active;
        if active || value>0.{
            values.push((step.id.clone(),value));
            true
        }else{false}
    });
    if !found && !next.is_empty(){
        track.push(Tween{id:next.into(),start:now,from:0.,to:1.});
        values.push((next.into(),0.));
        running=true;
    }
    running
}

impl Controls{
    pub fn tick(&mut self,hover:&str,press:&str,now:Instant,reduced:bool,frame:Option<f32>)->bool{
        if reduced || frame.is_some(){
            self.hover.clear();
            self.press.clear();
            self.current=Feedback::sample(hover,press,frame.unwrap_or(200.));
            return false;
        }
        let hot=update(&mut self.hover,hover,now,HOVER_MS,&mut self.current.hover);
        let down=update(&mut self.press,press,now,PRESS_MS,&mut self.current.press);
        hot || down
    }
    pub fn current(&self)->Feedback{self.current.clone()}
}

impl Feedback{
    fn sample(hover:&str,press:&str,ms:f32)->Self{
        let mut sample=Self::default();
        if !hover.is_empty(){
            let color=if press.is_empty(){ease(ms/HOVER_MS)}else{1.};
            sample.hover.push((hover.into(),color));
        }
        if !press.is_empty(){sample.press.push((press.into(),ease(ms/PRESS_MS)));}
        sample
    }
    pub fn heat(&self,id:&str)->f32{
        self.hover.iter().find(|r|r.0==id).map_or(0.,|r|r.1)
    }
    pub fn scale(&self,id:&str,pressed:f32)->f32{
        self.press.iter().find(|r|r.0==id).map_or(1.,|r|1.-(1.-pressed)*r.1)
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    use std::time::Duration;
    #[test]
    fn held_controls_and_reduced_motion_stop_scheduling_frames(){
        let mut c=Controls::default();
        let t=Instant::now();
        assert!(c.tick("a","a",t,false,None));
        assert_eq!(c.current().heat("a"),0.);
        assert!(!c.tick("a","a",t+Duration::from_millis(151),false,None));
        assert_eq!(c.current().heat("a"),1.);
        assert_eq!(c.current().scale("a",0.94),0.94);
        assert!(c.tick("a","",t+Duration::from_millis(201),false,None));
        assert!(!c.tick("a","",t+Duration::from_millis(330),false,None));
        assert_eq!(c.current().scale("a",0.94),1.);
        assert!(!c.tick("b","",t+Duration::from_millis(340),true,None));
        assert_eq!(c.current().heat("b"),1.);
    }
    #[test]
    fn interrupted_hover_preserves_current_color_then_cools_down(){
        let mut c=Controls::default();
        let t=Instant::now();
        c.tick("a","",t,false,None);
        let halfway=t+Duration::from_millis(34);
        c.tick("a","",halfway,false,None);
        let initial=c.current().heat("a");
        assert!(initial>0. && initial<1.);
        c.tick("b","",halfway,false,None);
        assert_eq!(c.current().heat("a"),initial);
        c.tick("b","",halfway+Duration::from_millis(12),false,None);
        assert!(c.current().heat("a")<initial);
        assert!(c.current().heat("b")>0.);
        assert!(!c.tick("b","",halfway+Duration::from_millis(151),false,None));
        assert_eq!(c.current().heat("a"),0.);
        assert_eq!(c.current().heat("b"),1.);
    }
}
