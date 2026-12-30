"""Run on Windows with Python. No GUI or Office launch is needed."""
import importlib.util
import inspect
from pathlib import Path
import subprocess
import sys
import time
import unittest
from unittest.mock import patch

here = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location('bench', here / 'bench-office-compare.py')
bench = importlib.util.module_from_spec(spec)
spec.loader.exec_module(bench)


class Bench(unittest.TestCase):
    def run_trial(self, program):
        # A real subprocess with a real pipe. Make the old, synchronous reader
        # finish on its own so regressions cannot hang the suite.
        self.child = subprocess.Popen([sys.executable, '-u', '-c', program],
                                      stderr=subprocess.PIPE, text=True)
        self.addCleanup(self.child.stderr.close)
        start = time.monotonic()
        with patch.object(bench, 'setup_cellan_profile', return_value={}), \
             patch.object(bench.subprocess, 'Popen', return_value=self.child), \
             patch.object(bench, 'get_win32_mem_mb', return_value={}), \
             patch.object(bench, 'READY_TIMEOUT', 0.6, create=True):
            try:
                return bench.run_cellan_trial(Path('unused'), Path('input'), here, 0)
            finally:
                self.assertIsNotNone(self.child.poll())
                self.assertLess(time.monotonic() - start, 1.8)

    def test_never_reads_beyond_deadline(self):
        with self.assertRaises(TimeoutError):
            self.run_trial("import time,sys;print('[boot] first_frame 0.1s',file=sys.stderr);"
                           "time.sleep(2.3);print('[open] editable 2s',file=sys.stderr)")

    def test_editable_requires_first_frame(self):
        with self.assertRaises(RuntimeError):
            self.run_trial("import sys;print('[open] editable 0.3s',file=sys.stderr)")

    def test_signals_in_reverse_order(self):
        r = self.run_trial("import time,sys;print('[open] editable 0.02s',file=sys.stderr);"
                           "print('[boot] first_frame 0.1s',file=sys.stderr);time.sleep(2.3)")
        self.assertEqual(r['open_editable_ms'], r['first_frame_ms'])

    def test_blank_excel_trial_omits_file_argument(self):
        with patch.object(subprocess, 'check_output', return_value='{"launch_and_open_ms":1}') as call:
            bench.run_excel_trial(None)
            self.assertNotIn("-FilePath", call.call_args.args[0])
            sample = Path("path with spaces.xlsx")
            bench.run_excel_trial(sample)
            args = call.call_args.args[0]
            self.assertEqual(args[args.index("-FilePath") + 1], str(sample))

    def test_com_timing_starts_inside_activation(self):
        host = (here / 'office-session.ps1').read_text('utf-8')
        start = host.index('$LaunchTimer.Start()')
        self.assertLess(host.index('$prior = @('), start)
        self.assertLess(start, host.index('New-Object -ComObject'))
        self.assertLess(host.index('$LaunchTimer.Stop()'), host.index('$window = [long]$app.Hwnd'))
        excel = inspect.getsource(bench.run_excel_trial)
        self.assertIn('-LaunchTimer $swTotal', excel)
        self.assertLess(excel.index('$excel.Ready'), excel.index('$totalMs ='))
        self.assertIn('Workbooks.Add()', excel)
        main = inspect.getsource(bench.main)
        self.assertIn('results["excel_blank"]', main)
        self.assertIn('run_excel_trial(None', main)
        for path in ['README.md', 'README.zh-CN.md']:
            self.assertNotIn('8.4×', (here.parent / path).read_text('utf8'))


if __name__ == '__main__':
    unittest.main()
