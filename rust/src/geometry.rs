//! Geometry in logical pixels, before DPI scaling. One rectangle drives the GPUI
//! painter, pointer hit tests, keyboard navigation and offline layout probes.
use gpui::{Bounds, Pixels, Point, point, px, size};

#[derive(Debug, Copy, Clone, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

pub const fn rect(x: f32, y: f32, w: f32, h: f32) -> Rect {
    Rect { x, y, w, h }
}

impl Rect {
    pub fn right(self) -> f32 { self.x + self.w }
    pub fn bottom(self) -> f32 { self.y + self.h }
    pub fn cx(self) -> f32 { self.x + self.w * 0.5 }
    pub fn cy(self) -> f32 { self.y + self.h * 0.5 }
    pub fn inset(self, x: f32, y: f32) -> Self {
        rect(self.x + x, self.y + y, (self.w - x*2.).max(0.), (self.h - y*2.).max(0.))
    }
    pub fn at(self, x: f32, y: f32, w: f32, h: f32) -> Self {
        rect(self.x+x, self.y+y, w, h)
    }
    pub fn offset(self, x: f32, y: f32) -> Self { self.at(x, y, self.w, self.h) }
    pub fn centered(self, w: f32, h: f32) -> Self {
        rect(self.cx()-w/2., self.cy()-h/2., w, h)
    }
    pub fn square(self, side: f32) -> Self { self.centered(side, side) }
    pub fn row(self, y: f32, h: f32) -> Self { self.at(0., y, self.w, h) }
    pub fn col(self, x: f32, w: f32) -> Self { self.at(x, 0., w, self.h) }
    pub fn left(self, w: f32) -> Self { self.col(0., w) }
    pub fn end(self, w: f32) -> Self { self.col(self.w-w, w) }
    pub fn skip(self, w: f32) -> Self { self.col(w, (self.w-w).max(0.)) }
    pub fn trim(self, end: f32) -> Self { self.left((self.w-end).max(0.)) }
    pub fn contains(self, point: Point<Pixels>) -> bool {
        let (x,y) = (f32::from(point.x), f32::from(point.y));
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }
    pub fn intersect(self, other: Self) -> Self {
        let (x,y) = (self.x.max(other.x),self.y.max(other.y));
        rect(x,y,(self.right().min(other.right())-x).max(0.),(self.bottom().min(other.bottom())-y).max(0.))
    }
    pub fn visible(self) -> bool { self.w > 0. && self.h > 0. }
    pub fn bounds(self) -> Bounds<Pixels> {
        Bounds::new(point(px(self.x),px(self.y)),size(px(self.w.max(0.)),px(self.h.max(0.))))
    }
    pub fn zoom(self, anchor: Self, by: f32, dy: f32) -> Self {
        rect(anchor.cx() + (self.x-anchor.cx())*by, anchor.cy()+(self.y-anchor.cy())*by+dy, self.w*by,self.h*by)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Layout {
    pub window: Rect,
    pub top: Rect,
    pub stage: Rect,
    pub toolbar: Rect,
    pub player: Rect,
    pub deck: Rect,
    pub side: Rect,
    pub footer: Rect,
    pub short: bool,
    pub narrow: bool,
    pub side_head: f32,
}

impl Layout {
    pub fn new(w: f32, h: f32, deck_height: f32) -> Self {
        let short = h <= 760.;
        let compact = w <= 1320.;
        let narrow = w <= 1140.;
        let (header, footer, side_head) = if short { (52., 32., 60.) } else { (60., 36., 68.) };
        let (pad_x, pad_y, gap) = if short { (18.,12.,10.) } else if compact { (18.,16.,12.) } else { (24.,20.,16.) };
        let sidebar = if compact { 340. } else { 400. };
        let stage = rect(0., header, w-sidebar, h-header-footer);
        let side = rect(stage.right(), header, sidebar, stage.h);
        let body = stage.inset(pad_x,pad_y);
        let toolbar = body.row(0.,44.);
        let deck = body.row(body.h-deck_height, deck_height);
        let y = toolbar.bottom()+gap;
        let end = deck.y - if deck_height > 0. { gap } else { 0. };
        Self {
            window: rect(0.,0.,w,h), top: rect(0.,0.,w,header),
            stage, toolbar, player: rect(body.x,y,body.w,(end-y).max(0.)), deck, side,
            footer: rect(0.,h-footer,w,footer), short, narrow, side_head,
        }
    }
}

/// Invert the x coordinate of a CSS timing curve. Applying t directly to the
/// y polynomial changes both the apparent duration and the first visible frame.
pub fn bezier(t: f32, x1: f32, y1: f32, x2: f32, y2: f32) -> f32 {
    if t <= 0. || t >= 1. { return t.clamp(0.,1.); }
    fn axis(u:f32,a:f32,b:f32)->f32 {
        let v = 1.-u;
        3.*v*v*u*a + 3.*v*u*u*b + u*u*u
    }
    let (mut lo, mut hi)=(0.,1.);
    for _ in 0..18 {
        let u=(lo+hi)*0.5;
        if axis(u,x1,x2) < t { lo=u; } else { hi=u; }
    }
    axis((lo+hi)*0.5,y1,y2)
}

pub fn ease(t: f32) -> f32 { bezier(t,0.2,0.8,0.2,1.) }
pub fn ease_in_out(t: f32) -> f32 { bezier(t,0.42,0.,0.58,1.) }

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn published_player_positions_and_first_run_hint() {
        for (w, h, deck, monitor) in [
            (980.,640.,82.,rect(18.,118.,604.,386.)),
            (1180.,760.,70.,rect(18.,118.,804.,518.)),
            (1440.,900.,78.,rect(24.,140.,992.,610.)),
        ] {
            let frame=Layout::new(w,h,deck);
            assert_eq!(frame.player,monitor);
            assert!(frame.player.bottom()<frame.deck.y);
            assert_eq!(frame.side.bottom(),frame.footer.y);
            assert_eq!(frame.stage.right(),frame.side.x);
        }
    }
    #[test]
    fn curves_are_bounded_and_keep_endpoints() {
        let mut last=0.;
        for frame in 0..=180 {
            let y=ease(frame as f32/180.);
            assert!((last..=1.).contains(&y));
            last=y;
        }
        assert_eq!(ease(0.),0.);
        assert_eq!(ease(1.),1.);
        assert!((ease_in_out(0.5)-0.5).abs()<0.0001);
    }
}
