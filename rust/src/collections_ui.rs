//! Collection popover navigation and inline editing.
use crate::{Bridge,edit::Edit,model::{Panel,string}};
use serde_json::{json,Value};

fn next(count:usize,focus:usize,key:&str)->usize{
    if count==0{return 0;}
    match key{
        "home"=>0,"end"=>count-1,
        "down"=>(focus+1)%count,"up"=>(focus+count-1)%count,
        _=>focus.min(count-1),
    }
}
fn reveal(index:usize,before:f32,height:f32)->f32{
    let y=index as f32*52.;
    if y<before{y}else{before.max(y+50.-height)}
}

impl Bridge{
    pub fn focus_collection(&mut self,key:&str){
        let Some(list)=self.ui.status["collections"]["collections"].as_array().filter(|v|!v.is_empty())else{
            self.ui.focus="collectionNewName".into();
            return;
        };
        let current=if key=="current"{string(&self.ui.status["collections"]["active"],"")}
            else{self.ui.focus.split_once(':').map_or("",|(_,id)|id)};
        let here=list.iter().position(|v|v["id"]==current).unwrap_or_default();
        let index=next(list.len(),here,key);
        self.ui.focus=format!("collection:{}",string(&list[index]["id"],""));
        if key!="current"{self.ui.keyboard=true;}
        let height=self.hits.iter().find(|h|h.id=="collectionsScroll").map_or(300.,|h|h.area.h);
        let offset=self.ui.scroll.entry("collectionsScroll".into()).or_default();
        *offset=reveal(index,*offset,height);
    }

    pub fn start_collection_edit(&mut self,key:&str){
        if self.ui.data["collBusy"]==true{return;}
        let Some(item)=self.ui.status["collections"]["collections"].as_array().into_iter()
            .flatten().find(|item|item["id"]==key)else{return};
        let mut field=Edit::from(string(&item["name"],"").to_owned());
        field.limit=60;
        field.all();
        self.inputs.insert("collectionRename".into(),field);
        self.ui.data["collEdit"]=key.into();
        self.ui.focus="collectionRename".into();
    }

    pub fn cancel_collection_edit(&mut self){
        if let Some(key)=self.ui.data["collEdit"].as_str(){
            self.ui.focus=format!("rename:{key}");
        }
        self.ui.data["collEdit"]=Value::Null;
        self.inputs.remove("collectionRename");
    }

    pub fn commit_collection_name(&mut self){
        let name=self.value("collectionRename");
        let Some(key)=self.ui.data["collEdit"].as_str()else{return};
        if name.is_empty() || self.ui.status["collections"]["collections"].as_array().into_iter()
            .flatten().any(|item|item["id"]==key && item["name"]==name){
            self.cancel_collection_edit();
            return;
        }
        self.request("PATCH",&format!("/api/collections/{key}"),json!({"name":name}));
    }

    pub fn finish_collection(&mut self,path:&str,result:&Value){
        if path=="/api/collections"{self.inputs.remove("collectionNewName");}
        if self.ui.panel!=Panel::Collections{return;}
        if let Some(full)=result["collections"].as_array(){
            self.ui.data["collFull"]=Value::Array(full.clone());
        }
        if path=="/api/collections" || path.ends_with("/activate"){
            self.ui.close();
        }else if path.ends_with("/duplicate"){
            self.ui.notice("Копия коллекции готова",false);
        }else if self.ui.data["collEdit"].as_str().is_some_and(|id|path.strip_prefix("/api/collections/")==Some(id)){
            self.cancel_collection_edit();
            self.ui.notice("Название изменено",false);
        }
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn navigation_wraps_and_scrolls_only_when_needed(){
        assert_eq!(next(3,0,"up"),2);
        assert_eq!(next(3,2,"down"),0);
        assert_eq!(next(3,1,"end"),2);
        assert_eq!(next(0,0,"up"),0);
        assert_eq!(reveal(0,55.,300.),0.);
        assert_eq!(reveal(3,40.,300.),40.);
        assert_eq!(reveal(9,40.,300.),218.);
    }
}
