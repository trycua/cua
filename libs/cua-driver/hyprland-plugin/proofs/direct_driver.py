"""One private Driver daemon per client, for disposable native production proofs."""
import shutil
import subprocess
import tempfile
import time

import harness_paths  # noqa: F401  Puts tests/ helpers on sys.path.
from driver_input_live import DaemonClient


def stop_process(process):
    """Reap a process owned by this run, escalating only that exact child."""
    if process.poll() is not None:
        process.wait(timeout=5)
        return
    if process.stdin:
        try:
            process.stdin.close()
        except (BrokenPipeError, OSError):
            pass
    try:
        process.wait(timeout=5)
    except subprocess.TimeoutExpired:
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)


class DirectDriver(DaemonClient):
    """One process, one private runtime. Never attach to an existing daemon.

    The daemon exits with this process. Any managed or user policy in the
    environment stays in force.
    """

    def __init__(self, driver, directory):
        self.failed = False
        self.closed = False
        self.driver = self.process = None
        # A Unix socket path is short, and an evidence path may not be.
        self.runtime = tempfile.mkdtemp(prefix='cua-proof-')
        self.log = (directory / 'driver.log').open('w')
        socket_path = f'{self.runtime}/driver.sock'
        try:
            self.process = subprocess.Popen(
                [str(driver), 'serve', '--embedded', '--parent-liveness-stdio', '--socket', socket_path],
                stdin=subprocess.PIPE, stdout=self.log, stderr=subprocess.STDOUT)
            deadline = time.monotonic() + 20
            while True:
                try:
                    super().__init__(directory, socket_path)
                    return
                except (FileNotFoundError, ConnectionRefusedError):
                    if self.process.poll() is not None or time.monotonic() > deadline:
                        raise
                    time.sleep(0.05)
        except BaseException:
            self.close()
            raise

    def tool(self, name, arguments):
        if self.failed or self.closed:
            raise RuntimeError('outcome unknown or connection closed; do not replay')
        try:
            return super().tool(name, arguments)
        except BaseException:
            self.failed = True
            raise

    def close(self):
        if self.closed:
            return
        self.closed = True
        try:
            if self.driver:
                self.driver.close()
        finally:
            try:
                if self.process:
                    stop_process(self.process)
            finally:
                self.log.close()
                shutil.rmtree(self.runtime, ignore_errors=True)


def assert_distinct_runtimes(clients):
    pids = [client.process.pid for client in clients]
    assert len(pids) == len(set(pids)), 'agents share a Driver process'
    assert all(client.process.poll() is None for client in clients), 'Driver process exited'
    return pids
