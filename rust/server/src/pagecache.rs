//! Python's PageCache — the payload behind `result_data` (Results page and the
//! stream pages that share its data).
//!
//! Shape, exactly as the reference server emits it:
//!
//! ```text
//! heats           { heat_id: { heat_id, displayname, rounds: [
//!                     { id, start_time_formatted, format_name,
//!                       nodes: [ { callsign, pilot_id, node_index,
//!                                  laps: [ {id, lap_time_stamp, lap_time,
//!                                           lap_time_formatted, source,
//!                                           deleted, speed} ] } ],
//!                       leaderboard } ],
//!                   leaderboard } }
//! heats_by_class  { class_id_or_"null": [heat_ids] }
//! classes         { class_id: { id, name, description, leaderboard, ranking } }
//! event_leaderboard
//! consecutives_count
//! ```
//!
//! The per-race leaderboards are already computed and cached in
//! `saved_race_meta.results` when a race is saved (race.rs), so a heat, class
//! or event leaderboard is an incremental merge of those — `build_incremental`
//! in Results.py.

use std::collections::HashMap;

use rusqlite::Connection;
use serde_json::{json, Map, Value};

use crate::db;
use crate::results;

pub fn build(conn: &Connection) -> Value {
    let consecutives_count = db::get_option_int(conn, "consecutivesCount", 3);
    json!({
        "heats": build_heats(conn, consecutives_count),
        "heats_by_class": build_heats_by_class(conn),
        "classes": build_classes(conn, consecutives_count),
        "event_leaderboard": build_event_leaderboard(conn, consecutives_count),
        "consecutives_count": consecutives_count,
    })
}

// ---------------------------------------------------------------- assembly

struct SavedRace {
    id: i64,
    round_id: i64,
    class_id: Option<i64>,
    format_id: Option<i64>,
    start_time_formatted: String,
    results: Option<Value>,
}

/// Python sorts heats by (class_id is None, class_id, group_id, order):
/// classified heats first, unclassified last.
fn heats_in_page_order(conn: &Connection) -> Vec<(i64, String)> {
    let Ok(mut stmt) = conn.prepare(
        "SELECT id, COALESCE(note, 'Heat ' || id) FROM heat
         ORDER BY (class_id IS NULL), class_id, group_id, \"order\", id",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))) else {
        return Vec::new();
    };
    rows.flatten().collect()
}

fn saved_races(conn: &Connection, heat_id: i64) -> Vec<SavedRace> {
    let Ok(mut stmt) = conn.prepare(
        "SELECT id, round_id, class_id, format_id, start_time_formatted, results
         FROM saved_race_meta WHERE heat_id = ?1 ORDER BY id",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([heat_id], |r| {
        Ok(SavedRace {
            id: r.get(0)?,
            round_id: r.get(1)?,
            class_id: r.get(2)?,
            format_id: r.get(3)?,
            start_time_formatted: r.get(4)?,
            results: r
                .get::<_, Option<String>>(5)?
                .and_then(|text| serde_json::from_str::<Value>(&text).ok()),
        })
    }) else {
        return Vec::new();
    };
    rows.flatten().collect()
}

fn class_format_id(conn: &Connection, class_id: i64) -> Option<i64> {
    conn.query_row("SELECT format_id FROM race_class WHERE id = ?1", [class_id], |r| {
        r.get::<_, Option<i64>>(0)
    })
    .ok()
    .flatten()
}

fn format_name(conn: &Connection, format_id: Option<i64>) -> Option<String> {
    let id = format_id?;
    conn.query_row("SELECT name FROM race_format WHERE id = ?1", [id], |r| {
        r.get::<_, String>(0)
    })
    .ok()
}

fn nodes_for_race(conn: &Connection, race_id: i64) -> Vec<Value> {
    let Ok(mut stmt) =
        conn.prepare("SELECT id, node_index, pilot_id FROM saved_pilot_race WHERE race_id = ?1")
    else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([race_id], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, Option<i64>>(2)?,
        ))
    }) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (pilotrace_id, node_index, pilot_id) in rows.flatten() {
        let callsign = pilot_id.and_then(|pid| {
            conn.query_row("SELECT callsign FROM pilot WHERE id = ?1", [pid], |r| {
                r.get::<_, String>(0)
            })
            .ok()
        });

        // First recorded split speed per lap id (Python keeps the first).
        let mut speeds: HashMap<i64, f64> = HashMap::new();
        if let Ok(mut sstmt) = conn.prepare(
            "SELECT lap_id, split_speed FROM saved_race_lap_split
             WHERE pilotrace_id = ?1 AND split_speed IS NOT NULL ORDER BY id",
        ) {
            if let Ok(mut srows) = sstmt.query([pilotrace_id]) {
                while let Ok(Some(row)) = srows.next() {
                    let lap_id: i64 = row.get(0).unwrap_or(0);
                    if let Ok(Some(speed)) = row.get::<_, Option<f64>>(1) {
                        speeds.entry(lap_id).or_insert(speed);
                    }
                }
            }
        }

        let mut laps = Vec::new();
        let mut lap_index: i64 = 0;
        if let Ok(mut lstmt) = conn.prepare(
            "SELECT id, lap_time_stamp, lap_time, lap_time_formatted, source, deleted
             FROM saved_race_lap WHERE pilotrace_id = ?1 ORDER BY id",
        ) {
            if let Ok(mut lrows) = lstmt.query([pilotrace_id]) {
                while let Ok(Some(row)) = lrows.next() {
                    let deleted: bool = row.get(5).unwrap_or(false);
                    // Python keys the speeds by split lap_id but looks them up
                    // by the non-deleted lap index; both are per-race counters.
                    let speed = if deleted {
                        Value::Null
                    } else {
                        speeds.get(&lap_index).map(|s| json!(s)).unwrap_or(Value::Null)
                    };
                    laps.push(json!({
                        "id": row.get::<_, i64>(0).unwrap_or(0),
                        "lap_time_stamp": row.get::<_, f64>(1).unwrap_or(0.0),
                        "lap_time": row.get::<_, f64>(2).unwrap_or(0.0),
                        "lap_time_formatted": row.get::<_, String>(3).unwrap_or_default(),
                        "source": row.get::<_, i64>(4).unwrap_or(0),
                        "deleted": deleted,
                        "speed": speed,
                    }));
                    if !deleted {
                        lap_index += 1;
                    }
                }
            }
        }

        out.push(json!({
            "callsign": callsign,
            "pilot_id": pilot_id,
            "node_index": node_index,
            "laps": laps,
        }));
    }
    out
}

fn build_heats(conn: &Connection, consecutives_count: i64) -> Value {
    let mut out = Map::new();
    for (heat_id, displayname) in heats_in_page_order(conn) {
        let races = saved_races(conn, heat_id);
        if races.is_empty() {
            continue; // Python only lists heats that have saved races
        }
        let mut rounds = Vec::new();
        for race in &races {
            // A class format overrides the format saved with the race.
            let effective_format = race
                .class_id
                .and_then(|cid| class_format_id(conn, cid))
                .or(race.format_id);
            rounds.push(json!({
                "id": race.round_id,
                "start_time_formatted": race.start_time_formatted,
                "format_name": format_name(conn, effective_format),
                "nodes": nodes_for_race(conn, race.id),
                "leaderboard": race.results.clone().unwrap_or(Value::Null),
            }));
        }
        let leaderboard = heat_leaderboard(conn, heat_id, consecutives_count);
        out.insert(
            heat_id.to_string(),
            json!({
                "heat_id": heat_id,
                "displayname": displayname,
                "rounds": rounds,
                "leaderboard": leaderboard,
            }),
        );
    }
    Value::Object(out)
}

fn build_heats_by_class(conn: &Connection) -> Value {
    let mut out = Map::new();
    // Unclassified heats are keyed "null" in JSON (Python's CLASS_ID_NONE).
    out.insert("null".to_string(), json!([]));

    let Ok(mut stmt) = conn.prepare(
        "SELECT id, class_id FROM heat ORDER BY class_id, group_id, \"order\", id",
    ) else {
        return Value::Object(out);
    };
    let Ok(rows) = stmt.query_map([], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?))
    }) else {
        return Value::Object(out);
    };
    for (heat_id, class_id) in rows.flatten() {
        let key = class_id.map(|c| c.to_string()).unwrap_or_else(|| "null".to_string());
        out.entry(key)
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .map(|list| list.push(json!(heat_id)));
    }
    Value::Object(out)
}

fn build_classes(conn: &Connection, consecutives_count: i64) -> Value {
    let mut out = Map::new();
    let Ok(mut stmt) = conn.prepare("SELECT id, name, description FROM race_class ORDER BY id")
    else {
        return Value::Object(out);
    };
    let Ok(rows) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, Option<String>>(2)?,
        ))
    }) else {
        return Value::Object(out);
    };
    for (class_id, name, description) in rows.flatten() {
        out.insert(
            class_id.to_string(),
            json!({
                "id": class_id,
                "name": name,
                "description": description,
                "leaderboard": class_leaderboard(conn, class_id, consecutives_count),
                "ranking": crate::class_rank::calc_class_ranking(conn, class_id)
                    .unwrap_or(Value::Null),
            }),
        );
    }
    Value::Object(out)
}

fn heat_ids_for_class(conn: &Connection, class_id: Option<i64>) -> Vec<i64> {
    // `IS ?1` compares as NULL when the bound value is NULL, and as `=` when it
    // is an id, so one statement covers unclassified heats and class heats.
    let Ok(mut stmt) = conn.prepare(
        "SELECT id FROM heat WHERE class_id IS ?1 ORDER BY group_id, \"order\", id",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([class_id], |r| r.get::<_, i64>(0)) else {
        return Vec::new();
    };
    rows.flatten().collect()
}

fn heat_leaderboard(conn: &Connection, heat_id: i64, consecutives_count: i64) -> Value {
    let mut board = Value::Null;
    for race in saved_races(conn, heat_id) {
        let Some(result) = race.results else { continue };
        board = build_incremental(&result, &board, consecutives_count, true);
    }
    if board.is_null() {
        return Value::Null;
    }
    format_times(&mut board);
    sort_and_rank(&mut board);
    add_fastest_meta(conn, &mut board);
    board
}

fn class_leaderboard(conn: &Connection, class_id: i64, consecutives_count: i64) -> Value {
    let mut board = Value::Null;
    for heat_id in heat_ids_for_class(conn, Some(class_id)) {
        let heat = heat_leaderboard(conn, heat_id, consecutives_count);
        if heat.is_null() {
            continue;
        }
        board = build_incremental(&heat, &board, consecutives_count, true);
    }
    if board.is_null() {
        return Value::Null;
    }
    format_times(&mut board);
    sort_and_rank(&mut board);
    add_fastest_meta(conn, &mut board);
    board
}

fn build_event_leaderboard(conn: &Connection, consecutives_count: i64) -> Value {
    let mut board = Value::Null;

    let mut class_ids = Vec::new();
    if let Ok(mut stmt) = conn.prepare("SELECT id FROM race_class ORDER BY id") {
        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, i64>(0)) {
            class_ids.extend(rows.flatten());
        }
    }
    for class_id in class_ids {
        let class = class_leaderboard(conn, class_id, consecutives_count);
        if class.is_null() {
            continue;
        }
        board = build_incremental(&class, &board, consecutives_count, true);
    }
    for heat_id in heat_ids_for_class(conn, None) {
        let heat = heat_leaderboard(conn, heat_id, consecutives_count);
        if heat.is_null() {
            continue;
        }
        board = build_incremental(&heat, &board, consecutives_count, true);
    }

    if board.is_null() {
        return Value::Null;
    }
    format_times(&mut board);
    sort_and_rank(&mut board);
    add_fastest_meta(conn, &mut board);
    board
}

// ---------------------------------------------------------------- merging

/// `build_incremental` from Results.py: `merge` is the incoming board, `source`
/// the accumulated one. The result keeps the source's shape and adds the merge
/// row values per pilot.
pub fn build_incremental(
    merge: &Value,
    source: &Value,
    consecutives_count: i64,
    transient: bool,
) -> Value {
    let source_empty = source.as_object().map(|o| o.is_empty()).unwrap_or(true);
    let merge_empty = merge.as_object().map(|o| o.is_empty()).unwrap_or(true);
    if source_empty {
        return merge.clone();
    }
    if merge_empty {
        return source.clone();
    }

    let mut output = source.clone();
    let merge_obj = merge.as_object().cloned().unwrap_or_default();

    for (key, value) in source.as_object().cloned().unwrap_or_default().iter() {
        if key == "meta" {
            let mut meta = value.as_object().cloned().unwrap_or_default();
            meta.remove("fastest_race_lap_data");
            if let Some(merge_meta) = merge_obj.get("meta").and_then(|m| m.as_object()) {
                for (meta_key, source_meta_value) in meta.clone().iter() {
                    let Some(merge_value) = merge_meta.get(meta_key) else {
                        continue;
                    };
                    if merge_value == source_meta_value {
                        continue;
                    }
                    let replacement = match meta_key.as_str() {
                        "primary_leaderboard" => Some(json!("by_race_time")),
                        "win_condition" => Some(json!(0)), // WinCondition.NONE
                        "team_racing_mode" => Some(json!(false)),
                        "start_behavior" => Some(Value::Null),
                        "consecutives_count" => Some(json!(consecutives_count)),
                        "primary_points" => Some(json!(false)),
                        _ => None,
                    };
                    if let Some(replacement) = replacement {
                        meta.insert(meta_key.clone(), replacement);
                    }
                }
                if merge_meta
                    .get("speed_data")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                {
                    meta.insert("speed_data".into(), json!(true));
                }
            }
            if let Some(output_obj) = output.as_object_mut() {
                output_obj.insert("meta".into(), Value::Object(meta));
            }
            continue;
        }

        let merge_rows = merge_obj
            .get(key)
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let Some(out_rows) = output.get_mut(key).and_then(|v| v.as_array_mut()) else {
            continue;
        };
        for incoming in &merge_rows {
            let mut matched = false;
            for row in out_rows.iter_mut() {
                if row.get("pilot_id") == incoming.get("pilot_id") {
                    merge_row(row, incoming);
                    matched = true;
                    break;
                }
            }
            if !matched {
                out_rows.push(incoming.clone());
            }
        }
    }

    if !transient {
        format_times(&mut output);
        sort_and_rank(&mut output);
    }
    output
}

fn num(row: &Value, key: &str) -> f64 {
    row.get(key).and_then(|v| v.as_f64()).unwrap_or(0.0)
}

fn num_or_null(row: &Value, key: &str) -> Option<f64> {
    row.get(key).and_then(|v| v.as_f64())
}

fn merge_row(item: &mut Value, incoming: &Value) {
    let laps = item.get("laps").and_then(|v| v.as_i64()).unwrap_or(0)
        + incoming.get("laps").and_then(|v| v.as_i64()).unwrap_or(0);
    let starts = item.get("starts").and_then(|v| v.as_i64()).unwrap_or(0)
        + incoming.get("starts").and_then(|v| v.as_i64()).unwrap_or(0);
    let total_time = num(item, "total_time_raw") + num(incoming, "total_time_raw");
    let total_time_laps =
        num(item, "total_time_laps_raw") + num(incoming, "total_time_laps_raw");
    let points = num(item, "points") + num(incoming, "points");
    let speed_total = num(item, "speed_total") + num(incoming, "speed_total");
    let speed_count = item.get("speed_count").and_then(|v| v.as_i64()).unwrap_or(0)
        + incoming.get("speed_count").and_then(|v| v.as_i64()).unwrap_or(0);

    let mut updates: Map<String, Value> = Map::new();
    updates.insert("laps".into(), json!(laps));
    updates.insert("starts".into(), json!(starts));
    updates.insert("total_time_raw".into(), json!(total_time));
    updates.insert("total_time_laps_raw".into(), json!(total_time_laps));
    updates.insert("points".into(), json!(points));
    updates.insert("speed_total".into(), json!(speed_total));
    updates.insert("speed_count".into(), json!(speed_count));
    if laps > 0 {
        updates.insert("average_lap_raw".into(), json!(total_time_laps / laps as f64));
    }

    // fastest lap & source
    let item_fastest = num_or_null(item, "fastest_lap_raw").unwrap_or(0.0);
    let incoming_fastest = num_or_null(incoming, "fastest_lap_raw").unwrap_or(0.0);
    if item_fastest == 0.0 || (incoming_fastest != 0.0 && incoming_fastest < item_fastest) {
        updates.insert("fastest_lap_raw".into(), json!(incoming_fastest));
        updates.insert(
            "fastest_lap_source".into(),
            incoming.get("fastest_lap_source").cloned().unwrap_or(Value::Null),
        );
    }

    // best consecutives & source
    let item_base = item.get("consecutives_base").and_then(|v| v.as_i64()).unwrap_or(0);
    let incoming_base = incoming
        .get("consecutives_base")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let item_raw = num_or_null(item, "consecutives_raw").unwrap_or(0.0);
    let incoming_raw = num_or_null(incoming, "consecutives_raw").unwrap_or(0.0);
    if incoming_base != 0
        && (incoming_base > item_base
            || (incoming_base == item_base && incoming_raw < item_raw))
    {
        updates.insert("consecutives_base".into(), json!(incoming_base));
        updates.insert("consecutives_raw".into(), json!(incoming_raw));
        updates.insert(
            "consecutive_lap_start".into(),
            incoming.get("consecutive_lap_start").cloned().unwrap_or(Value::Null),
        );
        updates.insert(
            "consecutives_source".into(),
            incoming.get("consecutives_source").cloned().unwrap_or(Value::Null),
        );
    }

    // top speed & source
    if let Some(incoming_speed) = num_or_null(incoming, "top_speed") {
        let item_speed = num_or_null(item, "top_speed");
        if item_speed.is_none() || incoming_speed > item_speed.unwrap_or(0.0) {
            updates.insert("top_speed".into(), json!(incoming_speed));
            updates.insert(
                "top_speed_source".into(),
                incoming.get("top_speed_source").cloned().unwrap_or(Value::Null),
            );
        }
    }

    if let Some(row) = item.as_object_mut() {
        for (key, value) in updates {
            row.insert(key, value);
        }
        row.remove("time_behind");
        row.remove("time_behind_raw");
    }
}

// ------------------------------------------------------- format and ranking

fn format_times(board: &mut Value) {
    let Some(obj) = board.as_object_mut() else {
        return;
    };
    for (key, value) in obj.iter_mut() {
        if key == "meta" {
            continue;
        }
        let Some(rows) = value.as_array_mut() else {
            continue;
        };
        for row in rows.iter_mut() {
            let Some(fields) = row.as_object_mut() else {
                continue;
            };
            let get = |fields: &Map<String, Value>, key: &str| {
                fields.get(key).and_then(|v| v.as_f64()).unwrap_or(0.0)
            };
            let total_time = get(fields, "total_time_raw");
            let total_time_laps = get(fields, "total_time_laps_raw");
            let average_lap = get(fields, "average_lap_raw");
            let fastest_lap = get(fields, "fastest_lap_raw");
            let consecutives = get(fields, "consecutives_raw");

            fields.insert("total_time".into(), json!(db::format_time_to_str(total_time)));
            fields.insert(
                "total_time_laps".into(),
                json!(db::format_time_to_str(total_time_laps)),
            );
            fields.insert(
                "average_lap".into(),
                json!(db::format_time_to_str(average_lap)),
            );
            fields.insert(
                "fastest_lap".into(),
                json!(db::format_time_to_str(fastest_lap)),
            );
            fields.insert(
                "consecutives".into(),
                json!(db::format_time_to_str(consecutives)),
            );

            match fields.get("time_behind_raw").and_then(|v| v.as_f64()) {
                Some(behind) if behind != 0.0 => {
                    fields.insert(
                        "time_behind".into(),
                        json!(db::format_time_to_str(behind)),
                    );
                }
                _ => {
                    fields.remove("time_behind");
                    fields.remove("time_behind_raw");
                }
            }
            if let Some(last_lap) = fields.get("last_lap_raw").and_then(|v| v.as_f64()) {
                if last_lap != 0.0 {
                    fields.insert("last_lap".into(), json!(db::format_time_to_str(last_lap)));
                }
            }
        }
    }
}

fn sort_by(board: &mut Value, key: &str, compare: impl Fn(&Value, &Value) -> std::cmp::Ordering) {
    if let Some(rows) = board.get_mut(key).and_then(|v| v.as_array_mut()) {
        rows.sort_by(|a, b| compare(a, b));
    }
}

fn sort_and_rank(board: &mut Value) {
    let consecutives_count = board
        .pointer("/meta/consecutives_count")
        .and_then(|v| v.as_i64())
        .unwrap_or(3);

    let inf = f64::INFINITY;
    let time_or_inf = |row: &Value, key: &str| {
        row.get(key)
            .and_then(|v| v.as_f64())
            .filter(|v| *v > 0.0)
            .unwrap_or(inf)
    };

    // by_race_time: -laps, then total time
    sort_by(board, "by_race_time", |a, b| {
        let la = a.get("laps").and_then(|v| v.as_i64()).unwrap_or(0);
        let lb = b.get("laps").and_then(|v| v.as_i64()).unwrap_or(0);
        lb.cmp(&la)
            .then(time_or_inf(a, "total_time_raw").partial_cmp(&time_or_inf(b, "total_time_raw")).unwrap())
    });

    {
        let mut last_rank: Option<i64> = None;
        let mut last_laps = 0i64;
        let mut last_time = 0.0f64;
        let leader_laps = board
            .pointer("/by_race_time/0/laps")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        if let Some(rows) = board.get_mut("by_race_time").and_then(|v| v.as_array_mut()) {
            for (i, row) in rows.iter_mut().enumerate() {
                let laps = row.get("laps").and_then(|v| v.as_i64()).unwrap_or(0);
                let total = row.get("total_time_raw").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let pos = if total == 0.0 {
                    None
                } else if last_laps == laps && last_time == total {
                    last_rank
                } else {
                    Some((i + 1) as i64)
                };
                last_rank = pos;
                last_laps = laps;
                last_time = total;
                if let Some(obj) = row.as_object_mut() {
                    obj.insert("position".into(), pos.map(|p| json!(p)).unwrap_or(Value::Null));
                    obj.insert("behind".into(), json!(leader_laps - laps));
                }
            }
        }
    }

    // by_fastest_lap: fastest lap, then total time
    sort_by(board, "by_fastest_lap", |a, b| {
        time_or_inf(a, "fastest_lap_raw")
            .partial_cmp(&time_or_inf(b, "fastest_lap_raw"))
            .unwrap()
            .then(time_or_inf(a, "total_time_raw").partial_cmp(&time_or_inf(b, "total_time_raw")).unwrap())
    });
    {
        let mut last_rank: Option<i64> = None;
        let mut last_fastest = 0.0f64;
        if let Some(rows) = board.get_mut("by_fastest_lap").and_then(|v| v.as_array_mut()) {
            for (i, row) in rows.iter_mut().enumerate() {
                let total = row.get("total_time_raw").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let fastest = row.get("fastest_lap_raw").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let pos = if total == 0.0 {
                    None
                } else if last_fastest == fastest {
                    last_rank
                } else {
                    Some((i + 1) as i64)
                };
                last_rank = pos;
                last_fastest = fastest;
                if let Some(obj) = row.as_object_mut() {
                    obj.insert("position".into(), pos.map(|p| json!(p)).unwrap_or(Value::Null));
                }
            }
        }
    }

    // by_consecutives: -base, time, -laps, total time
    sort_by(board, "by_consecutives", |a, b| {
        let ba = a.get("consecutives_base").and_then(|v| v.as_i64()).unwrap_or(0);
        let bb = b.get("consecutives_base").and_then(|v| v.as_i64()).unwrap_or(0);
        let la = a.get("laps").and_then(|v| v.as_i64()).unwrap_or(0);
        let lb = b.get("laps").and_then(|v| v.as_i64()).unwrap_or(0);
        bb.cmp(&ba)
            .then(time_or_inf(a, "consecutives_raw").partial_cmp(&time_or_inf(b, "consecutives_raw")).unwrap())
            .then(lb.cmp(&la))
            .then(time_or_inf(a, "total_time_raw").partial_cmp(&time_or_inf(b, "total_time_raw")).unwrap())
    });
    {
        let mut last_rank: Option<i64> = None;
        let mut last_laps = 0i64;
        let mut last_time = 0.0f64;
        let mut last_consecutive: Option<f64> = None;
        if let Some(rows) = board.get_mut("by_consecutives").and_then(|v| v.as_array_mut()) {
            for (i, row) in rows.iter_mut().enumerate() {
                let laps = row.get("laps").and_then(|v| v.as_i64()).unwrap_or(0);
                let total = row.get("total_time_raw").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let consecutive = row.get("consecutives_raw").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let pos = if total == 0.0 {
                    None
                } else if last_consecutive == Some(consecutive) {
                    if laps < consecutives_count {
                        if last_laps == laps && last_time == total {
                            last_rank
                        } else {
                            Some((i + 1) as i64)
                        }
                    } else {
                        last_rank
                    }
                } else {
                    Some((i + 1) as i64)
                };
                last_rank = pos;
                last_laps = laps;
                last_time = total;
                last_consecutive = Some(consecutive);
                if let Some(obj) = row.as_object_mut() {
                    obj.insert("position".into(), pos.map(|p| json!(p)).unwrap_or(Value::Null));
                }
            }
        }
    }
}

fn add_fastest_meta(conn: &Connection, board: &mut Value) {
    let Some(lead) = board
        .pointer("/by_fastest_lap/0")
        .filter(|row| row.get("laps").and_then(|v| v.as_i64()).unwrap_or(0) > 0)
        .cloned()
    else {
        if let Some(meta) = board.get_mut("meta").and_then(|m| m.as_object_mut()) {
            meta.insert("fastest_race_lap_data".into(), Value::Null);
        }
        return;
    };

    let pilot_id = lead.get("pilot_id").and_then(|v| v.as_i64());
    let callsign = lead.get("callsign").and_then(|v| v.as_str()).unwrap_or("").to_string();
    // Python speaks the pilot's phonetic callsign when one is set.
    let spoken = pilot_id
        .and_then(|pid| {
            conn.query_row("SELECT phonetic, callsign FROM pilot WHERE id = ?1", [pid], |r| {
                Ok((r.get::<_, Option<String>>(0)?, r.get::<_, String>(1)?))
            })
            .ok()
        })
        .and_then(|(phonetic, fallback)| {
            phonetic
                .filter(|p| !p.trim().is_empty())
                .or(Some(fallback))
        })
        .unwrap_or_else(|| callsign.clone());
    let phonetic_time =
        results::phonetic_time_str(lead.get("fastest_lap_raw").and_then(|v| v.as_f64()).unwrap_or(0.0));
    let fastest_formatted = lead.get("fastest_lap").and_then(|v| v.as_str()).unwrap_or("").to_string();

    if let Some(meta) = board.get_mut("meta").and_then(|m| m.as_object_mut()) {
        meta.insert(
            "fastest_race_lap_data".into(),
            json!({
                "phonetic": [spoken, phonetic_time],
                "text": [callsign, fastest_formatted],
                "source": lead.get("fastest_lap_source").cloned().unwrap_or(Value::Null),
            }),
        );
    }
}
