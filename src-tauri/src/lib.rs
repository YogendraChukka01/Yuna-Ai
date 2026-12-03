use std::{
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex},
    time::{Duration, Instant},
};
use tauri::{
    menu::{Menu, MenuItem},
    tray::TrayIconBuilder,
    Emitter, Manager, RunEvent,
};
use tauri_plugin_autostart::MacosLauncher;
use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Modifiers, Shortcut, ShortcutState};

const PORT: u16 = 47821;

struct Agent {
    child: Mutex<Option<ManagedChild>>,
    stopping: AtomicBool,
    token: String,
    status: Mutex<String>,
}

#[derive(serde::Serialize)]
struct AgentConfig {
    port: u16,
    token: String,
}

/// The UI learns the (random, per-launch) local token through IPC. Provider API keys never pass through here.
#[tauri::command]
fn get_agent_config(state: tauri::State<Agent>) -> AgentConfig {
    AgentConfig { port: PORT, token: state.token.clone() }
}

#[tauri::command]
fn get_agent_status(state: tauri::State<Agent>) -> String {
    state.status.lock().unwrap().clone()
}

struct ManagedChild {
    process: Child,
    ready: Arc<AtomicBool>,
    started: Instant,
}

impl ManagedChild {
    fn stop(&mut self) {
        if self.process.kill().is_ok() {
            let _ = self.process.wait();
        }
    }
}

fn managed_spawn(cmd: &mut Command) -> std::io::Result<ManagedChild> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    let mut process = cmd
        .env("YUNA_SUPERVISED", "1")
        .stdout(Stdio::piped())
        .spawn()?;
    let stdout = process.stdout.take().expect("piped helper stdout");
    let ready = Arc::new(AtomicBool::new(false));
    let ready_signal = Arc::clone(&ready);
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if line == "YUNA_SIDECAR_READY" {
                ready_signal.store(true, Ordering::Release);
            } else {
                println!("{line}");
            }
        }
    });
    Ok(ManagedChild { process, ready, started: Instant::now() })
}

fn spawn_agent(token: &str, root: &Path, packaged: bool, resource_dir: Option<&Path>) -> Option<ManagedChild> {
    if packaged {
        let candidates = [
            resource_dir.map(|p| p.join("binaries/yuna-agent")),
            resource_dir.map(|p| p.join("binaries/yuna-agent.exe")),
            resource_dir.map(|p| p.join("yuna-agent")),
            resource_dir.map(|p| p.join("yuna-agent.exe")),
        ];
        for candidate in candidates.into_iter().flatten() {
            if candidate.exists() {
                let server = resource_dir
                    .map(|p| p.join("dist-agent/server.js"))
                    .filter(|p| p.exists())
                    .or_else(|| resource_dir.map(|p| p.join("server.js")).filter(|p| p.is_file()));
                if let Some(server) = server {
                    let mut cmd = Command::new(candidate);
                    cmd.arg(server).current_dir(resource_dir.unwrap_or(root)).env("YUNA_TOKEN", token).env("YUNA_PORT", PORT.to_string());
                    if let Ok(child) = managed_spawn(&mut cmd) { return Some(child); }
                }
            }
        }
        return None;
    }
    let root = std::env::var("YUNA_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|_| root.to_path_buf());
    let mut cmd = Command::new("node");
    cmd.current_dir(&root)
        .args(["--import", "tsx", "agent/server.ts"])
        .env("YUNA_TOKEN", token)
        .env("YUNA_PORT", PORT.to_string());
    managed_spawn(&mut cmd)
        .map_err(|e| eprintln!("failed to start Yuna agent: {e}"))
        .ok()
}

fn supervise_agent(handle: tauri::AppHandle, root: PathBuf, resource_dir: Option<PathBuf>) {
    const INITIAL_DELAY: Duration = Duration::from_secs(1);
    const MAX_DELAY: Duration = Duration::from_secs(30);
    const START_TIMEOUT: Duration = Duration::from_secs(15);
    const STABLE_TIME: Duration = Duration::from_secs(30);
    let mut retry_delay = INITIAL_DELAY;
    let mut retry_at = Instant::now();

    while let Some(agent) = handle.try_state::<Agent>() {
        {
            let mut child = agent.child.lock().unwrap();
            if agent.stopping.load(Ordering::Acquire) {
                break;
            }
            if let Some(current) = child.as_mut() {
                let running = matches!(current.process.try_wait(), Ok(None));
                let ready = current.ready.load(Ordering::Acquire);
                if running && ready {
                    *agent.status.lock().unwrap() = "healthy".to_string();
                    if current.started.elapsed() >= STABLE_TIME {
                        retry_delay = INITIAL_DELAY;
                    }
                } else if !running || current.started.elapsed() >= START_TIMEOUT {
                    current.stop();
                    *child = None;
                    *agent.status.lock().unwrap() = "crashed".to_string();
                    retry_at = Instant::now() + retry_delay;
                    retry_delay = (retry_delay * 2).min(MAX_DELAY);
                }
            } else if Instant::now() >= retry_at {
                *child = spawn_agent(&agent.token, &root, !cfg!(debug_assertions), resource_dir.as_deref());
                if child.is_some() {
                    *agent.status.lock().unwrap() = "starting".to_string();
                } else {
                    *agent.status.lock().unwrap() = "crashed".to_string();
                    retry_at = Instant::now() + retry_delay;
                    retry_delay = (retry_delay * 2).min(MAX_DELAY);
                }
            }
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

pub fn run() {
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_autostart::init(MacosLauncher::LaunchAgent, None))
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, shortcut, event| {
                    if event.state() == ShortcutState::Pressed {
                        let chat = shortcut.mods.contains(Modifiers::SHIFT);
                        if let Some(w) = app.get_webview_window("main") {
                            let _ = w.show();
                            let _ = w.set_focus();
                        }
                        let _ = app.emit("yuna-cmd", if chat { "chat" } else { "voice" });
                    }
                })
                .build(),
        )
        .invoke_handler(tauri::generate_handler![get_agent_config, get_agent_status])
        .setup(|app| {
            let token = uuid::Uuid::new_v4().to_string();
            let root = std::env::var("YUNA_ROOT")
                .map(PathBuf::from)
                .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".."));
            let resource_dir = app.path().resource_dir().ok();
            let external = std::env::var("YUNA_NO_SPAWN").is_ok();
            app.manage(Agent {
                child: Mutex::new(None),
                stopping: AtomicBool::new(false),
                token,
                status: Mutex::new((if external { "external" } else { "starting" }).to_string()),
            });

            let voice = MenuItem::with_id(app, "voice", "Start voice", true, None::<&str>)?;
            let chat = MenuItem::with_id(app, "chat", "Open chat", true, None::<&str>)?;
            let pause = MenuItem::with_id(app, "pause", "Pause / resume agent", true, None::<&str>)?;
            let settings = MenuItem::with_id(app, "settings", "Settings", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&voice, &chat, &pause, &settings, &quit])?;
            TrayIconBuilder::new()
                .icon(app.default_window_icon().unwrap().clone())
                .tooltip("Yuna")
                .menu(&menu)
                .on_menu_event(|app, ev| match ev.id().as_ref() {
                    "quit" => app.exit(0),
                    id => {
                        if let Some(w) = app.get_webview_window("main") {
                            let _ = w.show();
                            let _ = w.set_focus();
                        }
                        let _ = app.emit("yuna-cmd", id);
                    }
                })
                .build(app)?;

            app.global_shortcut().register(Shortcut::new(Some(Modifiers::CONTROL), Code::Space))?;
            app.global_shortcut().register(Shortcut::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::Space))?;
            if !external {
                let handle = app.handle().clone();
                std::thread::spawn(move || supervise_agent(handle, root, resource_dir));
            }
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building Yuna");

    app.run(|handle, event| {
        if let RunEvent::Exit = event {
            if let Some(a) = handle.try_state::<Agent>() {
                a.stopping.store(true, Ordering::Release);
                if let Some(mut c) = a.child.lock().unwrap().take() {
                    c.stop();
                }
            }
        }
    });
}
