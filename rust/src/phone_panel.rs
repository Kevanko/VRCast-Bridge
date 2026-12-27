//! Only the visible pairing panel needs a periodic address and PIN refresh.
use crate::{Bridge, edit::Edit, geometry::Rect, model::{Panel, Ui,string},painting::{Button,Frame,Role}};
use gpui::{Context, Task, TextAlign, rgb};
use serde_json::{Value,json};
use std::time::Duration;

#[derive(Default)]
pub struct PhonePanel {
    poll:Option<Task<()>>,
    generation:u64,
    pending:bool,
    port:Option<u64>,
    code:Option<PairingCode>,
}

// Keep the byte-mode layout and visual mask preference of the bundled
// public/vendor/qrcode.js. The library produces every QR module including
// format metadata. Only the visual ranking of the eight candidates differs.
struct PairingCode {
    size:usize,
    dark:Vec<bool>,
}

impl PairingCode {
    fn new(text:&str)->Option<Self>{
        use qrcode::{bits::Bits,canvas::{Canvas,MaskPattern::*},EcLevel,Version};
        let level=EcLevel::M;
        // LAN addresses fit the small standard versions. For an unusually
        // long address leave version and mask selection to the library.
        for n in 1..=6 {
            let version=Version::Normal(n);
            let mut bits=Bits::new(version);
            if text.len()*8+12>bits.max_len(level).ok()?{continue;}
            bits.push_byte_data(text.as_bytes()).ok()?;
            bits.push_terminator(level).ok()?;
            let (data,check)=qrcode::ec::construct_codewords(&bits.into_bytes(),version,level).ok()?;
            let mut base=Canvas::new(version,level);
            base.draw_all_functional_patterns();
            base.draw_data(&data,&check);
            let size=17+4*n as usize;
            return [Checkerboard,HorizontalLines,VerticalLines,DiagonalLines,LargeCheckerboard,Fields,Diamonds,Meadow]
                .into_iter().map(|mask|{
                    let mut canvas=base.clone();
                    canvas.apply_mask(mask);
                    let dark=(0..size*size).map(|i|canvas.get((i%size) as i16,(i/size) as i16).is_dark()).collect();
                    Self{size,dark}
                }).min_by_key(Self::score);
        }
        let code=qrcode::QrCode::new(text.as_bytes()).ok()?;
        let size=code.width();
        let dark=(0..size*size).map(|i|code[(i%size,i/size)]==qrcode::Color::Dark).collect();
        Some(Self{size,dark})
    }

    fn score(&self)->usize{
        let n=self.size;
        // The reference evaluates contrast with the format modules blank,
        // before filling them with the selected mask's identifier.
        let metadata=|i:usize|(i<9 && i!=6) || i>=n-8;
        let bits:Vec<_>=self.dark.iter().enumerate().map(|(i,&dark)|{
            let (x,y)=(i%n,i/n);
            dark && !(x==8 && metadata(y) || y==8 && metadata(x))
        }).collect();
        let mut points=0;
        for y in 0..n{
            for x in 0..n{
                let i=y*n+x;
                let mut same=0;
                for row in y.saturating_sub(1)..=(y+1).min(n-1){
                    for col in x.saturating_sub(1)..=(x+1).min(n-1){
                        same+=usize::from(bits[row*n+col]==bits[i]);
                    }
                }
                if same>=7{points+=same-3;}
                if x+1<n && y+1<n && [i+1,i+n,i+n+1].iter().all(|&j|bits[j]==bits[i]){points+=3;}
                let finder=|step:usize|[true,false,true,true,true,false,true].into_iter()
                    .enumerate().all(|(k,bit)|bits[i+step*k]==bit);
                if x+7<=n && finder(1){points+=40;}
                if y+7<=n && finder(n){points+=40;}
            }
        }
        let dark=bits.into_iter().filter(|b|*b).count();
        points*n*n+100*(dark*2).abs_diff(n*n)
    }
}

fn visible(ui:&Ui,shown:bool)->bool{
    shown && ui.config()["lanAccess"]==true && ui.pending_config["lanAccess"].is_null()
        && ui.section=="setPhone" && !ui.closing
        && (ui.panel==Panel::Settings || ui.panel==Panel::Select && ui.data["select"]["parent"]=="settings")
}

impl PhonePanel {
    #[cfg(feature="qa")]
    pub fn fixture(&mut self,ui:&mut Ui,info:&Value){
        self.invalidate(ui);
        if info.is_object(){
            self.pending=true;
            self.apply(ui,Some(self.generation),Some(info.clone()));
        }
    }

    fn invalidate(&mut self,ui:&mut Ui) {
        self.poll=None;
        self.generation=self.generation.wrapping_add(1);
        self.pending=false;
        self.code=None;
        if let Some(fields)=ui.data.as_object_mut(){
            for name in ["phoneUrl","pin","phoneQr","phoneNote"]{fields.remove(name);}
        }
    }

    fn apply(&mut self,ui:&mut Ui,revision:Option<u64>,result:Option<Value>)->bool {
        if revision!=Some(self.generation) || !self.pending{return false;}
        self.pending=false;
        let result=result.as_ref();
        if let Some(info)=result && info["lanAccess"]!=false
            && let (Some(base),Some(pin))=(info["addresses"][0].as_str().filter(|s|!s.is_empty()),info["pin"].as_str())
            && pin.len()==6 && pin.as_bytes().iter().all(u8::is_ascii_digit){
            let text=format!("{base}/m#{pin}");
            if ui.data["phoneQr"]==text{return false;}
            self.code=PairingCode::new(&text);
            ui.data["phoneUrl"]=format!("{base}/m").into();
            ui.data["phoneQr"]=text.into();
            ui.data["pin"]=format!("{} {}",&pin[..3],&pin[3..]).into();
            ui.data["phoneNote"]=Value::Null;
            return true;
        }
        let note=match result{
            None=>"Не удалось получить адрес",
            Some(info) if info["lanAccess"]==false=>"Доступ с телефона выключен",
            Some(_)=>"Нет сети Wi-Fi",
        };
        if ui.data["phoneNote"]==note{return false;}
        self.code=None;
        for key in ["phoneUrl","pin","phoneQr"]{ui.data[key]=Value::Null;}
        ui.data["phoneNote"]=note.into();
        true
    }
}

impl Bridge{
    pub fn phone_card(&self,f:&mut Frame,r:Rect)->f32{
        let p=f.palette;
        let url=string(&self.ui.data["phoneUrl"],"");
        let address=if url.is_empty(){string(&self.ui.data["phoneNote"],"Проверяю адрес…")}else{url};
        let pin=string(&self.ui.data["pin"],"--- ---");
        let title="Наведите камеру телефона на код";
        let description="Пульт откроется в браузере, ставить ничего не нужно. Телефон и компьютер — в одной сети Wi-Fi.";
        let col=r.skip(197.).trim(19.);
        let heading_h=22.39*f.scale;
        let heading=heading_h*f.wrapped(title,col.w,16.,600.).len() as f32;
        let line_h=19.5*f.scale;
        let body=line_h*f.wrapped(description,col.w,13.,400.).len() as f32;
        let label_h=18.19*f.scale;
        let pin_h=(23.*f.scale).round()+8.;
        let mono="JetBrains Mono";
        let link_w=52.+f.control_face_width(address,mono,13.,400.);
        let pin_w=20.+f.measure_face(pin,mono,18.,600.,0.12);
        let mut cells=[Rect::default();4];
        let mut heights=[0_f32;4];
        let mut row=0;
        let mut left=0.;
        for (i,(width,h)) in [(f.measure("Или откройте",13.,400.),label_h),(link_w,34.),
                (f.measure("и введите код",13.,400.),label_h),(pin_w,pin_h)].into_iter().enumerate(){
            let width=width.min(col.w);
            if left>0. && left+width>col.w{row+=1;left=0.;}
            cells[i]=col.at(left,row as f32,width,h);
            heights[row]=heights[row].max(h);
            left+=width+8.;
        }
        let manual=heights.iter().sum::<f32>()+row as f32*8.;
        let content=heading+body+manual+30.+32.;
        let card=r.row(0.,38.+content.max(156.));
        f.mark("phoneCard",card);
        f.plate(card,16.,p.surface,1.,p.edge);
        let area=card.skip(19.).left(156.).square(156.);
        f.mark("phoneQr",area);
        f.fill(area,12.,rgb(0xffffff));
        if let Some(code)=&self.phone.code{
            let width=code.size;
            let pos=|n:usize|10.+(136.*n as f32/width as f32).round();
            // Merge adjacent dark modules into uninterrupted horizontal runs.
            // Rounded shared boundaries avoid seams on fractional DPI scales.
            for y in 0..width{
                let mut x=0;
                while x<width{
                    if !code.dark[y*width+x]{x+=1;continue;}
                    let start=x;
                    while x<width && code.dark[y*width+x]{x+=1;}
                    f.fill(area.at(pos(start),pos(y),pos(x)-pos(start),pos(y+1)-pos(y)),0.,rgb(0));
                }
            }
        }
        let col=card.skip(197.).trim(19.).centered(col.w,content);
        f.mark("phone-copy",col);
        f.paragraph(col.row(0.,heading),title,16.,600.,heading_h,p.text,false);
        f.paragraph(col.row(heading+10.,body),description,13.,400.,line_h,p.muted,false);
        let start=col.row(heading+body+20.,manual);
        f.mark("phone-manual",start);
        for cell in &mut cells{
            let index=(cell.y-r.y).round() as usize;
            cell.y=start.y+heights[..index].iter().sum::<f32>()+index as f32*8.+(heights[index]-cell.h)/2.;
        }
        let [open,link,enter,badge]=cells;
        f.text(open,"Или откройте",13.,400.,p.muted);
        f.hit("phoneLinkCopy",link,Role::Button,!url.is_empty(),"Скопировать адрес");
        let old=f.press("phoneLinkCopy",link,0.96);
        f.plate(link,10.,p.bg,1.,if f.hover=="phoneLinkCopy"{p.accent_line}else{p.edge_strong});
        let text=link.skip(13.).trim(39.);
        f.mark("phoneLink",text.centered(text.w,(17.*f.scale).round()));
        f.verbatim(text,address,mono,13.,400.,p.text,TextAlign::Left);
        f.icon(link.trim(13.).end(16.),"copy",16.,p.muted);
        f.transform=old;
        f.text(enter,"и введите код",13.,400.,p.muted);
        f.mark("phonePin",badge);
        f.fill(badge,8.,p.raise);
        f.tracked(badge,pin,mono,18.,600.,p.text,TextAlign::Center,0.12);
        let new=col.row(content-32.,32.).left(f.button_width("Новый код",13.,500.,22.,92.).min(col.w));
        f.button("phonePinNew",new,"","Новый код",Button::Normal,true,"");
        card.h
    }

    pub fn paired_devices(&mut self,f:&mut Frame,r:Rect)->f32{
        let p=f.palette;
        let mut y=18.19*f.scale;
        f.mark("sub-title",r.row(0.,y));
        f.text(r.row(0.,y),"Запомненные устройства",13.,600.,p.muted);
        let phones=self.ui.config()["pairedPhones"].as_array().map(Vec::as_slice).unwrap_or_default();
        if phones.is_empty(){
            let hint="Пока ни одного. Устройство запомнится после первого входа по коду.";
            let area=r.row(y+2.,18.*f.wrapped(hint,r.w,12.,400.).len() as f32);
            f.mark("pairedEmpty",area);
            f.paragraph(area,hint,12.,400.,18.,p.muted,false);
            return y+2.+area.h;
        }
        y+=6.;
        f.mark("pairedList",r.row(y,44.*phones.len() as f32));
        for (i,phone) in phones.iter().enumerate(){
            let key=string(&phone["id"],"");
            let row=r.row(y,44.);
            if i+1<phones.len(){f.fill(row.row(43.,1.),0.,p.edge);}
            let active=self.ui.data["phoneEdit"]==key;
            let title=string(&phone["name"],"Телефон");
            let save=if active{"Сохранить"}else{"Переименовать"};
            let cancel=if active{"Отмена"}else{"Забыть"};
            let a=22.+f.measure(save,13.,500.);
            let b=22.+f.measure(cancel,13.,500.);
            let max=(row.w-a-b-20.).max(1.);
            let width=if active{max.min(240.*f.scale)}else{max.min(f.measure_face(title,f.font,14.,600.,0.))};
            let body=row.left(width);
            let first=row.at(width+10.,6.,a,32.);
            let second=row.at(width+20.+a,6.,b,32.);
            if active{
                let enabled=self.ui.data["phoneSaving"]!=true;
                self.inputs.entry("phoneName".into()).or_default().paint(f,"phoneName",body.row(2.,40.),"",14.);
                f.button("savePhone",first,"",save,Button::Plain,enabled,"");
                f.button("cancelPhone",second,"",cancel,Button::Plain,enabled,"");
            }else{
                f.verbatim(body,title,f.font,14.,600.,p.text,TextAlign::Left);
                f.button(&format!("renamePhone:{key}"),first,"",save,Button::Plain,true,"");
                let forget=format!("removePhone:{key}");
                f.hit(&forget,second,Role::Button,true,cancel);
                f.center(second,cancel,13.,500.,p.live_text);
            }
            y+=44.;
        }
        let text="Забыть все устройства";
        f.button("phoneUnpair",r.row(y+10.,36.).left(30.+f.measure(text,13.,500.)),"",text,Button::Normal,true,"");
        y+46.
    }

    pub fn edit_phone_name(&mut self,key:&str){
        if self.ui.data["phoneSaving"]==true{return;}
        let Some(row)=self.ui.config()["pairedPhones"].as_array().and_then(|v|v.iter().find(|r|r["id"]==key)) else{return};
        let mut edit=Edit::from(string(&row["name"],"").to_owned());
        edit.limit=40;
        edit.all();
        self.ui.data["phoneEdit"]=key.into();
        self.inputs.insert("phoneName".into(),edit);
        self.ui.focus="phoneName".into();
    }

    pub fn finish_phone_edit(&mut self){
        if let Some(id)=self.ui.data["phoneEdit"].as_str(){
            if self.ui.section=="setPhone"{self.ui.focus=format!("renamePhone:{id}");}
            self.ui.data["phoneEdit"]=Value::Null;
        }
        self.inputs.remove("phoneName");
    }

    pub fn clear_phone(&mut self){
        self.phone.invalidate(&mut self.ui);
    }

    fn fetch_phone(&mut self){
        if self.phone.pending{return;}
        self.phone.generation=self.phone.generation.wrapping_add(1);
        let body=json!({"_revision":self.phone.generation});
        if let Some(desktop)=&self.desktop{
            self.phone.pending=desktop.commands.try_send(("GET".into(),"/api/lan-info".into(),body)).is_ok();
        }
    }

    pub fn watch_phone(&mut self,cx:&mut Context<Self>){
        let Some(desktop)=self.desktop.as_ref() else{return};
        let shown=visible(&self.ui,desktop.view.borrow().visible);
        let port=self.ui.status["port"].as_u64();
        if self.phone.poll.is_some() && (!shown || self.phone.port!=port){
            self.clear_phone();
        }
        if !shown || self.phone.poll.is_some(){return;}
        self.phone.port=port;
        self.fetch_phone();
        self.phone.poll=Some(cx.spawn(async move|weak,cx|{
            loop{
                cx.background_executor().timer(Duration::from_secs(4)).await;
                if weak.update(cx,|v,_|v.fetch_phone()).is_err(){break;}
            }
        }));
    }

    pub fn receive_phone(&mut self,reply:crate::desktop::Reply,cx:&mut Context<Self>){
        if self.phone.apply(&mut self.ui,reply.revision,reply.result.ok()){cx.notify();}
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn only_a_visible_enabled_phone_panel_polls(){
        let mut ui=Ui::default();
        ui.on_status(json!({"config":{"lanAccess":true}}));
        ui.section="setPhone".into();
        assert!(!visible(&ui,true));
        ui.open(Panel::Settings);
        assert!(visible(&ui,true));
        assert!(!visible(&ui,false));
        ui.choose(json!({"lanAccess":false}));
        assert!(!visible(&ui,true));
    }
    #[test]
    fn stale_pin_and_repeated_address_do_not_repaint(){
        let mut ui=Ui::default();
        let data=||Some(json!({"addresses":["http://127.0.0.1:4717"],"pin":"000000"}));
        let mut panel=PhonePanel{generation:10,pending:true,..Default::default()};
        panel.invalidate(&mut ui);
        panel.pending=true;
        assert!(!panel.apply(&mut ui,Some(10),data()));
        assert!(panel.pending && panel.code.is_none());
        assert!(panel.apply(&mut ui,Some(11),data()));
        assert!(panel.code.is_some());
        assert_eq!(ui.data["phoneUrl"],"http://127.0.0.1:4717/m");
        panel.pending=true;
        assert!(!panel.apply(&mut ui,Some(11),data()));
        panel.pending=true;
        assert!(panel.apply(&mut ui,Some(11),Some(json!({"addresses":[]}))));
        assert!(panel.code.is_none() && ui.data["pin"].is_null() && ui.data["phoneUrl"].is_null());
    }
}
