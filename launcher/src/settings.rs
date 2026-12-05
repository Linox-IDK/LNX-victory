// Settings pages, laid out like the original launcher's: launcher pages on the left, the game's page
// (location, integrity, move, launch arguments, runtime) on the right.
use super::*;
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const HOME: &str = r"E:\XCL\launcher";
/// No default: the game folder is picked with BROWSE (kept in launcher.cfg).
const DEFAULT_GAME: &str = "";

/// Launch arguments players ask about, with what each does (the HELP window of Launch arguments).
const LAUNCH_HELP: &[(&str, &str)] = &[
    ("VICTORY_MNK=1", "Mouse and keyboard controls (without it: a controller)."),
    ("VICTORY_FULLSCREEN=1", "Fullscreen without a border. VICTORY_FULLSCREEN=0: a window."),
    ("VICTORY_TEXTURE_ROOM_PERCENT=90", "More textures kept on the card: sharper on 10 GB+ cards. On 8 GB or less it can crash."),
    ("VICTORY_TEXTURE_ROOM_PERCENT=75", "Fewer textures on the card: for 6 GB cards or crashes from video memory."),
    ("VICTORY_VRAM_BUDGET_MB=6000", "Use at most this much of the card's memory (in MB): for crashes or other programs on the card."),
    ("VICTORY_SMALL_CARD_HEADROOM_MB=512", "6 GB cards: plan 512 MB under the card's budget (fewer textures, fewer spills)."),
    ("VICTORY_SAMPLED_EVICT=1", "Unload textures no shader read lately: ~1 GB of video memory back, but textures may flicker."),
    ("VICTORY_NO_NEUTRAL=0", "Waiting textures show gray instead of a tiny copy of themselves (only if the game stutters)."),
    ("VICTORY_TEX_PARK=0", "Textures without room on the card wait instead of going to the PC's memory."),
];

/// Seconds the game has been run through the launcher.
pub static PLAYTIME: AtomicU64 = AtomicU64::new(0);

/// Portable mode: the launcher sits in (or one folder below) an unzipped release, a folder with
/// `target\release\victory.exe` and `scripts\play-nvidia.ps1`. Everything then lives there and in
/// %LOCALAPPDATA%\LNX-XSP, and nothing of the LNX PC's own layout (E:\XCL) is used.
pub fn portable() -> Option<&'static Path> {
    static ROOT: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    ROOT.get_or_init(|| {
        let exe = std::env::current_exe().ok()?;
        let dir = exe.parent()?;
        // Its own folder or up to 4 above it: a source build runs it from launcher\target\release.
        let found = dir.ancestors().take(5).find(|d| {
            d.join(r"target\release\victory.exe").exists() && d.join(r"scripts\play-nvidia.ps1").exists()
        });
        found.map(Path::to_path_buf)
    })
    .as_deref()
}

fn home(file: &str) -> PathBuf {
    match portable() {
        Some(_) => {
            let dir = PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_default()).join("LNX-XSP");
            let _ = std::fs::create_dir_all(&dir);
            dir.join(file)
        }
        None => Path::new(HOME).join(file),
    }
}

#[derive(Clone, Default)]
pub struct Config {
    pub game_dir: String,
    pub launch_args: String,
    /// NAME=VALUE pairs for this PC only (paths: saves, shader cache), set in the scripts' environment; kept in
    /// launcher.cfg as `env = ...` and not shown in SETTINGS
    pub env: String,
    pub name: String,
    pub auto_update: bool,
}

impl Config {
    pub fn load() -> Config {
        let mut c = Config { game_dir: DEFAULT_GAME.into(), launch_args: String::new(), env: String::new(), name: "Player".into(), auto_update: portable().is_none() };
        if let Ok(t) = std::fs::read_to_string(home("launcher.cfg")) {
            for line in t.lines() {
                if let Some((k, v)) = line.split_once('=') {
                    match k.trim() {
                        "game_dir" => c.game_dir = v.trim().into(),
                        "launch_args" => c.launch_args = v.trim().into(),
                        "env" => c.env = v.trim().into(),
                        "name" => c.name = v.trim().into(),
                        "auto_update" => c.auto_update = v.trim() != "0",
                        _ => {}
                    }
                }
            }
        }
        if let Ok(t) = std::fs::read_to_string(home("playtime.txt")) {
            PLAYTIME.store(t.trim().parse().unwrap_or(0), Ordering::Relaxed);
        }
        c
    }

    pub fn save(&self) {
        let t = format!(
            "game_dir = {}\nlaunch_args = {}\nenv = {}\nname = {}\nauto_update = {}\n",
            self.game_dir, self.launch_args, self.env, self.name, u8::from(self.auto_update)
        );
        let _ = std::fs::write(home("launcher.cfg"), t);
    }
}

/// Counts the time a launched script runs, and keeps the total.
/// How the last run started from the launcher ended: its exit code, and whether one has ended since PLAY.
pub static LAST_EXIT: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
pub static RUN_ENDED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub static RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn track(mut child: std::process::Child) {
    RUN_ENDED.store(false, Ordering::Relaxed);
    RUNNING.store(true, Ordering::Relaxed);
    std::thread::spawn(move || {
        let t0 = std::time::Instant::now();
        let code = child.wait().ok().and_then(|s| s.code()).unwrap_or(-1);
        LAST_EXIT.store(i64::from(code), Ordering::Relaxed);
        RUNNING.store(false, Ordering::Relaxed);
        RUN_ENDED.store(true, Ordering::Relaxed);
        let total = PLAYTIME.fetch_add(t0.elapsed().as_secs(), Ordering::Relaxed) + t0.elapsed().as_secs();
        let _ = std::fs::write(home("playtime.txt"), total.to_string());
    });
}

#[derive(Default)]
pub struct Job {
    pub running: bool,
    pub done: u64,
    pub total: u64,
    pub message: String,
    pub new_dir: Option<String>,
}

pub type SharedJob = Arc<Mutex<Job>>;

fn say(job: &SharedJob, ctx: &egui::Context, msg: impl Into<String>) {
    job.lock().unwrap().message = msg.into();
    ctx.request_repaint();
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        match e.file_type() {
            Ok(t) if t.is_dir() => walk(&p, out),
            Ok(_) => out.push(p),
            Err(_) => {}
        }
    }
}

/// A quick signature: the first and last 64 KB of the file.
fn signature(path: &Path, size: u64) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let Ok(mut f) = std::fs::File::open(path) else { return 0 };
    let mut buf = vec![0u8; 65536];
    let mut eat = |f: &mut std::fs::File, h: &mut u64| {
        if let Ok(n) = f.read(&mut buf) {
            for b in &buf[..n] {
                *h ^= u64::from(*b);
                *h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
    };
    eat(&mut f, &mut h);
    if size > 131_072 && f.seek(SeekFrom::Start(size - 65536)).is_ok() {
        eat(&mut f, &mut h);
    }
    h
}

/// The game files as they are on the LNX reference PC: `path<TAB>size<TAB>sha256`, one per line.
/// Made with `launcher --make-reference`; a folder that differs in any way (other version, a fake,
/// a changed or extra file) does not pass VERIFY.
#[cfg(not(feature = "public"))]
const REFERENCE: &str = include_str!("../reference.txt");
/// Public builds carry no reference (it stays on the LNX PC): VERIFY says it is not available.
#[cfg(feature = "public")]
const REFERENCE: &str = "";
const WHOLE_BELOW: u64 = 256 << 20;

/// SHA-256 of the whole file under 256 MB; above that, of its size and 16 slices of 1 MB spread
/// evenly through it (the big packs are 8-72 GB: reading them whole would take many minutes).
fn strong_hash(path: &Path, size: u64) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    let Ok(mut f) = std::fs::File::open(path) else { return String::new() };
    let mut buf = vec![0u8; 1 << 20];
    if size < WHOLE_BELOW {
        loop {
            match f.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => h.update(&buf[..n]),
            }
        }
    } else {
        h.update(size.to_le_bytes());
        for i in 0..16u64 {
            let at = (size - buf.len() as u64) * i / 15;
            if f.seek(SeekFrom::Start(at)).is_ok() && f.read_exact(&mut buf).is_ok() {
                h.update(&buf);
            }
        }
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn files_of(dir: &Path) -> Vec<(String, PathBuf, u64)> {
    let mut files = Vec::new();
    walk(dir, &mut files);
    let mut out: Vec<_> = files
        .into_iter()
        .filter_map(|p| {
            let size = std::fs::metadata(&p).ok()?.len();
            Some((p.strip_prefix(dir).unwrap_or(&p).to_string_lossy().replace('\\', "/"), p, size))
        })
        .collect();
    out.sort();
    out
}

pub fn make_reference(dir: &Path) {
    let mut t = String::new();
    for (rel, p, size) in files_of(dir) {
        t.push_str(&format!("{rel}\t{size}\t{}\n", strong_hash(&p, size)));
    }
    let _ = std::fs::write(home("reference.txt"), t);
}

type Entry = (String, u64, u64, u64);

fn scan(dir: &Path, job: &SharedJob, ctx: &egui::Context) -> Vec<Entry> {
    say(job, ctx, "Counting files…");
    let mut files = Vec::new();
    walk(dir, &mut files);
    {
        let mut j = job.lock().unwrap();
        j.total = files.len() as u64;
        j.done = 0;
    }
    let mut out = Vec::with_capacity(files.len());
    for (i, p) in files.iter().enumerate() {
        let Ok(md) = std::fs::metadata(p) else { continue };
        let mtime = md.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
        let rel = p.strip_prefix(dir).unwrap_or(p).to_string_lossy().replace('\\', "/");
        out.push((rel, md.len(), mtime, signature(p, md.len())));
        if i % 64 == 0 {
            job.lock().unwrap().done = i as u64;
            ctx.request_repaint();
        }
    }
    out
}

fn write_snapshot(dir: &Path, entries: &[Entry]) {
    let mut t = format!("dir\t{}\n", dir.display());
    for (p, s, m, h) in entries {
        t.push_str(&format!("{p}\t{s}\t{m}\t{h:x}\n"));
    }
    let _ = std::fs::write(home("snapshot.txt"), t);
}

/// Compares the game folder with the LNX reference: every file must be there with the same size and
/// hash, and nothing may be added.
pub fn verify_job(dir: PathBuf, job: SharedJob, ctx: egui::Context) {
    std::thread::spawn(move || {
        job.lock().unwrap().running = true;
        if REFERENCE.is_empty() {
            say(&job, &ctx, "Not available in this build. The game's .exe is found in the folder you pick.");
            job.lock().unwrap().running = false;
            return;
        }
        if !dir.is_dir() {
            say(&job, &ctx, "The game folder was not found. Set it with BROWSE.");
            job.lock().unwrap().running = false;
            return;
        }
        let mut want: HashMap<&str, (u64, &str)> = HashMap::new();
        for line in REFERENCE.lines() {
            let f: Vec<&str> = line.split('\t').collect();
            if f.len() == 3 {
                want.insert(f[0], (f[1].parse().unwrap_or(0), f[2]));
            }
        }
        say(&job, &ctx, "Checking every file against the LNX reference…");
        let now = files_of(&dir);
        {
            let mut j = job.lock().unwrap();
            j.total = now.len() as u64;
            j.done = 0;
        }
        let mut log = String::new();
        let (mut bad, mut extra) = (0, 0);
        for (i, (rel, p, size)) in now.iter().enumerate() {
            match want.remove(rel.as_str()) {
                None => {
                    extra += 1;
                    log.push_str(&format!("NOT IN REFERENCE {rel}\n"));
                }
                Some((ws, wh)) => {
                    if ws != *size || strong_hash(p, *size) != wh {
                        bad += 1;
                        log.push_str(&format!("DIFFERENT        {rel} (size {size}, reference {ws})\n"));
                    }
                }
            }
            job.lock().unwrap().done = i as u64 + 1;
            ctx.request_repaint();
        }
        for rel in want.keys() {
            log.push_str(&format!("MISSING          {rel}\n"));
        }
        let missing = want.len();
        let msg = if bad + extra + missing == 0 {
            format!("All {} files match the LNX reference. This copy is supported.", now.len())
        } else {
            let _ = std::fs::write(home("integrity.log"), &log);
            format!("Not supported: {bad} different, {missing} missing, {extra} not in the reference. Details in integrity.log.")
        };
        say(&job, &ctx, msg);
        job.lock().unwrap().running = false;
        ctx.request_repaint();
    });
}

fn copy_tree(src: &Path, dst: &Path, job: &SharedJob, ctx: &egui::Context) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for e in std::fs::read_dir(src)? {
        let e = e?;
        let t = dst.join(e.file_name());
        if e.file_type()?.is_dir() {
            copy_tree(&e.path(), &t, job, ctx)?;
        } else {
            let n = std::fs::copy(e.path(), &t)?;
            job.lock().unwrap().done += n;
            ctx.request_repaint();
        }
    }
    Ok(())
}

/// Rewrites the old game path in the launch scripts (originals kept in script_backups).
fn patch_scripts(old: &str, new: &str) -> usize {
    let backups = home("script_backups");
    let _ = std::fs::create_dir_all(&backups);
    let mut n = 0;
    if portable().is_some() {
        return 0;
    }
    let Ok(rd) = std::fs::read_dir(XCL) else { return 0 };
    for e in rd.flatten() {
        let p = e.path();
        let ext = p.extension().and_then(|x| x.to_str()).unwrap_or("").to_ascii_lowercase();
        if ext != "ps1" && ext != "bat" {
            continue;
        }
        let Ok(bytes) = std::fs::read(&p) else { continue };
        let Ok(text) = String::from_utf8(bytes.clone()) else { continue };
        if !text.contains(old) {
            continue;
        }
        let _ = std::fs::write(backups.join(p.file_name().unwrap()), &bytes);
        if std::fs::write(&p, text.replace(old, new)).is_ok() {
            n += 1;
        }
    }
    n
}

/// Moves the game folder: a rename on the same drive, else a copy that is checked before the original goes.
pub fn move_job(src: PathBuf, dest_parent: PathBuf, job: SharedJob, ctx: egui::Context) {
    std::thread::spawn(move || {
        job.lock().unwrap().running = true;
        let Some(name) = src.file_name() else {
            say(&job, &ctx, "Nothing to move.");
            job.lock().unwrap().running = false;
            return;
        };
        let target = dest_parent.join(name);
        if target.exists() {
            say(&job, &ctx, "That folder already exists at the destination.");
            job.lock().unwrap().running = false;
            return;
        }
        say(&job, &ctx, "Moving…");
        let mut ok = std::fs::rename(&src, &target).is_ok();
        if !ok {
            let mut files = Vec::new();
            walk(&src, &mut files);
            let total: u64 = files.iter().filter_map(|f| std::fs::metadata(f).ok()).map(|m| m.len()).sum();
            {
                let mut j = job.lock().unwrap();
                j.total = total;
                j.done = 0;
            }
            say(&job, &ctx, "Copying to the new drive…");
            match copy_tree(&src, &target, &job, &ctx) {
                Ok(()) if job.lock().unwrap().done == total => {
                    ok = std::fs::remove_dir_all(&src).is_ok();
                    if !ok {
                        say(&job, &ctx, "Copied, but the old folder could not be removed. Delete it by hand.");
                        ok = true;
                    }
                }
                Ok(()) => say(&job, &ctx, "The copy came out a different size; the original was kept."),
                Err(e) => say(&job, &ctx, format!("Copy failed: {e}. The original was kept.")),
            }
        }
        if ok {
            let n = patch_scripts(&src.to_string_lossy(), &target.to_string_lossy());
            let mut j = job.lock().unwrap();
            j.new_dir = Some(target.to_string_lossy().into_owned());
            j.message = format!("Moved. {n} launch scripts now point at the new place (originals in script_backups).");
        }
        job.lock().unwrap().running = false;
        ctx.request_repaint();
    });
}

/// An outlined capsule button, right edge at `right`. Returns its left edge and whether it was clicked.
fn ghost(ui: &mut egui::Ui, right: f32, cy: f32, text: &str, enabled: bool) -> (f32, bool) {
    let col = if enabled { Color32::WHITE } else { Color32::from_rgb(105, 105, 110) };
    let g = ui.painter().layout_no_wrap(tracked(text), bold(9.5), col);
    let w = g.size().x + 40.0;
    let rect = egui::Rect::from_min_max(egui::pos2(right - w, cy - 15.0), egui::pos2(right, cy + 15.0));
    let resp = ui.interact(rect, egui::Id::new((text, cy as i32)), egui::Sense::click());
    let hot = resp.hovered() && enabled;
    let p = ui.painter();
    if hot {
        p.rect_filled(rect, CornerRadius::same(15), Color32::from_white_alpha(28));
    }
    p.rect_stroke(rect, CornerRadius::same(15), Stroke::new(1.4, col), egui::StrokeKind::Inside);
    p.text(rect.center(), egui::Align2::CENTER_CENTER, tracked(text), bold(9.5), col);
    (rect.min.x, resp.clicked() && enabled)
}

/// A checkbox like the original's: an orange square with a tick. Returns true when clicked.
fn tick(ui: &mut egui::Ui, right: f32, cy: f32, on: bool, enabled: bool) -> bool {
    let rect = egui::Rect::from_center_size(egui::pos2(right - 8.0, cy), Vec2::splat(16.0));
    let resp = ui.interact(rect.expand(6.0), egui::Id::new(("tick", cy as i32)), egui::Sense::click());
    let p = ui.painter();
    if on {
        p.rect_filled(rect, CornerRadius::same(2), ORANGE);
        let k = Stroke::new(2.0, Color32::BLACK);
        let c = rect.center();
        p.line_segment([c + Vec2::new(-4.0, 0.0), c + Vec2::new(-1.0, 3.5)], k);
        p.line_segment([c + Vec2::new(-1.0, 3.5), c + Vec2::new(4.5, -3.5)], k);
    } else {
        p.rect_stroke(rect, CornerRadius::same(2), Stroke::new(1.4, Color32::from_rgb(190, 190, 195)), egui::StrokeKind::Inside);
    }
    resp.clicked() && enabled
}

/// The port folder auto update keeps current (a clone of LNX-victory).
pub const PORT_DIR: &str = r"E:\XCL\wt-one";

/// Auto update: fetches LNX-victory main; when it is ahead, pulls it (fast-forward only, never over
/// local changes) and rebuilds the port. Skips the build while the game runs (its exe is in use).
pub fn update_job(out: Arc<Mutex<String>>, ctx: egui::Context) {
    std::thread::spawn(move || {
        let set = |m: String| {
            *out.lock().unwrap() = m;
            ctx.request_repaint();
        };
        let run = |prog: &str, args: &[&str]| Command::new(prog).args(args).current_dir(PORT_DIR).creation_flags(0x0800_0000).output();
        let text = |o: &std::process::Output| String::from_utf8_lossy(&o.stdout).trim().to_string();
        if portable().is_some() {
            return set("Looks for a newer version at every start; UPDATE below installs it".into());
        }
        set("Checking LNX-victory for updates…".into());
        let branch = run("git", &["branch", "--show-current"]).map(|o| text(&o)).unwrap_or_default();
        if branch.is_empty() {
            return set("The port folder is not on a branch: no update".into());
        }
        if !matches!(run("git", &["fetch", "--quiet", "lnx", &branch]), Ok(o) if o.status.success()) {
            return set("Could not reach LNX-victory on GitHub (offline?)".into());
        }
        let n: u32 = run("git", &["rev-list", "--count", "HEAD..FETCH_HEAD"]).map(|o| text(&o).parse().unwrap_or(0)).unwrap_or(0);
        if n == 0 {
            return set(format!("Up to date with LNX-victory {branch}"));
        }
        let dirty = run("git", &["status", "--porcelain", "--untracked-files=no"]).map(|o| !text(&o).is_empty()).unwrap_or(true);
        if dirty {
            return set(format!("{n} new commits on LNX-victory {branch}. Not pulled: the port folder has local changes"));
        }
        set(format!("Pulling {n} new commits from LNX-victory…"));
        if !matches!(run("git", &["merge", "--ff-only", "FETCH_HEAD"]), Ok(o) if o.status.success()) {
            return set("Pull failed (history moved?). Nothing was changed".into());
        }
        let running = Command::new("tasklist")
            .args(["/FI", "IMAGENAME eq victory.exe", "/NH"])
            .creation_flags(0x0800_0000)
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).contains("victory.exe"))
            .unwrap_or(false);
        if running {
            return set(format!("Pulled {n} commits. The rebuild waits: the game is running. Restart the launcher after playing"));
        }
        set(format!("Pulled {n} commits. Rebuilding the port (a few minutes)…"));
        match run("cargo", &["build", "--release"]) {
            Ok(o) if o.status.success() => set(format!("Updated: {n} new commits pulled and the port rebuilt")),
            _ => set("Pulled, but the rebuild failed. Run cargo build --release in the port folder to see why".into()),
        }
    });
}

const PAGES: [&str; 4] = ["General", "Account information", "Updates", "Legal"];

fn short(path: &str, n: usize) -> String {
    if path.chars().count() <= n {
        path.to_string()
    } else {
        let tail: String = path.chars().rev().take(n - 1).collect::<Vec<_>>().into_iter().rev().collect();
        format!("…{tail}")
    }
}

impl App {
    pub fn settings_sidebar(&mut self, ui: &mut egui::Ui) {
        let grey = Color32::from_rgb(160, 160, 166);
        ui.painter().text(egui::pos2(31.0, 100.0), egui::Align2::LEFT_CENTER, "Launcher settings", bold(11.5), Color32::WHITE);
        for (i, name) in PAGES.iter().enumerate() {
            let y = 130.0 + 24.0 * i as f32;
            let r = egui::Rect::from_min_size(egui::pos2(0.0, y - 11.0), Vec2::new(222.0, 22.0));
            let resp = ui.interact(r, egui::Id::new(("page", i)), egui::Sense::click());
            if resp.clicked() {
                self.page = i;
            }
            let c = if self.page == i { Color32::WHITE } else if resp.hovered() { Color32::from_rgb(220, 220, 224) } else { grey };
            ui.painter().text(egui::pos2(31.0, y), egui::Align2::LEFT_CENTER, *name, FontId::proportional(10.5), c);
        }
        ui.painter().text(egui::pos2(31.0, 250.0), egui::Align2::LEFT_CENTER, "My installed games", bold(11.5), Color32::WHITE);
        let entries: Vec<(&Option<TextureHandle>, &str)> = std::iter::once((&self.game_icon, TITLE.as_str())).chain(self.extra.iter().map(|e| (&e.icon, e.def.name))).collect();
        let mut pick = None;
        for (i, (icon, name)) in entries.into_iter().enumerate() {
            let top = 270.0 + 32.0 * i as f32;
            let r = egui::Rect::from_min_size(egui::pos2(0.0, top), Vec2::new(222.0, 26.0));
            if ui.interact(r, egui::Id::new(("page-game", i)), egui::Sense::click()).clicked() {
                pick = Some(i);
            }
            let on = self.page == 4 && self.game == i;
            if on {
                ui.painter().rect_filled(egui::Rect::from_min_size(egui::pos2(0.0, top), Vec2::new(3.0, 26.0)), 0.0, ORANGE);
            }
            if let Some(t) = icon {
                let s = t.size_vec2();
                let r = egui::Rect::from_center_size(egui::pos2(42.0, top + 13.0), Vec2::new(26.0, 26.0 * s.y / s.x));
                ui.painter().image(t.id(), r, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), Color32::WHITE);
            }
            let col = if on { Color32::WHITE } else { grey };
            ui.painter().text(egui::pos2(70.0, top + 13.0), egui::Align2::LEFT_CENTER, name, FontId::proportional(10.5), col);
        }
        if let Some(i) = pick {
            self.game = i;
            self.page = 4;
        }
    }

    /// One row: title and description on the left; the caller draws the control on the right.
    fn row(&self, ui: &egui::Ui, x0: f32, x1: f32, y: f32, title: &str, desc: &str) {
        let p = ui.painter();
        p.text(egui::pos2(x0, y + 14.0), egui::Align2::LEFT_CENTER, title, FontId::proportional(12.5), Color32::WHITE);
        p.text(egui::pos2(x0, y + 30.0), egui::Align2::LEFT_CENTER, desc, FontId::proportional(10.0), Color32::from_rgb(150, 150, 158));
        p.line_segment([egui::pos2(x0, y + 43.0), egui::pos2(x1, y + 43.0)], Stroke::new(1.0, Color32::from_rgb(52, 52, 56)));
    }

    pub fn settings_content(&mut self, ui: &mut egui::Ui, full: egui::Rect, side: f32) {
        let (x0, x1) = (full.min.x + side + 56.0, full.max.x - 56.0);
        let ctx = ui.ctx().clone();
        let running = self.job.lock().unwrap().running;
        // a finished move gives the new folder
        let moved = self.job.lock().unwrap().new_dir.take();
        if let Some(d) = moved {
            self.cfg.game_dir = d;
            self.cfg.save();
        }
        let top = 84.0;
        match self.page {
            4 if self.game >= 1 => {
                // the other games are not run by the emulator: the launcher shows where they are, opens the
                // folder and, for a Steam install, asks Steam to verify the files
                let def = self.extra[self.game - 1].def;
                let dir = def.dir;
                let found = Path::new(dir).exists();
                self.row(ui, x0, x1, top, "Game location", &short(dir, 70));
                ghost(ui, x1, top + 22.0, "BROWSE", false);
                let y = top + 44.0;
                self.row(ui, x0, x1, y, "View installation folder", if found { "Open the directory where this title is installed" } else { "Folder not found" });
                if ghost(ui, x1, y + 22.0, "OPEN", found).1 {
                    let _ = Command::new("explorer.exe").arg(dir).spawn();
                }
                let y = top + 88.0;
                match def.validate {
                    Some(url) => {
                        self.row(ui, x0, x1, y, "Verify game file integrity", "Steam checks the files and re-downloads anything missing");
                        if ghost(ui, x1, y + 22.0, "VERIFY INTEGRITY", true).1 {
                            let _ = Command::new("cmd").args(["/C", "start", "", url]).creation_flags(0x0800_0000).spawn();
                        }
                    }
                    None => {
                        self.row(ui, x0, x1, y, "Verify game file integrity", "Not available for this title");
                        ghost(ui, x1, y + 22.0, "VERIFY INTEGRITY", false);
                    }
                }
                let y = top + 132.0;
                self.row(ui, x0, x1, y, "Move game files", "Move the folder yourself, then update its path in the launcher");
                ghost(ui, x1, y + 22.0, "MOVE INSTALLATION", false);
                let y = top + 176.0;
                self.row(ui, x0, x1, y, "Uninstall game", "Not available: the launcher never deletes your game");
                ghost(ui, x1, y + 22.0, "UNINSTALL", false);
            }
            4 => {
                let dir = self.cfg.game_dir.clone();
                // auto update + cloud saves (the cloud box is only for show)
                let upd = self.update.lock().unwrap().clone();
                let desc = if upd.is_empty() { "Pull the latest LNX-victory and rebuild the port at every start".to_string() } else { upd };
                self.row(ui, x0, x1, top, "Enable automatic updates", &desc);
                if tick(ui, x1, top + 22.0, self.cfg.auto_update, true) {
                    self.cfg.auto_update = !self.cfg.auto_update;
                    self.cfg.save();
                    if self.cfg.auto_update {
                        update_job(self.update.clone(), ctx.clone());
                    }
                }
                // UPDATE: the newest LNX-victory (release zip, or source pulled and built), then a restart
                let st = self.port_update.lock().unwrap().clone();
                let line = if st.line.is_empty() { format!("This is {}. CHECK looks for a newer one", crate::update::RELEASE) } else { st.line.clone() };
                self.row(ui, x0, x1, top + 44.0, "Update the port", &line);
                let root = portable().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from(PORT_DIR));
                let label = if st.newer.is_some() { "UPDATE" } else { "CHECK" };
                if ghost(ui, x1, top + 66.0, label, !st.busy && !running).1 {
                    if st.newer.is_some() {
                        crate::update::start(root, self.port_update.clone(), ctx.clone());
                    } else {
                        crate::update::check(root, self.port_update.clone(), ctx.clone());
                    }
                }
                // 0 location
                self.row(ui, x0, x1, top + 88.0, "Game location", &short(&dir, 70));
                let (_, c) = ghost(ui, x1, top + 110.0, "BROWSE", !running);
                if c {
                    if let Some(d) = rfd::FileDialog::new().set_directory(&dir).pick_folder() {
                        self.cfg.game_dir = d.to_string_lossy().into_owned();
                        self.cfg.save();
                        self.job.lock().unwrap().message = "Game folder set. Press VERIFY INTEGRITY to check it against the LNX reference.".into();
                    }
                }
                // 1 view folder
                let y = top + 132.0;
                self.row(ui, x0, x1, y, "View installation folder", "Open the directory where this title is installed");
                if ghost(ui, x1, y + 22.0, "OPEN", true).1 {
                    let _ = Command::new("explorer.exe").arg(&dir).spawn();
                }
                // 2 verify
                let y = top + 176.0;
                self.row(ui, x0, x1, y, "Verify game file integrity", "Check every file against the LNX reference copy (exact same version, nothing changed)");
                let (_, c) = ghost(ui, x1, y + 22.0, "VERIFY INTEGRITY", !running);
                if c {
                    verify_job(PathBuf::from(&dir), self.job.clone(), ctx.clone());
                }
                // 3 move
                let y = top + 220.0;
                if let Some(dest) = self.confirm_move.clone() {
                    self.row(ui, x0, x1, y, "Move game files", &format!("Move to {} ? Launch scripts are updated; originals are kept.", short(&dest.to_string_lossy(), 46)));
                    let (left, yes) = ghost(ui, x1, y + 22.0, "CONFIRM", !running);
                    let (_, no) = ghost(ui, left - 10.0, y + 22.0, "CANCEL", true);
                    if yes {
                        self.confirm_move = None;
                        move_job(PathBuf::from(&dir), dest, self.job.clone(), ctx.clone());
                    } else if no {
                        self.confirm_move = None;
                    }
                } else {
                    self.row(ui, x0, x1, y, "Move game files", "Relocate this game's files to a new location on your PC");
                    if ghost(ui, x1, y + 22.0, "MOVE INSTALLATION", !running).1 {
                        let start = Path::new(&dir).parent().map(Path::to_path_buf).unwrap_or_default();
                        if let Some(d) = rfd::FileDialog::new().set_directory(start).pick_folder() {
                            self.confirm_move = Some(d);
                        }
                    }
                }
                // 4 uninstall
                let y = top + 264.0;
                self.row(ui, x0, x1, y, "Uninstall game", "Not available: the launcher never deletes your game");
                ghost(ui, x1, y + 22.0, "UNINSTALL", false);
                // 5 launch arguments
                let y = top + 308.0;
                self.row(ui, x0, x1, y, "Launch arguments", "NAME=VALUE switches, spaces between, added to the profile's. Yours win. Press HELP");
                let r = egui::Rect::from_min_max(egui::pos2(x1 - 330.0, y + 6.0), egui::pos2(x1 - 70.0, y + 38.0));
                let mut changed = ui
                    .scope_builder(egui::UiBuilder::new().max_rect(r), |ui| {
                        ui.add_sized(r.size(), egui::TextEdit::singleline(&mut self.cfg.launch_args).hint_text("e.g. VICTORY_MNK=1").vertical_align(egui::Align::Center)).changed()
                    })
                    .inner;
                let help_id = egui::Id::new("launch_args_help");
                let mut open = ctx.data(|d| d.get_temp::<bool>(help_id).unwrap_or(false));
                if ghost(ui, x1, y + 22.0, if open { "CLOSE" } else { "HELP" }, true).1 {
                    open = !open;
                }
                if open {
                    egui::Window::new("Launch arguments: help")
                        .collapsible(false)
                        .resizable(false)
                        .default_width(520.0)
                        .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
                        .show(&ctx, |ui| {
                            ui.label("Type switches as NAME=VALUE, with a space between two (no commas, no quotes).");
                            ui.label("They are added to the chosen profile, and yours win. Leave the box empty for the defaults.");
                            ui.label("Press ADD to put one in the box. To undo one, delete it from the box.");
                            ui.add_space(6.0);
                            for (arg, what) in LAUNCH_HELP {
                                ui.horizontal(|ui| {
                                    let has = self.cfg.launch_args.split_whitespace().any(|w| w.eq_ignore_ascii_case(arg));
                                    if ui.add_enabled(!has, egui::Button::new(if has { "ADDED" } else { "ADD" })).clicked() {
                                        // A switch of the same name already there is replaced.
                                        let name = arg.split('=').next().unwrap_or(arg);
                                        let mut words: Vec<&str> = self
                                            .cfg
                                            .launch_args
                                            .split_whitespace()
                                            .filter(|w| !w.split('=').next().unwrap_or(w).eq_ignore_ascii_case(name))
                                            .collect();
                                        words.push(arg);
                                        self.cfg.launch_args = words.join(" ");
                                        changed = true;
                                    }
                                    ui.monospace(*arg);
                                });
                                ui.label(egui::RichText::new(*what).size(11.5).color(Color32::from_gray(190)));
                                ui.add_space(3.0);
                            }
                            ui.add_space(4.0);
                            ui.label("Don't put -Dlss, -SeriesS or -FrameGen here: pick a profile with them instead (a second one stops the game from starting).");
                        });
                }
                ctx.data_mut(|d| d.insert_temp(help_id, open));
                if changed {
                    self.cfg.save();
                }
                // 6 runtime
                let y = top + 352.0;
                let secs = PLAYTIME.load(Ordering::Relaxed);
                self.row(ui, x0, x1, y, "Application runtime", "Time this game has run through the launcher");
                ui.painter().text(egui::pos2(x1, y + 22.0), egui::Align2::RIGHT_CENTER, format!("{}h {}m", secs / 3600, secs % 3600 / 60), FontId::proportional(12.5), Color32::WHITE);
                // job status
                let (msg, done, total) = {
                    let j = self.job.lock().unwrap();
                    (j.message.clone(), j.done, j.total)
                };
                if !msg.is_empty() {
                    ui.painter().text(egui::pos2(x0, full.max.y - 26.0), egui::Align2::LEFT_CENTER, msg, FontId::proportional(11.0), Color32::from_rgb(235, 225, 240));
                }
                if running && total > 0 {
                    let bar = egui::Rect::from_min_max(egui::pos2(x0, full.max.y - 44.0), egui::pos2(x1, full.max.y - 38.0));
                    gradient_bar(ui.painter(), bar, done as f32 / total as f32);
                }
                if running {
                    ctx.request_repaint_after(std::time::Duration::from_millis(250));
                }
            }
            0 => {
                self.row(ui, x0, x1, top, "Default launch profile", "The profile PLAY uses. Click to change");
                let name = self.profiles[self.chosen].name.clone();
                if ghost(ui, x1, top + 22.0, &name.to_uppercase(), true).1 {
                    self.chosen = (self.chosen + 1) % self.profiles.len();
                }
                self.row(ui, x0, x1, top + 44.0, "Logs", "Open the folder with the emulator's run logs");
                if ghost(ui, x1, top + 66.0, "OPEN", true).1 {
                    let _ = Command::new("explorer.exe").arg(if portable().is_some() { PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_default()).join(r"victory\logs") } else { PathBuf::from(r"E:\XCL\logs") }).spawn();
                }
                self.row(ui, x0, x1, top + 88.0, "Shader cache", "Warm it with the same switches as the chosen profile, with the game closed");
                if ghost(ui, x1, top + 110.0, "WARM CACHE", true).1 {
                    let p = self.profiles[self.chosen].clone();
                    if p.warm.is_empty() {
                        self.status = "This profile has no warm script".into();
                    } else {
                        self.run_script(&p.warm, &p.warm_args);
                    }
                }
            }
            1 => {
                self.row(ui, x0, x1, top, "Display name", "Shown on the profile at the top right");
                let r = egui::Rect::from_min_max(egui::pos2(x1 - 260.0, top + 6.0), egui::pos2(x1, top + 38.0));
                let changed = ui
                    .scope_builder(egui::UiBuilder::new().max_rect(r), |ui| ui.add_sized(r.size(), egui::TextEdit::singleline(&mut self.cfg.name).vertical_align(egui::Align::Center)).changed())
                    .inner;
                if changed {
                    self.cfg.save();
                }
                self.row(ui, x0, x1, top + 44.0, "Account", "A local profile. There is no online account");
            }
            2 => {
                self.row(ui, x0, x1, top, "Launcher version", "This launcher is not updated online");
                ui.painter().text(egui::pos2(x1, top + 22.0), egui::Align2::RIGHT_CENTER, env!("CARGO_PKG_VERSION"), FontId::proportional(12.5), Color32::WHITE);
                let found = Path::new(EMULATOR).exists();
                self.row(ui, x0, x1, top + 44.0, "Emulator", &short(EMULATOR, 70));
                ui.painter().text(egui::pos2(x1, top + 66.0), egui::Align2::RIGHT_CENTER, if found { "Found" } else { "Not found" }, FontId::proportional(12.5), Color32::WHITE);
            }
            _ => {
                let text = "LNX launcher: a private, unofficial tool for personal use on this PC.

- Not affiliated with, endorsed by or connected to Microsoft, NVIDIA, AMD, any game publisher, any platform
  holder or any other company. All trademarks and game art belong to their owners.
- It is a general compatibility layer for Xbox Series X|S software. What people choose to run with it, and
  how they got it, is their own responsibility: it is not the authors' business, and they have no control
  over it.
- It includes no game files. You need your own legally obtained copy of the game; the pictures shown here
  are read from that copy on your PC at start and are never copied or shared.
- It only starts compatibility layers (\"ports\") built on this PC. Those are third-party open-source projects
  (GPL-3.0) with their own authors and licenses; LNX-victory credits each fork it takes code from.
- No online play, no cheats for online modes, no piracy: do not use it to get around protections or to
  share copyrighted content.
- Provided as is, without any warranty. Running console code through a port can crash, hang or corrupt saves:
  keep backups. You use it at your own risk.";
                ui.painter().text(egui::pos2(x0, top + 20.0), egui::Align2::LEFT_TOP, text, FontId::proportional(11.5), Color32::from_rgb(200, 200, 206));
            }
        }
        let _ = Write::flush(&mut std::io::sink());
    }
}
