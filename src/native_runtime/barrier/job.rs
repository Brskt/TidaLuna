//! Windows jobs: what a process may not start, and when it ends.

use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::sync::OnceLock;

use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_UILIMIT_DESKTOP,
    JOB_OBJECT_UILIMIT_DISPLAYSETTINGS, JOB_OBJECT_UILIMIT_EXITWINDOWS,
    JOB_OBJECT_UILIMIT_GLOBALATOMS, JOB_OBJECT_UILIMIT_HANDLES, JOB_OBJECT_UILIMIT_READCLIPBOARD,
    JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS, JOB_OBJECT_UILIMIT_WRITECLIPBOARD,
    JOBOBJECT_BASIC_UI_RESTRICTIONS, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOBOBJECTINFOCLASS,
    JobObjectBasicUIRestrictions, JobObjectExtendedLimitInformation, SetInformationJobObject,
};

pub(super) struct Job(OwnedHandle);

impl AsRawHandle for Job {
    fn as_raw_handle(&self) -> RawHandle {
        self.0.as_raw_handle()
    }
}

impl Job {
    /// Room for one process, which ends with this handle, open to a container. Every UI limit, as
    /// in Chromium's lockdown: its own desktop hides the user's screen and windows, and these
    /// limits cover the clipboard's data, the global atoms and the system settings.
    pub(super) fn for_one() -> io::Result<Self> {
        let job = Self::new(JOB_OBJECT_LIMIT_ACTIVE_PROCESS | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE)?;
        let ui = JOBOBJECT_BASIC_UI_RESTRICTIONS {
            UIRestrictionsClass: JOB_OBJECT_UILIMIT_HANDLES
                | JOB_OBJECT_UILIMIT_READCLIPBOARD
                | JOB_OBJECT_UILIMIT_WRITECLIPBOARD
                | JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS
                | JOB_OBJECT_UILIMIT_DISPLAYSETTINGS
                | JOB_OBJECT_UILIMIT_GLOBALATOMS
                | JOB_OBJECT_UILIMIT_DESKTOP
                | JOB_OBJECT_UILIMIT_EXITWINDOWS,
        };
        job.set(JobObjectBasicUIRestrictions, &ui)?;
        Ok(job)
    }

    /// The job of every launcher, which Windows closes with the app however it ends. A container
    /// keeps Bun from watching the app itself.
    pub(super) fn of_the_app() -> io::Result<&'static Self> {
        static JOB: OnceLock<Job> = OnceLock::new();
        if let Some(job) = JOB.get() {
            return Ok(job);
        }
        let job = Self::new(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE)?;
        // Another thread's may be in already; this one, still empty, then closes.
        Ok(JOB.get_or_init(|| job))
    }

    fn new(limits: JOB_OBJECT_LIMIT) -> io::Result<Self> {
        // SAFETY: both pointers may be null, for an unnamed job with default security.
        let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if job.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the handle is valid, checked above, and nothing else owns it.
        let job = Self(unsafe { OwnedHandle::from_raw_handle(job) });
        // SAFETY: the struct holds integers only, for which all zeroes is a value.
        let mut limit: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        limit.BasicLimitInformation.LimitFlags = limits;
        // Ignored without `JOB_OBJECT_LIMIT_ACTIVE_PROCESS`.
        limit.BasicLimitInformation.ActiveProcessLimit = 1;
        job.set(JobObjectExtendedLimitInformation, &limit)?;
        Ok(job)
    }

    /// `T` is the struct `class` takes.
    fn set<T>(&self, class: JOBOBJECTINFOCLASS, value: &T) -> io::Result<()> {
        // SAFETY: the handle is owned here, and `value` is live for the call, with its own size.
        let set = unsafe {
            SetInformationJobObject(
                self.0.as_raw_handle(),
                class,
                std::ptr::from_ref(value).cast(),
                size_of::<T>() as u32,
            )
        };
        if set == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// `process` is a live handle.
    pub(super) fn add(&self, process: RawHandle) -> io::Result<()> {
        // SAFETY: the job is owned here, and the caller holds the process.
        if unsafe { AssignProcessToJobObject(self.0.as_raw_handle(), process) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}
