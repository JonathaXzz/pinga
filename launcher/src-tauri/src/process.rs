use std::{
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter};

use crate::{
    config::{self, Config, GAME_EXE},
    settings::{self, DEFAULT, SETTINGS, Values},
};

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Kind {
    Play,
    Shaders,
    Profile,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Self::Play => "Play",
            Self::Shaders => "Prepare Shaders",
            Self::Profile => "NVIDIA Shader Profile",
        }
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Status {
    kind: Kind,
    active: bool,
    message: String,
    done: Option<u64>,
    total: Option<u64>,
    /// Sherex AMD: bytes of game files read while the shaders are looked for (`SCAN`).
    scanned: Option<u64>,
    scan_total: Option<u64>,
    /// Sherex AMD: the game's pipelines made after the shaders (`PIPELINES`).
    pipelines: Option<u64>,
    pipelines_total: Option<u64>,
    failed: bool,
}

#[derive(Serialize, Clone)]
pub struct Line {
    pub source: &'static str,
    pub text: String,
}

#[derive(Default)]
struct Active {
    kind: Option<Kind>,
    child: Option<Child>,
    cancelled: bool,
}

#[derive(Clone, Default)]
pub struct Runner {
    active: Arc<Mutex<Active>>,
}

pub fn command(path: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = Command::new(path);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    command
}

fn ps_single_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

#[cfg(windows)]
pub(crate) fn run_nvprofile_elevated(exe: &Path, root: &Path) -> bool {
    let script = format!(
        "$p = Start-Process -FilePath {} -ArgumentList 'nvprofile' -WorkingDirectory {} -Verb RunAs -Wait -PassThru; exit $p.ExitCode",
        ps_single_quote(&exe.to_string_lossy()),
        ps_single_quote(&root.to_string_lossy()),
    );
    command("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", &script])
        .status()
        .is_ok_and(|s| s.success() || s.code() == Some(3))
}

#[cfg(not(windows))]
pub(crate) fn run_nvprofile_elevated(_exe: &Path, _root: &Path) -> bool {
    false
}

/// Warns in the launcher console before Play / Prepare Shaders when foreign
/// files (such as Victory/ReVictory or LarpCity shader packs) are mixed into
/// VODKA's `shader-replace/` folder.
fn warn_foreign_shaders(config: &Config, root: &Path, output: &mut Output) {
    let Some(dir) = crate::pcsetup::resolve_shader_replace_dir(config, root) else {
        return;
    };
    let audit = crate::pcsetup::audit_shader_replace(&dir);
    if audit.foreign_files.is_empty() {
        return;
    }
    let marker = if audit.has_victory_marker {
        " (Victory / ReVictory shader pack detected)"
    } else {
        ""
    };
    output.note(&format!(
        "Warning: found {} foreign file(s) in shader-replace{marker} — foreign shader packs can cause missing pipelines or a black 3D world. Open PC Setup -> Remove foreign shaders to clean it.",
        audit.foreign_files.len(),
    ));
}

/// Silently ensures the NVIDIA driver shader-heap profile is registered for
/// `PingaMotor.exe` before launching Play; prompts UAC once only when exit code 2
/// indicates the profile needs administrator privileges to be created/updated.
fn ensure_nvprofile(exe: &Path, root: &Path, output: &mut Output) {
    let is_nvidia = crate::hardware::detect()
        .gpu
        .is_some_and(|gpu| gpu.to_ascii_lowercase().contains("nvidia"));
    if !is_nvidia || !exe.is_file() {
        return;
    }
    let Ok(status) = command(exe).current_dir(root).arg("nvprofile").status() else {
        return;
    };
    if status.code() == Some(2) {
        output.message("Applying NVIDIA driver shader profile (UAC prompt)…");
        output.note("NVIDIA driver shader heap profile needs one-time administrator approval.");
        if run_nvprofile_elevated(exe, root) {
            output.note("NVIDIA driver shader heap profile applied.");
        } else {
            output.note("Skipped NVIDIA driver shader heap profile (elevation canceled or failed); continuing launch.");
        }
    }
}

pub fn runtime_dir(exe: &Path) -> Result<PathBuf> {
    config::validate_path("larpExe", exe)?;
    Ok(exe
        .parent()
        .context("The Pinga engine needs a parent directory")?
        .to_owned())
}

fn resolve_runtime_dir(root: &Path, game_dir: &Path, subdir: &str, marker: &str) -> Option<PathBuf> {
    [root.join(subdir), game_dir.join("bin").join(subdir)]
        .into_iter()
        .find(|dir| dir.join(marker).is_file())
}

fn resolve_mfg_unlocker(
    root: &Path,
    game_dir: &Path,
    launch: &config::LaunchOptions,
    streamline_present: bool,
) -> Result<Option<PathBuf>> {
    if !launch.use_mfg_unlocker || !streamline_present {
        return Ok(None);
    }
    if !launch.mfg_unlocker.as_os_str().is_empty() {
        config::validate_path("mfgUnlocker", &launch.mfg_unlocker)?;
        return Ok(Some(launch.mfg_unlocker.clone()));
    }
    Ok([
        root.join("mfg").join("MFGUnlocker.dll"),
        game_dir.join("bin").join("mfg").join("MFGUnlocker.dll"),
    ]
    .into_iter()
    .find(|file| file.is_file()))
}

/// The MFG Unlocker's overlay settings, beside the working directory.
const MFG_UI_INI: &str = "RTX40MFG-UI.ini";

/// `text` (an `RTX40MFG-UI.ini`) with `[Overlay] FirstLaunchMenuShown=1`, so
/// the unlocker does not open its menu over the game on the first start, or
/// `None` when it already says so. Users still open it with its hotkey.
fn mfg_menu_marked_seen(text: &str) -> Option<String> {
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let mut section = String::new();
    let mut overlay_end = None;
    for (i, line) in lines.iter_mut().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            section = trimmed.to_ascii_lowercase();
            continue;
        }
        if section == "[overlay]" {
            overlay_end = Some(i + 1);
            if let Some((key, value)) = trimmed.split_once('=') {
                if key.trim().eq_ignore_ascii_case("FirstLaunchMenuShown") {
                    if value.trim() == "1" {
                        return None;
                    }
                    *line = "FirstLaunchMenuShown=1".to_owned();
                    return Some(lines.join("\r\n") + "\r\n");
                }
            }
        }
    }
    match overlay_end.or_else(|| lines.iter().position(|l| l.trim().eq_ignore_ascii_case("[overlay]")).map(|i| i + 1)) {
        Some(at) => lines.insert(at, "FirstLaunchMenuShown=1".to_owned()),
        None => {
            if lines.last().is_some_and(|l| !l.trim().is_empty()) {
                lines.push(String::new());
            }
            lines.push("[Overlay]".to_owned());
            lines.push("FirstLaunchMenuShown=1".to_owned());
        }
    }
    Some(lines.join("\r\n") + "\r\n")
}

fn overlay_theme_env(theme: &config::Theme) -> String {
    let mut parts = Vec::with_capacity(1 + theme.colors.len());
    parts.push(theme.preset.clone());
    for (key, value) in &theme.colors {
        parts.push(format!("{key}={value}"));
    }
    parts.join(";")
}

/// Sherex AMD: what the prepared shaders depend on: this launcher, PingaMotor.exe, the AMD replacement
/// shaders, the game's executable and the card's driver (the pipelines are the driver's). When
/// any of them changes, Play prepares the shaders again before the game starts (the translated
/// shaders still in the cache make that run short).
fn shaders_key(config: &Config, root: &Path) -> String {
    fn stamp(path: &Path) -> String {
        fs::metadata(path).map_or_else(
            |_| "-".to_owned(),
            |m| {
                let at = m
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_secs());
                format!("{} {at}", m.len())
            },
        )
    }
    let shaders = [config.paths.shader_replace.clone(), root.join("shader-replace-amd-wide")]
        .into_iter()
        .find(|path| !path.as_os_str().is_empty() && path.is_dir())
        .unwrap_or_default();
    let mut names: Vec<String> = fs::read_dir(&shaders)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| format!("{} {}", e.file_name().to_string_lossy(), stamp(&e.path())))
        .collect();
    names.sort();
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    std::hash::Hash::hash(&names, &mut hash);
    format!(
        "launcher {}\nvodka {}\nshaders {} {:016x}\ngame {}\ngpu {}\n",
        crate::updater::CURRENT_VERSION,
        stamp(&config.paths.larp_exe),
        names.len(),
        std::hash::Hasher::finish(&hash),
        stamp(&config.paths.game_dir.join(GAME_EXE)),
        crate::hardware::gpu_driver_identity(),
    )
}

/// Sherex AMD: the file that records the last finished preparation's [`shaders_key`].
fn shaders_mark(config: &Config) -> PathBuf {
    config.paths.cache_dir.join("shaders").join("sherex-prepared.txt")
}

/// Sherex AMD: whether the shaders were prepared, to the end, for this install, game and driver.
pub fn shaders_prepared(config: &Config) -> bool {
    let Ok(root) = runtime_dir(&config.paths.larp_exe) else { return false };
    if config.paths.cache_dir.as_os_str().is_empty() {
        return false;
    }
    fs::read_to_string(shaders_mark(config)).is_ok_and(|mark| mark == shaders_key(config, &root))
}

fn mark_shaders_prepared(config: &Config, root: &Path) {
    let mark = shaders_mark(config);
    if let Some(dir) = mark.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let _ = fs::write(mark, shaders_key(config, root));
}

/// The `LARP_*` variables `prepare_command` sets (or leaves unset on purpose) from the
/// launcher's settings. The settings page's own launch keys (`SETTINGS` entries with an `env`,
/// such as `LARP_RESOLUTION`) are managed too, through [`is_managed_larp_env`].
const MANAGED_LARP_ENV_KEYS: &[&str] = &[
    "LARP_LOG",
    "LARP_GAME_DIR",
    "LARP_CACHE_DIR",
    "LARP_SHADER_REPLACE",
    "LARP_DATA_DIR",
    "LARP_DLSS_PATH",
    "LARP_FSR_PATH",
    "LARP_DITTOSR_PATH",
    "LARP_FSR_UPSCALER",
    "LARP_XESS_PATH",
    "LARP_STREAMLINE_DIR",
    "LARP_MNK_BINDINGS",
    "LARP_OVERLAY_THEME",
    "LARP_XESS_FG",
    "LARP_MFG_UNLOCKER",
    "LARP_DLSS_PRESET",
    "LARP_DLSS_INT8",
    "LARP_DLSS_INT8_DIR",
    "LARP_OWNED",
    "LARP_RT",
    "LARP_SUBRENDER_WORKERS",
    "LARP_LAZY_PIPELINES",
    "LARP_PERF_OVERLAY",
    "LARP_ULTRAWIDE",
    "LARP_NO_TEARING",
    "LARP_VSYNC",
    "LARP_WEATHER_FIX",
    "LARP_DS_TRIGGERS",
    "LARP_DS_HAPTICS",
    "LARP_DS_TRIGGER_STRENGTH",
    "LARP_DS_LIGHTBAR",
    "LARP_MIP_BIAS",
    "LARP_DSTORAGE_CACHE_GB",
    "LARP_MENU_LANG",
];

/// Sherex AMD: the `LARP_*` variables `sherex_amd_env` sets on every launch (the configuration
/// tested on AMD). They are the launcher's: an older value in its own environment never reaches
/// a launch.
const SHEREX_LARP_ENV_KEYS: &[&str] = &[
    "LARP_FSR_VERSION",
    "LARP_NO_MODS",
    "LARP_KEPT_MIPS_MB",
    "LARP_MEM_LOG",
    "LARP_SEND_AS_PREPARED",
    "LARP_RT_FAST_TRACE",
    "LARP_ALIAS_DIRECT",
    "LARP_PLACE_MOVE",
    "LARP_ASYNC_COMPUTE",
    "LARP_DEFER_LISTS",
    "LARP_MNK",
    "LARP_ANTILAG",
    "LARP_RT_HOLD_FRAMES",
    "LARP_SEND_AS_PREPARED_MIN_WEIGHT",
    "LARP_ALIAS_OVERLAP_LIMIT",
    "LARP_RESIDENCY_ALIAS_POOL",
    "LARP_BORDERLESS_STRETCH",
    "LARP_BORDERLESS_CROP",
];

/// A `LARP_*` variable (its name in upper case) the launcher owns: cleared before each launch
/// so a value from an earlier run or the launcher's own environment cannot leak into this one.
/// Any other `LARP_*` variable is a user's diagnostic or tuning override and passes through.
fn is_managed_larp_env(upper_name: &str) -> bool {
    MANAGED_LARP_ENV_KEYS.contains(&upper_name)
        || SHEREX_LARP_ENV_KEYS.contains(&upper_name)
        || SETTINGS
            .iter()
            .filter_map(|def| def.env)
            .any(|key| key.eq_ignore_ascii_case(upper_name))
}

/// Sherex AMD: the language the launcher shows (`pt` or `en`), as the settings menu over the
/// game takes it (`LARP_MENU_LANG`).
fn menu_lang(lang: &str) -> Option<&'static str> {
    let lang = lang.trim().to_ascii_lowercase();
    if lang.starts_with("pt") {
        Some("pt")
    } else if lang.starts_with("en") {
        Some("en")
    } else {
        None
    }
}

fn prepare_command(config: &Config, root: &Path, kind: Kind) -> Result<Command> {
    let paths = &config.paths;
    ensure!(
        !config::is_launcher_exe(&paths.larp_exe),
        "The Pinga engine is set to Pinga.exe (the launcher itself). Select PingaMotor.exe in Settings -> Game & Paths."
    );
    let mut child = command(&paths.larp_exe);
    child.current_dir(root);
    child
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    // Clear only the launcher's own `LARP_*` keys: user overrides such as
    // `LARP_PIPELINE_WORKERS` or `LARP_RT_FAST_TRACE` reach the game (#57, #66).
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy().to_ascii_uppercase();
        if is_managed_larp_env(&name) {
            child.env_remove(key);
        }
    }
    child.env("LARP_LOG", "info").env("NO_COLOR", "1");
    // Pinga: a measuring session's log filter (`PINGA_LARP_LOG`, e.g. the GPU timing report's
    // `info,larp_gpu::copystat=debug` with a diagnostics build): the game's `LARP_LOG` stays the
    // launcher's otherwise.
    if let Some(filter) = std::env::var_os("PINGA_LARP_LOG").filter(|f| !f.is_empty()) {
        child.env("LARP_LOG", filter);
    }
    if kind == Kind::Profile {
        return Ok(child);
    }
    // Sherex AMD: the preparation runs at normal priority, as fast as the PC goes; the room
    // left to use the PC meanwhile is in its thread count (`translate::worker_threads`: one
    // logical processor always free, and the driver's compiles capped).
    #[cfg(windows)]
    if kind == Kind::Shaders {
        use std::os::windows::process::CommandExt;
        child.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }

    config::validate_path("gameDir", &paths.game_dir)?;
    config::validate_path("cacheDir", &paths.cache_dir)?;
    config::validate_path("shaderReplace", &paths.shader_replace)?;

    fs::create_dir_all(&paths.cache_dir).context("Creating the shader cache directory")?;
    child
        .env("LARP_GAME_DIR", &paths.game_dir)
        .env("LARP_CACHE_DIR", &paths.cache_dir);
    // Sherex AMD: only the larp AMD replacement shaders built for AMD's 2,097,152-view heap (the
    // fix for the hang on entering the world). The folder set in Settings wins while it exists;
    // otherwise the one beside PingaMotor.exe, so the install can be moved. VODKA's own (NVIDIA)
    // replacements and the source tree are never used: on AMD they hung the card.
    let shader_replace = [paths.shader_replace.clone(), root.join("shader-replace-amd-wide")]
        .into_iter()
        .find(|path| !path.as_os_str().is_empty() && path.is_dir());
    let Some(dir) = shader_replace else {
        anyhow::bail!(
            "Falta a pasta 'shader-replace-amd-wide' ao lado do PingaMotor.exe ({}). Extraia o pacote do Pinga inteiro numa pasta.",
            root.join("shader-replace-amd-wide").display()
        );
    };
    child.env("LARP_SHADER_REPLACE", dir);
    // Sherex AMD: the preparation gets every variable the game gets (below), so the warm pipeline
    // manifest it writes has the game's identity: the game then passes over what the preparation
    // made instead of describing ~100,000 pipelines again in the menu (and the next preparation
    // passes over what the game made).

    config::validate_path("bindings", &paths.bindings)?;
    let data = config::data_dir(&paths.data_dir)?;
    if kind == Kind::Play {
        apply_sherex_settings(&data, &config.launch);
    }
    child.env("LARP_DATA_DIR", data);
    let dlss_dir = resolve_runtime_dir(root, &paths.game_dir, "dlss", "nvngx_dlss.dll")
        .unwrap_or_else(|| root.join("dlss"));
    let fsr_dir = resolve_runtime_dir(
        root,
        &paths.game_dir,
        "fsr",
        "amd_fidelityfx_loader_dx12.dll",
    )
    .unwrap_or_else(|| root.join("fsr"));
    let xess_dir = resolve_runtime_dir(root, &paths.game_dir, "xess", "libxess.dll")
        .or_else(|| resolve_runtime_dir(root, &paths.game_dir, "xess", "libxess_fg.dll"))
        .unwrap_or_else(|| root.join("xess"));
    let streamline_dir =
        resolve_runtime_dir(root, &paths.game_dir, "streamline", "sl.interposer.dll");
    child
        .env("LARP_DLSS_PATH", dlss_dir)
        .env("LARP_FSR_PATH", fsr_dir)
        .env("LARP_XESS_PATH", &xess_dir);
    // Pinga 1.4.4: DittoSR's folder whenever its runtime is installed (`dittosr`), so the F10
    // menu's "FSR upscaler" can pick it at any time; the launcher's choice is the one the run
    // starts with (`LARP_FSR_UPSCALER`). Frame generation stays on AMD's FSR.
    let dittosr_dir = root.join("dittosr");
    if dittosr_dir.join("amd_fidelityfx_dx12.dll").is_file() {
        child.env("LARP_DITTOSR_PATH", &dittosr_dir);
    }
    child.env(
        "LARP_FSR_UPSCALER",
        match config.launch.fsr_upscaler.trim() {
            "3" => "3",
            "ditto" => "ditto",
            _ => "4",
        },
    );
    if let Some(ref dir) = streamline_dir {
        child.env("LARP_STREAMLINE_DIR", dir);
    }
    let bindings_file = if !paths.bindings.as_os_str().is_empty() {
        Some(paths.bindings.clone())
    } else {
        let candidate = paths.game_dir.join("bindings.ini");
        if candidate.is_file() {
            Some(candidate)
        } else if crate::bindings::save(&candidate, crate::bindings::Bindings::default()).is_ok() {
            Some(candidate)
        } else {
            let fallback = paths.data_dir.join("bindings.ini");
            if fallback.is_file()
                || crate::bindings::save(&fallback, crate::bindings::Bindings::default()).is_ok()
            {
                Some(fallback)
            } else {
                None
            }
        }
    };
    if let Some(bindings) = bindings_file {
        child.env("LARP_MNK_BINDINGS", bindings);
    }
    child.env("LARP_OVERLAY_THEME", overlay_theme_env(&config.theme));

    let launch = &config.launch;
    let saved_settings = crate::settings::load(&paths.data_dir).unwrap_or_default();
    let xess_fg_mult = if saved_settings
        .get("frame_generator")
        .map(String::as_str)
        == Some("xess")
    {
        match saved_settings.get("frame_generation").map(String::as_str) {
            Some("2x") => Some("2"),
            Some("3x") => Some("3"),
            Some("4x") => Some("4"),
            _ => None,
        }
    } else {
        None
    };
    if let Some(mult) = xess_fg_mult {
        child.env("LARP_XESS_FG", mult);
    } else if let Some(mfg) =
        resolve_mfg_unlocker(root, &paths.game_dir, launch, streamline_dir.is_some())?
    {
        child.env("LARP_MFG_UNLOCKER", mfg);
        // VODKA already configures the unlocker: keep its first-launch menu closed.
        let ini = root.join(MFG_UI_INI);
        let text = fs::read_to_string(&ini).unwrap_or_default();
        if let Some(seen) = mfg_menu_marked_seen(&text) {
            if let Err(error) = fs::write(&ini, seen) {
                eprintln!("could not write {}: {error}", ini.display());
            }
        }
    }
    if launch.resolution != DEFAULT {
        let resolution = SETTINGS.iter().find(|def| def.key == "resolution").unwrap();
        child.env(resolution.env.unwrap(), &launch.resolution);
    }
    if launch.dlss_preset != DEFAULT {
        child.env("LARP_DLSS_PRESET", &launch.dlss_preset);
    }
    if launch.dlss_int8 != "off" {
        let dir = resolve_runtime_dir(root, &paths.game_dir, "dlss-int8", "dlssg_sm86.dll")
            .unwrap_or_else(|| root.join("dlss-int8"));
        child
            .env("LARP_DLSS_INT8", &launch.dlss_int8)
            .env("LARP_DLSS_INT8_DIR", dir);
    }
    let owned = [
        (launch.ultimate_edition, "9PN4LLBR8RCH"),
        (launch.vice_city_pack, "9PLVSSH8849X"),
    ]
    .into_iter()
    .filter_map(|(owned, id)| owned.then_some(id))
    .collect::<Vec<_>>();
    if !owned.is_empty() {
        child.env("LARP_OWNED", owned.join(","));
    }

    child
        // Sherex AMD: "Desativar ray tracing" traces against an empty structure (no BVH builds, no
        // structure memory on the card: 600-960 MB on 8 GB).
        .env("LARP_RT", if launch.rt_off { "off" } else { "hardware" })
        .env(
            "LARP_SUBRENDER_WORKERS",
            launch.subrender_workers.to_string(),
        )
        .env(
            "LARP_LAZY_PIPELINES",
            if launch.lazy_pipelines { "1" } else { "0" },
        )
        .env(
            "LARP_PERF_OVERLAY",
            if launch.perf_overlay { "1" } else { "0" },
        )
        .env("LARP_ULTRAWIDE", if launch.ultrawide { "1" } else { "0" });
    if !launch.allow_tearing {
        child.env("LARP_NO_TEARING", "1");
    }
    if launch.vsync {
        child.env("LARP_VSYNC", "1");
    }
    if launch.weather_fix {
        child.env("LARP_WEATHER_FIX", "1");
    }
    // DualSense: left unset when on, so they turn on only while a PlayStation
    // pad is connected (`1` would force the PS5 rumble curve on Xbox pads too).
    if !launch.ds_triggers {
        child.env("LARP_DS_TRIGGERS", "0");
    }
    if !launch.ds_haptics {
        child.env("LARP_DS_HAPTICS", "0");
    }
    if matches!(launch.ds_trigger_strength.as_str(), "strong" | "medium" | "weak" | "off") {
        child.env("LARP_DS_TRIGGER_STRENGTH", &launch.ds_trigger_strength);
    }
    if launch.ds_lightbar != "dynamic" && !launch.ds_lightbar.is_empty() {
        child.env("LARP_DS_LIGHTBAR", &launch.ds_lightbar);
    }
    if let Some(bias) = launch.mip_bias {
        child.env("LARP_MIP_BIAS", bias.to_string());
    }
    if let Some(cap) = launch.dstorage_cache_gb {
        child.env("LARP_DSTORAGE_CACHE_GB", cap.to_string());
    }
    sherex_amd_env(&mut child, launch);
    if kind == Kind::Shaders {
        pinga_prepare_env(&mut child, |key| std::env::var_os(key).is_some());
        return Ok(child);
    }

    child
        .arg("run")
        .arg(paths.game_dir.join(GAME_EXE))
        .arg("--execute")
        .args(["--console", &launch.console]);
    for (flag, value) in [
        ("--stream-budget", stream_budget(launch.stream_budget, crate::hardware::detect().vram())),
        ("--card-budget", launch.card_budget),
    ] {
        if let Some(value) = value {
            child.arg(flag).arg(value.to_string());
        }
    }
    child.arg("--");
    if launch.skip_intro {
        child.arg("-skipToIIS");
    }
    Ok(child)
}

/// Sherex AMD: a card with less than 10 GB of its own memory (unknown: taken for one).
fn small_card(vram: usize) -> bool {
    vram == 0 || vram < 10 << 30
}

/// Sherex AMD: the stream budget: the one chosen, else 2500 MB on a card under 10 GB (the
/// engine's automatic one filled an 8 GB card to 8.1-8.8 GB on a 6.9 GB budget), else automatic.
fn stream_budget(chosen: Option<u64>, vram: usize) -> Option<u64> {
    chosen.or_else(|| small_card(vram).then_some(2500))
}

/// Sherex AMD: the ray-traced options at their lowest, with "Desativar ray tracing".
const RT_OFF_SETTINGS: &[(&str, &str)] = &[
    ("rt_directional_shadows", "low"),
    ("rt_local_shadows", "low"),
    ("rt_lod_light_shadows", "off"),
    ("rt_dynamic_shadows", "off"),
    ("bvh_quality", "low"),
];

/// The player's ray-tracing values while "Desativar ray tracing" is on (in the data folder).
const RT_BACKUP: &str = "sherex-rt-backup.json";

/// What a ray-tracing key the player never set goes back to when ray tracing is turned on again.
fn rt_back_value(key: &str) -> &'static str {
    match key {
        "rt_lod_light_shadows" | "rt_dynamic_shadows" => "on",
        _ => "medium",
    }
}

/// Sherex AMD: before the game starts, the recommended preset (`crate::presets`) for unset options and
/// [`RT_OFF_SETTINGS`] with ray tracing off, in the title's settings.ini.
fn apply_sherex_settings(data_dir: &Path, launch: &config::LaunchOptions) {
    let saved = crate::settings::load(data_dir).unwrap_or_default();
    let mut changes = crate::settings::Values::new();
    // The preset for this PC's card (`crate::presets`) fills the options the player has not set
    // (an unset one is the title's own, much heavier default).
    let hw = crate::hardware::detect();
    let tier = crate::presets::recommended(hw.vram(), hw.gpu.as_deref().unwrap_or(""));
    // Pinga: no preset fills the options left unset: the game runs with the player's settings.ini
    // as it is, as the approved scripts ran it (the presets stay in the Settings page, by hand).
    if !crate::updater::PINGA {
        for (key, value) in tier.settings() {
            if !saved.contains_key(*key) {
                changes.insert((*key).into(), (*value).into());
            }
        }
    }
    // Ray tracing off is only an option: the player's own ray-tracing values are kept aside
    // when it is turned on and put back when it is turned off again.
    let backup = data_dir.join(RT_BACKUP);
    if launch.rt_off {
        let mut kept = crate::settings::Values::new();
        for (key, value) in RT_OFF_SETTINGS {
            if saved.get(*key).map(String::as_str) != Some(*value) {
                // A key the player never set goes back to a middle value, not to "low".
                let own = saved.get(*key).cloned().unwrap_or_else(|| rt_back_value(key).to_owned());
                kept.insert((*key).into(), own);
                changes.insert((*key).into(), (*value).into());
            }
        }
        if !kept.is_empty() && !backup.exists() {
            if let Ok(text) = serde_json::to_string_pretty(&kept) {
                let _ = std::fs::write(&backup, text);
            }
        }
    } else if let Ok(text) = std::fs::read_to_string(&backup) {
        if let Ok(kept) = serde_json::from_str::<crate::settings::Values>(&text) {
            for (key, value) in kept {
                if RT_OFF_SETTINGS.iter().any(|(k, _)| *k == key) {
                    changes.insert(key, value);
                }
            }
        }
        let _ = std::fs::remove_file(&backup);
    }
    // One at a time: a key this build's settings do not know leaves the others written.
    for (key, value) in changes {
        let one = crate::settings::Values::from([(key.clone(), value)]);
        if let Err(error) = crate::settings::save(data_dir, &one) {
            eprintln!("settings.ini: {key} not written: {error:#}");
        }
    }
}

/// Sherex AMD: `LARP_KEPT_MIPS_MB` for a card of `vram` bytes (unknown: as on 8 GB).
fn kept_mips_mb(vram: usize) -> &'static str {
    if vram != 0 && vram < 7 << 30 { "128" } else { "256" }
}

/// Sherex AMD: the configuration tested on an RX 6600 (the Sherex AMD 0.28 launcher's), plus the
/// launcher's switches for VODKA 0.5.0's new engine paths and the controller.
fn sherex_amd_env(child: &mut Command, launch: &config::LaunchOptions) {
    child
        // FSR 4.1.2 (FidelityFX SDK 2.4.0) in place of the FSR 3.1 the runtime picks on an RX 6000.
        .env("LARP_FSR_VERSION", if launch.fsr_upscaler.trim() == "3" { "3" } else { "4" })
        .env("LARP_NO_MODS", "1")
        // Sherex AMD: the kept mip textures (a cache on the card): 256 MB tested on 8 GB, 128 MB
        // under 7 GB (6 GB cards), where every MB of the card's memory counts.
        .env("LARP_KEPT_MIPS_MB", kept_mips_mb(crate::hardware::detect().vram()))
        // The card's memory by pool in the log every 10 s: what fills an 8 GB card, seen in
        // a player's log (one line, no cost in the frame).
        .env("LARP_MEM_LOG", "1")
        // Sending each list part as it is prepared: +1.5 fps (A/B in one match, RX 6600), with the
        // A/B's cut (the engine's own is 512 on CPUs of up to 12 threads).
        .env("LARP_SEND_AS_PREPARED", "1")
        .env("LARP_SEND_AS_PREPARED_MIN_WEIGHT", "256")
        // VODKA paths that change the card's work, off in the configuration tested on AMD.
        .env("LARP_RT_FAST_TRACE", "0")
        .env("LARP_ALIAS_DIRECT", "0")
        .env("LARP_PLACE_MOVE", "0")
        .env("LARP_ASYNC_COMPUTE", if launch.async_compute { "1" } else { "0" })
        .env("LARP_DEFER_LISTS", if launch.defer_lists { "1" } else { "0" })
        .env("LARP_MNK", if launch.keyboard_mouse { "1" } else { "0" })
        // AMD Anti-Lag 2 (larp-gpu `antilag`): the driver's wait before the game reads the input.
        .env("LARP_ANTILAG", if launch.anti_lag { "1" } else { "0" });
    // Cards under 10 GB: the alias pool's HIGH residency priority cost fps (RX 6600), so it is
    // off there. The common-byte overlap limit is off there too, as in 1.11.28: it takes the pool
    // from 512 to ~1,330-1,420 MB on an 8 GB card, and with OBS and the rest the card went 1-2 GB
    // past its budget (5-7 fps, 1.12.28 logs). Without it some bright coloured sparkles on glass
    // can come back when the picture changes. "Economia de VRAM" (`vram_saver`) turns it off on a
    // bigger card that overflows.
    let small = small_card(crate::hardware::detect().vram());
    if small {
        child.env("LARP_RESIDENCY_ALIAS_POOL", "0");
    }
    // "Corrigir brilhos na água e no vidro" (`water_fix`) keeps the limit on a small card.
    if (small && !launch.water_fix) || launch.vram_saver {
        child.env("LARP_ALIAS_OVERLAP_LIMIT", "0");
    }
    // Ray tracing held back on the first frames of each entry into the world (AMD cards hung there).
    child.env("LARP_RT_HOLD_FRAMES", launch.rt_hold_frames.unwrap_or(300).to_string());
    // Exclusive fullscreen, which the driver's Radeon Super Resolution needs (off: the F10
    // menu's borderless or windowed).
    // A picture of another aspect than the monitor's: stretched over it (borderless or exclusive),
    // cropped to it keeping its aspect (borderless), or with black bars around.
    let fill = launch.fill_screen.trim().to_ascii_lowercase();
    child.env("LARP_BORDERLESS_STRETCH", if fill == "stretch" { "1" } else { "0" });
    child.env("LARP_BORDERLESS_CROP", if fill == "crop" { "1" } else { "0" });
    if launch.exclusive_fullscreen {
        child.env("LARP_DISPLAY_MODE", "exclusive");
    }
    pinga_env(child, crate::hardware::detect().vram(), crate::compat::total_ram_gb());
}

/// Pinga by jmxzvk: what `JOGAR-6800XT.cmd` added to the Sherex configuration, the version played
/// and approved on an RX 6800 XT (16 GB) with 16 GB of RAM, for the PCs it was chosen for:
/// - a card of 14 GB or more: 512 MB of kept mip textures on the card (256 above), where the
///   approved session's card peaked at 12.0 of 15.6 GB;
/// - a PC of up to 16 GB of RAM (17 GiB counted, Windows reports a little under 16): the
///   DirectStorage cache on the disk only, not copied into RAM (~1.2 GB of RAM back), 64 MB of
///   streaming memory kept (the Sherex readme's value for 16 GB) and 4 pipeline workers.
///
/// The last three stay the player's to override (they are not the launcher's own keys): one set
/// in Windows' environment passes through unchanged.
///
/// Pinga 1.1 (more speed than the approved version): on a card of 14 GB or more, VODKA's
/// `LARP_PLACE_MOVE` too (read-only data the card read in the last frames, spilled to the PC's
/// memory, moved back onto the card: up to 64 MB a frame, only into the room under the card's
/// placement line). The Sherex configuration has it off only because the RX 6600 it was tested
/// on had it off; `LARP_PLACE_MOVE=0` in the player's environment turns it off again.
fn pinga_env(child: &mut Command, vram: usize, ram_gb: f64) {
    for (key, value) in pinga_values(vram, ram_gb, |key| std::env::var_os(key).is_some()) {
        child.env(key, value);
    }
    // A launcher key (cleared before a launch, set to 0 by `sherex_amd_env`): the player's own
    // value is put back.
    for key in PINGA_PLAYER_LAUNCHER_KEYS {
        if let Some(value) = std::env::var_os(key) {
            child.env(key, value);
        }
    }
}

/// Pinga 1.2: the shader preparation (the game closed, the RAM free) compiles with 8 pipeline
/// workers, the engine's own ceiling on an AMD host (amdxc64 crashed with more at once, larp
/// #208), not the 4 the 16 GB profile keeps for play: about twice as fast after a translator
/// change. The engine's memory watch still slows the workers when RAM runs low; a player's own
/// `LARP_PIPELINE_WORKERS` wins.
fn pinga_prepare_env(child: &mut Command, set_by_player: impl Fn(&str) -> bool) {
    if let Some((key, value)) = pinga_prepare_values(set_by_player) {
        child.env(key, value);
    }
}

fn pinga_prepare_values(set_by_player: impl Fn(&str) -> bool) -> Option<(&'static str, &'static str)> {
    (!set_by_player("LARP_PIPELINE_WORKERS")).then_some(("LARP_PIPELINE_WORKERS", "8"))
}

/// Pinga: launcher keys of the profile the player's environment still decides.
const PINGA_PLAYER_LAUNCHER_KEYS: &[&str] = &["LARP_PLACE_MOVE"];

/// Pinga: the profile's keys that stay the player's (not cleared before a launch, see
/// [`is_managed_larp_env`]): Pinga sets them only when the player's environment has none.
const PINGA_PLAYER_KEYS: &[&str] = &["LARP_DSTORAGE_RAM_MB", "LARP_ARENA_KEEP", "LARP_PIPELINE_WORKERS"];

/// [`pinga_env`]'s variables for a card of `vram` bytes and `ram_gb` GiB of RAM; `set_by_player`
/// says whether the player's own environment already has one.
fn pinga_values(vram: usize, ram_gb: f64, set_by_player: impl Fn(&str) -> bool) -> Vec<(&'static str, &'static str)> {
    let mut values = Vec::new();
    if vram >= 14 << 30 {
        // Pinga 1.4.3: back to 512 MB of kept mip textures (the approved profile's). 1.4.2 had
        // 1536 MB after the 1.4.1 session's churn (16 to 27 GB of kept textures dropped every 10
        // minutes), but the frame rate did not move with it: 29.0 fps (median of the world's 5 s
        // windows) at 512 MB on 13/12, 29.0 and 29.9 at 1536 MB on 14/12, and 29.3 with the
        // Pinga V3's 1536 + 512 MB on 14/12, at 13.0 GB in use. The card's memory came down
        // about 1 GB each step back, which is what the player saw.
        values.push(("LARP_KEPT_MIPS_MB", "512"));
        if !set_by_player("LARP_PLACE_MOVE") {
            values.push(("LARP_PLACE_MOVE", "1"));
        }
    }
    if ram_gb > 0.0 && ram_gb <= 17.0 {
        for (key, value) in [("LARP_DSTORAGE_RAM_MB", "0"), ("LARP_ARENA_KEEP", "64"), ("LARP_PIPELINE_WORKERS", "4")] {
            debug_assert!(PINGA_PLAYER_KEYS.contains(&key));
            if !set_by_player(key) {
                values.push((key, value));
            }
        }
    }
    values
}

/// Sherex AMD: `SCAN <done>/<total>`, the bytes of game files read before the count.
fn scan(text: &str) -> Option<(u64, u64)> {
    let (done, total) = text.trim().strip_prefix("SCAN ")?.split_whitespace().next()?.split_once('/')?;
    let (done, total): (u64, u64) = (done.parse().ok()?, total.parse().ok()?);
    (total > 0).then_some((done.min(total), total))
}

/// Sherex AMD: `PIPELINES <made>/<of>`, the game's pipelines made after its shaders.
fn pipelines(text: &str) -> Option<(u64, u64)> {
    let (done, total) = text.trim().strip_prefix("PIPELINES ")?.split_whitespace().next()?.split_once('/')?;
    let (done, total): (u64, u64) = (done.parse().ok()?, total.parse().ok()?);
    (total > 0).then_some((done.min(total), total))
}

fn progress(text: &str) -> Option<(u64, u64)> {
    let text = text.trim();
    if let Some(rest) = text.strip_prefix("PROGRESS ") {
        let (done, total) = rest.split_whitespace().next()?.split_once('/')?;
        let (done, total): (u64, u64) = (done.parse().ok()?, total.parse().ok()?);
        return (total > 0).then_some((done.min(total), total));
    }
    if let Some(rest) = text.strip_prefix("programs ") {
        let (done, total) = rest.trim().split_once(" translated of ")?;
        let (done, total): (u64, u64) = (
            done.parse().ok()?,
            total.split_whitespace().next()?.parse().ok()?,
        );
        return (total > 0).then_some((done.min(total), total));
    }
    None
}

fn read_lines(stream: impl Read, source: &'static str, output: mpsc::Sender<Line>) {
    let mut reader = BufReader::new(stream);
    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        match reader.read_until(b'\n', &mut bytes) {
            Ok(0) => break,
            Ok(_) => {
                let text = String::from_utf8_lossy(&bytes)
                    .trim_end_matches(['\n', '\r'])
                    .to_owned();
                if output.send(Line { source, text }).is_err() {
                    break;
                }
            }
            Err(error) => {
                let _ = output.send(Line {
                    source,
                    text: format!("Reading process output: {error}"),
                });
                break;
            }
        }
    }
}

struct RunReport {
    exit: ExitStatus,
    unknown_prepare: bool,
    compatibility_mode: bool,
    /// The first Rust panic VODKA printed (`panicked at <file>:<line>`), if any.
    panic: Option<String>,
    /// VODKA's own crash report lines (`larp: unhandled exception …` and the
    /// `title said:` lines after it), when the run ended on a fault.
    fault: Vec<String>,
}

struct Output {
    app: AppHandle,
    log: File,
    /// Sherex AMD: this session's own log (`logshare`).
    session: Option<File>,
    status: Status,
}

impl Output {
    fn message(&mut self, message: impl Into<String>) {
        self.status.message = message.into();
        let _ = self.app.emit("process-status", &self.status);
    }

    fn lines(&mut self, lines: &[Line]) {
        for line in lines {
            let _ = writeln!(self.log, "[{}] {}", line.source, line.text);
            if let Some(session) = self.session.as_mut() {
                let _ = writeln!(session, "[{}] {}", line.source, line.text);
            }
        }
        let _ = self.app.emit("process-log", lines);
    }

    fn note(&mut self, text: impl Into<String>) {
        self.lines(&[Line {
            source: "launcher",
            text: text.into(),
        }]);
    }
}

impl Runner {
    pub fn busy(&self) -> bool {
        self.active.lock().unwrap().kind.is_some()
    }

    pub fn stop(&self) -> Result<()> {
        let mut active = self.active.lock().unwrap();
        if active.kind.is_some() {
            active.cancelled = true;
            if let Some(child) = active.child.as_mut()
                && child.try_wait()?.is_none()
            {
                child.kill().context("Stopping PingaMotor.exe")?;
            }
        }
        Ok(())
    }

    pub fn start(
        &self,
        app: AppHandle,
        base: &Path,
        config: Config,
        kind: Kind,
        changes: Values,
        lang: Option<&str>,
    ) -> Result<()> {
        let mut active = self.active.lock().unwrap();
        ensure!(active.kind.is_none(), "An operation is already running");
        config.validate()?;
        let root = runtime_dir(&config.paths.larp_exe)?;
        let mut first = prepare_command(&config, &root, kind)?;
        // Sherex AMD: the settings menu over the game (F10) speaks the launcher's language.
        if let Some(lang) = lang.and_then(menu_lang) {
            first.env("LARP_MENU_LANG", lang);
        }
        if kind == Kind::Play {
            settings::save(&config.paths.data_dir, &changes)?;
        }
        let logs = base.join("logs");
        fs::create_dir_all(&logs)?;
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(logs.join("launcher.log"))?;
        let what = match kind {
            Kind::Play => "jogo",
            Kind::Shaders => "shaders",
            Kind::Profile => "perfil",
        };
        let (session_path, session) = crate::logshare::begin(&logs, what).unzip();
        let base = base.to_owned();
        let mut output = Output {
            app,
            log,
            session,
            status: Status {
                kind,
                active: true,
                message: String::new(),
                done: None,
                total: None,
                scanned: None,
                scan_total: None,
                pipelines: None,
                pipelines_total: None,
                failed: false,
            },
        };
        *active = Active {
            kind: Some(kind),
            child: None,
            cancelled: false,
        };
        drop(active);
        let runner = self.clone();
        output.message(format!("Starting {}", kind.label()));
        let started = Instant::now();
        // Pinga: presença no Discord enquanto o jogo roda (opção do launcher).
        let presence = kind == Kind::Play && config.launch.discord_presence;
        if presence {
            crate::discord::start();
        }
        thread::spawn(move || {
            output.note(format!(
                "{} • {}",
                kind.label(),
                config.paths.larp_exe.display()
            ));
            let result = runner.run(first, &config, &root, &mut output);
            let mut active = runner.active.lock().unwrap();
            if kind == Kind::Shaders
                && !active.cancelled
                && result.as_ref().is_ok_and(|r| r.exit.success() && !r.compatibility_mode)
            {
                mark_shaders_prepared(&config, &root);
            }
            output.status.active = false;
            if presence {
                crate::discord::stop();
            }
            // Pinga 1.4.5: horas jogadas e a última sessão (`playtime`), antes do aviso de fim.
            if kind == Kind::Play {
                crate::playtime::record(&base, started.elapsed());
            }
            let code = result.as_ref().ok().and_then(|report| report.exit.code());
            let message = if active.cancelled {
                if kind == Kind::Play {
                    "Game stopped".into()
                } else {
                    "Operation canceled".into()
                }
            } else {
                match result {
                    Ok(report) if report.exit.success() && report.compatibility_mode => {
                        "Shader translation finished in compatibility mode".into()
                    }
                    Ok(report) if report.exit.success() => format!("{} finished", kind.label()),
                    Ok(report) if kind == Kind::Profile && report.exit.code() == Some(3) => {
                        "NVIDIA shader profile needs no changes".into()
                    }
                    Ok(report) => {
                        output.status.failed = true;
                        if kind == Kind::Profile && report.exit.code() == Some(2) {
                            "NVIDIA shader profile requires administrator rights".into()
                        } else {
                            diagnose_exit(kind, &report, &root, &config.paths.data_dir)
                        }
                    }
                    Err(error) => {
                        output.status.failed = true;
                        format!("{error:#}")
                    }
                }
            };
            output.note(&message);
            // Sherex AMD: the session's log, closed, goes to the developer (where sharing is on).
            drop(output.session.take());
            // Sherex AMD: a game or preparation that ended on an error leaves a crash report
            // (`crashreport`), and the console shows it.
            if output.status.failed && kind != Kind::Profile {
                let crash_tail = read_recent_crash_tail(&root, &config.paths.data_dir);
                let crash = crate::crashreport::Crash {
                    what: kind.label(),
                    game: kind == Kind::Play,
                    message: &message,
                    code,
                    ran: started.elapsed(),
                    crash_tail: &crash_tail,
                };
                if let Some(lines) = crate::crashreport::write(&base, session_path.as_deref(), &crash) {
                    let lines: Vec<Line> = lines.into_iter().map(|text| Line { source: "launcher", text }).collect();
                    output.lines(&lines);
                }
            }
            if let Some(path) = session_path
                && kind != Kind::Profile
            {
                crate::logshare::share(
                    base,
                    config.launch.share_logs,
                    path,
                    kind.label().to_owned(),
                    message.clone(),
                    output.status.failed,
                );
            }
            output.message(message);
            *active = Active::default();
        });
        Ok(())
    }

    fn run(
        &self,
        mut first: Command,
        config: &Config,
        root: &Path,
        output: &mut Output,
    ) -> Result<RunReport> {
        let kind = output.status.kind;
        match kind {
            Kind::Play => {
                warn_foreign_shaders(config, root, output);
                ensure_nvprofile(&config.paths.larp_exe, root, output);
            }
            Kind::Shaders => {
                warn_foreign_shaders(config, root, output);
                first
                    .arg("prepare-shaders")
                    .arg(&config.paths.game_dir)
                    .arg("--pipelines");
            }
            Kind::Profile => {
                first.arg("nvprofile");
            }
        };
        let report = self.execute(first, output)?;
        if kind == Kind::Profile
            && report.exit.code() == Some(2)
            && !self.active.lock().unwrap().cancelled
        {
            output.message("Applying NVIDIA shader profile (UAC prompt)…");
            if run_nvprofile_elevated(&config.paths.larp_exe, root) {
                let mut recheck = prepare_command(config, root, kind)?;
                recheck.arg("nvprofile");
                return self.execute(recheck, output);
            }
        }
        if kind == Kind::Shaders
            && !report.exit.success()
            && report.unknown_prepare
            && !self.active.lock().unwrap().cancelled
        {
            output.status.done = None;
            output.status.total = None;
            output.status.scanned = None;
            output.status.scan_total = None;
            output.status.pipelines = None;
            output.status.pipelines_total = None;
            output.message("Translating shaders in compatibility mode");
            output.note("This Pinga build uses translate --pipelines. Compatibility mode reports shader and pipeline results, and may leave the gameplay cache unchanged.");
            let mut fallback = prepare_command(config, root, kind)?;
            fallback
                .arg("translate")
                .arg(&config.paths.game_dir)
                .arg("--pipelines");
            let mut report = self.execute(fallback, output)?;
            report.compatibility_mode = true;
            return Ok(report);
        }
        Ok(report)
    }

    fn execute(&self, mut command: Command, output: &mut Output) -> Result<RunReport> {
        let mut active = self.active.lock().unwrap();
        ensure!(!active.cancelled, "Operation canceled");
        let mut child = command.spawn().context("Starting PingaMotor.exe")?;
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        active.child = Some(child);
        drop(active);

        if output.status.kind == Kind::Play {
            output.message("Game running");
        } else if output.status.kind == Kind::Profile {
            output.message("Applying NVIDIA shader profile");
        } else if !output.status.message.starts_with("Translating") {
            output.message("Preparing shaders");
        }
        let (send, receive) = mpsc::channel();
        let error_send = send.clone();
        thread::spawn(move || read_lines(stdout, "stdout", send));
        thread::spawn(move || read_lines(stderr, "stderr", error_send));
        let mut unknown_prepare = false;
        let mut panic: Option<String> = None;
        let mut fault: Vec<String> = Vec::new();
        let mut exit = None;
        let mut disconnected = false;
        let mut exited_at = None;
        while exit.is_none() || !disconnected {
            let mut lines = Vec::new();
            match receive.recv_timeout(Duration::from_millis(60)) {
                Ok(line) => lines.push(line),
                Err(mpsc::RecvTimeoutError::Disconnected) => disconnected = true,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            for _ in 0..255 {
                match receive.try_recv() {
                    Ok(line) => lines.push(line),
                    Err(mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                }
            }
            let mut update = None;
            for line in &lines {
                let lower = line.text.to_ascii_lowercase();
                if panic.is_none()
                    && let Some(at) = lower.find("panicked at ")
                {
                    panic = Some(line.text[at..].trim().to_owned());
                }
                if (fault.is_empty()
                    && (lower.contains("pinga: unhandled exception") || lower.contains("larp: unhandled exception")))
                    || (!fault.is_empty() && fault.len() < 4 && lower.trim_start().starts_with("title said:"))
                {
                    fault.push(crate::crashreport::strip_prefix(line.text.trim()).to_owned());
                }
                unknown_prepare |= lower.contains("prepare-shaders")
                    && (lower.contains("unrecognized subcommand")
                        || lower.contains("unknown command")
                        || lower.contains("unexpected argument")
                        || lower.contains("unknown subcommand"));
                if output.status.kind == Kind::Shaders {
                    if let Some((done, total)) = scan(&line.text) {
                        output.status.scanned = Some(done);
                        output.status.scan_total = Some(total);
                        update = Some(line.text.clone());
                    } else if let Some((done, total)) = pipelines(&line.text) {
                        output.status.pipelines = Some(done);
                        output.status.pipelines_total = Some(total);
                        update = Some(line.text.clone());
                    } else if let Some((done, total)) = progress(&line.text) {
                        output.status.done = Some(done);
                        output.status.total = Some(total);
                        update = Some(line.text.clone());
                    } else if lower.starts_with("containers ") || lower.starts_with("programs ") {
                        update = Some(line.text.clone());
                    }
                }
            }
            if !lines.is_empty() {
                output.lines(&lines);
            }
            if let Some(message) = update {
                output.message(message);
            }
            if exit.is_none() {
                exit = self
                    .active
                    .lock()
                    .unwrap()
                    .child
                    .as_mut()
                    .unwrap()
                    .try_wait()?;
                if exit.is_some() {
                    exited_at = Some(Instant::now());
                }
            }
            if exited_at.is_some_and(|time| time.elapsed() > Duration::from_secs(1)) {
                break;
            }
            if disconnected && exit.is_none() {
                thread::sleep(Duration::from_millis(60));
            }
        }
        self.active.lock().unwrap().child = None;
        Ok(RunReport {
            exit: exit.unwrap(),
            unknown_prepare,
            compatibility_mode: false,
            panic,
            fault,
        })
    }
}

fn read_recent_crash_tail(root: &Path, data_dir: &Path) -> String {
    let mut candidates = Vec::new();
    if !data_dir.as_os_str().is_empty() {
        candidates.push(data_dir.join("7952987A").join("crashes.log"));
    }
    if let Ok(default_dir) = config::data_dir(root) {
        candidates.push(default_dir.join("7952987A").join("crashes.log"));
    }
    let Some(path) = candidates.into_iter().find(|p| p.is_file()) else {
        return String::new();
    };
    let Ok(meta) = fs::metadata(&path) else {
        return String::new();
    };
    if let Ok(modified) = meta.modified()
        && modified.elapsed().is_ok_and(|age| age > Duration::from_secs(120))
    {
        return String::new();
    }
    let Ok(text) = fs::read_to_string(&path) else {
        return String::new();
    };
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(24);
    lines[start..].join("\n")
}

fn diagnose_exit(kind: Kind, report: &RunReport, root: &Path, data_dir: &Path) -> String {
    if let Some(panic) = &report.panic {
        return diagnose_panic(kind, report.exit.code(), panic);
    }
    let mut tail = read_recent_crash_tail(root, data_dir);
    for line in &report.fault {
        tail.push('\n');
        tail.push_str(line);
    }
    diagnose_exit_code(kind, report.exit.code(), &tail)
}

/// VODKA stopped on an internal error of its own (a Rust panic). Those also
/// end with 0xC0000409 (a panic on a thread that cannot unwind) or exit code
/// 101, which must not be reported as a VRAM, pagefile or GPU problem.
fn diagnose_panic(kind: Kind, code: Option<i32>, panic: &str) -> String {
    let code = code.map(|raw| format!(" ({:#010x})", raw as u32)).unwrap_or_default();
    let mut at: String = panic.chars().take(160).collect();
    if at.len() < panic.len() {
        at.push('…');
    }
    format!(
        "{} stopped on an internal Pinga error{code}: {at}. Update Pinga to the latest version; if it still happens, report it on GitHub with your logs (Console → Open Logs Folder).",
        kind.label()
    )
}

fn diagnose_exit_code(kind: Kind, code: Option<i32>, crash_tail: &str) -> String {
    let Some(raw) = code else {
        return format!("{} ended unexpectedly", kind.label());
    };
    let hex = raw as u32;
    let lower = crash_tail.to_ascii_lowercase();
    if lower.contains("os error 1455")
        || lower.contains("paging file is too small")
        || lower.contains("llvm error: out of memory")
    {
        return "Windows ran out of virtual memory / pagefile (os error 1455): Your Windows commit limit was exhausted. Set Windows pagefile to System Managed in PC Setup (with 20+ GB free on your Windows drive), close heavy background apps, and restart Windows.".into();
    }
    // Sherex AMD: a card or driver without what the engine's barriers need (D3D12 enhanced
    // barriers): older AMD cards on the legacy driver (RX 400/500, Vega).
    if lower.contains("enhanced barriers") {
        return "Your card or its driver has no DirectX 12 enhanced barriers, which Sherex needs: update the AMD Adrenalin driver. Older cards (RX 400/500, Vega) may not have them on their driver yet; Sherex RDNA (Versions) is the version for them, in test.".into();
    }
    match hex {
        0xC000_0005 if kind == Kind::Shaders => {
            "Shader preparation crashed (0xC0000005). Click Prepare Shaders again: finished shaders are kept, so it continues where it stopped. If it keeps crashing, update your GPU driver, set your Windows pagefile to System Managed, and close other heavy apps.".into()
        }
        0xC000_0005 => {
            if lower.contains("+0x2215c35") || lower.contains("+0x23cf683") {
                "30-Second Hang Watchdog (0xC0000005): A game frame or shader/pipeline compile stalled for over 30s. Click Play again — compiled shaders are already saved. If it happens mid-game, close heavy background apps and check crashes.log.".into()
            } else if lower.contains("amdxc64.dll") {
                "Crash (0xC0000005 in AMD shader compiler): Update your AMD Radeon driver, delete the cache folder, and try Series S.".into()
            } else if lower.contains("nvwgf2umx.dll") || lower.contains("sl.interposer") || lower.contains("mfgunlocker") {
                "Crash (0xC0000005 in NVIDIA / Frame Gen driver): Try turning off Built-in MFG-Unlocker or Frame Generation, and update your NVIDIA driver.".into()
            } else if lower.contains("larp-image-") {
                "Crash (0xC0000005 inside game code): Check that your Windows pagefile is System Managed (at least 2x RAM) and verify your game .rpf files are not corrupted.".into()
            } else {
                "Crash (0xC0000005 access violation): Try disabling Built-in MFG-Unlocker in Settings -> Upscaling, ensure Windows pagefile is System Managed, and check crashes.log in Open Logs Folder.".into()
            }
        }
        0x887A_0005 | 0x887A_0006 => {
            "GPU Driver Reset / Device Removed (0x887A0005): On NVIDIA, run Apply NVIDIA Profile in Settings -> Advanced (sets 2 GB shader heap). On 8 GB GPUs, use Series S and close browsers/overlays.".into()
        }
        0xC000_0409 => {
            "Out of VRAM / Pagefile or Integrated GPU selected (0xC0000409): Set PingaMotor.exe to High Performance GPU in Windows Graphics Settings, use Series S, and ensure Windows Virtual Memory (pagefile) is System Managed.".into()
        }
        0x8000_0003 => {
            if lower.contains("+0x3e42541") {
                "Game Assertion (0x80000003): Missing data\\ttdb\\graphics\\ttdb_graphics.ttpf in your game folder. Re-verify your game dump.".into()
            } else if lower.contains("+0x2237178") || lower.contains("+0x2237320") {
                "Game Assertion (0x80000003): Missing or corrupted appdata0.rpf. Ensure game_scarlett_master.exe is in the same folder as your .rpf files.".into()
            } else if lower.contains("+0x2219650") {
                "Game Assertion (0x80000003): Series S does not support Native/DLAA upscaler mode. Set Upscaler Mode to Quality or Performance.".into()
            } else if lower.contains("+0x1ce6e13") || lower.contains("+0x29defb1") {
                "Game Assertion (0x80000003): Corrupted or truncated .rpf archive in your game folder. Re-copy your game files.".into()
            } else if lower.contains("+0x19f4f58") {
                "Game Assertion (0x80000003): Windows ran out of memory while the game was starting (its pagefile was full). Set the Windows pagefile to System Managed in PC Setup (with 20+ GB free on that drive), close browsers and heavy apps, then click Play again. Your game files are fine.".into()
            } else if lower.contains("+0x2215c35") || lower.contains("+0x23cf683") {
                "30-Second Hang Watchdog (0x80000003): First-time shader/pipeline compile took over 30s. Simply click Play again — compiled shaders are already saved!".into()
            } else {
                "Game Assertion / Breakpoint (0x80000003): Check data\\7952987A\\crashes.log for the +0x offset, or verify your game files.".into()
            }
        }
        0xE06D_7363 => diagnose_cpp_exception(kind, crash_tail),
        78 => {
            "Unsupported GPU (exit 78): Your GPU does not support DirectX 12 Hardware Ray Tracing (DXR), which GTA VI requires (RTX 20-series / RX 6000-series or newer).".into()
        }
        _ => format!("{} ended with exit code {raw} ({hex:#010x})", kind.label()),
    }
}

/// An unhandled C++ exception (0xE06D7363): thrown by the game or by a graphics
/// component (driver, Streamline, frame generation). VODKA's crash line names
/// what was thrown; it is shown, with a hint for the causes it points to.
fn diagnose_cpp_exception(kind: Kind, crash_tail: &str) -> String {
    let lower = crash_tail.to_ascii_lowercase();
    let thrown = crash_tail
        .lines()
        .find(|l| l.contains("0xe06d7363") || l.contains("0xE06D7363"))
        .and_then(|l| l.split_once("(C++ "))
        .map(|(_, rest)| rest.trim_end_matches(')').trim_end_matches(" thrown").to_owned());
    let said = crash_tail
        .lines()
        .filter_map(|l| l.trim().strip_prefix("title said:"))
        .map(str::trim)
        .find(|l| !l.is_empty());
    let mut message = format!(
        "{} stopped on an error the game or a graphics component did not handle (0xE06D7363)",
        kind.label()
    );
    if let Some(said) = said {
        let said: String = said.chars().take(140).collect();
        message.push_str(&format!(": the game said \"{said}\""));
    } else if let Some(thrown) = thrown {
        message.push_str(&format!(" ({thrown})"));
    }
    message.push_str(". ");
    let hint = if lower.contains("887a0005") || lower.contains("887a0006") || lower.contains("887a0007") {
        "The GPU driver reset: run Apply NVIDIA Profile in Settings -> Advanced, use Series S on 8 GB cards, and close browsers and overlays."
    } else if lower.contains("d3d12 xdxr error") || lower.contains("887e0003") {
        "D3D12 / Agility SDK initialization failed: open Runtimes -> verify Direct3D 12 Agility SDK, set PingaMotor.exe to High Performance NVIDIA GPU in Windows Graphics Settings, and close overlays (RivaTuner/MSI Afterburner)."
    } else if lower.contains("8007000e") || lower.contains("bad_alloc") || lower.contains("out of memory") {
        "Windows ran out of memory: set your pagefile to System Managed and close other heavy apps."
    } else if lower.contains("sl.") || lower.contains("mfgunlocker") || lower.contains("nvngx") {
        "It came from DLSS / Frame Generation: turn off Built-in MFG-Unlocker or Frame Generation and update your NVIDIA driver."
    } else {
        "Update your GPU driver, try with Frame Generation and Built-in MFG-Unlocker off, and click Play again. If it keeps happening, report it on GitHub with your logs (Console -> Open Logs Folder)."
    };
    message.push_str(hint);
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shaders_mark_follows_the_install_and_the_game() {
        let dir = tempfile::tempdir().unwrap();
        let install = dir.path().join("Sherex");
        let game = dir.path().join("Jogo");
        fs::create_dir_all(install.join("shader-replace-amd-wide")).unwrap();
        fs::create_dir_all(&game).unwrap();
        fs::write(install.join("PingaMotor.exe"), b"core").unwrap();
        fs::write(install.join("shader-replace-amd-wide").join("a.compute.dxil"), b"s").unwrap();
        fs::write(game.join(GAME_EXE), b"game").unwrap();
        let mut config = Config::initial(dir.path());
        config.paths.larp_exe = install.join("PingaMotor.exe");
        config.paths.game_dir = game.clone();
        config.paths.cache_dir = dir.path().join("cache");
        config.paths.shader_replace = PathBuf::new();

        assert!(!shaders_prepared(&config), "nothing prepared yet");
        mark_shaders_prepared(&config, &install);
        assert!(shaders_prepared(&config));

        // A new game executable (a game update) asks for a new preparation.
        fs::write(game.join(GAME_EXE), b"game v2").unwrap();
        assert!(!shaders_prepared(&config));
        mark_shaders_prepared(&config, &install);
        assert!(shaders_prepared(&config));

        // So does a new AMD shader set (a Sherex update).
        fs::write(install.join("shader-replace-amd-wide").join("b.compute.dxil"), b"t").unwrap();
        assert!(!shaders_prepared(&config));
    }

    #[test]
    fn cpp_exceptions_show_what_was_thrown() {
        let tail = "unhandled exception 0xe06d7363 at KERNELBASE.dll+0xc569a (C++ .J = 0x887e0003 thrown)\ntitle said: D3D12 XDXR Error:";
        let message = diagnose_exit_code(Kind::Play, Some(0xE06D_7363_u32 as i32), tail);
        assert!(message.contains("0xE06D7363"), "{message}");
        assert!(message.contains("D3D12 XDXR Error:"), "{message}");
        let message = diagnose_exit_code(Kind::Play, Some(0xE06D_7363_u32 as i32), "");
        assert!(message.contains("Update your GPU driver"), "{message}");
        assert!(!message.contains("exit code"), "{message}");
    }

    #[test]
    fn shader_prepare_crashes_get_their_own_advice() {
        let message = diagnose_exit_code(Kind::Shaders, Some(0xC000_0005_u32 as i32), "");
        assert!(message.contains("Prepare Shaders again"), "{message}");
        assert!(!message.contains("MFG"), "{message}");
    }

    #[test]
    fn panics_are_not_reported_as_vram_problems() {
        let text = diagnose_panic(
            Kind::Shaders,
            Some(101),
            "panicked at crates\\larp-shader\\src\\emit\\bitcode\\opt.rs:4211:27:",
        );
        assert!(text.contains("internal Pinga error (0x00000065)"));
        assert!(text.contains("opt.rs:4211"));
        assert!(!text.contains("VRAM"));
    }

    #[test]
    fn shader_progress_accepts_both_cli_formats() {
        assert_eq!(progress("PROGRESS 4/12 compiling"), Some((4, 12)));
        assert_eq!(
            progress("programs     59 translated of 60 (600 IR instructions)"),
            Some((59, 60))
        );
        assert_eq!(progress("PROGRESS 0/0"), None);
        assert_eq!(scan("SCAN 512/2048"), Some((512, 2048)));
        assert_eq!(scan("SCAN 0/0"), None);
        assert_eq!(progress("SCAN 512/2048"), None);
        assert_eq!(pipelines("PIPELINES 36576/96230"), Some((36576, 96230)));
        assert_eq!(progress("PIPELINES 36576/96230"), None);
        assert_eq!(pipelines("PIPELINES 0/0"), None);
        assert_eq!(progress("containers   10 (1 duplicates skipped)"), None);
    }

    #[test]
    fn play_sets_dlss_int8_environment_only_when_enabled() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("launcher");
        // Sherex AMD: the AMD replacement shaders' folder a launch needs beside PingaMotor.exe.
        fs::create_dir_all(root.join("shader-replace-amd-wide")).unwrap();
        let game = temp.path().join("game");
        let runtime = game.join("bin").join("dlss-int8");
        fs::create_dir_all(&runtime).unwrap();
        fs::write(runtime.join("dlssg_sm86.dll"), b"marker").unwrap();
        fs::write(game.join(GAME_EXE), b"exe").unwrap();
        let mut config = Config {
            paths: config::Paths {
                game_dir: game,
                larp_exe: root.join("PingaMotor.exe"),
                data_dir: temp.path().join("data"),
                cache_dir: temp.path().join("cache"),
                ..Default::default()
            },
            ..Default::default()
        };

        let child = prepare_command(&config, &root, Kind::Play).unwrap();
        assert!(child.get_envs().all(|(key, value)| {
            !key.to_string_lossy().starts_with("LARP_DLSS_INT8") || value.is_none()
        }));

        config.launch.dlss_int8 = "m-int8".into();
        let child = prepare_command(&config, &root, Kind::Play).unwrap();
        let env: std::collections::HashMap<_, _> = child.get_envs().collect();
        assert_eq!(
            env[std::ffi::OsStr::new("LARP_DLSS_INT8")],
            Some(std::ffi::OsStr::new("m-int8"))
        );
        assert_eq!(
            env[std::ffi::OsStr::new("LARP_DLSS_INT8_DIR")],
            Some(runtime.as_os_str())
        );
    }

    #[test]
    fn mfg_first_launch_menu_is_marked_seen() {
        assert_eq!(mfg_menu_marked_seen("").unwrap(), "[Overlay]\r\nFirstLaunchMenuShown=1\r\n");
        assert_eq!(
            mfg_menu_marked_seen("[Overlay]\nLayoutScale=1.5\n[Diagnostics]\nLogging=0\n").unwrap(),
            "[Overlay]\r\nLayoutScale=1.5\r\nFirstLaunchMenuShown=1\r\n[Diagnostics]\r\nLogging=0\r\n"
        );
        assert_eq!(
            mfg_menu_marked_seen("[Overlay]\r\nFirstLaunchMenuShown=0\r\n").unwrap(),
            "[Overlay]\r\nFirstLaunchMenuShown=1\r\n"
        );
        assert_eq!(mfg_menu_marked_seen("[overlay]\nFirstLaunchMenuShown = 1\n"), None);
        assert_eq!(
            mfg_menu_marked_seen("[Diagnostics]\nLogging=0").unwrap(),
            "[Diagnostics]\r\nLogging=0\r\n\r\n[Overlay]\r\nFirstLaunchMenuShown=1\r\n"
        );
    }

    #[test]
    fn mfg_unlocker_auto_resolves_and_requires_streamline() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("bin");
        let game = temp.path().join("game");
        let mfg = root.join("mfg").join("MFGUnlocker.dll");
        fs::create_dir_all(mfg.parent().unwrap()).unwrap();
        fs::write(&mfg, b"dll").unwrap();

        let mut launch = config::LaunchOptions::default();
        // Sherex AMD: the MFG-Unlocker (NVIDIA frame generation) is off by default on AMD; the
        // resolver is checked as VODKA's default (on) has it.
        assert!(!launch.use_mfg_unlocker);
        launch.use_mfg_unlocker = true;
        assert_eq!(
            resolve_mfg_unlocker(&root, &game, &launch, false).unwrap(),
            None
        );
        assert_eq!(
            resolve_mfg_unlocker(&root, &game, &launch, true).unwrap(),
            Some(mfg.clone())
        );

        launch.use_mfg_unlocker = false;
        assert_eq!(
            resolve_mfg_unlocker(&root, &game, &launch, true).unwrap(),
            None
        );
    }

    /// Every `"LARP_*"` key literal in `prepare_command`'s source, so a key added there later
    /// without adding it to [`MANAGED_LARP_ENV_KEYS`] fails this test.
    fn prepare_command_literal_keys() -> Vec<String> {
        let source = include_str!("process.rs");
        let start = source.find("fn prepare_command(").expect("prepare_command in process.rs");
        // (up to its closing brace, the first line that is only `}`, whatever the line endings)
        let mut keys = Vec::new();
        let mut closed = false;
        for line in source[start..].lines() {
            if line.trim_end() == "}" {
                closed = true;
                break;
            }
            let mut rest = line;
            while let Some(at) = rest.find("\"LARP_") {
                let tail = &rest[at + 1..];
                let end = tail.find('"').expect("closing quote");
                keys.push(tail[..end].to_owned());
                rest = &tail[end + 1..];
            }
        }
        assert!(closed, "end of prepare_command");
        keys
    }

    #[test]
    fn every_key_prepare_command_sets_is_managed() {
        let literals = prepare_command_literal_keys();
        // (a sanity check that the scan found the body: these are set on every launch)
        for key in ["LARP_LOG", "LARP_GAME_DIR", "LARP_RT", "LARP_NO_TEARING", "LARP_XESS_FG", "LARP_XESS_PATH"] {
            assert!(literals.iter().any(|k| k == key), "{key} not found in prepare_command");
        }
        for key in &literals {
            assert!(is_managed_larp_env(key), "{key} is set by prepare_command but not managed");
        }
        for def in SETTINGS {
            if let Some(key) = def.env {
                assert!(is_managed_larp_env(&key.to_ascii_uppercase()), "SETTINGS env key {key} not managed");
            }
        }

        // And what a launch with every optional key turned on really sets.
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("launcher");
        // Sherex AMD: the AMD replacement shaders' folder a launch needs beside PingaMotor.exe.
        fs::create_dir_all(root.join("shader-replace-amd-wide")).unwrap();
        let game = temp.path().join("game");
        let runtime = game.join("bin").join("dlss-int8");
        fs::create_dir_all(&runtime).unwrap();
        fs::write(runtime.join("dlssg_sm86.dll"), b"marker").unwrap();
        fs::write(game.join(GAME_EXE), b"exe").unwrap();
        let mut config = Config {
            paths: config::Paths {
                game_dir: game,
                larp_exe: root.join("PingaMotor.exe"),
                data_dir: temp.path().join("data"),
                cache_dir: temp.path().join("cache"),
                ..Default::default()
            },
            ..Default::default()
        };
        let launch = &mut config.launch;
        launch.resolution = "1920x1080".into();
        launch.dlss_preset = "k".into();
        launch.dlss_int8 = "m-int8".into();
        launch.ultimate_edition = true;
        launch.allow_tearing = false;
        launch.ds_triggers = false;
        launch.ds_haptics = false;
        launch.ds_trigger_strength = "weak".into();
        launch.ds_lightbar = "off".into();
        launch.mip_bias = Some(-0.5);
        launch.dstorage_cache_gb = Some(4);
        let child = prepare_command(&config, &root, Kind::Play).unwrap();
        let set: Vec<String> = child
            .get_envs()
            .filter(|(_, value)| value.is_some())
            .map(|(key, _)| key.to_string_lossy().to_ascii_uppercase())
            .filter(|key| key.starts_with("LARP_"))
            .collect();
        for key in ["LARP_RESOLUTION", "LARP_NO_TEARING", "LARP_MIP_BIAS", "LARP_DSTORAGE_CACHE_GB"] {
            assert!(set.iter().any(|k| k == key), "{key} not set by the test launch");
        }
        for key in &set {
            // (Pinga: the profile's player keys are set only when the player has none of their own)
            assert!(
                is_managed_larp_env(key) || PINGA_PLAYER_KEYS.contains(&key.as_str()),
                "{key} is set by prepare_command but not managed"
            );
        }
    }

    #[test]
    fn the_menu_takes_the_launchers_language() {
        assert_eq!(menu_lang("pt"), Some("pt"));
        assert_eq!(menu_lang(" pt-BR "), Some("pt"));
        assert_eq!(menu_lang("en"), Some("en"));
        assert_eq!(menu_lang("de"), None);
        assert!(is_managed_larp_env("LARP_MENU_LANG"));
    }

    #[test]
    fn pinga_takes_the_approved_6800_xt_profile() {
        let gib = 1usize << 30;
        // RX 6800 XT (16 GB) on 16 GB of RAM (Windows reports ~15.9 GiB): the approved script's values
        // (1.4.3 is back at its 512 MB of kept mip textures).
        assert_eq!(
            pinga_values(16 * gib, 15.9, |_| false),
            [
                ("LARP_KEPT_MIPS_MB", "512"),
                ("LARP_PLACE_MOVE", "1"),
                ("LARP_DSTORAGE_RAM_MB", "0"),
                ("LARP_ARENA_KEEP", "64"),
                ("LARP_PIPELINE_WORKERS", "4")
            ]
        );
        // A player's own value passes through.
        assert_eq!(
            pinga_values(16 * gib, 15.9, |key| key == "LARP_PIPELINE_WORKERS" || key == "LARP_PLACE_MOVE"),
            [("LARP_KEPT_MIPS_MB", "512"), ("LARP_DSTORAGE_RAM_MB", "0"), ("LARP_ARENA_KEEP", "64")]
        );
        // The preparation compiles with 8 workers, unless the player asked for a count.
        assert_eq!(pinga_prepare_values(|_| false), Some(("LARP_PIPELINE_WORKERS", "8")));
        assert_eq!(pinga_prepare_values(|key| key == "LARP_PIPELINE_WORKERS"), None);
        // The player's place-move value is a launcher key's: it is put back after the profile.
        assert!(is_managed_larp_env("LARP_PLACE_MOVE"));
        assert_eq!(PINGA_PLAYER_LAUNCHER_KEYS, ["LARP_PLACE_MOVE"]);
        // An 8 GB card on 32 GB of RAM, or RAM unknown: nothing of it (the Sherex configuration).
        assert!(pinga_values(8 * gib, 32.0, |_| false).is_empty());
        assert!(pinga_values(8 * gib, 0.0, |_| false).is_empty());
    }

    #[test]
    fn unmanaged_larp_overrides_pass_through() {
        // Sherex AMD: LARP_RT_FAST_TRACE and LARP_NO_MODS are set on every launch (the
        // configuration tested on AMD), so they are the launcher's there ([`SHEREX_LARP_ENV_KEYS`]).
        for key in ["LARP_PIPELINE_WORKERS", "LARP_SL_BUFFERS", "LARP_SLFG_NO_CAMERA", "LARP_SHADER_OPT", "LARP_ARENA_KEEP", "LARP_DSTORAGE_RAM_MB"] {
            assert!(!is_managed_larp_env(key), "{key} is a user override and must not be cleared");
        }
        // (a managed key matches whatever case the variable was set in)
        assert!(is_managed_larp_env("LARP_RESOLUTION"));
        assert!(is_managed_larp_env("LARP_CACHE_DIR"));
    }
}
