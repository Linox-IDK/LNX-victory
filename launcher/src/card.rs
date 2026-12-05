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
    .or_else(other)
}

/// Any other card (AMD, Intel, or NVIDIA without nvidia-smi): the display adapter with the most memory of its
/// own, from the driver's registry keys (Win32_VideoController stops counting at 4 GB).
fn other() -> Option<Card> {
    static CARD: std::sync::OnceLock<Option<Card>> = std::sync::OnceLock::new();
    CARD.get_or_init(|| {
        let ps = r#"Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}\0*' -ErrorAction SilentlyContinue | Where-Object { $_.'HardwareInformation.qwMemorySize' } | Sort-Object { -[int64]$_.'HardwareInformation.qwMemorySize' } | Select-Object -First 1 | ForEach-Object { '{0}|{1}|{2}' -f $_.DriverDesc, [int64]($_.'HardwareInformation.qwMemorySize' / 1MB), $_.DriverVersion }"#;
        let out = Command::new("powershell").args(["-NoProfile", "-Command", ps]).creation_flags(NO_WINDOW).output().ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        let f: Vec<&str> = text.lines().next()?.split('|').map(str::trim).collect();
        Some(Card { name: f.first().filter(|n| !n.is_empty())?.to_string(), vram_mb: f.get(1)?.parse().ok()?, driver: f.get(2).unwrap_or(&"").to_string() })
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
    /// AMD FSR does the upscaling (a card without DLSS): AMD's files are needed, not NVIDIA's
    pub fsr: bool,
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

/// Under this much RAM the auto profile leaves ray tracing off. On 16 GB PCs (15 GB visible) the process
/// commits about 19 GB and the memory Windows lets the card share (about half the RAM) runs out within
/// about 2 minutes with ray tracing on: `no shared buffer ... 0x8007000E`, then "a host state prelude did
/// not record" (RTX 5060, 15 GB, Series S, DLSS Performance, 2026-12-02). With ray tracing off the structure
/// builder is off, and with it the 3,200 MB early reserve (`VICTORY_LOW_EARLY_MB`, upload.rs).
const LOW_RAM_GB: f32 = 20.0;

/// The PC's RAM in GB (what Windows sees), once. None: not known, or `VICTORY_RAM_CHECK=0` (the check off).
pub fn ram_gb() -> Option<f32> {
    static RAM: std::sync::OnceLock<Option<f32>> = std::sync::OnceLock::new();
    *RAM.get_or_init(|| {
        if std::env::var_os("VICTORY_RAM_CHECK").is_some_and(|v| v == "0") {
            return None;
        }
        let out = Command::new("powershell.exe")
            .args(["-NoProfile", "-Command", "(Get-CimInstance Win32_OperatingSystem).TotalVisibleMemorySize"])
            .creation_flags(NO_WINDOW)
            .output()
            .ok()?;
        let kb: f64 = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
        Some((kb / (1024.0 * 1024.0)) as f32)
    })
}

/// The settings picked for this card and this PC's RAM: DLSS on an RTX 20 to 50, AMD FSR on any other.
pub fn preset(card: &Card) -> Option<Preset> {
    preset_with_ram(card, ram_gb())
}

/// [`preset`] with the RAM given (None: unknown, treated as enough).
fn preset_with_ram(card: &Card, ram: Option<f32>) -> Option<Preset> {
    let low_ram = ram.is_some_and(|gb| gb < LOW_RAM_GB);
    let Some((series, model, ti, sup, laptop)) = parse(&card.name) else { return Some(fsr_preset(card)) };
    let gb = card.vram_mb as f32 / 1024.0;
    let mut s = speed(series, model, ti, sup);
    if laptop {
        s *= 0.65;
    }
    // RTX 20 cards trace rays slower than their raster speed says
    let rt_speed = if series == 20 { s * 0.8 } else { s };
    let rt = rt_speed >= 0.75 && gb >= 7.5 && !low_ram;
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
    let mut more = LOOK.to_string();
    if rt {
        more.push(',');
        more.push_str(RT);
    }
    more.push_str(if dlss == "ultraperformance" { ",VICTORY_DLSS_PRESET=l" } else { ",VICTORY_DLSS_PRESET=k" });
    let args = format!(
        "{}-Dlss {dlss}{} -Preload -More {more}",
        if series_x { "" } else { "-SeriesS " },
        if fg { " -FrameGen" } else { "" }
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
        if fg { ", frame gen" } else { "" }
    );
    let mut note = String::new();
    if low_ram {
        note.push_str("Ray tracing is off: this PC has under 20 GB of RAM, and with it on the game runs out of memory. ");
    } else if !rt {
        note.push_str("Ray tracing is off on this card (too slow or too little memory): light looks flatter. ");
    }
    if !fg {
        note.push_str("No frame generation on RTX 20/30. ");
    }
    note.push_str("First start makes every shader: it can take a while.");
    Some(Preset { label, args, note, fsr: false })
}

/// A card without DLSS (GTX, Radeon, Arc): AMD's PC FidelityFX upscaler takes the title's upscalings
/// (FSR 4 on RX 9000, FSR 3.1 elsewhere), Series S, no ray tracing (tuned for RTX cores only).
fn fsr_preset(card: &Card) -> Preset {
    let gb = card.vram_mb as f32 / 1024.0;
    let mode = if gb >= 11.5 { "balanced" } else { "performance" };
    let args = format!("-SeriesS -FgType fsr4 -Dlss {mode} -Preload -More {LOOK}");
    let nice = if mode == "balanced" { "Balanced" } else { "Performance" };
    let label = format!("Auto for {}: Series S, AMD FSR {nice}, RT off", short_name(&card.name));
    let note = "No DLSS on this card: AMD FSR does the upscaling (AMD's files, once). Ray tracing is off. First start makes every shader: it can take a while."
        .to_string();
    Preset { label, args, note, fsr: true }
}

/// AMD's FSR upscaler where play-nvidia.ps1 looks for it: VICTORY_FIDELITYFX_DIR, the release folder's amd-sdk,
/// or victory.exe's own folder under %LOCALAPPDATA%.
pub fn has_fsr_files(root: &Path) -> bool {
    let fx = |d: PathBuf| d.join("amd_fidelityfx_upscaler_dx12.dll").exists();
    std::env::var_os("VICTORY_FIDELITYFX_DIR").is_some_and(|d| fx(PathBuf::from(d)))
        || fx(root.join(r"amd-sdk\FidelityFX\bin"))
        || fx(victory_home().join("amd-fidelityfx"))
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
    r.push_str(&format!("LNX-XSP help report, launcher {}\n", env!("CARGO_PKG_VERSION")));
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
    let name = format!("LNX-XSP-report-{stamp}.txt");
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
        let p = preset_with_ram(&card("NVIDIA GeForce RTX 5060 Ti", 8), None).unwrap();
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
            let p = preset_with_ram(&card(&format!("NVIDIA GeForce {n}"), gb), None).unwrap();
            println!("{n:22} {gb:2} GB -> {} | {}", p.label, p.args);
        }
        assert!(preset_with_ram(&card("NVIDIA GeForce RTX 2060", 6), None).unwrap().args.contains("ultraperformance"));
        assert!(!preset_with_ram(&card("NVIDIA GeForce RTX 2060", 6), None).unwrap().args.contains("BVH_BUILDER"));
        assert!(preset_with_ram(&card("NVIDIA GeForce RTX 4090", 24), None).unwrap().args.starts_with("-Dlss"));
        let gtx = preset_with_ram(&card("NVIDIA GeForce GTX 1080", 8), None).unwrap();
        assert!(gtx.fsr && gtx.args.contains("-FgType fsr4") && !gtx.args.contains("BVH_BUILDER"));
        assert!(preset_with_ram(&card("AMD Radeon RX 6800 XT", 16), None).unwrap().args.contains("-Dlss balanced"));
    }

    #[test]
    fn under_20_gb_of_ram_leaves_ray_tracing_off() {
        let c = card("NVIDIA GeForce RTX 5060", 8);
        let low = preset_with_ram(&c, Some(15.4)).unwrap();
        assert!(!low.args.contains("VICTORY_BVH_BUILDER") && low.label.contains("RT off") && low.note.contains("20 GB"));
        let plenty = preset_with_ram(&c, Some(31.9)).unwrap();
        // a 24 GB PC shows Windows about 23.7 GB: it keeps ray tracing
        assert!(preset_with_ram(&c, Some(23.7)).unwrap().args.contains("VICTORY_BVH_BUILDER=1"));
        assert!(plenty.args.contains("VICTORY_BVH_BUILDER=1") && plenty.label.contains("RT on"));
        // RAM unknown: as before
        assert_eq!(preset_with_ram(&c, None).unwrap().args, plenty.args);
    }
}
