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

/// Register termination handling before loading or spawning model processes.
pub fn signals() -> Result<tokio_util::sync::CancellationToken, String> {
    let token = tokio_util::sync::CancellationToken::new();
    let notify = token.clone();
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .map_err(|e| e.to_string())?;
        let mut interrupt =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
                .map_err(|e| e.to_string())?;
        tokio::spawn(async move {
            tokio::select! {_=term.recv()=>{},_=interrupt.recv()=>{}}
            notify.cancel();
        });
    }
    #[cfg(not(unix))]
    tokio::spawn(async move {
        if let Err(e) = tokio::signal::ctrl_c().await {
            eprintln!("termination handler failed: {e}");
        }
        notify.cancel();
    });
    Ok(token)
}
pub fn parent_death(command: &mut tokio::process::Command) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    unsafe {
        let parent = std::process::id() as libc::pid_t;
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::getppid() != parent {
                return Err(std::io::Error::from_raw_os_error(libc::ECHILD));
            }
            Ok(())
        });
    }
    #[cfg(not(target_os = "linux"))]
    let _ = command;
    Ok(())
}
pub fn terminate_child(child: &mut tokio::process::Child) -> Result<(), String> {
    if child.try_wait().map_err(|e| e.to_string())?.is_some() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        if let Some(pid) = child.id() {
            if unsafe { libc::kill(pid as i32, libc::SIGTERM) } != 0 {
                return Err(std::io::Error::last_os_error().to_string());
            }
        }
    }
    #[cfg(not(unix))]
    child.start_kill().map_err(|e| e.to_string())?;
    Ok(())
}
