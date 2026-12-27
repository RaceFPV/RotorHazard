#!/usr/bin/env python3
"""Band Scanner page socket check against a running server.

Usage: band_scan_client.py <url> [seconds]
Opens a scanner viewer (band_scan_open), collects the band_scan_data values
for up to <seconds>, pauses, and prints one JSON summary line.
"""

import json
import sys
import time

import socketio

url = sys.argv[1]
seconds = float(sys.argv[2]) if len(sys.argv) > 2 else 20.0

sio = socketio.Client()
values = {}
statuses = []


@sio.on("band_scan_data")
def on_data(data):
    for freq, rssi in data.get("values") or []:
        if rssi is not None:
            values[int(freq)] = rssi


@sio.on("band_scan_status")
def on_status(data):
    statuses.append(data)


sio.connect(url, wait_timeout=15)
resp = sio.call("band_scan_open", {"bands": "LR"}, timeout=15)
status = resp[0] if isinstance(resp, list) and len(resp) == 1 else resp

deadline = time.time() + seconds
while time.time() < deadline:
    if values:
        peak = max(values, key=lambda f: values[f])
        if 5770 <= peak <= 5830 and len(values) > 40:
            break
    time.sleep(0.2)

sio.emit("band_scan_pause", {"paused": True})
time.sleep(0.5)

peak = max(values, key=lambda f: values[f]) if values else None
print(json.dumps({
    "status_state": status.get("state"),
    "type": status.get("type"),
    "source": status.get("source"),
    "scanner_mode": status.get("scanner_mode"),
    "n_freqs": len(status.get("freqs") or []),
    "n_values": len(values),
    "peak": peak,
    "peak_rssi": values.get(peak) if peak else None,
    "rssi_5800": values.get(5800),
    "rssi_5362": values.get(5362),
    "statuses": len(statuses),
}))
sio.disconnect()
