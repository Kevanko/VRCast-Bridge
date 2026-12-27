//! Compile the original artwork into native data. The window does not load markup or styles.
use std::{collections::BTreeMap, env, fmt::Write, fs, path::PathBuf};

fn rgba(raw: &str) -> u32 {
    if let Some(hex) = raw.strip_prefix('#') {
        let n = u32::from_str_radix(hex, 16).unwrap();
        return match hex.len() {
            3 => ((n & 0xf00) << 16 | (n & 0xf0) << 12 | (n & 0xf) << 8) * 17 + 255,
            6 => n << 8 | 255,
            _ => panic!("Invalid theme color: {raw}"),
        };
    }
    let parts: Vec<_> = raw.strip_prefix("rgba(").unwrap().trim_end_matches(')')
        .split(',').map(|s| s.trim().parse::<f32>().unwrap()).collect();
    (parts[0] as u32) << 24 | (parts[1] as u32) << 16 | (parts[2] as u32) << 8
        | (parts[3] * 255.).round() as u32
}

// Read the bilingual literals only. Never run the JavaScript matching
// rules or feed runtime text into generated Rust.
fn diagnostic_catalog(source:&str)->String{
    let mut generated=String::from("const CATALOG:&[(&str,[[&str;2];3])]=&[\n");
    for row in source.split("d('VRC-").skip(1){
        let (tail,row)=row.split_once('\'').expect("diagnostic code");
        let mut fields=Vec::<String>::new();
        let mut chars=row.chars();
        while fields.len()<6 {
            let quote=chars.find(|ch|matches!(*ch,'\''|'"')).expect("diagnostic string");
            let mut field=String::new();
            loop {
                let ch=chars.next().expect("terminated diagnostic string");
                if ch==quote{break;}
                field.push(if ch=='\\'{chars.next().expect("escaped diagnostic character")}else{ch});
            }
            fields.push(field);
        }
        writeln!(generated,"({:?},[{:?},{:?},{:?}]),",format!("VRC-{tail}"),&fields[..2],&fields[2..4],&fields[4..]).unwrap();
    }
    generated.push_str("];\n");
    generated
}

fn main() {
    println!("cargo:rerun-if-changed=../public/index.html");
    // Keep the 0.62.6 reference assets byte-for-byte intact. The browser
    // viewer served by the native origin must reset its playback latch
    // after a fatal manifest error, otherwise refresh only turns green.
    println!("cargo:rerun-if-changed=../public/watch.html");
    let viewer=fs::read_to_string("../public/watch.html").unwrap();
    let event="hls.on(Hls.Events.ERROR, (_, d) => { if (d.fatal) {";
    let retry="setTimeout(refresh, 4000)";
    let start="hls.on(Hls.Events.MANIFEST_PARSED, () => video.play().catch(() => {}));";
    let polling="setInterval(refresh, 10000);";
    println!("cargo:rerun-if-changed=src/watch_start.js");
    println!("cargo:rerun-if-changed=src/watch_health.js");
    assert_eq!(viewer.matches(start).count(),1,"review HLS startup");
    assert_eq!(viewer.matches(event).count(),1,"review HLS error handling");
    assert_eq!(viewer.matches(retry).count(),1,"review HLS retry handling");
    assert_eq!(viewer.matches(polling).count(),1,"review HLS background health check");
    let viewer=viewer.replace(start,include_str!("src/watch_start.js")).replace(event,
        "hls.on(Hls.Events.ERROR, (_, d) => { if (d.fatal && hls === player && playing) { cancelStart(); playing = false;")
        .replace(retry,"setTimeout(() => { if (!playing && hls === player) refresh(); }, 4000)")
        .replace(polling,include_str!("src/watch_health.js"));
    println!("cargo:rerun-if-changed=../public/m/themes.css");
    println!("cargo:rerun-if-changed=../public/m/en.js");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::write(out.join("watch.html"),viewer).unwrap();
    println!("cargo:rerun-if-changed=../src/diagnostics.js");
    let diagnostics=fs::read_to_string("../src/diagnostics.js").unwrap();
    fs::write(out.join("diagnostics.rs"),diagnostic_catalog(&diagnostics)).unwrap();
    // Extract the shipped data only. No script is evaluated during the build
    // or when switching languages in the native desktop.
    let english=fs::read_to_string("../public/m/en.js").unwrap();
    let dictionary=english.lines().find_map(|s|s.strip_prefix("window.VRCAST_EN = ")).expect("base translation table");
    fs::write(out.join("english.json"),dictionary.trim_end_matches(';')).unwrap();
    let mut extra=String::from("pub const ADDITIONS:&[(&str,&str)]=&[\n");
    for pair in english.lines().skip_while(|line|!line.starts_with("Object.assign(")).skip(1){
        let pair=pair.trim().trim_end_matches(',');
        if pair.is_empty() || pair=="});"{continue;}
        let (ru,en)=pair.trim_matches('\'').split_once("': '").expect("translation pair");
        writeln!(extra,"({ru:?},{en:?}),").unwrap();
    }
    extra.push_str("];\n");
    fs::write(out.join("translations.rs"),extra).unwrap();
    bundle(&out);
    #[cfg(windows)] windows_resources(&out);
    let html = fs::read_to_string("../public/index.html").unwrap();
    let mut sprites = BTreeMap::new();
    for symbol in html.split("<symbol id=\"i-").skip(1) {
        let (id, rest) = symbol.split_once('"').unwrap();
        let data = rest.split_once("</symbol>").unwrap().0;
        assert!(id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'));
        let weight = if id == "chevron" { "2" } else { "1.8" };
        let svg = format!("<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"24\" height=\"24\" fill=\"none\" stroke=\"black\" stroke-width=\"{weight}\" stroke-linecap=\"round\" stroke-linejoin=\"round\"{data}</svg>").replace("currentColor", "black");
        if id=="chevron"{
            let (header,body)=svg.split_once('>').unwrap();
            let path=body.strip_suffix("</svg>").unwrap();
            sprites.insert("chevron-up",format!("{header}><g transform=\"rotate(180 12 12)\">{path}</g></svg>"));
        }
        assert!(sprites.insert(id, svg).is_none());
    }
    sprites.insert("brand", r##"<svg xmlns="http://www.w3.org/2000/svg" width="34" height="34" viewBox="0 0 512 512">
        <defs><linearGradient id="brand" gradientUnits="userSpaceOnUse" x1="0" y1="0" x2="512" y2="512">
        <stop stop-color="#b08bff"/><stop offset=".55" stop-color="#7a52f5"/><stop offset="1" stop-color="#3f6dff"/>
        </linearGradient></defs>
        <path fill="url(#brand)" d="M156 52H356A116 116 0 0 1 472 168V280A116 116 0 0 1 356 396H246L132 474L150 396A116 116 0 0 1 40 280V168A116 116 0 0 1 156 52Z"/></svg>"##.to_string());
    let mut generated = String::new();
    writeln!(generated, "pub const ICONS: &[(&str, &str)] = &[").unwrap();
    for (name, data) in sprites {
        writeln!(generated, "({name:?}, {data:?}),").unwrap();
    }
    writeln!(generated, "];").unwrap();
    let css = fs::read_to_string("../public/m/themes.css").unwrap();
    let mut names = Vec::new();
    let fields = "bg bar side surface raise sel menu edge edge-strong text soft muted faint accent accent-strong accent-soft accent-line on-accent live live-text ok ok-text cue danger shade glow-a glow-b glow-c";
    writeln!(generated, "#[derive(Clone, Copy)] pub struct Palette {{").unwrap();
    for key in fields.split_whitespace() {
        writeln!(generated, "pub {}: gpui::Rgba,", key.replace('-', "_")).unwrap();
    }
    writeln!(generated, "}} pub fn theme(name: &str) -> Palette {{ match name {{").unwrap();
    for part in css.split('}') {
        let Some((head, block)) = part.split_once('{') else { continue };
        let Some((_, selector)) = head.trim_end().rsplit_once(":root") else { continue };
        let name = if selector.is_empty() {
            "night"
        } else if let Some(key) = selector.strip_prefix("[data-theme=\"") {
            key.strip_suffix("\"]").unwrap()
        } else {
            continue;
        };
        names.push(name);
        writeln!(generated, "{name:?} => Palette {{").unwrap();
        for key in fields.split_whitespace() {
            let raw = block.split_once(&format!("--{key}:")).unwrap().1.split(';').next().unwrap();
            writeln!(generated, "{}: gpui::rgba({:#010x}),", key.replace('-', "_"), rgba(raw)).unwrap();
        }
        writeln!(generated, "}},").unwrap();
    }
    assert!(names.contains(&"midnight") && names.len() == 9, "Invalid palettes: {names:?}");
    writeln!(generated, "_ => theme(\"midnight\"), }} }} #[cfg(test)] pub const THEMES: &[&str] = &{names:?};").unwrap();
    println!("cargo:rerun-if-env-changed=VRCAST_FONTS");
    writeln!(generated, "pub const FONTS: &[(&str, &[u8], &str)] = &[").unwrap();
    if let Some(dir) = env::var_os("VRCAST_FONTS") {
        let dir = PathBuf::from(dir);
        println!("cargo:rerun-if-changed={}", dir.display());
        let mut files = BTreeMap::new();
        for folder in fs::read_dir(dir).unwrap().flatten().filter(|p| p.path().is_dir()) {
            let fixed=folder.path().join("400.ttf").is_file();
            for entry in fs::read_dir(folder.path()).unwrap().flatten() {
                if entry.path().extension().is_some_and(|ext| ext == "ttf") {
                    if fixed && entry.file_name().to_string_lossy().contains("[wght]"){continue;}
                    files.insert((folder.file_name(),entry.file_name()), (entry.path(), folder.path().join("OFL.txt")));
                }
            }
        }
        assert_eq!(files.keys().map(|(family,_)|family).collect::<std::collections::BTreeSet<_>>().len(),10,"Incomplete original font set");
        for ((family,_), (font, license)) in files {
            writeln!(generated, "({family:?}, include_bytes!({font:?}), include_str!({license:?})),").unwrap();
        }
    }
    writeln!(generated, "];").unwrap();
    fs::write(out.join("artwork.rs"), generated).unwrap();
}

#[cfg(windows)]
fn windows_resources(out:&std::path::Path){
    println!("cargo:rerun-if-changed=../launcher/assets/vrcast-icon.ico");
    let exe=out.join("vrcast.rc");
    let icon=env::current_dir().unwrap().parent().unwrap().join("launcher/assets/vrcast-icon.ico");
    let icon=icon.to_str().unwrap().replace('\\',"/");
    let version=env!("CARGO_PKG_VERSION");
    let (a,b,c)=(env!("CARGO_PKG_VERSION_MAJOR"),env!("CARGO_PKG_VERSION_MINOR"),env!("CARGO_PKG_VERSION_PATCH"));
    let resources=format!(r#"
1 ICON "{icon}"
1 VERSIONINFO
 FILEVERSION {a},{b},{c},0
 PRODUCTVERSION {a},{b},{c},0
 FILEOS 0x40004
 FILETYPE 1
BEGIN
 BLOCK "StringFileInfo"
 BEGIN
  BLOCK "040904b0"
  BEGIN
   VALUE "FileDescription", "VRCast Bridge\0"
   VALUE "ProductName", "VRCast Bridge\0"
   VALUE "FileVersion", "{version}\0"
   VALUE "ProductVersion", "{version}\0"
   VALUE "OriginalFilename", "VRCast Bridge.exe\0"
  END
 END
 BLOCK "VarFileInfo"
 BEGIN
  VALUE "Translation", 0x409, 1200
 END
END
"#);
    fs::write(&exe,resources).unwrap();
    embed_resource::compile(&exe,embed_resource::NONE).manifest_required().unwrap();
}

/// Versioned resources for the native bootstrap. Only explicitly named helper
/// programs may enter the PE. Asset paths and the source tree are never packed.
fn bundle(out:&std::path::Path){
    println!("cargo:rerun-if-env-changed=VRCAST_BUNDLE");
    let version=env!("CARGO_PKG_VERSION").as_bytes();
    let mut buffer=b"VRCGPUI1".to_vec();
    buffer.extend_from_slice(&u16::try_from(version.len()).unwrap().to_le_bytes());
    buffer.extend_from_slice(version);
    let mut files=BTreeMap::new();
    if let Some(dir)=env::var_os("VRCAST_BUNDLE"){
        let dir=PathBuf::from(dir);
        for name in ["tools/VRCast.AudioCapture.exe","tools/VRCast.WindowCapture.exe","tools/plink.exe"]{
            let path=dir.join(name);
            if name=="tools/plink.exe" && !path.exists(){continue;}
            println!("cargo:rerun-if-changed={}",path.display());
            assert!(path.symlink_metadata().unwrap().is_file(),"Invalid resource {name}");
            files.insert(name,path);
        }
    }
    buffer.extend_from_slice(&u16::try_from(files.len()).unwrap().to_le_bytes());
    for (name,path) in files{
        let len=path.metadata().unwrap().len();
        assert!(len>0 && len+buffer.len() as u64+64<=512*1024*1024);
        let body=fs::read(path).unwrap();
        assert!(body.starts_with(b"MZ") && body.len() as u64==len);
        buffer.extend_from_slice(&u16::try_from(name.len()).unwrap().to_le_bytes());
        buffer.extend_from_slice(name.as_bytes());
        buffer.extend_from_slice(&len.to_le_bytes());
        buffer.extend_from_slice(&body);
    }
    fs::write(out.join("native-bundle.bin"),buffer).unwrap();
}
