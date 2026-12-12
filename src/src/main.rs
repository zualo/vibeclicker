#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod engine;
mod settings;

use engine::{measured_cps, ClickEngine, ClickOptions, EngineEvent};
use serde::Serialize;
use settings::{load_config, save_config, AppConfig, ClickType, Hotkey, InputMode, TrayBehavior};
use std::sync::Mutex;
use tauri::{
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Emitter, LogicalSize, Manager, State, WebviewWindow, WindowEvent,
};

#[derive(Clone, Copy, Debug, PartialEq)]
struct WindowHeightBounds {
    min_height: f64,
    max_height: f64,
    landscape: bool,
}

struct AppState {
    engine: Mutex<ClickEngine>,
    config: Mutex<AppConfig>,
    window_bounds: Mutex<Option<WindowHeightBounds>>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ClickerState {
    active: bool,
    clicks: u64,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct RateSample {
    accepted_clicks: u64,
    elapsed_ms: u64,
    measured_cps: f64,
}

fn click_options(config: &AppConfig) -> ClickOptions {
    ClickOptions {
        mode: config.input_mode,
        mouse_button: config.mouse_button,
        mouse_buttons: config.mouse_buttons.clone(),
        click_type: config.click_type,
        keyboard_key: config.keyboard_key,
    }
}

fn reject_hotkey_collision(config: &AppConfig, hotkey: Hotkey) -> Result<(), String> {
    if config.input_mode == InputMode::Keyboard {
        reject_key_collision(config.keyboard_key, hotkey.key_code)
    } else {
        Ok(())
    }
}

fn reject_key_collision(output_key: u32, toggle_key: u32) -> Result<(), String> {
    if output_key == toggle_key {
        Err("The repeated key and toggle hotkey must be different. Choose another key.".into())
    } else {
        Ok(())
    }
}

fn set_tray_visibility(app: &AppHandle, visible: bool) -> Result<(), String> {
    let tray = app
        .tray_by_id("vibeclicker-tray")
        .ok_or_else(|| "System tray icon is unavailable".to_string())?;
    tray.set_visible(visible).map_err(|error| error.to_string())
}

fn show_main_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

#[tauri::command]
fn get_settings(state: State<'_, AppState>) -> Result<AppConfig, String> {
    state
        .config
        .lock()
        .map(|config| config.clone())
        .map_err(|_| "Settings are unavailable".into())
}

#[tauri::command]
fn start_clicking(state: State<'_, AppState>) -> Result<ClickerState, String> {
    let engine = state
        .engine
        .lock()
        .map_err(|_| "Click engine is unavailable")?;
    engine.start()?;
    Ok(ClickerState {
        active: engine.is_running(),
        clicks: engine.click_count(),
    })
}

#[tauri::command]
fn stop_clicking(state: State<'_, AppState>) -> Result<ClickerState, String> {
    let engine = state
        .engine
        .lock()
        .map_err(|_| "Click engine is unavailable")?;
    engine.stop();
    Ok(ClickerState {
        active: false,
        clicks: engine.click_count(),
    })
}

#[tauri::command]
fn set_clicking_allowed(allowed: bool, state: State<'_, AppState>) -> Result<ClickerState, String> {
    let engine = state
        .engine
        .lock()
        .map_err(|_| "Click engine is unavailable")?;
    engine.set_clicking_allowed(allowed);
    Ok(ClickerState {
        active: engine.is_running(),
        clicks: engine.click_count(),
    })
}

fn resolve_target_window_height(current_height: f64, bounds: WindowHeightBounds) -> Option<f64> {
    if bounds.landscape {
        ((current_height - bounds.max_height).abs() > 0.5).then_some(bounds.max_height)
    } else if current_height < bounds.min_height - 0.5 || current_height > bounds.max_height + 0.5 {
        Some(current_height.clamp(bounds.min_height, bounds.max_height))
    } else {
        None
    }
}

fn clamp_window_height(window: &WebviewWindow, bounds: WindowHeightBounds) -> Result<(), String> {
    let scale_factor = window.scale_factor().map_err(|error| error.to_string())?;
    let current = window
        .inner_size()
        .map_err(|error| error.to_string())?
        .to_logical::<f64>(scale_factor);
    // Landscape is content-sized. Portrait preserves the user's chosen height
    // while clamping it into the newly measured minimum and maximum bounds.
    if let Some(target_height) = resolve_target_window_height(current.height, bounds) {
        window
            .set_size(LogicalSize::new(current.width, target_height))
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

#[tauri::command]
fn set_window_content_height(
    height: f64,
    min_height: f64,
    landscape: bool,
    state: State<'_, AppState>,
    window: WebviewWindow,
) -> Result<(), String> {
    const MAX_HEIGHT: f64 = 1600.0;
    if !height.is_finite() || !min_height.is_finite() {
        return Err("Window height is invalid".into());
    }
    let max_height = height.clamp(1.0, MAX_HEIGHT);
    let min_height = if landscape {
        max_height
    } else {
        min_height.clamp(1.0, max_height)
    };
    let bounds = WindowHeightBounds {
        min_height,
        max_height,
        landscape,
    };
    if let Ok(mut stored) = state.window_bounds.lock() {
        *stored = Some(bounds);
    }
    window
        .set_min_size(None::<LogicalSize<f64>>)
        .map_err(|error| error.to_string())?;
    window
        .set_max_size(None::<LogicalSize<f64>>)
        .map_err(|error| error.to_string())?;
    window
        .set_min_size(Some(LogicalSize::new(420.0, min_height)))
        .map_err(|error| error.to_string())?;
    window
        .set_max_size(Some(LogicalSize::new(700.0, max_height)))
        .map_err(|error| error.to_string())?;
    clamp_window_height(&window, bounds)
}

#[tauri::command]
fn set_continuous_enabled(enabled: bool, state: State<'_, AppState>) -> Result<ClickerState, String> {
    let mut config = state.config.lock().map_err(|_| "Settings are unavailable")?;
    let engine = state.engine.lock().map_err(|_| "Click engine is unavailable")?;
    if enabled && !engine.can_start() {
        return Err("At least one interval field must be filled".into());
    }
    let previous = config.continuous_enabled;
    engine.set_continuous_enabled(enabled);
    config.continuous_enabled = enabled;
    if let Err(error) = save_config(&config) {
        config.continuous_enabled = previous;
        engine.set_continuous_enabled(previous);
        return Err(error);
    }
    Ok(ClickerState { active: engine.is_running(), clicks: engine.click_count() })
}

#[tauri::command]
fn register_hotkey(hotkey: Hotkey, state: State<'_, AppState>) -> Result<(), String> {
    let mut config = state
        .config
        .lock()
        .map_err(|_| "Settings are unavailable")?;
    let previous = config.hotkey;
    reject_hotkey_collision(&config, hotkey)?;
    let engine = state
        .engine
        .lock()
        .map_err(|_| "Click engine is unavailable")?;
    engine.set_hotkey(hotkey)?;
    config.hotkey = hotkey;
    if let Err(error) = save_config(&config) {
        let _ = engine.set_hotkey(previous);
        config.hotkey = previous;
        return Err(format!("Hotkey changed but could not be saved: {error}"));
    }
    Ok(())
}

#[tauri::command]
fn set_keyboard_key(key_code: u32, state: State<'_, AppState>) -> Result<(), String> {
    let mut config = state
        .config
        .lock()
        .map_err(|_| "Settings are unavailable")?;
    if config.input_mode == InputMode::Keyboard {
        reject_key_collision(key_code, config.hotkey.key_code)?;
    }
    let previous = config.keyboard_key;
    config.keyboard_key = key_code;
    let engine = state
        .engine
        .lock()
        .map_err(|_| "Click engine is unavailable")?;
    engine.set_click_options(click_options(&config))?;
    if let Err(error) = save_config(&config) {
        config.keyboard_key = previous;
        let _ = engine.set_click_options(click_options(&config));
        return Err(error);
    }
    Ok(())
}

#[tauri::command]
fn save_settings(
    mut config: AppConfig,
    state: State<'_, AppState>,
    window: WebviewWindow,
) -> Result<(), String> {
    if !config.cps.is_finite() || !(1.0..=2000.0).contains(&config.cps) {
        return Err("Click rate must be between 1 and 2000 CPS".into());
    }
    let interval_ms = config.interval_ms.unwrap_or(1000.0 / config.cps);
    if !interval_ms.is_finite() || interval_ms < 0.0 || (interval_ms > 0.0 && interval_ms < 0.5) || interval_ms > 86_400_000.0 {
        return Err("Interval must be 0 or between 0.5 milliseconds and 24 hours".into());
    }
    config.interval_ms = Some(interval_ms);
    if config.mouse_buttons.is_empty() { config.mouse_buttons = vec![config.mouse_button]; }
    if config.click_type != ClickType::Continuous { config.mouse_buttons.truncate(1); }
    config.mouse_button = config.mouse_buttons[0];
    reject_hotkey_collision(&config, config.hotkey)?;

    let mut current = state
        .config
        .lock()
        .map_err(|_| "Settings are unavailable")?;
    let engine = state
        .engine
        .lock()
        .map_err(|_| "Click engine is unavailable")?;
    if config.click_type == settings::ClickType::Continuous && !engine.continuous_supported() {
        return Err("Continuous mode is unavailable because Windows could not monitor held inputs".into());
    }
    let interval_changed = config.interval_ms != current.interval_ms;
    if interval_changed {
        config.continuous_enabled = false;
    }
    if config.hotkey != current.hotkey {
        engine.set_hotkey(config.hotkey)?;
    }
    engine.set_rate_entry_mode(config.rate_entry_mode);
    engine.set_interval_ms(interval_ms)?;
    engine.set_cps(config.cps)?;
    engine.set_human_like(config.human_like_behavior && config.rate_entry_mode == settings::RateEntryMode::Cps);
    engine.set_continuous_enabled(config.continuous_enabled);
    engine.set_click_options(click_options(&config))?;
    window
        .set_always_on_top(config.always_on_top)
        .map_err(|e| e.to_string())?;
    let app = window.app_handle();
    let previous_tray_visible = current.tray_behavior != TrayBehavior::Never;
    let next_tray_visible = config.tray_behavior != TrayBehavior::Never;
    set_tray_visibility(&app, next_tray_visible)?;
    config.transparent = current.transparent;
    if let Err(error) = save_config(&config) {
        engine.set_rate_entry_mode(current.rate_entry_mode);
        let _ = engine.set_interval_ms(current.interval_ms.unwrap_or(1000.0 / current.cps));
        engine.set_continuous_enabled(current.continuous_enabled);
        let _ = engine.set_cps(current.cps);
        let _ = engine.set_click_options(click_options(&current));
        let _ = window.set_always_on_top(current.always_on_top);
        let _ = set_tray_visibility(&app, previous_tray_visible);
        if config.hotkey != current.hotkey {
            let _ = engine.set_hotkey(current.hotkey);
        }
        return Err(format!("Could not save settings: {error}"));
    }
    *current = config;
    Ok(())
}

#[tauri::command]
fn set_always_on_top(
    enabled: bool,
    state: State<'_, AppState>,
    window: WebviewWindow,
) -> Result<(), String> {
    window
        .set_always_on_top(enabled)
        .map_err(|e| e.to_string())?;
    let mut config = state
        .config
        .lock()
        .map_err(|_| "Settings are unavailable")?;
    let previous = config.always_on_top;
    config.always_on_top = enabled;
    if let Err(error) = save_config(&config) {
        config.always_on_top = previous;
        let _ = window.set_always_on_top(previous);
        return Err(error);
    }
    Ok(())
}

#[tauri::command]
fn set_theme(theme: settings::ThemePreference, state: State<'_, AppState>, window: WebviewWindow) -> Result<(), String> {
    let mut config = state
        .config
        .lock()
        .map_err(|_| "Settings are unavailable")?;
    let previous = config.theme;
    set_native_acrylic(&window, config.transparency_effects, theme)?;
    config.theme = theme;
    if let Err(error) = save_config(&config) {
        config.theme = previous;
        let _ = set_native_acrylic(&window, config.transparency_effects, previous);
        return Err(error);
    }
    Ok(())
}

#[tauri::command]
fn set_transparency_effects(
    enabled: bool,
    state: State<'_, AppState>,
    window: WebviewWindow,
) -> Result<(), String> {
    let mut config = state.config.lock().map_err(|_| "Settings are unavailable")?;
    if config.transparency_effects == enabled { return Ok(()); }

    set_native_acrylic(&window, enabled, config.theme)?;
    let previous = config.transparency_effects;
    config.transparency_effects = enabled;
    if let Err(error) = save_config(&config) {
        config.transparency_effects = previous;
        let rollback = set_native_acrylic(&window, previous, config.theme);
        return Err(match rollback {
            Ok(()) => format!("Could not save transparency setting: {error}"),
            Err(rollback_error) => format!("Could not save transparency setting: {error}; effect rollback failed: {rollback_error}"),
        });
    }
    Ok(())
}

fn resolve_dwm_dark_mode(transparency_enabled: bool, theme_is_dark: bool) -> bool {
    transparency_enabled || theme_is_dark
}

fn set_native_acrylic(window: &WebviewWindow, enabled: bool, theme: settings::ThemePreference) -> Result<(), String> {
    #[cfg(windows)]
    {
        use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWINDOWATTRIBUTE};
        const DARK_ACRYLIC_TINT: (u8, u8, u8, u8) = (32, 32, 32, 150);
        let theme_is_dark = match theme {
            settings::ThemePreference::Dark => true,
            settings::ThemePreference::Light => false,
            settings::ThemePreference::System => window.theme().map(|theme| theme == tauri::Theme::Dark).unwrap_or(true),
        };
        let dark_mode: i32 = i32::from(resolve_dwm_dark_mode(enabled, theme_is_dark));
        let native_hwnd = window.hwnd().map_err(|error| error.to_string())?;
        let hwnd = windows::Win32::Foundation::HWND(native_hwnd.0);
        if enabled {
            // DWMWA_USE_IMMERSIVE_DARK_MODE = 20. Keep Windows 11 Acrylic on
            // the dark backdrop regardless of UI theme, matching the dark tint
            // used on older Windows builds.
            unsafe {
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    DWMWINDOWATTRIBUTE(20),
                    &dark_mode as *const _ as *const _,
                    std::mem::size_of_val(&dark_mode) as u32,
                );
            }
            window_vibrancy::apply_acrylic(window, Some(DARK_ACRYLIC_TINT))
                .map_err(|error| error.to_string())
        } else {
            // DWMWA_USE_IMMERSIVE_DARK_MODE = 20 and
            // DWMWA_SYSTEMBACKDROP_TYPE = 38; DWMSBT_AUTO = 0. AUTO restores
            // the native title bar backdrop after Acrylic is removed.
            let backdrop: i32 = 0;
            let restored = unsafe {
                let theme_result = DwmSetWindowAttribute(
                    hwnd,
                    DWMWINDOWATTRIBUTE(20),
                    &dark_mode as *const _ as *const _,
                    std::mem::size_of_val(&dark_mode) as u32,
                );
                if theme_result.is_err() { theme_result }
                else {
                    DwmSetWindowAttribute(
                        hwnd,
                        DWMWINDOWATTRIBUTE(38),
                        &backdrop as *const _ as *const _,
                        std::mem::size_of_val(&backdrop) as u32,
                    )
                }
            };
            if restored.is_ok() { Ok(()) }
            else { window_vibrancy::clear_acrylic(window).map_err(|error| error.to_string()) }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (window, enabled, theme);
        Err("Transparency effects are only available on Windows".into())
    }
}

#[cfg(windows)]
mod resize_subclass {
    use super::{clamp_window_height, AppState};
    use tauri::{AppHandle, Manager, WebviewWindow};
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
    use windows::Win32::UI::WindowsAndMessaging::{WM_EXITSIZEMOVE, WM_NCDESTROY};

    const SUBCLASS_ID: usize = 0x5643_5253;

    struct ResizeSubclassContext {
        app_handle: AppHandle,
    }

    pub fn install(window: &WebviewWindow, app_handle: AppHandle) -> Result<(), String> {
        let native_hwnd = window.hwnd().map_err(|error| error.to_string())?;
        let hwnd = HWND(native_hwnd.0);
        let ctx = Box::into_raw(Box::new(ResizeSubclassContext { app_handle }));
        let installed = unsafe {
            SetWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID, ctx as usize).as_bool()
        };
        if !installed {
            unsafe {
                drop(Box::from_raw(ctx));
            }
            return Err("Failed to install resize window subclass".into());
        }
        Ok(())
    }

    unsafe extern "system" fn subclass_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        subclass_id: usize,
        ref_data: usize,
    ) -> LRESULT {
        match msg {
            WM_EXITSIZEMOVE => {
                let result = DefSubclassProc(hwnd, msg, wparam, lparam);
                if ref_data != 0 {
                    let ctx = &*(ref_data as *const ResizeSubclassContext);
                    let app_handle = ctx.app_handle.clone();
                    let _ = ctx.app_handle.run_on_main_thread(move || {
                        let bounds = app_handle
                            .state::<AppState>()
                            .window_bounds
                            .lock()
                            .ok()
                            .and_then(|guard| *guard);
                        if let (Some(bounds), Some(window)) =
                            (bounds, app_handle.get_webview_window("main"))
                        {
                            let _ = clamp_window_height(&window, bounds);
                        }
                    });
                }
                result
            }
            WM_NCDESTROY => {
                let _ = RemoveWindowSubclass(hwnd, Some(subclass_proc), subclass_id);
                let result = DefSubclassProc(hwnd, msg, wparam, lparam);
                if ref_data != 0 {
                    drop(Box::from_raw(ref_data as *mut ResizeSubclassContext));
                }
                result
            }
            _ => DefSubclassProc(hwnd, msg, wparam, lparam),
        }
    }
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| show_main_window(app)))
        .setup(|app| {
            let config = load_config();
            let mut config = config;
            let engine = ClickEngine::new(config.cps, config.hotkey)
                .map_err(|error| std::io::Error::other(error))?;
            if config.click_type == settings::ClickType::Continuous && !engine.continuous_supported() {
                config.click_type = settings::ClickType::Single;
                let _ = save_config(&config);
            }
            engine.set_interval_ms(config.interval_ms.unwrap_or(1000.0 / config.cps)).map_err(std::io::Error::other)?;
            engine.set_rate_entry_mode(config.rate_entry_mode);
            engine.set_human_like(config.human_like_behavior && config.rate_entry_mode == settings::RateEntryMode::Cps);
            engine.set_continuous_enabled(config.continuous_enabled);
            engine.set_click_options(click_options(&config)).map_err(std::io::Error::other)?;
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.set_always_on_top(config.always_on_top);
                if set_native_acrylic(&window, config.transparency_effects, config.theme).is_err() && config.transparency_effects {
                    config.transparency_effects = false;
                    let _ = set_native_acrylic(&window, false, config.theme);
                    let _ = save_config(&config);
                }
                #[cfg(windows)]
                {
                    let hwnd = window.hwnd().map_err(std::io::Error::other)?;
                    engine.set_excluded_window(hwnd.0 as isize);
                }
            }
            let events = engine.event_receiver();
            let handle = app.handle().clone();
            app.manage(AppState {
                engine: Mutex::new(engine),
                config: Mutex::new(config.clone()),
                window_bounds: Mutex::new(None),
            });
            let show_item = MenuItem::with_id(app, "show", "Show vibeclicker", true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show_item, &quit_item])?;
            let tray_app = app.handle().clone();
            let tray = TrayIconBuilder::with_id("vibeclicker-tray")
                .icon(
                    app.default_window_icon()
                        .ok_or_else(|| std::io::Error::other("Default window icon is missing"))?
                        .clone(),
                )
                .tooltip("vibeclicker")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id().as_ref() {
                    "show" => show_main_window(app),
                    "quit" => app.exit(0),
                    _ => {}
                })
                .on_tray_icon_event(move |_, event| {
                    if matches!(
                        event,
                        TrayIconEvent::Click {
                            button: MouseButton::Left,
                            button_state: MouseButtonState::Up,
                            ..
                        }
                    ) {
                        show_main_window(&tray_app);
                    }
                })
                .build(app)?;
            tray.set_visible(config.tray_behavior != TrayBehavior::Never)?;

            if let Some(window) = app.get_webview_window("main") {
                #[cfg(windows)]
                {
                    let _ = resize_subclass::install(&window, app.handle().clone());
                }
                let event_window = window.clone();
                let event_app = app.handle().clone();
                window.on_window_event(move |event| match event {
                    WindowEvent::CloseRequested { api, .. } => {
                        let tray_behavior = event_app
                            .state::<AppState>()
                            .config
                            .lock()
                            .map(|config| config.tray_behavior)
                            .unwrap_or(TrayBehavior::Never);
                        if tray_behavior == TrayBehavior::Close {
                            api.prevent_close();
                            let _ = event_window.hide();
                        }
                    }
                    WindowEvent::Resized(_) | WindowEvent::Focused(false) => {
                        let tray_behavior = event_app
                            .state::<AppState>()
                            .config
                            .lock()
                            .map(|config| config.tray_behavior)
                            .unwrap_or(TrayBehavior::Never);
                        if tray_behavior == TrayBehavior::Minimize
                            && event_window.is_minimized().unwrap_or(false)
                        {
                            let _ = event_window.hide();
                        }
                    }
                    WindowEvent::ThemeChanged(_) => {
                        let (transparency_effects, theme) = event_app
                            .state::<AppState>()
                            .config
                            .lock()
                            .map(|config| (config.transparency_effects, config.theme))
                            .unwrap_or((false, settings::ThemePreference::System));
                        if transparency_effects || theme == settings::ThemePreference::System {
                            let _ = set_native_acrylic(&event_window, transparency_effects, theme);
                        }
                    }
                    _ => {}
                });
            }
            std::thread::spawn(move || {
                while let Ok(event) = events.recv() {
                    match event {
                        EngineEvent::Toggle(active) => {
                            let clicks = handle
                                .state::<AppState>()
                                .engine
                                .lock()
                                .map(|engine| engine.click_count())
                                .unwrap_or_default();
                            let _ = handle.emit("clicker://state", ClickerState { active, clicks });
                        }
                        EngineEvent::ContinuousEnabled(enabled) => {
                            if let Ok(mut config) = handle.state::<AppState>().config.lock() {
                                config.continuous_enabled = enabled;
                                if let Err(error) = save_config(&config) {
                                    let _ = handle.emit("clicker://error", format!("Continuous toggle changed but could not be saved: {error}"));
                                }
                            }
                            let _ = handle.emit("clicker://continuous-enabled", enabled);
                        }
                        EngineEvent::HotkeyError(message) => {
                            let _ = handle.emit("clicker://error", message);
                        }
                        EngineEvent::InvalidTimedIntervalStart => {
                            let _ = handle.emit("clicker://error", "At least one interval field must be filled");
                        }
                        EngineEvent::RateSample { clicks, elapsed_ms } => {
                            let _ = handle.emit(
                                "clicker://rate",
                                RateSample {
                                    accepted_clicks: clicks,
                                    elapsed_ms,
                                    measured_cps: measured_cps(clicks, elapsed_ms),
                                },
                            );
                        }
                    }
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_settings,
            start_clicking,
            stop_clicking,
            set_clicking_allowed,
            set_window_content_height,
            set_continuous_enabled,
            register_hotkey,
            save_settings,
            set_always_on_top,
            set_theme,
            set_transparency_effects,
            set_keyboard_key
        ])
        .run(tauri::generate_context!())
        .expect("error while running vibeclicker");
}

#[cfg(test)]
mod tests {
    use super::{
        reject_key_collision, resolve_dwm_dark_mode, resolve_target_window_height,
        WindowHeightBounds,
    };

    #[test]
    fn dwm_dark_mode_is_always_enabled_during_transparency() {
        assert!(resolve_dwm_dark_mode(true, false));
        assert!(resolve_dwm_dark_mode(true, true));
    }

    #[test]
    fn dwm_dark_mode_matches_ui_theme_when_transparency_is_off() {
        assert!(!resolve_dwm_dark_mode(false, false));
        assert!(resolve_dwm_dark_mode(false, true));
    }

    #[test]
    fn output_key_cannot_match_toggle_hotkey() {
        assert!(reject_key_collision(0x20, 0x20).is_err());
    }

    #[test]
    fn different_output_and_toggle_keys_are_allowed() {
        assert!(reject_key_collision(0x20, 0x75).is_ok());
    }

    #[test]
    fn landscape_snaps_down_from_portrait_height() {
        let bounds = WindowHeightBounds {
            min_height: 558.0,
            max_height: 558.0,
            landscape: true,
        };
        assert_eq!(resolve_target_window_height(720.0, bounds), Some(558.0));
    }

    #[test]
    fn landscape_within_half_pixel_does_not_resize() {
        let bounds = WindowHeightBounds {
            min_height: 558.0,
            max_height: 558.0,
            landscape: true,
        };
        assert_eq!(resolve_target_window_height(558.4, bounds), None);
        assert_eq!(resolve_target_window_height(557.6, bounds), None);
    }

    #[test]
    fn portrait_within_bounds_is_preserved() {
        let bounds = WindowHeightBounds {
            min_height: 558.0,
            max_height: 720.0,
            landscape: false,
        };
        assert_eq!(resolve_target_window_height(640.0, bounds), None);
    }

    #[test]
    fn portrait_above_max_is_clamped() {
        let bounds = WindowHeightBounds {
            min_height: 558.0,
            max_height: 720.0,
            landscape: false,
        };
        assert_eq!(resolve_target_window_height(760.0, bounds), Some(720.0));
    }

    #[test]
    fn portrait_below_min_is_clamped() {
        let bounds = WindowHeightBounds {
            min_height: 558.0,
            max_height: 720.0,
            landscape: false,
        };
        assert_eq!(resolve_target_window_height(500.0, bounds), Some(558.0));
    }
}
