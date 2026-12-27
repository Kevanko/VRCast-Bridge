//! Offline adapter used only by queue_links.py on disposable hosted desktops.
//! Preserve the app's complete format selector and invoke the real yt-dlp
//! against local info JSON, without handing it any external watch URL.
use std::{env,fs,io::Write,process::Command};

fn main() {
    for (name,value) in [("GITHUB_ACTIONS","true"),("RUNNER_ENVIRONMENT","github-hosted"),
                         ("VRCAST_OFFLINE","1"),("VRCAST_QA_LINKS","1")] {
        assert_eq!(env::var(name).as_deref(),Ok(value));
    }
    let dir=env::current_exe().unwrap().parent().unwrap().to_path_buf();
    let args:Vec<_>=env::args().skip(1).collect();
    if args.iter().any(|a|a=="--version") {
        println!("2026.12.06");
        return;
    }
    let legacy=env::var("VRCAST_QA_RELEASE_ORIGIN").ok();
    let page=args.last().expect("synthetic page");
    let id=match page.as_str() {
        "https://www.youtube.com/watch?v=vrcTest001a"=>"one",
        "https://music.youtube.com/watch?v=vrcTest002b"=>"two",
        "https://www.youtube.com/watch?v=vrcTest002b"=>"two",
        "https://www.youtube.com/watch?v=vrcTest002b&list=PLvrcSynthetic"=>"list",
        "https://youtu.be/vrcTest003c"=>"audio",
        "https://www.youtube.com/watch?v=vrcTest004d"=>"expired",
        "https://www.youtube.com/watch?v=vrcTest005e"=>"cached",
        _ if legacy.as_ref().is_some_and(|s|page==&format!("{s}/watch?v=vrcTest001a"))=>"one",
        _ if legacy.as_ref().is_some_and(|s|page==&format!("{s}/watch?v=vrcTest002b"))=>"two",
        _=>panic!("only synthetic fixture handles are accepted"),
    };
    let download=args.iter().any(|a|a=="-o");
    if id=="cached" || (legacy.is_none() && download) {
        assert!(id=="cached" || matches!(id,"one"|"two") && env::var("VRCAST_LINK_LIBRARY").as_deref()==Ok("1"));
        assert!(args.iter().any(|a|a=="--max-filesize"));
        let live=id=="cached";
        assert_eq!(args.iter().any(|a|a=="--limit-rate"),live);
        assert!(args.windows(2).any(|p|p[0]=="--concurrent-fragments" && p[1]==if live {"1"}else{"2"}));
    } else if legacy.is_none() {
        assert!(args.iter().any(|a|a=="--skip-download") && args.iter().any(|a|a=="--dump-single-json"));
    }
    let flat=args.iter().any(|a|a=="--flat-playlist");
    let phase=if legacy.is_some() {"legacy"}else if flat {"inspect"}else{"resolve"};
    let log=dir.join(format!("{id}.{phase}"));
    let mark=|path|fs::OpenOptions::new().create(true).append(true).open(path).unwrap().write_all(b"1\n").unwrap();
    mark(log);
    if id=="list" {
        assert!(flat);
        let rows=(0..12).map(|i|{
            let key=if i==3 {"vrcTest002b".to_owned()}else{format!("vrcList{i:03}a")};
            format!(r#"{{"id":"{key}","title":"Synthetic list {i}","duration":36}}"#)
        }).collect::<Vec<_>>().join(",");
        println!(r#"{{"_type":"playlist","title":"Twelve generated items","entries":[{rows}]}}"#);
        return;
    }
    if flat {
        // This is the external site's only simulated response. Keep
        // sourceUrl on the incoming permanent page.
        println!(r#"{{"id":"{id}","title":"Synthetic {id}","duration":36}}"#);
        return;
    }
    if legacy.is_none() && id=="two" && dir.join("two.hold").is_file() {
        mark(dir.join("two.held"));
        for _ in 0..400 {
            if !dir.join("two.hold").is_file() {break;}
            std::thread::sleep(std::time::Duration::from_millis(40));
        }
    }
    // A speculative resolution can be cancelled by an immediate click
    // before FFmpeg has opened anything. Count a renewal only after the
    // origin actually rejected the first input.
    let media=if download && id=="two" {
        "cached"
    } else if id=="expired" && dir.join("expired.denied").is_file() {
        mark(dir.join("expired.refresh"));
        "renewed"
    } else {id};
    let end=if legacy.is_some(){args.len()-1}else{
        let end=args.iter().position(|a|a=="--").unwrap();
        assert_eq!(end+2,args.len());
        end
    };
    let result=Command::new(env::var_os("VRCAST_QA_PYTHON").unwrap())
        .args(["-m","yt_dlp","--ignore-config"]).args(&args[..end])
        .arg("--load-info-json").arg(dir.join(format!("{media}.json")))
        .status().unwrap();
    std::process::exit(result.code().unwrap_or(1));
}
