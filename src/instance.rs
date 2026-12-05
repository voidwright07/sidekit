//! Single-instance lock and instant wakeup for repeat launches.
//!
//! SideKit stays resident in the system tray / menu bar by default. Checking
//! for an existing instance at the very top of `main()` — before initializing
//! GPUI, DirectX, DirectWrite or fonts — lets repeat launches bring the
//! running window forward in a few milliseconds instead of cold-booting a
//! second GPU process (and avoids duplicate tray icons and hotkey conflicts).

pub enum Acquire {
    /// Another instance is already running and has been asked to come forward.
    HandedOff,
    /// This process owns the single-instance lock.
    Primary(Instance),
}

fn bypassed() -> bool {
    std::env::var_os("SIDEKIT_OPEN").is_some()
        || std::env::var_os("SIDEKIT_NO_SINGLE_INSTANCE").is_some()
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicPtr, Ordering};
    use std::thread;
    use std::time::Duration;

    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND, LPARAM, LRESULT, WPARAM,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Threading::CreateMutexW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AllowSetForegroundWindow, CreateWindowExW, DefWindowProcW, DispatchMessageW,
        FindWindowExW, GetMessageW, GetWindowThreadProcessId, HWND_MESSAGE, MSG, PostMessageW,
        PostQuitMessage, RegisterClassW, WM_APP, WM_CLOSE, WNDCLASSW,
    };

    use super::{Acquire, bypassed};

    const WM_SIDEKIT_SHOW: u32 = WM_APP + 0x53;

    // UTF-16 null-terminated names.
    const MUTEX_NAME: &[u16] = &[
        b'L' as u16, b'o' as u16, b'c' as u16, b'a' as u16, b'l' as u16, b'\\' as u16,
        b'S' as u16, b'i' as u16, b'd' as u16, b'e' as u16, b'K' as u16, b'i' as u16,
        b't' as u16, b'.' as u16, b'S' as u16, b'i' as u16, b'n' as u16, b'g' as u16,
        b'l' as u16, b'e' as u16, b'I' as u16, b'n' as u16, b's' as u16, b't' as u16,
        b'a' as u16, b'n' as u16, b'c' as u16, b'e' as u16, b'.' as u16, b'v' as u16,
        b'1' as u16, 0,
    ];

    const CLASS_NAME: &[u16] = &[
        b'S' as u16, b'i' as u16, b'd' as u16, b'e' as u16, b'K' as u16, b'i' as u16,
        b't' as u16, b'S' as u16, b'i' as u16, b'n' as u16, b'g' as u16, b'l' as u16,
        b'e' as u16, b'I' as u16, b'n' as u16, b's' as u16, b't' as u16, b'a' as u16,
        b'n' as u16, b'c' as u16, b'e' as u16, 0,
    ];

    static WAKE_TX: OnceLock<async_channel::Sender<()>> = OnceLock::new();
    static LISTENER_HWND: AtomicPtr<c_void> = AtomicPtr::new(null_mut());

    pub struct Instance {
        mutex: HANDLE,
    }

    impl Instance {
        fn disabled() -> Self {
            Self { mutex: null_mut() }
        }

        pub fn acquire() -> Acquire {
            if bypassed() {
                return Acquire::Primary(Self::disabled());
            }
            unsafe {
                let handle = CreateMutexW(null(), 0, MUTEX_NAME.as_ptr());
                if handle.is_null() {
                    return Acquire::Primary(Self::disabled());
                }
                if GetLastError() == ERROR_ALREADY_EXISTS {
                    CloseHandle(handle);
                    if notify_existing() {
                        return Acquire::HandedOff;
                    }
                    // The existing process did not expose its window in time;
                    // continue starting so the user is never left without a window.
                    return Acquire::Primary(Self::disabled());
                }
                Acquire::Primary(Self { mutex: handle })
            }
        }

        pub fn start_listener(&mut self) -> async_channel::Receiver<()> {
            let (tx, rx) = async_channel::unbounded();
            if self.mutex.is_null() {
                // Keep the sender alive so any receiver simply waits forever.
                std::mem::forget(tx);
                return rx;
            }
            let _ = WAKE_TX.set(tx);
            thread::Builder::new()
                .name("sidekit-instance".into())
                .spawn(run_message_loop)
                .ok();
            rx
        }
    }

    impl Drop for Instance {
        fn drop(&mut self) {
            let hwnd = LISTENER_HWND.swap(null_mut(), Ordering::AcqRel) as HWND;
            if !hwnd.is_null() {
                unsafe {
                    PostMessageW(hwnd, WM_CLOSE, 0, 0);
                }
            }
            if !self.mutex.is_null() {
                unsafe {
                    CloseHandle(self.mutex);
                }
                self.mutex = null_mut();
            }
        }
    }

    unsafe fn notify_existing() -> bool {
        // Retry briefly in case the primary instance is still spinning up its listener thread.
        for attempt in 0..40 {
            let hwnd = unsafe { FindWindowExW(HWND_MESSAGE, null_mut(), CLASS_NAME.as_ptr(), null()) };
            if !hwnd.is_null() {
                let mut pid = 0u32;
                unsafe {
                    GetWindowThreadProcessId(hwnd, &mut pid);
                    if pid != 0 {
                        AllowSetForegroundWindow(pid);
                    }
                    PostMessageW(hwnd, WM_SIDEKIT_SHOW, 0, 0);
                }
                return true;
            }
            if attempt < 39 {
                thread::sleep(Duration::from_millis(5));
            }
        }
        false
    }

    fn run_message_loop() {
        unsafe {
            let hinstance = GetModuleHandleW(null());
            let wc = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(wndproc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: null_mut(),
                hCursor: null_mut(),
                hbrBackground: null_mut(),
                lpszMenuName: null(),
                lpszClassName: CLASS_NAME.as_ptr(),
            };
            RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                0,
                CLASS_NAME.as_ptr(),
                null(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                null_mut(),
                hinstance,
                null(),
            );
            if hwnd.is_null() {
                return;
            }
            LISTENER_HWND.store(hwnd as *mut c_void, Ordering::Release);
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                DispatchMessageW(&msg);
            }
        }
    }

    unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if msg == WM_SIDEKIT_SHOW {
            if let Some(tx) = WAKE_TX.get() {
                let _ = tx.try_send(());
            }
            return 0;
        }
        if msg == WM_CLOSE {
            unsafe { PostQuitMessage(0) };
            return 0;
        }
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }
}

#[cfg(unix)]
mod imp {
    use std::io::Write;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::PathBuf;
    use std::thread;

    use super::{Acquire, bypassed};

    pub struct Instance {
        path: Option<PathBuf>,
        listener: Option<UnixListener>,
    }

    fn socket_path() -> PathBuf {
        if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
            return PathBuf::from(dir).join("sidekit.sock");
        }
        let user = std::env::var("USER").unwrap_or_else(|_| "user".into());
        std::env::temp_dir().join(format!("sidekit-{user}.sock"))
    }

    impl Instance {
        fn disabled() -> Self {
            Self { path: None, listener: None }
        }

        pub fn acquire() -> Acquire {
            if bypassed() {
                return Acquire::Primary(Self::disabled());
            }
            let path = socket_path();
            if let Ok(mut stream) = UnixStream::connect(&path) {
                let _ = stream.write_all(b"show\n");
                return Acquire::HandedOff;
            }
            let _ = std::fs::remove_file(&path);
            match UnixListener::bind(&path) {
                Ok(listener) => Acquire::Primary(Self { path: Some(path), listener: Some(listener) }),
                Err(_) => Acquire::Primary(Self::disabled()),
            }
        }

        pub fn start_listener(&mut self) -> async_channel::Receiver<()> {
            let (tx, rx) = async_channel::unbounded();
            let Some(listener) = self.listener.take() else {
                std::mem::forget(tx);
                return rx;
            };
            thread::Builder::new()
                .name("sidekit-instance".into())
                .spawn(move || {
                    for conn in listener.incoming() {
                        if conn.is_ok() {
                            let _ = tx.try_send(());
                        }
                    }
                })
                .ok();
            rx
        }
    }

    impl Drop for Instance {
        fn drop(&mut self) {
            if let Some(path) = self.path.take() {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

#[cfg(not(any(windows, unix)))]
mod imp {
    use super::Acquire;

    pub struct Instance;

    impl Instance {
        pub fn acquire() -> Acquire {
            Acquire::Primary(Self)
        }

        pub fn start_listener(&mut self) -> async_channel::Receiver<()> {
            let (tx, rx) = async_channel::unbounded();
            std::mem::forget(tx);
            rx
        }
    }
}

pub use imp::Instance;
