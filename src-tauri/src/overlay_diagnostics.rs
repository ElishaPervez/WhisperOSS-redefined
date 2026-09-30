//! Window facts only: never record transcript text or credentials.
use tauri::Manager;

pub fn snapshot(app: &tauri::AppHandle, event: &str) {
    let Some(w) = app.get_webview_window("overlay") else {
        crate::applog::log(&format!("overlay-{event} missing-window"));
        return;
    };
    let mut cloaked = 0u32;
    let cloak_result = w.hwnd().ok().map(|handle| unsafe {
        windows::Win32::Graphics::Dwm::DwmGetWindowAttribute(
            windows::Win32::Foundation::HWND(handle.0),
            windows::Win32::Graphics::Dwm::DWMWA_CLOAKED,
            &mut cloaked as *mut _ as *mut core::ffi::c_void,
            std::mem::size_of_val(&cloaked) as u32,
        )
    });
    crate::applog::log(&format!(
        "overlay-{event} visible={:?} minimized={:?} position={:?} size={:?} scale={:?} cloaked={cloaked} cloak_result={cloak_result:?}",
        w.is_visible(), w.is_minimized(), w.outer_position(), w.outer_size(), w.scale_factor(),
    ));
}

pub fn check(operation: &str, result: tauri::Result<()>) {
    if let Err(error) = result {
        crate::applog::log(&format!("overlay-{operation}-failed {error}"));
    }
}
