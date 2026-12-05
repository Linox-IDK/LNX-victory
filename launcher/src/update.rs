// UPDATE (game settings): brings the port to the newest LNX-victory, then restarts the launcher.
//
// Two kinds of install:
// - a release zip (no .git): the newest release's zip is downloaded from GitHub, unpacked over this folder
//   (nvidia-sdk, the logs and the saves are not in the zip, so they stay), and the launcher started again;
// - a source checkout (.git, with git and cargo): fast-forward pull, the port and the launcher rebuilt, the
//   launcher started again.
// Nothing is downloaded or built until the player presses the button.
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

const NO_WINDOW: u32 = 0x0800_0000;
const REPO: &str = "Linox-IDK/LNX-victory";
/// The release this launcher ships in. Set when a release is made.
pub const RELEASE: &str = "v0.5";

#[derive(Clone, Default)]
pub struct State {
    /// one line for the settings row
    pub line: String,
    /// a newer version is there and the button may start the update
    pub newer: Option<String>,
    pub busy: bool,
}

pub type Shared = Arc<Mutex<State>>;

fn set(s: &Shared, ctx: &eframe::egui::Context, f: impl FnOnce(&mut State)) {
    f(&mut s.lock().unwrap());
    ctx.request_repaint();
}

fn run(dir: &Path, prog: &str, args: &[&str]) -> Option<std::process::Output> {
    Command::new(prog).args(args).current_dir(dir).creation_flags(NO_WINDOW).output().ok()
}

fn out(o: &std::process::Output) -> String {
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

/// The numbers of a tag: "v0.2-test" is [0, 2].
fn numbers(tag: &str) -> Vec<u32> {
    tag.trim_start_matches(['v', 'V']).split(['.', '-']).map_while(|p| p.parse().ok()).collect()
}

/// Whether release `tag` is newer than `have` (an older or equal one is never offered).
fn newer(tag: &str, have: &str) -> bool {
    numbers(tag) > numbers(have)
}

/// Puts LNX-XSP in the Start menu (Windows search finds it there), pointing at this exe; done again when the
/// folder was moved. A shortcut that already points here is left alone.
pub fn start_menu(game_dir: PathBuf) {
    std::thread::spawn(move || {
        let Ok(me) = std::env::current_exe() else { return };
        let Some(dir) = me.parent() else { return };
        let q = |p: &Path| p.display().to_string().replace('\'', "''");
        // its icon: the game's logo, made into an .ico on this PC (no game art ships with the launcher)
        let icon = make_icon(&game_dir).map(|i| format!("$k.IconLocation = '{}'; ", q(&i))).unwrap_or_default();
        let ps = format!(
            "$l = Join-Path ([Environment]::GetFolderPath('Programs')) 'LNX-XSP.lnk'; $s = New-Object -ComObject WScript.Shell; \
             if (Test-Path $l) {{ $t = $s.CreateShortcut($l).TargetPath; if ($t -and $t -ne '{me}' -and (Test-Path $t)) {{ exit }} }}; \
             $k = $s.CreateShortcut($l); $k.TargetPath = '{me}'; $k.WorkingDirectory = '{dir}'; \
             $k.Description = 'LNX-XSP launcher'; {icon}$k.Save()",
            me = q(&me),
            dir = q(dir)
        );
        let _ = Command::new("powershell.exe").args(["-NoProfile", "-Command", &ps]).creation_flags(NO_WINDOW).status();
    });
}

/// %LOCALAPPDATA%\LNX-XSP\icon.ico from the game's logo (xbs_logo_480.png, else xbs_logo_150.png).
fn make_icon(game_dir: &Path) -> Option<PathBuf> {
    let src = [game_dir.join("xbs_logo_480.png"), game_dir.join("xbs_logo_150.png")].into_iter().find(|p| p.exists())?;
    let img = image::open(src).ok()?;
    let dir = PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("LNX-XSP");
    std::fs::create_dir_all(&dir).ok()?;
    // One icon file with the sizes Windows asks for (16 to 256), each a PNG inside: with a single 256 px image
    // the Start menu and search drew a blank page.
    let sizes = [16u32, 24, 32, 48, 64, 128, 256];
    let mut pngs = Vec::new();
    for s in sizes {
        let mut buf = std::io::Cursor::new(Vec::new());
        img.resize_exact(s, s, image::imageops::FilterType::Lanczos3).to_rgba8().write_to(&mut buf, image::ImageFormat::Png).ok()?;
        pngs.push(buf.into_inner());
    }
    let mut ico: Vec<u8> = vec![0, 0, 1, 0];
    ico.extend_from_slice(&(sizes.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * sizes.len() as u32;
    for (s, png) in sizes.iter().zip(&pngs) {
        let b = if *s >= 256 { 0 } else { *s as u8 };
        ico.extend_from_slice(&[b, b, 0, 0]);
        ico.extend_from_slice(&1u16.to_le_bytes()); // planes
        ico.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
        ico.extend_from_slice(&(png.len() as u32).to_le_bytes());
        ico.extend_from_slice(&offset.to_le_bytes());
        offset += png.len() as u32;
    }
    for png in &pngs {
        ico.extend_from_slice(png);
    }
    // a new name each time it changes, so Windows' icon cache does not keep the old (blank) one
    let out = dir.join(format!("icon-{}.ico", ico.len()));
    if !out.exists() {
        std::fs::write(&out, &ico).ok()?;
    }
    Some(out)
}

fn is_source(root: &Path) -> bool {
    root.join(".git").exists()
}

/// What a source checkout updates from: its branch's upstream, else main on the remote that points at
/// LNX-victory (origin in a plain clone).
fn upstream(root: &Path) -> Option<String> {
    if let Some(u) = run(root, "git", &["rev-parse", "--abbrev-ref", "@{u}"]).filter(|o| o.status.success()).map(|o| out(&o)) {
        if !u.is_empty() {
            return Some(u);
        }
    }
    let remotes = run(root, "git", &["remote", "-v"]).map(|o| out(&o)).unwrap_or_default();
    remotes
        .lines()
        .find(|l| l.contains(REPO))
        .and_then(|l| l.split_whitespace().next())
        .map(|r| format!("{r}/main"))
}

/// The newest release on GitHub: its tag and the zip's URL (through curl, part of Windows 10 and 11).
fn latest() -> Option<(String, String)> {
    let o = Command::new("curl.exe")
        .args(["-s", "-L", "-H", "User-Agent: LNX-XSP-launcher", &format!("https://api.github.com/repos/{REPO}/releases/latest")])
        .creation_flags(NO_WINDOW)
        .output()
        .ok()?;
    let j = String::from_utf8_lossy(&o.stdout);
    let field = |key: &str, from: &str| -> Option<String> {
        let at = from.find(&format!("\"{key}\""))?;
        let rest = &from[at + key.len() + 2..];
        let start = rest.find('"')? + 1;
        let end = rest[start..].find('"')? + start;
        Some(rest[start..end].to_string())
    };
    let tag = field("tag_name", &j)?;
    let mut url = None;
    let mut rest: &str = &j;
    while let Some(at) = rest.find("\"browser_download_url\"") {
        let u = field("browser_download_url", &rest[at..])?;
        rest = &rest[at + 22..];
        if u.ends_with(".zip") {
            url = Some(u);
            break;
        }
    }
    Some((tag, url?))
}

/// Looks for a newer version (no download). Source checkouts compare with the remote branch.
pub fn check(root: PathBuf, s: Shared, ctx: eframe::egui::Context) {
    std::thread::spawn(move || {
        set(&s, &ctx, |st| st.line = "Looking for a newer version…".into());
        if is_source(&root) {
            let Some(target) = upstream(&root) else {
                return set(&s, &ctx, |st| st.line = "No GitHub remote of LNX-victory in this folder: no update".into());
            };
            let remote = target.split('/').next().unwrap_or("origin").to_string();
            if !run(&root, "git", &["fetch", "--quiet", &remote]).is_some_and(|o| o.status.success()) {
                return set(&s, &ctx, |st| st.line = "Could not reach GitHub (offline?)".into());
            }
            let n: u32 = run(&root, "git", &["rev-list", "--count", &format!("HEAD..{target}")]).map(|o| out(&o).parse().unwrap_or(0)).unwrap_or(0);
            return set(&s, &ctx, |st| {
                if n == 0 {
                    st.line = format!("Up to date with {target}");
                    st.newer = None;
                } else {
                    st.line = format!("{n} new commits on {target}: UPDATE pulls them and rebuilds (needs Rust)");
                    st.newer = Some(format!("{n} commits"));
                }
            });
        }
        match latest() {
            None => set(&s, &ctx, |st| st.line = "Could not reach GitHub (offline?)".into()),
            Some((tag, _)) if !newer(&tag, RELEASE) => set(&s, &ctx, |st| {
                st.line = format!("Up to date ({RELEASE})");
                st.newer = None;
            }),
            Some((tag, _)) => set(&s, &ctx, |st| {
                st.line = format!("You have {RELEASE}. {tag} is out: UPDATE downloads it and restarts the launcher");
                st.newer = Some(tag);
            }),
        }
    });
}

fn game_running() -> bool {
    Command::new("tasklist")
        .args(["/FI", "IMAGENAME eq victory.exe", "/NH"])
        .creation_flags(NO_WINDOW)
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains("victory.exe"))
        .unwrap_or(false)
}

/// A PowerShell script, started on its own: waits for this launcher to close, then does `body` and starts the
/// launcher again. Its window stays open on an error, so the player sees what went wrong.
fn after_exit(root: &Path, body: &str) -> std::io::Result<()> {
    let me = std::env::current_exe()?;
    let script = std::env::temp_dir().join("lnx-xsp-update.ps1");
    let text = format!(
        "$ErrorActionPreference = 'Stop'\n\
         Write-Host 'LNX-XSP update: waiting for the launcher to close...'\n\
         Wait-Process -Id {pid} -ErrorAction SilentlyContinue\n\
         Set-Location -LiteralPath '{root}'\n\
         try {{\n{body}\n}} catch {{ Write-Host \"Update failed: $_\"; Read-Host 'Press Enter to close'; exit 1 }}\n\
         Start-Process -FilePath '{me}' -WorkingDirectory '{root}'\n",
        pid = std::process::id(),
        root = root.display().to_string().replace('\'', "''"),
        me = me.display().to_string().replace('\'', "''"),
    );
    std::fs::write(&script, text)?;
    Command::new("powershell.exe")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(&script)
        .creation_flags(0x0000_0010)
        .spawn()?;
    Ok(())
}

/// UPDATE: does the update, then closes the launcher (the helper script starts it again).
pub fn start(root: PathBuf, s: Shared, ctx: eframe::egui::Context) {
    if game_running() {
        return set(&s, &ctx, |st| st.line = "Close the game first, then press UPDATE".into());
    }
    set(&s, &ctx, |st| st.busy = true);
    std::thread::spawn(move || {
        let fail = |m: String| set(&s, &ctx, |st| {
            st.line = m;
            st.busy = false;
        });
        if is_source(&root) {
            set(&s, &ctx, |st| st.line = "Pulling the newest source…".into());
            let Some(target) = upstream(&root) else { return fail("No GitHub remote of LNX-victory in this folder".into()) };
            if !run(&root, "git", &["merge", "--ff-only", &target]).is_some_and(|o| o.status.success()) {
                return fail("Pull failed (local changes, or the history moved). Nothing was changed".into());
            }
            set(&s, &ctx, |st| st.line = "Building the port (a few minutes, more the first time)…".into());
            if !run(&root, "cargo", &["build", "--release", "--locked", "-p", "victory"]).is_some_and(|o| o.status.success()) {
                return fail("The port did not build. Run cargo build --release -p victory in the folder to see why".into());
            }
            set(&s, &ctx, |st| st.line = "Building the launcher…".into());
            if !run(&root.join("launcher"), "cargo", &["build", "--release"]).is_some_and(|o| o.status.success()) {
                return fail("The launcher did not build (the port did). Restart it by hand".into());
            }
            // the new launcher goes over this one once it has closed
            let body = "Copy-Item -LiteralPath 'launcher\\target\\release\\launcher.exe' -Destination (Join-Path (Get-Location) 'LNX-XSP.exe') -Force";
            if let Err(e) = after_exit(&root, body) {
                return fail(format!("Could not restart: {e}"));
            }
        } else {
            set(&s, &ctx, |st| st.line = "Asking GitHub for the newest release…".into());
            let Some((tag, url)) = latest() else { return fail("Could not reach GitHub (offline?)".into()) };
            set(&s, &ctx, |st| st.line = format!("Downloading {tag}… (the launcher restarts when it is done)"));
            let zip = std::env::temp_dir().join("lnx-xsp-update.zip");
            let got = Command::new("curl.exe").args(["-s", "-L", "-o"]).arg(&zip).arg(&url).creation_flags(NO_WINDOW).status().is_ok_and(|s| s.success());
            if !got || std::fs::metadata(&zip).map(|m| m.len()).unwrap_or(0) < 1_000_000 {
                return fail(format!("The download of {tag} failed. Try again, or get it from github.com/{REPO}/releases"));
            }
            // unpacked aside, then its LNX-XSP folder copied over this one; files that are not in the zip
            // (nvidia-sdk, logs, the launcher's settings) stay
            let zip_s = zip.display().to_string().replace('\'', "''");
            let body = format!(
                "$tmp = Join-Path $env:TEMP 'lnx-xsp-update'\n\
                 if (Test-Path $tmp) {{ Remove-Item $tmp -Recurse -Force }}\n\
                 Expand-Archive -LiteralPath '{zip_s}' -DestinationPath $tmp -Force\n\
                 $src = (Get-ChildItem $tmp -Recurse -Filter LNX-XSP.exe | Select-Object -First 1).DirectoryName\n\
                 if (-not $src) {{ throw 'no LNX-XSP.exe in the zip' }}\n\
                 Copy-Item -Path (Join-Path $src '*') -Destination (Get-Location) -Recurse -Force\n\
                 Remove-Item $tmp -Recurse -Force; Remove-Item -LiteralPath '{zip_s}' -Force\n\
                 Write-Host 'Updated to {tag}.'"
            );
            if let Err(e) = after_exit(&root, &body) {
                return fail(format!("Could not start the update: {e}"));
            }
        }
        // the helper waits for this process: close
        ctx.send_viewport_cmd(eframe::egui::ViewportCommand::Close);
    });
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_newer_releases_are_offered() {
        assert!(super::newer("v0.3-test", "v0.2-test"));
        assert!(super::newer("v1.0", "v0.9-test"));
        assert!(!super::newer("v0.1-test", "v0.2-test"));
        assert!(!super::newer("v0.2-test", "v0.2-test"));
    }
}
