use windows::Win32::Foundation::HWND;

/// Reassert actual Z order, even when Windows' style bit already says topmost.
/// Tauri's cached always-on-top setter can skip this work when called with true
/// again. Never activate the overlay: pasted text belongs in the user's app.
pub fn restore_topmost(hwnd: HWND) -> windows::core::Result<()> {
    use windows::Win32::UI::WindowsAndMessaging::{
        SetWindowPos, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    };
    unsafe {
        SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::w;
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::WindowsAndMessaging::*;

    struct TestWindow(HWND);
    impl Drop for TestWindow {
        fn drop(&mut self) {
            unsafe {
                let _ = DestroyWindow(self.0);
            }
        }
    }

    unsafe fn above(a: HWND, b: HWND) -> bool {
        let mut cursor = a;
        while let Ok(next) = GetWindow(cursor, GW_HWNDNEXT) {
            if next.0.is_null() {
                break;
            }
            if next == b {
                return true;
            }
            cursor = next;
        }
        false
    }

    #[test]
    fn restores_actual_order_when_topmost_style_is_already_set_without_stealing_focus() {
        unsafe {
            let make = || {
                TestWindow(
                    CreateWindowExW(
                        WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                        w!("STATIC"),
                        w!("WhisperOSS overlay regression"),
                        WS_POPUP,
                        -30000,
                        -30000,
                        120,
                        36,
                        None,
                        None,
                        None,
                        None,
                    )
                    .unwrap(),
                )
            };
            let blocker = make();
            let overlay = make();
            let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
            SetWindowPos(overlay.0, Some(HWND_BOTTOM), 0, 0, 0, 0, flags).unwrap();
            // Reproduce the observed mismatch: the style says topmost, but
            // the actual window order still places ordinary windows above it.
            let style = GetWindowLongW(overlay.0, GWL_EXSTYLE);
            SetWindowLongW(overlay.0, GWL_EXSTYLE, style | WS_EX_TOPMOST.0 as i32);
            let _ = ShowWindow(blocker.0, SW_SHOWNOACTIVATE);
            let _ = ShowWindow(overlay.0, SW_SHOWNOACTIVATE);
            assert!(
                above(blocker.0, overlay.0),
                "fixture must reproduce a covered overlay"
            );
            let focus = GetForegroundWindow();
            let mut before = RECT::default();
            GetWindowRect(overlay.0, &mut before).unwrap();

            restore_topmost(overlay.0).unwrap();

            assert!(
                above(overlay.0, blocker.0),
                "overlay must rise above ordinary windows"
            );
            assert_eq!(GetForegroundWindow(), focus, "typing focus must stay put");
            let mut after = RECT::default();
            GetWindowRect(overlay.0, &mut after).unwrap();
            assert_eq!(before, after, "position and size must stay put");
        }
    }
}
