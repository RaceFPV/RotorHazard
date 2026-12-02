//! `result_data` — the Results page payload (Python: PageCache).
//!
//! Before this existed the page waited for an event nobody emitted and sat at
//! "Loading..." forever, with or without races in the database.

mod common;

use common::*;
use serde_json::json;
use std::time::Duration;

const T: Duration = Duration::from_secs(15);

#[test]
fn empty_database_still_answers_result_data() {
    // The reference server answers with an empty payload and the page draws
    // "There is no saved race data available to view." — the empty case is not
    // a reason to hang, so the Rust server must answer too.
    let mut server = spawn_server();
    let mut client = SocketClient::connect(&server.base_url);
    std::thread::sleep(Duration::from_millis(400));
    client.drain();

    let payload = client.emit_and_wait(
        "load_data",
        &json!({"load_types": ["result_data"]}),
        "result_data",
        T,
    );

    for key in [
        "heats",
        "heats_by_class",
        "classes",
        "event_leaderboard",
        "consecutives_count",
    ] {
        assert!(
            payload.get(key).is_some(),
            "result_data is missing {:?}: {}",
            key,
            payload
        );
    }
    assert_eq!(payload["heats"], json!({}), "no saved races, no heats");
    assert_eq!(payload["classes"], json!({}), "no race classes");
    assert_eq!(payload["event_leaderboard"], json!(null));
    assert_eq!(payload["consecutives_count"].as_i64(), Some(3));
    assert!(
        payload["heats_by_class"].get("null").is_some(),
        "unclassified heats must be keyed \"null\": {}",
        payload["heats_by_class"]
    );

    client.disconnect();
    server.stop();
}
