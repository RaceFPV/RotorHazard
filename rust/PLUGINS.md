# Plugins — quick start

Plugins are Python. `rh-server` runs them in a small bridge process that is
built into the binary, so the only thing you install is Python itself.

## 1. Install Python and the one required package

Python 3 must be on the same machine as the server, with the
`python-socketio` package:

| Platform | Command |
|---|---|
| Linux, macOS, Raspberry Pi | `python3 -m pip install python-socketio` |
| Windows | `python -m pip install python-socketio` |

That is the whole host requirement. If a plugin's own documentation lists
extra Python packages, install those into the same Python.

## 2. Put the plugin in the data directory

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

## 3. Restart the server

Plugins load at startup. On start the server writes the bridge into
`<data dir>/plugin-bridge/` (kept in step with the binary — nothing to update
by hand), starts it, and logs its output to `<data dir>/plugin-bridge.log`. If
the bridge exits it is restarted, up to five times.

**Settings → Plugins** lists every installed plugin and whether it loaded. A
plugin that raised while loading shows the error there (`Not loaded: ...`).

## If something is wrong

The Plugins page shows a banner naming the problem and the exact fix when the
bridge cannot start:

- *"…cannot import the 'socketio' module. Install it with: python3 -m pip
  install python-socketio"* — run that command, then restart the server.
- *"…no Python 3 interpreter was found…"* — install Python 3, run
  `python3 -m pip install python-socketio`, then restart.

More detail is in `<data dir>/plugin-bridge.log` and in the server's own log.

## Turning it off

Set `RH_PLUGIN_BRIDGE=0` to disable the bridge, or simply keep the `plugins/`
folder empty. Plugins run out-of-process and never affect race timing.
