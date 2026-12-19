use std::process::{Command, Output, Stdio};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::Child;
use tokio::sync::watch;

use super::progress::{read_progress, YoutubeDownloadProgress};

const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(4 * 60 * 60);
const STOP_TIMEOUT: Duration = Duration::from_secs(2);
pub(super) const DOWNLOAD_CANCELLED: &str = "The YouTube download was cancelled.";

pub(super) async fn download_file(
    mut command: Command,
    mut shutting_down: watch::Receiver<bool>,
    on_progress: impl FnMut(YoutubeDownloadProgress),
) -> Result<Output, String> {
    if *shutting_down.borrow() {
        return Err(DOWNLOAD_CANCELLED.to_string());
    }
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut command = tokio::process::Command::from(command);
    command.kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.spawn().map_err(|error| format!("yt-dlp failed to start: {error}"))?;
    let mut process_tree = ProcessTree::new(&child);
    let stdout = child.stdout.take().expect("yt-dlp stdout was piped");
    let mut stderr = child.stderr.take().expect("yt-dlp stderr was piped");
    let mut error_output = Vec::new();
    let collect_output = async {
        // Drain both pipes before reaping the child, so its process ID remains reserved while
        // descendants might still be writing to stderr.
        tokio::try_join!(read_progress(stdout, on_progress), stderr.read_to_end(&mut error_output))?;
        let status = child.wait().await?;
        Ok::<_, std::io::Error>(Output { status, stdout: Vec::new(), stderr: error_output })
    };
    let result = tokio::select! {
        biased;
        _ = shutting_down.wait_for(|shutting_down| *shutting_down) => Err(DOWNLOAD_CANCELLED.to_string()),
        result = tokio::time::timeout(DOWNLOAD_TIMEOUT, collect_output) => match result {
            Ok(output) => output.map_err(|error| format!("yt-dlp did not finish: {error}")),
            Err(_) => Err("yt-dlp download timed out".to_string()),
        },
    };
    if result.is_ok() {
        process_tree.finish();
    } else {
        drop(process_tree);
        let _ = tokio::time::timeout(STOP_TIMEOUT, child.kill()).await;
    }
    result
}

#[cfg(unix)]
struct ProcessTree(Option<libc::pid_t>);

#[cfg(unix)]
impl ProcessTree {
    fn new(child: &Child) -> Self {
        Self(child.id().and_then(|id| libc::pid_t::try_from(id).ok()))
    }

    fn finish(&mut self) {
        self.0 = None;
    }
}

#[cfg(unix)]
impl Drop for ProcessTree {
    fn drop(&mut self) {
        if let Some(group) = self.0 {
            // yt-dlp and any FFmpeg child share the group created above.
            unsafe {
                libc::kill(-group, libc::SIGKILL);
            }
        }
    }
}

#[cfg(windows)]
struct ProcessTree(Option<std::os::windows::io::OwnedHandle>);

#[cfg(windows)]
impl ProcessTree {
    fn new(child: &Child) -> Self {
        // Closing the job also stops descendants when the application crashes.
        Self(Self::attach_job(child).map_err(|error| {
            log::warn!("Could not track the yt-dlp process tree: {error}");
        }).ok())
    }

    fn finish(&mut self) {
        drop(self.0.take());
    }

    fn attach_job(child: &Child) -> std::io::Result<std::os::windows::io::OwnedHandle> {
        use std::io::Error;
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
            SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };

        let process = child.raw_handle().ok_or_else(|| Error::other("yt-dlp already exited"))?;
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return Err(Error::last_os_error());
        }
        let job = unsafe { OwnedHandle::from_raw_handle(handle) };
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let configured = unsafe {
            SetInformationJobObject(
                job.as_raw_handle(), JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of_val(&limits) as u32,
            )
        };
        if configured == 0 || unsafe { AssignProcessToJobObject(job.as_raw_handle(), process) } == 0 {
            return Err(Error::last_os_error());
        }
        Ok(job)
    }
}
