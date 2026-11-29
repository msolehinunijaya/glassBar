//! OCR Snap: hotkey -> freeze the screen under the mouse -> drag a box -> text on the
//! clipboard. Engine: Windows OCR (default, offline) or Claude vision (opt-in).
use super::ocr_text::{format, Mode};
use crate::db::{now_ms, Db};
use crate::platform::{screen, Shot};
use base64::Engine as _;
use rusqlite::params;
use serde::Serialize;
use serde_json::json;
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, WebviewUrl, WebviewWindowBuilder};
use tauri_plugin_clipboard_manager::ClipboardExt;
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut};

pub const DEFAULT_HOTKEY: &str = "Super+Shift+T";
const FALLBACK_HOTKEY: &str = "Control+Alt+T";
/// The colour picker's hotkey. PowerToys' Color Picker also uses Win+Shift+C: fall back then.
pub const DEFAULT_COLOR_HOTKEY: &str = "Super+Shift+C";
const FALLBACK_COLOR_HOTKEY: &str = "Control+Alt+C";
static SHOT: Mutex<Option<Shot>> = Mutex::new(None);
/// What the open overlay is for: "ocr", or a screenshot of a "region", "window" or "scroll"ing window.
static PURPOSE: Mutex<String> = Mutex::new(String::new());
/// Windows visible in the frozen shot (absolute coords), for picking one.
static WINDOWS: Mutex<Vec<crate::platform::WinRect>> = Mutex::new(Vec::new());
static HOTKEY: Mutex<(String, Option<String>)> = Mutex::new((String::new(), None)); // (registered, error)
static COLOR_HOTKEY: Mutex<(String, Option<String>)> = Mutex::new((String::new(), None));

struct Opts { mode: Mode, engine: String, auto_copy: bool, toast: bool }
fn opts(app: &AppHandle) -> Opts {
    let st = app.state::<crate::AppState>();
    let cfg = st.config.lock().unwrap();
    let s = cfg.widget_settings("ocr");
    Opts {
        mode: serde_json::from_value(s["mode"].clone()).unwrap_or_default(),
        // Only Windows OCR now (the Claude engine went with the AI widgets and their API key).
        engine: "windows".to_string(),
        auto_copy: s["autoCopy"].as_bool().unwrap_or(true),
        toast: s["toast"].as_bool().unwrap_or(true) && !cfg.dnd,
    }
}

// ---- hotkey ----

/// (Re)register the OCR Snap and colour picker hotkeys from settings; call at startup and
/// after config saves. Each falls back once when its default is taken.
pub fn register_hotkey(app: &AppHandle) {
    let (want, want_color) = {
        let st = app.state::<crate::AppState>();
        let cfg = st.config.lock().unwrap();
        let s = cfg.widget_settings("ocr");
        let pick = |k: &str, d: &str| s[k].as_str().filter(|s| !s.is_empty()).unwrap_or(d).to_string();
        (pick("hotkey", DEFAULT_HOTKEY), pick("colorHotkey", DEFAULT_COLOR_HOTKEY))
    };
    let mut cur = HOTKEY.lock().unwrap();
    let mut col = COLOR_HOTKEY.lock().unwrap();
    let same = |c: &(String, Option<String>), want: &str, d: &str, fb: &str| (c.0 == want || (want == d && c.0 == fb)) && c.1.is_none();
    if same(&cur, &want, DEFAULT_HOTKEY, FALLBACK_HOTKEY) && same(&col, &want_color, DEFAULT_COLOR_HOTKEY, FALLBACK_COLOR_HOTKEY) { return; }
    let gs = app.global_shortcut();
    let _ = gs.unregister_all();
    let try_reg = |s: &str| s.parse::<Shortcut>().map_err(|e| format!("\"{s}\" isn't a valid shortcut ({e})"))
        .and_then(|sc| gs.register(sc).map_err(|_| format!("{s} is already used by Windows or another app")));
    // The default is often taken (PowerToys uses Win+Shift+T and Win+Shift+C): fall back once.
    let reg = |c: &mut (String, Option<String>), want: &str, d: &str, fb: &str| {
        c.1 = try_reg(want).err();
        c.0 = want.to_string();
        if c.1.is_some() && want == d && try_reg(fb).is_ok() { c.0 = fb.into(); c.1 = None; }
    };
    reg(&mut cur, &want, DEFAULT_HOTKEY, FALLBACK_HOTKEY);
    reg(&mut col, &want_color, DEFAULT_COLOR_HOTKEY, FALLBACK_COLOR_HOTKEY);
}

/// Called by the global-shortcut plugin on key press: OCR Snap or the colour picker.
pub fn on_hotkey(app: &AppHandle, sc: &Shortcut) {
    let color = COLOR_HOTKEY.lock().unwrap().0.parse::<Shortcut>().is_ok_and(|c| c == *sc);
    let a = app.clone();
    // Never build/show windows on the event-loop thread (deadlocks on Windows).
    tauri::async_runtime::spawn(async move { let _ = start(&a, if color { "color" } else { "ocr" }).await; });
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HotkeyStatus { hotkey: String, error: Option<String> }
#[tauri::command]
pub fn ocr_hotkey_status() -> HotkeyStatus {
    let h = HOTKEY.lock().unwrap();
    HotkeyStatus { hotkey: h.0.clone(), error: h.1.clone() }
}
/// The colour picker's hotkey as registered (it may have fallen back), and why it failed.
#[tauri::command]
pub fn color_hotkey_status() -> HotkeyStatus {
    let h = COLOR_HOTKEY.lock().unwrap();
    HotkeyStatus { hotkey: h.0.clone(), error: h.1.clone() }
}

/// The colour under the pointer was picked in the overlay: `text` (in the chosen format) goes
/// to the clipboard and the card by the dock shows `hex`.
#[tauri::command]
pub fn color_pick_finish(app: AppHandle, hex: String, text: String) -> Result<(), String> {
    hide(&app);
    *SHOT.lock().unwrap() = None;
    PURPOSE.lock().unwrap().clear();
    app.clipboard().write_text(text.clone()).map_err(|e| e.to_string())?;
    let _ = app.emit("capture:done", json!({ "kind": "color", "hex": hex, "text": text }));
    Ok(())
}

// ---- snap ----

/// Every display as (x, y, w, h) in physical desktop pixels.
fn displays(app: &AppHandle) -> Vec<(i32, i32, i32, i32)> {
    app.available_monitors().unwrap_or_default().iter()
        .map(|m| (m.position().x, m.position().y, m.size().width as i32, m.size().height as i32)).collect()
}

/// Pure: the rectangle around all `rects` (the overlay then covers every display).
pub fn union(rects: &[(i32, i32, i32, i32)]) -> Option<(i32, i32, i32, i32)> {
    let x0 = rects.iter().map(|r| r.0).min()?;
    let y0 = rects.iter().map(|r| r.1).min()?;
    let x1 = rects.iter().map(|r| r.0 + r.2).max()?;
    let y1 = rects.iter().map(|r| r.1 + r.3).max()?;
    Some((x0, y0, x1 - x0, y1 - y0))
}

/// The displays in the frozen shot (relative to it), for the overlay's hint placement.
static DISPLAYS: Mutex<Vec<(i32, i32, i32, i32)>> = Mutex::new(Vec::new());
/// "Display 2 · 1920×1080 · Main", one per entry in DISPLAYS.
static DISPLAY_NAMES: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Pure: how a display is named in the picker.
pub fn display_name(i: usize, w: i32, h: i32, main: bool) -> String {
    format!("Display {} · {w}×{h}{}", i + 1, if main { " · Main" } else { "" })
}

/// Open the frozen-screen overlay for `purpose` (Full screen with several displays uses it).
pub async fn start_purpose(app: &AppHandle, purpose: &str) -> Result<(), String> { start(app, purpose).await }

async fn start(app: &AppHandle, purpose: &str) -> Result<(), String> {
    // With more than one display the overlay covers them all, so a selection, a window or a
    // colour can be picked on any of them; with one, just that display.
    let mons = displays(app);
    let all = if mons.len() > 1 { union(&mons) } else { None };
    let (shot, wins) = crate::widgets::blocking(move || {
        let s = match all { Some((x, y, w, h)) => screen().capture_rect(x, y, w, h), None => screen().capture_at_cursor() };
        let w = s.as_ref().map(|s| screen().window_rects((s.x, s.y, s.w, s.h))).unwrap_or_default();
        (s, w)
    }).await?;
    let shot = shot.ok_or("couldn't capture the screen")?;
    let (x, y, w, h) = (shot.x, shot.y, shot.w, shot.h);
    *SHOT.lock().unwrap() = Some(shot);
    *PURPOSE.lock().unwrap() = purpose.to_string();
    *WINDOWS.lock().unwrap() = wins;
    *DISPLAYS.lock().unwrap() = if mons.len() > 1 { mons.iter().map(|m| (m.0 - x, m.1 - y, m.2, m.3)).collect() } else { vec![(0, 0, w, h)] };
    let primary = app.primary_monitor().ok().flatten().map(|m| (m.position().x, m.position().y));
    *DISPLAY_NAMES.lock().unwrap() = mons.iter().enumerate().map(|(i, m)| display_name(i, m.2, m.3, primary == Some((m.0, m.1)))).collect();
    let win = match app.get_webview_window("snap") {
        Some(w) => w,
        None => WebviewWindowBuilder::new(app, "snap", WebviewUrl::App("index.html".into()))
            .title("GlassBar Snap").decorations(false).skip_taskbar(true).always_on_top(true)
            .resizable(false).shadow(false).visible(false).focused(true)
            .build().map_err(|e| e.to_string())
            // Appear and vanish at once: Windows' fade showed the overlay half-transparent.
            .inspect(|w| { crate::platform::shell().no_animation(w); crate::platform::shell().tool_window(w); })?,
    };
    win.set_position(PhysicalPosition::new(x, y)).map_err(|e| e.to_string())?;
    win.set_size(PhysicalSize::new(w as u32, h as u32)).map_err(|e| e.to_string())?;
    // Spanning displays with different scaling, Windows may resize the window for the DPI of
    // the display it now mostly sits on: set the rectangle again once that has happened.
    if mons.len() > 1 {
        let w2 = win.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(120));
            let _ = w2.set_position(PhysicalPosition::new(x, y));
            let _ = w2.set_size(PhysicalSize::new(w as u32, h as u32));
        });
    }
    // The overlay shows itself (ocr_snap_show) once the screenshot is drawn: shown now, it
    // would be a black window until the image has loaded.
    let _ = app.emit_to("snap", "snap:ready", ());
    Ok(())
}

#[tauri::command]
pub fn ocr_snap_show(app: AppHandle) {
    if let Some(w) = app.get_webview_window("snap") { let _ = w.show(); let _ = w.set_focus(); }
}

/// purpose: "ocr" (default) | "region" | "window" | "scroll" | "color".
#[tauri::command]
pub async fn ocr_snap_start(app: AppHandle, purpose: Option<String>) -> Result<(), String> {
    let p = purpose.unwrap_or_else(|| "ocr".into());
    if !matches!(p.as_str(), "ocr" | "region" | "window" | "scroll" | "color" | "display") { return Err("unknown capture".into()); }
    start(&app, &p).await
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapView { img: String, purpose: String, windows: Vec<crate::platform::WinRect>,
    /** The pointer, in screenshot pixels (the colour picker's loupe starts there). */ cursor: Option<(i32, i32)>,
    /** Each display in the shot (screenshot pixels): the hint shows on the one with the pointer. */ displays: Vec<(i32, i32, i32, i32)>,
    /** Their names, for picking a display to capture. */ display_names: Vec<String> }

/// The frozen screenshot (PNG data URL) for the overlay, what it's for, and the windows in
/// it (coordinates relative to the screenshot).
#[tauri::command]
pub async fn ocr_shot() -> Option<SnapView> {
    crate::widgets::blocking(|| {
        let g = SHOT.lock().unwrap();
        let s = g.as_ref()?;
        let img = format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(png(&s.bgra, s.w as u32, s.h as u32)?));
        let windows = WINDOWS.lock().unwrap().iter().map(|w| crate::platform::WinRect { x: w.x - s.x, y: w.y - s.y, ..w.clone() }).collect();
        let cursor = crate::platform::shell().cursor_pos().map(|(x, y)| (x - s.x, y - s.y)).filter(|(x, y)| *x >= 0 && *y >= 0 && *x < s.w && *y < s.h);
        Some(SnapView { img, purpose: PURPOSE.lock().unwrap().clone(), windows, cursor, displays: DISPLAYS.lock().unwrap().clone(), display_names: DISPLAY_NAMES.lock().unwrap().clone() })
    }).await.ok().flatten()
}

fn png(bgra: &[u8], w: u32, h: u32) -> Option<Vec<u8>> {
    let mut rgba = bgra.to_vec();
    for p in rgba.chunks_mut(4) { p.swap(0, 2); }
    // Fast compression: this PNG only feeds the overlay, and the wait shows as a delay.
    use image::ImageEncoder;
    let mut out = Vec::new();
    image::codecs::png::PngEncoder::new_with_quality(&mut out, image::codecs::png::CompressionType::Fast, image::codecs::png::FilterType::Sub)
        .write_image(&rgba, w, h, image::ExtendedColorType::Rgba8).ok()?;
    Some(out)
}

/// Crop (x, y, w, h) out of the shot, clamped to its bounds.
pub fn crop(bgra: &[u8], sw: u32, sh: u32, x: u32, y: u32, w: u32, h: u32) -> Option<(Vec<u8>, u32, u32)> {
    let (x, y) = (x.min(sw), y.min(sh));
    let (w, h) = (w.min(sw - x), h.min(sh - y));
    if w < 4 || h < 4 { return None; }
    let mut out = Vec::with_capacity((w * h * 4) as usize);
    for row in y..y + h {
        let s = ((row * sw + x) * 4) as usize;
        out.extend_from_slice(&bgra[s..s + (w * 4) as usize]);
    }
    Some((out, w, h))
}

fn hide(app: &AppHandle) { if let Some(w) = app.get_webview_window("snap") { let _ = w.hide(); } }

#[tauri::command]
pub fn ocr_snap_cancel(app: AppHandle) { hide(&app); *SHOT.lock().unwrap() = None; }

fn recognise(bgra: Vec<u8>, w: u32, h: u32, o: &Opts) -> Result<String, String> {
    // Windows OCR reads small text better when it's bigger.
    let (bgra, w, h) = if w < 1200 && h < 600 {
        let img = image::RgbaImage::from_raw(w, h, bgra).ok_or("bad image")?;
        let big = image::imageops::resize(&img, w * 2, h * 2, image::imageops::FilterType::Triangle);
        (big.into_raw(), w * 2, h * 2)
    } else { (bgra, w, h) };
    Ok(format(&screen().ocr(&bgra, w, h)?, o.mode))
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct OcrItem { pub id: i64, pub at: i64, pub text: String, pub mode: String, pub engine: String }

/// Selection in screenshot pixels (and the picked window, for window/scroll shots).
/// OCR returns the recognised text; screenshots return "saved".
#[tauri::command]
pub async fn ocr_snap_finish(app: AppHandle, x: u32, y: u32, w: u32, h: u32, window: Option<isize>) -> Result<String, String> {
    let purpose = std::mem::take(&mut *PURPOSE.lock().unwrap());
    // A scrolling capture keeps the frozen screen up (clicks and the wheel pass through it)
    // while the page scrolls behind it, so the user never sees it move.
    let scroll = purpose == "scroll";
    match app.get_webview_window("snap") {
        Some(w) if scroll => { let _ = w.set_ignore_cursor_events(true); let _ = w.emit("snap:busy", ()); }
        _ => hide(&app),
    }
    if purpose != "ocr" && !purpose.is_empty() {
        let a = app.clone();
        let r = crate::widgets::blocking(move || -> Result<String, String> {
            let shot = SHOT.lock().unwrap().take().ok_or("no screenshot")?;
            if purpose == "scroll" {
                let win = WINDOWS.lock().unwrap().iter().find(|w| Some(w.id) == window).cloned().ok_or("pick a window to scroll")?;
                let _ = a.emit("capture:scrolling", true);
                let r = super::screenshots::scroll_capture(&win);
                let _ = a.emit("capture:scrolling", false);
                hide(&a); // before the (slow) save of a tall picture
                let (px, pw, ph) = r?;
                super::screenshots::save(&a, px, pw, ph, "scroll")?;
            } else {
                let (px, cw, ch) = crop(&shot.bgra, shot.w as u32, shot.h as u32, x, y, w, h).ok_or("selection too small")?;
                let kind = match purpose.as_str() { "window" => "window", "display" => "full", _ => "region" };
                super::screenshots::save(&a, px, cw, ch, kind)?;
            }
            Ok("saved".into())
        }).await;
        if scroll {
            hide(&app);
            if let Some(w) = app.get_webview_window("snap") { let _ = w.set_ignore_cursor_events(false); }
        }
        let r = r?;
        if let Err(e) = &r { let _ = app.emit("capture:done", json!({ "kind": "error", "text": e })); }
        return r;
    }
    let a = app.clone();
    let r = crate::widgets::blocking(move || -> Result<String, String> {
        let shot = SHOT.lock().unwrap().take().ok_or("no screenshot")?;
        let (bgra, cw, ch) = crop(&shot.bgra, shot.w as u32, shot.h as u32, x, y, w, h).ok_or("selection too small")?;
        let o = opts(&a);
        let text = recognise(bgra, cw, ch, &o)?;
        if text.trim().is_empty() { return Err("No text found in the selection".into()); }
        {
            let db = a.state::<Db>();
            let c = db.lock();
            let mode = serde_json::to_value(o.mode).unwrap().as_str().unwrap_or("text").to_string();
            let _ = c.execute("INSERT INTO ocr_history(at, text, mode, engine) VALUES(?1, ?2, ?3, ?4)", params![now_ms(), text, mode, o.engine]);
            // Only the latest 5 are kept.
            let _ = c.execute("DELETE FROM ocr_history WHERE id NOT IN (SELECT id FROM ocr_history ORDER BY id DESC LIMIT 5)", []);
            let _ = c.execute("DELETE FROM ocr_history WHERE id NOT IN (SELECT id FROM ocr_history ORDER BY id DESC LIMIT 200)", []);
        }
        if o.auto_copy { a.clipboard().write_text(text.clone()).map_err(|e| e.to_string())?; }
        let shown: String = text.chars().take(400).collect();
        let _ = a.emit("capture:done", json!({ "kind": "ocr", "text": shown, "copied": o.auto_copy, "lines": text.lines().count() }));
        Ok(text)
    }).await?;
    if let Err(e) = &r { let _ = app.emit("capture:done", json!({ "kind": "error", "text": e })); }
    let _ = app.emit("ocr:changed", ());
    r
}

// ---- history ----

#[tauri::command]
pub fn ocr_history(db: tauri::State<Db>) -> Vec<OcrItem> {
    let c = db.lock();
    let mut st = c.prepare("SELECT id, at, text, mode, engine FROM ocr_history ORDER BY id DESC LIMIT 200").unwrap();
    st.query_map([], |r| Ok(OcrItem { id: r.get(0)?, at: r.get(1)?, text: r.get(2)?, mode: r.get(3)?, engine: r.get(4)? }))
        .unwrap().filter_map(Result::ok).collect()
}
#[tauri::command]
pub fn ocr_history_delete(app: AppHandle, id: Option<i64>) {
    {
        let db = app.state::<Db>();
        let c = db.lock();
        let _ = match id { Some(id) => c.execute("DELETE FROM ocr_history WHERE id = ?1", [id]), None => c.execute("DELETE FROM ocr_history", []) };
    }
    let _ = app.emit("ocr:changed", ());
}
#[tauri::command]
pub fn ocr_copy(app: AppHandle, text: String) -> Result<(), String> { app.clipboard().write_text(text).map_err(|e| e.to_string()) }

#[cfg(test)]
mod tests {
    #[test]
    fn names_displays_for_the_picker() {
        assert_eq!(super::display_name(1, 1920, 1080, true), "Display 2 · 1920×1080 · Main");
        assert_eq!(super::display_name(0, 2560, 1440, false), "Display 1 · 2560×1440");
    }
    #[test]
    fn union_covers_every_display() {
        // A 1920-wide display left of the main one, and the main one.
        assert_eq!(super::union(&[(-1920, 0, 1920, 1080), (0, 0, 1920, 1080)]), Some((-1920, 0, 3840, 1080)));
        assert_eq!(super::union(&[(0, 0, 1920, 1080), (1920, -200, 1280, 1024)]), Some((0, -200, 3200, 1280)));
        assert_eq!(super::union(&[]), None);
    }
    #[test]
    fn crop_takes_rows_and_clamps() {
        // 4x2 image, pixel value = index
        let img: Vec<u8> = (0..8u8).flat_map(|i| [i, i, i, 255]).collect();
        assert!(super::crop(&img, 4, 2, 0, 0, 2, 2).is_none(), "under 4px is rejected");
        let big: Vec<u8> = (0..100u8).flat_map(|i| [i, 0, 0, 255]).collect(); // 10x10
        let (c, w, h) = super::crop(&big, 10, 10, 6, 5, 20, 20).unwrap();
        assert_eq!((w, h), (4, 5));
        assert_eq!(c[0], 56); // row 5, col 6
        assert_eq!(c[4 * 4], 66); // next row
    }
}
