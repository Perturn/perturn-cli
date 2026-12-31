//! Native Windows OS process containment using Win32 Job Objects and Basic UI Restrictions.
//!
//! All Win32 FFI is strictly isolated inside the `#[cfg(windows)] #[allow(unsafe_code)]` submodule
//! below so the rest of `perturn-tools` remains 100% safe Rust under `unsafe_code = "deny"`.

#[cfg(windows)]
#[allow(unsafe_code)]
mod imp {
    use std::mem;
    use std::ptr;

    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, GetLastError, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob,
        JOB_OBJECT_LIMIT_ACTIVE_PROCESS, JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_UILIMIT_DESKTOP,
        JOB_OBJECT_UILIMIT_DISPLAYSETTINGS, JOB_OBJECT_UILIMIT_EXITWINDOWS,
        JOB_OBJECT_UILIMIT_GLOBALATOMS, JOB_OBJECT_UILIMIT_HANDLES,
        JOB_OBJECT_UILIMIT_READCLIPBOARD, JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS,
        JOB_OBJECT_UILIMIT_WRITECLIPBOARD, JOBOBJECT_BASIC_UI_RESTRICTIONS,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicUIRestrictions,
        JobObjectExtendedLimitInformation, SetInformationJobObject, TerminateJobObject,
    };

    use crate::sandbox::SandboxMode;

    /// Maximum concurrent processes allowed in a `ReadOnly` sandbox job.
    const READ_ONLY_ACTIVE_PROCESS_LIMIT: u32 = 16;
    /// Maximum concurrent processes allowed in `WorkspaceWrite` / `WorkspaceOffline` sandbox jobs.
    const WORKSPACE_ACTIVE_PROCESS_LIMIT: u32 = 128;

    /// Safe RAII wrapper owning a Win32 Job Object `HANDLE`.
    ///
    /// Configures:
    /// - `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`: closing the handle (including on drop or parent
    ///   process exit) atomically terminates the entire process tree.
    /// - `JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION`: prevents modal crash dialogs.
    /// - `JOB_OBJECT_LIMIT_ACTIVE_PROCESS`: caps concurrent descendant processes (16 for
    ///   `ReadOnly`, 128 for `WorkspaceWrite` / `WorkspaceOffline`).
    /// - `JOBOBJECT_BASIC_UI_RESTRICTIONS`: blocks clipboard read/write, cross-window UI handle
    ///   access, desktop/display/system-parameter tampering, global atoms, and exit-Windows calls.
    #[derive(Debug)]
    pub struct WindowsJobGuard {
        handle: HANDLE,
    }

    // SAFETY: Win32 Job Object kernel handles are thread-safe and may be sent across threads or
    // referenced concurrently; the underlying handle is closed exactly once in `Drop`.
    unsafe impl Send for WindowsJobGuard {}
    // SAFETY: All `&self` operations (`AssignProcessToJobObject`, `IsProcessInJob`,
    // `TerminateJobObject`) invoke thread-safe Win32 kernel APIs on an immutable handle.
    unsafe impl Sync for WindowsJobGuard {}

    impl WindowsJobGuard {
        /// Creates a new anonymous Win32 Job Object configured with extended process limits and
        /// basic UI restrictions appropriate for `mode`.
        pub fn create(mode: SandboxMode) -> Result<Self, String> {
            // SAFETY: Passing null security attributes and null name creates an unnamed Job Object
            // with default security descriptor owned by the current process.
            let handle = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
            if handle.is_null() {
                return Err(format!(
                    "CreateJobObjectW failed (win32 error {})",
                    last_error()
                ));
            }
            // Wrap immediately so any error below automatically closes `handle` on drop.
            let guard = Self { handle };

            let active_process_limit = match mode {
                SandboxMode::ReadOnly => READ_ONLY_ACTIVE_PROCESS_LIMIT,
                SandboxMode::WorkspaceWrite | SandboxMode::WorkspaceOffline | SandboxMode::Off => {
                    WORKSPACE_ACTIVE_PROCESS_LIMIT
                }
            };

            // SAFETY: `JOBOBJECT_EXTENDED_LIMIT_INFORMATION` is a plain-old-data C struct for
            // which all-zero bytes represent a valid initialized value.
            let mut extended: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { mem::zeroed() };
            extended.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
                | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION
                | JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
            extended.BasicLimitInformation.ActiveProcessLimit = active_process_limit;

            let extended_size = u32::try_from(
                mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>(),
            )
            .map_err(|_| "JOBOBJECT_EXTENDED_LIMIT_INFORMATION size overflow".to_string())?;
            // SAFETY: `guard.handle` is a valid Job Object handle, and `&raw const extended`
            // points to `extended_size` initialized bytes matching
            // `JobObjectExtendedLimitInformation`.
            let ok = unsafe {
                SetInformationJobObject(
                    guard.handle,
                    JobObjectExtendedLimitInformation,
                    (&raw const extended).cast(),
                    extended_size,
                )
            };
            if ok == 0 {
                return Err(format!(
                    "SetInformationJobObject(JobObjectExtendedLimitInformation) failed (win32 error {})",
                    last_error()
                ));
            }

            let ui_restrictions = JOBOBJECT_BASIC_UI_RESTRICTIONS {
                UIRestrictionsClass: JOB_OBJECT_UILIMIT_DESKTOP
                    | JOB_OBJECT_UILIMIT_HANDLES
                    | JOB_OBJECT_UILIMIT_READCLIPBOARD
                    | JOB_OBJECT_UILIMIT_WRITECLIPBOARD
                    | JOB_OBJECT_UILIMIT_EXITWINDOWS
                    | JOB_OBJECT_UILIMIT_GLOBALATOMS
                    | JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS
                    | JOB_OBJECT_UILIMIT_DISPLAYSETTINGS,
            };
            let ui_size = u32::try_from(mem::size_of::<JOBOBJECT_BASIC_UI_RESTRICTIONS>())
                .map_err(|_| "JOBOBJECT_BASIC_UI_RESTRICTIONS size overflow".to_string())?;
            // SAFETY: `guard.handle` is a valid Job Object handle, and `&raw const ui_restrictions`
            // points to `ui_size` initialized bytes matching `JobObjectBasicUIRestrictions`.
            let ok = unsafe {
                SetInformationJobObject(
                    guard.handle,
                    JobObjectBasicUIRestrictions,
                    (&raw const ui_restrictions).cast(),
                    ui_size,
                )
            };
            if ok == 0 {
                return Err(format!(
                    "SetInformationJobObject(JobObjectBasicUIRestrictions) failed (win32 error {})",
                    last_error()
                ));
            }

            Ok(guard)
        }

        /// Assigns the spawned Tokio child process (and implicitly all future descendants) to this
        /// Win32 Job Object.
        ///
        /// If the child already exited before assignment ran (causing `AssignProcessToJobObject` to
        /// fail with `ERROR_ACCESS_DENIED` or `raw_handle()` to be `None` while `try_wait()` reports
        /// `Ok(Some(_))`), returns `Ok(())` so fast-exiting commands do not spuriously fail.
        pub fn assign_child(&self, child: &mut tokio::process::Child) -> Result<(), String> {
            let Some(child_handle) = child.raw_handle() else {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    return Ok(());
                }
                return Err(
                    "child process handle is unavailable (process may have already exited)"
                        .to_string(),
                );
            };
            // SAFETY: `self.handle` is a valid Job Object handle owned by `self`, and
            // `child_handle` is a valid Win32 process handle borrowed from `child` for the
            // duration of this call.
            let ok = unsafe { AssignProcessToJobObject(self.handle, child_handle) };
            if ok == 0 {
                let err = last_error();
                if err == ERROR_ACCESS_DENIED && matches!(child.try_wait(), Ok(Some(_))) {
                    return Ok(());
                }
                return Err(format!(
                    "AssignProcessToJobObject failed (win32 error {err})"
                ));
            }
            Ok(())
        }

        /// Returns `true` if `child` is currently associated with this Win32 Job Object.
        pub fn is_process_in_job(&self, child: &tokio::process::Child) -> bool {
            let Some(child_handle) = child.raw_handle() else {
                return false;
            };
            let mut result = 0;
            // SAFETY: `child_handle` is borrowed from `child`, `self.handle` is a valid Job Object
            // handle owned by `self`, and `&raw mut result` is a valid writable `BOOL` pointer.
            let ok = unsafe { IsProcessInJob(child_handle, self.handle, &raw mut result) };
            ok != 0 && result != 0
        }

        /// Terminates every process currently associated with this Job Object with `exit_code`.
        ///
        /// Checks the Win32 `BOOL` return value of `TerminateJobObject`, ignoring
        /// `ERROR_ACCESS_DENIED` (e.g. when the job was already terminated) and returning
        /// `Err(win32_error)` on unexpected failures.
        pub fn terminate(&self, exit_code: u32) -> Result<(), u32> {
            if self.handle.is_null() {
                return Ok(());
            }
            // SAFETY: `self.handle` is a valid Job Object handle owned by `self`.
            let ok = unsafe { TerminateJobObject(self.handle, exit_code) };
            if ok == 0 {
                let err = last_error();
                if err != ERROR_ACCESS_DENIED {
                    return Err(err);
                }
            }
            Ok(())
        }
    }

    impl Drop for WindowsJobGuard {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                // SAFETY: `self.handle` is a valid Job Object handle owned exclusively by `self`
                // and is cleared immediately so `CloseHandle` is invoked at most once. Because
                // `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` is set, closing the handle terminates any
                // remaining processes in the job.
                unsafe {
                    CloseHandle(self.handle);
                }
                self.handle = ptr::null_mut();
            }
        }
    }

    fn last_error() -> u32 {
        // SAFETY: `GetLastError` reads the calling thread's last-error code with no preconditions.
        unsafe { GetLastError() }
    }

    #[cfg(test)]
    mod tests {
        use std::process::Stdio;
        use std::time::Duration;

        use tokio::io::{AsyncBufReadExt as _, BufReader};
        use tokio::process::Command;
        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
            WaitForSingleObject,
        };

        use super::*;

        /// Owned Win32 process handle used by integration tests to observe grandchild lifetime.
        struct ObservedProcess(HANDLE);

        // SAFETY: Win32 process kernel handles are thread-safe and owned exclusively by
        // `ObservedProcess`, which closes the handle once in `Drop`.
        unsafe impl Send for ObservedProcess {}

        impl ObservedProcess {
            fn open(pid: u32) -> Option<Self> {
                // SAFETY: `OpenProcess` with `PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION`
                // safely opens a non-inheritable handle to `pid` or returns null if already exited.
                let handle = unsafe {
                    OpenProcess(
                        PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                        0,
                        pid,
                    )
                };
                if handle.is_null() {
                    None
                } else {
                    Some(Self(handle))
                }
            }

            fn is_alive(&self) -> bool {
                // SAFETY: `self.0` is a valid process handle owned by `self`.
                unsafe { WaitForSingleObject(self.0, 0) != WAIT_OBJECT_0 }
            }

            fn wait_exit(&self, timeout_ms: u32) -> bool {
                // SAFETY: `self.0` is a valid process handle owned by `self`.
                unsafe { WaitForSingleObject(self.0, timeout_ms) == WAIT_OBJECT_0 }
            }

            async fn wait_exit_async(self, timeout_ms: u32) -> bool {
                tokio::task::spawn_blocking(move || self.wait_exit(timeout_ms))
                    .await
                    .expect("join wait_exit blocking task")
            }
        }

        impl Drop for ObservedProcess {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    // SAFETY: `self.0` is a valid handle owned by `self` and closed once.
                    unsafe {
                        CloseHandle(self.0);
                    }
                    self.0 = ptr::null_mut();
                }
            }
        }

        async fn spawn_parent_and_grandchild() -> (tokio::process::Child, WindowsJobGuard, u32) {
            let guard = WindowsJobGuard::create(SandboxMode::WorkspaceWrite)
                .expect("create WindowsJobGuard");

            let script = "\
                $p = Start-Process -FilePath powershell.exe -ArgumentList '-NoLogo','-NoProfile','-NonInteractive','-Command','Start-Sleep -Seconds 60' -PassThru -WindowStyle Hidden; \
                [Console]::Out.WriteLine($p.Id); \
                [Console]::Out.Flush(); \
                Start-Sleep -Seconds 60";
            let mut cmd = Command::new("powershell");
            cmd.args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                script,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);

            let mut child = cmd.spawn().expect("spawn powershell parent");
            guard
                .assign_child(&mut child)
                .expect("assign parent process to job object");
            assert!(
                guard.is_process_in_job(&child),
                "expected spawned child process to be inside job object"
            );

            let stdout = child.stdout.take().expect("child stdout");
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(15), reader.read_line(&mut line))
                .await
                .expect("timed out waiting for grandchild PID")
                .expect("read grandchild PID line");
            let grandchild_pid: u32 = line
                .trim()
                .parse()
                .unwrap_or_else(|e| panic!("invalid grandchild PID '{line}': {e}"));

            (child, guard, grandchild_pid)
        }

        #[test]
        fn windows_job_guard_creates_for_all_active_sandbox_modes() {
            assert!(super::super::is_job_object_available());
            assert!(super::super::is_job_object_available());
            for mode in [
                SandboxMode::ReadOnly,
                SandboxMode::WorkspaceWrite,
                SandboxMode::WorkspaceOffline,
            ] {
                let guard = WindowsJobGuard::create(mode)
                    .unwrap_or_else(|e| panic!("WindowsJobGuard::create({mode}) failed: {e}"));
                drop(guard);
            }
        }

        #[tokio::test]
        async fn windows_job_guard_assign_child_succeeds_for_already_exited_child() {
            use tokio::io::AsyncReadExt as _;

            let guard = WindowsJobGuard::create(SandboxMode::WorkspaceWrite)
                .expect("create WindowsJobGuard");
            let mut cmd = Command::new("cmd");
            cmd.args(["/C", "echo fast_exit_ok"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            let mut child = cmd.spawn().expect("spawn fast child");

            // Wait for the OS process to exit WITHOUT polling `child.wait()` first so
            // `child.raw_handle()` is still `Some(...)` and `AssignProcessToJobObject` hits the
            // real fast-exit `ERROR_ACCESS_DENIED` -> `try_wait()` recovery path.
            let raw_addr = child.raw_handle().expect("child raw handle before wait") as usize;
            let exited_in_time = tokio::task::spawn_blocking(move || {
                let raw_handle = raw_addr as HANDLE;
                // SAFETY: `raw_handle` remains owned by `child` for the duration of this await.
                unsafe { WaitForSingleObject(raw_handle, 5_000) == WAIT_OBJECT_0 }
            })
            .await
            .expect("join WaitForSingleObject");
            assert!(exited_in_time, "fast child should exit promptly");

            guard
                .assign_child(&mut child)
                .expect("assign_child should treat already-exited child as Ok(())");

            let mut stdout = child.stdout.take().expect("child stdout");
            let mut buf = String::new();
            stdout.read_to_string(&mut buf).await.expect("read stdout");
            assert!(buf.contains("fast_exit_ok"), "got stdout: {buf:?}");

            let status = child.wait().await.expect("wait fast child after assign");
            assert!(status.success());

            // Calling `assign_child` again after `child.wait()` (when `raw_handle()` is `None`)
            // must also remain `Ok(())`.
            guard
                .assign_child(&mut child)
                .expect("assign_child after wait should remain Ok(())");
        }

        #[tokio::test]
        async fn windows_job_guard_drop_kills_child_and_grandchild() {
            let (mut child, guard, grandchild_pid) = spawn_parent_and_grandchild().await;
            let grandchild =
                ObservedProcess::open(grandchild_pid).expect("open grandchild powershell handle");
            assert!(
                grandchild.is_alive(),
                "grandchild PID {grandchild_pid} should be running before guard drop"
            );

            // Dropping the job guard closes the Job Object handle (`KILL_ON_JOB_CLOSE`), which must
            // atomically terminate both the PowerShell parent and the sleeper grandchild.
            let drop_started = std::time::Instant::now();
            drop(guard);

            assert!(
                grandchild.wait_exit_async(5_000).await,
                "grandchild PID {grandchild_pid} did not exit promptly after WindowsJobGuard drop"
            );
            // Note: Win32 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` terminates processes with exit code
            // 0 (equivalent to `TerminateJobObject(h, 0)`), so we verify prompt termination of the
            // 60-second sleeper rather than a non-zero exit status.
            let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
                .await
                .expect("parent child did not exit promptly after WindowsJobGuard drop")
                .expect("wait parent child");
            assert!(status.code().is_some());
            assert!(
                drop_started.elapsed() < Duration::from_secs(10),
                "parent sleeper took too long to terminate after job close: {:?}",
                drop_started.elapsed()
            );
        }

        #[tokio::test]
        async fn windows_job_guard_terminate_kills_child_and_grandchild() {
            let (mut child, guard, grandchild_pid) = spawn_parent_and_grandchild().await;
            let grandchild =
                ObservedProcess::open(grandchild_pid).expect("open grandchild powershell handle");
            assert!(
                grandchild.is_alive(),
                "grandchild PID {grandchild_pid} should be running before terminate()"
            );

            guard
                .terminate(42)
                .expect("terminate job object should succeed");

            assert!(
                grandchild.wait_exit_async(5_000).await,
                "grandchild PID {grandchild_pid} did not exit promptly after terminate()"
            );
            let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
                .await
                .expect("parent child did not exit promptly after terminate()")
                .expect("wait parent child");
            assert_eq!(status.code(), Some(42));
            // Calling terminate a second time on an already-terminated job should remain Ok(()).
            guard
                .terminate(42)
                .expect("repeat terminate should ignore already-terminated job");
            drop(guard);
        }
    }
}

#[cfg(windows)]
pub use imp::WindowsJobGuard;

#[cfg(windows)]
static JOB_OBJECT_AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// Returns `true` if the host Windows kernel supports creating and configuring Win32 Job Objects
/// with extended process limits and basic UI restrictions.
///
/// The probe result is cached process-wide via [`std::sync::OnceLock`] so callers like
/// `detect_sandbox_backend` and `build_windows_sandbox` do not allocate/destroy throwaway kernel
/// Job Objects on every invocation.
#[cfg(windows)]
pub fn is_job_object_available() -> bool {
    *JOB_OBJECT_AVAILABLE.get_or_init(|| {
        WindowsJobGuard::create(crate::sandbox::SandboxMode::WorkspaceWrite).is_ok()
    })
}
