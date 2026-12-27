//! Offline adapter used only by queue_links.py on disposable hosted desktops.
//! Preserve the app's complete format selector and invoke the real yt-dlp
//! against local info JSON, without handing it any external watch URL.
use std::{env,fs,process::Command};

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
    let id=match args.last().map(String::as_str) {
        Some("https://www.youtube.com/watch?v=vrcTest001a")=>"one",
        Some("https://music.youtube.com/watch?v=vrcTest002b")=>"two",
        Some("https://youtu.be/vrcTest003c")=>"audio",
        Some("https://www.youtube.com/watch?v=vrcTest004d")=>"expired",
        _=>panic!("only the four synthetic fixture handles are accepted"),
    };
    assert!(args.iter().any(|a|a=="--skip-download") && args.iter().any(|a|a=="--dump-single-json"));
    let flat=args.iter().any(|a|a=="--flat-playlist");
    let phase=if flat {"inspect"}else{"resolve"};
    let log=dir.join(format!("{id}.{phase}"));
    let attempt=fs::read_to_string(&log).map_or(1,|s|s.parse::<u32>().unwrap()+1);
    fs::write(log,attempt.to_string()).unwrap();
    if flat {
        // This is the external site's only simulated response. Keep
        // sourceUrl on the incoming permanent page.
        println!(r#"{{"id":"{id}","title":"Synthetic {id}","duration":36}}"#);
        return;
    }
    let media=if id=="expired" && attempt>1 {"renewed"} else {id};
    let end=args.iter().position(|a|a=="--").unwrap();
    assert_eq!(end+2,args.len());
    let result=Command::new(env::var_os("VRCAST_QA_PYTHON").unwrap())
        .args(["-m","yt_dlp"]).args(&args[..end])
        .arg("--load-info-json").arg(dir.join(format!("{media}.json")))
        .status().unwrap();
    std::process::exit(result.code().unwrap_or(1));
}
