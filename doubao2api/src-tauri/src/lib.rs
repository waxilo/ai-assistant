//! 应用装配：单实例、状态、后台网关、托盘。

#![recursion_limit = "256"]

mod accel;
mod alerts;
mod autoupdate;
mod codex;
mod commands;
mod doubao;
mod gateway;
mod httpsrv;
mod logs;
mod notify;
mod tray;

use std::sync::Arc;
use tauri::Manager;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            tray::show_main(app);
        }))
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .setup(|app| {
            let dir = app.path().app_data_dir()?;
            let state = Arc::new(doubao::State::load(dir));
            // 导入是本地小文件读取，同步完成，保证首屏就有账号。
            match state.import_local() {
                Ok(r) => logs::push(
                    &state.dir,
                    logs::CAT_SYSTEM,
                    "",
                    &format!(
                        "启动同步本机豆包账号：新增 {}，更新 {}，共 {}",
                        r.added, r.updated, r.total
                    ),
                    true,
                ),
                Err(e) => logs::push(
                    &state.dir,
                    logs::CAT_SYSTEM,
                    "",
                    &format!("启动同步本机账号失败：{e}"),
                    false,
                ),
            }
            app.manage(state.clone());

            // 续签与积分要发网络请求，放后台，不阻塞启动。
            {
                let st = state.clone();
                std::thread::spawn(move || {
                    let (alive, expired, error) = doubao::renew_all_sessions(&st);
                    let total = alive + expired + error;
                    if expired > 0 || error > 0 {
                        logs::push(
                            &st.dir,
                            logs::CAT_SYSTEM,
                            "",
                            &format!(
                                "启动自动续签：{alive}/{total} 有效，{expired} 个已失效，{error} 个未完成"
                            ),
                            expired == 0 && error == 0,
                        );
                    }
                    let (ok, total) = doubao::refresh_all_credits(&st);
                    logs::push(
                        &st.dir,
                        logs::CAT_SYSTEM,
                        "",
                        &format!("启动刷新积分：{ok}/{total} 成功"),
                        ok == total,
                    );
                    doubao::refresh_quota_pages(&st);
                    doubao::checkin::auto_checkin_on_start(&st);
                });
            }
            // 运行期间定时同步本机登录态并自动续签。
            doubao::spawn_auto_renew(state.clone());
            // 每日定时自动签到（应用保持运行才会触发）。
            doubao::checkin::spawn_scheduler(state.clone());
            // 模型目录（21 个模型）随网页下发，启动时刷新，失败用内置兜底。
            doubao::catalog::spawn_refresh(state.clone());
            // 对外 API 网关：按设置启停/换端口重绑。
            gateway::spawn(app.handle().clone());
            // 静默自动更新：每天设定时刻自动查、下、装。
            autoupdate::spawn(app.handle().clone());
            tray::setup(app.handle())?;
            Ok(())
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                // 主窗口「关闭 = 收进托盘」。
                if window.label() == "main" {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::app_version,
            commands::get_accounts,
            commands::import_local_accounts,
            commands::refresh_credits,
            commands::checkin_one,
            commands::checkin_all,
            commands::remove_account,
            commands::test_account,
            commands::get_settings,
            commands::save_settings,
            commands::test_notify,
            commands::get_autostart,
            commands::set_autostart,
            commands::gateway_status,
            commands::gateway_key_rotate,
            commands::chat_models,
            commands::qoder_status,
            commands::qoder_connect,
            commands::qoder_disconnect,
            commands::codex_status,
            commands::codex_connect,
            commands::codex_disconnect,
            commands::debug_send,
            commands::get_logs,
            commands::clear_logs,
            accel::update_accelerated,
        ])
        .build(tauri::generate_context!())
        .expect("error while running tauri application");

    app.run(|handle, event| {
        let _ = &handle;
        match &event {
            #[cfg(target_os = "macos")]
            tauri::RunEvent::Reopen { .. } => tray::show_main(handle),
            _ => {}
        }
    });
}
