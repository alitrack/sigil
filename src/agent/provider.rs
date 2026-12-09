//! 执行缝隙（Phase B，对齐 cc IProcessProvider / IFileSystemProvider 的
//! capability-seam 设计）：shell / fs 可替换 —— 本地 / 沙箱 / 远程 / 审计
//! 实现注入后，工具零改动。策略（权限、路径白名单）留在消费者侧。

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;

/// Context bound to one agent turn, without changing the process directory.
#[derive(Clone, Debug)]
pub struct ExecutionContext {
    pub cwd: std::path::PathBuf,
    pub session_id: String,
}

tokio::task_local! {
    static EXECUTION_CONTEXT: ExecutionContext;
}

pub fn execution_context() -> Option<ExecutionContext> {
    EXECUTION_CONTEXT.try_with(Clone::clone).ok()
}

pub async fn with_execution_context<F: std::future::Future>(
    context: Option<ExecutionContext>,
    future: F,
) -> F::Output {
    match context {
        Some(context) => EXECUTION_CONTEXT.scope(context, future).await,
        None => future.await,
    }
}

pub fn with_sync_execution_context<T>(
    context: Option<ExecutionContext>,
    run: impl FnOnce() -> T,
) -> T {
    match context {
        Some(context) => EXECUTION_CONTEXT.sync_scope(context, run),
        None => run(),
    }
}

/// Resolve tool paths in the active turn while retaining injected providers.
pub fn resolve_path(path: &Path) -> std::path::PathBuf {
    let resolved = match execution_context() {
        Some(context) if path.is_relative() => context.cwd.join(path),
        _ => path.to_path_buf(),
    };
    // No execution context (REPL / pipe mode): anchor a surviving relative
    // path to the process cwd — the same directory `safety::write_roots()`
    // treats as the workspace. Without this a relative path can never match
    // an absolute root, so `write_file` on a NEW file was always refused
    // and models were pushed to write through `bash` instead.
    if resolved.is_relative() {
        std::env::current_dir()
            .map(|cwd| cwd.join(&resolved))
            .unwrap_or(resolved)
    } else {
        resolved
    }
}

pub fn apply_working_directory(command: &mut tokio::process::Command) {
    if let Some(context) = execution_context() {
        command.current_dir(context.cwd);
    }
}

/// 进程执行缝隙：运行命令并等待完成。`None` = 超时（子进程已被杀）。
#[async_trait]
pub trait ShellProvider: Send + Sync {
    async fn run(
        &self,
        cmd: tokio::process::Command,
        budget: std::time::Duration,
    ) -> anyhow::Result<Option<std::process::Output>>;
}

/// 记录型 shell（缝隙注入测试用）：不真正执行，返回固定输出。
/// tokio::process::Command 不暴露参数，调用次数即"走过缝隙"的证据。
#[cfg(test)]
pub struct RecordingShell {
    pub calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

#[cfg(test)]
#[async_trait]
impl ShellProvider for RecordingShell {
    async fn run(
        &self,
        _cmd: tokio::process::Command,
        _budget: std::time::Duration,
    ) -> anyhow::Result<Option<std::process::Output>> {
        use std::sync::atomic::Ordering;
        self.calls.fetch_add(1, Ordering::SeqCst);
        // 模拟 "bash -c 'echo hi'" → stdout "hi\n"
        Ok(Some(std::process::Output {
            status: std::process::ExitStatus::default(),
            stdout: b"hi\n".to_vec(),
            stderr: Vec::new(),
        }))
    }
}

/// 本地进程执行。
pub struct LocalShellProvider;

// A dropped future must also stop the group, not only the immediate shell.
// Children that deliberately create a new session can escape this group; an
// OS sandbox is required when commands are untrusted.
#[cfg(unix)]
struct ProcessGroupGuard(Option<i32>);

#[cfg(unix)]
impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if let Some(group) = self.0 {
            // SAFETY: kill is called with a positive process-group ID obtained
            // from the child just spawned in its own group, and a valid signal.
            unsafe { libc::kill(-group, libc::SIGKILL) };
        }
    }
}

// Keep draining after the limit so a verbose child cannot block on a full pipe.
async fn capture_output<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
) -> std::io::Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    const LIMIT: usize = 1024 * 1024;
    let mut output = Vec::new();
    let mut buffer = [0u8; 8192];
    let mut truncated = false;
    loop {
        let count = reader.read(&mut buffer).await?;
        if count == 0 {
            break;
        }
        let keep = count.min(LIMIT.saturating_sub(output.len()));
        output.extend_from_slice(&buffer[..keep]);
        truncated |= keep < count;
    }
    if truncated {
        output.extend_from_slice(b"\n[output truncated]\n");
    }
    Ok(output)
}

#[async_trait]
impl ShellProvider for LocalShellProvider {
    async fn run(
        &self,
        cmd: tokio::process::Command,
        budget: std::time::Duration,
    ) -> anyhow::Result<Option<std::process::Output>> {
        let mut cmd = cmd;
        cmd.kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = cmd.spawn()?;
        #[cfg(unix)]
        let mut group = ProcessGroupGuard(child.id().and_then(|id| i32::try_from(id).ok()));
        let stdout = child.stdout.take().expect("stdout is piped");
        let stderr = child.stderr.take().expect("stderr is piped");
        let result = tokio::time::timeout(budget, async {
            // Keep the leader unreaped while pipes remain open so its PID
            // cannot be recycled before the process-group guard is disarmed.
            let (stdout, stderr) =
                tokio::try_join!(capture_output(stdout), capture_output(stderr))?;
            let status = child.wait().await?;
            Ok::<_, std::io::Error>(std::process::Output {
                status,
                stdout,
                stderr,
            })
        })
        .await;
        #[cfg(unix)]
        if matches!(result, Ok(Ok(_))) {
            group.0 = None;
        }
        match result {
            Ok(Ok(out)) => Ok(Some(out)),
            Ok(Err(e)) => Err(anyhow::anyhow!("{e}")),
            Err(_) => Ok(None),
        }
    }
}

/// 文件系统执行缝隙。
#[async_trait]
pub trait FsProvider: Send + Sync {
    async fn read_to_string(&self, path: &Path) -> anyhow::Result<String>;

    async fn write(&self, path: &Path, contents: &str) -> anyhow::Result<()>;

    async fn create_dir_all(&self, path: &Path) -> anyhow::Result<()>;

    /// 供宿主/审计实现使用（当前内置工具尚未消费，接口完整性保留）。
    #[allow(dead_code)]
    async fn exists(&self, path: &Path) -> bool;
}

/// 本地文件系统（默认实现，tokio::fs 薄封装）。
pub struct LocalFsProvider;

#[async_trait]
impl FsProvider for LocalFsProvider {
    async fn read_to_string(&self, path: &Path) -> anyhow::Result<String> {
        Ok(tokio::fs::read_to_string(path).await?)
    }

    async fn write(&self, path: &Path, contents: &str) -> anyhow::Result<()> {
        Ok(tokio::fs::write(path, contents).await?)
    }

    async fn create_dir_all(&self, path: &Path) -> anyhow::Result<()> {
        Ok(tokio::fs::create_dir_all(path).await?)
    }

    async fn exists(&self, path: &Path) -> bool {
        tokio::fs::metadata(path).await.is_ok()
    }
}

/// 缝隙句柄类型（工具构造用）。
pub type ArcShell = Arc<dyn ShellProvider>;
pub type ArcFs = Arc<dyn FsProvider>;

/// 默认实现（无状态单例）。
pub fn default_shell() -> ArcShell {
    Arc::new(LocalShellProvider)
}

pub fn default_fs() -> ArcFs {
    Arc::new(LocalFsProvider)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn local_shell_returns_output_for_fast_command() {
        let mut cmd = tokio::process::Command::new("echo");
        cmd.arg("hi");
        let out = LocalShellProvider
            .run(cmd, std::time::Duration::from_secs(5))
            .await
            .unwrap();
        let out = out.expect("fast command must not time out");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hi");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_output_is_bounded() {
        let mut cmd = tokio::process::Command::new("bash");
        cmd.arg("-c").arg("head -c 2097152 /dev/zero");
        let output = LocalShellProvider
            .run(cmd, std::time::Duration::from_secs(5))
            .await
            .unwrap()
            .unwrap();
        assert!(output.status.success());
        assert!(
            output.stdout.len() <= 1024 * 1024 + 100,
            "shell output was not bounded"
        );
    }

    #[tokio::test]
    async fn local_shell_times_out_and_kills() {
        let mut cmd = tokio::process::Command::new("sleep");
        cmd.arg("30");
        let out = LocalShellProvider
            .run(cmd, std::time::Duration::from_millis(200))
            .await
            .unwrap();
        assert!(out.is_none(), "long command must time out");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_timeout_stops_background_descendants() {
        let dir = std::env::temp_dir().join(format!(
            "sigil-shell-timeout-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let marker = dir.join("marker");
        let mut cmd = tokio::process::Command::new("bash");
        cmd.current_dir(&dir)
            .arg("-c")
            .arg("(sleep 0.5; touch marker) & wait");
        let out = LocalShellProvider
            .run(cmd, std::time::Duration::from_millis(150))
            .await
            .unwrap();
        assert!(out.is_none());
        tokio::time::sleep(std::time::Duration::from_millis(700)).await;
        let survived = marker.exists();
        std::fs::remove_dir_all(dir).unwrap();
        assert!(!survived, "descendant wrote after shell timeout");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_cancellation_stops_background_descendants() {
        let dir = std::env::temp_dir().join(format!(
            "sigil-shell-cancel-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let mut cmd = tokio::process::Command::new("bash");
        cmd.current_dir(&dir)
            .arg("-c")
            .arg("(sleep 0.6; touch marker) & touch ready; wait");
        let task = tokio::spawn(async move {
            LocalShellProvider
                .run(cmd, std::time::Duration::from_secs(5))
                .await
        });
        for _ in 0..100 {
            if dir.join("ready").exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(dir.join("ready").exists(), "shell never started");
        task.abort();
        let _ = task.await;
        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
        let survived = dir.join("marker").exists();
        std::fs::remove_dir_all(dir).unwrap();
        assert!(!survived, "descendant wrote after cancellation");
    }

    #[tokio::test]
    async fn local_fs_read_write_exists_roundtrip() {
        let dir = std::env::temp_dir().join(format!("sigil-provider-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.txt");

        let fs = LocalFsProvider;
        assert!(!fs.exists(&path).await);
        fs.write(&path, "hello seam").await.unwrap();
        assert!(fs.exists(&path).await);
        assert_eq!(fs.read_to_string(&path).await.unwrap(), "hello seam");

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod execution_context_tests {
    use super::*;
    use crate::tools::Tool;
    use serde_json::json;

    struct RecordingProviders {
        paths: Arc<std::sync::Mutex<Vec<std::path::PathBuf>>>,
        directories: Arc<std::sync::Mutex<Vec<std::path::PathBuf>>>,
    }
    #[async_trait]
    impl FsProvider for RecordingProviders {
        async fn read_to_string(&self, path: &Path) -> anyhow::Result<String> {
            self.paths.lock().unwrap().push(path.to_path_buf());
            Ok("injected fs".into())
        }
        async fn write(&self, path: &Path, _contents: &str) -> anyhow::Result<()> {
            self.paths.lock().unwrap().push(path.to_path_buf());
            Ok(())
        }
        async fn create_dir_all(&self, _path: &Path) -> anyhow::Result<()> {
            Ok(())
        }
        async fn exists(&self, _path: &Path) -> bool {
            true
        }
    }
    #[async_trait]
    impl ShellProvider for RecordingProviders {
        async fn run(
            &self,
            cmd: tokio::process::Command,
            _budget: std::time::Duration,
        ) -> anyhow::Result<Option<std::process::Output>> {
            self.directories
                .lock()
                .unwrap()
                .push(cmd.as_std().get_current_dir().unwrap().to_path_buf());
            Ok(Some(std::process::Output {
                status: std::process::ExitStatus::default(),
                stdout: b"injected shell".to_vec(),
                stderr: Vec::new(),
            }))
        }
    }

    #[tokio::test]
    async fn session_tools_preserve_injected_providers() {
        let paths = Arc::new(std::sync::Mutex::new(Vec::new()));
        let directories = Arc::new(std::sync::Mutex::new(Vec::new()));
        let providers = Arc::new(RecordingProviders {
            paths: paths.clone(),
            directories: directories.clone(),
        });
        let context = ExecutionContext {
            cwd: std::env::temp_dir(),
            session_id: "injected".into(),
        };
        let cwd = context.cwd.clone();
        with_execution_context(Some(context), async {
            let read = crate::tools::files::ReadFileTool::with_fs(providers.clone());
            assert!(
                read.run(&json!({"path":"file.txt"}))
                    .await
                    .unwrap()
                    .text
                    .contains("injected fs")
            );
            let write = crate::tools::files::WriteFileTool::with_fs(providers.clone());
            write
                .run(&json!({"path":"output.txt","content":"saved"}))
                .await
                .unwrap();
            let bash = crate::tools::bash::BashTool::with_shell(providers.clone());
            assert_eq!(
                bash.run(&json!({"command":"pwd"})).await.unwrap().text,
                "injected shell"
            );
            let git = crate::tools::git::GitStatusTool::with_shell(providers.clone());
            assert_eq!(git.run(&json!({})).await.unwrap().text, "injected shell");
        })
        .await;
        assert_eq!(
            *paths.lock().unwrap(),
            vec![cwd.join("file.txt"), cwd.join("output.txt")]
        );
        assert_eq!(*directories.lock().unwrap(), vec![cwd.clone(), cwd]);
    }

    #[tokio::test]
    async fn context_propagates_to_spawned_and_blocking_tasks() {
        let context = ExecutionContext {
            cwd: std::env::temp_dir(),
            session_id: "origin".into(),
        };
        let cwd = context.cwd.clone();
        with_execution_context(Some(context), async {
            let captured = execution_context();
            let result = tokio::spawn(with_execution_context(captured, async {
                let captured = execution_context();
                tokio::task::spawn_blocking(move || {
                    with_sync_execution_context(captured, || {
                        (
                            execution_context().unwrap().session_id,
                            resolve_path(Path::new("file")),
                        )
                    })
                })
                .await
                .unwrap()
            }))
            .await
            .unwrap();
            assert_eq!(result, ("origin".into(), cwd.join("file")));
        })
        .await;
    }

    #[test]
    fn relative_path_anchors_to_process_cwd_without_context() {
        // REPL / pipe mode: no ExecutionContext — a relative path must be
        // anchored to the process cwd (the workspace root), not passed
        // through raw. A raw relative path can never match an absolute
        // write root, so writing a NEW file with a relative path was
        // always refused.
        assert!(execution_context().is_none());
        let cwd = std::env::current_dir().unwrap();
        let resolved = resolve_path(Path::new("file"));
        assert!(resolved.is_absolute(), "{resolved:?} must be absolute");
        assert!(
            resolved.starts_with(&cwd),
            "{resolved:?} must anchor to the cwd"
        );
    }
}
