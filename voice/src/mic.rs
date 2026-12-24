//! Whether another app is using the microphone right now. Windows keeps count
//! for its privacy settings, so nobody has to look at the app's window.

use windows::core::{w, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HWND};
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_QWORD};
use windows::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION};
use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;

use crate::ui::wide;

/// Where Windows keeps the note about one app.
pub struct Usage(String);

impl Usage {
    /// `window` is a window number, as pc-agent gives it.
    pub fn of(window: &str) -> Option<Usage> {
        let mut pid = 0;
        unsafe { GetWindowThreadProcessId(HWND(window.parse::<isize>().ok()? as _), Some(&mut pid)) };
        let mut path = [0u16; 1024];
        let mut len = path.len() as u32;
        unsafe {
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let named = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(path.as_mut_ptr()), &mut len);
            let _ = CloseHandle(process);
            named.ok()?;
        }
        Some(Usage(entry(&String::from_utf16_lossy(&path[..len as usize]))))
    }

    /// None if Windows has no note, because the app never used the microphone.
    pub fn now(&self) -> Option<bool> {
        let key = wide(&format!(r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\microphone\{}", self.0));
        let mut stopped = 0u64;
        let mut size = 8u32;
        let got = unsafe { RegGetValueW(HKEY_CURRENT_USER, PCWSTR(key.as_ptr()), w!("LastUsedTimeStop"), RRF_RT_REG_QWORD, None, Some(&mut stopped as *mut u64 as _), Some(&mut size)) };
        (got == ERROR_SUCCESS).then_some(stopped == 0)
    }
}

/// Store apps are noted by package (`Claude_pzs8sxrjxfjjc`), others by their path.
fn entry(exe: &str) -> String {
    let package = exe.split('\\').skip_while(|p| !p.eq_ignore_ascii_case("WindowsApps")).nth(1);
    // Name_version_architecture_resources_publisher
    match package.and_then(|p| Some((p.split_once('_')?.0, p.rsplit_once('_')?.1))) {
        Some((name, publisher)) => format!("{name}_{publisher}"),
        None => format!(r"NonPackaged\{}", exe.replace('\\', "#")),
    }
}

#[cfg(test)]
mod tests {
    use super::entry;

    #[test]
    fn names_as_windows_writes_them() {
        assert_eq!(entry(r"C:\Program Files\WindowsApps\Claude_1.2581.0.0_x64__pzs8sxrjxfjjc\app\claude.exe"), "Claude_pzs8sxrjxfjjc");
        assert_eq!(entry(r"C:\Apps\Muse\muse.exe"), r"NonPackaged\C:#Apps#Muse#muse.exe");
    }
}
