# Plugins — quick start

Plugins are Python. Official `rh-server` releases carry a private Python runtime
(CPython 3.12 with `python-socketio`) inside the binary, so there is nothing to
install: plugins work out of the box.

## 1. Put the plugin in the data directory

**From the UI:** open **Settings → Plugins → Community Plugins** and install it
there. The server downloads it into `<data dir>/plugins/`.

**By hand:** copy the plugin folder — the one containing `__init__.py` and
`manifest.json` — into `<data dir>/plugins/`, so the layout is:

```
<data dir>/plugins/<plugin-name>/__init__.py
<data dir>/plugins/<plugin-name>/manifest.json
```

The data directory is the one the server prints on its first log line. It is
`~/rh-data` unless you point it elsewhere (`RH_DATA_DIR`, `datapath.ini`, or a
`data/` folder next to the binary).

## 2. Restart the server

Plugins load at startup. On start the server writes the bridge into
`<data dir>/plugin-bridge/`, unpacks the bundled Python into
`<data dir>/plugin-runtime/` the first time plugins are present, starts the
bridge, and logs its output to `<data dir>/plugin-bridge.log`. If the bridge
exits it is restarted, up to five times. The unpacked runtime takes about
110 MB in the data directory.

**Settings → Plugins** lists every installed plugin and whether it loaded. A
plugin that raised while loading shows the error there (`Not loaded: ...`).

## If something is wrong

The Plugins page shows a banner naming the problem and the exact fix when the
bridge cannot start:

- *"…cannot import the 'socketio' module…"* or *"…no Python 3 interpreter was
  found…"* — this build carries no bundled runtime (see below). Install Python
  3, run `python3 -m pip install python-socketio` (Windows:
  `python -m pip install python-socketio`), then restart.
- *"bundled Python runtime: …"* — the embedded runtime could not be unpacked
  into the data directory; the message names the reason (disk space, a running
  `python.exe` from the previous runtime on Windows, …).

More detail is in `<data dir>/plugin-bridge.log` and in the server's own log.

## Source builds (no bundled runtime)

A build made without the runtime payload — a plain `cargo build` in a checkout
that has no `rust/server/runtime/<target>.tar.gz` — falls back to a Python on
the host, which then needs the `python-socketio` package:

| Platform | Command |
|---|---|
| Linux, macOS, Raspberry Pi | `python3 -m pip install python-socketio` |
| Windows | `python -m pip install python-socketio` |

Build the payload with `rust/tools/build-runtime-bundle.sh <target> <platform>`
and the next `cargo build` embeds it.

## Turning it off

Set `RH_PLUGIN_BRIDGE=0` to disable the bridge, or simply keep the `plugins/`
folder empty (the runtime is only unpacked when plugins are present). Plugins
run out-of-process and never affect race timing.
