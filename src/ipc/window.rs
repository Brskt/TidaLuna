use crate::app_state::{AppState, IpcMessage, Opener, open_in_os, toggle_devtools, with_state};
use crate::db::Setting;
use crate::ui::activation::ACTIVATION;
use crate::ui::app_window::AppWindow;
use crate::ui::flush::{FlushBatch, run_flush_batch, take_flush_batch};
use crate::ui::menu::{HamburgerMenuDelegate, MenuCommand};
use cef::*;

pub(crate) fn handle_window_ipc(msg: &IpcMessage) {
    match msg.channel.as_str() {
        "window.close" => {
            if let Some(window) = AppWindow::current() {
                window.close();
            } else {
                crate::app_state::quit_loop();
            }
        }
        "window.minimize" => {
            if let Some(window) = AppWindow::current() {
                window.minimize();
            }
        }
        "window.maximize" | "window.unmaximize" => {
            if let Some(window) = AppWindow::current() {
                let was_max = window.is_maximized();
                if was_max {
                    window.restore();
                } else {
                    window.maximize();
                }
                let batch = with_state(|state| notify_window_state(state, !was_max, false));
                if let Some(batch) = batch {
                    run_flush_batch(batch);
                }
            }
        }
        "window.devtools" => {
            toggle_devtools();
        }
        "menu.clicked" => {
            let (Some(x), Some(y)) = (msg.pixel_arg(0), msg.pixel_arg(1)) else {
                crate::vprintln!("[IPC]    Refused menu.clicked: not two screen coordinates");
                return;
            };

            // Tried, not awaited: this mutex's holders (a store's row, a step of an eviction or
            // a Clear) can stall behind the disk, and waiting would put that on the UI thread.
            // The size is only a label; the fallback below covers a busy lock.
            let cache_label = if let Ok(cache) = crate::state::AUDIO_CACHE.try_lock() {
                let size = crate::player::cache::format_size(cache.total_size());
                format!("Clear Cache ({size})")
            } else {
                "Clear Cache".to_string()
            };

            if let Some(window) = AppWindow::current() {
                let client = window.client_area_bounds_in_screen();
                // Any frame can send this channel: an overflowing point is refused, never wrapped.
                let (Some(x), Some(y)) = (client.x.checked_add(x), client.y.checked_add(y)) else {
                    crate::vprintln!("[IPC]    Refused menu.clicked: the point leaves the screen");
                    return;
                };
                let mut delegate = HamburgerMenuDelegate::new(0);
                if let Some(mut menu) = menu_model_create(Some(&mut delegate)) {
                    menu.add_item(
                        MenuCommand::PlayPause as i32,
                        Some(&CefString::from("Play / Pause")),
                    );
                    menu.add_item(MenuCommand::Next as i32, Some(&CefString::from("Next")));
                    menu.add_item(MenuCommand::Prev as i32, Some(&CefString::from("Previous")));
                    menu.add_item(MenuCommand::Stop as i32, Some(&CefString::from("Stop")));
                    menu.add_separator();
                    menu.add_item(
                        MenuCommand::Settings as i32,
                        Some(&CefString::from("Settings")),
                    );
                    menu.add_item(
                        MenuCommand::ClearCache as i32,
                        Some(&CefString::from(cache_label.as_str())),
                    );
                    menu.add_item(
                        MenuCommand::OpenData as i32,
                        Some(&CefString::from("Open Data Folder")),
                    );
                    menu.add_item(
                        MenuCommand::DevTools as i32,
                        Some(&CefString::from("DevTools (F12)")),
                    );
                    menu.add_separator();
                    menu.add_item(
                        MenuCommand::About as i32,
                        Some(&CefString::from("About TidaLunar")),
                    );
                    menu.add_separator();
                    menu.add_item(
                        MenuCommand::Logout as i32,
                        Some(&CefString::from("Log Out")),
                    );
                    menu.add_item(MenuCommand::Exit as i32, Some(&CefString::from("Exit")));

                    let screen_point = Point { x, y };
                    window.show_menu(
                        Some(&mut menu),
                        Some(&screen_point),
                        MenuAnchorPosition::TOPLEFT,
                    );
                }
            }
        }
        "window.drag" => {
            // Drag is handled by CSS -webkit-app-region: drag
            // + DragHandler forwarding to Window::set_draggable_regions.
        }
        "window.open_url" => {
            let url = msg.arg(0);
            if !url.is_empty() {
                if let Some(parsed) = crate::app_state::safe_open_url(url) {
                    open_for_page("window.open_url", || parsed.as_str().to_owned());
                } else {
                    crate::vprintln!("[IPC]    Blocked window.open_url: not https");
                }
            }
        }
        "window.navigate_self" => {
            let url = msg.arg(0);
            if !url.is_empty() {
                let kind = crate::ui::nav::PageKind::classify(url);
                let allowed = crate::app_state::safe_open_url(url).is_some()
                    && matches!(kind, crate::ui::nav::PageKind::AuthHost);
                if allowed {
                    crate::vprintln!(
                        "[AUTH]   navigate_self -> {}",
                        crate::util::truncate_str(&crate::util::redact_url_query(url), 120)
                    );
                    let browser = with_state(|state| state.browser.clone());
                    if let Some(Some(browser)) = browser
                        && let Some(frame) = browser.main_frame()
                    {
                        let cef_url = CefString::from(url);
                        frame.load_url(Some(&cef_url));
                    }
                } else {
                    crate::vprintln!("[AUTH]   Blocked navigate_self: not an auth host");
                }
            }
        }
        "web.loaded" => {
            crate::ui::proactive_refresh::trigger_if_needed();
        }
        "settings.close_to_tray" => {
            crate::vprintln!("[TRAY]   IPC settings.close_to_tray received");
            let enabled = msg.args.first().and_then(|v| v.as_bool()).unwrap_or(false);
            crate::state::db().post_latest(Setting::CloseToTray, move |_, conn| {
                crate::settings::save_close_to_tray(conn, enabled);
            });
            if enabled {
                let created = if !crate::platform::tray::has_tray() {
                    crate::platform::tray::create_tray()
                } else {
                    true
                };
                with_state(|state| {
                    state.close_to_tray = created;
                });
                if !created {
                    crate::state::db().post_latest(Setting::CloseToTray, |_, conn| {
                        crate::settings::save_close_to_tray(conn, false);
                    });
                    crate::app_state::eval_js(
                        "if(typeof window.__LUNAR_SET_CLOSE_TO_TRAY__==='function')\
                         window.__LUNAR_SET_CLOSE_TO_TRAY__(false);",
                    );
                }
            } else {
                with_state(|state| {
                    state.close_to_tray = false;
                });
                crate::platform::tray::destroy_tray();
                if let Some(window) = AppWindow::current() {
                    window.show();
                }
            }
        }
        #[cfg(target_os = "windows")]
        "settings.volume_sync" => {
            let enabled = msg.args.first().and_then(|v| v.as_bool()).unwrap_or(true);
            crate::state::db().post_latest(Setting::VolumeSync, move |_, conn| {
                crate::settings::save_volume_sync(conn, enabled);
            });
            crate::app_state::with_state(|state| {
                let _ = state.player.set_volume_sync(enabled);
            });
            crate::vprintln!("[PLAYER] Volume sync set to {enabled}");
        }
        #[cfg(target_os = "windows")]
        "settings.asio" => {
            // Persist the ASIO toggle (the mode switch itself rides on `player.devices.set`;
            // this only saves the preference, re-seeded into the frontend on next boot).
            let enabled = msg.args.first().and_then(|v| v.as_bool()).unwrap_or(false);
            crate::state::db().post_latest(Setting::Asio, move |_, conn| {
                crate::settings::save_asio(conn, enabled);
            });
            crate::vprintln!("[PLAYER] ASIO mode persisted: {enabled}");
        }
        "updater.apply" => {
            crate::updater::handle_updater_apply(msg);
        }
        "updater.dismiss" => {
            crate::updater::handle_updater_dismiss(msg);
        }
        "updater.cancel" => {
            crate::updater::handle_updater_cancel();
        }
        // TIDAL's hourly `checkForUpdatesSilently` is answered by our own update check.
        "updater.check.silently" => {
            crate::updater::trigger_update_check();
        }
        "updater.set_auto_check" => {
            let enabled = msg.args.first().and_then(|v| v.as_bool()).unwrap_or(true);
            crate::state::db().post_latest(Setting::UpdateAutoCheck, move |_, conn| {
                crate::settings::save_update_auto_check(conn, enabled);
            });
            crate::vprintln!("[UPDATER] Auto-check set to {enabled}");
        }
        "settings.set_plugin_update_at_boot" => {
            let enabled = msg.args.first().and_then(|v| v.as_bool()).unwrap_or(true);
            crate::state::db().post_latest(Setting::PluginUpdateAtBoot, move |_, conn| {
                crate::settings::save_plugin_update_at_boot(conn, enabled);
            });
            crate::vprintln!("[PLUGIN] Update check at launch set to {enabled}");
        }
        "updater.set_channel" => {
            // save_update_channel normalizes anything but "dev" to "stable", and
            // `from_setting` maps the same string the same way. The value handed to the
            // updater is the one a later check will be compared against; the two
            // normalizations have to agree.
            let channel = msg.arg(0).to_string();
            let now = crate::updater::UpdateChannel::from_setting(&channel);
            crate::state::db().post_latest(Setting::UpdateChannel, move |_, conn| {
                crate::settings::save_update_channel(conn, &channel);
            });
            crate::updater::channel_changed(now);
            crate::vprintln!("[UPDATER] Channel set to {}", msg.arg(0));
        }
        "settings.set_log_level" => {
            let level = msg
                .args
                .first()
                .and_then(|v| v.as_u64())
                .unwrap_or(0)
                .min(crate::logging::MAX_LOG_LEVEL as u64) as u8;
            crate::state::db().post_latest(Setting::LogLevel, move |_, conn| {
                crate::settings::save_log_level(conn, level);
            });
            crate::logging::set_log_level(level);
            // Push the effective (env-folded) level to the renderer for the player.dbg
            // gate to match; the UI can't compute the env floor itself.
            crate::app_state::eval_js(&format!(
                "window.__TIDALUNAR_LOG_LEVEL__ = {};",
                crate::logging::log_level()
            ));
            crate::vprintln!("[LOGGING] Log level set to {level}");
        }
        "settings.set_console" => {
            let enabled = msg.args.first().and_then(|v| v.as_bool()).unwrap_or(false);
            crate::state::db().post_latest(Setting::Console, move |_, conn| {
                crate::settings::save_console(conn, enabled);
            });
            crate::vprintln!("[LOGGING] Console window set to {enabled} (applies on restart)");
        }
        "settings.clear_audio_cache" => {
            crate::player::cache::queue_clear();
            crate::video::cover_cache::queue_clear();
        }
        // Not Windows-gated: crossfade rides the shared cpal path, which every
        // platform uses. The exclusive and ASIO backends ignore it.
        // One channel carrying BOTH values, because what the player needs is a
        // function of the two: zero seconds when the switch is off. Separate
        // channels could not compute it without reading back whichever value did
        // not just change.
        "settings.set_crossfade" => {
            let enabled = msg.args.first().and_then(|v| v.as_bool()).unwrap_or(false);
            // The contract is whole seconds, 0 to 12, and the UI refuses anything
            // else. This is the last line, not the enforcement: read as f64 because
            // `as_u64` is syntactic and rejects 6.0 as readily as 6.5, whose
            // fallback would store "off" while the UI still showed a duration.
            // Rounding an out-of-contract value beats silently disabling the
            // feature.
            let secs = msg
                .args
                .get(1)
                .and_then(|v| v.as_f64())
                .filter(|s| s.is_finite() && *s >= 0.0)
                .map(|s| {
                    s.round()
                        .min(crate::player::crossfade::MAX_CROSSFADE_SECS as f64)
                        as u8
                })
                .unwrap_or(0);
            crate::state::db().post_latest(Setting::Crossfade, move |_, conn| {
                crate::settings::save_crossfade_enabled(conn, enabled);
                crate::settings::save_crossfade_secs(conn, secs);
            });
            let effective = if enabled { secs } else { 0 };
            crate::app_state::with_state(|state| {
                let _ = state.player.set_crossfade_secs(effective);
            });
            crate::vprintln!("[PLAYER] Crossfade {enabled}, {secs}s (effective {effective}s)");
        }
        // The page's confirmation that the banner of `settings.store_repair` is on the screen.
        "settings.store_repair_ack" => {
            crate::state::db().post_latest(Setting::StoreRepairAck, |plugins, settings| {
                crate::db::acknowledge_repairs(plugins, settings);
            });
        }
        // The video codec is wanted by a caller that cannot wait (a synchronous `isTypeSupported`):
        // fire-and-forget, the outcome arrives on `settings.video_codec_state`.
        "settings.video_codec_demand" => {
            crate::video::codec::note_demand();
        }
        "settings.open_logs_dir" => {
            open_for_page("settings.open_logs_dir", || {
                let dir = crate::state::cache_data_dir().join("logs");
                let _ = std::fs::create_dir_all(&dir);
                dir
            });
        }
        "settings.open_log_file" => {
            open_for_page("settings.open_log_file", || {
                crate::state::cache_data_dir().join("console.log")
            });
        }
        // Gated: a looping plugin must not drive the log. The name may carry a native token.
        _ => crate::vprintln!(
            "[IPC]    No handler for {}",
            crate::ui::log_safe_channel(&msg.channel)
        ),
    }
}

/// Opens what `target` returns for a page's call, spending the ticket of the user's last input.
/// Without a recent input nothing opens; the refusal log is gated against a looping plugin.
fn open_for_page<T: AsRef<std::ffi::OsStr>>(channel: &str, target: impl FnOnce() -> T) {
    let Some(ticket) = ACTIVATION.take(std::time::Instant::now()) else {
        crate::vprintln!("[IPC]    Refused {channel}: no user input");
        return;
    };
    open_in_os(target(), Opener::Page(ticket));
}

pub(crate) fn notify_window_state(
    state: &mut AppState,
    maximized: bool,
    fullscreen: bool,
) -> FlushBatch {
    let js = format!(
        "if (window.__TIDAL_CALLBACKS__ && window.__TIDAL_CALLBACKS__.window) \
         {{ window.__TIDAL_CALLBACKS__.window.updateState({maximized}, {fullscreen}); }}"
    );
    state.pending_misc_js.push(js);
    take_flush_batch(state)
}
