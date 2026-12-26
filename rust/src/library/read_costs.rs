//! Hosted-only isolated read measurements. Each dataset runs in a fresh
//! process. The fixture is streamed to disk to avoid polluting the memory
//! baseline with a second copy of the input. No external media or GUI.

use super::{Library, storage};
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::fs::{self, File};
use std::hint::black_box;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::time::Instant;

const TEST: &str = "library::tests::profile_library_read_costs";
const CASES: [(&str, usize, usize); 5] = [
    ("empty", 0, 0), ("one_k", 1, 1000), ("two_k", 1, 2000),
    ("ten_lists", 10, 1000), ("legacy_ten_k", 1, 10000),
];

struct Sample {
    cpu_us: u64,
    rss_kib: u64,
    peak_kib: u64,
}

#[cfg(target_os = "linux")]
fn sample() -> Result<Sample> {
    // This test uses one measuring thread. schedstat also provides fine
    // resolution for hot reads that complete in less than a scheduler tick.
    let stat = fs::read_to_string("/proc/thread-self/schedstat")?;
    let cpu_ns = stat.split_whitespace().next().unwrap().parse::<u64>()?;
    let status = fs::read_to_string("/proc/self/status")?;
    let kb = |field: &str| status.lines().find(|line| line.starts_with(field))
        .and_then(|line| line.split_whitespace().nth(1)?.parse::<u64>().ok()).unwrap_or_default();
    Ok(Sample { cpu_us:cpu_ns / 1000, rss_kib:kb("VmRSS:"), peak_kib:kb("VmHWM:") })
}

#[cfg(windows)]
fn sample() -> Result<Sample> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let mut memory = PROCESS_MEMORY_COUNTERS_EX::default();
    let len = std::mem::size_of_val(&memory) as u32;
    memory.cb = len;
    let mut times = [FILETIME::default(); 4];
    let [start, end, kernel, user] = &mut times;
    // SAFETY: the pseudo-handle is for this process only. The destination
    // structures are initialized, separate and sized for the requested API.
    unsafe {
        let process = GetCurrentProcess();
        if GetProcessMemoryInfo(process, std::ptr::addr_of_mut!(memory).cast(), len) == 0
            || GetProcessTimes(process, start, end, kernel, user) == 0
        { return Err(std::io::Error::last_os_error().into()); }
    }
    let ticks = |v: FILETIME| (u64::from(v.dwHighDateTime) << 32) | u64::from(v.dwLowDateTime);
    Ok(Sample {
        cpu_us:(ticks(*kernel) + ticks(*user)) / 10,
        rss_kib:memory.WorkingSetSize as u64 / 1024,
        peak_kib:memory.PeakWorkingSetSize as u64 / 1024,
    })
}

fn fixture(root: &Path, lists: usize, rows: usize) -> Result<u64> {
    if lists == 0 { return Ok(0); }
    let folder = root.join("collections");
    fs::create_dir(&folder)?;
    let mut total = 0;
    let mut ids = Vec::new();
    for list in 0..lists {
        let id = storage::id();
        let path = folder.join(format!("{id}.json"));
        let mut file = BufWriter::new(File::create(&path)?);
        write!(file, "{{\"id\":\"{id}\",\"name\":\"Collection {list}\",\"loopMode\":\"all\",\"items\":[")?;
        for n in 0..rows {
            if n != 0 { file.write_all(b",")?; }
            let mut item = json!({
                "id":format!("item-{list}-{n}"), "sourceUrl":format!("https://example.invalid/{list}/{n}.mp4"),
                "title":format!("Синтетическое видео № {n} · эпизод {list}"),
                "duration":120.5+n as f64/100.,"thumbnail":"https://example.invalid/fixture.webp",
                "local":false,"live":false,"direct":true,"hasVideo":true,"hasAudio":true,
                "videoCodec":"h264","audioCodec":"aac","probed":true,"missing":false,"unavailable":false
            });
            if n % 10 == 0 {
                item["audioTracks"] = json!([{"index":0,"lang":"eng"},{"index":1,"lang":"rus"}]);
                item["subTracks"] = json!([{"index":0,"lang":"rus","bitmap":false}]);
            }
            serde_json::to_writer(&mut file, &item)?;
        }
        file.write_all(b"]}")?;
        file.flush()?;
        total += file.get_ref().metadata()?.len();
        ids.push(id);
    }
    storage::write_json(&folder.join("index.json"), &json!({"active":ids[0],"order":ids}))?;
    Ok(total)
}

fn timed<T>(run: impl FnOnce() -> T) -> Result<(T, Value)> {
    let before = sample()?;
    let at = Instant::now();
    let result = run();
    let wall = at.elapsed().as_micros() as u64;
    let after = sample()?;
    Ok((result, json!({
        "wall_us":wall, "cpu_us":after.cpu_us.saturating_sub(before.cpu_us),
        "rss_kib":after.rss_kib, "peak_kib":after.peak_kib
    })))
}

fn measure(name: &str, lists: usize, rows: usize) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let bytes = fixture(dir.path(), lists, rows)?;
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let baseline = sample()?.rss_kib;
    // Open outside the async runtime. This isolates profile parsing from
    // auto-discovery, thumbnail jobs, active streaming and external tools.
    let (library, open) = timed(|| Library::open(dir.path().into(), dir.path().join("tools")))?;
    let library = library?;
    let ((queue, view, summary), first) = timed(||
        (library.queue(), library.collections_view(), library.status_summary()))?;
    ensure!(queue.len() == rows && view["collections"][0]["count"] == rows);
    ensure!(summary.get("queue").is_none());
    let (_, handles) = timed(|| {
        for _ in 0..100_000 {
            black_box((library.queue(), library.collections_view(), library.playlist_revision()));
        }
    })?;
    let (_, requests) = timed(|| runtime.block_on(async {
        for _ in 0..1000 {
            black_box(library.request("GET", "/api/collections", Value::Null).await.unwrap());
        }
    }))?;
    // The old Rust GET path recomputed the active duration and cover. Time
    // the same operation on the same rows, without a thread dispatch cost.
    let (_, recompute) = timed(|| {
        let store = library.0.store.lock().unwrap();
        for _ in 0..20 { black_box(store.lists.view(true)); }
    })?;
    let (_, summaries) = timed(|| {
        for _ in 0..100 { black_box(library.status_summary()); }
    })?;
    let (full, response) = timed(|| library.status())?;
    ensure!(full["queue"].as_array().unwrap().len() == rows);
    drop(full);
    // Simulate an already indexed queue. No synthetic movie files or calls
    // to third-party services are required to measure this event hot path.
    let mut disk = super::cache::Disk::default();
    disk.ready = library.snapshot().keys.iter().filter_map(|row| row.1.clone()).collect();
    library.0.cache.lock().unwrap().set_disk(disk);
    ensure!(library.display_summary()["cache"]["ready"] == rows);
    let (_, display) = timed(|| {
        for _ in 0..100 { black_box(library.display_summary()); }
    })?;
    let (_, ready_ids) = timed(|| {
        for _ in 0..100 { black_box(library.status_summary()); }
    })?;
    println!("VRCAST_LIBRARY_PROFILE {}", json!({
        "name":name,"os":std::env::consts::OS,"debug":cfg!(debug_assertions),
        "lists":lists, "rows":rows, "fixture_bytes":bytes, "base_kib":baseline, "open":open, "first":first,
        "handles_100000":handles, "get_1000":requests, "recompute_20":recompute,
        "summary_100":summaries, "full_status_1":response,
        "sim_ready_display_100":display, "sim_ready_public_100":ready_ids
    }));
    library.shutdown();
    Ok(())
}

pub(super) fn run() -> Result<()> {
    for (key, value) in [
        ("GITHUB_ACTIONS","true"), ("RUNNER_ENVIRONMENT","github-hosted"),
        ("GITHUB_REPOSITORY","Kevanko/VRCast-Bridge"), ("GITHUB_REF","refs/heads/codex/rust-gpui"),
        ("VRCAST_PROFILE_BENCH","github-hosted"), ("VRCAST_OFFLINE","1"), ("VRCAST_NO_PREFETCH","1")
    ] {
        ensure!(std::env::var(key).as_deref() == Ok(value), "Unsupported measurement environment: {key}");
    }
    if let Ok(case) = std::env::var("VRCAST_PROFILE_BENCH_CASE") {
        let Some((name, lists, rows)) = CASES.into_iter().find(|(name, _, _)| *name == case) else {
            anyhow::bail!("Unknown measurement case");
        };
        return measure(name, lists, rows);
    }
    for (name, _, _) in CASES {
        let status = std::process::Command::new(std::env::current_exe()?)
            .args([TEST, "--ignored", "--exact", "--nocapture"])
            .env("VRCAST_PROFILE_BENCH_CASE", name).status()?;
        ensure!(status.success(), "Failed measurement case: {name}");
    }
    Ok(())
}
