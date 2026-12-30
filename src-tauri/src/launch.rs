// launch.rs - Minecraft launcher via PortableMC
//
// How it works:
//   1. find_python_for_portablemc() finds Python with portablemc installed
//   2. Build `portablemc start` command with correct version spec + auth
//   3. Spawn process, pipe stdout/stderr → emit game-log events to frontend
//   4. On exit: restore window visibility based on launch_behavior
//      On crash (non-zero exit): emit instance-crashed so frontend opens logs

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, Manager};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Command;

use crate::accounts::Account;
use crate::paths::{get_minecraft_dir, get_instance_dir};
use crate::python::{find_python_for_portablemc, portablemc_command, PmcCli};
use crate::tray;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunningInstance {
    pub launch_id: String,
    pub instance_id: String,
    pub instance_name: String,
    pub pid: u32,
    pub started_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstanceStartedPayload {
    pub launch_id: String,
    pub instance_id: String,
    pub instance_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GameLogEntry {
    pub seq: u64,
    pub launch_id: String,
    pub instance_id: String,
    pub instance_name: String,
    pub level: String,
    pub message: String,
    pub timestamp: String,
    // Only the final entry carries a result, including when spawning failed.
    pub crashed: Option<bool>,
}

static LOG_SEQ: AtomicU64 = AtomicU64::new(1);
const MAX_LOG_LINES: usize = 10_000;

lazy_static::lazy_static! {
    static ref RUNNING_INSTANCES: Arc<Mutex<HashMap<String, RunningInstance>>> =
        Arc::new(Mutex::new(HashMap::new()));
    /// Log buffer: launch_id → list of log entries.
    /// Always populated alongside `game-log` events so the console window
    /// can fetch historical logs when it opens after launch.
    static ref LOG_BUFFER: Mutex<HashMap<String, VecDeque<GameLogEntry>>> =
        Mutex::new(HashMap::new());
}

struct LaunchLog {
    app: AppHandle,
    session: InstanceStartedPayload,
    file: Option<File>,
}

fn classify_output(line: &str) -> (&'static str, bool) {
    let fatal = line.contains("FATAL") || line.contains("Traceback (most recent call last)")
        || line.contains("Crash report saved to:") || line.contains("Error occurred during initialization of VM")
        || line.contains("Could not create the Java Virtual Machine");
    let level = if fatal || line.contains("ERROR") || line.starts_with("error:")
        || line.contains("[ ERRO ]") || line.contains("[FAILED]") {
        "error"
    } else if line.contains("WARN") {
        // Mods can mention ClassNotFoundException in a non-fatal [WARN] message.
        "warn"
    } else if line.contains("Exception") {
        "error"
    } else {
        "info"
    };
    (level, fatal)
}

impl LaunchLog {
    fn write(&self, level: &str, message: impl Into<String>, crashed: Option<bool>) {
        let entry = GameLogEntry {
            seq: LOG_SEQ.fetch_add(1, Ordering::Relaxed),
            launch_id: self.session.launch_id.clone(),
            instance_id: self.session.instance_id.clone(),
            instance_name: self.session.instance_name.clone(),
            level: level.into(),
            message: message.into(),
            timestamp: chrono::Utc::now().to_rfc3339(),
            crashed,
        };
        if let Some(mut file) = self.file.as_ref() {
            let _ = writeln!(file, "[{}] [{}] {}", entry.timestamp, level, entry.message);
        }
        // Store before emitting so a newly opened WebView cannot miss an entry.
        {
            let mut buf = LOG_BUFFER.lock().unwrap();
            let logs = buf.entry(entry.launch_id.clone()).or_default();
            if logs.len() >= MAX_LOG_LINES { logs.pop_front(); }
            logs.push_back(entry.clone());
        }
        let _ = self.app.emit("game-log", &entry);
    }

    fn fail(&self, message: String) -> String {
        self.write("error", &message, Some(true));
        let _ = self.app.emit("instance-crashed", &self.session);
        message
    }

    async fn read_stream(&self, stream: impl AsyncRead + Unpin) -> bool {
        let mut reader = BufReader::new(stream);
        let mut bytes = Vec::new();
        let mut crashed = false;
        loop {
            bytes.clear();
            match reader.read_until(b'\n', &mut bytes).await {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) => {
                    self.write("warn", format!("Cannot read process output: {e}"), None);
                    break;
                }
            }
            // Some Windows tools emit non-UTF-8 diagnostics. Keep reading after them.
            let text = String::from_utf8_lossy(&bytes);
            let line = text.trim_end_matches(['\r', '\n']);
            if line.is_empty() { continue; }
            let (level, fatal) = classify_output(line);
            crashed |= fatal;
            self.write(level, line, None);
        }
        crashed
    }
}

/// Return all buffered game logs, grouped by launch_id.
/// Called by the console window on mount to receive logs emitted before it opened.
#[tauri::command]
pub async fn get_buffered_logs() -> Result<HashMap<String, VecDeque<GameLogEntry>>, String> {
    let buf = LOG_BUFFER.lock().unwrap();
    Ok(buf.clone())
}

/// Remove buffered logs for a given launch_id.
/// Called when the user closes a console tab.
#[tauri::command]
pub async fn clear_buffered_logs(launch_id: String) -> Result<(), String> {
    let mut buf = LOG_BUFFER.lock().unwrap();
    buf.remove(&launch_id);
    Ok(())
}

/// Build the version spec for portablemc:
///   vanilla  → "1.21.5"
///   fabric   → "fabric:1.21.5"  or "fabric:1.21.5:0.16.5" if loader_version given
///   quilt    → "quilt:1.21.5"
///   forge    → "forge:1.21.5"
///   neoforge → "neoforge:1.21.5"
fn build_version_spec(mc_version: &str, loader: &str, loader_version: Option<&str>) -> String {
    match loader {
        "vanilla" | "" => mc_version.to_string(),
        "fabric" => {
            if let Some(lv) = loader_version.filter(|v| !v.is_empty() && *v != "latest") {
                format!("fabric:{}:{}", mc_version, lv)
            } else {
                format!("fabric:{}", mc_version)
            }
        }
        "quilt" => {
            if let Some(lv) = loader_version.filter(|v| !v.is_empty() && *v != "latest") {
                format!("quilt:{}:{}", mc_version, lv)
            } else {
                format!("quilt:{}", mc_version)
            }
        }
        "forge" => format!("forge:{}", mc_version),
        "neoforge" => format!("neoforge:{}", mc_version),
        other => {
            eprintln!("[launch] Unknown loader '{}', treating as vanilla", other);
            mc_version.to_string()
        }
    }
}

// PortableMC 5 moved the instance directory into `start` and takes separate
// JVM arguments. Keep each argument intact (notably -javaagent paths with spaces).
fn start_command(
    python: &Path,
    cli: PmcCli,
    main_dir: &Path,
    game_dir: &Path,
    jvm_args: &[String],
) -> Command {
    let mut cmd = portablemc_command(python);
    cmd.current_dir(game_dir).arg("--main-dir").arg(main_dir);
    match cli {
        PmcCli::V4 => {
            cmd.arg("--work-dir").arg(game_dir).arg("start");
            cmd.arg("--jvm-args").arg(jvm_args.join(" "));
        }
        PmcCli::V5 => {
            cmd.arg("start").arg("--mc-dir").arg(game_dir);
            for arg in jvm_args {
                cmd.arg(format!("--jvm-arg={arg}"));
            }
        }
    }
    cmd
}

#[tauri::command]
pub async fn get_running_instances() -> Result<Vec<RunningInstance>, String> {
    let map = RUNNING_INSTANCES.lock().unwrap();
    Ok(map.values().cloned().collect())
}

#[tauri::command]
pub async fn stop_instance(instance_id: String) -> Result<(), String> {
    let mut map = RUNNING_INSTANCES.lock().unwrap();
    map.remove(&instance_id);
    Ok(())
}

/// Returns the number of currently running game instances (across all behaviors).
pub fn running_instance_count() -> usize {
    RUNNING_INSTANCES.lock().unwrap().len()
}

#[tauri::command]
pub async fn launch_instance(
    app: AppHandle,
    instance_id: String,
    instance_name: String,
    custom_path: Option<String>,
    minecraft_version: String,
    loader: Option<String>,
    loader_version: Option<String>,
    memory_mb: u32,
    account: Account,
    java_path: Option<String>,
    // "keep_open" | "hide" | "close"
    launch_behavior: Option<String>,
    // Whether to open the console log window after launch
    open_console: Option<bool>,
) -> Result<(), String> {
    // Normalise loader name (Rust enum serialises as lowercase)
    let loader_name = loader.as_deref().unwrap_or("vanilla").to_lowercase();
    let loader_name = loader_name.trim();

    let version_spec = build_version_spec(
        &minecraft_version,
        loader_name,
        loader_version.as_deref(),
    );

    let mc_dir = get_minecraft_dir();
    let game_dir = get_instance_dir(&instance_name, custom_path.as_deref());
    let mut log = LaunchLog {
        app: app.clone(),
        session: InstanceStartedPayload {
            launch_id: uuid::Uuid::new_v4().to_string(),
            instance_id: instance_id.clone(),
            instance_name: instance_name.clone(),
        },
        file: None,
    };

    tokio::fs::create_dir_all(&game_dir).await
        .map_err(|e| log.fail(format!("Cannot create game directory {}: {e}", game_dir.display())))?;
    let logs_dir = game_dir.join("logs");
    match std::fs::create_dir_all(&logs_dir).and_then(|_| File::create(logs_dir.join("yololauncher.log"))) {
        Ok(file) => log.file = Some(file),
        Err(e) => log.write("warn", format!("Cannot save launcher log: {e}"), None),
    }
    log.write("info", format!("[YoloLauncher] {instance_name} — {version_spec}, {memory_mb} MB"), None);
    if open_console.unwrap_or(false) {
        let _ = app.emit("open-console", &instance_id);
    }
    let (python, cli) = find_python_for_portablemc().await.ok_or_else(|| {
        log.fail("PortableMC CLI unavailable. Install PortableMC in Settings.".into())
    })?;
    log.write("info", format!("[YoloLauncher] PortableMC {cli:?}, Python: {}", python.display()), None);
    if loader_name != "vanilla" {
        let _ = tokio::fs::create_dir_all(game_dir.join("mods")).await;
    }

    // Build JVM args
    let mut jvm_args = vec![
        format!("-Xmx{memory_mb}m"),
        format!("-Xms{}m", memory_mb / 2),
        "-XX:+UseG1GC".into(),
        "-XX:+UnlockExperimentalVMOptions".into(),
        "-XX:G1NewSizePercent=20".into(),
        "-XX:G1ReservePercent=20".into(),
        "-XX:MaxGCPauseMillis=50".into(),
        "-XX:G1HeapRegionSize=32M".into(),
        "-Dfml.ignoreInvalidMinecraftCertificates=true".into(),
    ];

    if let Some(ref main_service) = account.main_skin_service {
        if !main_service.is_empty() {
            match crate::skins::download_authlib_injector().await {
                Ok(jar_path) => {
                    if let Ok(port) = crate::skins::start_skin_server().await {
                        let jar_path_str = jar_path.to_string_lossy().replace("\\", "/");
                        jvm_args.push(format!("-javaagent:{jar_path_str}=http://127.0.0.1:{port}/"));
                    }
                }
                Err(e) => {
                    log.write("warn", format!("Failed to download authlib-injector: {e}"), None);
                }
            }
        }
    }

    let mut cmd = start_command(&python, cli, &mc_dir, &game_dir, &jvm_args);
    cmd.arg("-u").arg(&account.username).arg("-i").arg(&account.uuid);
    if let Some(java) = java_path.filter(|s| !s.is_empty()) {
        cmd.arg("--jvm").arg(java);
    }
    cmd.arg(version_spec);

    let behavior = launch_behavior.as_deref().unwrap_or("hide");
    let detach = behavior == "close" && !open_console.unwrap_or(false);
    if detach {
        // A detached child cannot keep writing to pipes owned by a closed launcher.
        let output = || log.file.as_ref().and_then(|file| file.try_clone().ok())
            .map(Stdio::from).unwrap_or_else(Stdio::null);
        cmd.stdout(output()).stderr(output());
    } else {
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    }

    // Spawn before acknowledging launch or changing window/tray state.
    let mut child = cmd.spawn().map_err(|e| log.fail(format!("Cannot start PortableMC: {e}")))?;
    let mut data = crate::instances::load_instances();
    if let Some(inst) = data.instances.iter_mut().find(|i| i.id == instance_id) {
        inst.last_played = Some(chrono::Utc::now().to_rfc3339());
        crate::instances::save_instances(&data);
    }
    if detach {
        if let Some(win) = app.get_webview_window("main") {
            let _ = win.close();
        }
        return Ok(());
    }

    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let launch_id = log.session.launch_id.clone();
    RUNNING_INSTANCES.lock().unwrap().insert(launch_id.clone(), RunningInstance {
        launch_id: launch_id.clone(),
        instance_id,
        instance_name,
        pid: child.id().unwrap_or(0),
        started_at: chrono::Utc::now().to_rfc3339(),
    });
    let _ = app.emit("instance-started", &log.session);
    let hide = matches!(behavior, "hide" | "close");
    if hide {
        tray::TRAY_STATE.lock().unwrap().hide_game_count += 1;
        if let Some(win) = app.get_webview_window("main") {
            let _ = win.hide();
        }
    }

    tokio::spawn(async move {
        // Both pipes must reach EOF before we report a crash to the new WebView.
        let (status, out_failed, err_failed) = tokio::join!(
            child.wait(), log.read_stream(stdout), log.read_stream(stderr)
        );
        let (crashed, result) = match status {
            Ok(s) => (
                !s.success() || out_failed || err_failed,
                format!("[YoloLauncher] PortableMC: {s}"),
            ),
            Err(e) => (true, format!("Failed to wait for PortableMC: {e}")),
        };
        log.write(if crashed { "error" } else { "info" }, result, Some(crashed));
        RUNNING_INSTANCES.lock().unwrap().remove(&launch_id);
        let _ = app.emit("instance-stopped", &log.session);
        if hide {
            let restore = {
                let mut state = tray::TRAY_STATE.lock().unwrap();
                state.hide_game_count = state.hide_game_count.saturating_sub(1);
                state.hide_game_count == 0
            };
            if restore {
                if let Some(win) = app.get_webview_window("main") {
                    let _ = win.show();
                    let _ = win.set_focus();
                }
            }
        }
        if crashed {
            let _ = app.emit("instance-crashed", &log.session);
        }
    });

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mod_warning_mentioning_an_exception_is_not_a_launch_error() {
        let warning = "[21:02:18] [main] [WARN] Error loading class: EMFModelPart (java.lang.ClassNotFoundException)";
        assert_eq!(classify_output(warning), ("warn", false));
        assert_eq!(classify_output("[main/ERROR] java.lang.ClassNotFoundException"), ("error", false));
        assert_eq!(classify_output("Could not create the Java Virtual Machine."), ("error", true));
    }

    fn args_for(cli: PmcCli) -> Vec<String> {
        let cmd = start_command(
            Path::new("python"),
            cli,
            Path::new("Minecraft"),
            Path::new("My Pack"),
            &["-Xmx2048m".into(), "-Xms1024m".into()],
        );
        cmd.as_std().get_args().skip_while(|a| *a != "--main-dir")
            .map(|s| s.to_string_lossy().into_owned()).collect()
    }

    #[test]
    fn v5_uses_start_scoped_directory_and_individual_jvm_flags() {
        assert_eq!(args_for(PmcCli::V5), [
            "--main-dir", "Minecraft", "start", "--mc-dir", "My Pack",
            "--jvm-arg=-Xmx2048m", "--jvm-arg=-Xms1024m",
        ]);
    }

    #[test]
    fn v4_keeps_global_work_dir_and_one_jvm_string() {
        assert_eq!(args_for(PmcCli::V4), [
            "--main-dir", "Minecraft", "--work-dir", "My Pack", "start",
            "--jvm-args", "-Xmx2048m -Xms1024m",
        ]);
    }
}
