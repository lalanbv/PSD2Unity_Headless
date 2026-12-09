use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

const MAX_RESPONSE: u64 = 8 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(90);
const SESSION_TIMEOUT: Duration = Duration::from_secs(300);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

pub struct PhotoCraft {
    child: Child,
    #[cfg(windows)]
    job: Option<Job>,
    requests: Option<SyncSender<Vec<u8>>>,
    lines: Receiver<Result<Value>>,
    worker: Option<JoinHandle<()>>,
    next_id: u64,
    deadline: Instant,
}

impl PhotoCraft {
    pub fn start(executable: &Path, stage: &Path) -> Result<Self> {
        let mut command = Command::new(executable);
        command
            .args(["serve", "--no-gpu", "--automation-read-root"])
            .arg(stage)
            .arg("--automation-write-root")
            .arg(stage)
            .env_remove("PHOTOCRAFT_CONTROL_PORT")
            .env_remove("PHOTOCRAFT_CONTROL_TOKEN")
            .env_remove("PHOTOCRAFT_CONTROL_TOKEN_FILE")
            .current_dir(stage)
            .stderr(File::create(stage.join("photocraft.stderr.txt"))?);
        Self::spawn(&mut command, SESSION_TIMEOUT)
            .with_context(|| format!("运行 {}", executable.display()))
    }

    fn spawn(command: &mut Command, timeout: Duration) -> Result<Self> {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x08000000);
        }
        #[cfg(windows)]
        let job = Job::new()?;
        let child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let (requests, queued) = mpsc::sync_channel::<Vec<u8>>(1);
        let (sender, lines) = mpsc::channel();
        let mut client = Self {
            child,
            #[cfg(windows)]
            job: Some(job),
            requests: Some(requests),
            lines,
            worker: None,
            next_id: 1,
            deadline: Instant::now() + timeout,
        };
        #[cfg(windows)]
        client
            .job
            .as_ref()
            .context("缺少进程作业")?
            .attach(&client.child)?;
        let mut stdin = client
            .child
            .stdin
            .take()
            .context("PhotoCraft stdin 不可用")?;
        let stdout = client
            .child
            .stdout
            .take()
            .context("PhotoCraft stdout 不可用")?;
        client.worker = Some(
            thread::Builder::new()
                .name("photocraft-stdio".into())
                .spawn(move || {
                    let mut reader = BufReader::new(stdout);
                    for request in queued {
                        let result = (|| {
                            stdin.write_all(&request).context("发送 PhotoCraft 请求")?;
                            let mut line = Vec::new();
                            (&mut reader)
                                .take(MAX_RESPONSE + 1)
                                .read_until(b'\n', &mut line)?;
                            ensure!(!line.is_empty(), "PhotoCraft 提前关闭了协议输出");
                            ensure!(
                                line.len() as u64 <= MAX_RESPONSE && line.ends_with(b"\n"),
                                "PhotoCraft 响应超限或未完成"
                            );
                            serde_json::from_slice::<Value>(&line)
                                .context("PhotoCraft 返回非 JSON 响应")
                        })();
                        let stop = result.is_err();
                        if sender.send(result).is_err() || stop {
                            break;
                        }
                    }
                })?,
        );
        Ok(client)
    }

    pub fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let mut request =
            serde_json::to_vec(&json!({"id": id, "method": method, "params": params}))?;
        request.push(b'\n');
        let timeout = self
            .deadline
            .saturating_duration_since(Instant::now())
            .min(REQUEST_TIMEOUT);
        if timeout.is_zero() {
            self.stop();
            anyhow::bail!("PhotoCraft 单稿会话时间超限: {method}");
        }
        self.requests
            .as_ref()
            .context("PhotoCraft 会话已关闭")?
            .send(request)
            .with_context(|| format!("发送 PhotoCraft {method}"))?;
        let response = match self.lines.recv_timeout(timeout) {
            Ok(Ok(response)) if response["id"].as_u64() == Some(id) => response,
            other => {
                self.stop();
                return match other {
                    Ok(Ok(_)) => Err(anyhow::anyhow!("PhotoCraft 响应 ID 不匹配: {method}")),
                    Ok(Err(error)) => {
                        Err(error).with_context(|| format!("读取 PhotoCraft {method}"))
                    }
                    Err(error) => Err(error)
                        .with_context(|| format!("等待 PhotoCraft {method}（请求或会话限时）")),
                };
            }
        };
        ensure!(
            response["ok"] == true,
            "PhotoCraft {method}: {}",
            response["error"]
        );
        let result = response
            .get("result")
            .context("PhotoCraft 响应缺少 result")?;
        if let Some(warnings) = result["warnings"].as_array() {
            ensure!(
                warnings.is_empty(),
                "PhotoCraft {method} 返回警告: {warnings:?}"
            );
        }
        Ok(result.clone())
    }

    pub fn execute(&mut self, command: &str, params: Value) -> Result<Value> {
        self.request(
            "engine.execute",
            json!({"command": command, "params": params}),
        )
        .with_context(|| format!("引擎命令 {command}"))
    }

    pub fn close(mut self) -> Result<()> {
        self.requests.take();
        let deadline = Instant::now() + CLOSE_TIMEOUT;
        let status: ExitStatus = loop {
            if let Some(status) = self.child.try_wait()? {
                break status;
            }
            ensure!(
                Instant::now() < deadline,
                "PhotoCraft 未在关闭 stdin 后正常退出"
            );
            thread::sleep(Duration::from_millis(10));
        };
        ensure!(status.success(), "PhotoCraft 非正常退出: {status}");
        self.finish_worker()
    }

    fn finish_worker(&mut self) -> Result<()> {
        #[cfg(windows)]
        self.job.take();
        if let Some(worker) = self.worker.take() {
            #[cfg(not(windows))]
            {
                let deadline = Instant::now() + CLOSE_TIMEOUT;
                while !worker.is_finished() {
                    ensure!(Instant::now() < deadline, "PhotoCraft 子进程未释放 stdio");
                    thread::sleep(Duration::from_millis(10));
                }
            }
            worker
                .join()
                .map_err(|_| anyhow::anyhow!("PhotoCraft stdio 工作线程退出异常"))?;
        }
        Ok(())
    }

    fn stop(&mut self) {
        self.requests.take();
        #[cfg(windows)]
        self.job.take();
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        let _ = self.finish_worker();
    }
}

impl Drop for PhotoCraft {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(windows)]
struct Job(std::os::windows::io::OwnedHandle);

#[cfg(windows)]
impl Job {
    fn new() -> Result<Self> {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };

        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error()).context("创建 PhotoCraft 进程作业");
        }
        let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let result = unsafe {
            SetInformationJobObject(
                handle.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&limits).cast(),
                std::mem::size_of_val(&limits) as u32,
            )
        };
        if result == 0 {
            return Err(std::io::Error::last_os_error())
                .context("设置 PhotoCraft 进程作业退出策略");
        }
        Ok(Self(handle))
    }

    fn attach(&self, child: &Child) -> Result<()> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
        if unsafe { AssignProcessToJobObject(self.0.as_raw_handle(), child.as_raw_handle()) } == 0 {
            return Err(std::io::Error::last_os_error()).context("将 PhotoCraft 绑定到进程作业");
        }
        Ok(())
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    fn shell(script: &str, timeout: Duration) -> PhotoCraft {
        let shell = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap())
            .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
        let mut command = Command::new(shell);
        command
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .stderr(Stdio::null());
        PhotoCraft::spawn(&mut command, timeout).unwrap()
    }

    #[test]
    fn shuts_down_timed_out_engine_and_reaps_worker() {
        let mut client = shell(
            "$null = [Console]::ReadLine(); Start-Sleep -Seconds 30",
            Duration::from_millis(300),
        );
        let start = Instant::now();
        assert!(
            client
                .request("test", json!({}))
                .unwrap_err()
                .to_string()
                .contains("限时")
        );
        assert!(start.elapsed() < Duration::from_secs(6));
        assert!(client.worker.is_none());
        assert!(client.child.try_wait().unwrap().is_some());
        assert!(client.requests.is_none());
    }

    #[test]
    fn unexpected_response_terminates_session() {
        let mut client = shell(
            r#"$null = [Console]::ReadLine(); [Console]::WriteLine('{"id":2,"ok":true,"result":{}}'); Start-Sleep -Seconds 30"#,
            Duration::from_secs(10),
        );
        assert!(
            client
                .request("test", json!({}))
                .unwrap_err()
                .to_string()
                .contains("ID")
        );
        assert!(client.worker.is_none());
        assert!(client.child.try_wait().unwrap().is_some());
    }
}
