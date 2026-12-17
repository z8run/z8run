use std::io;
use std::path::Path;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::time::timeout;
use z8run_core::script::{
    valid_script_env_name, ScriptLanguage, ScriptRunnerManifest, MAX_FIELDS,
    MAX_SCRIPT_SECRET_BYTES, MAX_SOURCE_BYTES, MAX_TIMEOUT_MS, MIN_TIMEOUT_MS,
};

const MANIFEST_PATH: &str = "/run/z8run/secrets/manifest.json";
const SECRET_DIRECTORY: &str = "/run/z8run/secrets";
const WORK_DIRECTORY: &str = "/workspace";
const MAX_OUTPUT_BYTES: usize = 1024 * 1024;
const MAX_STDERR_BYTES: usize = 8 * 1024;

#[derive(Debug)]
struct RunnerError(&'static str);

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("{}", error.0);
        std::process::exit(1);
    }
}

async fn run() -> Result<(), RunnerError> {
    let manifest_bytes = read_file_limited(MANIFEST_PATH, MAX_SCRIPT_SECRET_BYTES).await?;
    let manifest: ScriptRunnerManifest = serde_json::from_slice(&manifest_bytes)
        .map_err(|_| RunnerError("script runner manifest is invalid"))?;
    validate_manifest(&manifest)?;

    let parameters = serde_json::to_vec(&manifest.parameters)
        .map_err(|_| RunnerError("script parameters are invalid"))?;
    if parameters.len() > MAX_SCRIPT_SECRET_BYTES {
        return Err(RunnerError("script parameters exceed the input limit"));
    }

    let mut secret_values = Vec::with_capacity(manifest.secret_env.len());
    let mut total_bytes = manifest_bytes.len();
    for binding in &manifest.secret_env {
        let path = format!("{SECRET_DIRECTORY}/{}", binding.secret_key);
        let value = read_file_limited(&path, MAX_SCRIPT_SECRET_BYTES).await?;
        total_bytes = total_bytes
            .checked_add(value.len())
            .ok_or(RunnerError("script Secret exceeds the input limit"))?;
        if total_bytes > MAX_SCRIPT_SECRET_BYTES {
            return Err(RunnerError("script Secret exceeds the input limit"));
        }
        let value = String::from_utf8(value)
            .map_err(|_| RunnerError("script Secret contains invalid text"))?;
        secret_values.push((binding.name.as_str(), value));
    }

    let extension = match manifest.language {
        ScriptLanguage::TypeScript => "ts",
        ScriptLanguage::Python => "py",
        ScriptLanguage::Bash => "sh",
    };
    let script_path = format!("{WORK_DIRECTORY}/script.{extension}");
    tokio::fs::create_dir_all(format!("{WORK_DIRECTORY}/home"))
        .await
        .map_err(|_| RunnerError("script workspace is unavailable"))?;
    tokio::fs::create_dir_all(format!("{WORK_DIRECTORY}/tmp"))
        .await
        .map_err(|_| RunnerError("script workspace is unavailable"))?;
    tokio::fs::create_dir_all(format!("{WORK_DIRECTORY}/uv-cache"))
        .await
        .map_err(|_| RunnerError("script workspace is unavailable"))?;
    tokio::fs::create_dir_all(format!("{WORK_DIRECTORY}/deno-cache"))
        .await
        .map_err(|_| RunnerError("script workspace is unavailable"))?;
    tokio::fs::write(&script_path, manifest.source.as_bytes())
        .await
        .map_err(|_| RunnerError("script source could not be prepared"))?;

    let mut command = runtime_command(manifest.language, &script_path, &manifest.secret_env);
    command
        .current_dir(WORK_DIRECTORY)
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("HOME", format!("{WORK_DIRECTORY}/home"))
        .env("TMPDIR", format!("{WORK_DIRECTORY}/tmp"))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    if manifest.language == ScriptLanguage::Python {
        command
            .env("UV_CACHE_DIR", format!("{WORK_DIRECTORY}/uv-cache"))
            .env("UV_NO_PROGRESS", "1");
    }
    if manifest.language == ScriptLanguage::TypeScript {
        command.env("DENO_DIR", format!("{WORK_DIRECTORY}/deno-cache"));
    }
    for (name, value) in &secret_values {
        command.env(name, value);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.as_std_mut().process_group(0);
    }

    let mut child = command
        .spawn()
        .map_err(|_| RunnerError("script runtime could not start"))?;
    let pgid = child
        .id()
        .and_then(|pid| i32::try_from(pid).ok())
        .ok_or(RunnerError("script runtime process is unavailable"))?;
    let mut process_group = ProcessGroup::new(pgid);
    let stdin = child
        .stdin
        .take()
        .ok_or(RunnerError("script input pipe is unavailable"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or(RunnerError("script output pipe is unavailable"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or(RunnerError("script error pipe is unavailable"))?;
    let write_input = async move {
        let mut stdin = stdin;
        stdin.write_all(&parameters).await
    };

    let execution = timeout(Duration::from_millis(manifest.timeout_ms), async {
        tokio::try_join!(
            child.wait(),
            read_limited(stdout, MAX_OUTPUT_BYTES),
            read_limited(stderr, MAX_STDERR_BYTES),
            write_input,
        )
    })
    .await;

    let (status, stdout, _stderr, ()) = match execution {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => {
            process_group.terminate();
            let _ = timeout(Duration::from_secs(2), child.wait()).await;
            return Err(RunnerError("script output or runtime failed"));
        }
        Err(_) => {
            process_group.terminate();
            let _ = timeout(Duration::from_secs(2), child.wait()).await;
            return Err(RunnerError("script execution timed out"));
        }
    };
    process_group.terminate();

    if !status.success() {
        return Err(RunnerError("script exited unsuccessfully"));
    }
    let output = parse_output(&stdout)?;
    println!("{}", String::from_utf8_lossy(&output));
    Ok(())
}

fn runtime_command(
    language: ScriptLanguage,
    script_path: &str,
    secret_env: &[z8run_core::script::ScriptEnvBinding],
) -> Command {
    let mut command = match language {
        ScriptLanguage::TypeScript => {
            let mut command = Command::new("/usr/local/bin/deno");
            command.args(["run", "--no-remote", "--no-prompt"]);
            if !secret_env.is_empty() {
                let names = secret_env
                    .iter()
                    .map(|binding| binding.name.as_str())
                    .collect::<Vec<_>>()
                    .join(",");
                command.arg(format!("--allow-env={names}"));
            }
            command
        }
        ScriptLanguage::Python => {
            let mut command = Command::new("/usr/local/bin/uv");
            command.args([
                "run",
                "--isolated",
                "--no-project",
                "--offline",
                "--no-python-downloads",
            ]);
            command
        }
        ScriptLanguage::Bash => Command::new("/bin/bash"),
    };
    command.arg(script_path);
    command
}

async fn read_file_limited(path: &str, limit: usize) -> Result<Vec<u8>, RunnerError> {
    let file = tokio::fs::File::open(Path::new(path))
        .await
        .map_err(|_| RunnerError("script input is unavailable"))?;
    read_limited(file, limit)
        .await
        .map_err(|_| RunnerError("script input exceeds the size limit"))
}

async fn read_limited<R>(mut reader: R, limit: usize) -> io::Result<Vec<u8>>
where
    R: AsyncRead + Unpin,
{
    let mut output = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        let count = reader.read(&mut buffer).await?;
        if count == 0 {
            return Ok(output);
        }
        if output.len().saturating_add(count) > limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "stream exceeds limit",
            ));
        }
        output.extend_from_slice(&buffer[..count]);
    }
}

fn validate_manifest(manifest: &ScriptRunnerManifest) -> Result<(), RunnerError> {
    if manifest.source.trim().is_empty() || manifest.source.len() > MAX_SOURCE_BYTES {
        return Err(RunnerError("script source is invalid"));
    }
    if !(MIN_TIMEOUT_MS..=MAX_TIMEOUT_MS).contains(&manifest.timeout_ms) {
        return Err(RunnerError("script timeout is invalid"));
    }
    if !manifest.parameters.is_object() || manifest.secret_env.len() > MAX_FIELDS {
        return Err(RunnerError("script manifest is invalid"));
    }
    let mut names = std::collections::BTreeSet::new();
    for binding in &manifest.secret_env {
        if !valid_script_env_name(&binding.name)
            || !names.insert(binding.name.as_str())
            || !valid_secret_key(&binding.secret_key)
        {
            return Err(RunnerError("script manifest is invalid"));
        }
    }
    Ok(())
}

fn parse_output(stdout: &[u8]) -> Result<Vec<u8>, RunnerError> {
    let output: serde_json::Value = serde_json::from_slice(stdout)
        .map_err(|_| RunnerError("script stdout must contain exactly one JSON value"))?;
    let output =
        serde_json::to_vec(&output).map_err(|_| RunnerError("script output is invalid JSON"))?;
    if output.len() > MAX_OUTPUT_BYTES {
        return Err(RunnerError("script output exceeds 1 MiB"));
    }
    Ok(output)
}

fn valid_secret_key(key: &str) -> bool {
    key.strip_prefix("secret-").is_some_and(|suffix| {
        !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
    })
}

struct ProcessGroup {
    pgid: i32,
}

impl ProcessGroup {
    fn new(pgid: i32) -> Self {
        Self { pgid }
    }

    fn terminate(&mut self) {
        if self.pgid > 0 {
            // SAFETY: a negative pid targets only the process group created for this child.
            unsafe {
                libc::kill(-self.pgid, libc::SIGKILL);
            }
            self.pgid = 0;
        }
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        self.terminate();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use z8run_core::script::ScriptEnvBinding;

    fn manifest() -> ScriptRunnerManifest {
        ScriptRunnerManifest {
            language: ScriptLanguage::Bash,
            source: "printf '{}'".into(),
            parameters: serde_json::json!({}),
            secret_env: Vec::new(),
            timeout_ms: MIN_TIMEOUT_MS,
        }
    }

    #[test]
    fn manifest_rejects_reserved_names_and_secret_path_traversal() {
        assert!(validate_manifest(&manifest()).is_ok());

        let mut invalid = manifest();
        invalid.secret_env.push(ScriptEnvBinding {
            name: "PATH".into(),
            secret_key: "secret-0".into(),
        });
        assert!(validate_manifest(&invalid).is_err());

        let mut invalid = manifest();
        invalid.secret_env.push(ScriptEnvBinding {
            name: "API_TOKEN".into(),
            secret_key: "../manifest.json".into(),
        });
        assert!(validate_manifest(&invalid).is_err());
    }

    #[test]
    fn accepts_one_json_output_and_rejects_trailing_data_or_oversize() {
        assert_eq!(parse_output(b"{\"ok\":true}\n").unwrap(), b"{\"ok\":true}");
        assert!(parse_output(b"{\"ok\":true} false").is_err());

        let oversized = format!("{{\"value\":\"{}\"}}", "x".repeat(MAX_OUTPUT_BYTES));
        assert!(parse_output(oversized.as_bytes()).is_err());
    }

    #[tokio::test]
    async fn bounded_reader_accepts_exact_limit_and_rejects_extra_bytes() {
        assert_eq!(read_limited(&b"abc"[..], 3).await.unwrap(), b"abc");
        assert!(read_limited(&b"abcd"[..], 3).await.is_err());
    }
}
