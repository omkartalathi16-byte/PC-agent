//! Starting programs. Whatever an admin program starts is admin as well, but
//! browsers, VS Code and OneDrive do not work properly that way, and everything
//! they download would have full control too. So an agent that runs as admin
//! keeps its rights for its own work and opens apps the way the person would,
//! unless the app needs admin rights or the request asks for them.

use std::path::{Path, PathBuf};

use windows::core::{HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::{
    DuplicateTokenEx, SecurityImpersonation, TokenPrimary, TOKEN_ADJUST_DEFAULT, TOKEN_ADJUST_SESSIONID, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE,
    TOKEN_QUERY,
};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::{
    FindResourceW, LoadLibraryExW, LoadResource, LockResource, SizeofResource, LOAD_LIBRARY_AS_DATAFILE, LOAD_LIBRARY_AS_IMAGE_RESOURCE,
};
use windows::Win32::System::Threading::{
    CreateProcessWithTokenW, GetExitCodeProcess, OpenProcess, OpenProcessToken, WaitForSingleObject, CREATE_NO_WINDOW, CREATE_PROCESS_LOGON_FLAGS,
    PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, STARTUPINFOW,
};
use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW};
use windows::Win32::UI::WindowsAndMessaging::{AllowSetForegroundWindow, GetShellWindow, GetWindowThreadProcessId, SW_SHOWMINNOACTIVE, SW_SHOWNORMAL};

use crate::win;

/// Opens a program, file or web address. False if there is no such thing.
pub fn open(what: &str, args: &str, quiet: bool, as_admin: bool) -> bool {
    if win::am_admin() && !as_admin && !needs_admin(what) {
        if let Some(opened) = as_person(what, args, quiet) {
            return opened;
        }
    }
    start(what, args, quiet)
}

/// A bare name means a program. Windows would rather open a folder of that name
/// in the current directory: "Claude" became C:\Users\me\Claude.
fn program(what: &str, current: &Path) -> String {
    let bare = !what.contains(['\\', '/', ':', '.']);
    if bare && current.join(what).exists() { format!("{what}.exe") } else { what.to_string() }
}

/// With the rights of this process.
fn start(what: &str, args: &str, quiet: bool) -> bool {
    let (file, params) = (HSTRING::from(program(what, Path::new(""))), HSTRING::from(args));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_FLAG_NO_UI | SEE_MASK_NOASYNC,
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        nShow: if quiet { SW_SHOWMINNOACTIVE.0 } else { SW_SHOWNORMAL.0 },
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut info) }.is_ok()
}

/// What to open travels as hexadecimal digits, so nothing in it can be taken
/// for a quote or a second argument.
fn pack(what: &str, args: &str, quiet: bool) -> String {
    format!("{what}\0{args}\0{quiet}").bytes().map(|b| format!("{b:02x}")).collect()
}

fn unpack(text: &str) -> Option<(String, String, bool)> {
    let bytes: Option<Vec<u8>> = (0..text.len()).step_by(2).map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok()).collect();
    let all = String::from_utf8(bytes?).ok()?;
    let mut parts = all.split('\0').map(str::to_string);
    Some((parts.next()?, parts.next()?, parts.next()? == "true"))
}

/// "pc-agent launch ...": the copy of this program that runs with the person's
/// rights, opens one thing and ends. 0 means it was opened.
pub fn helper(packed: Option<String>) -> i32 {
    let Some((what, args, quiet)) = packed.as_deref().and_then(unpack) else { return 2 };
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
    !start(&what, &args, quiet) as i32
}

/// Opens it with the rights of the desktop, which are those of the person. None
/// if that is not possible, for example because the desktop is not running.
fn as_person(what: &str, args: &str, quiet: bool) -> Option<bool> {
    unsafe {
        let mut pid = 0;
        GetWindowThreadProcessId(GetShellWindow(), Some(&mut pid));
        let shell = Owned(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?);
        let mut token = Owned(HANDLE::default());
        OpenProcessToken(shell.0, TOKEN_DUPLICATE | TOKEN_QUERY, &mut token.0).ok()?;
        let mut mine = Owned(HANDLE::default());
        let access = TOKEN_ASSIGN_PRIMARY | TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ADJUST_DEFAULT | TOKEN_ADJUST_SESSIONID;
        DuplicateTokenEx(token.0, access, None, SecurityImpersonation, TokenPrimary, &mut mine.0).ok()?;

        let exe = std::env::current_exe().ok()?;
        let line = format!("\"{}\" launch {}", exe.display(), pack(what, args, quiet));
        let mut line: Vec<u16> = line.encode_utf16().chain([0]).collect();
        let mut desktop: Vec<u16> = "winsta0\\default\0".encode_utf16().collect();
        let start = STARTUPINFOW { cb: std::mem::size_of::<STARTUPINFOW>() as u32, lpDesktop: PWSTR(desktop.as_mut_ptr()), ..Default::default() };
        let mut child = PROCESS_INFORMATION::default();
        let home = HSTRING::from(std::env::var("USERPROFILE").unwrap_or_else(|_| "C:\\".into()));
        CreateProcessWithTokenW(
            mine.0,
            CREATE_PROCESS_LOGON_FLAGS(0),
            &HSTRING::from(exe.as_path()),
            PWSTR(line.as_mut_ptr()),
            CREATE_NO_WINDOW,
            None,
            &home,
            &start,
            &mut child,
        )
        .ok()?;
        let (process, _thread) = (Owned(child.hProcess), Owned(child.hThread));
        let _ = AllowSetForegroundWindow(child.dwProcessId); // what it opens may come to the front
        let mut code = 0;
        // Still busy after this time: Windows is asking the person something.
        let done = WaitForSingleObject(process.0, 10_000).0 == 0 && GetExitCodeProcess(process.0, &mut code).is_ok();
        Some(!done || code == 0)
    }
}

struct Owned(HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

/// Programs that say themselves that they need admin rights, like Task Manager,
/// the registry editor and most installers. Opened with fewer rights, Windows
/// would ask the person first, and no program can answer that question.
fn needs_admin(what: &str) -> bool {
    let low = what.trim().to_lowercase();
    if low.contains("://") {
        return false;
    }
    if low.ends_with(".msc") {
        return true; // the management consoles: services, devices, disks
    }
    let last = low.rsplit(['\\', '/']).next().unwrap_or(&low);
    let extension = Path::new(last).extension().and_then(|e| e.to_str());
    if extension.is_some_and(|e| e != "exe") {
        return false;
    }
    let name = if extension.is_none() { format!("{last}.exe") } else { last.to_string() };
    let given = Some(PathBuf::from(what.trim())).filter(|p| p.is_absolute() && p.is_file());
    let folders = std::env::var_os("PATH").unwrap_or_default();
    let found = given.or_else(|| std::env::split_paths(&folders).map(|dir| dir.join(&name)).find(|p| p.is_file()));
    // Task Manager and some other parts of Windows raise themselves.
    let signs = ["requireAdministrator", "highestAvailable", "autoElevate>true"];
    found.and_then(|p| manifest(&p)).is_some_and(|m| signs.iter().any(|s| m.contains(s)))
}

/// The part of a program that tells Windows what it needs.
fn manifest(exe: &Path) -> Option<String> {
    unsafe {
        let module = LoadLibraryExW(&HSTRING::from(exe), None, LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_AS_IMAGE_RESOURCE).ok()?;
        let read = || {
            let number = |n: usize| PCWSTR(n as *const u16);
            let found = FindResourceW(module, number(1), number(24)); // the first manifest
            let size = SizeofResource(module, found) as usize;
            let data = LockResource(LoadResource(module, found).ok()?) as *const u8;
            (size > 0 && !data.is_null()).then(|| String::from_utf8_lossy(std::slice::from_raw_parts(data, size)).into_owned())
        };
        let text = read();
        let _ = windows::Win32::Foundation::FreeLibrary(module);
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_which_programs_need_admin_rights() {
        for yes in ["taskmgr", "Regedit.exe", "services.msc", "C:\\Windows\\System32\\Taskmgr.exe"] {
            assert!(needs_admin(yes), "{yes}");
        }
        for no in ["notepad", "cmd.exe", "https://example.com/setup.exe", "C:\\Users\\me\\report.docx", "ms-settings:display", "no such program"] {
            assert!(!needs_admin(no), "{no}");
        }
    }

    #[test]
    fn a_folder_is_not_taken_for_a_program() {
        let here = std::env::temp_dir().join(format!("pc-agent-names-{}", std::process::id()));
        std::fs::create_dir_all(here.join("Claude")).unwrap();
        let found = ["Claude", "notepad", "C:\\Users"].map(|n| program(n, &here));
        let _ = std::fs::remove_dir_all(&here);
        assert_eq!(found, ["Claude.exe", "notepad", "C:\\Users"]);
    }

    #[test]
    fn nothing_is_lost_on_the_way_to_the_helper() {
        let args = "--app=\"https://x.y/?a=1&b=2\" 'q' \\\" नमस्ते";
        assert_eq!(unpack(&pack("C:\\My Files\\a.exe", args, true)), Some(("C:\\My Files\\a.exe".into(), args.into(), true)));
        assert_eq!(unpack("zz"), None);
        assert_eq!(unpack("616"), None);
        assert_eq!(helper(Some("nonsense".into())), 2);
    }
}
