use std::sync::OnceLock;
use tauri::{AppHandle, Runtime};
use windows::core::PCWSTR;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, OpenEventW, SetEvent, WaitForSingleObject, EVENT_MODIFY_STATE,
    INFINITE,
};

static MUTEX: OnceLock<usize> = OnceLock::new();
static GUI_MUTEX: OnceLock<usize> = OnceLock::new();
static CLI_MUTEX: OnceLock<usize> = OnceLock::new();

fn named_object_name(name: &str) -> Vec<u16> {
    let name = if let Some(data_dir) = std::env::var_os("NODESEND_DEV_DATA_DIR") {
        use sha2::{Digest, Sha256};

        let normalized = std::path::PathBuf::from(data_dir)
            .to_string_lossy()
            .to_lowercase();
        let digest = Sha256::digest(normalized.as_bytes());
        format!("Global\\NodeSend.{name}.{digest:x}")
    } else {
        format!("Global\\NodeSend.{name}")
    };
    name.encode_utf16().chain(std::iter::once(0)).collect()
}

fn activation_event_name() -> Vec<u16> {
    named_object_name("Activate")
}

pub fn acquire() -> bool {
    acquire_inner(true)
}

pub fn acquire_without_activation() -> bool {
    acquire_inner(false)
}

pub fn acquire_cli() -> bool {
    unsafe {
        let name = named_object_name("CliEntry");
        let Ok(handle) = CreateMutexW(None, false, PCWSTR(name.as_ptr())) else {
            return false;
        };
        if windows::Win32::Foundation::GetLastError().0 == 183 {
            let _ = CloseHandle(handle);
            return false;
        }
        let _ = CLI_MUTEX.set(handle.0 as usize);
        true
    }
}

pub fn acquire_gui() -> bool {
    unsafe {
        let name = named_object_name("GuiInstance");
        let Ok(handle) = CreateMutexW(None, false, PCWSTR(name.as_ptr())) else {
            return false;
        };
        if windows::Win32::Foundation::GetLastError().0 == 183 {
            let _ = CloseHandle(handle);
            let event_name = activation_event_name();
            if let Ok(event) = OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(event_name.as_ptr())) {
                let _ = SetEvent(event);
                let _ = CloseHandle(event);
            }
            return false;
        }
        let _ = GUI_MUTEX.set(handle.0 as usize);
        true
    }
}

fn acquire_inner(activate: bool) -> bool {
    unsafe {
        let name = named_object_name("SingleInstance");
        let Ok(handle) = CreateMutexW(None, false, PCWSTR(name.as_ptr())) else {
            return true;
        };
        if windows::Win32::Foundation::GetLastError().0 == 183 {
            let _ = CloseHandle(handle);
            if activate {
                let event_name = activation_event_name();
                if let Ok(event) =
                    OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(event_name.as_ptr()))
                {
                    let _ = SetEvent(event);
                    let _ = CloseHandle(event);
                }
            }
            return false;
        }
        let _ = MUTEX.set(handle.0 as usize);
        true
    }
}

pub fn start_listener<R: Runtime>(app: AppHandle<R>) {
    std::thread::spawn(move || unsafe {
        let event_name = activation_event_name();
        let Ok(event) = CreateEventW(None, false, false, PCWSTR(event_name.as_ptr())) else {
            return;
        };
        loop {
            if WaitForSingleObject(event, INFINITE).0 == 0 {
                let handle = app.clone();
                let app_handle = handle.clone();
                let _ = handle.run_on_main_thread(move || {
                    crate::tray::show_main(&app_handle);
                });
            }
        }
    });
}
