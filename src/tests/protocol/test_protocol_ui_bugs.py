'''
Regression tests for the UI controls reported broken in the Windows release.

The pages send several of these events with NO payload at all (add_profile,
add_race_class, delete_profile); the Rust port's Data<Value> extractor silently
skipped those handlers.  They also depend on payload fields the server must
send (stage_ready timer anchors) rather than merely storing state.

Run against the Rust binary:
    RH_TEST_URL=http://127.0.0.1:5000 ~/.venvs/rh/bin/python -m unittest \
        discover -s src/tests/protocol -p 'test_protocol_ui_bugs.py'
'''
import time
import unittest

try:
    import harness
except ImportError:  # direct discovery from the protocol directory
    import os
    import sys
    sys.path.append(os.path.dirname(os.path.realpath(__file__)))
    import harness


class UiBugsTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.server = harness.get_server()
        cls.client = harness.Client(cls.server.base_url)
        cls.client.connect()
        time.sleep(0.2)
        cls.client.drain()

    @classmethod
    def tearDownClass(cls):
        cls.client.disconnect()

    def setUp(self):
        self.client.drain()

    # ---- helpers ----

    def _load(self, load_types, event, timeout=5.0):
        self.client.drain()
        self.client.emit('load_data', {'load_types': load_types})
        return self.client.wait_for(event, timeout=timeout)[-1]

    def _wait_status(self, want, timeout=20.0):
        deadline = time.time() + timeout
        while time.time() < deadline:
            try:
                msg = self.client.wait_for(
                    'race_status', timeout=min(1.0, max(0.05, deadline - time.time()))
                )[-1]
            except AssertionError:
                continue
            if msg.get('race_status') == want:
                return msg
        self.fail('race_status never reached {!r}'.format(want))

    def _ensure_ready(self):
        status = self._load(['race_status'], 'race_status')['race_status']
        if status == 0:
            return
        self.client.emit('discard_laps')
        self._wait_status(0, timeout=10)

    # ---- frequency panel ----

    def test_add_alter_delete_profile_with_page_payloads(self):
        def profiles():
            return self._load(['node_tuning'], 'node_tuning')

        before = profiles()
        start_ids = list(before['profile_ids'])
        start_current = before['current_profile']

        # settings.html: socket.emit('add_profile')  (no payload)
        self.client.emit('add_profile')
        deadline = time.time() + 5
        added = None
        while time.time() < deadline:
            added = profiles()
            if len(added['profile_ids']) == len(start_ids) + 1:
                break
            time.sleep(0.1)
        self.assertIsNotNone(added)
        self.assertEqual(len(added['profile_ids']), len(start_ids) + 1,
                         'add_profile with no payload must create a profile')
        new_id = added['profile_ids'][-1]
        self.assertEqual(added['current_profile'], new_id,
                         'the new profile must become current')

        # #set_profile_name.change: {profile_name}
        self.client.emit('alter_profile', {'profile_name': 'Regression Set'})
        deadline = time.time() + 5
        while time.time() < deadline:
            renamed = profiles()
            if renamed['profile_name'] == 'Regression Set':
                break
            time.sleep(0.1)
        self.assertEqual(renamed['profile_name'], 'Regression Set')

        # #delete_profile.click: no payload; falls back to the first profile
        self.client.emit('delete_profile')
        deadline = time.time() + 5
        while time.time() < deadline:
            after = profiles()
            if after['profile_ids'] == start_ids:
                break
            time.sleep(0.1)
        self.assertEqual(after['profile_ids'], start_ids)
        # Python's on_delete_profile falls back to get_first_profile() (lowest
        # id), not to whichever profile happened to be current before.
        self.assertEqual(after['current_profile'], min(start_ids))

    def test_frequency_presets_apply_the_named_table(self):
        before = self._load(['frequency_data'], 'frequency_data')['fdata']
        tables = {
            'RB-4': [('R', 1, 5658), ('R', 3, 5732),
                     ('R', 6, 5843), ('R', 7, 5880)],
            'RB-8': [('R', 1, 5658), ('R', 2, 5695), ('R', 3, 5732),
                     ('R', 4, 5769), ('R', 5, 5806), ('R', 6, 5843),
                     ('R', 7, 5880), ('R', 8, 5917)],
            'IMD5C': [('R', 1, 5658), ('R', 2, 5695), ('F', 2, 5760),
                      ('F', 4, 5800), ('E', 5, 5885)],
            'IMD6C': [('R', 1, 5658), ('R', 2, 5695), ('F', 2, 5760),
                      ('F', 4, 5800), ('R', 7, 5880), ('R', 8, 5917)],
        }
        try:
            for preset, table in tables.items():
                self.client.drain()
                self.client.emit('set_frequency_preset', {'preset': preset})
                fdata = self.client.wait_for('frequency_data', timeout=5)[-1]['fdata']
                got = [(e['band'], e['channel'], e['frequency']) for e in fdata]
                self.assertEqual(got[:len(table)], table, preset)
                for entry in fdata[len(table):]:
                    self.assertEqual(entry['frequency'], 0,
                                     '{}: seats past the preset'.format(preset))

            # All-N1 copies seat 1 (R1/5658 after IMD6C) to every seat
            self.client.drain()
            self.client.emit('set_frequency_preset', {'preset': 'All-N1'})
            fdata = self.client.wait_for('frequency_data', timeout=5)[-1]['fdata']
            got = [(e['band'], e['channel'], e['frequency']) for e in fdata]
            self.assertEqual(got, [('R', 1, 5658)] * len(fdata), 'All-N1')
        finally:
            # restore the pre-test table
            for idx, entry in enumerate(before):
                self.client.emit('set_frequency', {
                    'node': idx,
                    'band': entry['band'],
                    'channel': entry['channel'],
                    'frequency': entry['frequency'],
                })
            time.sleep(0.3)

    # ---- classes / heats ----

    def test_add_class_and_heat_with_page_payloads(self):
        before = self._load(['class_data'], 'class_data')
        n_before = len(before['classes'])

        # format.html: socket.emit('add_race_class')  (no payload)
        self.client.emit('add_race_class')
        classes = self._load(['class_data'], 'class_data')['classes']
        self.assertEqual(len(classes), n_before + 1,
                         'add_race_class with no payload must create a class')
        class_id = classes[-1]['id']

        # button.add_heat: {class, group}
        self.client.emit('add_heat', {'class': class_id, 'group': 0})
        matching = []
        deadline = time.time() + 5
        while time.time() < deadline:
            heat_data = self._load(['heat_data'], 'heat_data')
            matching = [h for h in heat_data['heats']
                        if h.get('class_id') == class_id]
            if matching:
                break
            time.sleep(0.1)
        self.assertTrue(matching, 'add_heat must keep the clicked class')

        # cleanup
        for heat in matching:
            self.client.emit('delete_heat', {'heat': heat['id']})
        self.client.emit('delete_class', {'class': class_id})
        time.sleep(0.3)

    # ---- callouts ----

    def test_custom_callouts_save_load_and_play(self):
        callouts = ['regression one', 'regression two']
        self.client.emit('save_callouts', {'callouts': callouts})
        time.sleep(0.5)

        # run.html asks for 'callouts' in data_dependencies
        loaded = self._load(['callouts'], 'callouts')
        self.assertEqual(loaded, callouts,
                         'load_data [callouts] must return the saved list')

        self.client.drain()
        self.client.emit('reload_callouts')
        self.assertEqual(self.client.wait_for('callouts', timeout=5)[-1], callouts)

        # the play button: {callout}
        self.client.drain()
        self.client.emit('play_callout_text', {'callout': 'regression one'})
        spoken = self.client.wait_for('phonetic_text', timeout=5)[-1]
        self.assertIn('regression one', str(spoken.get('text', '')))

        self.client.emit('save_callouts', {'callouts': []})
        time.sleep(0.3)

    # ---- race clock / controls ----

    def test_stage_ready_carries_the_timer_anchors(self):
        self._ensure_ready()
        self.client.drain()
        self.client.emit('stage_race')
        ready = self.client.wait_for('stage_ready', timeout=10)[-1]
        for key in ('pi_starts_at_s', 'pi_staging_at_s', 'race_time_sec',
                    'unlimited_time', 'hide_stage_timer'):
            self.assertIn(key, ready, 'stage_ready is missing {}'.format(key))
        self.assertIsInstance(ready['pi_starts_at_s'], (int, float))
        self.assertIsInstance(ready['pi_staging_at_s'], (int, float))
        self.assertGreater(ready['pi_starts_at_s'], ready['pi_staging_at_s'])
        self._wait_status(1, timeout=25)

        # leave the shared server READY for the next test
        self.client.emit('stop_race')
        self._wait_status(2, timeout=5)
        self.client.emit('discard_laps')
        self._wait_status(0, timeout=5)

    def test_save_during_a_race_stops_and_clears_practice(self):
        self._ensure_ready()
        self.client.drain()
        self.client.emit('stage_race')
        self.client.wait_for('stage_ready', timeout=10)
        self._wait_status(1, timeout=25)

        # run.html save button mid-race: socket.emit('save_laps')  (no payload)
        self.client.emit('save_laps')
        self._wait_status(0, timeout=15)

    def test_discard_during_a_race_returns_to_ready(self):
        self._ensure_ready()
        self.client.drain()
        self.client.emit('stage_race')
        self.client.wait_for('stage_ready', timeout=10)
        self._wait_status(1, timeout=25)

        self.client.drain()
        self.client.emit('discard_laps')
        # Python stops the race first: stop_timer, then READY
        self.client.wait_for('stop_timer', timeout=5)
        self._wait_status(0, timeout=10)

    def test_stop_during_staging_cancels_the_start(self):
        self._ensure_ready()
        self.client.drain()
        self.client.emit('stage_race')
        self.client.wait_for('stage_ready', timeout=10)
        self.client.emit('stop_race')
        self._wait_status(0, timeout=5)

        # the pending start task must not fire after the cancel
        deadline = time.time() + 8
        while time.time() < deadline:
            try:
                msg = self.client.wait_for('race_status', timeout=0.5)[-1]
            except AssertionError:
                continue
            self.assertNotEqual(msg.get('race_status'), 1,
                                'a cancelled staging must not start a race')


if __name__ == '__main__':
    unittest.main()
