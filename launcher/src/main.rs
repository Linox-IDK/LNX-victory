// Local launcher (not part of any repo). Layout: dark library sidebar, big PLAY, GAMES / SETTINGS.
// Profiles come from profiles.txt next to the exe, one per line: name | script | args | warm script | warm args
// Drop assets\background.png in to add art; nothing is drawn there until then.
#![windows_subsystem = "windows"]

use eframe::egui::{self, Color32, CornerRadius, FontId, RichText, Stroke, TextureHandle, Vec2};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
mod card;
mod settings;
mod update;
use settings::*;

/// The game's name, read from its own MicrosoftGame.Config (nothing of the game is in this source).
static TITLE: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    let cfg = std::fs::read_to_string(Path::new(&Config::load().game_dir).join("MicrosoftGame.Config")).unwrap_or_default();
    cfg.split("DefaultDisplayName=\"").nth(1).and_then(|r| r.split('"').next()).unwrap_or("Your game").to_string()
});
/// A game that is started from the launcher without the emulator.
struct ExtraGame {
    /// file prefix of its assets: `<key>_icon.png`, `<key>_title.png` (optional), `<key>_background.png`
    key: &'static str,
    name: &'static str,
    dir: &'static str,
    /// a steam:// URL, or the path of an .exe
    launch: &'static str,
    /// steam:// URL that asks Steam to verify the files, if the game is a Steam install
    validate: Option<&'static str>,
}

/// One game only: no other games in the library.
const EXTRA_GAMES: [ExtraGame; 0] = [];

struct Extra {
    def: &'static ExtraGame,
    icon: Option<TextureHandle>,
    title: Option<TextureHandle>,
    background: Option<TextureHandle>,
}
const XCL: &str = r"E:\XCL";
const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
/// The emulator the run scripts start. Without it (or without the script) PLAY reads UNAVAILABLE.
const EMULATOR: &str = r"E:\XCL\wt-one\target\release\victory.exe";

/// Foxhound's own build (its profile does not need the one above).
const FOX_EMULATOR: &str = r"E:\XCL\wt-fox\target\release\victory.exe";

#[derive(Clone)]
struct Profile {
    name: String,
    script: String,
    args: String,
    warm: String,
    warm_args: String,
}

/// Profiles of a portable (release) launcher: the port's own `scripts\play-nvidia.ps1` with the
/// settings tested on an 8 GB RTX card; the game's exe is added from the chosen game folder.
fn portable_profiles() -> Vec<Profile> {
    // WARM CACHE: the same switches with -WarmAll (every known pipeline built ahead, then it exits)
    let p = |n: &str, a: &str| Profile {
        name: n.into(),
        script: r"scripts\play-nvidia.ps1".into(),
        args: a.into(),
        warm: r"scripts\play-nvidia.ps1".into(),
        warm_args: format!("{} -WarmAll", a.replace(" -Preload", "")),
    };
    // First the settings picked for this card (RTX 20 to 50); then fixed ones to try by hand, all with the look
    // fixes and ray tracing on (switches given with -More: play-nvidia.ps1 clears VICTORY_* left in the window).
    let more = format!("-More {},{}", card::LOOK, card::RT);
    let mut out = Vec::new();
    if let Some(pr) = card::detect().as_ref().and_then(card::preset) {
        out.push(p(&pr.label, &pr.args));
    }
    for (n, a) in [
        ("Series S, DLSS Ultra Performance, RT, frame gen (8 GB cards)", "-SeriesS -Dlss ultraperformance -FrameGen -Preload"),
        ("Series S, DLSS Quality, RT, frame gen", "-SeriesS -Dlss quality -FrameGen -Preload"),
        ("Series S, DLSS Balanced, RT, frame gen (faster)", "-SeriesS -Dlss balanced -FrameGen -Preload"),
        ("Series S, DLSS Performance, RT, no frame gen (RTX 20/30)", "-SeriesS -Dlss performance -Preload"),
        ("Series X, DLSS Balanced, RT, frame gen (12 GB+ cards)", "-Dlss balanced -FrameGen -Preload"),
    ] {
        out.push(p(n, &format!("{a} {more}")));
    }
    // Cards without DLSS (GTX, Radeon, Arc): AMD FSR upscaling, no ray tracing.
    out.push(p("Series S, AMD FSR Performance, no RT (cards without DLSS)", &format!("-SeriesS -FgType fsr4 -Dlss performance -Preload -More {}", card::LOOK)));
    out
}

/// The folder scripts are found in and run from: the release folder, or E:\XCL on the LNX PC.
fn script_root() -> PathBuf {
    settings::portable().map_or_else(|| PathBuf::from(XCL), Path::to_path_buf)
}

/// The game's exe in its folder: the largest exe there.
fn game_exe(dir: &Path) -> Option<PathBuf> {
    std::fs::read_dir(dir).ok()?.flatten().map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("exe")))
        .max_by_key(|p| p.metadata().map(|m| m.len()).unwrap_or(0))
}

fn default_profiles() -> Vec<Profile> {
    let p = |n: &str, s: &str, a: &str, w: &str, wa: &str| Profile {
        name: n.into(),
        script: s.into(),
        args: a.into(),
        warm: w.into(),
        warm_args: wa.into(),
    };
    vec![
        p("LNX one (RT, preload)", "play-one.ps1", "", "", ""),
        p("LNX one, hardware RT", "play-one.ps1", "-HwRt", "", ""),
        p("LNX one, no frame gen", "play-one.ps1", "-NoFG", "", ""),
        p("Foxhound + LNX menu", "run_fox_swap.ps1", "", "prep_fox.ps1", ""),
        p("Series S", "run_series_s.ps1", "", "warm_cache.ps1", ""),
        p("BR port", "run_br_play.ps1", "", "warm_br.ps1", ""),
    ]
}

/// Every port built on this PC: a folder under E:\XCL with `target\release\victory.exe` and a `scripts` folder
/// (its own launcher). Each is offered as a profile that starts it through `play-port.ps1`, after the
/// hand-made profiles. A folder whose exe one of those already starts is still listed: the list is cheap.
fn detected_ports() -> Vec<Profile> {
    let Ok(dirs) = std::fs::read_dir(XCL) else { return Vec::new() };
    let mut out: Vec<Profile> = dirs
        .flatten()
        .map(|d| d.path())
        .filter(|d| d.join(r"target\release\victory.exe").exists() && d.join("scripts").is_dir())
        .filter(|d| !d.to_string_lossy().contains(' '))
        .map(|d| {
            let name = d.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            Profile { name: format!("Port: {name}"), script: "play-port.ps1".into(), args: format!("-Repo {}", d.display()), warm: String::new(), warm_args: String::new() }
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn load_profiles(dir: &Path) -> Vec<Profile> {
    if settings::portable().is_some() {
        return portable_profiles();
    }
    let mut all = load_listed_profiles(dir);
    all.extend(detected_ports());
    all
}

fn load_listed_profiles(dir: &Path) -> Vec<Profile> {
    let Ok(text) = std::fs::read_to_string(dir.join("profiles.txt")) else {
        return default_profiles();
    };
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let f: Vec<&str> = line.split('|').map(str::trim).collect();
        if f.len() >= 2 {
            let g = |i: usize| f.get(i).copied().unwrap_or("").to_string();
            out.push(Profile { name: g(0), script: g(1), args: g(2), warm: g(3), warm_args: g(4) });
        }
    }
    if out.is_empty() { default_profiles() } else { out }
}

/// A texture made at the exact size it is drawn (in screen pixels): resized once with Lanczos on premultiplied
/// colour, so small icons stay sharp instead of shimmering from a large image squeezed by the GPU.
/// `sharpen` adds a light unsharp mask (for art that had to be enlarged).
fn crisp(ctx: &egui::Context, name: &str, bytes: &[u8], width_pts: f32, sharpen: bool) -> Option<TextureHandle> {
    let img = image::load_from_memory(bytes).ok()?.to_rgba8();
    let tw = (width_pts * ctx.pixels_per_point()).round().max(1.0) as u32;
    let th = ((tw as f32) * img.height() as f32 / img.width() as f32).round().max(1.0) as u32;
    let mut pre = img;
    for px in pre.pixels_mut() {
        let a = u32::from(px.0[3]);
        for c in 0..3 {
            px.0[c] = ((u32::from(px.0[c]) * a + 127) / 255) as u8;
        }
    }
    let mut out = image::imageops::resize(&pre, tw, th, image::imageops::FilterType::Lanczos3);
    if sharpen {
        out = image::imageops::unsharpen(&out, 1.1, 2);
    }
    let ci = egui::ColorImage::from_rgba_premultiplied([tw as usize, th as usize], out.as_raw());
    Some(ctx.load_texture(name, ci, egui::TextureOptions::LINEAR))
}

/// PNG bytes cropped to the box that holds visible pixels (alpha above a small threshold).
fn trim_transparent(bytes: &[u8]) -> Option<Vec<u8>> {
    let img = image::load_from_memory(bytes).ok()?.to_rgba8();
    let (w, h) = img.dimensions();
    let (mut x0, mut y0, mut x1, mut y1) = (w, h, 0u32, 0u32);
    for (x, y, p) in img.enumerate_pixels() {
        if p.0[3] > 8 {
            x0 = x0.min(x);
            y0 = y0.min(y);
            x1 = x1.max(x);
            y1 = y1.max(y);
        }
    }
    if x1 < x0 || y1 < y0 {
        return None;
    }
    let crop = image::imageops::crop_imm(&img, x0, y0, x1 - x0 + 1, y1 - y0 + 1).to_image();
    let mut out = Vec::new();
    crop.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png).ok()?;
    Some(out)
}

/// The logo with its white page made see-through (flood from the border), and nothing
/// kept that is not joined to the middle (drops the small registered mark).
fn logo_image(bytes: &[u8]) -> Option<egui::ColorImage> {
    let img = image::load_from_memory(bytes).ok()?.to_rgba8();
    let (w, h) = (img.width() as usize, img.height() as usize);
    let white = |x: usize, y: usize| {
        let p = img.get_pixel(x as u32, y as u32).0;
        p[0] > 235 && p[1] > 235 && p[2] > 235
    };
    let mut bg = vec![false; w * h];
    let mut stack = Vec::new();
    for x in 0..w {
        stack.push((x, 0));
        stack.push((x, h - 1));
    }
    for y in 0..h {
        stack.push((0, y));
        stack.push((w - 1, y));
    }
    while let Some((x, y)) = stack.pop() {
        if bg[y * w + x] || !white(x, y) {
            continue;
        }
        bg[y * w + x] = true;
        if x > 0 { stack.push((x - 1, y)); }
        if y > 0 { stack.push((x, y - 1)); }
        if x + 1 < w { stack.push((x + 1, y)); }
        if y + 1 < h { stack.push((x, y + 1)); }
    }
    let mut keep = vec![false; w * h];
    let mut stack = vec![(w / 2, h / 2)];
    while let Some((x, y)) = stack.pop() {
        if keep[y * w + x] || bg[y * w + x] {
            continue;
        }
        keep[y * w + x] = true;
        if x > 0 { stack.push((x - 1, y)); }
        if y > 0 { stack.push((x, y - 1)); }
        if x + 1 < w { stack.push((x + 1, y)); }
        if y + 1 < h { stack.push((x, y + 1)); }
    }
    let (mut x0, mut y0, mut x1, mut y1) = (w, h, 0, 0);
    for y in 0..h {
        for x in 0..w {
            if keep[y * w + x] {
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x);
                y1 = y1.max(y);
            }
        }
    }
    if x1 < x0 {
        return None;
    }
    let (cw, ch) = (x1 - x0 + 1, y1 - y0 + 1);
    let mut px = Vec::with_capacity(cw * ch * 4);
    for y in y0..=y1 {
        for x in x0..=x1 {
            let p = img.get_pixel(x as u32, y as u32).0;
            let a = if keep[y * w + x] { 255 } else { 0 };
            px.extend_from_slice(&[p[0], p[1], p[2], a]);
        }
    }
    Some(egui::ColorImage::from_rgba_unmultiplied([cw, ch], &px))
}

#[derive(PartialEq)]
enum Tab {
    Games,
    UpdateLog,
    Settings,
}

struct App {
    logo: Option<TextureHandle>,
    title_img: Option<TextureHandle>,
    game_icon: Option<TextureHandle>,
    pfp: Option<TextureHandle>,
    /// The other games in the library; `game` 0 is the first game above, `game` n is `extra[n - 1]`.
    extra: Vec<Extra>,
    game: usize,
    progress: Progress,
    background: Option<TextureHandle>,
    profiles: Vec<Profile>,
    chosen: usize,
    tab: Tab,
    status: String,
    collapsed: bool,
    menu: bool,
    /// Where the profile list's openers (the dots button, the profile line) were drawn this frame: a press there
    /// toggles the list instead of closing it as a press outside.
    opener: [egui::Rect; 2],
    cfg: Config,
    job: SharedJob,
    page: usize,
    confirm_move: Option<PathBuf>,
    update: std::sync::Arc<std::sync::Mutex<String>>,
    /// the note for the card's own settings (portable mode), shown under the profile line
    card_note: Option<String>,
    /// UPDATE in the game's settings
    port_update: update::Shared,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from(r"E:\XCL\launcher"));
        let home = PathBuf::from(r"E:\XCL\launcher");
        let find = |name: &str| {
            [exe_dir.join("assets"), home.join("assets")].into_iter().map(|a| a.join(name)).find(|p| p.exists())
        };
        let ctx = &cc.egui_ctx;
        // The game's own pictures (its package art), read from the game folder at every start: nothing of them is
        // kept in the launcher's files.
        let game_dir = PathBuf::from(Config::load().game_dir);
        let from_game = |file: &str, tex: &str, w: f32, sharpen: bool| {
            std::fs::read(game_dir.join(file)).ok().and_then(|b| crisp(ctx, tex, &b, w, sharpen))
        };
        let load = |name: &str, tex: &str, w: f32, sharpen: bool| {
            find(name).and_then(|p| std::fs::read(p).ok()).and_then(|b| crisp(ctx, tex, &b, w, sharpen))
        };
        // The art is the game's own (its package pictures, the same file names in every copy of the game): none is
        // shipped with the launcher, and none is drawn until the game folder is known.
        // the sidebar mark: the launcher's icon where one is beside it, else the game's own logo
        let logo = load("icon.png", "logo", 32.0, false).or_else(|| from_game("xbs_logo_150.png", "logo", 32.0, false));
        let game_icon = from_game("xbs_logo_150.png", "gameicon", 26.0, false);
        let pfp = load("pfp.png", "pfp", 30.0, false);
        let extra: Vec<Extra> = EXTRA_GAMES
            .iter()
            .map(|g| Extra {
                def: g,
                icon: load(&format!("{}_icon.png", g.key), &format!("{}_icon", g.key), 26.0, false),
                // a logo file may have empty space around it; trim it so it can be sized like the other title
                title: find(&format!("{}_title.png", g.key))
                    .and_then(|p| std::fs::read(p).ok())
                    .map(|b| trim_transparent(&b).unwrap_or(b))
                    .and_then(|b| crisp(ctx, &format!("{}_title", g.key), &b, 232.0, false)),
                background: load(&format!("{}_background.png", g.key), &format!("{}_background", g.key), 1600.0 / ctx.pixels_per_point(), true),
            })
            .collect();
        // the art is only ~600 px wide, so it is enlarged once with Lanczos and lightly sharpened
        let splash = from_game("xbs_splash.png", "background", 1600.0 / ctx.pixels_per_point(), false);
        // The splash has the title in it: no second one drawn over it.
        let title_img: Option<TextureHandle> = None;
        let background = splash;
        let profiles = if exe_dir.join("profiles.txt").exists() { load_profiles(&exe_dir) } else { load_profiles(&home) };
        let mut fonts = egui::FontDefinitions::default();
        for (key, file) in [("arial", "arial.ttf"), ("arialbd", "arialbd.ttf")] {
            if let Ok(b) = std::fs::read(format!(r"C:\Windows\Fonts\{file}")) {
                fonts.font_data.insert(key.into(), std::sync::Arc::new(egui::FontData::from_owned(b)));
            }
        }
        let base = fonts.families.get(&egui::FontFamily::Proportional).cloned().unwrap_or_default();
        let mut bold = base.clone();
        if fonts.font_data.contains_key("arial") {
            fonts.families.get_mut(&egui::FontFamily::Proportional).unwrap().insert(0, "arial".into());
        }
        if fonts.font_data.contains_key("arialbd") {
            bold.insert(0, "arialbd".into());
        }
        fonts.families.insert(egui::FontFamily::Name("bold".into()), bold);
        cc.egui_ctx.set_fonts(fonts);
        let mut style = (*cc.egui_ctx.global_style()).clone();
        style.visuals = egui::Visuals::dark();
        style.visuals.window_fill = Color32::BLACK;
        style.visuals.panel_fill = Color32::BLACK;
        cc.egui_ctx.set_global_style(style);
        let cfg = Config::load();
        let update = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        if cfg.auto_update {
            update_job(update.clone(), cc.egui_ctx.clone());
        }
        // a release install looks for a newer release at start (nothing is downloaded until UPDATE is pressed)
        let port_update = update::Shared::default();
        if let Some(root) = settings::portable() {
            update::check(root.to_path_buf(), port_update.clone(), cc.egui_ctx.clone());
            update::start_menu(PathBuf::from(&cfg.game_dir));
        }
        App { collapsed: std::env::var_os("LAUNCHER_COLLAPSED").is_some(), menu: std::env::var_os("LAUNCHER_MENU").is_some(), opener: [egui::Rect::NOTHING; 2], cfg, job: Default::default(), page: 4, confirm_move: None, update, port_update, card_note: card::detect().as_ref().and_then(card::preset).map(|p| p.note), logo, title_img, game_icon, pfp, extra, game: 0, progress: Progress::load(&[exe_dir.clone(), home.clone()]), background, profiles, chosen: 0, tab: if std::env::var_os("LAUNCHER_TAB").is_some() { Tab::Settings } else { Tab::Games }, status: String::new() }
    }

    fn run_script(&mut self, script: &str, args: &str) {
        let path = script_root().join(script);
        if !path.exists() {
            self.status = format!("Missing: {}", path.display());
            return;
        }
        let exe = if settings::portable().is_some() {
            match game_exe(Path::new(&self.cfg.game_dir)) {
                Some(e) => Some(e),
                None => {
                    if !self.pick_game_folder() {
                        return;
                    }
                    match game_exe(Path::new(&self.cfg.game_dir)) {
                        Some(e) => Some(e),
                        None => return,
                    }
                }
            }
        } else {
            None
        };
        let mut cmd = Command::new("powershell.exe");
        cmd.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"]).arg(&path);
        if let Some(e) = &exe {
            cmd.arg("-Exe").arg(e);
        }
        // Launch arguments (SETTINGS): "-Name" words go to the script after the profile's (-WarmAll, -NoFG, ...);
        // NAME=VALUE pairs are set in its environment, and a VICTORY_ switch also goes into -More, since
        // play-nvidia.ps1 clears the VICTORY_ switches it finds in its environment (paths it keeps).
        const KEPT: [&str; 10] = ["VICTORY_MENU_PAD", "VICTORY_HOME", "VICTORY_ADAPTER", "VICTORY_CONFIG", "VICTORY_GAME_DIR", "VICTORY_CACHE_DIR", "VICTORY_DATA_DIR", "VICTORY_STREAMLINE_DIR", "VICTORY_FIDELITYFX_DIR", "VICTORY_LOG"];
        let mut words: Vec<String> = args.split_whitespace().map(str::to_string).collect();
        let mut extra_more = Vec::new();
        for w in self.cfg.env.split_whitespace() {
            if let Some((k, v)) = w.split_once('=') {
                cmd.env(k, v);
            }
        }
        for w in self.cfg.launch_args.split_whitespace() {
            if let Some((k, v)) = w.split_once('=') {
                cmd.env(k, v);
                if k.starts_with("VICTORY_") && !KEPT.contains(&k) {
                    extra_more.push(w.to_string());
                }
            } else if w.starts_with('-') && !words.iter().any(|a| a.eq_ignore_ascii_case(w)) {
                words.push(w.to_string());
            }
        }
        if !extra_more.is_empty() {
            // into the profile's -More list (later pairs win there), or a -More of their own
            match words.iter().position(|a| a.eq_ignore_ascii_case("-More")) {
                Some(i) if i + 1 < words.len() => words[i + 1] = format!("{},{}", words[i + 1], extra_more.join(",")),
                _ => {
                    words.push("-More".into());
                    words.push(extra_more.join(","));
                }
            }
        }
        // -WarmAll builds every pipeline and exits; -Preload beside it is not needed
        if words.iter().any(|a| a.eq_ignore_ascii_case("-WarmAll")) {
            words.retain(|a| !a.eq_ignore_ascii_case("-Preload"));
        }
        for a in &words {
            cmd.arg(a);
        }
        let args = words.join(" ");
        cmd.current_dir(script_root()).creation_flags(CREATE_NEW_CONSOLE);
        self.status = match cmd.spawn() {
            Ok(c) => {
                track(c);
                format!("Started {script} {args}")
            }
            Err(e) => format!("Could not start {script}: {e}"),
        };
    }
}

impl App {
    /// Asks for the game folder (the one with game.exe) and keeps it. True when one was kept.
    fn pick_game_folder(&mut self) -> bool {
        let Some(d) = rfd::FileDialog::new().set_title("Pick your game folder (the one with the game's .exe)").pick_folder() else {
            self.status = "No folder picked. PLAY asks again.".into();
            return false;
        };
        if game_exe(&d).is_none() {
            self.status = format!("No game .exe in {}. Pick the folder that has the game's .exe in it.", d.display());
            return false;
        }
        let first = game_exe(Path::new(&self.cfg.game_dir)).is_none();
        self.cfg.game_dir = d.to_string_lossy().into_owned();
        self.cfg.save();
        self.status = "Game folder kept. Press PLAY.".into();
        // the game's name and art are read at start: started again once, so they show now
        if first {
            if let Ok(me) = std::env::current_exe() {
                if Command::new(&me).current_dir(me.parent().unwrap_or(Path::new("."))).spawn().is_ok() {
                    std::process::exit(0);
                }
            }
        }
        true
    }

    /// COPY LOG: the help report to the clipboard and a file on the Desktop.
    fn copy_report(&mut self, ctx: &egui::Context) {
        let p = &self.profiles[self.chosen];
        let ended = settings::RUN_ENDED.load(std::sync::atomic::Ordering::Relaxed);
        let code = ended.then(|| settings::LAST_EXIT.load(std::sync::atomic::Ordering::Relaxed));
        let (text, file) = card::report(&p.name, &p.args, code);
        ctx.copy_text(text);
        self.status = match file {
            Some(f) => {
                let _ = Command::new("explorer.exe").arg("/select,").arg(&f).spawn();
                format!("Report copied, and saved as {}. Send that file to the LNX team.", f.display())
            }
            None => "Report copied to the clipboard: paste it in a text file and send it to the LNX team.".into(),
        };
    }
}

/// Text wrapped to the column left of the progress panel (270 px), its top at `at`; gives the height it took + 6.
fn wrapped(ui: &egui::Ui, at: egui::Pos2, text: impl Into<String>, font: FontId, color: Color32) -> f32 {
    let g = ui.painter().layout(text.into(), font, color, 270.0);
    let h = g.size().y;
    // a dark backing, as the progress panel has, so the text reads on light art
    ui.painter().rect_filled(egui::Rect::from_min_size(at, g.size()).expand2(Vec2::new(7.0, 4.0)), CornerRadius::same(5), Color32::from_black_alpha(185));
    ui.painter().galley(at, g, color);
    h + 12.0
}

fn bold(size: f32) -> FontId {
    FontId::new(size, egui::FontFamily::Name("bold".into()))
}

/// Letter-spaced capitals, as the launcher sets its menu and buttons.
fn tracked(s: &str) -> String {
    s.chars().map(|c| c.to_string()).collect::<Vec<_>>().join("\u{200a}")
}

/// The launcher's PLAY slab: dark rim, pale gradient, white top edge, soft drop shadow, bold capitals.
fn pill(ui: &mut egui::Ui, text: &str, size: f32) -> egui::Response {
    pill_state(ui, text, size, true)
}

fn pill_state(ui: &mut egui::Ui, text: &str, size: f32, enabled: bool) -> egui::Response {
    pill_sized(ui, text, size, enabled, 205.0)
}

fn pill_sized(ui: &mut egui::Ui, text: &str, size: f32, enabled: bool, width: f32) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 50.0), egui::Sense::click());
    let hot = resp.hovered() && enabled;
    let p = ui.painter();
    let rim = if enabled { Color32::from_rgb(244, 244, 246) } else { Color32::from_rgb(120, 120, 124) };
    p.rect_filled(rect.translate(Vec2::new(0.0, 2.0)).expand(1.0), CornerRadius::same(8), Color32::from_black_alpha(90));
    p.rect_filled(rect, CornerRadius::same(7), rim);
    let line = rect.shrink(2.5);
    p.rect_filled(line, CornerRadius::same(5), Color32::from_rgb(22, 22, 24));
    let face = line.shrink(1.3);
    let (top, bot) = if !enabled {
        (Color32::from_rgb(150, 150, 152), Color32::from_rgb(118, 118, 121))
    } else if hot {
        (Color32::from_rgb(255, 255, 255), Color32::from_rgb(222, 222, 224))
    } else {
        (Color32::from_rgb(248, 248, 249), Color32::from_rgb(206, 206, 209))
    };
    // the face, as rounded strips from light to a little darker
    let n = 24;
    for i in 0..n {
        let t = i as f32 / (n - 1) as f32;
        let c = Color32::from_rgb(
            (f32::from(top.r()) * (1.0 - t) + f32::from(bot.r()) * t) as u8,
            (f32::from(top.g()) * (1.0 - t) + f32::from(bot.g()) * t) as u8,
            (f32::from(top.b()) * (1.0 - t) + f32::from(bot.b()) * t) as u8,
        );
        let y0 = face.min.y + face.height() * i as f32 / n as f32;
        let y1 = face.min.y + face.height() * (i + 1) as f32 / n as f32 + 0.6;
        let inset = if i < 2 || i > n - 3 { 1.5 } else { 0.0 };
        p.rect_filled(egui::Rect::from_min_max(egui::pos2(face.min.x + inset, y0), egui::pos2(face.max.x - inset, y1.min(face.max.y))), 0.0, c);
    }
    let ink = if enabled { Color32::from_rgb(24, 24, 26) } else { Color32::from_rgb(70, 70, 74) };
    p.text(rect.center(), egui::Align2::CENTER_CENTER, tracked(text), bold(size), ink);
    resp
}

const ORANGE: Color32 = Color32::from_rgb(252, 175, 23);

impl App {
    /// Window controls (minimize, maximize, close at the top right), a drag strip and resize edges.
    fn controls(&mut self, ui: &mut egui::Ui, w: f32) {
        let ctx = ui.ctx().clone();
        let h = ui.max_rect().height();
        let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
        // the drag strip goes down first, so the buttons above it win the click
        let drag = ui.interact(egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(w, 34.0)), egui::Id::new("drag"), egui::Sense::click_and_drag());
        if drag.drag_started() {
            ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
        }
        if drag.double_clicked() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
        }
        // minimize, maximize, close: thin white glyphs at the top right, no frames (as in the original)
        let ink = Color32::from_rgb(235, 235, 238);
        for (i, id) in ["min", "max", "close"].into_iter().enumerate() {
            let c = egui::pos2(w - 97.0 + 38.5 * i as f32, 21.0);
            let r = ui.interact(egui::Rect::from_center_size(c, Vec2::new(34.0, 28.0)), egui::Id::new(id), egui::Sense::click());
            let col = if r.hovered() { Color32::WHITE } else { ink };
            let st = Stroke::new(if r.hovered() { 1.8 } else { 1.4 }, col);
            let p = ui.painter();
            match i {
                0 => {
                    p.line_segment([c + Vec2::new(-5.5, 0.0), c + Vec2::new(5.5, 0.0)], st);
                }
                1 => {
                    p.rect_stroke(egui::Rect::from_center_size(c, Vec2::splat(10.0)), CornerRadius::same(1), st, egui::StrokeKind::Inside);
                }
                _ => {
                    p.line_segment([c + Vec2::new(-5.0, -5.0), c + Vec2::new(5.0, 5.0)], st);
                    p.line_segment([c + Vec2::new(-5.0, 5.0), c + Vec2::new(5.0, -5.0)], st);
                }
            }
            if r.clicked() {
                ctx.send_viewport_cmd(match i {
                    0 => egui::ViewportCommand::Minimized(true),
                    1 => egui::ViewportCommand::Maximized(!maximized),
                    _ => egui::ViewportCommand::Close,
                });
            }
        }
        // resize from the edges and corners
        if !maximized {
            if let Some(p) = ctx.pointer_hover_pos() {
                use egui::viewport::ResizeDirection as D;
                let m = 6.0;
                let (l, r, t, b) = (p.x < m, p.x > w - m, p.y < m, p.y > h - m);
                let dir = match (l, r, t, b) {
                    (true, _, true, _) => Some(D::NorthWest),
                    (_, true, true, _) => Some(D::NorthEast),
                    (true, _, _, true) => Some(D::SouthWest),
                    (_, true, _, true) => Some(D::SouthEast),
                    (true, ..) => Some(D::West),
                    (_, true, ..) => Some(D::East),
                    (_, _, true, _) => Some(D::North),
                    (_, _, _, true) => Some(D::South),
                    _ => None,
                };
                if let Some(d) = dir {
                    ctx.set_cursor_icon(match d {
                        D::West | D::East => egui::CursorIcon::ResizeHorizontal,
                        D::North | D::South => egui::CursorIcon::ResizeVertical,
                        D::NorthWest | D::SouthEast => egui::CursorIcon::ResizeNwSe,
                        _ => egui::CursorIcon::ResizeNeSw,
                    });
                    if ctx.input(|i| i.pointer.primary_pressed()) {
                        ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(d));
                    }
                }
            }
        }
    }
}

/// Where the build stands on the progress scale. Read from progress.txt.
#[derive(Clone)]
struct Progress {
    milestone: String,
    updated: String,
    note: String,
    story: f32,
    rendering: f32,
    fps: f32,
    stability: f32,
}

/// The ladder: each step is worth these points; past Playable four tracks fill 50 to 100.
const LADDER: [(&str, f32); 7] = [
    ("Groundwork", 0.0),
    ("Exe runs", 10.0),
    ("First frame", 20.0),
    ("Main menu", 30.0),
    ("In the world", 40.0),
    ("Playable", 50.0),
    ("Complete", 100.0),
];

impl Progress {
    fn load(dirs: &[PathBuf]) -> Progress {
        let mut p = Progress {
            milestone: "In the world".into(),
            updated: String::new(),
            note: String::new(),
            story: 0.0,
            rendering: 0.0,
            fps: 0.0,
            stability: 0.0,
        };
        // a progress.txt beside the exe (or in the LNX folder) wins; else the one built in, so a release zip without
        // the file still shows where the build stands
        let text = dirs
            .iter()
            .find_map(|d| std::fs::read_to_string(d.join("progress.txt")).ok())
            .unwrap_or_else(|| include_str!("../progress.txt").to_string());
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with('#') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else { continue };
            let (k, v) = (k.trim(), v.trim());
            let frac = v.parse::<f32>().unwrap_or(0.0).clamp(0.0, 1.0);
            match k {
                "milestone" => p.milestone = v.into(),
                "updated" => p.updated = v.into(),
                "note" => p.note = v.into(),
                "story" => p.story = frac,
                "rendering" => p.rendering = frac,
                "performance_fps" => p.fps = v.parse().unwrap_or(0.0),
                "stability" => p.stability = frac,
                _ => {}
            }
        }
        p
    }

    fn base(&self) -> f32 {
        LADDER.iter().find(|(n, _)| n.eq_ignore_ascii_case(&self.milestone)).map(|(_, v)| *v).unwrap_or(0.0)
    }

    fn playable(&self) -> bool {
        self.base() >= 50.0
    }

    fn percent(&self) -> f32 {
        if self.base() >= 100.0 {
            return 100.0;
        }
        let mut v = self.base();
        if self.playable() {
            v += self.story * 17.5 + self.rendering * 12.5 + (self.fps / 30.0).clamp(0.0, 1.0) * 10.0 + self.stability * 10.0;
        }
        v.min(100.0)
    }
}

/// The sunset of the title: blue, violet, pink, orange.
fn sunset(t: f32) -> Color32 {
    let stops: [(f32, [f32; 3]); 4] = [(0.0, [75.0, 95.0, 208.0]), (0.35, [168.0, 85.0, 214.0]), (0.65, [248.0, 90.0, 170.0]), (1.0, [255.0, 168.0, 76.0])];
    let t = t.clamp(0.0, 1.0);
    for w in stops.windows(2) {
        let (a, b) = (w[0], w[1]);
        if t <= b.0 {
            let k = ((t - a.0) / (b.0 - a.0)).clamp(0.0, 1.0);
            let c = |i: usize| (a.1[i] + (b.1[i] - a.1[i]) * k) as u8;
            return Color32::from_rgb(c(0), c(1), c(2));
        }
    }
    Color32::from_rgb(255, 168, 76)
}

/// A bar filled to `frac`, coloured by position along the whole track.
fn gradient_bar(p: &egui::Painter, rect: egui::Rect, frac: f32) {
    p.rect_filled(rect, CornerRadius::same(4), Color32::from_rgba_unmultiplied(255, 255, 255, 28));
    let fw = rect.width() * frac.clamp(0.0, 1.0);
    if fw < 1.0 {
        return;
    }
    let n = 48;
    let mut mesh = egui::Mesh::default();
    for i in 0..=n {
        let x = rect.min.x + fw * i as f32 / n as f32;
        let c = sunset((x - rect.min.x) / rect.width());
        mesh.colored_vertex(egui::pos2(x, rect.min.y), c);
        mesh.colored_vertex(egui::pos2(x, rect.max.y), c);
    }
    for i in 0..n as u32 {
        let (a, b, c, d) = (2 * i, 2 * i + 1, 2 * i + 2, 2 * i + 3);
        mesh.add_triangle(a, c, b);
        mesh.add_triangle(b, c, d);
    }
    p.add(egui::Shape::mesh(mesh));
}

impl App {
    /// The full-height panel on the right: how far the emulation has got.
    fn draw_progress(&self, ui: &egui::Ui, full: egui::Rect, x: f32) {
        let pr = egui::Rect::from_min_max(egui::pos2(x, 104.0), egui::pos2(full.max.x - 28.0, 104.0 + 318.0));
        if pr.width() < 300.0 {
            return;
        }
        let p = ui.painter();
        let pg = &self.progress;
        let pct = pg.percent();
        p.rect_filled(pr, CornerRadius::same(6), Color32::from_black_alpha(185));
        p.rect_stroke(pr, CornerRadius::same(6), Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 130, 200, 90)), egui::StrokeKind::Inside);
        gradient_bar(p, egui::Rect::from_min_size(pr.min + Vec2::new(0.0, 0.0), Vec2::new(pr.width(), 3.0)), 1.0);

        let x0 = pr.min.x + 22.0;
        let x1 = pr.max.x - 22.0;
        let mut y = pr.min.y + 24.0;
        p.text(egui::pos2(x0, y), egui::Align2::LEFT_CENTER, tracked("EMULATION PROGRESS"), bold(11.0), Color32::from_rgb(255, 130, 195));
        p.text(egui::pos2(x1, y), egui::Align2::RIGHT_CENTER, tracked("PROGRESS"), FontId::proportional(9.5), Color32::from_rgb(170, 165, 185));

        y += 42.0;
        let shown = if (pct - pct.round()).abs() < 0.05 { format!("{:.0}%", pct) } else { format!("{:.1}%", pct) };
        p.text(egui::pos2(x0, y), egui::Align2::LEFT_CENTER, shown, bold(50.0), Color32::WHITE);
        p.text(egui::pos2(x1, y - 8.0), egui::Align2::RIGHT_CENTER, &pg.milestone, bold(16.0), sunset(0.62));
        p.text(egui::pos2(x1, y + 12.0), egui::Align2::RIGHT_CENTER, "current milestone", FontId::proportional(10.0), Color32::from_rgb(170, 165, 185));

        y += 44.0;
        let bar = egui::Rect::from_min_max(egui::pos2(x0, y), egui::pos2(x1, y + 16.0));
        gradient_bar(p, bar, pct / 100.0);
        for (name, v) in LADDER.iter().skip(1) {
            let tx = bar.min.x + bar.width() * v / 100.0;
            if *v < 100.0 {
                p.line_segment([egui::pos2(tx, bar.min.y - 3.0), egui::pos2(tx, bar.max.y + 3.0)], Stroke::new(1.0, Color32::from_white_alpha(90)));
            }
            let short = match *name {
                "Exe runs" => "EXE",
                "First frame" => "FRAME",
                "Main menu" => "MENU",
                "In the world" => "WORLD",
                "Playable" => "PLAYABLE",
                _ => "COMPLETE",
            };
            let align = if *v >= 100.0 { egui::Align2::RIGHT_TOP } else { egui::Align2::CENTER_TOP };
            let on = pct + 0.01 >= *v;
            let col = if on { Color32::from_rgb(235, 230, 245) } else { Color32::from_rgb(130, 125, 148) };
            p.text(egui::pos2(tx, bar.max.y + 8.0), align, short, FontId::proportional(8.5), col);
        }

        y += 56.0;
        let head = if pg.playable() { "THE FOUR TRACKS, 50 TO 100" } else { "THE FOUR TRACKS COUNT ONCE IT IS PLAYABLE" };
        p.text(egui::pos2(x0, y), egui::Align2::LEFT_CENTER, tracked(head), bold(9.5), Color32::from_rgb(170, 165, 185));
        y += 18.0;
        let tracks = [
            ("Story", pg.story, 17.5_f32),
            ("Rendering", pg.rendering, 12.5),
            ("Performance", (pg.fps / 30.0).clamp(0.0, 1.0), 10.0),
            ("Stability", pg.stability, 10.0),
        ];
        for (name, f, pts) in tracks {
            y += 20.0;
            p.text(egui::pos2(x0, y), egui::Align2::LEFT_CENTER, name, FontId::proportional(11.0), Color32::from_rgb(225, 222, 235));
            let tr = egui::Rect::from_min_max(egui::pos2(x0 + 92.0, y - 4.0), egui::pos2(x1 - 64.0, y + 4.0));
            gradient_bar(p, tr, if pg.playable() { f } else { 0.0 });
            let got = if pg.playable() { f * pts } else { 0.0 };
            p.text(egui::pos2(x1, y), egui::Align2::RIGHT_CENTER, format!("{:.1} / {}", got, pts), FontId::proportional(10.0), Color32::from_rgb(170, 165, 185));
        }

        let foot = if pg.updated.is_empty() {
            "Self-assessed progress".to_string()
        } else {
            format!("Self-assessed progress · updated {}", pg.updated)
        };
        p.text(egui::pos2(x0, pr.max.y - 16.0), egui::Align2::LEFT_CENTER, foot, FontId::proportional(9.5), Color32::from_rgb(150, 145, 168));
    }
}

impl App {
    /// A clean list of profiles in a dark card; the chosen one has the orange marker.
    fn profile_menu(&mut self, ui: &mut egui::Ui, at: egui::Pos2) {
        let row = 34.0;
        let t = ui.ctx().animate_bool_with_time(egui::Id::new("profile-menu-open"), self.menu, 0.14);
        if t <= 0.0 {
            return;
        }
        // as wide as the longest name (bold, as the chosen one is drawn), never narrower than 205
        let widest = self.profiles.iter().map(|p| ui.ctx().fonts_mut(|f| f.layout_no_wrap(p.name.clone(), bold(11.5), Color32::WHITE).size().x)).fold(0.0, f32::max);
        let card = egui::Rect::from_min_size(at + Vec2::new(0.0, -6.0 * (1.0 - t)), Vec2::new((widest + 30.0).max(205.0), row * self.profiles.len() as f32 + 10.0));
        let mut lp = ui.ctx().layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::new("profile-menu")));
        lp.set_opacity(t);
        lp.rect_filled(card.translate(Vec2::new(0.0, 4.0)), CornerRadius::same(8), Color32::from_black_alpha(120));
        lp.rect_filled(card, CornerRadius::same(7), Color32::from_rgb(28, 28, 30));
        lp.rect_stroke(card, CornerRadius::same(7), Stroke::new(1.0, Color32::from_rgb(70, 70, 74)), egui::StrokeKind::Inside);
        let mut pick = None;
        for i in 0..self.profiles.len() {
            let r = egui::Rect::from_min_size(card.min + Vec2::new(5.0, 5.0 + row * i as f32), Vec2::new(card.width() - 10.0, row));
            let resp = ui.interact(r, egui::Id::new(("profile-row", i)), egui::Sense::click());
            if resp.hovered() {
                lp.rect_filled(r, CornerRadius::same(4), Color32::from_white_alpha(22));
            }
            if i == self.chosen {
                lp.rect_filled(egui::Rect::from_min_size(r.min + Vec2::new(0.0, 7.0), Vec2::new(3.0, row - 14.0)), 0.0, ORANGE);
            }
            let col = if i == self.chosen { Color32::WHITE } else { Color32::from_rgb(200, 200, 205) };
            lp.text(r.min + Vec2::new(14.0, row / 2.0), egui::Align2::LEFT_CENTER, &self.profiles[i].name, if i == self.chosen { bold(11.5) } else { FontId::proportional(11.5) }, col);
            if resp.clicked() {
                pick = Some(i);
            }
        }
        if let Some(i) = pick {
            self.chosen = i;
            self.menu = false;
        } else if ui.input(|i| i.pointer.any_pressed()) {
            // a press outside the card closes it
            let on_card = ui.input(|i| i.pointer.interact_pos()).is_some_and(|p| card.contains(p));
            let on_opener = ui.input(|i| i.pointer.interact_pos()).is_some_and(|p| self.opener.iter().any(|r| r.contains(p)));
            if !on_card && !on_opener {
                self.menu = false;
            }
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let full = ui.max_rect();
        let (w, h) = (full.width(), full.height());
        // the sidebar folds to a strip of icons (animated)
        let t = ui.ctx().animate_bool_with_time(egui::Id::new("collapse"), self.collapsed, 0.18);
        let side = 222.0 + (90.0 - 222.0) * t;
        let narrow = t > 0.5;
        let art = egui::Rect::from_min_max(egui::pos2(full.min.x + side, full.min.y), full.max);

        // ---- art ----
        ui.painter().rect_filled(full, 0.0, Color32::BLACK);
        let bg_tex = match self.game {
            0 => self.background.as_ref(),
            n => self.extra[n - 1].background.as_ref(),
        };
        if let Some(bg) = bg_tex {
            let ts = bg.size_vec2();
            let (pa, ta) = (art.width() / art.height(), ts.x / ts.y);
            let uv = if ta > pa {
                let k = pa / ta;
                egui::Rect::from_min_max(egui::pos2(0.5 - k / 2.0, 0.0), egui::pos2(0.5 + k / 2.0, 1.0))
            } else {
                let k = ta / pa;
                egui::Rect::from_min_max(egui::pos2(0.0, 0.5 - k / 2.0), egui::pos2(1.0, 0.5 + k / 2.0))
            };
            ui.painter().image(bg.id(), art, uv, Color32::WHITE);
        } else {
            ui.painter().rect_filled(art, 0.0, Color32::from_rgb(40, 34, 48));
        }
        let dim = ui.ctx().animate_bool_with_time(egui::Id::new("dim-art"), self.tab != Tab::Games, 0.2);
        if dim > 0.0 {
            ui.painter().rect_filled(art, 0.0, Color32::from_black_alpha((215.0 * dim) as u8));
        }

        // ---- sidebar ----
        if let Some(l) = &self.logo {
            let sz = l.size_vec2();
            let lx = if narrow { side / 2.0 - 16.0 } else { 28.0 };
            let r = egui::Rect::from_min_size(egui::pos2(lx, 34.0), Vec2::new(32.0, 32.0 * sz.y / sz.x));
            ui.painter().image(l.id(), r, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), Color32::WHITE);
        }
        if self.tab == Tab::UpdateLog {
            // no library on the update log: the sidebar keeps only the logo
        } else if narrow {
            // only the icons, centred; the orange marker stays on the chosen game
            ui.painter().rect_filled(egui::Rect::from_min_size(egui::pos2(0.0, 148.0 + 44.0 * self.game as f32), Vec2::new(3.0, 30.0)), 0.0, ORANGE);
            let icons: Vec<&Option<TextureHandle>> = std::iter::once(&self.game_icon).chain(self.extra.iter().map(|e| &e.icon)).collect();
            for (i, icon) in icons.into_iter().enumerate() {
                let cy = 163.0 + 44.0 * i as f32;
                if let Some(tx) = icon {
                    let sz = tx.size_vec2();
                    let r = egui::Rect::from_center_size(egui::pos2(side / 2.0, cy), Vec2::new(32.0, 32.0 * sz.y / sz.x));
                    ui.painter().image(tx.id(), r, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), Color32::WHITE);
                }
                let hit = egui::Rect::from_center_size(egui::pos2(side / 2.0, cy), Vec2::new(side, 40.0));
                if ui.interact(hit, egui::Id::new(("game-narrow", i)), egui::Sense::click()).clicked() {
                    self.game = i;
                    self.menu = false;
                }
            }
        } else if self.tab == Tab::Settings {
            self.settings_sidebar(ui);
        } else {
            ui.painter().text(egui::pos2(31.0, 129.0), egui::Align2::LEFT_CENTER, "My library", bold(11.5), Color32::WHITE);
            ui.painter().rect_filled(egui::Rect::from_min_size(egui::pos2(0.0, 151.0 + 44.0 * self.game as f32), Vec2::new(3.0, 24.0)), 0.0, ORANGE);
            let entries: Vec<(&Option<TextureHandle>, &str)> = std::iter::once((&self.game_icon, TITLE.as_str())).chain(self.extra.iter().map(|e| (&e.icon, e.def.name))).collect();
            for (i, (icon, name)) in entries.into_iter().enumerate() {
                let cy = 163.0 + 44.0 * i as f32;
                if let Some(tx) = icon {
                    let sz = tx.size_vec2();
                    let r = egui::Rect::from_center_size(egui::pos2(42.0, cy), Vec2::new(26.0, 26.0 * sz.y / sz.x));
                    ui.painter().image(tx.id(), r, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), Color32::WHITE);
                }
                let col = if i == self.game { Color32::WHITE } else { Color32::from_rgb(170, 170, 176) };
                ui.painter().text(egui::pos2(70.0, cy), egui::Align2::LEFT_CENTER, name, FontId::proportional(10.5), col);
                let hit = egui::Rect::from_min_size(egui::pos2(0.0, cy - 20.0), Vec2::new(side, 40.0));
                if ui.interact(hit, egui::Id::new(("game-row", i)), egui::Sense::click()).clicked() {
                    self.game = i;
                    self.menu = false;
                }
            }
        }
        // the fold button: a panel with a divider and an arrow that points the way it will go
        let ix = if narrow { side / 2.0 - 12.0 } else { 31.0 };
        let ic = egui::Rect::from_min_size(egui::pos2(ix, h - 50.0), Vec2::new(24.0, 20.0));
        let fold = ui.interact(ic.expand(8.0), egui::Id::new("fold"), egui::Sense::click());
        if fold.clicked() {
            self.collapsed = !self.collapsed;
            self.menu = false;
        }
        let gc = if fold.hovered() { Color32::WHITE } else { Color32::from_rgb(205, 205, 210) };
        let grey = Stroke::new(1.3, gc);
        ui.painter().rect_stroke(ic, CornerRadius::same(2), grey, egui::StrokeKind::Inside);
        ui.painter().line_segment([egui::pos2(ic.min.x + 8.0, ic.min.y), egui::pos2(ic.min.x + 8.0, ic.max.y)], grey);
        let (tip, back) = if self.collapsed { (15.0, 12.0) } else { (12.0, 15.0) };
        ui.painter().line_segment([egui::pos2(ic.min.x + back, ic.min.y + 6.0), egui::pos2(ic.min.x + tip, ic.center().y)], grey);
        ui.painter().line_segment([egui::pos2(ic.min.x + tip, ic.center().y), egui::pos2(ic.min.x + back, ic.max.y - 6.0)], grey);

        // ---- top bar ----
        let tabs = [(Tab::Games, "GAMES", w - 362.0), (Tab::UpdateLog, "UPDATE LOG", w - 245.0), (Tab::Settings, "SETTINGS", w - 128.0)];
        let target = tabs.iter().find(|t| t.0 == self.tab).map_or(0.0, |t| t.2);
        let ux = ui.ctx().animate_value_with_time(egui::Id::new("tab-underline"), target, 0.18);
        let uw = ui.painter().layout_no_wrap(tracked(tabs.iter().find(|t| t.0 == self.tab).map_or("", |t| t.1)), bold(12.5), Color32::WHITE).size().x;
        let uw = ui.ctx().animate_value_with_time(egui::Id::new("tab-underline-w"), uw, 0.18);
        ui.painter().rect_filled(egui::Rect::from_center_size(egui::pos2(ux, 62.0), Vec2::new(uw, 2.0)), 1.0, Color32::from_rgb(255, 92, 170));
        for (t, label, x) in tabs {
            let on = self.tab == t;
            let c = if on { Color32::WHITE } else { Color32::from_rgb(232, 222, 214) };
            let pos = egui::pos2(x, 49.0);
            let galley = ui.painter().layout_no_wrap(tracked(label), bold(12.5), c);
            let r = egui::Rect::from_center_size(pos, galley.size() + Vec2::new(16.0, 14.0));
            let resp = ui.interact(r, egui::Id::new(label), egui::Sense::click());
            ui.painter().text(pos + Vec2::new(0.8, 0.8), egui::Align2::CENTER_CENTER, tracked(label), bold(12.5), Color32::from_black_alpha(90));
            ui.painter().text(pos, egui::Align2::CENTER_CENTER, tracked(label), bold(12.5), c);
            if resp.clicked() {
                self.tab = t;
                self.menu = false;
            }
        }
        let av = egui::pos2(w - 42.0, 48.0);
        if let Some(t) = &self.pfp {
            // a round picture: a fan of triangles that maps the square image onto a circle
            let mut mesh = egui::Mesh::with_texture(t.id());
            let n = 48;
            mesh.vertices.push(egui::epaint::Vertex { pos: av, uv: egui::pos2(0.5, 0.5), color: Color32::WHITE });
            for i in 0..=n {
                let a = std::f32::consts::TAU * i as f32 / n as f32;
                let (sn, cs) = a.sin_cos();
                mesh.vertices.push(egui::epaint::Vertex {
                    pos: av + Vec2::new(cs, sn) * 15.0,
                    uv: egui::pos2(0.5 + 0.5 * cs, 0.5 + 0.5 * sn),
                    color: Color32::WHITE,
                });
            }
            for i in 1..=n as u32 {
                mesh.add_triangle(0, i, i + 1);
            }
            ui.painter().add(egui::Shape::mesh(mesh));
        } else {
            ui.painter().circle_filled(av, 15.0, Color32::from_rgb(54, 44, 42));
        }
        ui.painter().circle_stroke(av, 15.0, Stroke::new(1.5, Color32::from_rgb(225, 225, 230)));
        self.controls(ui, w);

        // ---- content ----
        match self.tab {
            Tab::Games if self.game >= 1 => {
                let x = side + 46.0;
                let (def, title_tex) = (self.extra[self.game - 1].def, self.extra[self.game - 1].title.clone());
                if let Some(t) = &title_tex {
                    let sz = t.size_vec2();
                    // same slot as the other title: left edge at x + 12, bottom at 281, up to 232 wide and 193 tall
                    let by = 281.0;
                    let lw = (232.0f32).min(193.0 * sz.x / sz.y);
                    let r = egui::Rect::from_min_size(egui::pos2(x + 12.0, by - lw * sz.y / sz.x), Vec2::new(lw, lw * sz.y / sz.x));
                    ui.painter().image(t.id(), r, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), Color32::WHITE);
                } else {
                    // no logo file: the name in bold, with a soft shadow so it reads on any art
                    let pos = egui::pos2(x + 12.0, 250.0);
                    ui.painter().text(pos + Vec2::new(1.5, 1.5), egui::Align2::LEFT_CENTER, def.name, bold(24.0), Color32::from_black_alpha(160));
                    ui.painter().text(pos, egui::Align2::LEFT_CENTER, def.name, bold(24.0), Color32::WHITE);
                }
                let br = egui::Rect::from_min_size(egui::pos2(x, 285.0), Vec2::new(205.0, 50.0));
                let can_play = def.launch.starts_with("steam://") || Path::new(def.launch).exists();
                let label = if can_play { "PLAY" } else { "UNAVAILABLE" };
                let clicked = ui.scope_builder(egui::UiBuilder::new().max_rect(br), |ui| pill_sized(ui, label, if can_play { 14.0 } else { 13.0 }, can_play, 205.0)).inner.clicked();
                if clicked && can_play {
                    let started = if def.launch.starts_with("steam://") {
                        Command::new("cmd").args(["/C", "start", "", def.launch]).creation_flags(0x0800_0000).spawn()
                    } else {
                        let mut c = Command::new(def.launch);
                        if let Some(dir) = Path::new(def.launch).parent() {
                            c.current_dir(dir);
                        }
                        c.spawn()
                    };
                    self.status = match started {
                        Ok(_) => format!("Starting {}", def.name),
                        Err(e) => format!("Could not start {}: {e}", def.name),
                    };
                }
            }
            Tab::Games => {
                let x = side + 46.0;
                if let Some(t) = &self.title_img {
                    let sz = t.size_vec2();
                    let (lw, by) = (232.0, 281.0);
                    let r = egui::Rect::from_min_size(egui::pos2(x + 12.0, by - lw * sz.y / sz.x), Vec2::new(lw, lw * sz.y / sz.x));
                    ui.painter().image(t.id(), r, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), Color32::WHITE);
                }
                self.draw_progress(ui, full, x + 205.0 + 78.0);
                let br = egui::Rect::from_min_size(egui::pos2(x, 285.0), Vec2::new(205.0, 50.0));
                let script_ok = script_root().join(&self.profiles[self.chosen].script).exists();
                let available = script_ok
                    && match settings::portable() {
                        Some(root) => root.join(r"target\release\victory.exe").exists(),
                        None => Path::new(EMULATOR).exists() || Path::new(FOX_EMULATOR).exists(),
                    };
                let label = if available { "PLAY" } else { "UNAVAILABLE" };
                let size = if available { 14.0 } else { 13.0 };
                let clicked = ui.scope_builder(egui::UiBuilder::new().max_rect(br), |ui| pill_sized(ui, label, size, available, 205.0)).inner.clicked();
                ui.ctx().request_repaint_after(std::time::Duration::from_secs(2));
                if clicked && available {
                    let p = self.profiles[self.chosen].clone();
                    self.run_script(&p.script, &p.args);
                }
                // the small button beside PLAY, with three dots, opens the profile list
                let kb = egui::Rect::from_min_size(egui::pos2(x + 213.0, 285.0), Vec2::new(46.0, 50.0));
                let kresp = ui.scope_builder(egui::UiBuilder::new().max_rect(kb), |ui| pill_sized(ui, "", 14.0, true, 46.0)).inner;
                for dy in [-7.0, 0.0, 7.0] {
                    ui.painter().circle_filled(kb.center() + Vec2::new(0.0, dy), 2.2, Color32::from_rgb(24, 24, 26));
                }
                // the profile line, with a small arrow
                // cut to stay left of the progress panel; the full name is in the list
                let full_name = &self.profiles[self.chosen].name;
                let pl = if full_name.chars().count() > 40 {
                    format!("Profile: {}…", full_name.chars().take(39).collect::<String>())
                } else {
                    format!("Profile: {full_name}")
                };
                let pg = ui.painter().layout_no_wrap(pl, FontId::proportional(11.5), Color32::from_rgb(240, 235, 230));
                let pr = egui::Rect::from_min_size(egui::pos2(x + 2.0, 346.0), Vec2::new(pg.size().x + 26.0, 22.0));
                let presp = ui.interact(pr, egui::Id::new("profile-line"), egui::Sense::click());
                let tint = if presp.hovered() { Color32::WHITE } else { Color32::from_rgb(240, 235, 230) };
                ui.painter().rect_filled(pr.expand2(Vec2::new(6.0, 1.0)), CornerRadius::same(5), Color32::from_black_alpha(185));
                ui.painter().galley(egui::pos2(x + 2.0, 357.0 - pg.size().y / 2.0), pg.clone(), tint);
                let ac = egui::pos2(pr.min.x + pg.size().x + 14.0, 357.0);
                let ast = Stroke::new(1.4, tint);
                ui.painter().line_segment([ac + Vec2::new(-4.0, -2.0), ac + Vec2::new(0.0, 2.0)], ast);
                ui.painter().line_segment([ac + Vec2::new(0.0, 2.0), ac + Vec2::new(4.0, -2.0)], ast);
                if kresp.clicked() || presp.clicked() {
                    self.menu = !self.menu;
                }
                self.opener = [kb, pr];
                // ---- help: game folder, card note, crash notice, COPY LOG ----
                let ink = Color32::from_rgb(240, 235, 230);
                let mut hy = 384.0;
                let portable = settings::portable().is_some();
                if portable && game_exe(Path::new(&self.cfg.game_dir)).is_none() {
                    hy += wrapped(ui, egui::pos2(x + 2.0, hy), "Step 1: show the launcher your game folder (the one with the game's .exe).", bold(11.5), ORANGE);
                    let fb = egui::Rect::from_min_size(egui::pos2(x, hy), Vec2::new(205.0, 50.0));
                    if ui.scope_builder(egui::UiBuilder::new().max_rect(fb), |ui| pill_sized(ui, "PICK GAME FOLDER", 12.0, true, 205.0)).inner.clicked() {
                        self.pick_game_folder();
                    }
                    hy += 62.0;
                } else if portable {
                    let root = settings::portable().map(Path::to_path_buf).unwrap_or_default();
                    let fsr = self.profiles.get(self.chosen).is_some_and(|p| p.args.contains("-FgType fsr4"));
                    if fsr && !card::has_fsr_files(&root) && root.join("Get-AMD-FSR.cmd").exists() {
                        hy += wrapped(ui, egui::pos2(x + 2.0, hy), "Step 2: AMD FSR needs AMD's files (about 90 MB, from AMD's GitHub, once).", bold(11.5), ORANGE);
                        let db = egui::Rect::from_min_size(egui::pos2(x, hy), Vec2::new(205.0, 50.0));
                        if ui.scope_builder(egui::UiBuilder::new().max_rect(db), |ui| pill_sized(ui, "GET FSR FILES", 12.0, true, 205.0)).inner.clicked() {
                            let r = Command::new("cmd.exe").args(["/c", "Get-AMD-FSR.cmd"]).current_dir(&root).creation_flags(CREATE_NEW_CONSOLE).spawn();
                            self.status = match r {
                                Ok(_) => "Getting AMD's files in the black window. When it says done, press PLAY.".into(),
                                Err(e) => format!("Could not start Get-AMD-FSR.cmd: {e}"),
                            };
                        }
                        hy += 62.0;
                    } else if !fsr && !card::has_dlss_files(&root) && root.join("Get-NVIDIA-DLSS.cmd").exists() {
                        hy += wrapped(ui, egui::pos2(x + 2.0, hy), "Step 2: DLSS and frame gen need NVIDIA's files (about 70 MB, from NVIDIA, once).", bold(11.5), ORANGE);
                        let db = egui::Rect::from_min_size(egui::pos2(x, hy), Vec2::new(205.0, 50.0));
                        if ui.scope_builder(egui::UiBuilder::new().max_rect(db), |ui| pill_sized(ui, "GET DLSS FILES", 12.0, true, 205.0)).inner.clicked() {
                            let r = Command::new("cmd.exe").args(["/c", "Get-NVIDIA-DLSS.cmd"]).current_dir(&root).creation_flags(CREATE_NEW_CONSOLE).spawn();
                            self.status = match r {
                                Ok(_) => "Getting NVIDIA's files in the black window. When it says done, press PLAY.".into(),
                                Err(e) => format!("Could not start Get-NVIDIA-DLSS.cmd: {e}"),
                            };
                        }
                        hy += 62.0;
                    }
                    match (&self.card_note, self.chosen) {
                        (Some(n), 0) => {
                            hy += wrapped(ui, egui::pos2(x + 2.0, hy), n, FontId::proportional(11.0), ink);
                        }
                        (None, _) => {
                            hy += wrapped(ui, egui::pos2(x + 2.0, hy), "No graphics card found: pick a profile by hand. It may not run.", FontId::proportional(11.0), ORANGE);
                        }
                        _ => {}
                    }
                }
                let ended = settings::RUN_ENDED.load(std::sync::atomic::Ordering::Relaxed);
                let code = settings::LAST_EXIT.load(std::sync::atomic::Ordering::Relaxed);
                if ended {
                    let msg = if code == 0 {
                        "Game closed. If it crashed or froze, press COPY LOG and send the file.".to_string()
                    } else {
                        format!("The game stopped with an error (code {code}). Press COPY LOG and send the file to the LNX team.")
                    };
                    hy += wrapped(ui, egui::pos2(x + 2.0, hy), msg, bold(11.5), if code == 0 { ink } else { ORANGE });
                }
                let lb = egui::Rect::from_min_size(egui::pos2(x, hy), Vec2::new(150.0, 50.0));
                if ui.scope_builder(egui::UiBuilder::new().max_rect(lb), |ui| pill_sized(ui, "COPY LOG", 12.0, true, 150.0)).inner.clicked() {
                    let ctx = ui.ctx().clone();
                    self.copy_report(&ctx);
                }
                wrapped(ui, egui::pos2(x + 2.0, hy + 58.0), "Problem? This saves a report (no personal info) to send for help.", FontId::proportional(11.0), ink);
                self.profile_menu(ui, egui::pos2(x, 372.0));
            }
            Tab::UpdateLog => update_log(ui, egui::Rect::from_min_max(egui::pos2(side + 46.0, 100.0), egui::pos2(w - 40.0, h - 44.0))),
            Tab::Settings => self.settings_content(ui, full, side),
        }
        if !self.status.is_empty() {
            ui.painter().text(
                egui::pos2(side + 46.0, h - 22.0),
                egui::Align2::LEFT_CENTER,
                &self.status,
                FontId::proportional(11.5),
                Color32::from_rgb(240, 235, 230),
            );
        }
    }
}

/// The update log, built into the launcher from changelog.txt ("## date | tag | title", then "- " lines).
const CHANGELOG: &str = include_str!("../changelog.txt");

struct Entry<'a> {
    date: &'a str,
    tag: &'a str,
    title: &'a str,
    items: Vec<&'a str>,
}

fn changelog() -> Vec<Entry<'static>> {
    let mut out: Vec<Entry> = Vec::new();
    for line in CHANGELOG.lines() {
        if let Some(head) = line.strip_prefix("## ") {
            let f: Vec<&str> = head.split('|').map(str::trim).collect();
            out.push(Entry { date: f.first().copied().unwrap_or(""), tag: f.get(1).copied().unwrap_or(""), title: f.get(2).copied().unwrap_or(""), items: Vec::new() });
        } else if let (Some(item), Some(e)) = (line.strip_prefix("- "), out.last_mut()) {
            e.items.push(item);
        }
    }
    out
}

/// Cards on a timeline: a sunset-coloured dot and line on the left, the newest marked LATEST.
fn update_log(ui: &mut egui::Ui, area: egui::Rect) {
    let p = ui.painter();
    p.text(area.min, egui::Align2::LEFT_TOP, "Update log", bold(22.0), Color32::WHITE);
    p.text(area.min + Vec2::new(0.0, 32.0), egui::Align2::LEFT_TOP, "What changed in each build of the port", FontId::proportional(12.0), Color32::from_rgb(170, 170, 178));
    gradient_bar(p, egui::Rect::from_min_size(area.min + Vec2::new(0.0, 54.0), Vec2::new(120.0, 3.0)), 1.0);
    let list = egui::Rect::from_min_max(area.min + Vec2::new(0.0, 70.0), area.max);
    let entries = changelog();
    let n = entries.len().max(2) as f32;
    ui.scope_builder(egui::UiBuilder::new().max_rect(list), |ui| {
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 12.0;
            for (i, e) in entries.iter().enumerate() {
                let accent = sunset(1.0 - i as f32 / (n - 1.0));
                let inner = egui::Frame::new()
                    .fill(Color32::from_rgb(22, 22, 27))
                    .stroke(Stroke::new(1.0, if i == 0 { accent.gamma_multiply(0.7) } else { Color32::from_rgb(48, 48, 56) }))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(egui::Margin { left: 34, right: 18, top: 14, bottom: 14 })
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(e.date).font(FontId::proportional(11.5)).color(Color32::from_rgb(150, 150, 160)));
                            ui.add_space(6.0);
                            egui::Frame::new().fill(accent.gamma_multiply(0.22)).corner_radius(CornerRadius::same(9)).inner_margin(egui::Margin::symmetric(8, 2)).show(ui, |ui| {
                                ui.label(RichText::new(e.tag.to_uppercase()).font(bold(10.0)).color(accent));
                            });
                            if i == 0 {
                                egui::Frame::new().fill(ORANGE).corner_radius(CornerRadius::same(9)).inner_margin(egui::Margin::symmetric(8, 2)).show(ui, |ui| {
                                    ui.label(RichText::new("LATEST").font(bold(10.0)).color(Color32::BLACK));
                                });
                            }
                        });
                        ui.add_space(4.0);
                        ui.label(RichText::new(e.title).font(bold(16.0)).color(Color32::WHITE));
                        ui.add_space(6.0);
                        for item in &e.items {
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                ui.label(RichText::new("▸").font(FontId::proportional(12.0)).color(accent));
                                ui.label(RichText::new(*item).font(FontId::proportional(12.5)).color(Color32::from_rgb(214, 214, 222)));
                            });
                        }
                    });
                // the timeline: a line through the cards and a glowing dot at each title
                let r = inner.response.rect;
                let dot = egui::pos2(r.left() + 17.0, r.top() + 22.0);
                let p = ui.painter();
                p.line_segment([egui::pos2(dot.x, r.top() + 8.0), egui::pos2(dot.x, r.bottom() - 8.0)], Stroke::new(2.0, accent.gamma_multiply(0.35)));
                p.circle_filled(dot, 9.0, accent.gamma_multiply(0.25));
                p.circle_filled(dot, 5.0, accent);
            }
        });
    });
}

/// The window's (and taskbar's) icon: the game's own logo from its folder (xbs_logo_480.png, the same name in
/// every copy), else the launcher's.
fn window_icon() -> Option<egui::IconData> {
    let game = PathBuf::from(Config::load().game_dir);
    let p = [game.join("xbs_logo_480.png"), game.join("xbs_logo_150.png"), PathBuf::from(r"E:\XCL\launcher\assets\icon.png")]
        .into_iter()
        .find(|p| p.exists())?;
    let i = image::open(p).ok()?.to_rgba8();
    let i = image::imageops::resize(&i, 256, 256, image::imageops::FilterType::Lanczos3);
    Some(egui::IconData { rgba: i.into_raw(), width: 256, height: 256 })
}

fn main() -> eframe::Result {
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([1024.0, 590.0])
        .with_min_inner_size([760.0, 440.0])
        .with_decorations(false)
        .with_title("LNX-XSP");
    if let Some(icon) = window_icon() {
        viewport = viewport.with_icon(icon);
    }
    // `--make-reference`: hash this PC's game folder into reference.txt (built into the next launcher)
    if std::env::args().any(|a| a == "--make-reference") {
        settings::make_reference(Path::new(&Config::load().game_dir));
        return Ok(());
    }
    let options = eframe::NativeOptions { viewport, ..Default::default() };
    eframe::run_native("LNX-XSP", options, Box::new(|cc| Ok(Box::new(App::new(cc)))))
}
