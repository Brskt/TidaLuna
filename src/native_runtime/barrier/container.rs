//! The Windows side: an AppContainer per plugin, which opens its folder and nothing else. The app
//! makes the container and opens the folder to it, then the launcher runs Bun inside.

use std::ffi::{OsStr, OsString, c_void};
use std::io;
use std::mem::offset_of;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::path::Path;
use std::ptr::{null, null_mut};

use sha2::{Digest, Sha256};
use tokio::process::Command;
use windows_sys::Win32::Foundation::{ERROR_SUCCESS, LocalFree, WAIT_OBJECT_0};
use windows_sys::Win32::Security::Authorization::{
    EXPLICIT_ACCESS_W, GetNamedSecurityInfoW, NO_MULTIPLE_TRUSTEE, SE_FILE_OBJECT, SET_ACCESS,
    SetEntriesInAclW, SetNamedSecurityInfoW, TRUSTEE_IS_SID, TRUSTEE_IS_UNKNOWN, TRUSTEE_W,
};
use windows_sys::Win32::Security::Isolation::{
    CreateAppContainerProfile, DeleteAppContainerProfile, DeriveAppContainerSidFromAppContainerName,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_FLAGS, ACE_HEADER, ACL, CreateWellKnownSid, DACL_SECURITY_INFORMATION,
    EqualSid, FreeSid, GetAce, INHERIT_ONLY_ACE, NO_INHERITANCE, PSECURITY_DESCRIPTOR, PSID,
    SECURITY_CAPABILITIES, SECURITY_MAX_SID_SIZE, SID_AND_ATTRIBUTES,
    SUB_CONTAINERS_AND_OBJECTS_INHERIT, WinCapabilityInternetClientSid,
};
use windows_sys::Win32::Storage::FileSystem::{DELETE, FILE_ALL_ACCESS, WRITE_DAC, WRITE_OWNER};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, INFINITE, InitializeProcThreadAttributeList,
    LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
    PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, PROCESS_INFORMATION, ResumeThread,
    STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess, UpdateProcThreadAttribute,
    WaitForSingleObject,
};

use super::job::Job;
use super::{Reach, launcher};

// `windows-sys` keeps these two behind a feature of their own.
const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
const SE_GROUP_ENABLED: u32 = 4;

const SID_WORDS: usize = SECURITY_MAX_SID_SIZE as usize / size_of::<u32>();

/// `HRESULT_FROM_WIN32(ERROR_ALREADY_EXISTS)`.
const ALREADY_EXISTS: i32 = 0x8007_00B7_u32 as i32;

/// Everything but the right to change who else has any.
const ITS_FILES: u32 = FILE_ALL_ACCESS & !(WRITE_DAC | WRITE_OWNER);

/// The two entries of a plugin on its folder: one for the folder itself, one for what is below. It
/// cannot delete the first, having no right to make it again.
const ENTRIES: [(u32, ACE_FLAGS); 2] = [
    (ITS_FILES & !DELETE, NO_INHERITANCE),
    (
        ITS_FILES,
        SUB_CONTAINERS_AND_OBJECTS_INHERIT | INHERIT_ONLY_ACE,
    ),
];

pub(super) fn command(bun: &Path, reach: Reach, data_dir: &Path) -> io::Result<Command> {
    let name = prepare(data_dir)?;
    let mut cmd = launcher::command()?;
    cmd.arg(name).arg(launcher::spelled(reach)).arg(bun);
    Ok(cmd)
}

/// Makes the plugin's container and opens its folder to it. Done here, in the app, for a failure to
/// reach the plugin's registration. Windows fails some of these calls when two run at once for one
/// container; `Hosts` starts one process at a time.
fn prepare(data_dir: &Path) -> io::Result<String> {
    std::fs::create_dir_all(data_dir)?;
    let data_dir = std::fs::canonicalize(data_dir)?;
    let name = name_for(&data_dir);
    let sid = make(&name)?;
    open_folder(&data_dir, &sid)?;
    Ok(name)
}

/// Removes what Windows keeps of a plugin's container. Its folder stays, with an entry that names
/// the same container if the plugin comes back.
pub(crate) fn forget(data_dir: &Path) -> io::Result<()> {
    let Ok(data_dir) = std::fs::canonicalize(data_dir) else {
        // Never started: no container.
        return Ok(());
    };
    let name = wide(name_for(&data_dir).as_ref())?;
    // SAFETY: the name ends with a NUL. A container that is not there is a success.
    succeeded(unsafe { DeleteAppContainerProfile(name.as_ptr()) })
}

/// One container per folder, and one folder per container: a plugin must not read another's. The
/// canonical path has the upper and lower case of the disk. A name holds 64 characters.
fn name_for(canonical: &Path) -> String {
    let digest = Sha256::digest(canonical.as_os_str().as_encoded_bytes());
    format!(
        "tidalunar-native-{}",
        base16ct::lower::encode_string(&digest[..16])
    )
}

fn wide(s: &OsStr) -> io::Result<Vec<u16>> {
    let mut units: Vec<u16> = s.encode_wide().collect();
    if units.contains(&0) {
        return Err(io::Error::other("a NUL in a string for Windows"));
    }
    units.push(0);
    Ok(units)
}

fn succeeded(hresult: i32) -> io::Result<()> {
    if hresult < 0 {
        return Err(io::Error::other(format!("HRESULT {hresult:#010x}")));
    }
    Ok(())
}

fn code(error: u32) -> io::Result<()> {
    if error != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(error as i32));
    }
    Ok(())
}

struct Sid(PSID);

impl Drop for Sid {
    fn drop(&mut self) {
        // SAFETY: the two calls that make one hand it over to `FreeSid`.
        unsafe { FreeSid(self.0) };
    }
}

/// The container of this name, made on the plugin's first launch.
fn make(name: &str) -> io::Result<Sid> {
    let (wide_name, title) = (wide(name.as_ref())?, wide("TidaLunar plugin".as_ref())?);
    let mut sid: PSID = null_mut();
    // SAFETY: the strings end with a NUL, and the call fills `sid` when it succeeds. The container
    // takes no capability.
    let made = unsafe {
        CreateAppContainerProfile(
            wide_name.as_ptr(),
            title.as_ptr(),
            title.as_ptr(),
            null(),
            0,
            &raw mut sid,
        )
    };
    if made == ALREADY_EXISTS {
        return find(name.as_ref());
    }
    succeeded(made)?;
    Ok(Sid(sid))
}

/// A container's SID comes from its name alone.
fn find(name: &OsStr) -> io::Result<Sid> {
    let name = wide(name)?;
    let mut sid: PSID = null_mut();
    // SAFETY: the name ends with a NUL, and the call fills `sid` when it succeeds.
    succeeded(unsafe { DeriveAppContainerSidFromAppContainerName(name.as_ptr(), &raw mut sid) })?;
    Ok(Sid(sid))
}

/// What Windows hands over to `LocalFree`.
struct Local(*mut c_void);

impl Drop for Local {
    fn drop(&mut self) {
        // SAFETY: each one comes from a call documented to want this, and is freed once.
        unsafe { LocalFree(self.0) };
    }
}

/// Opens the folder, and all that is or will be in it, to the container.
fn open_folder(dir: &Path, sid: &Sid) -> io::Result<()> {
    let mut path = wide(dir.as_os_str())?;
    let mut list: *mut ACL = null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: the path ends with a NUL. `list` points into `descriptor`, freed at the end.
    code(unsafe {
        GetNamedSecurityInfoW(
            path.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            &raw mut list,
            null_mut(),
            &raw mut descriptor,
        )
    })?;
    let _descriptor = Local(descriptor);
    // Opening it again would rewrite the list of every file in it.
    if is_open(list, sid) {
        return Ok(());
    }
    let entries = ENTRIES.map(|(rights, inheritance)| EXPLICIT_ACCESS_W {
        grfAccessPermissions: rights,
        grfAccessMode: SET_ACCESS,
        grfInheritance: inheritance,
        Trustee: TRUSTEE_W {
            pMultipleTrustee: null_mut(),
            MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_UNKNOWN,
            ptstrName: sid.0.cast(),
        },
    });
    let mut opened: *mut ACL = null_mut();
    // SAFETY: the entries are live for the call, as many as it is told, and the list is the one read
    // above.
    code(unsafe {
        SetEntriesInAclW(
            entries.len() as u32,
            entries.as_ptr(),
            list,
            &raw mut opened,
        )
    })?;
    let _opened = Local(opened.cast());
    // SAFETY: the path ends with a NUL, and the list is the one just made. The owner, the group and
    // the audit list are left alone.
    code(unsafe {
        SetNamedSecurityInfoW(
            path.as_mut_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            opened,
            null(),
        )
    })
}

/// Does `list` already hold the entries `open_folder` adds?
fn is_open(list: *const ACL, sid: &Sid) -> bool {
    !list.is_null() && ENTRIES.iter().all(|entry| holds(list, sid, *entry))
}

/// `list` is not null.
fn holds(list: *const ACL, sid: &Sid, (allowed, flags): (u32, ACE_FLAGS)) -> bool {
    // SAFETY: Windows returned the list, live in the caller.
    let count = u32::from(unsafe { (*list).AceCount });
    (0..count).any(|index| {
        let mut ace: *mut c_void = null_mut();
        // SAFETY: the index is below the count.
        if unsafe { GetAce(list, index, &raw mut ace) } == 0 {
            return false;
        }
        // SAFETY: every entry starts with this header.
        let header = unsafe { ace.cast::<ACE_HEADER>().read() };
        if header.AceType != ACCESS_ALLOWED_ACE_TYPE || u32::from(header.AceFlags) != flags {
            return false;
        }
        // SAFETY: an entry that allows holds its rights, then a SID as long as it needs. Both are
        // read where they are, past the end of the struct for the second.
        unsafe {
            let rights = ace.byte_add(offset_of!(ACCESS_ALLOWED_ACE, Mask));
            let its_sid = ace.byte_add(offset_of!(ACCESS_ALLOWED_ACE, SidStart));
            rights.cast::<u32>().read() == allowed && EqualSid(its_sid, sid.0) != 0
        }
    })
}

/// Runs Bun in the container and ends as it does. Bun ends with this process, and this process with
/// the app, each through the job it is in.
pub(super) fn run_bun(mut args: impl Iterator<Item = OsString>) -> io::Result<i32> {
    let (Some(container), Some(reach), Some(bun)) = (args.next(), args.next(), args.next()) else {
        return Err(io::Error::other("an argument is missing"));
    };
    let reach = launcher::reach(&reach)?;
    let job = Job::for_one()?;
    let sid = find(&container)?;
    let desktop = diag_alt_desktop(&sid)?;
    let (process, thread) = start_suspended(&bun, args, &sid, reach, desktop)?;
    if let Err(e) = job.add(process.as_raw_handle()) {
        // SAFETY: the handle is live. Left alone, the process would stay, suspended.
        unsafe { TerminateProcess(process.as_raw_handle(), 1) };
        return Err(e);
    }
    let mut status = 0;
    // SAFETY: both handles are live, and the thread was suspended once.
    let ended = unsafe {
        ResumeThread(thread.as_raw_handle()) != u32::MAX
            && WaitForSingleObject(process.as_raw_handle(), INFINITE) == WAIT_OBJECT_0
            && GetExitCodeProcess(process.as_raw_handle(), &raw mut status) != 0
    };
    if !ended {
        return Err(io::Error::last_os_error());
    }
    Ok(status as i32)
}

/// DIAG branch only: with `TIDALUNAR_DIAG_ALT_DESKTOP` set, a window station and a desktop of their
/// own for Bun, open to its container and to this user. Their handles stay open with this process.
fn diag_alt_desktop(sid: &Sid) -> io::Result<Option<Vec<u16>>> {
    use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, GENERIC_READ, GetLastError};
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{
        GetTokenInformation, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::Storage::FileSystem::READ_CONTROL;
    use windows_sys::Win32::System::StationsAndDesktops::{
        CreateDesktopW, CreateWindowStationW, DESKTOP_CREATEWINDOW, DESKTOP_READOBJECTS,
        DESKTOP_WRITEOBJECTS, GetProcessWindowStation, GetUserObjectInformationW,
        SetProcessWindowStation, UOI_NAME,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        WINSTA_CREATEDESKTOP, WINSTA_READATTRIBUTES,
    };

    if std::env::var_os("TIDALUNAR_DIAG_ALT_DESKTOP").is_none() {
        return Ok(None);
    }
    let sid_string = |psid: PSID| -> io::Result<String> {
        let mut text: *mut u16 = null_mut();
        // SAFETY: the call fills `text` with a string for `LocalFree` when it succeeds.
        if unsafe { ConvertSidToStringSidW(psid, &raw mut text) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let _free = Local(text.cast());
        // SAFETY: the string ends with a NUL.
        let len = (0..).take_while(|&i| unsafe { *text.add(i) } != 0).count();
        // SAFETY: `len` units before the NUL.
        Ok(String::from_utf16_lossy(unsafe {
            std::slice::from_raw_parts(text, len)
        }))
    };
    let mut token = null_mut();
    // SAFETY: the pseudo handle of this process, and an out pointer.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call handed the handle over.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let mut buffer = [0u64; 64];
    let mut size = 0;
    // SAFETY: the buffer has the size it says, aligned for a TOKEN_USER.
    let asked = unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buffer.as_mut_ptr().cast(),
            size_of_val(&buffer) as u32,
            &raw mut size,
        )
    };
    if asked == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call wrote a TOKEN_USER at the start of the buffer.
    let user = sid_string(unsafe { (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid })?;
    let container = sid_string(sid.0)?;
    let sddl = format!("D:(A;;GA;;;SY)(A;;GA;;;{user})(A;;GA;;;{container})");
    let sddl = wide(sddl.as_ref())?;
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: the string ends with a NUL; the call fills `descriptor` for `LocalFree`.
    let converted = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &raw mut descriptor,
            null_mut(),
        )
    };
    if converted == 0 {
        return Err(io::Error::last_os_error());
    }
    let _descriptor = Local(descriptor);
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    // SAFETY: a null name asks Windows for one; the attributes live past the calls.
    let mut station = unsafe {
        CreateWindowStationW(
            null(),
            0,
            GENERIC_READ | WINSTA_CREATEDESKTOP as u32,
            &raw const attributes,
        )
    };
    // SAFETY: as above, with fewer rights, as Chromium retries.
    if station.is_null() && unsafe { GetLastError() } == ERROR_ACCESS_DENIED {
        station = unsafe {
            CreateWindowStationW(
                null(),
                0,
                (WINSTA_READATTRIBUTES | WINSTA_CREATEDESKTOP) as u32,
                &raw const attributes,
            )
        };
    }
    if station.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a desktop is made in the station of the caller: switch to the new one, then back.
    let own = unsafe { GetProcessWindowStation() };
    if unsafe { SetProcessWindowStation(station) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let desktop_name = wide("luna_diag".as_ref())?;
    // SAFETY: the name ends with a NUL; the attributes live past the call.
    let desktop = unsafe {
        CreateDesktopW(
            desktop_name.as_ptr(),
            null(),
            null(),
            0,
            DESKTOP_CREATEWINDOW | DESKTOP_READOBJECTS | DESKTOP_WRITEOBJECTS | READ_CONTROL,
            &raw const attributes,
        )
    };
    let made = if desktop.is_null() {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    };
    // SAFETY: the station this process was on.
    unsafe { SetProcessWindowStation(own) };
    made?;
    let mut name = [0u16; 256];
    let mut needed = 0;
    // SAFETY: the buffer has the size it says.
    let named = unsafe {
        GetUserObjectInformationW(
            station,
            UOI_NAME,
            name.as_mut_ptr().cast(),
            size_of_val(&name) as u32,
            &raw mut needed,
        )
    };
    if named == 0 {
        return Err(io::Error::last_os_error());
    }
    let len = name.iter().position(|&u| u == 0).unwrap_or(name.len());
    let full = format!("{}\\luna_diag", String::from_utf16_lossy(&name[..len]));
    eprintln!("diag desktop: {full}");
    wide(full.as_ref()).map(Some)
}

/// The attributes of a process to be, in a buffer aligned as Windows wants.
struct Attributes(Vec<u64>);

impl Attributes {
    fn with_room_for(count: u32) -> io::Result<Self> {
        let mut size = 0;
        // SAFETY: no list asks for the size, and fails by design.
        unsafe { InitializeProcThreadAttributeList(null_mut(), count, 0, &raw mut size) };
        let mut buffer = vec![0u64; size.div_ceil(size_of::<u64>())];
        // SAFETY: the buffer holds `size` bytes.
        let made = unsafe {
            InitializeProcThreadAttributeList(buffer.as_mut_ptr().cast(), count, 0, &raw mut size)
        };
        if made == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(buffer))
    }

    fn as_ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.0.as_mut_ptr().cast()
    }

    /// # Safety
    /// `T` is what `attribute` takes, and `value` outlives the list.
    unsafe fn set<T>(&mut self, attribute: u32, value: &T) -> io::Result<()> {
        // SAFETY: the list is initialised, and the caller answers for `value`.
        let set = unsafe {
            UpdateProcThreadAttribute(
                self.as_ptr(),
                0,
                attribute as usize,
                std::ptr::from_ref(value).cast(),
                size_of::<T>(),
                null_mut(),
                null(),
            )
        };
        if set == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: initialised when it was made, deleted once.
        unsafe { DeleteProcThreadAttributeList(self.as_ptr()) };
    }
}

/// The capability to reach the internet, which opens no address of this machine or of its private
/// network.
fn internet_client() -> io::Result<[u32; SID_WORDS]> {
    let mut sid = [0; SID_WORDS];
    let mut size = size_of_val(&sid) as u32;
    // SAFETY: the buffer has the size it says, the largest a SID takes, and the alignment of one.
    let made = unsafe {
        CreateWellKnownSid(
            WinCapabilityInternetClientSid,
            null_mut(),
            sid.as_mut_ptr().cast(),
            &raw mut size,
        )
    };
    if made == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(sid)
}

/// Bun in the container, with this process's pipes, environment and folder, before its first
/// instruction. No other handle crosses.
fn start_suspended(
    bun: &OsStr,
    args: impl Iterator<Item = OsString>,
    sid: &Sid,
    reach: Reach,
    mut desktop: Option<Vec<u16>>,
) -> io::Result<(OwnedHandle, OwnedHandle)> {
    let mut internet = internet_client()?;
    let mut capability = SID_AND_ATTRIBUTES {
        Sid: internet.as_mut_ptr().cast(),
        Attributes: SE_GROUP_ENABLED,
    };
    // Windows refuses a pointer to an empty list: no capability is a null one.
    let (capabilities, count) = match reach {
        Reach::Nothing => (null_mut(), 0),
        Reach::Network => (&raw mut capability, 1),
    };
    let security = SECURITY_CAPABILITIES {
        AppContainerSid: sid.0,
        Capabilities: capabilities,
        CapabilityCount: count,
        Reserved: 0,
    };
    let pipes: [RawHandle; 3] = [
        io::stdin().as_raw_handle(),
        io::stdout().as_raw_handle(),
        io::stderr().as_raw_handle(),
    ];
    let mut attributes = Attributes::with_room_for(2)?;
    // SAFETY: each value is the one its attribute takes, and is declared before the list.
    unsafe {
        attributes.set(PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, &security)?;
        attributes.set(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, &pipes)?;
    }
    let program = wide(bun)?;
    let mut line = quoted(bun);
    for arg in args {
        line.push(u16::from(b' '));
        line.extend(quoted(&arg));
    }
    line.push(0);

    // SAFETY: integers and pointers, for which all zeroes is a value, as for the one below.
    let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    [
        startup.StartupInfo.hStdInput,
        startup.StartupInfo.hStdOutput,
        startup.StartupInfo.hStdError,
    ] = pipes;
    startup.lpAttributeList = attributes.as_ptr();
    if let Some(desktop) = desktop.as_mut() {
        startup.StartupInfo.lpDesktop = desktop.as_mut_ptr();
    }
    let mut made: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: the strings end with a NUL, the second one writable as the call wants. The startup
    // block has the size it says, and its attributes live past the call.
    let started = unsafe {
        CreateProcessW(
            program.as_ptr(),
            line.as_mut_ptr(),
            null(),
            null(),
            1,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_NO_WINDOW | CREATE_SUSPENDED,
            null(),
            null(),
            (&raw const startup).cast(),
            &raw mut made,
        )
    };
    if started == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call hands both handles over.
    Ok(unsafe {
        (
            OwnedHandle::from_raw_handle(made.hProcess),
            OwnedHandle::from_raw_handle(made.hThread),
        )
    })
}

/// One argument, spelled for `CommandLineToArgvW` to read it back. A quote takes a backslash, and
/// backslashes double in front of one.
fn quoted(arg: &OsStr) -> Vec<u16> {
    const QUOTE: u16 = b'"' as u16;
    const BACKSLASH: u16 = b'\\' as u16;
    let mut out = vec![QUOTE];
    let mut backslashes = 0;
    for unit in arg.encode_wide() {
        if unit == QUOTE {
            out.extend(std::iter::repeat_n(BACKSLASH, backslashes + 1));
        }
        backslashes = if unit == BACKSLASH {
            backslashes + 1
        } else {
            0
        };
        out.push(unit);
    }
    out.extend(std::iter::repeat_n(BACKSLASH, backslashes));
    out.push(QUOTE);
    out
}

#[cfg(test)]
#[path = "../../../tests/unit/native_runtime/container.rs"]
mod tests;
