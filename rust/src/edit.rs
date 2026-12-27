//! Single-line text model. Native IME ranges are UTF-16, Rust indexes are
//! UTF-8 bytes. Character and word commands use Unicode boundaries.
use crate::{Bridge,geometry::Rect,painting::{Frame,Role}};
use gpui::{Bounds,Context,EntityInputHandler,Pixels,Point,ShapedLine,TextAlign,UTF16Selection,Window,px};
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;

#[derive(Default, Debug)]
pub struct Edit {
    pub value:String,
    pub anchor:usize,
    pub caret:usize,
    pub marked:Option<Range<usize>>,
    pub offset:f32,
    pub limit:usize,
    pub secret:bool,
    pointer_line:Option<(Rect,ShapedLine)>,
    pointer_word:Option<Range<usize>>,
    undo:Vec<(String,usize,usize)>,
    redo:Vec<(String,usize,usize)>,
}

fn to_byte(text:&str,index:usize)->usize{
    let mut pos=0;
    for (i,c) in text.char_indices(){
        pos+=c.len_utf16();
        if pos>index{return i;}
    }
    text.len()
}

impl Edit {
    pub fn from(value:String)->Self{
        Self{caret:value.len(),anchor:value.len(),value,..Default::default()}
    }
    pub fn selection(&self)->Range<usize>{self.anchor.min(self.caret)..self.anchor.max(self.caret)}
    fn range(&self,r:Range<usize>)->Range<usize>{
        to_byte(&self.value,r.start)..to_byte(&self.value,r.end.max(r.start))
    }
    fn utf16(&self,r:Range<usize>)->Range<usize>{
        self.value[..r.start].encode_utf16().count()..self.value[..r.end].encode_utf16().count()
    }
    pub fn display_index(&self,pos:usize)->usize{
        if self.secret {self.value[..pos].chars().count()*'•'.len_utf8()}else{pos}
    }
    pub fn byte_index(&self,display:usize)->usize{
        if self.secret {self.value.char_indices().nth(display/'•'.len_utf8()).map_or(self.value.len(),|i|i.0)}
        else{self.value.floor_char_boundary(display.min(self.value.len()))}
    }
    pub fn select(&mut self,at:usize,extend:bool){
        self.caret=self.value.floor_char_boundary(at.min(self.value.len()));
        if !extend {self.anchor=self.caret;}
    }
    pub fn all(&mut self){ self.anchor=0; self.caret=self.value.len(); }
    pub fn step(&mut self,right:bool,extend:bool,by_word:bool){
        let range=self.selection();
        let at=if !by_word && !extend && !range.is_empty() {
            if right {range.end}else{range.start}
        }else if by_word{
            self.word_edge(right)
        }else if right{
            self.caret+self.value[self.caret..].graphemes(true).next().map_or(0,str::len)
        }else{
            self.value[..self.caret].grapheme_indices(true).next_back().map_or(0,|(i,_)|i)
        };
        self.select(at,extend);
    }
    pub fn delete(&mut self,right:bool,by_word:bool){
        if self.selection().is_empty(){self.step(right,true,by_word);}
        self.replace(None,"");
    }
    fn word_edge(&self,right:bool)->usize{
        if self.secret{return if right{self.value.len()}else{0};}
        let words=self.value.split_word_bound_indices().filter(|(_,part)|!part.trim().is_empty());
        if right{
            // Windows moves to the start of the next word. Linux moves to
            // the end of the current word before crossing intervening space.
            words.map(|(start,part)|if cfg!(windows){start}else{start+part.len()})
                .find(|&edge|edge>self.caret).unwrap_or(self.value.len())
        }else{
            words.take_while(|(start,_)|*start<self.caret).last().map_or(0,|(start,_)|start)
        }
    }
    fn word_at(&self,at:usize)->Range<usize>{
        if self.secret{return 0..self.value.len();}
        let at=at.min(self.value.len().saturating_sub(1));
        self.value.split_word_bound_indices().map(|(start,part)|start..start+part.len())
            .find(|range|range.contains(&at)).unwrap_or(at..at)
    }
    fn pointer_index(&self,point:Point<Pixels>,word:bool)->Option<usize>{
        let (r,line)=self.pointer_line.as_ref()?;
        let x=point.x-px(r.x);
        let index=if word{line.index_for_x(x).unwrap_or(line.len())}else{line.closest_index_for_x(x)};
        Some(self.byte_index(index))
    }
    pub fn pointer_down(&mut self,point:Point<Pixels>,clicks:usize,extend:bool){
        self.pointer_word=None;
        if clicks>=3{
            self.all();
            self.pointer_word=Some(self.selection());
        }else if clicks==2{
            let at=self.pointer_index(point,true).unwrap_or(self.value.len());
            let word=self.word_at(at);
            self.anchor=word.start;
            self.caret=word.end;
            self.pointer_word=Some(word);
        }else{
            let at=self.pointer_index(point,false).unwrap_or(self.value.len());
            self.select(at,extend);
        }
    }
    pub fn pointer_drag(&mut self,point:Point<Pixels>){
        let Some(at)=self.pointer_index(point,self.pointer_word.is_some())else{return};
        if let Some(origin)=self.pointer_word.clone(){
            let word=self.word_at(at);
            (self.anchor,self.caret)=if word.start<origin.start{
                (origin.end,word.start)
            }else{
                (origin.start,origin.end.max(word.end))
            };
        }else{
            self.select(at,true);
        }
    }
    pub fn undo(&mut self,redo:bool){
        let (source,dest)=if redo{(&mut self.redo,&mut self.undo)}else{(&mut self.undo,&mut self.redo)};
        if let Some((text,anchor,caret))=source.pop(){
            dest.push((std::mem::replace(&mut self.value,text),self.anchor,self.caret));
            self.anchor=anchor;
            self.caret=caret;
            self.marked=None;
        }
    }
    fn replace(&mut self,range:Option<Range<usize>>,s:&str)->Range<usize>{
        let target=range.map(|r|self.range(r)).or(self.marked.clone()).unwrap_or_else(||self.selection());
        let limit=if self.limit==0 {8192} else {self.limit};
        let remain=self.value.chars().count()-self.value[target.clone()].chars().count();
        let insert:String=s.chars().filter(|c|!c.is_control()).take(limit.saturating_sub(remain)).collect();
        if self.marked.is_none() && !self.secret && (!target.is_empty() || !insert.is_empty()) {
            if self.undo.len()>=32 {self.undo.remove(0);}
            self.undo.push((self.value.clone(),self.anchor,self.caret));
            self.redo.clear();
        }
        let start=target.start;
        self.value.replace_range(target,&insert);
        self.select(start+insert.len(),false);
        self.marked=None;
        start..self.caret
    }
    pub fn paint(&mut self,f:&mut Frame,id:&str,r:Rect,placeholder:&str,size:f32){
        let p=f.palette;
        let active=f.focus==id;
        f.hit(id,r,Role::Input,true,placeholder);
        f.field_bg(r,if r.h>=48.{12.}else{10.},f.hover==id,active);
        let inner=r.inset(if matches!(id,"regionX"|"regionY"|"regionWidth"|"regionHeight"){9.}else{13.},0.);
        let old=f.clip;
        f.clip=old.intersect(inner);
        if self.value.is_empty(){f.text(inner,placeholder,size,400.,p.faint);}
        let text=if self.secret{"•".repeat(self.value.chars().count())}else{self.value.clone()};
        let line=f.line(&text,f.font,size,400.,p.text);
        if active {
            let zoom=f.transform.zoom;
            let x=f32::from(line.x_for_index(self.display_index(self.caret)))/zoom;
            let end=(f32::from(line.width)/zoom-inner.w+2.).max(0.);
            self.offset=self.offset.min(end).min(x).max(x-inner.w+2.).max(0.);
            let left=f32::from(line.x_for_index(self.display_index(self.anchor)))/zoom;
            let cursor=inner.at(left.min(x)-self.offset,(r.h-size*1.35)/2.,(left-x).abs().max(1.),size*1.35);
            f.fill(cursor,0.,if left==x{p.text}else{p.accent.opacity(0.45)});
            f.edit(inner.offset(-self.offset,0.),line.clone());
        }else{
            self.offset=0.;
            f.verbatim(inner,&text,f.font,size,400.,p.text,TextAlign::Left);
        }
        self.pointer_line=f.clip.visible().then(||(f.transform.map(inner.offset(-self.offset,0.)),line));
        f.clip=old;
    }
}

impl Bridge {
    pub fn active_edit(&mut self)->Option<&mut Edit>{ self.inputs.get_mut(&self.ui.focus) }
    pub fn edited(&mut self,w:&mut Window,cx:&mut Context<Self>){
        w.notify_text_input_changed(&self.handle);
        cx.notify();
    }
}

impl EntityInputHandler for Bridge {
    fn text_for_range(&mut self,range:Range<usize>,actual:&mut Option<Range<usize>>,_:&mut Window,_:&mut Context<Self>)->Option<String>{
        let e=self.active_edit()?;
        if e.secret{return None;}
        let r=e.range(range);
        *actual=Some(e.utf16(r.clone()));
        Some(e.value[r].to_owned())
    }
    fn selected_text_range(&mut self,_:bool,_:&mut Window,_:&mut Context<Self>)->Option<UTF16Selection>{
        let e=self.active_edit()?;
        Some(UTF16Selection{range:e.utf16(e.selection()),reversed:e.caret<e.anchor})
    }
    fn set_selected_text_range(&mut self,range:Range<usize>,w:&mut Window,cx:&mut Context<Self>){
        if let Some(e)=self.active_edit(){let r=e.range(range);e.anchor=r.start;e.caret=r.end;}
        w.notify_text_selection_changed(&self.handle);
        cx.notify();
    }
    fn text_length_utf16(&mut self,_:&mut Window,_:&mut Context<Self>)->Option<usize>{
        Some(self.active_edit()?.value.encode_utf16().count())
    }
    fn marked_text_range(&self,_:&mut Window,_:&mut Context<Self>)->Option<Range<usize>>{
        let e=self.inputs.get(&self.ui.focus)?;
        e.marked.clone().map(|r|e.utf16(r))
    }
    fn unmark_text(&mut self,w:&mut Window,cx:&mut Context<Self>){
        if let Some(e)=self.active_edit(){e.marked=None;}
        self.edited(w,cx);
    }
    fn replace_text_in_range(&mut self,range:Option<Range<usize>>,s:&str,w:&mut Window,cx:&mut Context<Self>){
        if let Some(e)=self.active_edit(){e.replace(range,s);}
        self.edited(w,cx);
    }
    fn replace_and_mark_text_in_range(&mut self,range:Option<Range<usize>>,s:&str,selection:Option<Range<usize>>,w:&mut Window,cx:&mut Context<Self>){
        if let Some(e)=self.active_edit(){
            let r=e.replace(range,s);
            if let Some(sel)=selection{
                let segment=&e.value[r.clone()];
                e.anchor=r.start+to_byte(segment,sel.start);
                e.caret=r.start+to_byte(segment,sel.end);
            }
            e.marked=(!r.is_empty()).then_some(r);
        }
        self.edited(w,cx);
    }
    fn bounds_for_range(&mut self,range:Range<usize>,_:Bounds<Pixels>,_:&mut Window,_:&mut Context<Self>)->Option<Bounds<Pixels>>{
        let (r,line)=self.edit_line.as_ref()?;
        let e=self.inputs.get(&self.ui.focus)?;
        let range=e.range(range);
        let x=f32::from(line.x_for_index(e.display_index(range.start)));
        let end=f32::from(line.x_for_index(e.display_index(range.end)));
        Some(r.col(x,(end-x).max(1.)).bounds())
    }
    fn character_index_for_point(&mut self,point:Point<Pixels>,_:&mut Window,_:&mut Context<Self>)->Option<usize>{
        let edit=self.inputs.get(&self.ui.focus)?;
        let i=edit.pointer_index(point,false)?;
        Some(edit.value[..i].encode_utf16().count())
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn edit_unicode_without_splitting_graphemes(){
        let mut e=Edit::from("эпизод👩‍🚀".into());
        e.delete(false,false);
        assert_eq!(e.value,"эпизод");
        e.undo(false);
        assert_eq!(e.value,"эпизод👩‍🚀");
        e.all(); e.replace(None,"Кино\n1");
        assert_eq!(e.value,"Кино1");
        e.replace(Some(0..4),"😀");
        assert_eq!(e.utf16(0..4),0..2);
        assert_eq!(e.range(0..2),0..4);
    }
    #[test]
    fn word_commands_keep_combining_marks_and_emoji_together(){
        let mut edit=Edit::from("Кино 👩‍🚀 се\u{301}рия".into());
        edit.step(false,true,true);
        assert_eq!(&edit.value[edit.selection()],"се\u{301}рия");
        edit.delete(false,true);
        assert_eq!(edit.value,"Кино 👩‍🚀 ");
        edit.delete(false,true);
        assert_eq!(edit.value,"Кино ");
        edit.undo(false);
        assert_eq!(edit.value,"Кино 👩‍🚀 ");
    }
    #[test]
    fn word_selection_respects_punctuation(){
        let mut edit=Edit::from("https://host/видео".into());
        assert_eq!(&edit.value[edit.word_at(10)],"host");
        assert_eq!(&edit.value[edit.word_at(12)],"/");
        assert_eq!(&edit.value[edit.word_at(14)],"видео");
        edit.select(8,false);
        edit.step(true,false,true);
        assert_eq!(edit.caret,12);
        edit.delete(true,true);
        assert_eq!(edit.value,"https://hostвидео");
    }
    #[test]
    fn secret_fields_do_not_keep_an_undo_copy(){
        let mut e=Edit{secret:true,..Default::default()};
        e.replace(None,"данные");e.all();e.delete(false,false);e.undo(false);
        assert_eq!(e.value,"");
    }
}
