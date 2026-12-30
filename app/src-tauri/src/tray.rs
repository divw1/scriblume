//! Keeps the app running after its window is closed, with an icon in the macOS menu bar or the
//! Windows/Linux tray that opens the window again or quits.
//!
//! Some Linux desktops don't show such icons. There, starting the app again brings the window back.

use std::time::Duration;

use tauri::menu::{Menu, MenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Emitter, Manager, Window};

use crate::app::App;
use crate::settings::Settings;

const ID: &str = "tray";
const WINDOW: &str = "main";
/// How long macOS takes to leave full screen, with some room.
const LEAVE_FULL_SCREEN: Duration = Duration::from_millis(1500);
/// Sent when the window is closed before the user has chosen whether that quits the app.
pub const ASK_KEEP_RUNNING: &str = "ask-keep-running";

/// What closing the window does.
#[derive(Debug, PartialEq, Eq)]
enum Close {
    Quit,
    Hide,
    Ask,
}

impl Close {
    /// Only asks if a watch folder is set: without one, an app without a window does nothing.
    fn with(settings: &Settings) -> Self {
        match settings.keep_running {
            Some(true) => Self::Hide,
            None if settings.backend.is_some() && settings.watch_dir.is_some() => Self::Ask,
            _ => Self::Quit,
        }
    }
}

/// Shows the icon, or removes it.
pub fn show_icon(handle: &AppHandle, show: bool) -> tauri::Result<()> {
    if !show {
        handle.remove_tray_by_id(ID);
        return Ok(());
    }
    if handle.tray_by_id(ID).is_some() {
        return Ok(());
    }
    let open = MenuItem::with_id(handle, "open", "Open Scriblume", true, None::<&str>)?;
    let quit = MenuItem::with_id(handle, "quit", "Quit Scriblume", true, None::<&str>)?;
    let tray = TrayIconBuilder::with_id(ID)
        .tooltip("Scriblume")
        .menu(&Menu::with_items(handle, &[&open, &quit])?)
        .on_menu_event(|handle, event| match event.id().as_ref() {
            "open" => open_window(handle),
            "quit" => handle.exit(0),
            _ => {}
        });
    // A single colour, which macOS adapts to the menu bar.
    #[cfg(target_os = "macos")]
    let tray = tray.icon_templated(tauri::include_image!("icons/menu-bar.png"));
    // Elsewhere a click opens the window, and a right click the menu.
    #[cfg(not(target_os = "macos"))]
    let tray = {
        use tauri::tray::{MouseButton, MouseButtonState, TrayIconEvent};
        tray.icon(tauri::include_image!("icons/32x32.png"))
            .show_menu_on_left_click(false)
            .on_tray_icon_event(|tray, event| {
                if let TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } = event
                {
                    open_window(tray.app_handle());
                }
            })
    };
    tray.build(handle)?;
    Ok(())
}

/// Brings the window back, or to the front.
pub fn open_window(handle: &AppHandle) {
    if let Some(window) = handle.get_webview_window(WINDOW) {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

/// Handles closing the window. Returns whether it should really close, which quits the app.
pub fn closes(window: &Window) -> bool {
    let close = Close::with(&window.state::<App>().settings());
    match close {
        Close::Quit => return true,
        Close::Hide => hide(window),
        Close::Ask => {
            open_window(window.app_handle()); // it may be minimized
            let _ = window.emit(ASK_KEEP_RUNNING, ());
        }
    }
    false
}

fn hide(window: &Window) {
    if !cfg!(target_os = "macos") || !window.is_fullscreen().unwrap_or(false) {
        let _ = window.hide();
        return;
    }
    // macOS leaves a black screen if a window is hidden in full screen. Leaving that is animated.
    let _ = window.set_fullscreen(false);
    let window = window.clone();
    std::thread::spawn(move || {
        std::thread::sleep(LEAVE_FULL_SCREEN);
        let _ = window.hide();
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::ollama;

    #[test]
    fn closing_asks_once_and_only_with_a_watch_folder() {
        let new = Settings {
            backend: Some(ollama()),
            ..Settings::default()
        };
        assert_eq!(Close::with(&new), Close::Quit);
        let watching = Settings {
            watch_dir: Some("/notes".into()),
            ..new
        };
        assert_eq!(Close::with(&watching), Close::Ask);
        for (keep_running, close) in [(true, Close::Hide), (false, Close::Quit)] {
            let chosen = Settings {
                keep_running: Some(keep_running),
                ..watching.clone()
            };
            assert_eq!(Close::with(&chosen), close);
        }
    }
}
