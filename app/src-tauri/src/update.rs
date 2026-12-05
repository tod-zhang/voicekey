//! 应用内更新：GitHub Release 上的 latest.json（tauri-plugin-updater，minisign 校验）
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager, Runtime};
use tauri_plugin_updater::UpdaterExt;

static STATE: LazyLock<Mutex<Value>> = LazyLock::new(|| Mutex::new(json!({ "state": "idle" })));

pub fn status() -> Value {
    STATE.lock().unwrap().clone()
}

fn state() -> String {
    STATE.lock().unwrap()["state"].as_str().unwrap_or("").to_string()
}

/// 发现的新版本号（可更新时）
pub fn available() -> Option<String> {
    let s = STATE.lock().unwrap();
    (s["state"] == "available").then(|| s["version"].as_str().unwrap_or("").to_string())
}

pub fn downloading() -> bool {
    state() == "downloading"
}

fn set<R: Runtime>(app: &AppHandle<R>, v: Value) {
    let changed = std::mem::replace(&mut *STATE.lock().unwrap(), v.clone())["state"] != v["state"];
    let _ = app.emit("update", &v);
    if changed {
        let st = app.state::<crate::AppState>();
        let s = st.settings.read().unwrap().clone();
        crate::ui::refresh_tray(app, &s, st.hk.paused.load(Ordering::Relaxed));
    }
}

/// 启动后延迟检查，之后每 12 小时检查一次；失败静默。开启自动更新时发现新版会在空闲时自动安装
pub fn schedule<R: Runtime>(app: &AppHandle<R>) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(10)).await;
        loop {
            check(&app, false);
            tokio::time::sleep(Duration::from_secs(12 * 3600)).await;
        }
    });
}

pub fn check<R: Runtime>(app: &AppHandle<R>, manual: bool) {
    if matches!(state().as_str(), "checking" | "downloading") {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        if manual {
            set(&app, json!({ "state": "checking" }));
        }
        let r = async { anyhow::Ok(app.updater()?.check().await?.map(|u| u.version)) }.await;
        match r {
            Ok(Some(v)) => {
                set(&app, json!({ "state": "available", "version": v }));
                install_when_idle(&app);
            }
            Ok(None) => set(&app, json!({ "state": "latest" })),
            Err(e) if manual => set(&app, json!({ "state": "error", "error": e.to_string() })),
            Err(_) => {}
        }
    });
}

/// 已有一个等待空闲的自动安装
static AUTO_PENDING: AtomicBool = AtomicBool::new(false);
/// 连续这么多次轮询都空闲才安装，免得刚松开快捷键、马上又要说话时重启
const IDLE_POLLS: u32 = 3;
const IDLE_POLL: Duration = Duration::from_secs(10);

fn auto_update_on<R: Runtime>(app: &AppHandle<R>) -> bool {
    app.state::<crate::AppState>().settings.read().unwrap().auto_update
}

/// 开启了自动更新时，等没有在录音、识别或挑选候选，再下载安装并重启
pub fn install_when_idle<R: Runtime>(app: &AppHandle<R>) {
    if !auto_update_on(app) || AUTO_PENDING.swap(true, Ordering::SeqCst) {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let mut idle = 0;
        while idle < IDLE_POLLS {
            tokio::time::sleep(IDLE_POLL).await;
            idle = if crate::controller::BUSY.load(Ordering::Relaxed) { 0 } else { idle + 1 };
        }
        AUTO_PENDING.store(false, Ordering::SeqCst);
        // 等待期间可能已手动更新，或关掉了开关
        if state() == "available" && auto_update_on(&app) {
            install(&app);
        }
    });
}

/// 下载并安装最新版，完成后重启
pub fn install<R: Runtime>(app: &AppHandle<R>) {
    if matches!(state().as_str(), "checking" | "downloading") {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        set(&app, json!({ "state": "downloading", "progress": 0 }));
        let r = async {
            let u = app.updater()?.check().await?.ok_or_else(|| anyhow::anyhow!("已是最新版本"))?;
            let (mut got, mut last) = (0u64, 0u64);
            let a = app.clone();
            u.download_and_install(
                move |n, total| {
                    got += n as u64;
                    let p = total.filter(|t| *t > 0).map_or(0, |t| got * 100 / t);
                    if p != last {
                        last = p;
                        set(&a, json!({ "state": "downloading", "progress": p }));
                    }
                },
                || {},
            )
            .await?;
            anyhow::Ok(())
        }
        .await;
        match r {
            Ok(()) => app.restart(),
            Err(e) => set(&app, json!({ "state": "error", "error": e.to_string() })),
        }
    });
}
