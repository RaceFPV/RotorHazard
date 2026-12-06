//! Race lifecycle: staging, start, lap registration, stop, save, discard.
//! Mirrors RHRace semantics that the protocol tests characterize.

use crate::db;
use crate::payloads;
use crate::state::*;
use serde_json::json;
use socketioxide::SocketIo;

fn emit_to_all(io: &SocketIo, event: &'static str, payload: serde_json::Value) {
    if let Some(ns) = io.of("/") {
        tokio::spawn(async move {
            if let Err(e) = ns.emit(event, &payload).await {
                tracing::warn!("broadcast {} failed: {:?}", event, e);
            }
        });
    }
}

fn broadcast(state: &SharedState, event: &'static str, payload: serde_json::Value) {
    emit_to_all(state.io.get().expect("io initialized"), event, payload);
}

fn emit_race_status(state: &SharedState) {
    let payload = db::with_db(state, |conn| {
        let race = state.race.lock().unwrap();
        payloads::build_race_status(conn, &race)
    });
    broadcast(&state, "race_status", payload);
}

/// Stages a race on the current heat: emits STAGING, then schedules the
/// start (staging tones + random delay) as a background task.
pub fn stage_race(state: &SharedState) {
    // read format params first (DB lock only), then lock race
    let format_id = {
        let mut race = state.race.lock().unwrap();
        // Python RHRace.stage(): a DONE race with no laps is cleared to READY
        // and restarted directly. Refusing there left the operator unable to
        // start a new race after stopping a practice run.
        if race.race_status == RACE_STATUS_DONE
            && race.node_laps.iter().all(|laps| laps.is_empty())
        {
            race.clear_laps();
            race.race_status = RACE_STATUS_READY;
        }
        if race.race_status != RACE_STATUS_READY {
            // Python's on_stage_race re-emits race_status when race.stage()
            // refuses, so the page resyncs instead of sitting in a dead state
            // (after a stop the operator has to save or discard first).
            drop(race);
            emit_race_status(state);
            return;
        }
        race.format_id
    };
    let tones = db::with_db(state, |conn| {
        conn.query_row(
            "SELECT staging_fixed_tones FROM race_format WHERE id = ?1",
            [format_id],
            |row| row.get::<_, i64>(0),
        )
        .unwrap_or(3)
    });
    let delay_ms = db::with_db(state, |conn| {
        let (lo, hi) = conn
            .query_row(
                "SELECT start_delay_min_ms, start_delay_max_ms FROM race_format WHERE id = ?1",
                [format_id],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
            .unwrap_or((500, 3500));
        if hi > lo {
            lo + (fake_rand() % (hi - lo) as u64) as i64
        } else {
            lo
        }
    });
    let (stage_time, start_time) = {
        let mut race = state.race.lock().unwrap();
        if race.race_status != RACE_STATUS_READY {
            return;
        }
        // Python clears the previous race before it enters STAGING
        race.clear_laps();
        race.race_status = RACE_STATUS_STAGING;
        // Python: stage_time_monotonic = monotonic() + stage_signal_leadtime,
        // start_time_monotonic = that + the staging delay. The pages anchor
        // their timer to these; sending 0 made the clock run from monotonic
        // zero and print an absurd elapsed time.
        let now = monotonic();
        race.stage_time_monotonic = now + tones as f64;
        race.start_time_monotonic = race.stage_time_monotonic + delay_ms as f64 / 1000.0;
        (race.stage_time_monotonic, race.start_time_monotonic)
    };

    let (unlimited_time, race_time_sec) = db::with_db(state, |conn| {
        conn.query_row(
            "SELECT race_mode, race_time_sec FROM race_format WHERE id = ?1",
            [format_id],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )
        .unwrap_or((0, 120))
    });
    let heat_id = state.race.lock().unwrap().current_heat;

    emit_race_status(state);
    // Python: emit_race_stage -> stage_ready with the staging timing the page
    // needs to play the start tones. The page computes pi_*_at_s * 1000; a
    // missing field became NaN and froze the race clock at NaN:NaN.
    broadcast(
        state,
        "stage_ready",
        json!({
            "hide_stage_timer": delay_ms > 0,
            "pi_staging_at_s": stage_time,
            "server_staging_epoch_ms": epoch_millis_at(stage_time),
            "staging_tones": tones,
            "pi_starts_at_s": start_time,
            "server_start_epoch_ms": epoch_millis_at(start_time),
            "unlimited_time": unlimited_time,
            "race_time_sec": race_time_sec,
            "color": "#ff8000",
            "heat_id": heat_id,
            "race_node_colors": payloads::seat_colors(state),
            "staging_fixed_tones": tones,
        }),
    );
    // Python blanks the run page's lap list and leaderboard when staging starts
    {
        let payload = db::with_db(state, |conn| {
            let race = state.race.lock().unwrap();
            payloads::build_current_laps(conn, &race)
        });
        broadcast(state, "current_laps", payload);
    }
    broadcast(
        state,
        "leaderboard",
        crate::socket::build_current_leaderboard_for(state),
    );
    state.actions_engine.do_actions(state, "raceStage", &json!({}));
    crate::socket::emit_plugin_event(state, "raceStage", &json!({}));
    state.vrx_manager.do_race_stage(&json!({}));
    // LED staging effect with the staging-tone timing (stagingTrigger args)
    state.led_manager.trigger(
        "raceStage",
        &json!({
            "pi_staging_at_s": monotonic() + tones as f64,
            "pi_starts_at_s": monotonic() + tones as f64 + delay_ms as f64 / 1000.0,
            "staging_tones": tones,
        }),
    );

    let state = state.clone();
    // staging tones ring at 1-second intervals, then a blocking wait to start
    let start_after_ms = (tones as u64 * 1000) + delay_ms as u64;
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(start_after_ms)).await;
        let race = state.race.clone();
        let mut race = race.lock().unwrap();
        if race.race_status != RACE_STATUS_STAGING {
            return; // race was cancelled or reset while staging
        }
        race.start_time_monotonic = monotonic();
        race.start_time_epoch_ms = epoch_millis_now();
        race.start_time_formatted = now_formatted_str();
        race.race_status = RACE_STATUS_RACING;
        for laps in &mut race.node_laps {
            laps.clear();
        }
        drop(race);
        // clear race history on every node (RHRace race-start tasks:
        // history accumulates only for the current race)
        {
            let mut mock = state.mock.lock().unwrap();
            for m in mock.iter_mut() {
                m.history_values.clear();
                m.history_times.clear();
            }
        }
        // clear any stuck crossing flags on real hardware (Python sends
        // FORCE_END_CROSSING when a race starts)
        if let Some(hw) = state.hardware.lock().unwrap().as_ref() {
            for i in 0..hw.num_nodes() {
                hw.force_end_crossing(i);
            }
        }
        emit_race_status(&state);
        state.led_manager.trigger("raceStart", &json!({}));
        state.led_manager.trigger_idle(RACE_STATUS_RACING);
        state.vrx_manager.do_race_start(&json!({}));
        state.actions_engine.do_actions(&state, "raceStart", &json!({}));
        crate::socket::emit_plugin_event(&state, "raceStart", &json!({}));
        if let Some(cluster) = state.cluster.get() {
            cluster.do_cluster_race_start();
            cluster.emit("stage_race", json!({}));
            cluster.emit_event_trigger("raceStart", &json!({}));
        }
    });

}

/// Stages a race commanded by a cluster primary in mirror mode: the
/// start fires at the primary's start instant, corrected by the
/// secondary's clock offset (race.stage with secondary_format in
/// Python).
pub fn stage_race_external(state: &SharedState, args: &serde_json::Value) {
    let start_epoch_ms = args
        .get("start_time_epoch_ms")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    if start_epoch_ms <= 0.0 {
        return; // no start instant known; ignore
    }
    let correction_ms = args.get("correction_ms").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let target_epoch_ms = start_epoch_ms - correction_ms;
    let now_epoch_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as f64)
        .unwrap_or(0.0);
    // RHRace.stage: if the assigned start has already passed by the time this
    // timer is ready (e.g. a mirror with many nodes), the assignment is not
    // used; the mirror starts as soon as it can and logs the divergence.
    let delta_ms = target_epoch_ms - now_epoch_ms;
    if delta_ms <= 0.0 {
        tracing::warn!(
            "Assigned race start not used, as it passed {:.0} ms ago (correction={} ms); using this timer's own staging",
            -delta_ms,
            correction_ms
        );
    }
    // delay until the primary's start instant arrives locally (or 0 if passed)
    let delay_ms = delta_ms.max(0.0);

    {
        let mut race = state.race.lock().unwrap();
        if race.race_status != RACE_STATUS_READY {
            return;
        }
        race.race_status = RACE_STATUS_STAGING;
    }
    emit_race_status(state);

    let state = state.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(delay_ms as u64)).await;
        let mut race = state.race.lock().unwrap();
        if race.race_status != RACE_STATUS_STAGING {
            return;
        }
        race.start_time_monotonic = monotonic();
        race.start_time_epoch_ms = epoch_millis_now();
        race.start_time_formatted = now_formatted_str();
        race.race_status = RACE_STATUS_RACING;
        for laps in &mut race.node_laps {
            laps.clear();
        }
        drop(race);
        {
            let mut mock = state.mock.lock().unwrap();
            for m in mock.iter_mut() {
                m.history_values.clear();
                m.history_times.clear();
            }
        }
        emit_race_status(&state);
        state.led_manager.trigger("raceStart", &json!({}));
        state.led_manager.trigger_idle(RACE_STATUS_RACING);
        state.vrx_manager.do_race_start(&json!({}));
    });
}

/// Simulates a lap crossing on the given node (mock-node debug path).
pub fn simulate_lap(state: &SharedState, node_index: usize) {
    register_lap_at(state, node_index, monotonic());
}

/// Registers a lap on the given node at the given monotonic time, if the
/// race is running (the shared crossing-to-lap path).
/// Pilot fields the announcer needs (Python: emit_phonetic_data reads the
/// pilot row: phonetic callsign, callsign, team).
fn pilot_voice(conn: &rusqlite::Connection, pilot_id: Option<i64>) -> (Option<String>, Option<String>, Option<String>) {
    let Some(pid) = pilot_id else {
        return (None, None, None);
    };
    conn.query_row(
        "SELECT callsign, phonetic, team FROM pilot WHERE id = ?1",
        [pid],
        |row| {
            Ok((
                row.get::<_, String>(0).ok(),
                row.get::<_, Option<String>>(1).ok().flatten(),
                row.get::<_, Option<String>>(2).ok().flatten(),
            ))
        },
    )
    .map(|(callsign, phonetic, team)| {
        let spoken = phonetic
            .filter(|p| !p.trim().is_empty())
            .or_else(|| callsign.clone());
        (callsign, spoken, team)
    })
    .unwrap_or((None, None, None))
}

/// Announcer lap call (Python: emit_phonetic_data).
fn emit_phonetic_lap(
    state: &SharedState,
    node_index: usize,
    pilot_id: Option<i64>,
    lap_number: i64,
    lap_time: f64,
    leader_flag: bool,
    node_finished: bool,
) {
    let (callsign, spoken, team) = db::with_db(state, |conn| pilot_voice(conn, pilot_id));
    let payload = json!({
        "lap": lap_number,
        "raw_time": lap_time,
        "phonetic": crate::results::phonetic_time_str(lap_time),
        "team_phonetic": team,
        "team_short_phonetic": serde_json::Value::Null,
        "leader_flag": leader_flag,
        "node_finished": node_finished,
        "pilot": spoken,
        "callsign": callsign,
        "pilot_id": pilot_id,
    });
    broadcast(state, "phonetic_data", payload);
    let _ = node_index;
}

/// Announcer leader change (Python: emit_phonetic_leader).
fn emit_phonetic_leader(state: &SharedState, pilot_id: Option<i64>) {
    let (callsign, spoken, _team) = db::with_db(state, |conn| pilot_voice(conn, pilot_id));
    broadcast(
        state,
        "phonetic_leader",
        json!({"pilot": spoken, "callsign": callsign, "pilot_id": pilot_id}),
    );
}

pub fn register_lap_at(state: &SharedState, node_index: usize, now: f64) {
    let mut race = state.race.lock().unwrap();
    if race.race_status != RACE_STATUS_RACING {
        return;
    }
    if now < race.start_time_monotonic {
        return; // crossing before race start is rejected
    }
    let start = race.start_time_monotonic;
    if let Some(laps) = race.node_laps.get_mut(node_index) {
        // lap_time_stamp is milliseconds since race start (Python convention)
        let stamp = (now - start) * 1000.0;
        let lap_time = match laps.iter().rev().find(|l| !l.deleted) {
            Some(prev) => stamp - prev.lap_time_stamp,
            None => stamp,
        };
        laps.push(Lap {
            lap_time_stamp: stamp,
            lap_time,
            source: 1, // real-time source
            deleted: false,
            peak_rssi: None,
        });
    }
    // announcer facts, read before the race lock is dropped
    let lap_number = race
        .node_laps
        .get(node_index)
        .map(|laps| laps.iter().filter(|l| !l.deleted).count() as i64)
        .unwrap_or(0);
    let lap_time_value = race
        .node_laps
        .get(node_index)
        .and_then(|laps| laps.last())
        .map(|l| l.lap_time)
        .unwrap_or(0.0);
    let pilot_for_call = race.node_pilots.get(node_index).copied().flatten();
    // leader before/after this lap, by completed laps (ties keep the earlier
    // seat, which is what the reference timer does)
    let leader_before = leader_seat(&race);
    let leader_after = {
        let mut best: Option<(usize, i64)> = None;
        for (seat, laps) in race.node_laps.iter().enumerate() {
            let count = laps.iter().filter(|l| !l.deleted).count() as i64;
            if count == 0 {
                continue;
            }
            match best {
                Some((_, best_count)) if count <= best_count => {}
                _ => best = Some((seat, count)),
            }
        }
        best.map(|(seat, _)| seat)
    };
    drop(race);

    let node_data = payloads::build_node_data_live(state);
    broadcast(&state, "node_data", node_data);
    let laps_payload = db::with_db(state, |conn| {
        let race = state.race.lock().unwrap();
        payloads::build_current_laps(conn, &race)
    });
    broadcast(&state, "current_laps", laps_payload);
    state.led_manager.trigger("raceLapRecorded", &json!({"node_index": node_index}));
    state.vrx_manager.do_race_lap_recorded(&json!({"node_index": node_index}));
    // Plugins (RHAPI) read frequency, peak_rssi and the lap object itself
    // from the raceLapRecorded args; Python passes the same shape.
    let (pilot_id, heat_id, lap) = {
        let race = state.race.lock().unwrap();
        (
            race.node_pilots.get(node_index).copied().flatten(),
            race.current_heat,
            race.node_laps
                .get(node_index)
                .and_then(|laps| laps.last())
                .cloned(),
        )
    };
    // profile_frequencies yields (band, channel, frequency) per seat.
    let frequency = db::with_db(state, |conn| {
        let profile_id = db::current_profile_id(conn);
        db::profile_frequencies(conn, profile_id)
            .get(node_index)
            .map(|entry| entry.2)
            .unwrap_or(0)
    });
    let lap_json = match &lap {
        Some(lap) => json!({
            "lap_time_stamp": lap.lap_time_stamp,
            "lap_time": lap.lap_time,
            "lap_time_stamp_ms": lap.lap_time_stamp,
            "source": lap.source,
            "deleted": lap.deleted,
            "peak_rssi": lap.peak_rssi,
        }),
        None => serde_json::Value::Null,
    };
    let args = json!({
        "node_index": node_index,
        "pilot_id": pilot_id,
        "heat_id": heat_id,
        "frequency": frequency,
        "peak_rssi": lap.as_ref().and_then(|l| l.peak_rssi).unwrap_or(0),
        "lap": lap_json,
    });
    state.actions_engine.do_actions(state, "raceLapRecorded", &args);
    crate::socket::emit_plugin_event(state, "raceLapRecorded", &args);

    // Announcer callouts (Python emits these from the lap path)
    let became_leader = leader_after == Some(node_index) && leader_before != Some(node_index);
    if lap_number == 1 {
        // first crossing for this seat (Python: emit_first_pass_registered)
        broadcast(state, "first_pass_registered", json!({"node_index": node_index}));
        // a seat that has crossed is now flagged as crossing on the run page
        broadcast(
            state,
            "node_crossing_change",
            json!({"node_index": node_index, "crossing_flag": true}),
        );
    }
    emit_phonetic_lap(
        state,
        node_index,
        pilot_for_call,
        lap_number,
        lap_time_value,
        became_leader,
        false,
    );
    if became_leader {
        emit_phonetic_leader(state, pilot_for_call);
    }
}

/// The seat with the most completed laps, if anyone has completed one.
fn leader_seat(race: &crate::state::RaceState) -> Option<usize> {
    let mut best: Option<(usize, i64)> = None;
    for (seat, laps) in race.node_laps.iter().enumerate() {
        let count = laps.iter().filter(|l| !l.deleted).count() as i64;
        if count == 0 {
            continue;
        }
        match best {
            Some((_, best_count)) if count <= best_count => {}
            _ => best = Some((seat, count)),
        }
    }
    best.map(|(seat, _)| seat)
}

/// Stops the race (registers no more laps) and moves to DONE.
pub fn stop_race(state: &SharedState) {
    // Python do_stop_race_actions: stopping during staging cancels the start
    // and returns to READY; only a running race goes to DONE. Leaving STAGING
    // in place let the pending start task fire after the operator stopped it.
    enum StopKind { Racing, Staging, Idle }
    let kind = {
        let mut race = state.race.lock().unwrap();
        match race.race_status {
            RACE_STATUS_RACING => {
                race.end_time_monotonic = monotonic();
                race.race_status = RACE_STATUS_DONE;
                StopKind::Racing
            }
            RACE_STATUS_STAGING => {
                race.race_status = RACE_STATUS_READY;
                race.clear_laps();
                StopKind::Staging
            }
            _ => StopKind::Idle,
        }
    };
    if matches!(kind, StopKind::Idle) {
        return;
    }
    emit_race_status(state);
    // Python: emit_race_stop -> stop_timer (the page stops its timer display)
    broadcast(state, "stop_timer", serde_json::Value::Null);
    match kind {
        StopKind::Racing => {
            state.led_manager.trigger("raceStop", &json!({}));
            state.led_manager.trigger_idle(RACE_STATUS_DONE);
            state.vrx_manager.do_race_stop(&json!({}));
            state.actions_engine.do_actions(state, "raceStop", &json!({}));
            crate::socket::emit_plugin_event(state, "raceStop", &json!({}));
            if let Some(cluster) = state.cluster.get() {
                cluster.do_cluster_race_stop();
                cluster.emit("stop_race", json!({}));
                cluster.emit_event_trigger("raceStop", &json!({}));
            }
        }
        StopKind::Staging => {
            // Python triggers LAPS_CLEAR and RACE_ABORT when staging is stopped
            state.led_manager.trigger("lapsClear", &json!({}));
            state.led_manager.trigger_idle(RACE_STATUS_READY);
            state.vrx_manager.do_laps_clear(&json!({}));
            state.actions_engine.do_actions(state, "lapsClear", &json!({}));
            crate::socket::emit_plugin_event(state, "lapsClear", &json!({}));
            if let Some(cluster) = state.cluster.get() {
                cluster.emit("stop_race", json!({}));
            }
        }
        StopKind::Idle => {}
    }
}

/// Saves the current race to the database and returns to READY.
pub fn save_laps(state: &SharedState) -> bool {
    // Python RHRace.save(): a running race is stopped with doSave=True before
    // the save happens, so the Save button works mid-race. Refusing unless
    // DONE made both Save and Clear look dead until the operator stopped.
    let status = state.race.lock().unwrap().race_status;
    if status == RACE_STATUS_RACING {
        stop_race(state);
    } else if status == RACE_STATUS_STAGING {
        stop_race(state); // cancels back to READY; there is nothing to save
        return false;
    }
    // snapshot race data first, then release the race lock before DB work
    let snapshot = {
        let race = state.race.lock().unwrap();
        if race.race_status != RACE_STATUS_DONE {
            return false;
        }
        if race.current_heat.is_none() {
            // Python: do_save_actions with heat_id NONE goes to
            // discard_laps(saved=True) -- clearing to READY. Refusing left the
            // race stuck in DONE with no way back to staging but discard.
            drop(race);
            discard_laps(state);
            return false;
        }
        Some((
            race.current_heat.unwrap(),
            race.format_id,
            race.start_time_monotonic,
            race.start_time_formatted.clone(),
            race.node_laps.clone(),
            race.node_pilots.clone(),
        ))
    };
    let Some((heat_id, format_id, start_ms, start_formatted, laps_snap, pilots_snap)) = snapshot
    else {
        return false;
    };
    let saved = {
        let _ = &laps_snap;

        db::with_db(state, |conn| {
            let max_round = db::max_round(conn, heat_id);
            let class_id: Option<i64> = conn
                .query_row("SELECT class_id FROM heat WHERE id = ?1", [heat_id], |row| row.get(0))
                .ok()
                .flatten();
            conn.execute(
                "INSERT INTO saved_race_meta (round_id, heat_id, class_id, format_id, start_time,
                                             start_time_formatted, results, \"cacheStatus\")
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7)",
                rusqlite::params![
                    max_round + 1,
                    heat_id,
                    class_id,
                    format_id,
                    start_ms,
                    start_formatted,
                    json!({"data_ver": 0.0, "build_ver": 0.0}).to_string(),
                ],
            )
            .unwrap();
            let race_id = conn.last_insert_rowid();

            let profile_id = db::current_profile_id(conn);
            let freqs = db::profile_frequencies(conn, profile_id);
            let enter_levels: Vec<i64> = {
                let (enter, _): (Option<String>, Option<String>) = conn
                    .query_row(
                        "SELECT enter_ats, exit_ats FROM profiles WHERE id = ?1",
                        [profile_id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .unwrap_or((None, None));
                enter
                    .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                    .and_then(|v| v.get("v").cloned())
                    .and_then(|v| v.as_array().cloned())
                    .map(|arr| {
                        arr.iter()
                            .map(|x| x.as_i64().unwrap_or(90))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_else(|| vec![90; state.node_count()])
            };

            // snapshot the RSSI history and marshal type for calibration
            // suggestions on saved runs (Python saves node.history_*)
            let history_snap: Vec<(Vec<i64>, Vec<f64>)> = {
                let mock = state.mock.lock().unwrap();
                (0..state.node_count())
                    .map(|i| {
                        mock.get(i)
                            .map(|m| (m.history_values.clone(), m.history_times.clone()))
                            .unwrap_or_default()
                    })
                    .collect()
            };
            let marshal_type = {
                let holder = state.mock_provider.lock().unwrap();
                holder.1.marshal_type()
            };

            for node_index in 0..state.node_count() {
                let freq = freqs.get(node_index).map(|(_, _, f)| *f).unwrap_or(0);
                if freq == 0 {
                    continue; // disabled node: no pilot race
                }
                let pilot_id = pilots_snap[node_index];
                let (hist_values, hist_times) = history_snap
                    .get(node_index)
                    .cloned()
                    .unwrap_or_default();
                conn.execute(
                    "INSERT INTO saved_pilot_race (race_id, node_index, pilot_id, history_values,
                                                   history_times, penalty_time, penalty_desc,
                                                   enter_at, exit_at, frequency, marshal_type)
                     VALUES (?1, ?2, ?3, ?7, ?8, 0, NULL, ?4, ?5, ?6, ?9)",
                    rusqlite::params![
                        race_id,
                        node_index,
                        pilot_id,
                        enter_levels.get(node_index).copied().unwrap_or(90),
                        enter_levels.get(node_index).copied().unwrap_or(80),
                        freq,
                        json!(hist_values).to_string(),
                        json!(hist_times).to_string(),
                        marshal_type,
                    ],
                )
                .unwrap();
                let pilotrace_id = conn.last_insert_rowid();

                let mut lap_id = 0i64;
                for lap in &laps_snap[node_index] {
                    conn.execute(
                        "INSERT INTO saved_race_lap (race_id, pilotrace_id, node_index, pilot_id,
                                                     lap_time_stamp, lap_time, lap_time_formatted,
                                                     source, deleted, peak_rssi)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL)",
                        rusqlite::params![
                            race_id,
                            pilotrace_id,
                            node_index,
                            pilot_id,
                            lap.lap_time_stamp,
                            lap.lap_time,
                            db::format_time_to_str(lap.lap_time),
                            lap.source,
                            lap.deleted
                        ],
                    )
                    .unwrap();
                    lap_id += 1;
                }
                let _ = lap_id;
            }

            // compute and cache the race leaderboard (matching the Python
            // results cache in saved_race_meta.results)
            let displayname: String = conn
                .query_row(
                    "SELECT COALESCE(note, 'Heat ' || id) FROM heat WHERE id = ?1",
                    [heat_id],
                    |row| row.get(0),
                )
                .unwrap_or_else(|_| format!("Heat {}", heat_id));
            let fmt = crate::results::FormatInfo::from_conn(conn, format_id);
            let consec = db::get_option_int(conn, "consecutivesCount", 3);
            let mut pilots_in = Vec::new();
            for node_index in 0..state.node_count() {
                let pilot_id = pilots_snap[node_index];
                if pilot_id.is_none() {
                    continue;
                }
                let callsign = pilot_id
                    .and_then(|pid| {
                        conn.query_row("SELECT callsign FROM pilot WHERE id = ?1", [pid], |r| r.get::<_, String>(0))
                            .ok()
                    })
                    .unwrap_or_default();
                let team = pilot_id
                    .and_then(|pid| {
                        conn.query_row("SELECT team FROM pilot WHERE id = ?1", [pid], |r| r.get::<_, String>(0))
                            .ok()
                    });
                let crossings: Vec<(f64, f64)> = laps_snap[node_index]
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
            let mut leaderboard = crate::results::calc_leaderboard(
                &pilots_in, &fmt, max_round + 1, Some(heat_id), &displayname, consec);
            // race points assignment (raceformat.points_method JSON)
            if let Some(points_method) = conn
                .query_row(
                    "SELECT points_method FROM race_format WHERE id = ?1 AND points_method IS NOT NULL",
                    [format_id],
                    |r| r.get::<_, String>(0),
                )
                .ok()
            {
                crate::class_rank::assign_points(&mut leaderboard, &points_method);
            }
            conn.execute(
                "UPDATE saved_race_meta SET results = ?1, \"cacheStatus\" = ?2 WHERE id = ?3",
                rusqlite::params![
                    leaderboard.to_string(),
                    json!({"data_ver": 1.0, "build_ver": 1.0}).to_string(),
                    race_id
                ],
            )
            .unwrap();
        });
        // release DB before taking the race lock again (lock order)
        true
    };
    if saved {
        let mut race = state.race.lock().unwrap();
        race.clear_laps();
        race.race_status = RACE_STATUS_READY;
    }
    if saved {
        // RHAPI's lapsSave carries the saved race id: plugins tag the race
        // (FPVTrackSide stores its own id on it) and marshal against it later.
        let race_id = db::with_db(state, |conn| {
            conn.query_row("SELECT MAX(id) FROM saved_race_meta", [], |r| r.get::<_, i64>(0))
                .unwrap_or(0)
        });
        crate::socket::emit_plugin_event(state, "lapsSave", &json!({"race_id": race_id}));
        broadcast(&state, "race_saved", json!({}));
        // Python: emit_recent_heats — the format page's recent-heats list
        {
            let heats: Vec<i64> = db::with_db(state, |conn| {
                let mut ids = Vec::new();
                if let Ok(mut stmt) = conn.prepare(
                    "SELECT DISTINCT heat_id FROM saved_race_meta ORDER BY id DESC LIMIT 20",
                ) {
                    if let Ok(rows) = stmt.query_map([], |r| r.get::<_, i64>(0)) {
                        ids.extend(rows.flatten());
                    }
                }
                ids
            });
            broadcast(&state, "recent_heat_data", json!({"class": serde_json::Value::Null, "heats": heats}));
        }
        // Results page payload (Python: emit_result_data after a save)
        let results_payload = db::with_db(state, crate::pagecache::build);
        broadcast(&state, "result_data", results_payload);
        emit_race_status(state);
        // race list broadcast lives in socket.rs to reuse its builder
        crate::socket::broadcast_race_list(state);
        state.led_manager.trigger("lapsClear", &json!({}));
        state.led_manager.trigger_idle(RACE_STATUS_READY);
        state.vrx_manager.do_laps_clear(&json!({}));
        state.actions_engine.do_actions(state, "lapsClear", &json!({}));
        crate::socket::emit_plugin_event(state, "lapsClear", &json!({}));
    }
    saved
}

/// Discards the current unsaved race and returns to READY.
pub fn discard_laps(state: &SharedState) {
    // Python RHRace.discard_laps stops a running/staging race first, which
    // fires the stop events and stops the page clock; clearing alone left the
    // race controls in an odd state.
    let status = state.race.lock().unwrap().race_status;
    if status == RACE_STATUS_RACING || status == RACE_STATUS_STAGING {
        stop_race(state);
    }
    {
        let mut race = state.race.lock().unwrap();
        race.clear_laps();
        race.race_status = RACE_STATUS_READY;
    }
    emit_race_status(state);
    state.led_manager.trigger("lapsClear", &json!({}));
    state.led_manager.trigger_idle(RACE_STATUS_READY);
    state.vrx_manager.do_laps_clear(&json!({}));
    state.actions_engine.do_actions(state, "lapsClear", &json!({}));
    crate::socket::emit_plugin_event(state, "lapsClear", &json!({}));
}

/// Epoch milliseconds corresponding to a monotonic instant.
fn epoch_millis_at(mono: f64) -> f64 {
    epoch_millis_now() + (mono - monotonic()) * 1000.0
}

/// Current epoch time in milliseconds.
fn epoch_millis_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as f64)
        .unwrap_or(0.0)
}

/// 'YYYY-MM-DD HH:MM:SS.mmm' of the current instant, matching
/// RHTimeFns.datetimeToFormattedStr over datetime.now().
pub fn now_formatted_str() -> String {
    let now = chrono::Local::now();
    now.format("%Y-%m-%d %H:%M:%S.").to_string()
        + &format!("{:03}", now.timestamp_subsec_millis())
}

/// Tiny non-crypto pseudo-random for start delays (deterministic enough here).
fn fake_rand() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    nanos.wrapping_mul(2654435761) >> 16
}


/// Inserts a lap at its place by time stamp, for a pass the seat missed
/// (RHRace.insert_lap in Python). `lap_time_stamp` is milliseconds since
/// race start. Returns its lap index, or None when the race is not
/// running/stopped or the arguments are invalid.
pub fn insert_lap(
    state: &SharedState,
    node_index: usize,
    lap_time_stamp: f64,
    source: i64,
    peak_rssi: Option<i64>,
    update_race_state: bool,
) -> Option<usize> {
    let mut race = state.race.lock().unwrap();
    if race.race_status != RACE_STATUS_RACING && race.race_status != RACE_STATUS_DONE {
        tracing::info!("Unable to insert lap: Node {} TimeStamp {}", node_index + 1, lap_time_stamp);
        return None;
    }
    if lap_time_stamp < 0.0 || node_index >= race.node_laps.len() {
        tracing::info!("Unable to insert lap: Node {} TimeStamp {}", node_index + 1, lap_time_stamp);
        return None;
    }
    let laps = &mut race.node_laps[node_index];
    let lap_index = laps
        .iter()
        .position(|lap| lap.lap_time_stamp > lap_time_stamp)
        .unwrap_or(laps.len());
    laps.insert(
        lap_index,
        crate::state::Lap {
            lap_time_stamp,
            lap_time: 0.0,
            source,
            deleted: false,
            peak_rssi,
        },
    );
    // calc_lap_times from the insertion point: lap_time is the gap to the
    // previous active lap (the first active lap spans from the race start)
    let mut last_stamp: Option<f64> = None;
    for idx in 0..laps.len() {
        if !laps[idx].deleted {
            if idx >= lap_index {
                laps[idx].lap_time = match last_stamp {
                    Some(prev) => laps[idx].lap_time_stamp - prev,
                    None => laps[idx].lap_time_stamp,
                };
            }
            last_stamp = Some(laps[idx].lap_time_stamp);
        }
    }
    tracing::info!("Inserted lap: Node {} LapIndex {} TimeStamp {}", node_index + 1, lap_index, lap_time_stamp);
    drop(race);

    if update_race_state {
        // update the leaderboard and push lap/node data to clients
        let node_data = payloads::build_node_data_live(state);
        broadcast(state, "node_data", node_data);
        let laps_payload = db::with_db(state, |conn| {
            let race = state.race.lock().unwrap();
            payloads::build_current_laps(conn, &race)
        });
        broadcast(state, "current_laps", laps_payload);
        let leaderboard = crate::socket::build_current_leaderboard_for(state);
        broadcast(state, "leaderboard", leaderboard);
        crate::socket::emit_plugin_event(state, "lapsInsert", &json!({"node_index": node_index}));
    }
    Some(lap_index)
}
