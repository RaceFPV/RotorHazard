//! Socket.IO event handlers and load-data emission.
//!
//! Event semantics match the Python implementation: responses are either
//! broadcast to all clients or sent only to the requesting socket ('nobroadcast')
//! or to everyone except the originator ('noself') -- per handler, exactly as
//! characterized by the protocol tests.

use crate::db;
use crate::payloads;
use crate::race as race_ops;
use crate::state::*;
use serde_json::{json, Map, Value};
use socketioxide::extract::{AckSender, Data, SocketRef, State, TryData};
use socketioxide::SocketIo;

pub fn emit_to_all(io: &SocketIo, event: &'static str, payload: Value) {
    match io.of("/") {
        Some(ns) => {
            tokio::spawn(async move {
                if let Err(e) = ns.emit(event, &payload).await {
                    tracing::warn!("broadcast {} failed: {:?}", event, e);
                }
            });
        }
        None => tracing::warn!("broadcast {}: namespace not found!", event),
    }
}

pub fn broadcast(state: &SharedState, event: &'static str, payload: Value) {
    emit_to_all(state.io.get().expect("io initialized"), event, payload);
}

/// Broadcasts an internal event to the plugin bridge (the socket.io
/// counterpart of Python's internal Events.trigger — internal events
/// like raceStart are not otherwise visible to socket clients).
pub fn emit_plugin_event(state: &SharedState, event: &str, args: &Value) {
    emit_to_all(
        state.io.get().expect("io initialized"),
        "rhapi_event",
        json!({"event": event, "args": args}),
    );
}


/// The `plugin_list` payload the settings page expects.
fn plugin_list_payload(state: &SharedState) -> serde_json::Value {
    let status = state.plugin_load_status.lock().unwrap().clone();
    crate::plugin_support::plugin_list_payload(&state.data_dir, &status)
}

/// Remove an installed plugin directory. Only ever touches `<data>/plugins/<one
/// path component>`, and never a directory without an `__init__.py` (that is not
/// a plugin, so deleting it would destroy something we do not understand).
fn delete_plugin(state: &SharedState, domain: &str) -> Result<(), String> {
    if !valid_plugin_domain(domain) {
        return Err(format!("refusing to delete plugin {:?}", domain));
    }
    let dir = std::path::Path::new(&state.data_dir).join("plugins").join(domain);
    if !dir.is_dir() || !dir.join("__init__.py").is_file() {
        return Err(format!("no plugin named {:?}", domain));
    }
    std::fs::remove_dir_all(&dir).map_err(|e| format!("could not delete {}: {}", domain, e))?;
    tracing::info!("plugin bridge: deleted plugin {}", domain);
    Ok(())
}


/// A plugin domain is a single directory name. Anything else is either a bug in
/// the caller or an attempt to escape the plugins directory.
fn valid_plugin_domain(domain: &str) -> bool {
    !domain.is_empty()
        && domain != "."
        && domain != ".."
        && !domain.contains('/')
        && !domain.contains('\\')
        && !domain.contains('\0')
        && !domain.contains("..")
}

#[cfg(test)]
mod plugin_delete_tests {
    use super::valid_plugin_domain;

    #[test]
    fn plugin_domains_are_a_single_directory_name() {
        assert!(valid_plugin_domain("rh_connector_trackside"));
        assert!(valid_plugin_domain("my.plugin-v2"));

        for bad in ["", ".", "..", "../config.json", "a/b", "a\\b", "..\\..", "x\0y"] {
            assert!(!valid_plugin_domain(bad), "{:?} should be refused", bad);
        }
    }
}

pub fn register_handlers(io: SocketIo, state: SharedState) {
    io.ns("/", move |socket: SocketRef| {
        tracing::info!("socket connected: {}", socket.id);
        // record whether the connection carries valid admin basic-auth
        // (mirrors Python's per-request authorization checks)
        let authed = {
            let parts = socket.req_parts();
            parse_basic_auth_ok(parts.headers.clone(), &state)
        };
        socket.extensions.insert(authed);
        // Python: emit_audio_owner — the tab that asks plays this machine's audio
        let _ = socket.emit("audio_owner", &json!({"owner": true}));

        // Server Log live tail (Python: SocketForwardHandler -> 'hardware_log')
        {
            let mut rx = crate::logfile::subscribe();
            let tail_sock = socket.clone();
            tokio::spawn(async move {
                loop {
                    match rx.recv().await {
                        Ok(line) => {
                            if tail_sock.emit("hardware_log", &line).is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(_) => break,
                    }
                }
            });
        }

        // plugin-bridge RPC endpoint (out-of-process RHAPI)
        crate::pluginrpc::register_rpc(&socket, state.clone());

        // Band Scanner page events + the viewer is closed when the page goes
        register_scanner_handlers(&socket, state.clone());

        // band scanner: closing the page ends its viewer
        {
            let disc_state = state.clone();
            socket.on_disconnect(
                move |sock: SocketRef, _reason: socketioxide::socket::DisconnectReason| {
                    let state = disc_state.clone();
                    async move {
                        state.scanner.close_viewer(&sock.id.to_string());
                    }
                },
            );
        }

        // push initial data trigger: the browser requests its page data in
        // response to load_all (emit_frontend_load, delayed 50ms like Python)
        {
            let load_sock = socket.clone();
            let token = state.server_instance_token;
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                let _ = load_sock.emit("load_all", &json!({"server_instance_token": token}));
            });
        }

        let creds_warned = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        socket.on("load_data", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
            let state = s.0.clone();
            // default-credentials notice (check_default_admin_creds_warning):
            // emitted to the client on its first data load
            if !creds_warned.swap(true, std::sync::atomic::Ordering::Relaxed)
                && state.admin_username == "admin"
                && state.admin_password == "rotorhazard"
            {
                let _ = sock.emit("admin_creds_defaulted", &json!({
                    "username": "admin",
                    "password": "rotorhazard",
                }));
            }
            handle_load_data(&sock, &state, data);
        });

        // Server Log page: level selection (Python: on_set_log_level)
        socket.on(
            "set_log_level",
            move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
                let state = s.0.clone();
                if !socket_authed(&sock, &state) {
                    return;
                }
                let level = data
                    .0
                    .get("log_level_str")
                    .and_then(|v| v.as_str())
                    .and_then(crate::logfile::level_value)
                    .unwrap_or(crate::logfile::LEVEL_NOTSET);
                crate::logfile::set_min_socket_level(level);
                let refresh = data
                    .0
                    .get("refresh_page_flag")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                // Python delays 50ms so the initial page load can finish first.
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    if refresh {
                        broadcast(&state, "do_log_page_refresh", Value::Null);
                    } else {
                        emit_log_init(&state);
                    }
                });
            },
        );

        // Server Log download (Python: on_download_logs)
        socket.on(
            "download_logs",
            move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
                let state = s.0.clone();
                if !socket_authed(&sock, &state) {
                    return;
                }
                let request = data.0.clone();
                let emit_name = request
                    .get("emit_fn_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("logpg_save_logs")
                    .to_string();
                let data_dir = state.data_dir.clone();
                let built = tokio::task::spawn_blocking(move || {
                    crate::logfile::build_zip(&data_dir, &request)
                })
                .await;
                match built {
                    Ok(Ok((file_name, file_data))) => {
                        broadcast_payload(
                            &state,
                            &emit_name,
                            json!({"file_name": file_name, "file_data": file_data}),
                        );
                    }
                    _ => tracing::warn!("Error downloading logs-zip file"),
                }
            },
        );

        // Plugin socket listeners (ui.socket_listen): each name a plugin
        // subscribed to gets a forwarder, so a client emit reaches the plugin
        // and the plugin's return value is sent back as the socket ack.
        for name in state.plugin_listeners.lock().unwrap().clone() {
            let handler_state = state.clone();
            let event_name = name.clone();
            socket.on(
                name,
                // Option<Data>: FPVTrackSide emits several of these with no
                // payload at all, and a mandatory Data extractor silently
                // skips the handler (no forward, no ack).
                move |_sock: SocketRef,
                      data: socketioxide::extract::TryData<Value>,
                      ack: socketioxide::extract::AckSender| {
                    let state = handler_state.clone();
                    let event_name = event_name.clone();
                    // TryData never skips the handler: an emit with no payload
                    // arrives as Err, which plugins see as a null argument.
                    let args = data.0.unwrap_or(Value::Null);
                    async move {
                        let result =
                            crate::pluginrpc::invoke_plugin(&state, &event_name, args).await;
                        let _ = ack.send(&result);
                    }
                },
            );
        }

        // Install a community plugin: download, verify, extract, and then ask
        // for a restart - the same sequence and end state as the Python server,
        // which installs into the plugins directory and sets restart_required
        // rather than hot-reloading code into a running timer.
        socket.on(
            "plugin_install",
            move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| {
                let state = s.0.clone();
                async move {
                    if !socket_authed(&sock, &state) {
                        return;
                    }
                    let request = data.0.clone();
                    let directory = crate::pluginrepo::directory(
                        crate::pluginrepo::RHAPI_VERSION, false);
                    let plugins_dir = std::path::PathBuf::from(&state.data_dir).join("plugins");
                    let rhapi = crate::pluginrepo::RHAPI_VERSION;

                    let outcome = tokio::task::spawn_blocking(move || {
                        let domain = request
                            .get("domain")
                            .and_then(|value| value.as_str())
                            .unwrap_or("")
                            .to_string();
                        if domain.is_empty() {
                            return Err("no plugin domain in request".to_string());
                        }
                        let entry = directory
                            .get("remote_data")
                            .and_then(|value| value.as_object())
                            .and_then(|entries| {
                                entries.values().find(|entry| {
                                    entry
                                        .get("manifest")
                                        .and_then(|manifest| manifest.get("domain"))
                                        .and_then(|value| value.as_str())
                                        == Some(domain.as_str())
                                })
                            })
                            .cloned()
                            .ok_or_else(|| "Plugin data was not found".to_string())?;
                        let tag = request
                            .get("tag")
                            .and_then(|value| value.as_str())
                            .filter(|tag| !tag.is_empty());
                        crate::plugininstall::install(
                            &entry,
                            tag,
                            &plugins_dir,
                            rhapi,
                            &crate::pluginrepo::fetch_bytes,
                        )
                    })
                    .await
                    .unwrap_or_else(|err| Err(format!("install task failed: {}", err)));

                    match &outcome {
                        Ok(message) => {
                            tracing::info!("{}", message);
                            state
                                .restart_required
                                .store(true, std::sync::atomic::Ordering::Relaxed);
                            crate::socket::emit_priority_message(
                                &state,
                                "Plugin installation succeeded. Please restart.",
                                false,
                            );
                        }
                        Err(error) => {
                            tracing::warn!("plugin install failed: {}", error);
                            crate::socket::emit_priority_message(
                                &state,
                                &format!("Plugin install failed: {}", error),
                                false,
                            );
                        }
                    }

                    // Refresh both lists, as the Python handler does, so the
                    // page shows the new install state without a reload.
                    let repo = crate::pluginrepo::directory(rhapi, false);
                    let _ = sock.emit("plugin_repo", &repo);
                    let _ = sock.emit("plugin_list", &plugin_list_payload(&state));
                }
            },
        );

        // A quickbutton click (rh-ui.js) carries the button's name as `id`
        // with namespace 'quickbutton'; Python resolves it against the button
        // registry, so here it becomes a plugin invocation by that name.
        socket.on(
            "dispatch_event",
            move |ack: socketioxide::extract::AckSender,
                  data: Data<Value>,
                  s: State<SharedState>| {
                let state = s.0.clone();
                async move {
                    let namespace = data
                        .0
                        .get("namespace")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let id = data.0.get("id").and_then(|v| v.as_str()).unwrap_or("");
                    if namespace != "quickbutton" || id.is_empty() {
                        let _ = ack.send(&Value::Null);
                        return;
                    }
                    let result = crate::pluginrpc::invoke_plugin(&state, id, data.0.clone()).await;
                    let _ = ack.send(&result);
                }
            },
        );

        register_crud_handlers(socket.clone(), state.clone());
        register_race_handlers(socket.clone(), state.clone());
        register_settings_handlers(socket.clone(), state.clone());
        register_led_handlers(socket.clone(), state.clone());
        register_export_import_handlers(socket.clone(), state.clone());
        register_fwupd_handlers(socket.clone(), state.clone());
    });
}

/// Python's `emit_current_log_file_to_socket`: the log file at the client's
/// chosen level, then the level name so the page's selector matches it.
fn emit_log_init(state: &SharedState) {
    let text = crate::logfile::read_filtered();
    let level = crate::logfile::level_name(crate::logfile::min_socket_level());
    // Both events in ONE task: emit_to_all spawns per call, so two calls race
    // and the page's selector could receive log_level_sel_init before the text
    // (Python emits them in order from one thread).
    if let Some(io) = state.io.get() {
        let io = io.clone();
        tokio::spawn(async move {
            // BroadcastOperators::emit consumes the operator, so a fresh
            // namespace handle is taken for each event.
            if let Some(namespace) = io.of("/") {
                if let Err(err) = namespace.emit("hardware_log_init", &text).await {
                    tracing::warn!("broadcast hardware_log_init failed: {:?}", err);
                }
            }
            if let Some(namespace) = io.of("/") {
                if let Err(err) = namespace.emit("log_level_sel_init", &level).await {
                    tracing::warn!("broadcast log_level_sel_init failed: {:?}", err);
                }
            }
        });
    }
}

fn handle_load_data(socket: &SocketRef, state: &SharedState, data: Data<Value>) {
    tracing::info!("load_data handler invoked sid={}", socket.id);
    let load_types = data
        .0
        .get("load_types")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    for load_type in &load_types {
        // Entries are either "type" strings or {type, value} objects (the UI
        // page request is an object). Normalise to a name and keep the value
        // for the branches that use one.
        let load_value = load_type.get("value").cloned().unwrap_or(Value::Null);
        let load_name = match load_type {
            Value::String(name) => name.clone(),
            other => other
                .get("type")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
        };
        match load_name.as_str() {
            "pilot_data" => {
                let payload = db::with_db(state, payloads::build_pilot_data);
                let _ = socket.emit("pilot_data", &payload);
            }
            "heat_data" => {
                let payload = db::with_db(state, |conn| {
                    let race = state.race.lock().unwrap();
                    payloads::build_heat_data(conn, &race)
                });
                let _ = socket.emit("heat_data", &payload);
            }
            "class_data" => {
                let payload = db::with_db(state, payloads::build_class_data);
                let _ = socket.emit("class_data", &payload);
            }
            "format_data" => {
                let payload = db::with_db(state, payloads::build_format_data);
                let _ = socket.emit("format_data", &payload);
            }
            "frequency_data" => {
                let payload = db::with_db(state, payloads::build_frequency_data);
                let _ = socket.emit("frequency_data", &payload);
            }
            "node_data" => {
                let payload = payloads::build_node_data_live(&state);
                let _ = socket.emit("node_data", &payload);
            }
            "race_status" => {
                let payload = db::with_db(state, |conn| {
                    let race = state.race.lock().unwrap();
                    payloads::build_race_status(conn, &race)
                });
                let _ = socket.emit("race_status", &payload);
            }
            "current_heat" => {
                let payload = db::with_db(state, |conn| {
                    let race = state.race.lock().unwrap();
                    payloads::build_current_heat(conn, &race)
                });
                let _ = socket.emit("current_heat", &payload);
            }
            "seat_data" => {
                let payload = payloads::build_seat_data(state);
                let _ = socket.emit("seat_data", &payload);
            }
            "min_lap" => {
                let payload = payloads::build_min_lap(state);
                let _ = socket.emit("min_lap", &payload);
            }
            "enter_and_exit_at_levels" => {
                let payload = db::with_db(state, payloads::build_enter_exit_levels);
                let _ = socket.emit("enter_and_exit_at_levels", &payload);
            }
            "current_laps" => {
                let payload = db::with_db(state, |conn| {
                    let race = state.race.lock().unwrap();
                    payloads::build_current_laps(conn, &race)
                });
                let _ = socket.emit("current_laps", &payload);
            }
            "pilot_list" => {
                let payload = db::with_db(state, payloads::build_pilot_list);
                let _ = socket.emit("pilot_list", &payload);
            }
            "heat_list" => {
                let payload = db::with_db(state, payloads::build_heat_list);
                let _ = socket.emit("heat_list", &payload);
            }
            "class_list" => {
                let payload = db::with_db(state, payloads::build_class_list);
                let _ = socket.emit("class_list", &payload);
            }
            "leaderboard" => {
                let payload = build_current_leaderboard(&state);
                let _ = socket.emit("leaderboard", &payload);
            }
            "race_list" => {
                let payload = build_race_list(&state);
                let _ = socket.emit("race_list", &payload);
            }
            "exporter_list" => {
                let _ = socket.emit("exporter_list", &crate::export_import::exporter_list());
            }
            "importer_list" => {
                let _ = socket.emit("importer_list", &crate::export_import::importer_list());
            }
            "all_languages" => {
                let _ = socket.emit("all_languages", &json!({"languages": crate::phase3::languages()}));
            }
            "language" => {
                let current = crate::phase3::current_language(&state.data_dir);
                let _ = socket.emit("language", &json!({
                    "language": current,
                    "languages": language_list(&crate::phase3::languages()),
                }));
            }
            "ui" => {
                let page = load_value.as_str().unwrap_or("");
                let payload = crate::pluginrpc::build_ui_payload(state, page);
                let _ = socket.emit("ui", &payload);
            }
            "node_tuning" => {
                let payload = build_node_tuning_payload(&state);
                let _ = socket.emit("node_tuning", &payload);
            }
            "led_effects" => {
                // rh-ui/run.html does msg.effects.slice(), so this must be an
                // array even when no plugin has registered effects.
                let _ = socket.emit("led_effects", &json!({"enabled": true, "effects": []}));
            }
            "led_effect_setup" => {
                let _ = socket.emit("led_effect_setup_data", &json!({"enabled": true}));
            }
            "cluster_status" => {
                let payload = state
                    .cluster
                    .get()
                    .map(|c| c.get_cluster_status_info())
                    .unwrap_or(json!({"secondaries": []}));
                let _ = socket.emit("cluster_status", &payload);
            }
            "vrx_list" => {
                let _ = socket.emit("vrx_list", &json!({
                    "enabled": state.vrx_manager.is_enabled(),
                    "controllers": state.vrx_manager.get_controller_status(),
                    "devices": state.vrx_manager.get_all_device_status(),
                }));
            }
            "callouts" => {
                // run.html asks for this on load; without an arm the callout
                // list renders empty even when callouts are saved.
                let callouts = crate::phase3::persisted_callouts(&state.data_dir)
                    .unwrap_or_else(|| json!([]));
                let _ = socket.emit("callouts", &callouts);
            }
            "environmental_data" => {
                let _ = socket.emit("environmental_data", &crate::sensor::environmental_data());
            }
            "heatgenerator_list" => {
                let _ = socket.emit("heatgenerator_list", &crate::heatgen::generator_list());
            }
            "raceclass_rank_method_list" => {
                let _ = socket.emit("raceclass_rank_method_list", &crate::class_rank::rank_method_list());
            }
            "race_points_method_list" => {
                let _ = socket.emit("race_points_method_list", &crate::class_rank::points_method_list());
            }
            "class_ranking" => {
                let class_id = load_type
                    .as_object()
                    .and_then(|o| o.get("class_id").and_then(|v| v.as_i64()));
                let payload = class_id.and_then(|cid| {
                    db::with_db(&state, |conn| crate::class_rank::calc_class_ranking(conn, cid))
                });
                let _ = socket.emit("class_ranking", &json!({
                    "class_id": class_id,
                    "result": payload,
                }));
            }
            "upd_cfg_files_list" => {
                emit_cfg_files_list(&state, None);
            }
            "plugin_repo" => {
                // Community directory. The fetch blocks like the Python server's
                // does, but only on a cache miss: one fetch per hour, and a
                // failed refresh keeps the last good copy.
                let payload = crate::pluginrepo::directory(crate::pluginrepo::RHAPI_VERSION, false);
                let _ = socket.emit("plugin_repo", &payload);
            }
            "plugin_list" => {
                let payload = plugin_list_payload(&state);
                let _ = socket.emit("plugin_list", &payload);
            }
            "action_setup" => {
                let _ = socket.emit("action_setup", &crate::actions::action_setup_payload());
            }
            "event_actions" => {
                let _ = socket.emit(
                    "event_actions",
                    &json!({"actions": state.actions_engine.list_json()}),
                );
            }
            "admin_password" => {
                // Python: emit_admin_password -> {index, password}
                let _ = socket.emit(
                    "admin_password",
                    &json!({"index": 0, "password": state.admin_password}),
                );
            }
            "secondary_password" => {
                // Python: one entry per configured secondary timer
                let _ = socket.emit("secondary_password", &json!({"index": 0, "password": ""}));
            }
            "heat_attribute_types" => {
                // No heat attributes are registered in this build, so the
                // registry is empty — the same list a stock Python install has.
                let _ = socket.emit("heat_attribute_types", &json!({"attributes": []}));
            }
            "pi_time" => {
                // same shape as the event above: seconds on the server clock
                let _ = socket.emit("pi_time", &json!({"pi_time_s": crate::state::monotonic()}));
            }
            "result_data" => {
                // Python: emit_result_data(nobroadcast=True) — the requesting
                // page only, so a second browser tab does not redraw.
                let payload = db::with_db(state, crate::pagecache::build);
                let _ = socket.emit("result_data", &payload);
            }
            "hardware_log_init" => {
                // Log contents and forwarding are admin-only in Python
                // (AdminAuth.socketio_auth_ok).
                if socket_authed(socket, state) {
                    emit_log_init(state);
                } else {
                    tracing::warn!(
                        "Ignoring 'hardware_log_init' request from unauthenticated client"
                    );
                }
            }
            _ => {
                if let Some(obj) = load_type.as_object() {
                    match obj.get("type").and_then(|t| t.as_str()) {
                        Some("config") => {
                            let payload = build_config_sections(state, obj.get("value"));
                            let _ = socket.emit("config_update", &payload);
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}

/// Config values a page may fetch via a 'load_data' request
/// (RHUI.CONFIG_LOAD_ITEMS). None allows the whole section.
const CONFIG_LOAD_ITEMS: &[(&str, Option<&[&str]>)] = &[
    ("GENERAL", Some(&["SECONDARIES", "SERIAL_PORTS"])),
    ("SENSORS", None), // whole section, which holds no secrets
];

/// Sections never fetchable, whatever a plugin registers
/// (RHUI.RESERVED_CONFIG_SECTIONS).
pub const RESERVED_CONFIG_SECTIONS: &[&str] = &["SECRETS"];

fn config_section_allowed(state: &SharedState, section: &str) -> Option<Option<Vec<String>>> {
    if RESERVED_CONFIG_SECTIONS.contains(&section) {
        return None;
    }
    // plugin-registered sections take precedence
    if let Some(items) = state.config_load_items.lock().unwrap().get(section) {
        return Some(items.clone());
    }
    CONFIG_LOAD_ITEMS
        .iter()
        .find(|(s, _)| *s == section)
        .map(|(_, items)| items.map(|i| i.iter().map(|s| s.to_string()).collect()))
}

fn build_config_sections(state: &SharedState, request: Option<&Value>) -> Value {
    let mut config = serde_json::Map::new();
    if let Some(sections) = request.and_then(|v| v.as_object()) {
        for (section, keys) in sections {
            // never serve a section such as SECRETS, or one no page may fetch
            let Some(allowed) = config_section_allowed(state, section) else {
                tracing::warn!("Ignoring 'load_data' request for config section: {}", section);
                continue;
            };
            let mut sec = serde_json::Map::new();
            match (allowed, keys.as_array()) {
                // whole section is allowed
                (None, _) => {
                    let whole = read_config_section(state, section);
                    if let Value::Object(map) = whole {
                        config.insert(section.clone(), Value::Object(map));
                        continue;
                    }
                }
                (Some(items), Some(arr)) => {
                    for key in arr {
                        if let Some(key) = key.as_str() {
                            if !items.iter().any(|i| i == key) {
                                tracing::warn!(
                                    "Ignoring 'load_data' request for config item: {}/{}",
                                    section, key
                                );
                                continue;
                            }
                            let val = read_config_item(state, section, key);
                            sec.insert(key.to_string(), val);
                        }
                    }
                }
                _ => {}
            }
            if !sec.is_empty() {
                config.insert(section.clone(), Value::Object(sec));
            }
        }
    }
    json!({ "config": config })
}

/// Reads a whole config section (serverconfig.get_section).
fn read_config_section(state: &SharedState, section: &str) -> Value {
    let mut map = serde_json::Map::new();
    let prefix = format!("{}_", section);
    db::with_db(state, |conn| {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT option_name, option_value FROM global_settings WHERE option_name LIKE ?1",
        ) {
            let pattern = format!("{}%", prefix);
            if let Ok(mut rows) = stmt.query([pattern]) {
                while let Some(r) = rows.next().unwrap() {
                    let name: String = r.get(0).unwrap_or_default();
                    let val: String = r.get(1).unwrap_or_default();
                    if let Some(key) = name.strip_prefix(&prefix) {
                        // runtime-set items take precedence
                        if let Some(v) = state
                            .config_items
                            .lock()
                            .unwrap()
                            .get(&name)
                        {
                            map.insert(key.to_string(), v.clone());
                        } else {
                            map.insert(key.to_string(), json!(val));
                        }
                    }
                }
            }
        }
    });
    // include runtime-only items for this section
    for (k, v) in state.config_items.lock().unwrap().iter() {
        if let Some(key) = k.strip_prefix(&prefix) {
            map.entry(key.to_string()).or_insert_with(|| v.clone());
        }
    }
    Value::Object(map)
}

fn read_config_item(state: &SharedState, section: &str, key: &str) -> Value {
    let runtime_key = format!("{}_{}", section, key);
    if let Some(v) = state.config_items.lock().unwrap().get(&runtime_key) {
        return v.clone();
    }
    match (section, key) {
        ("GENERAL", "RACE_START_DELAY_EXTRA_SECS") => {
            json!(0.9)
        }
        ("GENERAL", "HTTP_PORT") => {
            json!(5000)
        }
        _ => {
            let name = format!("{}_{}", section, key);
            let v = db::with_db(state, |conn| db::get_option(conn, &name));
            match v {
                Some(s) => json!(s),
                None => Value::Null,
            }
        }
    }
}

fn register_crud_handlers(socket: SocketRef, _state: SharedState) {
    // ---- pilots ----
    socket.on(
        "plugin_delete",
        move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
            let state = s.0.clone();
            let domain = data
                .0
                .get("domain")
                .and_then(|v| v.as_str())
                .or_else(|| data.0.get("plugin").and_then(|v| v.as_str()))
                .unwrap_or("")
                .to_string();
            match delete_plugin(&state, &domain) {
                Ok(()) => {
                    let payload = plugin_list_payload(&state);
                    let _ = sock.emit("plugin_list", &payload);
                }
                Err(err) => {
                    let _ = sock.emit(
                        "priority_message",
                        &json!({"action": "message", "message": err}),
                    );
                }
            }
        },
    );

    socket.on("add_pilot", move |sock: SocketRef, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        let new_id = db::with_db(&state, |conn| {
            let id = db::next_pilot_id(conn);
            // color: random hue at s=100, l=50 (matches RHUtils.hslToHex)
            let color = crate::util::random_hue_hex();
            conn.execute(
                "INSERT INTO pilot (id, callsign, team, phonetic, name, color, used_frequencies, active)
                 VALUES (?1, ?2, 'A', '', ?3, ?4, NULL, 1)",
                rusqlite::params![id, format!("~Callsign {}", id), format!("~Pilot {} Name", id), color],
            )
            .unwrap();
            id
        });
        tracing::info!("Pilot added: Pilot {}", new_id);
        let payload = db::with_db(&state, payloads::build_pilot_data);
        broadcast(&state, "pilot_data", payload);
        let heat_payload = db::with_db(&state, |conn| {
            let race = state.race.lock().unwrap();
            payloads::build_heat_data(conn, &race)
        });
        broadcast(&state, "heat_data", heat_payload);
    });

    let sid = socket.id;
    socket.on("alter_pilot", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        let data = data.0;
        let Some(pilot_id) = data.get("pilot_id").and_then(|v| v.as_i64()) else { return };
        db::with_db(&state, |conn| {
            if let Some(v) = data.get("callsign").and_then(|v| v.as_str()) {
                let _ = conn.execute("UPDATE pilot SET callsign = ?1 WHERE id = ?2", rusqlite::params![v, pilot_id]);
            }
            if let Some(v) = data.get("team_name").and_then(|v| v.as_str()) {
                let _ = conn.execute("UPDATE pilot SET team = ?1 WHERE id = ?2", rusqlite::params![v, pilot_id]);
            }
            if let Some(v) = data.get("phonetic").and_then(|v| v.as_str()) {
                let _ = conn.execute("UPDATE pilot SET phonetic = ?1 WHERE id = ?2", rusqlite::params![v, pilot_id]);
            }
            if let Some(v) = data.get("name").and_then(|v| v.as_str()) {
                let _ = conn.execute("UPDATE pilot SET name = ?1 WHERE id = ?2", rusqlite::params![v, pilot_id]);
            }
            if let Some(v) = data.get("color").and_then(|v| v.as_str()) {
                let _ = conn.execute("UPDATE pilot SET color = ?1 WHERE id = ?2", rusqlite::params![v, pilot_id]);
            }
        });
        // pilot_data is emitted with noself=True: everyone except the originator
        let payload = db::with_db(&state, payloads::build_pilot_data);
        if let Some(ns) = state.io.get().and_then(|io| io.of("/")) {
            let ns = ns.except(sid);
            tokio::spawn(async move {
                let _ = ns.emit("pilot_data", &payload).await;
            });
        }
        let heat_payload = db::with_db(&state, |conn| {
            let race = state.race.lock().unwrap();
            payloads::build_heat_data(conn, &race)
        });
        broadcast(&state, "heat_data", heat_payload);
    });

    socket.on("delete_pilot", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        let data = data.0;
        let Some(pilot_id) = data.get("pilot").and_then(|v| v.as_i64()) else { return };
        let deleted = db::with_db(&state, |conn| {
            conn.execute("DELETE FROM pilot WHERE id = ?1", [pilot_id]).unwrap_or(0) > 0
        });
        if deleted {
            let payload = db::with_db(&state, payloads::build_pilot_data);
            broadcast(&state, "pilot_data", payload);
            let heat_payload = db::with_db(&state, |conn| {
                let race = state.race.lock().unwrap();
                payloads::build_heat_data(conn, &race)
            });
            broadcast(&state, "heat_data", heat_payload);
        }
    });

    // ---- classes ----
    socket.on("add_race_class", move |sock: SocketRef, s: State<SharedState>| async move {
        let state = s.0.clone();
        if !socket_authed(&sock, &state) { return; }
        db::with_db(&state, |conn| {
            let id: i64 = conn
                .query_row("SELECT COALESCE(MAX(id), 0) + 1 FROM race_class", [], |r| r.get(0))
                .unwrap_or(1);
            // add_raceClass defaults (RHData.add_raceClass): empty name and
            // description, no format, no win condition.
            let name = "";
            let description = "";
            conn.execute(
                "INSERT INTO race_class (id, name, description, format_id, win_condition, \"cacheStatus\",
                                         \"rankStatus\", rounds, \"heatAdvanceType\", \"roundType\", \"order\", active)
                 VALUES (?1, ?2, ?3, NULL, '0', '{}', '{}', 0, 0, 0, NULL, 1)",
                rusqlite::params![id, name, description],
            )
            .unwrap();
        });
        let payload = db::with_db(&state, payloads::build_class_data);
        broadcast(&state, "class_data", payload);
        // Python also refreshes the heat displays so the new class appears
        // in every heat's class selector.
        let heat_payload = db::with_db(&state, |conn| {
            let race = state.race.lock().unwrap();
            payloads::build_heat_data(conn, &race)
        });
        broadcast(&state, "heat_data", heat_payload);
    });

    let sid = socket.id;
    socket.on("alter_race_class", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        let data = data.0;
        let Some(class_id) = data.get("class_id").and_then(|v| v.as_i64()) else { return };
        db::with_db(&state, |conn| {
            if let Some(v) = data.get("class_name").and_then(|v| v.as_str()) {
                let _ = conn.execute("UPDATE race_class SET name = ?1 WHERE id = ?2", rusqlite::params![v, class_id]);
            }
            if let Some(v) = data.get("class_description").and_then(|v| v.as_str()) {
                let _ = conn.execute("UPDATE race_class SET description = ?1 WHERE id = ?2", rusqlite::params![v, class_id]);
            }
            if let Some(v) = data.get("class_format").and_then(|v| v.as_i64()) {
                let f = if v == 0 { None } else { Some(v) };
                let _ = conn.execute("UPDATE race_class SET format_id = ?1 WHERE id = ?2", rusqlite::params![f, class_id]);
            }
        });
        // class_data emitted with noself=True
        let payload = db::with_db(&state, payloads::build_class_data);
        if let Some(ns) = state.io.get().and_then(|io| io.of("/")) {
            let ns = ns.except(sid);
            tokio::spawn(async move {
                let _ = ns.emit("class_data", &payload).await;
            });
        }
    });

    socket.on("delete_class", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        let data = data.0;
        let Some(class_id) = data.get("class").and_then(|v| v.as_i64()) else { return };
        let deleted = db::with_db(&state, |conn| {
            conn.execute("DELETE FROM race_class WHERE id = ?1", [class_id]).unwrap_or(0) > 0
        });
        if deleted {
            let payload = db::with_db(&state, payloads::build_class_data);
            broadcast(&state, "class_data", payload);
            let heat_payload = db::with_db(&state, |conn| {
                let race = state.race.lock().unwrap();
                payloads::build_heat_data(conn, &race)
            });
            broadcast(&state, "heat_data", heat_payload);
        }
    });

    // ---- heats ----
    socket.on("add_heat", move |sock: SocketRef, data: TryData<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
        if !socket_authed(&sock, &state) { return; }
        // The format page sends {class, group}; a bare add_heat is allowed too.
        let data = data.0.unwrap_or(Value::Null);
        let class_id: Option<i64> = data
            .get("class")
            .and_then(|v| v.as_i64())
            .filter(|v| *v > 0);
        let group_id: i64 = data
            .get("group")
            .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
            .unwrap_or(0);
        db::with_db(&state, |conn| {
            let id = db::next_heat_id(conn);
            conn.execute(
                "INSERT INTO heat (id, note, auto_name, class_id, results, \"cacheStatus\", \"order\",
                                   status, auto_frequency, group_id, active, coop_best_time, coop_num_laps)
                 VALUES (?1, NULL, NULL, ?2, NULL, '{}', NULL, 0, 0, ?3, 1, NULL, NULL)",
                rusqlite::params![id, class_id, group_id],
            )
            .unwrap();
            // one slot per node
            for node_index in 0..state.node_count() as i64 {
                conn.execute(
                    "INSERT INTO heat_node (id, heat_id, node_index, pilot_id, color, method, seed_rank, seed_id)
                     VALUES (?1, ?2, ?3, NULL, NULL, 0, NULL, NULL)",
                    rusqlite::params![db::next_heat_node_id(conn), id, node_index],
                )
                .unwrap();
            }
        });
        let payload = db::with_db(&state, |conn| {
            let race = state.race.lock().unwrap();
            payloads::build_heat_data(conn, &race)
        });
        broadcast(&state, "heat_data", payload);
        emit_race_status_from(&state);
    });

    socket.on("alter_heat", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        let data = data.0;
        let Some(heat_id) = data.get("heat").and_then(|v| v.as_i64()) else { return };
        db::with_db(&state, |conn| {
            if let Some(v) = data.get("name").and_then(|v| v.as_str()) {
                let _ = conn.execute("UPDATE heat SET note = ?1 WHERE id = ?2", rusqlite::params![v, heat_id]);
            }
            if let Some(v) = data.get("class").and_then(|v| v.as_i64()) {
                let _ = conn.execute("UPDATE heat SET class_id = ?1 WHERE id = ?2", rusqlite::params![v, heat_id]);
            }
            if let Some(slot_id) = data.get("slot_id").and_then(|v| v.as_i64()) {
                if let Some(v) = data.get("method").and_then(|v| v.as_i64()) {
                    let _ = conn.execute(
                        "UPDATE heat_node SET method = ?1, seed_id = NULL WHERE id = ?2",
                        rusqlite::params![v, slot_id],
                    );
                }
                if let Some(v) = data.get("seed_heat_id").and_then(|v| v.as_i64()) {
                    let _ = conn.execute(
                        "UPDATE heat_node SET seed_id = ?1 WHERE id = ?2",
                        rusqlite::params![v, slot_id],
                    );
                }
                if let Some(v) = data.get("seed_class_id").and_then(|v| v.as_i64()) {
                    let _ = conn.execute(
                        "UPDATE heat_node SET seed_id = ?1 WHERE id = ?2",
                        rusqlite::params![v, slot_id],
                    );
                }
                if let Some(v) = data.get("seed_rank").and_then(|v| v.as_i64()) {
                    let _ = conn.execute(
                        "UPDATE heat_node SET seed_rank = ?1 WHERE id = ?2",
                        rusqlite::params![v, slot_id],
                    );
                }
                if let Some(pilot) = data.get("pilot").and_then(|v| v.as_i64()) {
                    let pilot_val: Option<i64> = if pilot == 0 { None } else { Some(pilot) };
                    let _ = conn.execute(
                        "UPDATE heat_node SET pilot_id = ?1 WHERE id = ?2",
                        rusqlite::params![pilot_val, slot_id],
                    );
                }
            }
        });
        // Python: emit_heat_expanded — the format page redraws one heat
        {
            let expanded = db::with_db(&state, |conn| payloads::build_heat_data(conn, &state.race.lock().unwrap()));
            if let Some(heat) = expanded["heats"]
                .as_array()
                .and_then(|list| list.iter().find(|h| h["id"] == heat_id).cloned())
            {
                broadcast(&state, "heat_expanded", json!({"heat": heat}));
            }
        }
        // if current heat altered, refresh live node pilots
        // (lock order: DB first, then race -- never hold race across db calls)
        {
            let pilots = db::with_db(&state, |conn| heat_node_pilots(conn, heat_id, state.node_count()));
            let mut race = state.race.lock().unwrap();
            if race.current_heat == Some(heat_id) {
                race.node_pilots = pilots;
            }
        }
        let payload = db::with_db(&state, |conn| {
            let race = state.race.lock().unwrap();
            payloads::build_heat_data(conn, &race)
        });
        broadcast(&state, "heat_data", payload);
        emit_race_status_from(&state);
    });

    socket.on("delete_heat", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        let data = data.0;
        let Some(heat_id) = data.get("heat").and_then(|v| v.as_i64()) else { return };
        let deleted = db::with_db(&state, |conn| {
            let has_races: i64 = conn
                .query_row("SELECT COUNT(*) FROM saved_race_meta WHERE heat_id = ?1", [heat_id], |r| r.get(0))
                .unwrap_or(0);
            if has_races > 0 {
                return false;
            }
            conn.execute("DELETE FROM heat_node WHERE heat_id = ?1", [heat_id]).unwrap_or(0);
            conn.execute("DELETE FROM heat WHERE id = ?1", [heat_id]).unwrap_or(0) > 0
        });
        if deleted {
            let payload = db::with_db(&state, |conn| {
                let race = state.race.lock().unwrap();
                payloads::build_heat_data(conn, &race)
            });
            broadcast(&state, "heat_data", payload);
        }
    });

    socket.on("duplicate_heat", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        let data = data.0;
        let Some(heat_id) = data.get("heat").and_then(|v| v.as_i64()) else { return };
        let new_id = db::with_db(&state, |conn| {
            let (note, class_id, auto_frequency): (Option<String>, Option<i64>, bool) = conn
                .query_row(
                    "SELECT note, class_id, auto_frequency FROM heat WHERE id = ?1",
                    [heat_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap_or((None, None, false));
            let id = db::next_heat_id(conn);
            conn.execute(
                "INSERT INTO heat (id, note, auto_name, class_id, results, \"cacheStatus\", \"order\",
                                   status, auto_frequency, group_id, active, coop_best_time, coop_num_laps)
                 VALUES (?1, ?2, NULL, ?3, NULL, '{}', NULL, 0, ?4, 0, 1, NULL, NULL)",
                rusqlite::params![id, note, class_id, auto_frequency],
            )
            .unwrap();
            let mut sstmt = conn
                .prepare("SELECT node_index, pilot_id, method, seed_rank, seed_id FROM heat_node WHERE heat_id = ?1")
                .unwrap();
            let mut srows = sstmt.query([heat_id]).unwrap();
            while let Some(row) = srows.next().unwrap() {
                conn.execute(
                    "INSERT INTO heat_node (id, heat_id, node_index, pilot_id, color, method, seed_rank, seed_id)
                     VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?6, ?7)",
                    rusqlite::params![
                        db::next_heat_node_id(conn),
                        id,
                        row.get::<_, Option<i64>>(0).unwrap(),
                        row.get::<_, Option<i64>>(1).unwrap(),
                        row.get::<_, i64>(2).unwrap(),
                        row.get::<_, Option<i64>>(3).unwrap(),
                        row.get::<_, Option<i64>>(4).unwrap(),
                    ],
                )
                .unwrap();
            }
            id
        });
        let _ = new_id;
        let payload = db::with_db(&state, |conn| {
            let race = state.race.lock().unwrap();
            payloads::build_heat_data(conn, &race)
        });
        broadcast(&state, "heat_data", payload);
    });

    socket.on("activate_heat", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        let data = data.0;
        if let Some(heat_id) = data.get("heat").and_then(|v| v.as_i64()) {
            db::with_db(&state, |conn| {
                let _ = conn.execute("UPDATE heat SET active = 1 WHERE id = ?1", [heat_id]);
            });
            let payload = db::with_db(&state, |conn| {
                let race = state.race.lock().unwrap();
                payloads::build_heat_data(conn, &race)
            });
            broadcast(&state, "heat_data", payload);
        }
    });

    socket.on("deactivate_heat", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        let data = data.0;
        if let Some(heat_id) = data.get("heat").and_then(|v| v.as_i64()) {
            db::with_db(&state, |conn| {
                let _ = conn.execute("UPDATE heat SET active = 0 WHERE id = ?1", [heat_id]);
            });
            let payload = db::with_db(&state, |conn| {
                let race = state.race.lock().unwrap();
                payloads::build_heat_data(conn, &race)
            });
            broadcast(&state, "heat_data", payload);
        }
    });

    socket.on("set_current_heat", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        let data = data.0;
        let Some(heat_id) = data.get("heat").and_then(|v| v.as_i64()) else { return };
        let pilots = db::with_db(&state, |conn| heat_node_pilots(conn, heat_id, state.node_count()));
        {
            let mut race = state.race.lock().unwrap();
            race.current_heat = Some(heat_id);
            race.node_pilots = pilots;
        }
        let payload = db::with_db(&state, |conn| {
            let race = state.race.lock().unwrap();
            payloads::build_current_heat(conn, &race)
        });
        broadcast(&state, "current_heat", payload);
        emit_race_status_from(&state);
    });

    // ---- race formats ----
    socket.on("add_race_format", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        let data = data.0;
        let Some(source) = data.get("source_format_id").and_then(|v| v.as_i64()) else { return };
        let _new_id = db::with_db(&state, |conn| {
            let cols = "name, race_mode, race_time_sec, lap_grace_sec, staging_fixed_tones,
                        start_delay_min_ms, start_delay_max_ms, staging_tones, number_laps_win,
                        win_condition, team_racing_mode, start_behavior, points_method";
            let row: (String, i64, i64, i64, i64, i64, i64, i64, i64, i64, i64, i64, Option<String>) = conn
                .query_row(
                    &format!("SELECT {} FROM race_format WHERE id = ?1", cols),
                    [source],
                    |r| {
                        Ok((
                            r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?,
                            r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?, r.get(10)?, r.get(11)?,
                            r.get(12)?,
                        ))
                    },
                )
                .unwrap();
            let new_id: i64 = conn
                .query_row("SELECT COALESCE(MAX(id), 0) + 1 FROM race_format", [], |r| r.get(0))
                .unwrap_or(1);
            conn.execute(
                &format!("INSERT INTO race_format (id, {}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)", cols),
                rusqlite::params![
                    new_id, row.0, row.1, row.2, row.3, row.4, row.5, row.6, row.7,
                    row.8, row.9, row.10, row.11, row.12
                ],
            )
            .unwrap();
            new_id
        });
        let payload = db::with_db(&state, payloads::build_format_data);
        broadcast(&state, "format_data", payload);
    });

    socket.on("alter_race_format", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        let data = data.0;
        let Some(format_id) = data.get("format_id").and_then(|v| v.as_i64()) else { return };
        let applied = db::with_db(&state, |conn| {
            // format alteration is prevented while a race is active
            let status = state.race.lock().unwrap().race_status;
            if status != RACE_STATUS_READY {
                return false;
            }
            if let Some(v) = data.get("format_name").and_then(|v| v.as_str()) {
                let _ = conn.execute("UPDATE race_format SET name = ?1 WHERE id = ?2", rusqlite::params![v, format_id]);
            }
            macro_rules! set_int {
                ($field:expr, $col:literal) => {
                    if let Some(v) = data.get($field).and_then(|v| v.as_i64()) {
                        let _ = conn.execute(
                            concat!("UPDATE race_format SET ", $col, " = ?1 WHERE id = ?2"),
                            rusqlite::params![v, format_id],
                        );
                    }
                };
            }
            set_int!("unlimited_time", "race_mode");
            set_int!("race_time_sec", "race_time_sec");
            set_int!("lap_grace_sec", "lap_grace_sec");
            set_int!("staging_fixed_tones", "staging_fixed_tones");
            set_int!("start_delay_min_ms", "start_delay_min_ms");
            set_int!("start_delay_max_ms", "start_delay_max_ms");
            set_int!("number_laps_win", "number_laps_win");
            set_int!("win_condition", "win_condition");
            set_int!("team_racing_mode", "team_racing_mode");
            set_int!("start_behavior", "start_behavior");
            if let Some(v) = data.get("staging_delay_tones") {
                let val = if v.as_i64().unwrap_or(0) != 0 || v.as_bool().unwrap_or(false) { 2 } else { 0 };
                let _ = conn.execute(
                    "UPDATE race_format SET staging_tones = ?1 WHERE id = ?2",
                    rusqlite::params![val, format_id],
                );
            }
            true
        });
        if applied {
            let payload = db::with_db(&state, payloads::build_format_data);
            broadcast(&state, "format_data", payload);
            let heat_payload = db::with_db(&state, |conn| {
                let race = state.race.lock().unwrap();
                payloads::build_heat_data(conn, &race)
            });
            broadcast(&state, "heat_data", heat_payload);
            emit_race_status_from(&state);
            let laps_payload = db::with_db(&state, |conn| {
                let race = state.race.lock().unwrap();
                payloads::build_current_laps(conn, &race)
            });
            broadcast(&state, "current_laps", laps_payload);
        }
    });

    socket.on("set_race_format", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        let data = data.0;
        let Some(format_id) = data.get("race_format").and_then(|v| v.as_i64()) else { return };
        let ok = {
            let mut race = state.race.lock().unwrap();
            if race.race_status != RACE_STATUS_READY {
                false
            } else {
                race.format_id = format_id;
                db::with_db(&state, |conn| db::set_option(conn, "currentFormat", &format_id.to_string()));
                true
            }
        };
        if ok {
            let laps_payload = db::with_db(&state, |conn| {
                let race = state.race.lock().unwrap();
                payloads::build_current_laps(conn, &race)
            });
            broadcast(&state, "current_laps", laps_payload);
            emit_race_status_from(&state);
        }
    });

    socket.on("delete_race_format", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        let data = data.0;
        let Some(format_id) = data.get("format_id").and_then(|v| v.as_i64()) else { return };
        let deleted = db::with_db(&state, |conn| {
            conn.execute("DELETE FROM race_format WHERE id = ?1", [format_id]).unwrap_or(0) > 0
        });
        if deleted {
            let payload = db::with_db(&state, payloads::build_format_data);
            broadcast(&state, "format_data", payload);
        }
    });
}

fn register_race_handlers(socket: SocketRef, _state: SharedState) {
    socket.on("stage_race", move |sock: SocketRef, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        race_ops::stage_race(&state);
    });

    socket.on("stop_race", move |sock: SocketRef, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        race_ops::stop_race(&state);
    });

    socket.on("save_laps", move |sock: SocketRef, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        race_ops::save_laps(&state);
    });

    socket.on("discard_laps", move |sock: SocketRef, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        race_ops::discard_laps(&state);
    });

    socket.on("simulate_lap", move |_: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
        let data = data.0;
        if let Some(node) = data.get("node").and_then(|v| v.as_i64()) {
            if node >= 0 && (node as usize) < state.node_count() {
                race_ops::simulate_lap(&state, node as usize);
            }
        }
    });

    socket.on("delete_lap", move |_: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
        let data = data.0;
        let node = data.get("node").and_then(|v| v.as_i64());
        let lap_index = data.get("lap_index").and_then(|v| v.as_i64());
        if let (Some(node), Some(lap_index)) = (node, lap_index) {
            {
                let mut race = state.race.lock().unwrap();
                if let Some(laps) = race.node_laps.get_mut(node as usize) {
                    if let Some(lap) = laps.get_mut(lap_index as usize) {
                        lap.deleted = true;
                        // deletions invalidate the lap-results cache in Python;
                        // the Rust build recomputes on read
                    }
                }
            }
            let payload = db::with_db(&state, |conn| {
                let race = state.race.lock().unwrap();
                payloads::build_current_laps(conn, &race)
            });
            broadcast(&state, "current_laps", payload);
        }
    });

    socket.on("restore_deleted_lap", move |_sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
        let data = data.0;
        let node = data.get("node").and_then(|v| v.as_i64());
        let lap_index = data.get("lap_index").and_then(|v| v.as_i64());
        if let (Some(node), Some(lap_index)) = (node, lap_index) {
            {
                let mut race = state.race.lock().unwrap();
                if let Some(laps) = race.node_laps.get_mut(node as usize) {
                    if let Some(lap) = laps.get_mut(lap_index as usize) {
                        lap.deleted = false;
                    }
                }
            }
            let payload = db::with_db(&state, |conn| {
                let race = state.race.lock().unwrap();
                payloads::build_current_laps(conn, &race)
            });
            broadcast(&state, "current_laps", payload);
        }
    });

    socket.on("delete_last_lap", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
        let data = data.0;
        if let Some(node) = data.get("node").and_then(|v| v.as_i64()) {
            {
                let mut race = state.race.lock().unwrap();
                if let Some(laps) = race.node_laps.get_mut(node as usize) {
                    if let Some(lap) = laps.iter_mut().rev().find(|l| !l.deleted) {
                        lap.deleted = true;
                    }
                }
            }
            // Python: emit_lap_edited('deleted') — requester only
            let (pilot_id, lap_number) = {
                let race = state.race.lock().unwrap();
                (
                    race.node_pilots.get(node as usize).copied().flatten(),
                    race.node_laps
                        .get(node as usize)
                        .map(|laps| laps.iter().filter(|l| !l.deleted).count() as i64)
                        .unwrap_or(0),
                )
            };
            let _ = sock.emit(
                "lap_edited",
                &json!({"action": "deleted", "pilot_id": pilot_id,
                        "node_index": node, "lap_number": lap_number}),
            );
            let payload = db::with_db(&state, |conn| {
                let race = state.race.lock().unwrap();
                payloads::build_current_laps(conn, &race)
            });
            broadcast(&state, "current_laps", payload);
        }
    });

    socket.on("restore_last_deleted_lap", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
        let data = data.0;
        if let Some(node) = data.get("node").and_then(|v| v.as_i64()) {
            {
                let mut race = state.race.lock().unwrap();
                if let Some(laps) = race.node_laps.get_mut(node as usize) {
                    if let Some(lap) = laps.iter_mut().rev().find(|l| l.deleted) {
                        lap.deleted = false;
                    }
                }
            }
            // Python: emit_lap_edited('restored') — requester only
            let (pilot_id, lap_number) = {
                let race = state.race.lock().unwrap();
                (
                    race.node_pilots.get(node as usize).copied().flatten(),
                    race.node_laps
                        .get(node as usize)
                        .map(|laps| laps.iter().filter(|l| !l.deleted).count() as i64)
                        .unwrap_or(0),
                )
            };
            let _ = sock.emit(
                "lap_edited",
                &json!({"action": "restored", "pilot_id": pilot_id,
                        "node_index": node, "lap_number": lap_number}),
            );
            let payload = db::with_db(&state, |conn| {
                let race = state.race.lock().unwrap();
                payloads::build_current_laps(conn, &race)
            });
            broadcast(&state, "current_laps", payload);
        }
    });

    socket.on("schedule_race", move |_: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
        let data = data.0;
        let minutes = data.get("m").and_then(|v| v.as_i64()).unwrap_or(0);
        let seconds = data.get("s").and_then(|v| v.as_i64()).unwrap_or(0);
        let delay = (minutes * 60 + seconds) as u64;
        {
            let mut race = state.race.lock().unwrap();
            race.scheduled = true;
            // epoch SECONDS: the run page multiplies scheduled_at by 1000
            // (Python stores datetime.timestamp())
            race.scheduled_time = now_epoch_ms() / 1000.0 + delay as f64;
        }
        let payload = {
            let race = state.race.lock().unwrap();
            json!({"scheduled": race.scheduled, "scheduled_at": race.scheduled_time})
        };
        broadcast(&state, "race_scheduled", payload);

        // Nothing used to fire the schedule: store it and stage when it is due.
        if delay > 0 {
            let timer_state = state.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(delay)).await;
                let due = {
                    let mut race = timer_state.race.lock().unwrap();
                    let due = race.scheduled && now_epoch_ms() / 1000.0 + 0.5 >= race.scheduled_time;
                    if due {
                        race.scheduled = false;
                        race.scheduled_time = 0.0;
                    }
                    due
                };
                if due {
                    crate::race::stage_race(&timer_state);
                    let race = timer_state.race.lock().unwrap();
                    crate::socket::broadcast(
                        &timer_state,
                        "race_scheduled",
                        json!({"scheduled": race.scheduled, "scheduled_at": Value::Null}),
                    );
                }
            });
        }
    });

    socket.on("cancel_schedule_race", move |_: SocketRef, s: State<SharedState>| async move {
        let state = s.0.clone();
        {
            let mut race = state.race.lock().unwrap();
            race.scheduled = false;
            race.scheduled_time = 0.0;
        }
        let payload = json!({"scheduled": false, "scheduled_at": Value::Null});
        broadcast(&state, "race_scheduled", payload);
    });

    socket.on("get_race_scheduled", move |socket: SocketRef, s: State<SharedState>| async move {
        let state = s.0.clone();
        let payload = {
            let race = state.race.lock().unwrap();
            json!({"scheduled": race.scheduled, "scheduled_at": race.scheduled_time})
        };
        let _ = socket.emit("race_scheduled", &payload);
    });

    socket.on("resave_laps", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        let data = data.0;
        crate::socket::emit_plugin_event(&state, "lapsResave", &data);
        let get = |k: &str| data.get(k);
        let heat_id = get("heat_id").and_then(|v| v.as_i64()).unwrap_or(0);
        let round_id = get("round_id").and_then(|v| v.as_i64()).unwrap_or(0);
        let callsign = get("callsign").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let pilotrace_id = get("pilotrace_id").and_then(|v| v.as_i64()).unwrap_or(0);
        let enter_at = get("enter_at").and_then(|v| v.as_i64()).unwrap_or(0);
        let exit_at = get("exit_at").and_then(|v| v.as_i64()).unwrap_or(0);
        let laps = get("laps").and_then(|v| v.as_array()).cloned().unwrap_or_default();

        let ok = db::with_db(&state, |conn| {
            let updated = conn
                .execute(
                    "UPDATE saved_pilot_race SET enter_at = ?1, exit_at = ?2 WHERE id = ?3",
                    rusqlite::params![enter_at, exit_at, pilotrace_id],
                )
                .unwrap_or(0);
            if updated == 0 {
                return false;
            }
            conn.execute("DELETE FROM saved_race_lap WHERE pilotrace_id = ?1", [pilotrace_id])
                .unwrap_or(0);
            for lap in &laps {
                let lap_time = lap.get("lap_time").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let stamp = lap.get("lap_time_stamp").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let source = lap.get("source").and_then(|v| v.as_i64()).unwrap_or(1);
                let deleted = lap.get("deleted").and_then(|v| v.as_bool()).unwrap_or(false);
                let peak = lap.get("peak_rssi").and_then(|v| v.as_i64());
                let node_index: i64 = conn
                    .query_row(
                        "SELECT node_index FROM saved_pilot_race WHERE id = ?1",
                        [pilotrace_id],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);
                let pilot_id: Option<i64> = conn
                    .query_row(
                        "SELECT pilot_id FROM saved_pilot_race WHERE id = ?1",
                        [pilotrace_id],
                        |r| r.get(0),
                    )
                    .unwrap_or(None);
                conn.execute(
                    "INSERT INTO saved_race_lap (race_id, pilotrace_id, node_index, pilot_id,
                                                 lap_time_stamp, lap_time, lap_time_formatted,
                                                 source, deleted, peak_rssi)
                     SELECT race_id, ?1, node_index, pilot_id, ?2, ?3, ?4, ?5, ?6, ?7
                     FROM saved_pilot_race WHERE id = ?1",
                    rusqlite::params![
                        pilotrace_id,
                        stamp,
                        lap_time,
                        db::format_time_to_str(lap_time),
                        source,
                        deleted,
                        peak
                    ],
                )
                .unwrap();
                let _ = (node_index, pilot_id);
            }
            true
        });
        if ok {
            emit_priority_message(
                &state,
                &format!("Race times adjusted for: Heat {} Round {} / {}", heat_id, round_id, callsign),
                false,
            );
            // run adaptive calibration (Python: Evt.LAPS_RESAVE path)
            if crate::db::get_config_number(&state, "TIMING", "calibrationMode", 0.0) != 0.0 {
                crate::calibration::auto_calibrate(&state);
            }
        } else {
            tracing::warn!("resave_laps: unable to resave pilotrace_id={}", pilotrace_id);
        }
    });

    socket.on("replace_current_laps", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        let data = data.0;
        crate::socket::emit_plugin_event(&state, "raceLapsReplace", &data);
        let seat = data.get("node").and_then(|v| v.as_i64())
            .or_else(|| data.get("seat").and_then(|v| v.as_i64()));
        let Some(seat) = seat else { return };
        let enter_at = data.get("enter_at").and_then(|v| v.as_i64()).unwrap_or(0);
        let exit_at = data.get("exit_at").and_then(|v| v.as_i64()).unwrap_or(0);

        // update profile enter/exit levels for the seat
        db::with_db(&state, |conn| {
            let profile_id = db::current_profile_id(conn);
            for (col, val) in [("enter_ats", enter_at), ("exit_ats", exit_at)] {
                let cur: Option<String> = conn
                    .query_row(&format!("SELECT {} FROM profiles WHERE id = ?1", col), [profile_id], |r| r.get(0))
                    .ok();
                let mut arr = cur
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                    .unwrap_or(json!({"v": []}));
                let v = arr.as_object_mut().unwrap().entry("v").or_insert(json!([]));
                while v.as_array().unwrap().len() <= seat as usize {
                    v.as_array_mut().unwrap().push(Value::Null);
                }
                v.as_array_mut().unwrap()[seat as usize] = json!(val);
                let _ = conn.execute(
                    &format!("UPDATE profiles SET {} = ?1 WHERE id = ?2", col),
                    rusqlite::params![arr.to_string(), profile_id],
                );
            }
        });

        // replace the seat's live laps
        {
            let mut race = state.race.lock().unwrap();
            if let Some(laps_slot) = race.node_laps.get_mut(seat as usize) {
                laps_slot.clear();
                if let Some(laps) = data.get("laps").and_then(|v| v.as_array()) {
                    for lap in laps {
                        laps_slot.push(Lap {
                            lap_time_stamp: lap.get("lap_time_stamp").and_then(|v| v.as_f64()).unwrap_or(0.0),
                            lap_time: lap.get("lap_time").and_then(|v| v.as_f64()).unwrap_or(0.0),
                            source: lap.get("source").and_then(|v| v.as_i64()).unwrap_or(1),
                            deleted: lap.get("deleted").and_then(|v| v.as_bool()).unwrap_or(false),
                            peak_rssi: lap.get("peak_rssi").and_then(|v| v.as_i64()),
                        });
                    }
                }
            }
        }
        let payload = db::with_db(&state, |conn| {
            let race = state.race.lock().unwrap();
            payloads::build_current_laps(conn, &race)
        });
        broadcast(&state, "current_laps", payload);
    });

    socket.on("current_race_marshal", move |sock: SocketRef, s: State<SharedState>| async move {
        let state = s.0.clone();
        let (status, heat_id, format_id, start_time, start_time_formatted) = {
            let race = state.race.lock().unwrap();
            (
                race.race_status,
                race.current_heat,
                race.format_id,
                race.start_time_monotonic,
                race.start_time_formatted.clone(),
            )
        };
        if status != RACE_STATUS_DONE || heat_id.is_none() {
            return;
        }
        let race_snapshot = {
            let race = state.race.lock().unwrap();
            race.node_laps.clone()
        };
        let marshal_type = state.mock_provider.lock().unwrap().1.marshal_type();
        let payload = db::with_db(&state, |conn| {
            let profile_id = db::current_profile_id(conn);
            let freqs = db::profile_frequencies(conn, profile_id);
            let mut seats = Map::new();
            for (index, laps) in race_snapshot.iter().enumerate() {
                let (enter_at, exit_at) = (
                    freqs.get(index).map(|_| 90).unwrap_or(0),
                    freqs.get(index).map(|_| 80).unwrap_or(0),
                );
                let seat_laps: Vec<Value> = laps
                    .iter()
                    .enumerate()
                    .map(|(lap_number, l)| {
                        json!({
                            "lap_number": lap_number,
                            "lap_time_stamp": l.lap_time_stamp,
                            "lap_time": l.lap_time,
                            "lap_time_formatted": db::format_time_to_str(l.lap_time),
                            "source": l.source,
                            "deleted": l.deleted,
                        })
                    })
                    .collect();
                seats.insert(
                    index.to_string(),
                    json!({
                        "pilotrace_index": index,
                        "history_values": [],
                        "history_times": [],
                        "enter_at": enter_at,
                        "exit_at": exit_at,
                        "laps": seat_laps,
                        "marshal_type": marshal_type,
                    }),
                );
            }
            json!({
                "race": {
                    "round_id": -1,
                    "heat_id": heat_id,
                    "race_id": Value::Null,
                    "class_id": Value::Null,
                    "format_id": format_id,
                    "start_time": start_time,
                    "start_time_formatted": start_time_formatted,
                },
                "seats": seats,
            })
        });
        let _ = sock.emit("current_marshal_data", &payload);
    });

    socket.on("get_pilotrace", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
        let data = data.0;
        let Some(pilotrace_id) = data.get("pilotrace_id").and_then(|v| v.as_i64()) else {
            return;
        };
        let payload = db::with_db(&state, |conn| {
            let row: Option<(i64, i64, i64, Option<i64>, Option<i64>)> = conn
                .query_row(
                    "SELECT node_index, enter_at, exit_at, marshal_type, pilot_id
                     FROM saved_pilot_race WHERE id = ?1",
                    [pilotrace_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .ok();
            let Some((node_index, enter_at, exit_at, marshal_type, pilot_id)) = row else {
                return Value::Null;
            };
            let callsign = pilot_id.and_then(|pid| {
                conn.query_row("SELECT callsign FROM pilot WHERE id = ?1", [pid], |r| {
                    r.get::<_, String>(0)
                })
                .ok()
            });
            let mut laps = Vec::new();
            let mut lstmt = conn
                .prepare(
                    "SELECT id, lap_time_stamp, lap_time, lap_time_formatted, source, deleted, peak_rssi
                     FROM saved_race_lap WHERE pilotrace_id = ?1 ORDER BY id",
                )
                .unwrap();
            let mut lrows = lstmt.query([pilotrace_id]).unwrap();
            while let Some(lrow) = lrows.next().unwrap() {
                laps.push(json!({
                    "id": lrow.get::<_, i64>(0).unwrap(),
                    "lap_time_stamp": lrow.get::<_, f64>(1).unwrap(),
                    "lap_time": lrow.get::<_, f64>(2).unwrap(),
                    "lap_time_formatted": lrow.get::<_, String>(3).unwrap(),
                    "source": lrow.get::<_, i64>(4).unwrap(),
                    "deleted": lrow.get::<_, bool>(5).unwrap(),
                    "peak_rssi": lrow.get::<_, Option<i64>>(6).unwrap(),
                }));
            }
            json!({
                "pilotrace_id": pilotrace_id,
                "callsign": callsign,
                "pilot_id": pilot_id,
                "node_index": node_index,
                "history_values": [],
                "history_times": [],
                "laps": laps,
                "enter_at": enter_at,
                "exit_at": exit_at,
                "marshal_type": marshal_type,
            })
        });
        if !payload.is_null() {
            let _ = sock.emit("race_details", &payload);
        }
    });
    socket.on("delete_race_round", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        let data = data.0;
        let race_id = data.get("race_id").and_then(|v| v.as_i64());
        let Some(race_id) = race_id else { return };
        let deleted = db::with_db(&state, |conn| {
            let meta: Option<(i64, i64, Option<i64>, Option<i64>, String)> = conn
                .query_row(
                    "SELECT round_id, heat_id, class_id, format_id, start_time_formatted
                     FROM saved_race_meta WHERE id = ?1",
                    [race_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .ok();
            let Some((round_id, heat_id, class_id, format_id, start_time_formatted)) = meta else {
                return None;
            };
            // snapshot the full race into the deleted_race table
            let mut blob = json!({});
            {
                let mut mstmt = conn
                    .prepare("SELECT * FROM saved_race_meta WHERE id = ?1")
                    .unwrap();
                let mut mrows = mstmt.query([race_id]).unwrap();
                if let Some(row) = mrows.next().unwrap() {
                    blob["meta"] = row_to_json(row);
                }
            }
            let mut pilotraces = Vec::new();
            {
                let mut pstmt = conn
                    .prepare("SELECT * FROM saved_pilot_race WHERE race_id = ?1")
                    .unwrap();
                let mut prows = pstmt.query([race_id]).unwrap();
                while let Some(row) = prows.next().unwrap() {
                    pilotraces.push(row_to_json(row));
                }
            }
            let mut laps = Vec::new();
            {
                let mut lstmt = conn
                    .prepare("SELECT * FROM saved_race_lap WHERE race_id = ?1")
                    .unwrap();
                let mut lrows = lstmt.query([race_id]).unwrap();
                while let Some(row) = lrows.next().unwrap() {
                    laps.push(row_to_json(row));
                }
            }
            blob["pilotraces"] = json!(pilotraces);
            blob["laps"] = json!(laps);
            let deleted_time = crate::race::now_formatted_str();
            conn.execute(
                "INSERT INTO deleted_race (id, race_id, round_id, heat_id, class_id, format_id,
                                           start_time_formatted, deleted_time_formatted, data)
                 VALUES ((SELECT COALESCE(MAX(id), 0) + 1 FROM deleted_race), ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                rusqlite::params![
                    race_id, round_id, heat_id, class_id, format_id,
                    start_time_formatted, deleted_time, blob.to_string()
                ],
            )
            .unwrap();
            conn.execute("DELETE FROM saved_race_lap WHERE race_id = ?1", [race_id]).unwrap();
            conn.execute("DELETE FROM saved_pilot_race WHERE race_id = ?1", [race_id]).unwrap();
            conn.execute("DELETE FROM saved_race_meta WHERE id = ?1", [race_id]).unwrap();
            Some(race_id)
        });
        match deleted {
            Some(rid) => {
                let _ = sock.emit("race_round_deleted", &json!({"ok": true, "race_id": rid}));
            }
            None => {
                emit_priority_message(&state, "That round no longer exists; it may already have been deleted", false);
                let _ = sock.emit("race_round_deleted", &json!({"ok": false, "race_id": race_id}));
            }
        }
    });

    socket.on("check_deleted_race", move |_: SocketRef, ack: AckSender, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
        let data = data.0;
        let id = data.get("id").and_then(|v| v.as_i64());
        let problem = check_restore_problem(&state, id);
        let _ = ack.send(&json!({"ok": problem.is_none()}));
        if let Some(problem) = problem {
            emit_priority_message(&state, &problem, false);
        }
    });

    socket.on("restore_deleted_race", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        let data = data.0;
        let id = data.get("id").and_then(|v| v.as_i64());
        if let Some(problem) = check_restore_problem(&state, id) {
            emit_priority_message(&state, &problem, false);
            let _ = sock.emit("deleted_race_restored", &json!({"ok": false, "id": id}));
            return;
        }
        let Some(id) = id else { return };
        let restored = db::with_db(&state, |conn| {
            let (race_id, blob): (i64, String) = match conn
                .query_row("SELECT race_id, data FROM deleted_race WHERE id = ?1", [id], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                }) {
                Ok(v) => v,
                Err(_) => return false,
            };
            let doc: Value = match serde_json::from_str(&blob) {
                Ok(v) => v,
                Err(_) => return false,
            };
            if let Some(meta) = doc.get("meta") {
                conn.execute(
                    "INSERT INTO saved_race_meta (id, round_id, heat_id, class_id, format_id,
                                                  start_time, start_time_formatted, results, \"cacheStatus\")
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    rusqlite::params![
                        race_id,
                        val_to_sql(meta.get("round_id")),
                        val_to_sql(meta.get("heat_id")),
                        val_to_sql(meta.get("class_id")),
                        val_to_sql(meta.get("format_id")),
                        val_to_sql(meta.get("start_time")),
                        val_to_sql(meta.get("start_time_formatted")),
                        val_to_sql(meta.get("results")),
                        val_to_sql(meta.get("cacheStatus")),
                    ],
                )
                .unwrap_or(0);
            }
            if let Some(prs) = doc.get("pilotraces").and_then(|v| v.as_array()) {
                for pr in prs {
                    conn.execute(
                        "INSERT INTO saved_pilot_race (id, race_id, node_index, pilot_id, history_values,
                                                       history_times, penalty_time, penalty_desc,
                                                       enter_at, exit_at, frequency, marshal_type)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                        rusqlite::params![
                            val_to_sql(pr.get("id")), val_to_sql(pr.get("race_id")), val_to_sql(pr.get("node_index")),
                            val_to_sql(pr.get("pilot_id")), val_to_sql(pr.get("history_values")), val_to_sql(pr.get("history_times")),
                            val_to_sql(pr.get("penalty_time")), val_to_sql(pr.get("penalty_desc")), val_to_sql(pr.get("enter_at")),
                            val_to_sql(pr.get("exit_at")), val_to_sql(pr.get("frequency")), val_to_sql(pr.get("marshal_type")),
                        ],
                    )
                    .unwrap_or(0);
                }
            }
            if let Some(ls) = doc.get("laps").and_then(|v| v.as_array()) {
                for l in ls {
                    conn.execute(
                        "INSERT INTO saved_race_lap (id, race_id, pilotrace_id, node_index, pilot_id,
                                                     lap_time_stamp, lap_time, lap_time_formatted,
                                                     source, deleted, peak_rssi)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                        rusqlite::params![
                            val_to_sql(l.get("id")), val_to_sql(l.get("race_id")), val_to_sql(l.get("pilotrace_id")),
                            val_to_sql(l.get("node_index")), val_to_sql(l.get("pilot_id")), val_to_sql(l.get("lap_time_stamp")),
                            val_to_sql(l.get("lap_time")), val_to_sql(l.get("lap_time_formatted")), val_to_sql(l.get("source")),
                            val_to_sql(l.get("deleted")), val_to_sql(l.get("peak_rssi")),
                        ],
                    )
                    .unwrap_or(0);
                }
            }
            conn.execute("DELETE FROM deleted_race WHERE id = ?1", [id]).unwrap_or(0);
            true
        });
        let _ = sock.emit("deleted_race_restored", &json!({"ok": restored, "id": id}));
    });

    // ---- heat generation (heat_automation) ----
    socket.on("calc_pilots", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        let data = data.0;
        let Some(heat_id) = data.get("heat").and_then(|v| v.as_i64())
            .or_else(|| data.get("heat_id").and_then(|v| v.as_i64()))
        else { return };
        // preassignments: {'slot': seat} map
        let mut preassignments: Vec<(i64, i64)> = Vec::new();
        if let Some(pre) = data.get("preassignments").and_then(|v| v.as_object()) {
            for (slot, seat) in pre {
                if let (Ok(slot_id), Some(seat)) = (slot.parse::<i64>(), seat.as_i64()) {
                    preassignments.push((slot_id, seat));
                }
            }
        }
        let calc_result = crate::phase3::calc_heat_pilots(&state, heat_id);
        let auto_frequency = db::with_db(&state, |conn| {
            conn.query_row("SELECT auto_frequency FROM heat WHERE id = ?1", [heat_id], |r| r.get::<_, bool>(0))
                .unwrap_or(false)
        });
        // characterized: heat_plan_result is only emitted when there is
        // dynamic pilot data (has_calc_pilots) or auto-frequency is on;
        // a simple confirmed/static heat returns silently ('safe')
        let emit_plan = calc_result.calc_success == Some(true)
            && (calc_result.has_calc_pilots || auto_frequency);
        if emit_plan {
            if calc_result.calc_success == Some(true) {
                crate::phase3::resolve_slot_unset_nodes(&state, heat_id);
            }
            let payload = crate::phase3::build_heat_plan_result(
                &state, heat_id, &calc_result,
                &preassignments.iter().map(|(s, _)| *s).collect::<Vec<_>>(),
            );
            broadcast(&state, "heat_plan_result", payload);
        }
    });

    socket.on("calc_reset", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        let data = data.0;
        let heat_id = data.get("heat").and_then(|v| v.as_i64())
            .or_else(|| data.get("heat_id").and_then(|v| v.as_i64()));
        let Some(heat_id) = heat_id else { return };
        db::with_db(&state, |conn| {
            let _ = conn.execute("UPDATE heat SET status = 0 WHERE id = ?1", [heat_id]);
        });
        let calc_result = crate::phase3::calc_heat_pilots(&state, heat_id);
        let payload = crate::phase3::build_heat_plan_result(&state, heat_id, &calc_result, &[]);
        broadcast(&state, "heat_plan_result", payload);
        // Python: on_calc_reset answers the reset with a confirmation event
        broadcast(&state, "reset_confirm", Value::Null);
    });

    socket.on("confirm_heat_plan", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        let data = data.0;
        let Some(heat_id) = data.get("heat_id").and_then(|v| v.as_i64()) else { return };
        db::with_db(&state, |conn| {
            let _ = conn.execute("UPDATE heat SET status = 2 WHERE id = ?1", [heat_id]);
        });
        crate::phase3::resolve_slot_unset_nodes(&state, heat_id);
        let payload = db::with_db(&state, |conn| {
            let race = state.race.lock().unwrap();
            payloads::build_heat_data(conn, &race)
        });
        broadcast(&state, "heat_data", payload);
        if data.get("source").and_then(|v| v.as_str()) == Some("run") {
            let ready = state.race.lock().unwrap().race_status == RACE_STATUS_READY;
            if ready {
                let _ = set_heat_force(&state, heat_id);
            }
        }
    });

    // ---- callouts ----
    socket.on("save_callouts", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        let data = data.0;
        let callouts = data.get("callouts").cloned().unwrap_or(json!([]));
        // Python stores this option as a JSON *string* (json.dumps). Writing a
        // raw array breaks any data dir shared with the Python server.
        let stored = serde_json::to_string(&callouts).unwrap_or_else(|_| "[]".to_string());
        crate::phase3::persist_config_item(
            &state.data_dir, "USER", "voiceCallouts", &json!(stored),
        );
        tracing::info!("Set all voice callouts");
        // sent to other clients, not the page that saved it
        if let Some(ns) = state.io.get().and_then(|io| io.of("/")) {
            let ns = ns.except(sock.id);
            tokio::spawn(async move {
                let _ = ns.emit("callouts", &callouts).await;
            });
        }
    });

    socket.on("reload_callouts", move |sock: SocketRef, s: State<SharedState>| async move {
        let state = s.0.clone();
        let callouts = crate::phase3::persisted_callouts(&state.data_dir);
        if let Some(c) = callouts {
            let _ = sock.emit("callouts", &c);
        }
    });

    socket.on("get_callout_text", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
        let data = data.0;
        let callout = data.get("callout").and_then(|v| v.as_str()).unwrap_or("");
        // spoken form with delay support (doReplace with spoken_flag=True)
        let mut delay_holder = None;
        let filled = crate::actions::replace_tokens(&state, callout, &data, true, &mut delay_holder)
            .unwrap_or_default();
        // then the characterized cleanup: known-but-unavailable tokens clear
        let text = crate::phase3::expand_callout(&state, &filled);
        let _ = sock.emit("callout_text", &json!({"callout": callout, "text": text}));
    });

    // Python: on_play_callout_text — expand the callout and send it to the
    // client speech queue (phonetic_text).  The run page's play button had no
    // handler behind it at all.
    socket.on("play_callout_text", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
        if !socket_authed(&sock, &state) { return; }
        let data = data.0;
        let Some(callout) = data.get("callout").and_then(|v| v.as_str()) else { return };
        if callout.is_empty() { return; }
        let priority = data.get("priority").and_then(|v| v.as_bool()).unwrap_or(false);
        let mut delay_holder = None;
        let filled = crate::actions::replace_tokens(&state, callout, &data, true, &mut delay_holder)
            .unwrap_or_else(|_| callout.to_string());
        let text = crate::phase3::expand_callout(&state, &filled);
        let payload = json!({
            "text": text,
            "domain": false,
            "winner_flag": false,
            "priority": priority,
            "resume_queue": priority,
        });
        if let Some(delay) = delay_holder {
            let state = state.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs_f64(delay.max(0.0))).await;
                broadcast(&state, "phonetic_text", payload);
            });
        } else {
            broadcast(&state, "phonetic_text", payload);
        }
    });

    // Python: on_get_pi_time — the page samples this to measure clock offset;
    // the run/current pages hide their "Sync / Acquiring" warning once the
    // samples are within threshold, which never happened without this reply.
    socket.on("get_pi_time", move |sock: SocketRef, _s: State<SharedState>| async move {
        let _ = sock.emit("pi_time", &json!({"pi_time_s": crate::state::monotonic()}));
    });

    socket.on("get_server_time", move |_: SocketRef, ack: AckSender, _s: State<SharedState>| async move {
        // replies via socket.io ack callback
        let _ = ack.send(&json!({"server_time_s": monotonic()}));
    });
}

/// Settings-page handlers the reference server exposes: config download, the
/// three host actions and the restart notice. All admin-gated.
/// Python's Config.check_backup_config_file: copy config.json into
/// `cfg_bkp/config_bkp_<YYYYmmdd_HHMMSS>.json` and return the file name.
fn backup_config_file(data_dir: &str) -> Option<String> {
    let source = format!("{}/config.json", data_dir);
    std::fs::read(&source).ok()?;
    let dir = format!("{}/cfg_bkp", data_dir);
    std::fs::create_dir_all(&dir).ok()?;
    let name = format!(
        "config_bkp_{}.json",
        chrono::Local::now().format("%Y%m%d_%H%M%S")
    );
    std::fs::copy(&source, format!("{}/{}", dir, name)).ok()?;
    Some(name)
}

/// Python's RHUI.emit_upd_cfg_files_list: the .json files in cfg_bkp, sorted.
fn emit_cfg_files_list(state: &SharedState, select_file: Option<String>) {
    let dir = format!("{}/cfg_bkp", state.data_dir);
    let mut files: Vec<String> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                if name.ends_with(".json") {
                    files.push(name.to_string());
                }
            }
        }
    }
    files.sort_by_key(|name| name.to_lowercase());
    broadcast(
        state,
        "upd_cfg_files_list",
        json!({
            "cfg_files": if files.is_empty() { Value::Null } else { json!(files) },
            "select_file": select_file,
        }),
    );
}

/// `#rrggbb` (or bare hex) to the packed colour the LED effects take.
fn hex_color_to_u32(value: &str) -> Option<u32> {
    let hex = value.trim().trim_start_matches('#');
    u32::from_str_radix(hex, 16).ok()
}

/// Run-page message box and the LED controls. Python: on_broadcast_message,
/// on_use_led_effect, on_LED_solid, on_LED_brightness, on_set_led_effect.
fn register_led_handlers(socket: SocketRef, _state: SharedState) {
    socket.on(
        "broadcast_message",
        move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
            let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
            let message = data
                .0
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if message.is_empty() {
                return;
            }
            let interrupt = data
                .0
                .get("interrupt")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            emit_priority_message(&state, &message, interrupt);
        },
    );

    socket.on(
        "use_led_effect",
        move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
            let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
            let Some(effect) = data.0.get("effect").and_then(|v| v.as_str()) else { return };
            let mut args = data
                .0
                .get("args")
                .cloned()
                .unwrap_or_else(|| json!({}));
            if let Some(color) = data.0.get("color").and_then(|v| v.as_str()) {
                if let Some(rgb) = hex_color_to_u32(color) {
                    args["color"] = json!(rgb);
                }
            }
            state.led_manager.set_event_effect("LED_MANUAL", effect);
            state.led_manager.trigger("LED_MANUAL", &args);
        },
    );

    socket.on(
        "LED_solid",
        move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
            let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
            if data.0.get("off").and_then(|v| v.as_bool()).unwrap_or(false) {
                state.led_manager.clear();
                return;
            }
            let red = data.0.get("red").and_then(|v| v.as_u64()).unwrap_or(0) as u8;
            let green = data.0.get("green").and_then(|v| v.as_u64()).unwrap_or(0) as u8;
            let blue = data.0.get("blue").and_then(|v| v.as_u64()).unwrap_or(0) as u8;
            state.led_manager.set_event_effect("LED_MANUAL", "stripColor");
            state
                .led_manager
                .trigger("LED_MANUAL", &json!({"red": red, "green": green, "blue": blue}));
        },
    );

    socket.on(
        "LED_brightness",
        move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
            let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
            let level = data
                .0
                .get("brightness")
                .and_then(|v| v.as_u64())
                .unwrap_or(32)
                .min(255) as u8;
            state.led_manager.set_brightness(level);
            crate::phase3::persist_config_item(
                &state.data_dir,
                "LED",
                "ledBrightness",
                &json!(level),
            );
        },
    );

    socket.on(
        "set_led_event_effect",
        move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
            let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
            let (Some(event), Some(effect)) = (
                data.0.get("event").and_then(|v| v.as_str()),
                data.0.get("effect").and_then(|v| v.as_str()),
            ) else {
                return;
            };
            state.led_manager.set_event_effect(event, effect);

            // persist the assignment map (Python: LED.ledEffects JSON)
            let path = format!("{}/config.json", state.data_dir);
            let config: Value = std::fs::read_to_string(&path)
                .ok()
                .and_then(|text| serde_json::from_str(&text).ok())
                .unwrap_or_else(|| json!({}));
            let mut effects = config
                .pointer("/LED/ledEffects")
                .and_then(|v| v.as_str())
                .and_then(|text| serde_json::from_str::<Value>(text).ok())
                .unwrap_or_else(|| json!({}));
            if let Some(map) = effects.as_object_mut() {
                map.insert(event.to_string(), json!(effect));
            }
            crate::phase3::persist_config_item(
                &state.data_dir,
                "LED",
                "ledEffects",
                &json!(effects.to_string()),
            );
        },
    );
}

fn register_settings_handlers(socket: SocketRef, _state: SharedState) {
    // Python: on_backup_settings -> config_bkp_<stamp>.json + file list
    socket.on("backup_settings", move |sock: SocketRef, s: State<SharedState>| async move {
        let state = s.0.clone();
        if !socket_authed(&sock, &state) { return; }
        match backup_config_file(&state.data_dir) {
            Some(name) => {
                emit_cfg_files_list(&state, Some(name.clone()));
                emit_priority_message(
                    &state,
                    &format!("Current settings saved to backup file: {}", name),
                    false,
                );
            }
            None => emit_cfg_files_list(&state, None),
        }
    });

    socket.on("download_settings", move |sock: SocketRef, s: State<SharedState>| async move {
        let state = s.0.clone();
        if !socket_authed(&sock, &state) { return; }
        let data_dir = state.data_dir.clone();
        let built = tokio::task::spawn_blocking(move || -> Option<(String, String)> {
            let config = std::fs::read(format!("{}/config.json", data_dir)).ok()?;
            let name = format!(
                "rh_config_{}.json",
                chrono::Local::now().format("%Y%m%d_%H%M%S")
            );
            use base64::Engine as _;
            let body = base64::engine::general_purpose::STANDARD.encode(config);
            Some((name, body))
        })
        .await
        .ok()
        .flatten();
        match built {
            Some((file_name, file_data)) => {
                let _ = sock.emit(
                    "send_config_file",
                    &json!({"file_name": file_name, "file_data": file_data}),
                );
            }
            None => tracing::warn!("could not read config.json for download"),
        }
    });

    // Python: on_kill_server — announce, then stop the process (systemd restarts
    // it if the unit is configured that way).
    socket.on("kill_server", move |sock: SocketRef, s: State<SharedState>| async move {
        let state = s.0.clone();
        if !socket_authed(&sock, &state) { return; }
        tracing::info!("Killing RotorHazard server");
        broadcast(&state, "kill_server", Value::Null);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            std::process::exit(0);
        });
    });

    socket.on("restart_server", move |sock: SocketRef, s: State<SharedState>| async move {
        let state = s.0.clone();
        if !socket_authed(&sock, &state) { return; }
        tracing::info!("Restarting RotorHazard server");
        broadcast(&state, "restart_server", Value::Null);
        broadcast(&state, "server_restarting", Value::Null);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            // Python re-executes itself (os.execv).  On Unix exec() replaces
            // this image and never returns; on Windows a replacement process
            // was spawned, so this one must exit or it keeps the port and the
            // child panics on bind.  Either way the old process goes away.
            crate::restart::restart_process();
            std::process::exit(0);
        });
    });

    socket.on("reboot_pi", move |sock: SocketRef, s: State<SharedState>| async move {
        let state = s.0.clone();
        if !socket_authed(&sock, &state) { return; }
        tracing::info!("Rebooting host on admin request");
        broadcast(&state, "reboot_pi", Value::Null);
        let _ = std::process::Command::new("sudo")
            .args(["-n", "systemctl", "reboot"])
            .status();
    });

    socket.on("shutdown_pi", move |sock: SocketRef, s: State<SharedState>| async move {
        let state = s.0.clone();
        if !socket_authed(&sock, &state) { return; }
        tracing::info!("Shutting host down on admin request");
        broadcast(&state, "shutdown_pi", Value::Null);
        let _ = std::process::Command::new("sudo")
            .args(["-n", "systemctl", "poweroff"])
            .status();
    });

    socket.on("refresh_page", move |sock: SocketRef, s: State<SharedState>| async move {
        let state = s.0.clone();
        if !socket_authed(&sock, &state) { return; }
        broadcast(&state, "refresh_page", Value::Null);
    });
}

fn register_export_import_handlers(socket: SocketRef, _state: SharedState) {
    socket.on("export_database", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
        let data = data.0;
        let Some(exporter) = data.get("exporter").and_then(|v| v.as_str()) else { return };
        let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S");
        if exporter.starts_with("CSV__") {
            // CSV exporters produce plain text (rh_data_export_csv)
            let result = db::with_db(&state, |conn| {
                crate::export_import::assemble_csv(conn, exporter)
            });
            match result {
                Some(csv_text) => {
                    let filename = format!("RotorHazard Export {} {}.csv", stamp, exporter.replace("CSV__", "CSV / "));
                    let _ = sock.emit("exported_data", &json!({
                        "filename": filename,
                        "encoding": "text/csv",
                        "data": csv_text,
                    }));
                }
                None => {
                    crate::socket::emit_priority_message(&state, "Data export failed. (See log)", false);
                }
            }
            return;
        }
        let result = db::with_db(&state, |conn| crate::export_import::assemble(conn, exporter));
        match result {
            Some(payload) => {
                let filename = format!("RotorHazard Export {} {}.json", stamp, exporter);
                let _ = sock.emit("exported_data", &json!({
                    "filename": filename,
                    "encoding": "application/json",
                    "data": serde_json::to_string(&payload).unwrap_or_default(),
                }));
            }
            None => {
                crate::socket::emit_priority_message(&state, "Data export failed. (See log)", false);
            }
        }
    });

    socket.on("import_data", move |_: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
        let data = data.0;
        let Some(importer) = data.get("importer").and_then(|v| v.as_str()) else { return };
        if importer != crate::export_import::IMPORTER_NAME {
            crate::socket::emit_priority_message(&state, "Data import failed. (See log)", true);
            return;
        }
        let Some(source_data) = data.get("source_data").and_then(|v| v.as_str()) else {
            crate::socket::emit_priority_message(&state, "Data import failed. No source data.", true);
            return;
        };
        let ok = crate::export_import::run_import(&state, source_data, &data);
        if ok {
            broadcast(&state, "database_restore_done", json!({}));
            broadcast(&state, "database_upload_done", json!({"ok": true, "message": ""}));
        } else {
            broadcast(
                &state,
                "database_upload_done",
                json!({"ok": false, "message": "Data import failed. (See log)"}),
            );
            crate::socket::emit_priority_message(&state, "Data import failed. (See log)", true);
        }
    });

    socket.on("set_profile", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        let data = data.0;
        let Some(profile_val) = data.get("profile").and_then(|v| v.as_i64()) else { return };
        handle_set_profile(&state, profile_val);
        let payload = build_node_tuning_payload(&state);
        let _ = sock.emit("node_tuning", &payload);
    });

    socket.on("set_frequency", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        let data = data.0;
        let Some(node) = data.get("node").and_then(|v| v.as_i64()) else { return };
        let band = data.get("band").and_then(|v| v.as_str());
        let chan = data.get("channel").and_then(|v| v.as_i64());
        let freq = data
            .get("frequency")
            .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
            .unwrap_or(0);
        // A band with no channel and no frequency is an incomplete selection.
        // Storing 0 would disable the seat and leave the operator staring at
        // "Disabled" with no way back, so keep the seat as it is.
        if freq == 0 && band.is_some() && chan.is_none() {
            tracing::warn!(
                "Ignoring set_frequency for node {}: band {:?} with no channel and no frequency",
                node + 1,
                band
            );
            return;
        }
        db::with_db(&state, |conn| {
            let profile_id = db::current_profile_id(conn);
            let (bands, chans, freqs) = read_freq_arrays(conn, profile_id);
            let idx = node as usize;
            let mut nb = bands; let mut nc = chans; let mut nf = freqs;
            while nb.len() <= idx { nb.push(Value::Null); nc.push(Value::Null); nf.push(Value::Null); }
            nb[idx] = band.map(|b| Value::String(b.to_string())).unwrap_or(Value::Null);
            nc[idx] = chan.map(|c| json!(c)).unwrap_or(Value::Null);
            nf[idx] = json!(freq);
            write_freq_arrays(conn, profile_id, &nb, &nc, &nf);
        });
        // derive band/channel from frequency when only a frequency was given
        if band.is_none() && freq > 0 {
            if let Some((b, c)) = crate::util::band_channel_for(freq as u16) {
                db::with_db(&state, |conn| {
                    let profile_id = db::current_profile_id(conn);
                    let (mut nb, mut nc, nf) = read_freq_arrays(conn, profile_id);
                    nb[node as usize] = json!(b);
                    nc[node as usize] = json!(c);
                    write_freq_arrays(conn, profile_id, &nb, &nc, &nf);
                });
            }
        }
        // write to real hardware if present
        let mut refused = false;
        if let Some(hw) = state.hardware.lock().unwrap().as_ref() {
            refused = !hw.set_frequency(node as usize, freq as u16);
        }
        if refused {
            // interface_mapper.set_frequency: warn the operator instead of
            // pretending the seat is tuned.
            emit_priority_message(
                &state,
                &format!("Failed to set frequency on node {}", node + 1),
                false,
            );
        }
        tracing::info!("Frequency set: Node {} band={:?} ch={:?} freq={}", node + 1, band, chan, freq);
        broadcast(&state, "frequency_set", json!({"node": node, "frequency": freq}));
        let payload = db::with_db(&state, payloads::build_frequency_data);
        broadcast(&state, "frequency_data", payload);
    });

    socket.on("set_frequency_preset", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
        if !socket_authed(&sock, &state) { return; }
        let data = data.0;
        let preset = data.get("preset").and_then(|v| v.as_str()).unwrap_or("IMD6C");
        let num_nodes = state.node_count();
        let freqs = db::with_db(&state, |conn| {
            let profile_id = db::current_profile_id(conn);
            let mut nb: Vec<Value> = Vec::new();
            let mut nc: Vec<Value> = Vec::new();
            let mut nf: Vec<Value> = Vec::new();
            if preset == "All-N1" {
                // every seat copies node 1's current entry
                let (pb, pc, pf) = db::read_freq_arrays(conn, profile_id);
                let b0 = pb.first().cloned().unwrap_or(Value::Null);
                let c0 = pc.first().cloned().unwrap_or(Value::Null);
                let f0 = pf.first().cloned().unwrap_or(json!(0));
                for _ in 0..num_nodes {
                    nb.push(b0.clone());
                    nc.push(c0.clone());
                    nf.push(f0.clone());
                }
            } else {
                // server.py on_set_frequency_preset, verbatim
                let table: Vec<(&str, i64, i64)> = match preset {
                    "RB-4" => vec![("R", 1, 5658), ("R", 3, 5732), ("R", 6, 5843), ("R", 7, 5880)],
                    "RB-8" => vec![
                        ("R", 1, 5658), ("R", 2, 5695), ("R", 3, 5732), ("R", 4, 5769),
                        ("R", 5, 5806), ("R", 6, 5843), ("R", 7, 5880), ("R", 8, 5917),
                    ],
                    "IMD5C" => vec![
                        ("R", 1, 5658), ("R", 2, 5695), ("F", 2, 5760), ("F", 4, 5800),
                        ("E", 5, 5885),
                    ],
                    _ => vec![
                        ("R", 1, 5658), ("R", 2, 5695), ("F", 2, 5760), ("F", 4, 5800),
                        ("R", 7, 5880), ("R", 8, 5917),
                    ],
                };
                for i in 0..num_nodes {
                    match table.get(i) {
                        Some((band, chan, freq)) => {
                            nb.push(json!(band));
                            nc.push(json!(chan));
                            nf.push(json!(freq));
                        }
                        None => {
                            nb.push(Value::Null);
                            nc.push(Value::Null);
                            nf.push(json!(0));
                        }
                    }
                }
            }
            db::write_freq_arrays(conn, profile_id, &nb, &nc, &nf);
            (nb, nc, nf)
        });
        // Python: interface.set_all_frequencies(payload) after the DB write
        for i in 0..num_nodes {
            let freq = freqs.2.get(i).and_then(|v| v.as_i64()).unwrap_or(0);
            if let Some(hw) = state.hardware.lock().unwrap().as_ref() {
                if freq > 0 && !hw.set_frequency(i, freq as u16) {
                    tracing::warn!("Frequency {} not confirmed by node {}", freq, i + 1);
                }
            }
        }
        tracing::info!("Frequency preset applied: {}", preset);
        let payload = db::with_db(&state, payloads::build_frequency_data);
        broadcast(&state, "frequency_data", payload);
    });

    socket.on("add_profile", move |sock: SocketRef, data: TryData<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
        if !socket_authed(&sock, &state) { return; }
        // The page emits add_profile with no payload at all, so Data<Value>
        // silently skipped this handler. TryData is required here.
        let data = data.0.unwrap_or(Value::Null);
        let new_id = db::with_db(&state, |conn| {
            let id: i64 = conn
                .query_row("SELECT COALESCE(MAX(id), 0) + 1 FROM profiles", [], |r| r.get(0))
                .unwrap_or(1);
            // duplicate_profile: copy the current profile, unique-name it
            let cur = db::current_profile_id(conn);
            let (freqs, enter_ats, exit_ats): (String, Option<String>, Option<String>) = conn
                .query_row(
                    "SELECT frequencies, enter_ats, exit_ats FROM profiles WHERE id = ?1",
                    [cur],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap_or_else(|_| (json!({"b": [], "c": [], "f": []}).to_string(), None, None));
            let mut names: Vec<String> = Vec::new();
            if let Ok(mut stmt) = conn.prepare("SELECT name FROM profiles") {
                if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                    names = rows.flatten().collect();
                }
            }
            let wanted = data.get("name").and_then(|v| v.as_str())
                .unwrap_or("New Profile");
            let name = db::unique_name(wanted, &names);
            let _ = conn.execute(
                "INSERT INTO profiles (id, name, description, frequencies, enter_ats, exit_ats, f_ratio)
                 VALUES (?1, ?2, '', ?3, ?4, ?5, 100)",
                rusqlite::params![id, name, freqs, enter_ats, exit_ats],
            );
            // set it here too, in the same DB lock: the settings page polls
            // node_tuning right after adding and must never see the new row
            // while another profile is still current.
            db::set_option(conn, "currentProfile", &id.to_string());
            id
        });
        tracing::info!("Added profile {}", new_id);
        // Python: on_add_profile -> on_set_profile, which applies the profile
        // to the hardware and emits node_tuning/frequency_data.
        handle_set_profile(&state, new_id);
    });

    // The settings page's profile name field: rename the current profile.
    socket.on("alter_profile", move |sock: SocketRef, data: TryData<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
        if !socket_authed(&sock, &state) { return; }
        let data = data.0.unwrap_or(Value::Null);
        db::with_db(&state, |conn| {
            let profile_id = db::current_profile_id(conn);
            if let Some(v) = data.get("profile_name").and_then(|v| v.as_str()) {
                let _ = conn.execute(
                    "UPDATE profiles SET name = ?1 WHERE id = ?2",
                    rusqlite::params![v, profile_id],
                );
            }
            if let Some(v) = data.get("profile_description").and_then(|v| v.as_str()) {
                let _ = conn.execute(
                    "UPDATE profiles SET description = ?1 WHERE id = ?2",
                    rusqlite::params![v, profile_id],
                );
            }
        });
        // Python: emit_node_tuning(noself=True)
        let payload = build_node_tuning_payload(&state);
        if let Some(ns) = state.io.get().and_then(|io| io.of("/")) {
            let ns = ns.except(sock.id);
            tokio::spawn(async move {
                let _ = ns.emit("node_tuning", &payload).await;
            });
        }
    });

    // The settings page's Remove button: no payload; falls back to the first
    // profile, and the last profile is never deleted.
    socket.on("delete_profile", move |sock: SocketRef, s: State<SharedState>| async move {
        let state = s.0.clone();
        if !socket_authed(&sock, &state) { return; }
        let next = db::with_db(&state, |conn| {
            let count: i64 = conn
                .query_row("SELECT COUNT(*) FROM profiles", [], |r| r.get(0))
                .unwrap_or(0);
            if count <= 1 {
                return None;
            }
            let current = db::current_profile_id(conn);
            let _ = conn.execute("DELETE FROM profiles WHERE id = ?1", [current]);
            conn.query_row("SELECT MIN(id) FROM profiles", [], |r| r.get::<_, i64>(0))
                .ok()
        });
        if let Some(id) = next {
            handle_set_profile(&state, id);
        }
    });

    socket.on("set_enter_at_level", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        let data = data.0;
        let Some(node) = data.get("node").and_then(|v| v.as_i64()) else { return };
        let level = data.get("enter_at_level").and_then(|v| v.as_i64()).unwrap_or(0);
        db::with_db(&state, |conn| {
            let profile_id = db::current_profile_id(conn);
            let enter: Option<String> = conn
                .query_row("SELECT enter_ats FROM profiles WHERE id = ?1", [profile_id], |r| r.get(0))
                .ok();
            let mut arr = enter
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .unwrap_or(json!({"v": []}));
            let v = arr.as_object_mut().unwrap().entry("v").or_insert(json!([]));
            while v.as_array().unwrap().len() <= node as usize {
                v.as_array_mut().unwrap().push(Value::Null);
            }
            v.as_array_mut().unwrap()[node as usize] = json!(level);
            let _ = conn.execute(
                "UPDATE profiles SET enter_ats = ?1 WHERE id = ?2",
                rusqlite::params![arr.to_string(), profile_id],
            );
        });
        // push to real hardware if present
        if let Some(hw) = state.hardware.lock().unwrap().as_mut() {
            hw.set_enter_at_level(node as usize, level);
        }
        // response goes only to the requesting socket
        let payload = db::with_db(&state, payloads::build_enter_exit_levels);
        let _ = sock.emit("enter_and_exit_at_levels", &payload);
        broadcast(
            &state,
            "node_enter_at_level",
            json!({"node_index": node, "level": level}),
        );
    });

    socket.on("set_exit_at_level", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        let data = data.0;
        let Some(node) = data.get("node").and_then(|v| v.as_i64()) else { return };
        let level = data.get("exit_at_level").and_then(|v| v.as_i64()).unwrap_or(0);
        db::with_db(&state, |conn| {
            let profile_id = db::current_profile_id(conn);
            let exit: Option<String> = conn
                .query_row("SELECT exit_ats FROM profiles WHERE id = ?1", [profile_id], |r| r.get(0))
                .ok();
            let mut arr = exit
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .unwrap_or(json!({"v": []}));
            let v = arr.as_object_mut().unwrap().entry("v").or_insert(json!([]));
            while v.as_array().unwrap().len() <= node as usize {
                v.as_array_mut().unwrap().push(Value::Null);
            }
            v.as_array_mut().unwrap()[node as usize] = json!(level);
            let _ = conn.execute(
                "UPDATE profiles SET exit_ats = ?1 WHERE id = ?2",
                rusqlite::params![arr.to_string(), profile_id],
            );
        });
        // push to real hardware if present
        if let Some(hw) = state.hardware.lock().unwrap().as_mut() {
            hw.set_exit_at_level(node as usize, level);
        }
        let payload = db::with_db(&state, payloads::build_enter_exit_levels);
        let _ = sock.emit("enter_and_exit_at_levels", &payload);
        broadcast(
            &state,
            "node_exit_at_level",
            json!({"node_index": node, "level": level}),
        );
    });

    // -- cluster: secondary-side handlers (what a joined timer answers) --

    socket.on("join_cluster_ex", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
        let data = data.0;
        let mode = data.get("mode").and_then(|v| v.as_str()).unwrap_or("split").to_string();
        tracing::info!("Joined cluster as '{}' timer", mode);
        state.cluster_joined.store(true, std::sync::atomic::Ordering::Relaxed);
        broadcast(&state, "cluster_connect_change", json!({"connect_flag": true}));
        // split mode: first join backs up and clears race data so the
        // primary's races are not stored here
        if mode != "mirror" {
            crate::db::with_db(&state, |conn| {
                let has_races: i64 = conn
                    .query_row("SELECT COUNT(*) FROM saved_race_meta", [], |r| r.get(0))
                    .unwrap_or(0);
                if has_races > 0 {
                    tracing::info!("Clearing race data on split timer ({} races)", has_races);
                    let _ = conn.execute("DELETE FROM saved_race_lap", []);
                    let _ = conn.execute("DELETE FROM saved_pilot_race", []);
                    let _ = conn.execute("DELETE FROM saved_race_meta", []);
                    let _ = conn.execute("DELETE FROM lap_split", []);
                }
            });
            let mut race = state.race.lock().unwrap();
            race.clear_laps();
        }
        let auth_ok = socket_authed(&sock, &state);
        let payload = json!({
            "server_info": json!({
                "release_version": crate::state::RELEASE_VERSION,
                "prog_start_epoch": "0",
            }).to_string(),
            "auth_ok": auth_ok,
        });
        let _ = sock.emit("join_cluster_response", &payload);
    });

    socket.on("check_secondary_query", move |sock: SocketRef, _data: Data<Value>, s: State<SharedState>| async move {
        let _ = s;
        let ts = crate::cluster::epoch_millis_from_monotonic(crate::state::monotonic());
        let _ = sock.emit("check_secondary_response", &json!({"timestamp": ts}));
    });

    socket.on("cluster_event_trigger", move |_sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
        let data = data.0;
        let evt_name = data.get("evt_name").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let _evt_args: Value = data
            .get("evt_args")
            .and_then(|v| v.as_str())
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or(json!({}));
        // mirror mode: follow the primary's race lifecycle
        if state.cluster_joined.load(std::sync::atomic::Ordering::Relaxed) {
            match evt_name.as_str() {
                "raceStop" => crate::race::stop_race(&state),
                "lapsClear" => crate::race::discard_laps(&state),
                "raceStage" => {
                    // mirror staging: start at the primary's instant,
                    // corrected by the secondary's clock offset
                    crate::race::stage_race_external(&state, &_evt_args);
                }
                "raceLapRecorded" => {
                    // mirror results storage pending (results cache)
                }
                _ => {}
            }
        }
    });

    socket.on("imdtabler_update_freqs", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
        let data = data.0;
        let freqs: Vec<u64> = data
            .get("freq_list")
            .and_then(|v| v.as_str())
            .map(|s| {
                s.replace(',', " ")
                    .split_whitespace()
                    .filter_map(|f| f.parse().ok())
                    .collect()
            })
            .unwrap_or_default();
        // IMDTabler: bound the number of frequencies (RHUI.IMDTABLER_MAX_FREQS)
        let freqs: Vec<u64> = if freqs.len() > 99 {
            tracing::warn!("IMDTabler: too many frequencies ({}) — truncating to 99", freqs.len());
            freqs[..99].to_vec()
        } else {
            freqs
        };
        let payload = crate::imdtabler::run(&state.data_dir, &freqs);
        // Python: emit_imdtabler_rating -> {imd_rating}
        let rating = payload
            .get("imd_rating")
            .cloned()
            .or_else(|| payload.get("rating").cloned())
            .unwrap_or(Value::Null);
        broadcast(&state, "imdtabler_rating", json!({"imd_rating": rating}));
        let _ = sock.emit("imdtabler_data", &payload);
    });

    socket.on("generate_heats_v2", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        let data = data.0;
        let Some(generator) = data.get("generator").and_then(|v| v.as_str()).map(|s| s.to_string()) else { return };
        // available seats: enabled profile frequencies (on_generate_heats_v2)
        let available_seats = db::with_db(&state, |conn| {
            let pid = db::current_profile_id(conn);
            db::profile_frequencies(conn, pid)
                .iter()
                .filter(|(_, _, f)| *f != 0)
                .count()
        });
        let label = crate::heatgen::generator_label(&generator);
        let Some(label) = label else { return };

        tracing::info!("Generating heats via {}", label);
        // flatten 'params' into the generate args (on_generate_heats_v2)
        let mut generate_args = data.clone();
        if let Some(params) = data.get("params").and_then(|v| v.as_object()) {
            let obj = generate_args.as_object_mut().unwrap();
            for (k, v) in params {
                obj.insert(k.clone(), v.clone());
            }
        }
        let mut payload_out: Option<i64> = None;
        db::with_db(&state, |conn| {
            let plans = crate::heatgen::generate_plans(conn, &generator, &generate_args, available_seats);
            if let Some(plans) = plans {
                payload_out = crate::heatgen::apply(conn, &label, &plans, &generate_args);
            }
        });
        if payload_out.is_some() {
            crate::socket::emit_priority_message(
                &state,
                &format!("Generated heats via {}", label),
                false,
            );
            let heat_payload = db::with_db(&state, |conn| {
                let race = state.race.lock().unwrap();
                payloads::build_heat_data(conn, &race)
            });
            broadcast(&state, "heat_data", heat_payload);
            broadcast(&state, "class_data", db::with_db(&state, |conn| payloads::build_class_data(conn)));
        } else {
            crate::socket::emit_priority_message(&state, "Heat generation failed. (See log)", false);
        }
    });

    socket.on("retry_secondary", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        let secondary_id = data.0.get("secondary_id").and_then(|v| v.as_i64()).unwrap_or(-1);
        if secondary_id >= 0 {
            if let Some(cluster) = state.cluster.get() {
                cluster.retry_secondary(&state, secondary_id as usize);
                let _ = sock.emit("cluster_status", &cluster.get_cluster_status_info());
            }
        }
    });

    socket.on("cluster_message_ack", move |_sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let _ = s;
        let msg_type = data.0.get("messageType").and_then(|v| v.as_str()).unwrap_or("").to_string();
        tracing::debug!("Received 'cluster_message_ack' message of type '{}'", msg_type);
    });


    socket.on("suggest_calibration", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        let data = data.0;
        let pilotrace_id = data.get("pilotrace_id").and_then(|v| v.as_i64());
        let node_req = data.get("node").and_then(|v| v.as_i64());
        let (result, reason) = if let Some(pid) = pilotrace_id {
            crate::calibration::suggest_for_pilotrun(&state, pid)
        } else {
            crate::calibration::suggest_for_seat(&state, node_req.unwrap_or(-1))
        };
        let mut payload = crate::calibration::suggestion_payload(&result, reason);
        payload["pilotrace_id"] = json!(pilotrace_id);
        payload["node"] = json!(node_req);
        // response goes only to the requesting socket (Python emit())
        let _ = sock.emit("calibration_suggestion", &payload);
    });

    socket.on("auto_adjust_laps", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        let data = data.0;
        let pilotrace_id = data.get("pilotrace_id").and_then(|v| v.as_i64());
        let pilot_id_in = data.get("pilot_id").and_then(|v| v.as_i64());
        let node_index = data.get("node").and_then(|v| v.as_i64());
        let (result, reason, pilotrace_id, node_index, pilot_id) = if let Some(pid) = pilotrace_id {
            let (result, reason) = crate::autoadjust::auto_adjust_pilotrun(&state, pid);
            let (ni, pi) = db::with_db(&state, |conn| {
                conn.query_row(
                    "SELECT node_index, pilot_id FROM saved_pilot_race WHERE id = ?1",
                    [pid],
                    |r| Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, Option<i64>>(1)?)),
                )
                .unwrap_or((None, None))
            });
            (result, reason, Some(pid), ni, pi)
        } else {
            let seat = node_index.unwrap_or(-1);
            if seat < 0 || seat >= state.node_count() as i64 {
                tracing::warn!("Bad parameter in 'auto_adjust_laps': node={}", seat);
                (None, Some(crate::calibration::NoSuggestion::NotFound), None, None, pilot_id_in)
            } else {
                let (result, reason) = crate::autoadjust::auto_adjust_seat(&state, seat);
                let pilot_id = pilot_id_in.or_else(|| {
                    state.race.lock().unwrap().node_pilots.get(seat as usize).copied().flatten()
                });
                (result, reason, None, Some(seat), pilot_id)
            }
        };
        let payload = json!({
            "action": "adjusted",
            "mode": result.as_ref().and_then(|r| r.get("mode").cloned()),
            "pilotrace_id": pilotrace_id,
            "node_index": node_index,
            "pilot_id": pilot_id,
            "enter_at": result.as_ref().and_then(|r| r.get("enter_at").cloned()),
            "exit_at": result.as_ref().and_then(|r| r.get("exit_at").cloned()),
            "lap_count": result.as_ref().and_then(|r| r.get("lap_count").cloned()),
            "laps_added": result.as_ref().and_then(|r| r.get("laps_added").cloned()),
            "recovered_laps": result.as_ref().and_then(|r| r.get("recovered_laps").cloned()).unwrap_or(json!([])),
            "reason": reason.map(|r| json!(r.as_str())).unwrap_or(Value::Null),
        });
        let _ = sock.emit("laps_auto_adjusted", &payload);
    });

    socket.on("undo_auto_adjust", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        let data = data.0;
        let pilotrace_id = data.get("pilotrace_id").and_then(|v| v.as_i64());
        let pilot_id_in = data.get("pilot_id").and_then(|v| v.as_i64());
        let node_index = data.get("node").and_then(|v| v.as_i64());
        let (result, reason, pilotrace_id, node_index, pilot_id) = if let Some(pid) = pilotrace_id {
            let (result, reason) = crate::autoadjust::undo_auto_adjust_pilotrun(&state, pid);
            let (ni, pi) = db::with_db(&state, |conn| {
                conn.query_row(
                    "SELECT node_index, pilot_id FROM saved_pilot_race WHERE id = ?1",
                    [pid],
                    |r| Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, Option<i64>>(1)?)),
                )
                .unwrap_or((None, None))
            });
            (result, reason, Some(pid), ni, pi)
        } else {
            let seat = node_index.unwrap_or(-1);
            if seat < 0 || seat >= state.node_count() as i64 {
                tracing::warn!("Bad parameter in 'undo_auto_adjust': node={}", seat);
                (None, Some(crate::calibration::NoSuggestion::NotFound), None, None, pilot_id_in)
            } else {
                let (result, reason) = crate::autoadjust::undo_auto_adjust_seat(&state, seat);
                let pilot_id = pilot_id_in.or_else(|| {
                    state.race.lock().unwrap().node_pilots.get(seat as usize).copied().flatten()
                });
                (result, reason, None, Some(seat), pilot_id)
            }
        };
        let payload = json!({
            "action": "undone",
            "mode": result.as_ref().and_then(|r| r.get("mode").cloned()),
            "pilotrace_id": pilotrace_id,
            "node_index": node_index,
            "pilot_id": pilot_id,
            "enter_at": result.as_ref().and_then(|r| r.get("enter_at").cloned()),
            "exit_at": result.as_ref().and_then(|r| r.get("exit_at").cloned()),
            "lap_count": result.as_ref().and_then(|r| r.get("lap_count").cloned()),
            "laps_added": result.as_ref().and_then(|r| r.get("laps_added").cloned()),
            "recovered_laps": result.as_ref().and_then(|r| r.get("recovered_laps").cloned()).unwrap_or(json!([])),
            "reason": reason.map(|r| json!(r.as_str())).unwrap_or(Value::Null),
        });
        let _ = sock.emit("laps_auto_adjusted", &payload);
    });

    socket.on("set_start_thresh_lower_amount", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
        let data = data.0;
        let val = data.get("start_thresh_lower_amount").cloned().unwrap_or(json!(0));
        crate::phase3::persist_config_item(
            &state.data_dir, "TIMING", "startThreshLowerAmount", &val);
        let payload = json!({"start_thresh_lower_amount": val.as_i64().unwrap_or(0)});
        let _ = sock.emit("start_thresh_lower_amount", &payload);
    });

    socket.on("set_start_thresh_lower_duration", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
        let data = data.0;
        let val = data.get("start_thresh_lower_duration").cloned().unwrap_or(json!(0));
        db::with_db(&state, |conn| {
            db::set_option(conn, "TIMING_startThreshLowerDuration", &val.to_string());
        });
        let payload = json!({"start_thresh_lower_duration": val.as_i64().unwrap_or(0)});
        let _ = sock.emit("start_thresh_lower_duration", &payload);
    });

    let sid = socket.id;
    socket.on("set_min_lap", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        let data = data.0;
        let val = data.get("min_lap").and_then(|v| v.as_i64()).unwrap_or(0);
        db::with_db(&state, |conn| {
            db::set_option(conn, "MinLapSec", &val.to_string());
        });
        // min_lap emitted with noself=True
        let payload = payloads::build_min_lap(&state);
        if let Some(ns) = state.io.get().and_then(|io| io.of("/")) {
            let ns = ns.except(sid);
            tokio::spawn(async move {
                let _ = ns.emit("min_lap", &payload).await;
            });
        }
    });

    socket.on("set_language", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        let data = data.0;
        if let Some(lang) = data.get("language").and_then(|v| v.as_str()) {
            // currentLanguage lives in config.json (UI section) in Python
            crate::phase3::persist_config_item(
                &state.data_dir, "UI", "currentLanguage", &json!(lang),
            );
        }
    });

    socket.on("set_scan", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        let data = data.0;
        let Some(node) = data.get("node").and_then(|v| v.as_i64()) else { return };
        if node < 0 || node as usize >= state.node_count() { return; }

        let num = |key: &str| data.get(key).and_then(|v| v.as_f64()).unwrap_or(0.0);
        let (min_f, max_f) = (num("min_scan_frequency"), num("max_scan_frequency"));
        let (max_i, min_i) = (num("max_scan_interval"), num("min_scan_interval"));
        let zoom = num("scan_zoom");
        let valid = min_f > 0.0 && min_f <= max_f && min_i > 0.0 && min_i <= max_i && zoom > 0.0;

        // Read the profile frequency first (db lock before scan lock, the same
        // order the heartbeat uses) so a fresh scan starts at the seat's
        // current channel.
        let start_freq = {
            let conn = state.db.lock().unwrap();
            let profile_id = db::current_profile_id(&conn);
            db::profile_frequencies(&conn, profile_id)
                .get(node as usize)
                .map(|(_, _, f)| *f as f64)
                .unwrap_or(0.0)
        };

        let mut scans = state.scan.lock().unwrap();
        let entry = &mut scans[node as usize];
        if valid {
            entry.enabled = true;
            entry.min_freq = min_f;
            entry.max_freq = max_f;
            entry.max_interval = max_i;
            entry.min_interval = min_i;
            entry.zoom = zoom;
            entry.interval = max_i;
            entry.current_freq = start_freq;
        } else {
            // Invalid parameters disable the scan and the heartbeat reverts to
            // the profile frequency, as set_scan_interval does in Python.
            *entry = crate::state::ScanState::default();
        }
    });

    socket.on("set_seat_color", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        let data = data.0;
        let Some(seat_id) = data.get("seat_id").and_then(|v| v.as_i64()) else { return };
        let Some(color) = data.get("color").and_then(|v| v.as_str()) else { return };
        let mut colors = payloads::seat_colors(&state);
        if seat_id < 0 || seat_id as usize >= colors.len() {
            return;
        }
        colors[seat_id as usize] = color.to_string();
        crate::phase3::persist_config_item(&state.data_dir, "LED", "seatColors", &json!(colors));
        broadcast(&state, "seat_data", payloads::build_seat_data(&state));
    });

    socket.on("reset_seat_color", move |sock: SocketRef, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        crate::phase3::persist_config_item(
            &state.data_dir,
            "LED",
            "seatColors",
            &json!(payloads::DEFAULT_SEAT_COLORS),
        );
        broadcast(&state, "seat_data", payloads::build_seat_data(&state));
    });

    socket.on("set_config", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        let data = data.0;
        if let (Some(section), Some(key), Some(value)) = (
            data.get("section").and_then(|v| v.as_str()),
            data.get("key").and_then(|v| v.as_str()),
            data.get("value"),
        ) {
            // the RACE_START_DELAY_EXTRA_SECS value lives in config.json on Python;
            // the Rust build keeps GENERAL items in an in-memory map for now
            state.config_items.lock().unwrap().insert(
                format!("{}_{}", section, key),
                value.clone(),
            );
            crate::phase3::persist_config_item(&state.data_dir, section, key, value);
            tracing::info!("post-write config MOCK_NODE_SIGNAL = {:?}",
                crate::db::get_config_string(&state, "GENERAL", "MOCK_NODE_SIGNAL"));
            // switch the mock signal provider immediately rather than waiting
            // for the next mock tick to re-read the setting
            // CONFIG_SET reloads the action list (EventActions hook)
            state.actions_engine.load(&state.data_dir);
            if section == "GENERAL" && key == "MOCK_NODE_SIGNAL" {
                if let Some(v) = value.as_str() {
                    // Switching provider clears each seat's RSSI and ends any
                    // crossing in progress (MockInterface.clear_node_outputs).
                    // Without this the last simulated reading stays frozen in
                    // the heartbeat forever, because the NoSignal provider
                    // never touches the mock state on read.
                    let racing = state.race.lock().unwrap().race_status == RACE_STATUS_RACING;
                    let now = monotonic();
                    let ended: Vec<usize> = {
                        let mut holder = state.mock_provider.lock().unwrap();
                        *holder = (v.to_string(), crate::mock::provider_from_setting(v));
                        let mut mock = state.mock.lock().unwrap();
                        let mut ended = Vec::new();
                        for (idx, node) in mock.iter_mut().enumerate() {
                            node.current_rssi = 0;
                            if node.crossing_flag {
                                node.crossing_flag = false;
                                if racing {
                                    ended.push(idx);
                                }
                            }
                        }
                        ended
                    };
                    tracing::info!("Mock signal '{}' active", v);
                    for idx in ended {
                        crate::race::register_lap_at(&state, idx, now);
                    }
                }
            }
            tracing::info!("config set: {}.{} = {}", section, key, value);
            // Python asks for a restart when a startup-only item changed.
            const RESTART_ITEMS: &[&str] = &[
                "HTTP_PORT", "SERIAL_PORTS", "MOCK_NODES", "CORS_ALLOWED_HOSTS",
                "ADMIN_SOCKET_AUTH", "DEBUG",
            ];
            if section == "GENERAL" && RESTART_ITEMS.contains(&key) {
                broadcast(&state, "restart_required", Value::Null);
            } else {
                broadcast(&state, "restart_not_required", Value::Null);
            }
        }
        // note: set_config does not emit config_update; clients re-request
        // config via load_data (characterized behavior)
    });

    socket.on("set_option", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        let data = data.0;
        if let (Some(option), Some(value)) = (
            data.get("option").and_then(|v| v.as_str()),
            data.get("value"),
        ) {
            let text = match value {
                Value::String(s) => s.clone(),
                // RHData.set_option stores booleans as '1'/'0'; plugins read
                // them back with `== '1'`, so 'true' silently reads as false.
                Value::Bool(flag) => if *flag { "1" } else { "0" }.to_string(),
                other => other.to_string(),
            };
            db::with_db(&state, |conn| db::set_option(conn, option, &text));
            // Python: emit_option_update([option]) so every page follows.
            broadcast(
                &state,
                "option_update",
                json!({"options": {option: text}}),
            );
        }
    });

    socket.on("backup_database", move |sock: SocketRef, s: State<SharedState>| async move {
        let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
        let result = (|| -> Option<String> {
            let data_dir = &state.data_dir;
            let bkp_dir = format!("{}/db_bkp", data_dir);
            std::fs::create_dir_all(&bkp_dir).ok()?;
            let ts = chrono::Local::now().format("%Y%m%d_%H%M%S");
            let name = format!("db_bkp/database_{}.db", ts);
            let src = format!("{}/database.db", data_dir);
            std::fs::copy(&src, format!("{}/{}", data_dir, name)).ok()?;
            Some(name)
        })();
        if result.is_some() {
            broadcast(&state, "database_bkp_done", json!({}));
        }
    });

    // Python: on_delete_backup -> database_delete_done {file_name}
    socket.on("delete_backup", move |sock: SocketRef, data: Data<Value>, s: State<SharedState>| async move {
        let state = s.0.clone();
        if !socket_authed(&sock, &state) { return; }
        let Some(file_name) = data.0.get("file_name").and_then(|v| v.as_str()) else { return };
        // never escape the backup directory
        if file_name.contains('/') || file_name.contains("..") {
            return;
        }
        let path = format!("{}/db_bkp/{}", state.data_dir, file_name);
        match std::fs::remove_file(&path) {
            Ok(()) => broadcast(&state, "database_delete_done", json!({"file_name": file_name})),
            Err(err) => tracing::warn!("could not delete backup {}: {}", file_name, err),
        }
    });

    socket.on("list_backups", move |sock: SocketRef, s: State<SharedState>| async move {
        let state = s.0.clone();
        let mut files = Vec::new();
        let dir = format!("{}/db_bkp", state.data_dir);
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                if let Some(name) = entry.file_name().to_str() {
                    if name.ends_with(".db") {
                        files.push(name.to_string());
                    }
                }
            }
        }
        files.sort();
        files.reverse(); // newest first, matching list_backup_files()
        let _ = sock.emit("backups_list", &json!({"backup_files": files}));
    });
}

fn heat_node_pilots(conn: &rusqlite::Connection, heat_id: i64, num_nodes: usize) -> Vec<Option<i64>> {
    let mut pilots = vec![None; num_nodes];
    let mut stmt = conn
        .prepare("SELECT node_index, pilot_id FROM heat_node WHERE heat_id = ?1")
        .unwrap();
    let mut rows = stmt.query([heat_id]).unwrap();
    while let Some(row) = rows.next().unwrap() {
        let node_index: Option<i64> = row.get(0).unwrap();
        let pilot_id: Option<i64> = row.get(1).unwrap();
        if let Some(idx) = node_index {
            if idx >= 0 && (idx as usize) < num_nodes {
                pilots[idx as usize] = pilot_id;
            }
        }
    }
    pilots
}

type FreqArrays = (Vec<Value>, Vec<Value>, Vec<Value>);

fn read_freq_arrays(conn: &rusqlite::Connection, profile_id: i64) -> FreqArrays {
    db::read_freq_arrays(conn, profile_id)
}

fn write_freq_arrays(
    conn: &rusqlite::Connection,
    profile_id: i64,
    b: &[Value],
    c: &[Value],
    f: &[Value],
) {
    db::write_freq_arrays(conn, profile_id, b, c, f)
}

fn emit_race_status_from(state: &SharedState) {
    let payload = db::with_db(state, |conn| {
        let race = state.race.lock().unwrap();
        payloads::build_race_status(conn, &race)
    });
    broadcast(&state, "race_status", payload);
}


/// Builds the current-race leaderboard payload (emit_current_leaderboard).
/// Public wrapper so other modules (race::insert_lap) can rebuild the
/// live leaderboard and broadcast it.
pub fn build_current_leaderboard_for(state: &SharedState) -> Value {
    build_current_leaderboard(state)
}

fn build_current_leaderboard(state: &SharedState) -> Value {
    let snapshot = {
        let race = state.race.lock().unwrap();
        Some((
            race.current_heat,
            race.format_id,
            race.node_laps.clone(),
            race.node_pilots.clone(),
        ))
    };
    let Some((heat_id, format_id, laps, node_pilots)) = snapshot else {
        return json!({"current": {}});
    };
    db::with_db(state, |conn| {
        let (displayname, round_num) = match heat_id {
            Some(h) => {
                let dn: String = conn
                    .query_row(
                        "SELECT COALESCE(note, 'Heat ' || id) FROM heat WHERE id = ?1",
                        [h],
                        |row| row.get(0),
                    )
                    .unwrap_or_else(|_| format!("Heat {}", h));
                (dn, db::max_round(conn, h))
            }
            None => ("Practice".to_string(), 0),
        };
        let fmt = crate::results::FormatInfo::from_conn(conn, format_id);
        let consec = db::get_option_int(conn, "consecutivesCount", 3);
        let profile_id = db::current_profile_id(conn);
        let freqs = db::profile_frequencies(conn, profile_id);
        let mut pilots_in = Vec::new();
        for node_index in 0..state.node_count() {
            let freq = freqs.get(node_index).map(|(_, _, f)| *f).unwrap_or(0);
            if freq == 0 {
                continue;
            }
            let pilot_id = node_pilots[node_index];
            let (callsign, team) = match pilot_id {
                Some(pid) => {
                    let row: Option<(String, String)> = conn
                        .query_row(
                            "SELECT callsign, team FROM pilot WHERE id = ?1",
                            [pid],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .ok();
                    match row {
                        Some((cs, tm)) => (cs, Some(tm)),
                        None => (format!("{}", freq), None),
                    }
                }
                None => match freqs.get(node_index) {
                    Some((Some(b), Some(c), _)) => (format!("{}{}", b, c), None),
                    _ => (format!("{}", freq), None),
                },
            };
            let crossings: Vec<(f64, f64)> = laps[node_index]
                .iter()
                .filter(|l| !l.deleted)
                .map(|l| (l.lap_time, l.lap_time_stamp))
                .collect();
            pilots_in.push(crate::results::PilotLaps {
                pilot_id,
                callsign,
                team_name: team,
                node: node_index,
                crossings,
            });
        }
        let leaderboard =
            crate::results::calc_leaderboard(&pilots_in, &fmt, round_num, heat_id, &displayname, consec);
        json!({
            "current": {
                "displayname": displayname,
                "heat": heat_id,
                "leaderboard": leaderboard,
            }
        })
    })
}


/// Dispatches a named event to interested subsystems (the Python
/// Events.trigger surface; plugin actions land here when the plugin host
/// does).
pub fn trigger_custom_event(state: &SharedState, event: &str, args: &Value) {
    tracing::debug!("Custom event '{}': {}", event, args);
    state.vrx_manager.do_option_set(args); // extension point
}

/// Broadcasts a priority message (emit_priority_message).
pub fn emit_priority_message(state: &SharedState, message: &str, interrupt: bool) {
    broadcast(
        state,
        "priority_message",
        json!({"message": message, "interrupt": interrupt, "caller": Value::Null}),
    );
    // Python pauses the client speak queue for an interrupt and resumes it
    // afterwards; a standard message just resumes.
    if interrupt {
        broadcast(state, "pause_speaking_queue", json!({"timeout": 3}));
    } else {
        broadcast(state, "resume_speaking_queue", Value::Null);
    }
    state
        .led_manager
        .trigger(
            if interrupt { "messageInterrupt" } else { "messageStandard" },
            &json!({"message": message}),
        );
    state.actions_engine.do_actions(
        state,
        if interrupt { "messageInterrupt" } else { "messageStandard" },
        &json!({"message": message}),
    );
    crate::socket::emit_plugin_event(
        state,
        if interrupt { "messageInterrupt" } else { "messageStandard" },
        &json!({"message": message}),
    );
}


fn row_to_json(row: &rusqlite::Row<'_>) -> Value {
    let mut obj = Map::new();
    for (idx, col) in row.as_ref().column_names().iter().enumerate() {
        let val: Value = match row.get_ref(idx) {
            Ok(rusqlite::types::ValueRef::Null) => Value::Null,
            Ok(rusqlite::types::ValueRef::Integer(i)) => json!(i),
            Ok(rusqlite::types::ValueRef::Real(f)) => json!(f),
            Ok(rusqlite::types::ValueRef::Text(t)) => {
                json!(String::from_utf8_lossy(t).to_string())
            }
            Ok(rusqlite::types::ValueRef::Blob(b)) => json!(String::from_utf8_lossy(b).to_string()),
            Err(_) => Value::Null,
        };
        obj.insert((*col).to_string(), val);
    }
    Value::Object(obj)
}

/// Returns a problem message when a deleted race cannot be restored.
fn check_restore_problem(state: &SharedState, deleted_id: Option<i64>) -> Option<String> {
    let Some(id) = deleted_id else {
        return Some("No deleted race was specified".to_string());
    };
    let conflict = db::with_db(state, |conn| {
        let row: Option<(i64, i64)> = conn
            .query_row(
                "SELECT round_id, heat_id FROM deleted_race WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok();
        match row {
            None => None,
            Some((round_id, heat_id)) => conn
                .query_row(
                    "SELECT id FROM saved_race_meta WHERE heat_id = ?1 AND round_id = ?2",
                    rusqlite::params![heat_id, round_id],
                    |r| r.get::<_, i64>(0),
                )
                .ok(),
        }
    });
    match conflict {
        Some(_) => Some("Unable to restore deleted race; conflicts with an existing race".to_string()),
        None => None,
    }
}


/// Converts a serde_json::Value into a rusqlite-compatible parameter
/// (NULL / integer / real / text).
enum SqlVal {
    Null,
    Int(i64),
    Real(f64),
    Text(String),
}

impl rusqlite::ToSql for SqlVal {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        use rusqlite::types::{ToSqlOutput, Value as SqlValue, ValueRef};
        Ok(match self {
            SqlVal::Null => ToSqlOutput::Owned(SqlValue::Null),
            SqlVal::Int(i) => ToSqlOutput::Owned(SqlValue::Integer(*i)),
            SqlVal::Real(f) => ToSqlOutput::Owned(SqlValue::Real(*f)),
            SqlVal::Text(s) => ToSqlOutput::Borrowed(ValueRef::Text(s.as_bytes())),
        })
    }
}

fn val_to_sql(v: Option<&Value>) -> SqlVal {
    match v {
        None | Some(Value::Null) => SqlVal::Null,
        Some(Value::Bool(b)) => SqlVal::Int(*b as i64),
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                SqlVal::Int(i)
            } else {
                SqlVal::Real(n.as_f64().unwrap_or(0.0))
            }
        }
        Some(Value::String(s)) => SqlVal::Text(s.clone()),
        Some(other) => SqlVal::Text(other.to_string()),
    }
}


/// Builds the race_list payload (emit_race_list): saved races grouped by
/// heat and round, with per-seat pilotrace entries carrying pilotrace_id.
pub fn build_race_list(state: &SharedState) -> Value {
    db::with_db(state, |conn| {
        let mut heats = Map::new();
        let profile_id = db::current_profile_id(conn);
        let freqs = db::profile_frequencies(conn, profile_id);

        let mut heat_rows = Vec::new();
        {
            let mut stmt = conn
                .prepare("SELECT id, COALESCE(note, 'Heat ' || id), class_id FROM heat ORDER BY id")
                .unwrap();
            let mut rows = stmt.query([]).unwrap();
            while let Some(row) = rows.next().unwrap() {
                heat_rows.push((
                    row.get::<_, i64>(0).unwrap(),
                    row.get::<_, Option<i64>>(2).unwrap(),
                    row.get::<_, String>(1).unwrap(),
                ));
            }
        }

        for (heat_id, class_id, displayname) in heat_rows {
            let mut rounds = Map::new();
            let mut race_ids = Vec::new();
            {
                let mut stmt = conn
                    .prepare("SELECT id, round_id, format_id, start_time, start_time_formatted
                              FROM saved_race_meta WHERE heat_id = ?1 ORDER BY round_id")
                    .unwrap();
                let mut rows = stmt.query([heat_id]).unwrap();
                while let Some(row) = rows.next().unwrap() {
                    race_ids.push((
                        row.get::<_, i64>(0).unwrap(),
                        row.get::<_, i64>(1).unwrap(),
                        row.get::<_, Option<i64>>(2).unwrap(),
                        row.get::<_, f64>(3).unwrap(),
                        row.get::<_, String>(4).unwrap(),
                    ));
                }
            }
            for (race_id, round_id, format_id, start_time, start_time_formatted) in race_ids {
                let mut pilotraces = Vec::new();
                let mut stmt = conn
                    .prepare("SELECT id, pilot_id, node_index, frequency
                              FROM saved_pilot_race WHERE race_id = ?1")
                    .unwrap();
                let mut rows = stmt.query([race_id]).unwrap();
                let mut prs = Vec::new();
                while let Some(row) = rows.next().unwrap() {
                    prs.push((
                        row.get::<_, i64>(0).unwrap(),
                        row.get::<_, Option<i64>>(1).unwrap(),
                        row.get::<_, i64>(2).unwrap(),
                        row.get::<_, Option<i64>>(3).unwrap(),
                    ));
                }
                for (pr_id, pilot_id, node_index, frequency) in prs {
                    let callsign = pilot_id.and_then(|pid| {
                        conn.query_row("SELECT callsign FROM pilot WHERE id = ?1", [pid], |r| {
                            r.get::<_, String>(0)
                        })
                        .ok()
                    });
                    let pilot_freq = match frequency {
                        Some(f) if f > 0 => {
                            let band_channel = freqs
                                .iter()
                                .find(|(_, _, nf)| *nf == f)
                                .map(|(b, c, _)| (b.clone(), *c));
                            match band_channel {
                                Some((Some(b), Some(c))) => json!({"band": b, "channel": c, "frequency": f}),
                                _ => json!({"band": Value::Null, "channel": Value::Null, "frequency": f}),
                            }
                        }
                        _ => match freqs.get(node_index as usize) {
                            Some((Some(b), Some(c), f)) => {
                                json!({"band": b, "channel": c, "frequency": f})
                            }
                            _ => json!({"band": Value::Null, "channel": Value::Null, "frequency": 0}),
                        },
                    };
                    pilotraces.push(json!({
                        "pilotrace_id": pr_id,
                        "callsign": callsign,
                        "pilot_id": pilot_id,
                        "node_index": node_index,
                        "pilot_freq": pilot_freq,
                    }));
                }
                rounds.insert(
                    round_id.to_string(),
                    json!({
                        "race_id": race_id,
                        "format_id": format_id,
                        "start_time": start_time,
                        "start_time_formatted": start_time_formatted,
                        "pilotraces": pilotraces,
                    }),
                );
            }
            if !rounds.is_empty() {
                heats.insert(
                    heat_id.to_string(),
                    json!({
                        "heat_id": heat_id,
                        "class_id": class_id,
                        "displayname": displayname,
                        "rounds": rounds,
                    }),
                );
            }
        }
        json!({ "heats": heats })
    })
}

/// Broadcasts the race list (called after laps are saved).
pub fn broadcast_race_list(state: &SharedState) {
    let payload = build_race_list(state);
    broadcast(state, "race_list", payload);
}


/// Switches the current heat even mid-race-state restrictions (set_heat force).
fn set_heat_force(state: &SharedState, heat_id: i64) -> Result<(), ()> {
    let pilots = db::with_db(state, |conn| heat_node_pilots(conn, heat_id, state.node_count()));
    {
        let mut race = state.race.lock().unwrap();
        race.current_heat = Some(heat_id);
        race.node_pilots = pilots;
    }
    let payload = db::with_db(state, |conn| {
        let race = state.race.lock().unwrap();
        payloads::build_current_heat(conn, &race)
    });
    broadcast(state, "current_heat", payload);
    emit_race_status_from(state);
    Ok(())
}

/// Language list for the 'language' payload (id + display name pairs).
fn language_list(languages: &Value) -> Value {
    let mut out = Vec::new();
    if let Some(obj) = languages.as_object() {
        for (id, entry) in obj {
            out.push(json!({
                "id": id,
                "name": entry.get("name").cloned().unwrap_or(Value::Null),
            }));
        }
    }
    Value::from(out)
}


/// One mock-interface update tick: select the provider named by the
/// MOCK_NODE_SIGNAL setting, read a sample per seat, and apply it to the
/// node state.  Completed crossings during a running race register laps.
pub fn mock_update_tick(state: &SharedState) {
    // the in-memory setting is the truth: set_config switches the provider
    // instantly; the config file is only read once at startup

    let now = monotonic();
    let (racing_start, race_status) = {
        let race = state.race.lock().unwrap();
        (
            if race.race_status == RACE_STATUS_RACING {
                Some(race.start_time_monotonic)
            } else {
                None
            },
            race.race_status,
        )
    };

    let mut completed: Vec<usize> = Vec::new();

    // lock order: DB first (snapshot), then provider/mock locks.  Taking a
    // DB call while holding the mock lock deadlocks against the heartbeat
    // task, which takes the DB lock before the mock lock.
    let freq_active: Vec<bool> = db::with_db(state, |conn| {
        let profile_id = db::current_profile_id(conn);
        db::profile_frequencies(conn, profile_id)
            .iter()
            .map(|(_, _, f)| *f != 0)
            .collect()
    });

    // real hardware covers the leading node indices; the mock system
    // must not fight it for those seats
    let hw_node_count = state
        .hardware
        .lock()
        .unwrap()
        .as_ref()
        .map(|hw| hw.num_nodes())
        .unwrap_or(0);

    {
        let mut holder = state.mock_provider.lock().unwrap();
        let mut mock = state.mock.lock().unwrap();
        for (idx, node) in mock.iter_mut().enumerate() {
            if idx < hw_node_count {
                continue; // driven by the hardware update loop
            }
            let freq_active = freq_active.get(idx).copied().unwrap_or(false);
            if !freq_active {
                node.current_rssi = 0;
                node.crossing_flag = false;
                continue;
            }
            let sample = match holder.1.read(node, idx, now, &state.data_dir) {
                Some(s) => s,
                None => continue,
            };
            let was_crossing = node.crossing_flag;
            node.current_rssi = sample.rssi;
            node.crossing_flag = sample.cross_flag;
            // replay-style providers signal passes by lap_id increments
            let lap_id_advanced = sample.lap_id > node.lap_number;
            node.lap_number = sample.lap_id;
            node.node_peak_rssi = sample.node_peak_rssi;
            node.node_nadir_rssi = sample.node_nadir_rssi;
            node.pass_peak_rssi = sample.pass_peak_rssi;
            node.pass_nadir_rssi = sample.pass_nadir_rssi;
            node.loop_time = sample.loop_time;
            node.debug_pass_count += 1;
            // record the reading's peak/nadir history events
            // (process_history: none recorded once the race is DONE)
            if sample.history_flag && race_status != RACE_STATUS_DONE {
                let readtime = sample.read_time.unwrap_or(now);
                node.history_add_pn(
                    readtime,
                    sample.peak_rssi,
                    sample.peak_first_time.max(0) as u16,
                    sample.peak_last_time.max(0) as u16,
                    sample.nadir_rssi,
                    sample.nadir_first_time.max(0) as u16,
                    sample.nadir_last_time.max(0) as u16,
                );
            }
            if race_status == RACE_STATUS_READY {
                node.prune_history(now);
            }

            // a completed crossing (flag drop) or a provider lap_id
            // advance during a running race registers a lap
            if racing_start.is_some()
                && ((was_crossing && !sample.cross_flag) || lap_id_advanced)
            {
                completed.push(idx);
            }
        }
    }

    if !completed.is_empty() {
        for idx in completed {
            crate::race::register_lap_at(state, idx, now);
        }
    }
}

/// True when socket actions may proceed: no admin credentials configured
/// (auth disabled), or the connection carried valid basic auth.
fn socket_authed(socket: &SocketRef, state: &SharedState) -> bool {
    if state.admin_username.is_empty() && state.admin_password.is_empty() {
        return true;
    }
    socket
        .extensions
        .get::<bool>()
        .unwrap_or(false)
}

fn parse_basic_auth_ok(
    headers: axum::http::HeaderMap,
    state: &SharedState,
) -> bool {
    use base64::Engine;
    if state.admin_username.is_empty() && state.admin_password.is_empty() {
        return true;
    }
    let token = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Basic "))
        .unwrap_or("");
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(token)
        .ok()
        .and_then(|d| String::from_utf8(d).ok())
        .unwrap_or_default();
    let (user, pass) = decoded.split_once(':').unwrap_or(("", ""));
    user == state.admin_username && pass == state.admin_password
}

/// Broadcast helper for other modules (auto-adjust, cluster); accepts an
/// owned event name. Intended for the fixed event names used internally.
pub fn broadcast_payload(state: &SharedState, event: &str, payload: Value) {
    let leaked: &'static str = Box::leak(event.to_string().into_boxed_str());
    broadcast(state, leaked, payload);
}

/// Builds the node_tuning payload (emit_node_tuning).
pub fn build_node_tuning_payload(state: &SharedState) -> Value {
    db::with_db(state, |conn| {
        let mut ids = Vec::new();
        let mut names = Vec::new();
        let mut stmt = conn
            .prepare("SELECT id, name FROM profiles ORDER BY id")
            .unwrap();
        let mut rows = stmt.query([]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            ids.push(row.get::<_, i64>(0).unwrap());
            names.push(row.get::<_, String>(1).unwrap());
        }
        let current = db::current_profile_id(conn);
        let (name, description): (String, Option<String>) = conn
            .query_row(
                "SELECT name, description FROM profiles WHERE id = ?1",
                [current],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap_or(("Default".to_string(), None));
        json!({
            "profile_ids": ids,
            "profile_names": names,
            "current_profile": current,
            "profile_name": name,
            "profile_description": description,
        })
    })
}

/// Sets the current profile and applies its frequencies and levels
/// (on_set_profile in Python server.py).
fn handle_set_profile(state: &SharedState, profile_val: i64) -> bool {
    let applied = db::with_db(state, |conn| {
        let row: Option<String> = conn
            .query_row("SELECT name FROM profiles WHERE id = ?1", [profile_val], |r| r.get(0))
            .ok();
        if row.is_none() {
            tracing::warn!("Invalid set_profile value: {}", profile_val);
            return false;
        }
        db::set_option(conn, "currentProfile", &profile_val.to_string());
        let num_nodes = state.node_count();
        let freqs_json: String = conn
            .query_row("SELECT frequencies FROM profiles WHERE id = ?1", [profile_val], |r| r.get(0))
            .unwrap_or_else(|_| json!({"b": [], "c": [], "f": []}).to_string());
        let mut freqs: Value = serde_json::from_str(&freqs_json)
            .unwrap_or(json!({"b": [], "c": [], "f": []}));
        let enter_raw: Option<String> = conn
            .query_row("SELECT enter_ats FROM profiles WHERE id = ?1", [profile_val], |r| r.get(0))
            .ok();
        let exit_raw: Option<String> = conn
            .query_row("SELECT exit_ats FROM profiles WHERE id = ?1", [profile_val], |r| r.get(0))
            .ok();
        let mut more_nodes = false;
        for key in ["b", "c", "f"] {
            let arr = freqs.as_object_mut().unwrap().entry(key).or_insert(json!([]));
            while arr.as_array().map(|a| a.len()).unwrap_or(0) < num_nodes {
                arr.as_array_mut().unwrap().push(json!(0));
                more_nodes = true;
            }
        }
        let mut enter_ats = enter_raw
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .unwrap_or(json!({"v": []}));
        let enter_arr = enter_ats.as_object_mut().unwrap().entry("v").or_insert(json!([]));
        while enter_arr.as_array().map(|a| a.len()).unwrap_or(0) < num_nodes {
            enter_arr.as_array_mut().unwrap().push(json!(90));
            more_nodes = true;
        }
        let mut exit_ats = exit_raw
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .unwrap_or(json!({"v": []}));
        let exit_arr = exit_ats.as_object_mut().unwrap().entry("v").or_insert(json!([]));
        while exit_arr.as_array().map(|a| a.len()).unwrap_or(0) < num_nodes {
            exit_arr.as_array_mut().unwrap().push(json!(80));
            more_nodes = true;
        }
        if more_nodes {
            tracing::info!("Updating profile '{}' in DB to account for added nodes", profile_val);
            let _ = conn.execute(
                "UPDATE profiles SET frequencies = ?1, enter_ats = ?2, exit_ats = ?3 WHERE id = ?4",
                rusqlite::params![freqs.to_string(), enter_ats.to_string(), exit_ats.to_string(), profile_val],
            );
        }
        // push frequencies and levels to hardware
        if let Some(hw) = state.hardware.lock().unwrap().as_mut() {
            let f_arr = freqs.get("f").and_then(|v| v.as_array()).cloned().unwrap_or_default();
            for (i, v) in f_arr.iter().enumerate() {
                let f = v.as_i64().unwrap_or(0);
                if f > 0 && i < hw.num_nodes() && !hw.set_frequency(i, f as u16) {
                    tracing::warn!(
                        "Frequency {} not confirmed by node {}",
                        f,
                        i + 1
                    );
                }
            }
        }
        true
    });
    if !applied {
        return false;
    }
    // apply enter/exit levels per seat to hardware and rebroadcast state
    let count = state.node_count();
    for seat in 0..count {
        let (e, x) = crate::autoadjust::node_levels(state, seat);
        if let Some(hw) = state.hardware.lock().unwrap().as_mut() {
            hw.set_enter_at_level(seat, e);
            hw.set_exit_at_level(seat, x);
        }
    }
    broadcast(state, "node_tuning", build_node_tuning_payload(state));
    let levels = db::with_db(state, payloads::build_enter_exit_levels);
    broadcast(state, "enter_and_exit_at_levels", levels);
    let freq_payload = db::with_db(state, payloads::build_frequency_data);
    broadcast(state, "frequency_data", freq_payload);
    if let Some(cluster) = state.cluster.get() {
        cluster.resend_frequencies();
    }
    true
}

/// Band Scanner page socket events (server.py on_band_scan_*). The page joins
/// the `band_scanner` room on open; scan data and status are emitted there.
fn register_scanner_handlers(socket: &SocketRef, _state: SharedState) {
    socket.on(
        "band_scan_open",
        move |sock: SocketRef, ack: AckSender, data: TryData<Value>, s: State<SharedState>| async move {
            let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
            let value = data.0.unwrap_or(Value::Null);
            let paused = value.get("paused").and_then(|v| v.as_bool()).unwrap_or(false);
            let bands = value
                .get("bands")
                .and_then(|v| v.as_str())
                .filter(|b| !b.is_empty())
                .unwrap_or(crate::scan_frequencies::VIEW_BANDS);
            let freq = value.get("freq").and_then(|v| v.as_i64());
            let sid = sock.id.to_string();
            sock.join(crate::scanner::SOCKET_ROOM);
            state.scanner.open_viewer(&state, &sid, paused, bands, freq);
            let _ = ack.send(&state.scanner.get_status(&state));
        },
    );

    socket.on(
        "band_scan_pause",
        move |sock: SocketRef, data: TryData<Value>, s: State<SharedState>| async move {
            let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
            let value = data.0.unwrap_or(Value::Null);
            let paused = value.get("paused").and_then(|v| v.as_bool()).unwrap_or(false);
            state.scanner.set_paused(&sock.id.to_string(), paused);
        },
    );

    socket.on(
        "band_scan_bands",
        move |sock: SocketRef, data: TryData<Value>, s: State<SharedState>| async move {
            let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
            let value = data.0.unwrap_or(Value::Null);
            let bands = value.get("bands").and_then(|v| v.as_str()).unwrap_or("");
            let freq = value.get("freq").and_then(|v| v.as_i64());
            state.scanner.set_bands(&sock.id.to_string(), bands, freq);
        },
    );

    socket.on(
        "band_scan_sample_mode",
        move |sock: SocketRef, data: TryData<Value>, s: State<SharedState>| async move {
            let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
            let value = data.0.unwrap_or(Value::Null);
            let mode = value.get("mode").and_then(|v| v.as_str());
            state.scanner.set_sample_mode(&state, mode);
        },
    );

    socket.on(
        "band_scan_node",
        move |sock: SocketRef, data: TryData<Value>, s: State<SharedState>| async move {
            let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
            let value = data.0.unwrap_or(Value::Null);
            let node = value.get("node").and_then(|v| v.as_i64());
            state.scanner.select_node(&state, node);
        },
    );

    socket.on(
        "band_scan_port",
        move |sock: SocketRef, ack: AckSender, data: TryData<Value>, s: State<SharedState>| async move {
            let state = s.0.clone();
            if !socket_authed(&sock, &state) { return; }
            let value = data.0.unwrap_or(Value::Null);
            let port = value
                .get("port")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if !port.is_empty() {
                // a port in use by the timer cannot be used for scanning
                let mut used: Vec<String> = Vec::new();
                if let Some(list) = read_config_item(&state, "GENERAL", "SERIAL_PORTS").as_array() {
                    used.extend(list.iter().filter_map(|v| v.as_str().map(|s| s.to_string())));
                }
                if let Some(led) = read_config_item(&state, "LED", "SERIAL_CTRLR_PORT").as_str() {
                    used.push(led.to_string());
                }
                if let Some(hw) = state.hardware.lock().unwrap().as_ref() {
                    used.extend(hw.port_names.iter().cloned());
                }
                let key = crate::scanner::BandScanner::norm_key(&port);
                if used.iter().any(|u| crate::scanner::BandScanner::norm_key(u) == key) {
                    let _ = ack.send(&json!({
                        "error": format!("Serial port {} is in use by the timer", port)
                    }));
                    return;
                }
            }
            // set_port opens the port: keep the blocking serial I/O off the runtime
            let set_state = state.clone();
            let port_for_task = port.clone();
            let result = tokio::task::spawn_blocking(move || {
                let p = if port_for_task.is_empty() {
                    None
                } else {
                    Some(port_for_task.as_str())
                };
                set_state.scanner.set_port(&set_state, p)
            })
            .await
            .unwrap_or_else(|e| Err(format!("port selection failed: {}", e)));
            let error = result
                .err()
                .map(|_| format!("Unable to connect to a node on serial port {}", port));
            let _ = ack.send(&json!({"error": error}));
        },
    );
}

/// Ports the timer has open for nodes, as {port: connected} (the firmware
/// update flow only lists them; no network ports are supported here).
fn open_serial_port_map(state: &SharedState) -> std::collections::HashMap<String, bool> {
    let hw = state.hardware.lock().unwrap();
    hw.as_ref()
        .map(|hw| hw.nodes.iter().map(|n| (n.port.clone(), true)).collect())
        .unwrap_or_default()
}

/// Selects the given serial port for node firmware update if a node board
/// (ESP32 or S32_BPill) is validated there (server.py on_select_fwupd_port).
/// Returns (ok, type, message) as the handler's reply.
fn select_fwupd_port_impl(state: &SharedState, port: &str) -> Value {
    let port_key = crate::serial_ports::norm_key(port);
    // port already open for nodes: use the node there
    {
        let hw = state.hardware.lock().unwrap();
        if let Some(iface) = hw.as_ref() {
            for node in &iface.nodes {
                if crate::serial_ports::norm_key(&node.port) == port_key {
                    let Some(fw_type) = crate::fwupd::fwupd_type_for_node(node) else {
                        tracing::info!(
                            "Node on serial port '{}' (type={}) is not a node board that can be flash-updated",
                            port,
                            node.firmware_proctype
                        );
                        return json!({"ok": false});
                    };
                    crate::fwupd::set_port(state, Some(node.port.as_str()));
                    crate::fwupd::set_selection(
                        state,
                        &node.port,
                        fw_type,
                        Some(&node.firmware_version),
                        Some(&node.firmware_proctype),
                    );
                    tracing::info!(
                        "Serial port '{}' selected for node firmware update ({}, open node)",
                        port,
                        fw_type
                    );
                    return json!({"ok": true, "type": fw_type});
                }
            }
        }
    }
    // port not open: attempt connection to a node there, then close the port
    state.scanner.release_ports(state, &[port.to_string()]);
    if let Some(msg) = crate::fwupd::port_access_denied_msg(port) {
        tracing::warn!("{}", msg);
        return json!({"ok": false, "message": msg});
    }
    let probe_port = port.to_string();
    let found = crate::serial::discover_nodes(std::slice::from_ref(&probe_port), None);
    let found_node = found.into_iter().next(); // dropped below: closes the port
    let (fw_type, version, proctype) = match found_node {
        Some(ref node) => match crate::fwupd::fwupd_type_for_node(node) {
            Some(t) => (
                t,
                Some(node.firmware_version.clone()),
                Some(node.firmware_proctype.clone()),
            ),
            None => {
                tracing::info!(
                    "Unable to connect to or validate node board on serial port '{}' (type={}); no port selected",
                    port,
                    node.firmware_proctype
                );
                return json!({"ok": false});
            }
        },
        None => {
            if crate::fwupd::is_module_port(port) {
                // ESP32 module without timer firmware
                (crate::fwupd::FWUPD_TYPE_ESP32, None, None)
            } else {
                tracing::info!(
                    "Unable to connect to or validate node board on serial port '{}'; no port selected",
                    port
                );
                return json!({"ok": false});
            }
        }
    };
    drop(found_node);
    crate::fwupd::set_port(state, Some(port));
    crate::fwupd::set_selection(
        state,
        port,
        fw_type,
        version.as_deref(),
        proctype.as_deref(),
    );
    tracing::info!(
        "Serial port '{}' selected for node firmware update ({}{})",
        port,
        fw_type,
        version
            .as_deref()
            .map(|v| format!(", version={}", v))
            .unwrap_or_default()
    );
    json!({"ok": true, "type": fw_type})
}

/// S32_BPill node firmware update (server.py do_bpillfw_update, non-ESP32 path).
fn do_s32_bpill_update(state: &SharedState, src: &str) {
    let port_str = crate::fwupd::port_name(state);
    let msg = format!(
        "Performing S32_BPill update, port='{}', file: {}",
        port_str.as_deref().unwrap_or("None"),
        src
    );
    tracing::info!("{}", msg);
    broadcast(state, "upd_messages_init", json!(format!("{}\n", msg)));
    state
        .bg_paused
        .store(true, std::sync::atomic::Ordering::Relaxed);
    std::thread::sleep(std::time::Duration::from_millis(100));
    let log = |m: &str| {
        broadcast(state, "upd_messages_append", json!(m));
        tracing::info!("{}", m);
    };
    let mut success = false;
    let attempt: Result<(), String> = (|| {
        let Some(port) = port_str.clone() else {
            return Err("no serial port selected for update".to_string());
        };
        crate::fwupd::configure_fwupd_port_if_none(state, &port);
        // a node board on a port already open for nodes is sent the jump command
        let open_node = {
            let hw = state.hardware.lock().unwrap();
            hw.as_ref().and_then(|iface| {
                iface
                    .nodes
                    .iter()
                    .find(|n| {
                        crate::serial_ports::norm_key(&n.port) == crate::serial_ports::norm_key(&port)
                    })
                    .cloned()
            })
        };
        if let Some(node) = &open_node {
            log(&format!("Jumping node {} to bootloader", node.node_index + 1));
            if !node.jump_to_bootloader() {
                tracing::warn!("JUMP_TO_BOOTLOADER not ACKed; attempting bootloader sync anyway");
            }
            std::thread::sleep(std::time::Duration::from_millis(600));
        }
        crate::fwupd::close_fwupd_serial_port(state);
        crate::fwupdate::flash_stm32_port(&port, src, &log)
    })();
    match attempt {
        Ok(()) => success = true,
        Err(e) => {
            tracing::error!("Error in 'do_bpillfw_update()': {}", e);
            log(&format!("Error: {}", e));
        }
    }
    let result_msg = format!("Node update {}", if success { "succeeded" } else { "failed" });
    tracing::info!("{}", result_msg);
    broadcast(
        state,
        "upd_messages_append",
        json!(format!("\nNode update {}", if success { "succeeded" } else { "failed" })),
    );
    std::thread::sleep(std::time::Duration::from_millis(200));
    state
        .restart_required
        .store(true, std::sync::atomic::Ordering::Relaxed);
    broadcast(state, "upd_messages_finish", json!({"restart": true}));
}

/// Firmware-update flow socket events (server.py on_list_serial_ports /
/// on_get_serial_port_status / on_select_fwupd_port / on_setup_esp32_fwupd_port /
/// check_bpillfw_file / do_bpillfw_update).
fn register_fwupd_handlers(socket: SocketRef, _state: SharedState) {
    socket.on(
        "list_serial_ports",
        move |sock: SocketRef, ack: AckSender, s: State<SharedState>| async move {
            let state = s.0.clone();
            if !socket_authed(&sock, &state) {
                return;
            }
            let mut configured = crate::fwupd::configured_serial_ports(&state);
            let led_port = read_config_item(&state, "LED", "SERIAL_CTRLR_PORT");
            if let Some(p) = led_port.as_str() {
                if !p.trim().is_empty() {
                    configured.push(p.to_string());
                }
            }
            let open_ports = open_serial_port_map(&state);
            let result = tokio::task::spawn_blocking(move || {
                crate::serial_ports::list_serial_ports(&configured, &open_ports)
            })
            .await
            .unwrap_or_else(|_| json!({"pyserial": false, "ports": [], "configured_missing": []}));
            let _ = ack.send(&result);
        },
    );

    socket.on(
        "get_serial_port_status",
        move |sock: SocketRef, ack: AckSender, s: State<SharedState>| async move {
            let state = s.0.clone();
            if !socket_authed(&sock, &state) {
                return;
            }
            let configured = crate::fwupd::configured_serial_ports(&state);
            let mut result = serde_json::Map::new();
            {
                let hw = state.hardware.lock().unwrap();
                for port in configured {
                    let key = crate::serial_ports::norm_key(&port);
                    let mut seats: Vec<usize> = Vec::new();
                    let mut responding = true;
                    let mut found = false;
                    if let Some(iface) = hw.as_ref() {
                        for (idx, node) in iface.nodes.iter().enumerate() {
                            if crate::serial_ports::norm_key(&node.port) == key {
                                found = true;
                                seats.push(idx + 1);
                                if iface.read_fail_streak.get(idx).copied().unwrap_or(0) >= 10 {
                                    responding = false;
                                }
                            }
                        }
                    }
                    if !found {
                        result.insert(port, json!({"state": "not_connected", "nodes": []}));
                    } else if responding {
                        result.insert(port, json!({"state": "connected", "nodes": seats}));
                    } else {
                        result.insert(port, json!({"state": "not_responding", "nodes": seats}));
                    }
                }
            }
            let _ = ack.send(&Value::Object(result));
        },
    );

    socket.on(
        "select_fwupd_port",
        move |sock: SocketRef, ack: AckSender, data: TryData<Value>, s: State<SharedState>| async move {
            let state = s.0.clone();
            if !socket_authed(&sock, &state) {
                return;
            }
            let value = data.0.unwrap_or(Value::Null);
            let port = value
                .get("port")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let reply = if port.is_empty() {
                json!({"ok": false})
            } else {
                tokio::task::spawn_blocking(move || select_fwupd_port_impl(&state, &port))
                    .await
                    .unwrap_or_else(|_| json!({"ok": false}))
            };
            let _ = ack.send(&reply);
        },
    );

    socket.on(
        "setup_esp32_fwupd_port",
        move |sock: SocketRef, ack: AckSender, data: TryData<Value>, s: State<SharedState>| async move {
            let state = s.0.clone();
            if !socket_authed(&sock, &state) {
                return;
            }
            let value = data.0.unwrap_or(Value::Null);
            let port = value
                .get("port")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let reply = tokio::task::spawn_blocking(move || {
                if port.is_empty() || !crate::fwupd::is_module_port(&port) {
                    tracing::info!(
                        "Serial port '{}' not set up for ESP32 firmware update, as no ESP32 module found there",
                        port
                    );
                    return json!({"ok": false});
                }
                if let Some(msg) = crate::fwupd::port_access_denied_msg(&port) {
                    tracing::warn!("{}", msg);
                    return json!({"ok": false, "message": msg});
                }
                let race_status = state.race.lock().unwrap().race_status;
                if race_status != RACE_STATUS_READY {
                    return json!({"ok": false, "rejected": "race"});
                }
                state.scanner.release_ports(&state, &[port.clone()]);
                let mut serial_ports = crate::fwupd::configured_serial_ports(&state);
                if !serial_ports.iter().any(|p| p == &port) {
                    serial_ports.push(port.clone());
                    crate::fwupd::set_configured_serial_ports(&state, &serial_ports);
                    state.actions_engine.load(&state.data_dir);
                }
                crate::fwupd::set_port(&state, Some(&port));
                crate::fwupd::set_selection(&state, &port, crate::fwupd::FWUPD_TYPE_ESP32, None, None);
                tracing::info!(
                    "Serial port '{}' added and selected for ESP32 node firmware update",
                    port
                );
                json!({"ok": true})
            })
            .await
            .unwrap_or_else(|_| json!({"ok": false}));
            let _ = ack.send(&reply);
        },
    );

    socket.on(
        "check_bpillfw_file",
        move |sock: SocketRef, data: TryData<Value>, s: State<SharedState>| async move {
            let state = s.0.clone();
            if !socket_authed(&sock, &state) {
                return;
            }
            let value = data.0.unwrap_or(Value::Null);
            let file = value
                .get("src_file_str")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            // reading the file (or a URL) and probing ports is blocking I/O
            tokio::task::spawn_blocking(move || crate::fwupd::check_bpillfw_file(&state, &file))
                .await
                .ok();
        },
    );

    socket.on(
        "do_bpillfw_update",
        move |sock: SocketRef, data: TryData<Value>, s: State<SharedState>| async move {
            let state = s.0.clone();
            if !socket_authed(&sock, &state) {
                return;
            }
            let value = data.0.unwrap_or(Value::Null);
            let src_str = value
                .get("src_file_str")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if src_str.is_empty() {
                tracing::info!("Node update not started, as no firmware file was specified");
                return;
            }
            let install_esptool = value
                .get("install_esptool")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            tokio::task::spawn_blocking(move || {
                if crate::fwupd::handles_src(&state, &src_str) {
                    crate::fwupd::run_update(&state, &src_str, install_esptool);
                    return;
                }
                if let Some(port) = crate::fwupd::port_name(&state) {
                    if crate::fwupd::fwupd_port_str(&state).is_none() {
                        tracing::info!(
                            "Node update not started, as serial port '{}' is not present",
                            port
                        );
                        return;
                    }
                }
                do_s32_bpill_update(&state, &src_str);
            })
            .await
            .ok();
        },
    );
}
