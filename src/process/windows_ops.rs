//! Private Win32 Job Object creation and handle-anchored process operations.

use std::ffi::c_void;
use std::io;
use std::mem::{size_of, zeroed};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{
    GetLastError, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::System::JobObjects::{
    CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicAccountingInformation,
    JobObjectExtendedLimitInformation, QueryInformationJobObject,
    SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, WaitForSingleObject,
};

use super::{GroupProbeOutcome, GroupSignal, PollExitOutcome, ReapOutcome};
use crate::error::{Result, RevolverError};

/// Private kernel handles anchoring ownership of a Windows child or build Job.
///
/// Both handles are created non-inheritable and are never exposed, duplicated,
/// or placed in `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`.
#[derive(Debug)]
pub(crate) struct WindowsProcessHandles {
    process_handle: OwnedHandle,
    job_handle: OwnedHandle,
}

impl WindowsProcessHandles {
    pub(crate) fn new(
        process_handle: OwnedHandle,
        job_handle: OwnedHandle,
    ) -> Self {
        Self {
            process_handle,
            job_handle,
        }
    }

    pub(crate) fn poll_exit_nonreaping(&self) -> PollExitOutcome {
        // SAFETY: `self.process_handle` is a valid owned process handle.
        let wait = unsafe {
            WaitForSingleObject(self.process_handle.as_raw_handle(), 0)
        };
        if wait == WAIT_TIMEOUT {
            return PollExitOutcome::Running;
        }
        if wait == WAIT_OBJECT_0 {
            let mut exit_code: u32 = 0;
            // SAFETY: Process has signalled exit; reading its exit code via
            // our owned handle.
            let ok = unsafe {
                GetExitCodeProcess(
                    self.process_handle.as_raw_handle(),
                    &mut exit_code,
                )
            };
            if ok != 0 {
                return PollExitOutcome::Exited(exit_code as i32);
            }
        }
        // SAFETY: `GetLastError` is always safe.
        let err = unsafe { GetLastError() } as i32;
        PollExitOutcome::LostProof(err)
    }

    pub(crate) fn signal_group(
        &self,
        sig: GroupSignal,
    ) -> std::result::Result<(), i32> {
        match sig {
            // Windows teardown never sends outbound numeric
            // GenerateConsoleCtrlEvent calls; graceful exit uses closed stdin
            // plus bounded wait, then escalates directly via the private Job
            // handle.
            GroupSignal::Term => Ok(()),
            GroupSignal::Kill => {
                // SAFETY: `self.job_handle` is our private owned Job Object
                // handle; terminating with exit code 1 terminates all
                // Job-contained processes.
                let ok = unsafe {
                    TerminateJobObject(self.job_handle.as_raw_handle(), 1)
                };
                if ok != 0 {
                    Ok(())
                } else {
                    // SAFETY: `GetLastError` is always safe.
                    Err(unsafe { GetLastError() } as i32)
                }
            },
        }
    }

    pub(crate) fn try_reap(&self) -> ReapOutcome {
        match self.poll_exit_nonreaping() {
            PollExitOutcome::Running => ReapOutcome::StillRunning,
            PollExitOutcome::Exited(code) => ReapOutcome::Reaped(code),
            PollExitOutcome::LostProof(err) => ReapOutcome::LostProof(err),
        }
    }

    pub(crate) fn probe_job_empty(&self) -> GroupProbeOutcome {
        // SAFETY: `JOBOBJECT_BASIC_ACCOUNTING_INFORMATION` is plain old data.
        let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION =
            unsafe { zeroed() };
        // SAFETY: `self.job_handle` is a valid private owned Job handle and
        // `info` has exact struct size.
        let ok = unsafe {
            QueryInformationJobObject(
                self.job_handle.as_raw_handle(),
                JobObjectBasicAccountingInformation,
                (&mut info as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION)
                    .cast::<c_void>(),
                size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                null_mut(),
            )
        };
        if ok == 0 {
            // SAFETY: `GetLastError` is always safe.
            let err = unsafe { GetLastError() } as i32;
            return GroupProbeOutcome::Uncertain(err);
        }
        if info.ActiveProcesses == 0 {
            GroupProbeOutcome::Absent
        } else {
            GroupProbeOutcome::Present
        }
    }
}

/// Creates a private, non-inheritable unnamed Win32 Job Object configured with
/// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` and zero breakaway flags.
pub(crate) fn create_private_job_object() -> Result<OwnedHandle> {
    let sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: null_mut(),
        bInheritHandle: 0,
    };
    // SAFETY: Creating an unnamed private Job Object with `bInheritHandle = 0`.
    let raw_job = unsafe { CreateJobObjectW(&sa, null()) };
    if raw_job.is_null() {
        return Err(RevolverError::ProcessSpawn(format!(
            "CreateJobObjectW failed: {}",
            io::Error::last_os_error()
        )));
    }
    // SAFETY: `raw_job` is a valid owned handle returned by `CreateJobObjectW`.
    let job = unsafe { OwnedHandle::from_raw_handle(raw_job) };

    // SAFETY: `JOBOBJECT_EXTENDED_LIMIT_INFORMATION` is plain old data.
    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

    // SAFETY: `job` is a valid owned Job handle and `info` has exact size.
    let ok = unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION)
                .cast::<c_void>(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if ok == 0 {
        return Err(RevolverError::ProcessSpawn(format!(
            "SetInformationJobObject(KILL_ON_JOB_CLOSE) failed: {}",
            io::Error::last_os_error()
        )));
    }
    Ok(job)
}
