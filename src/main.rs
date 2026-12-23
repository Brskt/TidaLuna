#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
// A bare print reaches neither the LOGS gate nor <data_dir>/console.log: vprintln!
// for what the level may silence, verr! for a failure with no other channel.
// Crate-local: the updater has a real console and prints through its own say!.
#![deny(clippy::print_stderr, clippy::print_stdout)]
#![deny(clippy::allow_attributes)]
mod app_state;
mod audio;
mod boot_tokens;
mod bridge;
mod connect;
mod db;
mod debug;
mod frontend;
mod ipc;
mod logging;
mod native_runtime;
mod platform;
mod player;
mod plugins;
mod settings;
mod state;
mod ui;
mod updater;
mod util;
mod video;

use app_state::{APP_STATE, AppState};
use boot_tokens::restore_at_boot;
use cef::wrapper::message_router::{
    MessageRouterConfig, MessageRouterRendererSide, RendererSideRouter,
};
use cef::*;
#[cfg(not(target_os = "macos"))]
use platform::refusal::refuse_install_dir_not_text;
use platform::refusal::{refuse_to_start, refuse_without_data_dir};
use player::{Player, PlayerEvent};
use std::sync::{Arc, Mutex};
use ui::flush::PlayerEventTask;

/// Populate DISPLAY when launched from a shell without a graphical session env;
/// the X11 ozone backend needs it to reach the X server (XWayland under a
/// Wayland session, or a native X server).
#[cfg(target_os = "linux")]
fn ensure_x11_env() {
    if std::env::var_os("DISPLAY").is_none() {
        // SAFETY: one thread runs here: `main` has started none, and `/proc/self/task` shows that
        // the linked libraries' constructors leave none.
        unsafe {
            std::env::set_var("DISPLAY", ":0");
        }
    }
}

/// Refuses the launch on a `chrome-sandbox` that is present but usable as neither sandbox.
#[cfg(target_os = "linux")]
fn check_chrome_sandbox(exe_dir: Option<&std::path::Path>) {
    use std::os::unix::fs::MetadataExt;
    use std::path::PathBuf;

    // Resolution order:
    //   1. CHROME_DEVEL_SANDBOX env (set by /usr/bin/tidalunar.real launcher
    //      under packaged install, points at /opt/tidalunar/bin/cef/chrome-sandbox).
    //   2. exe_dir-relative bin/cef/chrome-sandbox (covers unpackaged dev runs
    //      and the .tar.gz, which ships the helper without the setuid bit).
    let sandbox_path: Option<PathBuf> = std::env::var_os("CHROME_DEVEL_SANDBOX")
        .map(PathBuf::from)
        .or_else(|| exe_dir.map(|d| d.join("bin").join("cef").join("chrome-sandbox")));

    if let Some(path) = sandbox_path {
        match std::fs::metadata(&path) {
            Ok(meta) => {
                let mode = meta.mode();
                let is_setuid_root = meta.uid() == 0 && (mode & 0o4000) != 0;
                let is_executable = (mode & 0o111) != 0;
                // Both are valid:
                //   - setuid root -> legacy SUID sandbox (postinst chmod 4755
                //     when unprivileged userns is unavailable)
                //   - normal executable, not setuid -> namespace sandbox
                //     (Chromium picks userns automatically when chrome-sandbox
                //     is present but not setuid root)
                // Fail fast when the file is there and is neither: an administrative
                // misconfiguration, loud rather than a silent fallback to no sandbox.
                // Fatal: must be loud at LOGS=0, and still traced on a desktop
                // launch where nothing is attached to stderr.
                if !is_setuid_root && !is_executable {
                    refuse_to_start(&format!(
                        "chrome-sandbox at {} is neither setuid-root nor a normal \
                        executable. Reinstall the .deb or fix the binary's permissions.",
                        path.display()
                    ));
                }
            }
            Err(_) => {
                // Any failure to read it, absence most often, is left to Chromium: it falls back
                // to the namespace sandbox when userns is available, or says why it cannot
                // (Ubuntu 24.04+ apparmor, no .deb profile).
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn attach_or_alloc_console() {
    use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AllocConsole, AttachConsole};
    // SAFETY: neither call takes a pointer.
    unsafe {
        // Reuse the launching terminal; AllocConsole only when there's no parent.
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            AllocConsole();
        }
    }
}

/// Names the process `com.tidalunar.app` for the shell, and registers `TidaLunar` as that id's
/// display name.
#[cfg(target_os = "windows")]
fn register_app_user_model_id() {
    // SAFETY: each string is UTF-16 ending in a NUL and outlives its call, the length passed is
    // `value`'s in bytes, and `hkey` is used only once the create call has filled it.
    unsafe {
        use windows_sys::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
        let app_id: Vec<u16> = "com.tidalunar.app\0".encode_utf16().collect();
        SetCurrentProcessExplicitAppUserModelID(app_id.as_ptr());

        use windows_sys::Win32::System::Registry::{
            HKEY_CURRENT_USER, KEY_WRITE, REG_SZ, RegCreateKeyExW, RegSetValueExW,
        };
        let subkey: Vec<u16> = "Software\\Classes\\AppUserModelId\\com.tidalunar.app\0"
            .encode_utf16()
            .collect();
        let mut hkey = core::ptr::null_mut();
        if RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            core::ptr::null(),
            0,
            KEY_WRITE,
            core::ptr::null(),
            &mut hkey,
            core::ptr::null_mut(),
        ) == 0
        {
            let name: Vec<u16> = "DisplayName\0".encode_utf16().collect();
            let value: Vec<u16> = "TidaLunar\0".encode_utf16().collect();
            let _ = RegSetValueExW(
                hkey,
                name.as_ptr(),
                0,
                REG_SZ,
                value.as_ptr().cast(),
                (value.len() * 2) as u32,
            );
            windows_sys::Win32::System::Registry::RegCloseKey(hkey);
        }
    }
}

/// Guards the app's own folders against plugin writes, except the native plugins' data dirs: the
/// install folder when it is known, and the data dir always.
fn install_protected(install_root: Option<&std::path::Path>, recovered: &updater::Recovered) {
    let data = state::cache_data_dir();
    let roots: Vec<&std::path::Path> = install_root.into_iter().chain([data.as_path()]).collect();
    platform::install_guard::install(
        platform::install_guard::Protected::new(&roots, &ipc::plugin::native_data_dirs()),
        recovered,
    );
}

/// The whole `.app`, or the exe's folder for a build run from outside one.
#[cfg(target_os = "macos")]
fn protected_bundle() -> Option<std::path::PathBuf> {
    let root = std::env::current_exe()
        .ok()
        .and_then(|exe| platform::install_guard::bundle_root(&exe));
    if root.is_none() {
        crate::verr!(
            "[GUARD]  Cannot locate the .app bundle; plugin writes into it are not refused"
        );
    }
    root
}

fn main() {
    // First of all: a helper reads a plugin's source, and must reach no log, lock, CEF or database.
    if plugins::transpile_helper::is_helper_launch(std::env::args_os()) {
        plugins::transpile_helper::run();
    }
    #[cfg(not(target_os = "linux"))]
    if native_runtime::launcher::is_launch(std::env::args_os()) {
        native_runtime::launcher::run();
    }

    // Seed the live log level from the LOGS env var before anything can log.
    logging::init_env_floor();

    // Reuse the launching terminal's console; AllocConsole only when there's no
    // parent (Explorer). The --type= guard skips CEF subprocesses. This early
    // block is driven by the LOGS env var only (DB isn't open yet).
    #[cfg(target_os = "windows")]
    if logging::log_level() >= 1 && !platform::process_args::is_helper_process(std::env::args_os())
    {
        attach_or_alloc_console();
    }

    #[cfg(target_os = "windows")]
    register_app_user_model_id();

    // Windows and Linux read their bundled CEF payloads relative to the running
    // executable. macOS carries them inside the .app and resolves them
    // elsewhere; nothing there consumes this.
    #[cfg(not(target_os = "macos"))]
    let exe_dir = match state::install_dir(std::env::current_exe()) {
        state::InstallDir::Found(dir) => Some(dir),
        state::InstallDir::Unknown => None,
        state::InstallDir::NotText => refuse_install_dir_not_text(),
    };

    // Set DLL search directory to bin/cef/, where delay-loaded libcef.dll lives
    #[cfg(target_os = "windows")]
    if let Some(ref dir) = exe_dir {
        let cef_dir = dir.join("bin").join("cef");
        let wide: Vec<u16> = std::os::windows::ffi::OsStrExt::encode_wide(cef_dir.as_os_str())
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: `wide` ends in a NUL and lives through the call.
        unsafe {
            windows_sys::Win32::System::LibraryLoader::SetDllDirectoryW(wide.as_ptr());
        }
    }

    #[cfg(target_os = "linux")]
    ensure_x11_env();

    // Adopts the sandbox context in a subprocess, then fills the CEF dispatch
    // table while it is still empty: api_hash just below is the first entry point
    // that would otherwise be a null pointer. The guard outlives every CEF call.
    #[cfg(target_os = "macos")]
    let _cef_bootstrap = platform::cef_loader::bootstrap();

    let _ = api_hash(sys::CEF_API_VERSION_LAST, 0);

    let args = platform::process_args::ProcessArgs::new();
    let Some(cmd_line) = args.as_cmd_line() else {
        refuse_to_start("TidaLunar could not read its command line.");
    };

    let switch = CefString::from("type");
    let is_browser = cmd_line.has_switch(Some(&switch)) != 1;

    // From the first line that runs in the browser alone: a panic on this thread stops the
    // launch with a reason on screen until `on_context_initialized` has asked for the window.
    // The log hook goes in first: the guard chains to it and the line lands before the refusal.
    if is_browser {
        logging::install_panic_log();
        platform::refusal::guard_launch();
    }

    // Subprocesses inherit the environment the browser was resolved from.
    if is_browser && state::data_dir().is_none() {
        refuse_without_data_dir();
    }

    #[cfg(target_os = "linux")]
    if is_browser {
        check_chrome_sandbox(exe_dir.as_deref());
    }

    // `open_command`'s `--` sits in HKCU, where any process of this user can
    // rewrite it, and an install that has not relaunched still carries the form
    // without it. Windows alone: `%U` on the Linux entry is plural by spec.
    #[cfg(target_os = "windows")]
    {
        let carried: Vec<String> = std::env::args_os()
            .skip(1)
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        // Fatal rather than dropped: `initialize` below reads the same line again
        // from the OS.
        if ui::deep_link::classify_launch(&carried) == ui::deep_link::Launch::LinkAndMore {
            refuse_to_start(
                "TidaLunar refused this launch: a tidal:// link arrived together with \
                other arguments, which the link handler never passes.",
            );
        }
    }

    let renderer_config = MessageRouterConfig::default();
    let renderer_router = RendererSideRouter::new(renderer_config);

    let mut app = ui::TidalApp::new(renderer_router);
    let ret = execute_process(
        Some(args.as_main_args()),
        Some(&mut app),
        std::ptr::null_mut(),
    );
    if !is_browser {
        std::process::exit(ret);
    }

    // An OS handler launch carries the clicked URL here. Read before the guard,
    // since a duplicate launch has to hand it over on its way out and the
    // surviving one has to keep it for the window it is about to build.
    let launch_url = ui::deep_link::url_from_args(std::env::args_os().skip(1));

    // Single-instance guard, before any DB/SDK/Connect/CEF work: a duplicate would
    // otherwise race (and could purge) the running instance's SDK store. It signals
    // the running window to focus, then exits.
    let app_lock = match platform::app_lock::acquire_or_signal(launch_url.as_deref()) {
        Some(lock) => lock,
        None => return,
    };

    // The link the launch events carried when the command line had none: older than any link
    // clicked later, and shown like a command-line link.
    #[cfg(target_os = "macos")]
    let launch_url = launch_url.or_else(|| app_lock.late_link().map(str::to_owned));

    // Rotates the shared log for any launch past the guard, the lock held or not: an Unguarded
    // launch boots too, and may rename the file of an instance still writing it. This runs first
    // because applying the level below opens the sink.
    crate::logging::adopt_session_log(&app_lock);

    // After that rotation, never before, because this one speaks through `verr!`,
    // which opens the very file the line above moves.
    app_lock.report_channels();

    // Ahead of everything that logs: the persisted level lives in the DB, and a
    // gated line emitted before it is known reaches neither stderr nor the file,
    // making it not late output but no output. Nothing here needs the tokio
    // runtime, and the guard above is the only order this region enforces.
    let data_dir = state::cache_data_dir();
    if let Err(e) = std::fs::create_dir_all(&data_dir) {
        crate::vprintln!("[DB] Failed to create data dir {}: {e}", data_dir.display());
    }
    let db_actor = db::DbActor::open(&data_dir).unwrap_or_else(|e| refuse_to_start(&e.refusal()));
    let _ = state::DB.set(db_actor);
    // Locals drop in reverse: this one after the runtime declared below (tasks left past its
    // bound find the stores closed) and before `app_lock` (no second instance opens the files
    // mid-checkpoint).
    let close_stores = CloseStoresOnReturn;
    // From here a quit signal flushes the queued writes before it ends the boot.
    #[cfg(unix)]
    platform::quit::signal::install();

    // Load the bootstrap settings snapshot once, off the CEF UI thread, as the
    // single source of truth: used here for the early log level + Windows console
    // decision, and later for the init-script globals. Browser-only here, no
    // --type= guard needed. The env path opens the console first; only attach
    // when it didn't (no double-alloc).
    let boot = crate::state::db().call_settings(crate::settings::load_boot_settings);
    let _ = crate::state::BOOT_SETTINGS.set(boot);
    crate::logging::set_log_level(boot.log_level);
    #[cfg(target_os = "windows")]
    if boot.console && crate::logging::log_level() >= 1 && crate::logging::env_log_level() < 1 {
        attach_or_alloc_console();
    }

    // After the log level, for its lines to reach the log; `Recovered` says what waits on it.
    let recovered = match updater::recover_interrupted_update() {
        Ok(recovered) => recovered,
        // Booted on files the updater or the installer is replacing, or that an interrupted update
        // left mixed.
        Err(holder) => {
            // Closed first: a link the channel handed over meanwhile waits in the pending slot,
            // and is newer than the command line's.
            platform::app_lock::close_channel();
            let link = ui::deep_link::take_pending()
                .map(|target| target.to_link())
                .or(launch_url);
            // `None` without a link; else whether it was kept, read by the log and the notice.
            let deferred = link.map(|raw| match app_lock.writers() {
                platform::app_lock::Writers::Sole => {
                    ui::deep_link::defer_link(&data_dir, &raw).map_err(|e| e.to_string())
                }
                // Without the instance lock the next boot may not be the one to read it, and the
                // link would open at some later launch.
                platform::app_lock::Writers::Shared => Err("another instance may run".to_owned()),
            });
            let fate = match &deferred {
                None => String::new(),
                Some(Ok(())) => ", its link kept for the next launch".to_owned(),
                Some(Err(why)) => format!(", and the link it carried is dropped: {why}"),
            };
            crate::verr!("[UPDATER] {}; this launch exits{fate}", holder.why());
            if let Some(notice) = holder.notice(matches!(deferred, Some(Ok(())))) {
                // Let go before the notice, which stays up as long as its reader does: a launch
                // meanwhile then shows its own instead of waiting on this one.
                drop(close_stores);
                drop(app_lock);
                platform::refusal::tell(&notice);
            }
            return;
        }
    };
    // Deletes what a previous run set aside or left unfinished when it quit, and a staging that is
    // no update. The scan adopts none of those.
    updater::sweep_staging_trash();
    // And the staged files a killed run left beside their destinations; a live one is locked.
    crate::util::staged_file::sweep_staged(&data_dir);
    crate::video::codec::sweep_staged();
    // Its repairs ran inside the open above; another instance's may still be running.
    if let platform::app_lock::Writers::Sole = app_lock.writers() {
        db::clear_working_files(&data_dir);
    }

    // The front files, read once here: before CEF (no CEF thread waits on the disk), and after
    // the log level, which gates the folder line below.
    let front_dir =
        frontend::dir::frontend_dir(&recovered).unwrap_or_else(|e| refuse_to_start(&e.refusal()));
    if front_dir.origin == frontend::dir::DirOrigin::Override {
        crate::verr!(
            "[FRONT]  Running the front from {} ({})",
            front_dir.path.display(),
            frontend::dir::OVERRIDE_ENV
        );
    }
    crate::vprintln!("[FRONT]  Front folder: {}", front_dir.path.display());
    let front = frontend::load::load(&front_dir)
        .unwrap_or_else(|e| refuse_to_start(&e.refusal(&front_dir)));
    frontend::load::install(front);
    #[cfg(not(target_os = "macos"))]
    install_protected(exe_dir.as_deref(), &recovered);
    #[cfg(target_os = "macos")]
    install_protected(protected_bundle().as_deref(), &recovered);

    // A launch turned away by an update or the installer left its link, read under the instance
    // lock alone; a link this launch carries is newer.
    let deferred = match app_lock.writers() {
        platform::app_lock::Writers::Sole => ui::deep_link::take_deferred(&data_dir),
        platform::app_lock::Writers::Shared => None,
    };
    let launch_url = launch_url.or(deferred);
    // Validated and held; the startup navigation drains it in place of the home page. A link the
    // channel handed over during the boot is newer, and stays.
    if let Some(raw) = &launch_url {
        ui::deep_link::deliver_carried(raw);
    }

    // Past the subprocess early-exit and the instance lock, only the surviving
    // browser process may touch the desktop entry or the scheme registration.
    #[cfg(target_os = "linux")]
    platform::desktop_entry::install();
    // Separate call because `install` returns early for a managed or packaged
    // install; those ship the entry, and the scheme still needs claiming.
    #[cfg(target_os = "linux")]
    platform::desktop_entry::claim_scheme_default();
    #[cfg(target_os = "windows")]
    platform::url_scheme::register();
    // Before CEF starts its loop, a link clicked while the app is booting is
    // dispatched as soon as the handler exists, and there is none before this.
    #[cfg(target_os = "macos")]
    platform::url_event::install();

    let rt = BoundedRuntime(Some(
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap_or_else(|e| {
                refuse_to_start(&format!(
                    "TidaLunar cannot start its background threads ({e}). The system may be out \
                    of threads, memory or file handles."
                ))
            }),
    ));
    let rt_handle = rt.handle();
    state::RT_HANDLE
        .set(rt_handle.clone())
        .expect("RT_HANDLE already initialized");

    // Warm the audio cache in parallel with the rest of boot: eager init here
    // delayed first paint, and fully lazy would bill the SQLite open to the
    // first track load or menu open. A racing first use just blocks on the
    // LazyLock until the open finishes.
    if let Err(e) = std::thread::Builder::new()
        .name("cache-warm".into())
        .spawn(|| {
            // The pass a cache left over its cap owes runs here, once the cache is shared.
            crate::player::cache::AudioCache::settle_after_open(&crate::state::AUDIO_CACHE);
        })
    {
        crate::vprintln!("[CACHE]  Warm thread spawn failed ({e})");
    }

    crate::video::codec::start(&rt_handle, boot.video_codec_enabled);

    crate::vprintln!("[INIT]   TidaLunar v{}", env!("CARGO_PKG_VERSION"));
    crate::vprintln!("[INIT]   Chromium {}", state::chromium_version());
    // Guarded, not just logged: asking Bun its version spawns it, and `vprintln!`
    // evaluates arguments before the level check.
    if crate::logging::log_level() >= 1 {
        match native_runtime::bundled_bun_version(&recovered) {
            Some(v) => crate::vprintln!("[INIT]   Bun v{v}"),
            None => crate::vprintln!("[INIT]   Bun not found in bin/"),
        }
    }

    let player = Arc::new(Player::tagged(
        move |event: PlayerEvent, owner| {
            let mut task = PlayerEventTask::new(event, owner);
            post_task(ThreadId::UI, Some(&mut task));
        },
        rt_handle.clone(),
    ));
    player.start_device_watch();

    #[cfg(target_os = "windows")]
    crate::player::asio::driver::log_asio_drivers();

    let _ = APP_STATE.set(Mutex::new(AppState::new(player)));

    let root_cache = state::cache_data_dir().join("cef");
    let profile_cache = root_cache.join("Default");
    // CEF takes the profile folder as given and answers a folder it cannot use with an exit
    // code that says nothing about the path; the cause is named here while it is known.
    if let Err(e) = std::fs::create_dir_all(&profile_cache) {
        refuse_to_start(&format!(
            "TidaLunar cannot create its browser profile folder {} ({e}). Make the folder \
            writable, then start again.",
            profile_cache.display()
        ));
    }

    // Token reconciliation, whole and synchronous: the SDK's blobs are read, judged against the
    // secure store and purged while our process is still Local Storage's only possible opener.
    restore_at_boot(&data_dir, &profile_cache);
    // Same window and same reason: the worker's files and Local Storage are still ours alone.
    crate::ui::worker_cache::drop_if_stale(&profile_cache);

    // Seed the gate mirror before any start path (IPC / SDK) can fire.
    crate::connect::ipc::set_receiver_enabled(boot.receiver_always_on);
    // Spawn the always-on Connect receiver; it doesn't read the boot tokens (a casting device
    // brings its own).
    if boot.receiver_always_on
        && let Some(rt) = crate::state::RT_HANDLE.get()
    {
        rt.spawn(crate::connect::ipc::start_receiver_task(
            crate::connect::types::ReceiverConfig::default(),
        ));
    }

    let root_cache_cef = CefString::from(root_cache.to_string_lossy().as_ref());
    let profile_cache_cef = CefString::from(profile_cache.to_string_lossy().as_ref());

    let user_agent = CefString::from(crate::state::USER_AGENT.as_str());

    // CEF resources (.pak, locales, icudtl.dat) live in bin/cef/
    #[cfg(not(target_os = "macos"))]
    let (resources_dir_path, locales_dir_path) = {
        let cef_res_dir = exe_dir
            .as_ref()
            .map(|d| d.join("bin").join("cef"))
            .unwrap_or_default();
        // CEF 147 (cef crate 148) wants the locales dir set explicitly.
        let locales = cef_res_dir.join("locales");
        (
            CefString::from(cef_res_dir.to_string_lossy().as_ref()),
            CefString::from(locales.to_string_lossy().as_ref()),
        )
    };

    let settings = Settings {
        no_sandbox: 0,
        root_cache_path: root_cache_cef,
        cache_path: profile_cache_cef,
        user_agent,
        background_color: 0xFF111111,
        chrome_app_icon_id: 101,
        // Left unset on macOS, where CEF reads .pak and locales from the bundle on
        // its own: a non-empty value overrides that lookup and must be absolute,
        // and the locales field is ignored there outright.
        #[cfg(not(target_os = "macos"))]
        resources_dir_path,
        #[cfg(not(target_os = "macos"))]
        locales_dir_path,
        ..Default::default()
    };

    // Claim the application singleton before initialize(): CEF builds its UI pump there and asks
    // once whether it answers Chromium's protocol, and a stock NSApplication in the slot aborts
    // when the window closes. A launch that read events at the lock claimed it earlier.
    #[cfg(target_os = "macos")]
    platform::cef_app::install();

    // initialize() returns 0 both for a process-singleton relaunch (exit cleanly)
    // and for a genuine init failure; the exit code tells them apart.
    if initialize(
        Some(args.as_main_args()),
        Some(&settings),
        Some(&mut app),
        std::ptr::null_mut(),
    ) != 1
    {
        let code = get_exit_code();
        match platform::refusal::classify_init_failure(code, &root_cache) {
            platform::refusal::InitFailure::HandedOver => {
                crate::vprintln!("[CEF]    Another instance owns the session; exiting");
                platform::app_lock::close_channel();
                ui::deep_link::report_relayed();
                return;
            }
            platform::refusal::InitFailure::Finished => {
                crate::vprintln!("[CEF]    Chromium ended the launch early (exit code {code})");
                platform::app_lock::close_channel();
                ui::deep_link::report_unshown();
                return;
            }
            platform::refusal::InitFailure::Refused(why) => refuse_to_start(&why),
        }
    }

    // A task posted now runs once the loop below starts. `initialize` reset the quit signals
    // and gave them to Chromium, whose SIGTERM ends the process without this function returning.
    platform::quit::enter(platform::quit::Phase::Running);
    #[cfg(unix)]
    platform::quit::signal::install();
    // The console twin: Chromium's handler, registered inside `initialize`, ends the process too.
    #[cfg(target_os = "windows")]
    platform::quit::console::install();

    // Record this build's version as the anti-rollback high-water mark now that
    // the app has booted successfully (AVB-style: bump the floor on good boot).
    crate::updater::record_launch_version();

    debug::perf_monitor::start();

    run_message_loop();

    wind_down();
}

/// The runtime, whose drop would wait on every blocking task still running (an update being
/// verified, a plugin transpile). Dropped before the stores close, it leaves those tasks behind
/// once the exit's deadline nears; the stores still close in time.
struct BoundedRuntime(Option<tokio::runtime::Runtime>);

impl BoundedRuntime {
    fn handle(&self) -> tokio::runtime::Handle {
        self.0
            .as_ref()
            .expect("present until dropped")
            .handle()
            .clone()
    }
}

impl Drop for BoundedRuntime {
    fn drop(&mut self) {
        if let Some(rt) = self.0.take() {
            rt.shutdown_timeout(platform::quit::runtime_bound());
        }
    }
}

/// Closes the stores on every return from `main` once the database is open.
struct CloseStoresOnReturn;

impl Drop for CloseStoresOnReturn {
    fn drop(&mut self) {
        state::close_stores();
    }
}

/// What follows the message loop: queued writes reach the disk, playback and Connect stop, and
/// CEF shuts down.
fn wind_down() {
    // Already done where the loop was told to quit; this covers a loop that ended
    // some other way, and costs nothing twice.
    platform::quit::begin_winding();
    platform::app_lock::close_channel();

    // Settings writes are queued, not awaited; the renderer's acknowledgement outruns the
    // disk. Drain before the teardown below rather than after it: a toggle flipped in the last
    // moments must survive, and the exit budget spent on Connect is time the queue could be
    // killed in.
    crate::state::db().flush();
    // Credentials answer to a second queue and a second thread; draining one leaves the
    // other. A logout in the last moments has to reach the disk, or the next launch
    // restores the session it ended.
    crate::platform::secure_store::flush();

    // Stop audio, then tear Connect down on the short exit budget (the window is
    // already gone; a session-grade drain here would just look like a hang).
    let cm = app_state::with_state(|state| {
        let _ = state.player.stop(crate::player::StopScope::Playing);
        state.connect.take()
    })
    .flatten();
    if let Some(mut cm) = cm
        && let Some(rt) = crate::state::RT_HANDLE.get()
    {
        rt.block_on(cm.shutdown(crate::connect::EXIT_SHUTDOWN_BUDGET));
    }
    crate::connect::bridge::set_active(None);

    shutdown();

    // After everything that could still have shown it: what is left is lost.
    ui::deep_link::report_unshown();
}
