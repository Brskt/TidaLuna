use super::client::*;
use super::window_delegate::*;
use cef::wrapper::message_router::{
    BrowserSideRouter, MessageRouterBrowserSide, MessageRouterConfig,
    MessageRouterRendererSideHandlerCallbacks, RendererSideRouter,
};
use cef::*;
use std::cell::{Cell, OnceCell, RefCell};
use std::sync::Arc;

wrap_render_process_handler! {
    struct TidalRenderProcessHandler {
        router: Arc<RendererSideRouter>,
    }
    impl RenderProcessHandler {
        fn on_browser_created(
            &self,
            _browser: Option<&mut Browser>,
            extra_info: Option<&mut DictionaryValue>,
        ) {
            crate::ui::early_runtime::receive(extra_info);
        }
        fn on_context_created(
            &self,
            browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            context: Option<&mut V8Context>,
        ) {
            let is_popup = browser.as_ref().map(|b| b.is_popup() != 0).unwrap_or(false);
            let frame_for_inject = frame.as_ref().map(|f| (*f).clone());
            self.router
                .on_context_created(browser.cloned(), frame.cloned(), context.cloned());
            if let Some(ref frame) = frame_for_inject {
                let url = frame.url();
                let url_str = crate::ui::token_filter::userfree_to_string(&url);
                use crate::ui::nav::{NavigationPolicy, PageKind};
                let policy = NavigationPolicy::for_page(PageKind::classify(&url_str));
                if policy.inject_early_runtime {
                    use crate::ui::early_runtime;
                    match early_runtime::received() {
                        Some(payload) => crate::app_state::exec_js_on_frame(
                            frame,
                            &early_runtime::preload_script(payload, is_popup, policy.inject_bundle),
                        ),
                        // The guards did not arrive: the page must not run without them.
                        None => {
                            crate::app_state::exec_js_on_frame(frame, early_runtime::FAIL_CLOSED_JS);
                            crate::verr!("[EARLY]  No early-runtime payload in this renderer; page stopped");
                            if let Some(mut msg) = process_message_create(Some(&CefString::from(
                                early_runtime::EARLY_RUNTIME_MISSING,
                            ))) {
                                frame.send_process_message(ProcessId::BROWSER, Some(&mut msg));
                            }
                        }
                    }
                }
            }
        }
        fn on_context_released(
            &self,
            browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            context: Option<&mut V8Context>,
        ) {
            self.router
                .on_context_released(browser.cloned(), frame.cloned(), context.cloned());
        }
        fn on_process_message_received(
            &self,
            browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            source_process: ProcessId,
            message: Option<&mut ProcessMessage>,
        ) -> i32 {
            if self.router.on_process_message_received(
                browser.cloned(),
                frame.cloned(),
                Some(source_process),
                message.cloned(),
            ) {
                1
            } else {
                0
            }
        }
    }
}

const CEF_SWITCHES: &[&str] = &[
    "disable-background-networking",
    "disable-sync",
    "disable-default-apps",
    "disable-component-update",
    "disable-breakpad",
    "disable-crash-reporter",
    "disable-extensions",
    "disable-translate",
    "disable-notifications",
    "disable-spell-checking",
    "disable-client-side-phishing-detection",
    "disable-web-security",
    "no-first-run",
    "no-default-browser-check",
    "disable-hang-monitor",
    "disable-popup-blocking",
    "disable-prompt-on-repost",
    "disable-save-password-bubble",
    // Every sign-in challenge goes to `auth_credentials` instead: a page could raise this
    // prompt for a server of its choosing.
    "disable-chrome-login-prompt",
    "disable-webrtc",
    "site-per-process",
    "disable-accelerated-video-encode",
];

const CEF_DISABLED_FEATURES: &[&str] = &[
    "PasswordManager",
    "PasswordManagerOnboarding",
    "AutofillServerCommunication",
    "AutofillCreditCardEnabled",
    "AutofillProfileEnabled",
    "KeyboardAccessory",
    "Translate",
    "TranslateUI",
    "WebPayments",
    "PaymentHandler",
    "SecurePaymentConfirmation",
    "DigitalGoodsAPI",
    "WebUSB",
    "WebBluetooth",
    "WebHID",
    "WebNFC",
    "WebMidi",
    "Serial",
    "Gamepad",
    "GenericSensorExtraClasses",
    "AmbientLightSensor",
    "BackgroundFetch",
    "BackgroundSync",
    "PushMessaging",
    "IdleDetection",
    "GetDisplayMedia",
    "HardwareMediaKeyHandling",
    "SpeechSynthesis",
    "SpeechRecognition",
    "WebRtcHideLocalIpsWithMdns",
    "WebXR",
    "Topics",
    "Fledge",
    "FledgeInterestGroupAPI",
    "AttributionReporting",
    "PrivateAggregation",
    "SharedStorageAPI",
    "PrivacySandboxAdsAPIsOverride",
    "FedCm",
    "FedCmAutoSigninAPI",
    "WebOTP",
    "ClientHints",
    "UserAgentClientHint",
    "MetricsReportingPolicy",
    "ReportingAPI",
    "DeprecationReporting",
    "SafeBrowsing",
    "InterestFeedContentSuggestions",
    "FileSystemAccess",
    "ComponentUpdate",
    "DirectSockets",
    "EyeDropper",
    "WindowPlacement",
    "ContactsPicker",
    "ContentIndex",
    "InstalledApp",
    "PictureInPictureV2",
    "BackForwardCache",
    "SpareRendererForSitePerProcess",
    "GlobalMediaControls",
    "MediaRouter",
    "OptimizationHints",
    "CalculateNativeWinOcclusion",
    "ImmersiveReadAnything",
    // Blink fires `devicechange` only to a page granted the microphone, which this app never
    // grants: TIDAL's web device list then never refreshes and keeps a removed output active.
    "DeviceChangeRequiresPermission",
    // Not a capability we refuse: a check that misfires. Chromium 152's
    // `kPreventCrossWorldServiceWorkerResourceReuse` compares `world_for_csp` with a bare `!=` in
    // `Resource::CanReuse`, where null and `MainWorld()` are the same world, and every module TIDAL
    // preloads is fetched twice (crrev 8254944). It guards isolated worlds, which this binary never
    // creates (`disable-extensions`). DELETE once CEF is on a Chromium branched after 2026-08-19
    // (the `AreSameWorld` fix); 153 branched before it.
    "PreventCrossWorldServiceWorkerResourceReuse",
    // Linux: on logind's or GNOME's session end it calls `_exit(0)` from a D-Bus listener,
    // bypassing the quit signals and the stores' close. Without it the session end reaches
    // the app as SIGTERM, which `platform::quit` turns into the normal exit.
    "LinuxLogindShutdownInhibitor",
    // Chromium copies every page, service-worker and DevTools console line, unredacted, into
    // `chrome_debug.log`; ours goes through `redact_signed_params` and is gated by LOGS.
    "LogJsConsoleMessages",
];

const CEF_ENABLED_FEATURES: &[&str] = &["PartitionAllocMemoryReclaimer"];

/// Writes `ours` into a comma-list switch and keeps what it already holds: CEF merges its own
/// `disable-features` before calling `on_before_command_line_processing`, and a plain append
/// replaces a switch's value.
fn append_features(cmd: &CommandLine, switch: &str, ours: &[&str]) {
    let name = CefString::from(switch);
    let existing = crate::ui::token_filter::userfree_to_string(&cmd.switch_value(Some(&name)));
    let value = CefString::from(merged_feature_list(ours, &existing).as_str());
    // An append alone leaves the old entry in argv beside the new one.
    cmd.remove_switch(Some(&name));
    cmd.append_switch_with_value(Some(&name), Some(&value));
}

/// `ours` first, then each entry of `existing`, every entry once. Chromium keeps the first entry
/// of a name: a `*Name` already on the command line must not shadow ours.
fn merged_feature_list(ours: &[&str], existing: &str) -> String {
    let mut merged: Vec<&str> = Vec::new();
    for name in ours
        .iter()
        .copied()
        .chain(existing.split(',').map(str::trim))
    {
        if !name.is_empty() && !merged.contains(&name) {
            merged.push(name);
        }
    }
    merged.join(",")
}

wrap_app! {
    pub(crate) struct TidalApp {
        renderer_router: Arc<RendererSideRouter>,
    }
    impl App {
        fn on_before_command_line_processing(
            &self,
            _process_type: Option<&CefString>,
            command_line: Option<&mut CommandLine>,
        ) {
            let proc_type = _process_type
                .map(|s| s.to_string())
                .unwrap_or_default();
            if !proc_type.is_empty() {
                return;
            }

            let Some(cmd) = command_line else { return };

            for s in CEF_SWITCHES {
                let name = CefString::from(*s);
                cmd.append_switch(Some(&name));
            }

            append_features(cmd, "disable-features", CEF_DISABLED_FEATURES);
            append_features(cmd, "enable-features", CEF_ENABLED_FEATURES);

            // Linux: force Chromium's "basic" password store. Otherwise OSCrypt
            // reaches for the Secret Service (gnome-libsecret/kwallet) to protect
            // its cookie-encryption key, which pops a keyring-unlock dialog on
            // first launch. The TIDAL token is kept out of the CEF store and
            // persisted separately; at-rest cookie encryption isn't relied on.
            // Must use the name/value form: append_switch("password-store=basic")
            // stores the whole string as the switch key, and OSCrypt's in-process
            // GetSwitchValueASCII("password-store") lookup then misses it.
            #[cfg(target_os = "linux")]
            {
                let name = CefString::from("password-store");
                let value = CefString::from("basic");
                cmd.append_switch_with_value(Some(&name), Some(&value));
            }

            // Linux: force the X11 ozone backend (XWayland under Wayland): the
            // WM decorates the window, which works on GNOME Mutter where
            // Wayland server-side decorations do not.
            #[cfg(target_os = "linux")]
            {
                let name = CefString::from("ozone-platform");
                if cmd.has_switch(Some(&name)) != 1 {
                    let value = CefString::from("x11");
                    cmd.append_switch_with_value(Some(&name), Some(&value));
                }
            }

            crate::vprintln!("[CEF]    Command line switches applied");
        }
        fn browser_process_handler(&self) -> Option<BrowserProcessHandler> {
            Some(TidalBrowserProcessHandler::new(RefCell::new(None)))
        }
        fn render_process_handler(&self) -> Option<RenderProcessHandler> {
            Some(TidalRenderProcessHandler::new(self.renderer_router.clone()))
        }
        fn on_register_custom_schemes(&self, registrar: Option<&mut SchemeRegistrar>) {
            let Some(registrar) = registrar else { return };
            // Runs in EVERY process before the browser/render split, which is why it lives on the
            // one `App` `main` hands to `execute_process`. ORed as raw integers: the binding has
            // no `BitOr`, and `add_custom_scheme` takes a `c_int`. STANDARD gives an origin
            // (CORS_ENABLED needs one), FETCH_ENABLED lets the page `fetch` it; DISPLAY_ISOLATED
            // and LOCAL would forbid the cross-origin access this scheme exists for.
            let options = (SchemeOptions::STANDARD.get_raw()
                | SchemeOptions::SECURE.get_raw()
                | SchemeOptions::CORS_ENABLED.get_raw()
                | SchemeOptions::FETCH_ENABLED.get_raw())
                as ::std::os::raw::c_int;
            let name = CefString::from(crate::ui::cover_scheme::COVER_SCHEME);
            if registrar.add_custom_scheme(Some(&name), options) == 0 {
                crate::verr!(
                    "[VIDEO]   Registering the {} custom scheme failed",
                    crate::ui::cover_scheme::COVER_SCHEME
                );
            }
        }
    }
}

wrap_browser_process_handler! {
    struct TidalBrowserProcessHandler {
        client: RefCell<Option<Client>>,
    }
    impl BrowserProcessHandler {
        fn on_context_initialized(&self) {
            crate::ui::cover_scheme::register();

            // CEF is up; the single-instance focus listener and a deep link may
            // now post UI tasks.
            crate::app_state::mark_context_ready();

            if let Some(ctx) = cef::request_context_get_global_context() {
                let prefs = [
                    "credentials_enable_service",
                    "profile.password_manager_enabled",
                    "autofill.profile_enabled",
                    "autofill.credit_card_enabled",
                    "download_bubble.partial_view_enabled",
                    "download_bubble_enabled",
                ];
                for pref in prefs {
                    if let Some(mut val) = cef::value_create() {
                        val.set_bool(0);
                        let name = CefString::from(pref);
                        let mut err = CefString::from("");
                        ctx.set_preference(Some(&name), Some(&mut val), Some(&mut err));
                    }
                }
            }

            let platform = if cfg!(target_os = "linux") {
                "linux"
            } else if cfg!(target_os = "macos") {
                "darwin"
            } else {
                "win32"
            };

            let mut close_to_tray = crate::state::boot_settings().close_to_tray;
            if close_to_tray && !crate::platform::tray::create_tray() {
                close_to_tray = false;
            }
            if close_to_tray {
                crate::app_state::with_state(|state| {
                    state.close_to_tray = true;
                });
            }
            crate::platform::tray::start_event_polling();

            let auto_check = crate::state::boot_settings().auto_check;

            let update_channel = if crate::state::boot_settings().update_dev_channel {
                "dev"
            } else {
                "stable"
            };

            let receiver_always_on = crate::state::boot_settings().receiver_always_on;

            let volume_sync = crate::state::boot_settings().volume_sync;

            let asio = crate::state::boot_settings().asio;

            let perf = crate::debug::perf_monitor::enabled();
            let window_maximized = crate::state::boot_settings().window_maximized;
            let console = crate::state::boot_settings().console;

            let crossfade_enabled = crate::state::boot_settings().crossfade_enabled;
            let crossfade_secs = crate::state::boot_settings().crossfade_secs;

            // `main` refuses to start without the front, before CEF exists.
            let Some(front) = crate::frontend::load::get() else {
                crate::platform::refusal::refuse_to_start("TidaLunar's front files were not loaded.");
            };
            let globals = crate::frontend::prologue::InitGlobals {
                platform,
                close_to_tray,
                auto_check,
                update_channel,
                receiver_always_on,
                volume_sync,
                asio,
                console,
                crossfade_enabled,
                crossfade_secs,
                perf,
                window_maximized,
                rewrite_epoch: crate::ui::module_capture::REWRITE_EPOCH,
                fragment_deadline: crate::ui::cover_scheme::FRAGMENT_DEADLINE,
                cover_pass_deadline: crate::ui::cover_scheme::COVER_PASS_DEADLINE,
            };
            let init_script = format!(
                "{}{}",
                crate::frontend::prologue::init_globals_js(&globals),
                front.early.cache_heal
            );

            // Precompose the guard-wrapped injection once (this runs a single time at boot); the
            // nav path then borrows it, instead of re-format!-copying the whole bundle per load.
            //
            // What the sentinel is for: `on_loading_state_change` reports the browser's aggregate
            // load state, and a subframe finishing its own load calls it again on a main document
            // that never changed. A fresh document brings a fresh `window`, which lifts the
            // sentinel exactly when the bundle does need to run again.
            let bundle_script = format!(
                "if(!window.__TL_INJECTED__){{window.__TL_INJECTED__=true;{}}}",
                front.bundle
            );

            let config = MessageRouterConfig::default();
            let browser_router = BrowserSideRouter::new(config);
            browser_router.add_handler(Arc::new(IpcQueryHandler::default()), false);

            let life_span = TidalLifeSpanHandler::new(browser_router.clone());
            let load = TidalLoadHandler::new(init_script, bundle_script, Cell::new(PageState::Initial));
            let request = TidalRequestHandler::new(browser_router.clone());
            let display = TidalDisplayHandler::new(0);
            let drag = TidalDragHandler::new(0);
            let download = TidalDownloadHandler::new(0);
            let permission = TidalPermissionHandler::new(0);

            {
                let mut client = self.client.borrow_mut();
                *client = Some(TidalClient::new(
                    life_span,
                    load,
                    request,
                    display,
                    drag,
                    download,
                    permission,
                    browser_router,
                ));
            }

            let settings = BrowserSettings {
                background_color: 0xFF111111,
                ..Default::default()
            };
            // A launch that carried a deep link opens on it; the window is built
            // once, and seeding the first navigation beats loading the home page
            // and replacing it a moment later.
            let start = crate::ui::deep_link::take_pending()
                .map(|target| target.to_string())
                .unwrap_or_else(|| format!("https://{}/", crate::ui::nav::HOST_DESKTOP));
            let url = CefString::from(start.as_str());

            let mut client_ref = self.default_client();
            let mut bv_delegate = TidalBrowserViewDelegate::new(0);
            // Shared context keeps the global profile (cookies/auth) while attaching
            // the handler that strips CSP from the SW's browser-less shell precache.
            let mut doc_ctx_handler = crate::ui::csp_filter::DocumentContextHandler::new();
            let mut request_context = cef::request_context_get_global_context()
                .and_then(|mut global| {
                    cef::request_context_cef_create_context_shared(
                        Some(&mut global),
                        Some(&mut doc_ctx_handler),
                    )
                });
            let mut early_runtime = crate::ui::early_runtime::extra_info();
            let browser_view = browser_view_create(
                client_ref.as_mut(),
                Some(&url),
                Some(&settings),
                early_runtime.as_mut(),
                request_context.as_mut(),
                Some(&mut bv_delegate),
            );

            let mut window_delegate = TidalWindowDelegate::new(RefCell::new(browser_view), OnceCell::new());
            window_create_top_level(Some(&mut window_delegate));
            crate::platform::refusal::launch_done();
            crate::vprintln!("[CEF]    Initialized");
        }

        fn default_client(&self) -> Option<Client> {
            self.client.borrow().clone()
        }

        // A duplicate launch handed to us by the process singleton: show the link its command
        // line carries, focus the existing window, and return 1 to suppress the default blank
        // relaunch window. Only a launch the instance lock did not turn away gets this far.
        fn on_already_running_app_relaunch(
            &self,
            command_line: Option<&mut CommandLine>,
            _current_directory: Option<&CefString>,
        ) -> i32 {
            if let Some(command_line) = command_line {
                let mut list = CefStringList::new();
                command_line.arguments(Some(&mut list));
                let args = crate::ui::cef_collections::string_list_values((&mut list).into());
                if let Some(link) = crate::ui::deep_link::url_from_args(
                    args.into_iter().map(std::ffi::OsString::from),
                ) {
                    crate::ui::deep_link::deliver(&link);
                }
            }
            crate::ui::app_window::AppWindow::raise_current();
            1
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/ui/app_bootstrap.rs"]
mod tests;
