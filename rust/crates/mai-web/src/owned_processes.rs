//! Windows lifetime ownership is established before spawning any child. The
//! non-inheritable Job handle is retained until OS process exit, so even forced
//! termination closes it and kills descendants. No PID/name matching is used.
#[cfg(windows)]
pub fn install() -> Result<(), String> {
    use std::sync::OnceLock;
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        System::{
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
                SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            },
            Threading::GetCurrentProcess,
        },
    };
    static JOB: OnceLock<Result<usize, String>> = OnceLock::new();
    JOB.get_or_init(|| unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return Err(format!(
                "cannot create owned process Job: {}",
                std::io::Error::last_os_error()
            ));
        }
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            std::mem::size_of_val(&limits) as u32,
        ) == 0
        {
            let error = std::io::Error::last_os_error();
            CloseHandle(job);
            return Err(format!("cannot configure owned process Job: {error}"));
        }
        if AssignProcessToJobObject(job, GetCurrentProcess()) == 0 {
            let error = std::io::Error::last_os_error();
            CloseHandle(job);
            return Err(format!("cannot bind MAI to owned process Job: {error}"));
        }
        // Closing this while the server is alive would also kill the server.
        // Keep precisely one handle for its process lifetime; Windows closes it
        // on normal exit, taskkill, crash, or parent-forced termination.
        Ok(job as usize)
    })
    .as_ref()
    .map(|_| ())
    .map_err(Clone::clone)
}
#[cfg(not(windows))]
pub fn install() -> Result<(), String> {
    Ok(())
}
