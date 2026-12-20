//! Personalization (Settings -> Launcher Settings -> Personalization): a wallpaper behind the
//! launcher (a picture, or a short video that loops) and a banner on the Play card.
//!
//! The player picks a file with Android's document picker (`documents::begin_into_dir`); it is
//! copied into `<home>/personalization/<slot>/`. Decoding runs on a worker thread; the drawing
//! side only asks for the current [`Lens`] each frame. The launcher draws pictures through the
//! UI atlas (a single 2048x1024 texture shared with the text), so every picture is downscaled
//! to fit: a video becomes a short, low-resolution loop of frames.
use crate::ha_launcher::client::ui_theme::{Lens, WallpaperKind};
use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant, SystemTime},
};

/// Where a picked file goes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Slot {
    Wallpaper,
    Video,
    Banner,
}

impl Slot {
    fn dir_name(self) -> &'static str {
        match self {
            Self::Wallpaper => "wallpaper",
            Self::Video => "video",
            Self::Banner => "banner",
        }
    }
    fn extensions(self) -> &'static [&'static str] {
        match self {
            Self::Wallpaper => &["png", "jpg", "jpeg", "webp", "gif"],
            Self::Banner => &[
                "png", "jpg", "jpeg", "webp", "gif", "mp4", "m4v", "mov", "webm", "mkv", "3gp",
            ],
            Self::Video => &["mp4", "m4v", "mov", "webm", "mkv", "3gp", "gif"],
        }
    }
}

/// Longest side of a still wallpaper, of one frame of a loop, and of the banner, in pixels.
const WALLPAPER_LONG_SIDE: u32 = 960;
const FRAME_LONG_SIDE: u32 = 224;
const BANNER_LONG_SIDE: u32 = 640;
const BANNER_LOOP_LONG_SIDE: u32 = 256;
/// A loop is at most this many frames, `FRAME_STEP_MS` apart (about 4.5 s of the video).
const MAX_FRAMES: usize = 30;
const FRAME_STEP_MS: u64 = 150;

struct Frames {
    frames: Vec<Lens>,
    frame_ms: u64,
}

struct Entry {
    sig: String,
    loading: bool,
    data: Option<Arc<Frames>>,
    last_check: Option<Instant>,
    /// Set when a new file replaced the old one, so the launcher frees the old pictures.
    changed: bool,
}

impl Entry {
    const fn new() -> Self {
        Self {
            sig: String::new(),
            loading: false,
            data: None,
            last_check: None,
            changed: false,
        }
    }
}

static WALLPAPER: Mutex<Entry> = Mutex::new(Entry::new());
static BANNER: Mutex<Entry> = Mutex::new(Entry::new());
static START: OnceLock<Instant> = OnceLock::new();

fn lock(entry: &'static Mutex<Entry>) -> std::sync::MutexGuard<'static, Entry> {
    entry.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn dir(home: &Path, slot: Slot) -> PathBuf {
    home.join("personalization").join(slot.dir_name())
}

fn is_media(path: &Path, slot: Slot) -> bool {
    path.is_file()
        && path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| slot.extensions().contains(&e.to_ascii_lowercase().as_str()))
            .unwrap_or(false)
}

/// The newest file in a slot's folder, with when it changed and how big it is.
fn latest(home: &Path, slot: Slot) -> Option<(PathBuf, u64, u64)> {
    let mut best: Option<(PathBuf, SystemTime, u64)> = None;
    for entry in std::fs::read_dir(dir(home, slot)).ok()?.flatten() {
        let path = entry.path();
        if !is_media(&path, slot) {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        let when = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        if best.as_ref().map_or(true, |(_, t, _)| when > *t) {
            best = Some((path, when, meta.len()));
        }
    }
    let (path, when, len) = best?;
    let secs = when
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    Some((path, secs, len))
}

/// The name of the file a slot is using, for the settings page.
pub fn current_name(home: &Path, slot: Slot) -> Option<String> {
    latest(home, slot)?
        .0
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
}

/// Opens Android's picker; the chosen file is copied into the slot's folder.
pub fn pick(home: &Path, slot: Slot) -> Result<(), String> {
    let target = dir(home, slot);
    std::fs::create_dir_all(&target).map_err(|e| e.to_string())?;
    crate::ha_launcher::documents::begin_into_dir(target)
}

/// Removes the files of a slot (the wallpaper or banner goes back to none).
pub fn clear(home: &Path, slot: Slot) {
    if let Ok(read) = std::fs::read_dir(dir(home, slot)) {
        for entry in read.flatten() {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    if slot == Slot::Video {
        let _ = std::fs::remove_dir_all(home.join("personalization").join("video-frames"));
    }
}

/// Liquid Glass Pure needs Android 11 (API 30) or newer.
pub fn pure_glass_supported() -> bool {
    android_api() >= 30
}

pub fn android_api() -> i32 {
    static API: OnceLock<i32> = OnceLock::new();
    *API.get_or_init(|| {
        crate::android::with_activity(|env, _| {
            let version = env.find_class("android/os/Build$VERSION")?;
            env.get_static_field(version, "SDK_INT", "I")?.i()
        })
        .unwrap_or(0)
    })
}

/// Called once a frame: starts loading whatever the settings ask for and drops what they no
/// longer ask for. `aspect` is the screen's width over its height.
pub fn update(home: &Path, wallpaper: WallpaperKind, banner: bool, aspect: f32) {
    START.get_or_init(Instant::now);
    let slot = match wallpaper {
        WallpaperKind::Off => None,
        WallpaperKind::Image => Some(Slot::Wallpaper),
        WallpaperKind::Video => Some(Slot::Video),
    };
    ensure(&WALLPAPER, home, slot, Some(aspect));
    ensure(&BANNER, home, banner.then_some(Slot::Banner), None);
}

fn ensure(entry: &'static Mutex<Entry>, home: &Path, slot: Option<Slot>, aspect: Option<f32>) {
    let Some(slot) = slot else {
        let mut e = lock(entry);
        if e.data.is_some() || !e.sig.is_empty() {
            e.data = None;
            e.sig.clear();
            e.changed = true;
        }
        return;
    };
    {
        let mut e = lock(entry);
        if e.loading {
            return;
        }
        let now = Instant::now();
        if e.last_check
            .is_some_and(|t| now.duration_since(t) < Duration::from_millis(800))
        {
            return;
        }
        e.last_check = Some(now);
    }
    let Some((path, secs, len)) = latest(home, slot) else {
        let mut e = lock(entry);
        if e.data.is_some() || !e.sig.is_empty() {
            e.data = None;
            e.sig.clear();
            e.changed = true;
        }
        return;
    };
    // Only the newest file is kept.
    if let Ok(read) = std::fs::read_dir(dir(home, slot)) {
        for old in read.flatten() {
            if old.path() != path && is_media(&old.path(), slot) {
                let _ = std::fs::remove_file(old.path());
            }
        }
    }
    let bucket = aspect.map_or(0, |a| (a * 20.0).round() as i32);
    let sig = format!("{:?}|{}|{}|{}|{}", slot, path.display(), secs, len, bucket);
    {
        let mut e = lock(entry);
        if e.sig == sig {
            return;
        }
        e.loading = true;
    }
    let home = home.to_path_buf();
    let spawned = std::thread::Builder::new()
        .name("Personalization load".into())
        .spawn(move || {
            let loaded = load(&home, slot, &path, &sig, aspect);
            let mut e = lock(entry);
            e.loading = false;
            e.sig = sig;
            match loaded {
                Ok(frames) => {
                    e.data = Some(Arc::new(frames));
                    e.changed = true;
                }
                Err(error) => {
                    log::warn!("Personalization: {error}");
                    e.data = None;
                    e.changed = true;
                }
            }
        });
    if spawned.is_err() {
        lock(entry).loading = false;
    }
}

/// True once after the pictures changed: the launcher then clears the UI atlas so the old
/// frames do not fill it.
pub fn take_changed() -> bool {
    let mut any = false;
    for entry in [&WALLPAPER, &BANNER] {
        let mut e = lock(entry);
        any |= std::mem::take(&mut e.changed);
    }
    any
}

fn current(entry: &'static Mutex<Entry>) -> Option<Lens> {
    let data = lock(entry).data.clone()?;
    if data.frames.len() <= 1 {
        return data.frames.first().cloned();
    }
    let elapsed = START.get().map_or(0, |s| s.elapsed().as_millis() as u64);
    let index = (elapsed / data.frame_ms.max(30)) as usize % data.frames.len();
    data.frames.get(index).cloned()
}

/// The wallpaper's picture for this moment (a loop moves on by itself).
pub fn wallpaper() -> Option<Lens> {
    current(&WALLPAPER)
}

pub fn banner() -> Option<Lens> {
    current(&BANNER)
}

pub fn wallpaper_is_loop() -> bool {
    lock(&WALLPAPER)
        .data
        .as_ref()
        .is_some_and(|d| d.frames.len() > 1)
}

pub fn is_loading() -> bool {
    lock(&WALLPAPER).loading || lock(&BANNER).loading
}

// ---- decoding ----

fn hash_of(sig: &str) -> u64 {
    let mut h = DefaultHasher::new();
    sig.hash(&mut h);
    h.finish()
}

fn load(
    home: &Path,
    slot: Slot,
    path: &Path,
    sig: &str,
    aspect: Option<f32>,
) -> Result<Frames, String> {
    let id = hash_of(sig);
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    match slot {
        Slot::Banner => {
            // A banner can be a picture or a short video / animated GIF (a low-resolution loop).
            let is_video = matches!(
                ext.as_str(),
                "mp4" | "m4v" | "mov" | "webm" | "mkv" | "3gp"
            );
            if is_video || ext == "gif" {
                let images = if is_video {
                    video_frames(home, path, id)?
                } else {
                    gif_frames(path)?
                };
                if images.is_empty() {
                    return Err("The banner video gave no frames".into());
                }
                let frames = images
                    .into_iter()
                    .enumerate()
                    .map(|(i, img)| fit(&img, None, BANNER_LOOP_LONG_SIDE, format!("bloop:{id:x}:{i}")))
                    .collect();
                return Ok(Frames {
                    frames,
                    frame_ms: FRAME_STEP_MS,
                });
            }
            let img = image::open(path).map_err(|e| e.to_string())?.to_rgba8();
            let lens = fit(&img, None, BANNER_LONG_SIDE, format!("banner:{id:x}"));
            Ok(Frames {
                frames: vec![lens],
                frame_ms: 1000,
            })
        }
        Slot::Wallpaper => {
            let img = image::open(path).map_err(|e| e.to_string())?.to_rgba8();
            let lens = fit(&img, aspect, WALLPAPER_LONG_SIDE, format!("wall:{id:x}"));
            Ok(Frames {
                frames: vec![lens],
                frame_ms: 1000,
            })
        }
        Slot::Video => {
            let images = if ext == "gif" {
                gif_frames(path)?
            } else {
                video_frames(home, path, id)?
            };
            if images.is_empty() {
                return Err("The video gave no frames".into());
            }
            let frames = images
                .into_iter()
                .enumerate()
                .map(|(i, img)| fit(&img, aspect, FRAME_LONG_SIDE, format!("loop:{id:x}:{i}")))
                .collect();
            Ok(Frames {
                frames,
                frame_ms: FRAME_STEP_MS,
            })
        }
    }
}

/// Crops the picture to `aspect` (centered; none keeps it as it is) and shrinks it so its longer
/// side is at most `long_side`.
fn fit(img: &image::RgbaImage, aspect: Option<f32>, long_side: u32, key: String) -> Lens {
    use image::imageops::{FilterType, crop_imm, resize};
    let (iw, ih) = (img.width().max(1), img.height().max(1));
    let cropped;
    let src: &image::RgbaImage = match aspect {
        Some(a) if a.is_finite() && a > 0.1 => {
            let have = iw as f32 / ih as f32;
            let (cw, ch) = if have > a {
                (((ih as f32) * a).round().max(1.0) as u32, ih)
            } else {
                (iw, ((iw as f32) / a).round().max(1.0) as u32)
            };
            let (cx, cy) = ((iw - cw.min(iw)) / 2, (ih - ch.min(ih)) / 2);
            cropped = crop_imm(img, cx, cy, cw.min(iw), ch.min(ih)).to_image();
            &cropped
        }
        _ => img,
    };
    let (sw, sh) = (src.width().max(1), src.height().max(1));
    let scale = (long_side as f32 / sw.max(sh) as f32).min(1.0);
    let (tw, th) = (
        ((sw as f32 * scale).round() as u32).max(1),
        ((sh as f32 * scale).round() as u32).max(1),
    );
    let out = if (tw, th) == (sw, sh) {
        src.clone()
    } else {
        resize(src, tw, th, FilterType::Triangle)
    };
    Lens {
        key,
        w: out.width(),
        h: out.height(),
        rgba: Arc::new(out.into_raw()),
    }
}

/// An animated GIF's frames, spread over at most `MAX_FRAMES`.
fn gif_frames(path: &Path) -> Result<Vec<image::RgbaImage>, String> {
    use image::{AnimationDecoder, codecs::gif::GifDecoder};
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let decoder = GifDecoder::new(std::io::BufReader::new(file)).map_err(|e| e.to_string())?;
    let mut all = Vec::new();
    for frame in decoder.into_frames().take(240) {
        match frame {
            Ok(f) => all.push(f.into_buffer()),
            Err(_) => break,
        }
    }
    if all.len() <= MAX_FRAMES {
        return Ok(all);
    }
    let step = all.len() as f32 / MAX_FRAMES as f32;
    Ok((0..MAX_FRAMES)
        .map(|i| all[((i as f32 * step) as usize).min(all.len() - 1)].clone())
        .collect())
}

/// A video's first seconds as pictures: Android's MediaMetadataRetriever (StarlingActivity) saves
/// them as JPEG files, which are read back here.
fn video_frames(home: &Path, path: &Path, id: u64) -> Result<Vec<image::RgbaImage>, String> {
    use jni::objects::{JObject, JValue};
    let out = home
        .join("personalization")
        .join("video-frames")
        .join(format!("{id:x}"));
    std::fs::create_dir_all(&out).map_err(|e| e.to_string())?;
    let (src, dst) = (
        path.to_string_lossy().into_owned(),
        out.to_string_lossy().into_owned(),
    );
    let width = FRAME_LONG_SIDE as i32;
    let written = crate::android::with_activity(|env, activity| {
        let src: JObject = env.new_string(&src)?.into();
        let dst: JObject = env.new_string(&dst)?.into();
        env.call_method(
            activity,
            "extractWallpaperFrames",
            "(Ljava/lang/String;Ljava/lang/String;III)I",
            &[
                JValue::Object(&src),
                JValue::Object(&dst),
                JValue::Int(MAX_FRAMES as i32),
                JValue::Int(FRAME_STEP_MS as i32),
                JValue::Int(width),
            ],
        )?
        .i()
    })
    .ok_or("Android could not read the video")?;
    if written <= 0 {
        return Err("This video could not be decoded on this device".into());
    }
    let mut files: Vec<PathBuf> = std::fs::read_dir(&out)
        .map_err(|e| e.to_string())?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "jpg"))
        .collect();
    files.sort();
    let mut frames = Vec::new();
    for file in files {
        if let Ok(img) = image::open(&file) {
            frames.push(img.to_rgba8());
        }
    }
    Ok(frames)
}
