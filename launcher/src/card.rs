// The player's graphics card, the settings picked for it, and the help report (COPY LOG).
//
// Presets cover NVIDIA RTX 20 to 50 cards (desktop and laptop). Only the RTX 5060 Ti 8 GB was measured
// (2026-12-01: native RT, Series S, DLSS Ultra Performance, 22-23 fps standing); the others are scaled from it
// by rough raster speed and memory, and are a first guess until testers send their logs.
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const NO_WINDOW: u32 = 0x0800_0000;

/// What `nvidia-smi` says about the first NVIDIA card.
#[derive(Clone, Debug, Default)]
pub struct Card {
    pub name: String,
    pub vram_mb: u32,
    pub driver: String,
}

/// The first NVIDIA card, from `nvidia-smi` (installed with every NVIDIA driver). None: no NVIDIA card, or no driver.
pub fn detect() -> Option<Card> {
    static CARD: std::sync::OnceLock<Option<Card>> = std::sync::OnceLock::new();
    CARD.get_or_init(|| {
        let out = Command::new("nvidia-smi")
            .args(["--query-gpu=name,memory.total,driver_version", "--format=csv,noheader,nounits"])
            .creation_flags(NO_WINDOW)
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        let line = text.lines().next()?;
        let f: Vec<&str> = line.split(',').map(str::trim).collect();
        Some(Card { name: f.first()?.to_string(), vram_mb: f.get(1)?.parse().ok()?, driver: f.get(2).unwrap_or(&"").to_string() })
    })
    .clone()
}

/// Settings for one card: script arguments and a line for the player.
#[derive(Clone, Debug)]
pub struct Preset {
    /// shown in the profile list
    pub label: String,
    /// arguments for scripts\play-nvidia.ps1 (no spaces inside one argument)
    pub args: String,
    /// one or two short sentences, shown under PLAY
    pub note: String,
}

/// The look fixes every card gets: textures the title fills read right, water light, no residency stalls,
/// small textures (not white ones) when memory is full.
pub const LOOK: &str = "VICTORY_FILL_TITLE=1,VICTORY_PLACED_READS=1,VICTORY_RELAXED_CAST=0,VICTORY_WATER_LIGHT=1,\
VICTORY_RESIDENT_AT_CREATE=1,VICTORY_ASK_FIRST=1,VICTORY_OFF_LINE=1,VICTORY_LEVELS_ON_DEMAND=0";
/// The title's ray tracing, built as DXR on the RT cores and traced with ray queries: lit skin, shadows, light.
pub const RT: &str = "VICTORY_BVH_BUILDER=1,VICTORY_BVH_NATIVE=1,VICTORY_RT_NATIVE_TRACE=3,VICTORY_BVH_CONSOLE=0";

/// Series (20 to 50) and model number (50 to 90) of an RTX name, and whether it is a Ti / SUPER / laptop.
fn parse(name: &str) -> Option<(u32, u32, bool, bool, bool)> {
    let up = name.to_uppercase();
    let rest = &up[up.find("RTX")? + 3..];
    let digits: String = rest.trim_start().chars().take_while(char::is_ascii_digit).collect();
    if digits.len() != 4 {
        return None;
    }
    let n: u32 = digits.parse().ok()?;
    let (series, model) = (n / 100, n % 100);
    if !(20..=50).contains(&series) || series % 10 != 0 {
        return None;
    }
    Some((series, model, up.contains(" TI"), up.contains("SUPER"), up.contains("LAPTOP") || up.contains("MOBILE") || up.contains("MAX-Q")))
}

/// Rough raster speed against the RTX 5060 Ti (1.0), desktop cards.
fn speed(series: u32, model: u32, ti: bool, sup: bool) -> f32 {
    match (series, model, ti, sup) {
        (20, 60, _, false) => 0.55,
        (20, 60, _, true) => 0.65,
        (20, 70, _, false) => 0.7,
        (20, 70, _, true) => 0.8,
        (20, 80, false, false) => 0.85,
        (20, 80, false, true) => 0.9,
        (20, 80, true, _) => 1.1,
        (30, 50, ..) => 0.45,
        (30, 60, false, _) => 0.7,
        (30, 60, true, _) => 0.9,
        (30, 70, false, _) => 1.0,
        (30, 70, true, _) => 1.05,
        (30, 80, false, _) => 1.3,
        (30, 80, true, _) => 1.45,
        (30, 90, false, _) => 1.5,
        (30, 90, true, _) => 1.6,
        (40, 50, ..) => 0.6,
        (40, 60, false, _) => 0.8,
        (40, 60, true, _) => 1.0,
        (40, 70, false, false) => 1.2,
        (40, 70, false, true) => 1.4,
        (40, 70, true, false) => 1.55,
        (40, 70, true, true) => 1.65,
        (40, 80, ..) => 1.9,
        (40, 90, ..) => 2.5,
        (50, 50, ..) => 0.7,
        (50, 60, false, _) => 0.9,
        (50, 60, true, _) => 1.0,
        (50, 70, false, _) => 1.35,
        (50, 70, true, _) => 1.7,
        (50, 80, ..) => 2.0,
        (50, 90, ..) => 3.0,
        _ => 0.7,
    }
}

/// The settings picked for this card. None for a card that is not an RTX 20 to 50 (older series come later).
pub fn preset(card: &Card) -> Option<Preset> {
    let (series, model, ti, sup, laptop) = parse(&card.name)?;
    let gb = card.vram_mb as f32 / 1024.0;
    let mut s = speed(series, model, ti, sup);
    if laptop {
        s *= 0.65;
    }
    // RTX 20 cards trace rays slower than their raster speed says
    let rt_speed = if series == 20 { s * 0.8 } else { s };
    let rt = rt_speed >= 0.75 && gb >= 7.5;
    let series_x = gb >= 11.5 && s >= 1.8;
    // DLSS mode from the speed left once RT and the console's size are paid for
    let budget = if rt { s } else { s * 1.35 } / if series_x { 1.6 } else { 1.0 };
    // RTX 5060 Ti (1.0): Series S, Balanced, RT on measured 22-23 fps (45 with frame gen 2x), release v0.1-test
    let dlss = if gb < 7.5 || budget < 0.8 {
        "ultraperformance"
    } else if budget < 1.0 {
        "performance"
    } else if budget < 1.6 {
        "balanced"
    } else {
        "quality"
    };
    // DLSS frame generation: RTX 40 and 50 only
    let fg = series >= 40;
    // RTX 20/30: AMD's FSR 3 frame generation (2x) on DLSS's upscaling, as play-nvidia.ps1's `-FgType fsr`
    // sets it up; it needs AMD's files (Get-AMD-FSR.cmd), and without them the layer leaves it off and says
    // so at the start. Not on cards under 7.5 GB: generated frames cost card memory they do not have.
    // `VICTORY_FSR_FG_AUTO=0` leaves it out of the auto profile.
    let fsr_fg = !fg && gb >= 7.5 && fsr_fg_auto();
    let mut more = LOOK.to_string();
    if rt {
        more.push(',');
        more.push_str(RT);
    }
    more.push_str(if dlss == "ultraperformance" { ",VICTORY_DLSS_PRESET=l" } else { ",VICTORY_DLSS_PRESET=k" });
    let args = format!(
        "{}-Dlss {dlss}{} -Preload -More {more}",
        if series_x { "" } else { "-SeriesS " },
        if fg {
            " -FrameGen"
        } else if fsr_fg {
            " -FrameGen -FgType fsr"
        } else {
            ""
        }
    );
    let nice = match dlss {
        "ultraperformance" => "DLSS Ultra Performance",
        "performance" => "DLSS Performance",
        "balanced" => "DLSS Balanced",
        _ => "DLSS Quality",
    };
    let label = format!(
        "Auto for {}: {}, {nice}, RT {}{}",
        short_name(&card.name),
        if series_x { "Series X" } else { "Series S" },
        if rt { "on" } else { "off" },
        if fg {
            ", frame gen"
        } else if fsr_fg {
            ", FSR frame gen"
        } else {
            ""
        }
    );
    let mut note = String::new();
    if !rt {
        note.push_str("Ray tracing is off on this card (too slow or too little memory): light looks flatter. ");
    }
    if fsr_fg {
        note.push_str("Frame generation is AMD's FSR 3 on RTX 20/30: run Get-AMD-FSR.cmd once for its files. ");
    } else if !fg {
        note.push_str("No frame generation on RTX 20/30. ");
    }
    note.push_str("First start makes every shader: it can take a while.");
    Some(Preset { label, args, note })
}

/// Off only with `VICTORY_FSR_FG_AUTO=0`: FSR 3 frame generation in RTX 20/30 auto profiles.
fn fsr_fg_auto() -> bool {
    !std::env::var_os("VICTORY_FSR_FG_AUTO").is_some_and(|v| v == "0")
}

fn short_name(name: &str) -> String {
    name.replace("NVIDIA ", "").replace("GeForce ", "")
}

/// NVIDIA's DLSS files (Streamline) where play-nvidia.ps1 looks for them: VICTORY_STREAMLINE_DIR, the release
/// folder's nvidia-sdk, or victory.exe's own folder under %LOCALAPPDATA%.
pub fn has_dlss_files(root: &Path) -> bool {
    let sl = |d: PathBuf| d.join("sl.interposer.dll").exists();
    std::env::var_os("VICTORY_STREAMLINE_DIR").is_some_and(|d| sl(PathBuf::from(d)))
        || sl(root.join(r"nvidia-sdk\Streamline\bin\x64"))
        || sl(victory_home().join(r"nvidia-sdk\Streamline\bin\x64"))
}

/// %LOCALAPPDATA%\victory (VICTORY_HOME if set): where play-nvidia.ps1 writes its logs.
fn victory_home() -> PathBuf {
    std::env::var_os("VICTORY_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_default()).join("victory"))
}

/// The newest file under `dir` (to `depth` folders down) whose name passes `want`.
fn newest(dir: &Path, depth: u32, want: &dyn Fn(&str) -> bool) -> Option<PathBuf> {
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    let Ok(rd) = std::fs::read_dir(dir) else { return None };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            if depth > 0 {
                if let Some(f) = newest(&p, depth - 1, want) {
                    let t = f.metadata().and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH);
                    if best.as_ref().is_none_or(|b| t > b.0) {
                        best = Some((t, f));
                    }
                }
            }
        } else if p.file_name().and_then(|n| n.to_str()).is_some_and(want) {
            let t = e.metadata().and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH);
            if best.as_ref().is_none_or(|b| t > b.0) {
                best = Some((t, p));
            }
        }
    }
    best.map(|b| b.1)
}

/// First `head` and last `tail` lines of a file, with a marker between when lines were left out.
fn head_tail(path: &Path, head: usize, tail: usize) -> String {
    let bytes = std::fs::read(path).unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= head + tail {
        return lines.join("\n");
    }
    let mut out = lines[..head].join("\n");
    out.push_str(&format!("\n[... {} lines left out ...]\n", lines.len() - head - tail));
    out.push_str(&lines[lines.len() - tail..].join("\n"));
    out
}

/// Lines that name a problem, from anywhere in the file (at most `max`).
fn problems(path: &Path, max: usize) -> String {
    let bytes = std::fs::read(path).unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes);
    // warnings and errors of the layer, and the lines a crash leaves (panics, device removed, out of memory)
    let keys = ["panicked", "device removed", "device lost", "out of memory", "exception", "fatal"];
    let hits: Vec<&str> = text.lines().filter(|l| {
        if l.contains(" WARN ") || l.contains(" ERROR ") {
            return true;
        }
        let l = l.to_lowercase();
        keys.iter().any(|k| l.contains(k))
    }).collect();
    let skip = hits.len().saturating_sub(max);
    hits[skip..].join("\n")
}

/// The PC in one line: Windows version, RAM, processor.
fn pc_line() -> String {
    let ps = "$o=Get-CimInstance Win32_OperatingSystem; $c=Get-CimInstance Win32_Processor | Select-Object -First 1; \
              '{0} {1} | RAM {2:N0} GB | {3}' -f $o.Caption,$o.Version,($o.TotalVisibleMemorySize/1MB),$c.Name";
    Command::new("powershell.exe")
        .args(["-NoProfile", "-Command", ps])
        .creation_flags(NO_WINDOW)
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

/// The user's name and home folder taken out of a report (logs carry paths).
fn scrub(text: &str) -> String {
    let mut t = text.to_string();
    if let Some(home) = std::env::var_os("USERPROFILE") {
        let h = home.to_string_lossy().into_owned();
        if !h.is_empty() {
            t = t.replace(&h, "%USERPROFILE%").replace(&h.replace('\\', "/"), "%USERPROFILE%");
        }
    }
    if let Some(user) = std::env::var_os("USERNAME") {
        let u = user.to_string_lossy().into_owned();
        if u.len() >= 3 {
            t = t.replace(&u, "<user>");
        }
    }
    t
}

/// The help report: launcher, PC, card, the chosen settings, and the newest game log (start, problems, end) and
/// crash log. Written to the Desktop (or the launcher's folder) and returned with its path, to be copied.
pub fn report(profile: &str, args: &str, last_exit: Option<i64>) -> (String, Option<PathBuf>) {
    let mut r = String::new();
    r.push_str(&format!("LNX-VI help report, launcher {}\n", env!("CARGO_PKG_VERSION")));
    r.push_str(&format!("PC: {}\n", pc_line()));
    match detect() {
        Some(c) => r.push_str(&format!("Card: {} | {} MB | driver {}\n", c.name, c.vram_mb, c.driver)),
        None => r.push_str("Card: no NVIDIA card found (nvidia-smi did not answer)\n"),
    }
    r.push_str(&format!("Profile: {profile}\nArgs: {args}\n"));
    if let Some(code) = last_exit {
        r.push_str(&format!("Last run ended with code {code}\n"));
    }
    let home = victory_home();
    match newest(&home.join("logs"), 0, &|n| n.ends_with(".log")) {
        Some(log) => {
            r.push_str(&format!("\n===== problems in {} =====\n", log.file_name().unwrap_or_default().to_string_lossy()));
            r.push_str(&problems(&log, 80));
            r.push_str("\n\n===== log start and end =====\n");
            r.push_str(&head_tail(&log, 60, 250));
        }
        None => r.push_str(&format!("\nNo game log yet in {}\\logs\n", home.display())),
    }
    if let Some(crash) = newest(&home, 4, &|n| n.ends_with(".crash.log")) {
        r.push_str(&format!("\n\n===== newest crash log: {} =====\n", crash.file_name().unwrap_or_default().to_string_lossy()));
        r.push_str(&head_tail(&crash, 40, 120));
    }
    let r = scrub(&r);
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let name = format!("LNX-VI-report-{stamp}.txt");
    let desktop = std::env::var_os("USERPROFILE").map(|h| PathBuf::from(h).join("Desktop"));
    let spots = [desktop, std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf))];
    let saved = spots.into_iter().flatten().filter(|d| d.is_dir()).map(|d| d.join(&name)).find(|p| std::fs::write(p, &r).is_ok());
    (r, saved)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(name: &str, gb: u32) -> Card {
        Card { name: name.into(), vram_mb: gb * 1024, driver: String::new() }
    }

    #[test]
    fn tested_card_gets_tested_settings() {
        let p = preset(&card("NVIDIA GeForce RTX 5060 Ti", 8)).unwrap();
        assert!(p.args.contains("-SeriesS") && p.args.contains("-Dlss balanced") && p.args.contains("-FrameGen"));
        assert!(p.args.contains("VICTORY_BVH_NATIVE=1"));
        assert!(!p.args.split(' ').any(|a| a.is_empty()));
    }

    /// cargo test --release -- --ignored report_is_written: writes a real report (to the Desktop)
    #[test]
    #[ignore]
    fn report_is_written() {
        let (text, file) = report("test", "-SeriesS", Some(0));
        println!("{}", file.as_ref().map(|f| f.display().to_string()).unwrap_or_default());
        println!("{}", &text[..text.len().min(1500)]);
        assert!(file.is_some() && text.contains("Card:"));
    }

    #[test]
    fn every_series() {
        for (n, gb) in [("RTX 2060", 6), ("RTX 2080 Ti", 11), ("RTX 3060", 12), ("RTX 3070", 8), ("RTX 4060 Laptop GPU", 8), ("RTX 4090", 24), ("RTX 5090", 32), ("RTX 5070 Ti", 16)] {
            let p = preset(&card(&format!("NVIDIA GeForce {n}"), gb)).unwrap();
            println!("{n:22} {gb:2} GB -> {} | {}", p.label, p.args);
        }
        assert!(preset(&card("NVIDIA GeForce RTX 2060", 6)).unwrap().args.contains("ultraperformance"));
        assert!(!preset(&card("NVIDIA GeForce RTX 2060", 6)).unwrap().args.contains("BVH_BUILDER"));
        assert!(preset(&card("NVIDIA GeForce RTX 4090", 24)).unwrap().args.starts_with("-Dlss"));
        assert!(preset(&card("NVIDIA GeForce GTX 1080", 8)).is_none());
    }

    #[test]
    fn rtx_20_and_30_get_fsr_frame_gen() {
        let p = preset(&card("NVIDIA GeForce RTX 3070", 8)).unwrap();
        assert!(p.args.contains(" -FrameGen -FgType fsr ") && p.label.contains("FSR frame gen"));
        // too little card memory: none
        assert!(!preset(&card("NVIDIA GeForce RTX 2060", 6)).unwrap().args.contains("-FrameGen"));
        // RTX 40/50 keep DLSS frame generation
        let p = preset(&card("NVIDIA GeForce RTX 4060", 8)).unwrap();
        assert!(p.args.contains(" -FrameGen ") && !p.args.contains("-FgType"));
    }
}
