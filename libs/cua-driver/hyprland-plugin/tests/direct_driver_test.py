"""Private Driver runtime contracts shared by every production proof."""
from pathlib import Path
import subprocess
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch

import proofs_path  # noqa: F401  Puts ../proofs on sys.path.
from direct_driver import DirectDriver, assert_distinct_runtimes, stop_process


class RuntimeTests(unittest.TestCase):
    def test_distinct_labels_are_not_process_ownership(self):
        def client(pid):
            return SimpleNamespace(process=Mock(pid=pid, poll=Mock(return_value=None)))
        self.assertEqual(assert_distinct_runtimes([client(1), client(2)]), [1, 2])
        with self.assertRaises(AssertionError):
            assert_distinct_runtimes([client(1), client(1)])

    def test_owned_process_is_reaped_after_terminate_timeout(self):
        process = Mock()
        process.poll.return_value = None
        process.wait.side_effect = [subprocess.TimeoutExpired('child', 5),
                                    subprocess.TimeoutExpired('child', 5), 0]
        stop_process(process)
        process.stdin.close.assert_called_once()
        process.terminate.assert_called_once()
        process.kill.assert_called_once()
        self.assertEqual(process.wait.call_count, 3)

    def start(self, connect):
        process = Mock()
        process.poll.return_value = 0
        with tempfile.TemporaryDirectory() as directory, \
                patch('direct_driver.subprocess.Popen', return_value=process) as spawn, \
                patch('driver_input_live.Primitives', side_effect=connect) as primitives:
            try:
                return DirectDriver(Path('/synthetic/driver'), Path(directory)), process, primitives
            finally:
                command = spawn.call_args.args[0]
                self.assertEqual(command[:5], ['/synthetic/driver', 'serve', '--embedded',
                                               '--parent-liveness-stdio', '--socket'])
                self.runtime = Path(command[5]).parent
                # The caller's policy files must reach the runtime.
                self.assertNotIn('env', spawn.call_args.kwargs)

    def test_failed_start_closes_the_owned_process(self):
        with self.assertRaises(ConnectionRefusedError):
            self.start(ConnectionRefusedError('exited'))
        self.assertFalse(self.runtime.exists())

    def test_close_reaps_the_process_and_removes_the_socket_directory(self):
        connection = Mock()
        driver, process, primitives = self.start([connection])
        self.assertEqual(primitives.call_args.args[0], str(self.runtime / 'driver.sock'))
        driver.close()
        driver.close()
        connection.close.assert_called_once()
        process.wait.assert_called_once()
        self.assertFalse(self.runtime.exists())

    def test_timeout_poison_prevents_replay(self):
        connection = Mock()
        connection.call.side_effect = TimeoutError('unknown')
        driver, _, _ = self.start([connection])
        with self.assertRaises(TimeoutError):
            driver.tool('click', {})
        with self.assertRaisesRegex(RuntimeError, 'do not replay'):
            driver.tool('click', {})
        connection.call.assert_called_once()
        driver.close()


if __name__ == '__main__':
    unittest.main()
