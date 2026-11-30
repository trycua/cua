#!/usr/bin/env python3
"""Focused stdlib tests for qualify.py decisions; no Android device required."""

import importlib.util
import pathlib
import subprocess
import sys
import unittest
from unittest import mock

spec = importlib.util.spec_from_file_location(
    "qualify", pathlib.Path(__file__).with_name("qualify.py")
)
qualify = importlib.util.module_from_spec(spec)
spec.loader.exec_module(qualify)

EMULATOR = {"ro.kernel.qemu": "1", "ro.build.version.sdk": "37"}
PHONE = {"ro.kernel.qemu": "", "ro.boot.qemu": "", "ro.build.version.sdk": "37"}
ONLINE = {"emulator-5554": "device", "PHONE1": "device", "PHONE2": "unauthorized"}


class QualifyTest(unittest.TestCase):
    def test_each_role_refuses_the_other_device_class_before_mutation(self):
        self.assertEqual(qualify.admission("emulator", "emulator-5554", EMULATOR, ONLINE), [])
        self.assertEqual(qualify.admission("physical", "PHONE1", PHONE, ONLINE), [])
        self.assertEqual(
            qualify.admission("emulator", "PHONE1", PHONE, ONLINE), ["device_class_is_physical"]
        )
        self.assertEqual(
            qualify.admission("physical", "emulator-5554", EMULATOR, ONLINE),
            ["device_class_is_emulator"],
        )
        self.assertEqual(qualify.device_class({"ro.boot.qemu": "1"}), "emulator")

    def test_offline_or_unauthorized_devices_are_refused(self):
        self.assertEqual(
            qualify.admission("physical", "PHONE2", {}, ONLINE), ["not_online:unauthorized"]
        )
        self.assertEqual(
            qualify.admission("physical", "MISSING", {}, ONLINE), ["not_online:absent"]
        )

    def test_unsupported_api_levels_are_recorded_not_skipped(self):
        self.assertEqual(qualify.unsupported(PHONE), [])
        self.assertEqual(
            qualify.unsupported({"ro.build.version.sdk": "36"}),
            ["api_level_36_runtime_requires_37"],
        )

    def test_physical_phase_runs_only_after_the_emulator_passes(self):
        self.assertIsNone(qualify.physical_gate("pass"))
        for status in ("fail", "unsupported"):
            self.assertEqual(qualify.physical_gate(status), "emulator_phase_" + status)

    def test_only_two_passing_phases_are_a_full_qualification(self):
        def phases(emulator, physical):
            return {"emulator": {"status": emulator}, "physical": {"status": physical}}

        self.assertEqual(qualify.verdict(phases("pass", "pass")), ("full", 0))
        self.assertEqual(qualify.verdict(phases("pass", "not_selected")), ("emulator_only", 0))
        for emulator, physical in (
            ("pass", "fail"),
            ("pass", "unsupported"),
            ("fail", "blocked"),
            ("fail", "not_selected"),
        ):
            self.assertEqual(qualify.verdict(phases(emulator, physical)), ("incomplete", 1))

    def test_receipt_text_names_devices_by_role_only(self):
        text = "adb: device 'PHONE1' not found; emulator-5554 ok"
        redacted = qualify.redact(text, {"emulator": "emulator-5554", "physical": "PHONE1"})
        self.assertEqual(redacted, "adb: device '<physical>' not found; <emulator> ok")

    def test_cleanup_finds_synthetic_tasks_left_off_display_0(self):
        stack = """RootTask id=366 bounds=[0,0][2076,2152] displayId=0 userId=0
  taskId=366: ai.cua.android.demo/ai.cua.android.demo.MainActivity bounds=[0,0][2076,2152] userId=0
RootTask id=370 bounds=[0,0][1080,1920] displayId=48 userId=0
  taskId=370: ai.cua.fixture.notes/ai.cua.fixture.notes.MainActivity bounds=[0,0][1080,1920] userId=0
RootTask id=371 bounds=[0,0][1080,1920] displayId=49 userId=0
  taskId=371: com.example.other/com.example.other.Main bounds=[0,0][1080,1920] userId=0
"""
        self.assertEqual(qualify.synthetic_tasks_off_main_display(stack), [370])
        self.assertEqual(
            qualify.synthetic_tasks_off_main_display(stack.split("RootTask id=370")[0]), []
        )

    def test_cleanup_that_cannot_be_probed_is_unknown_not_clean(self):
        def failing(*command):
            raise subprocess.CalledProcessError(1, ["adb", "-s", "PHONE1", "shell", *command])

        def hung(*command):
            raise subprocess.TimeoutExpired(["adb", "-s", "PHONE1", "shell", *command], 30)

        for probe in (failing, hung):
            result = qualify.cleanup(probe, {"physical": "PHONE1"})
            self.assertEqual(result["result"], "unknown")
            self.assertNotIn("PHONE1", " ".join(result["errors"]))
        self.assertEqual(qualify.cleanup(lambda *command: "", {})["result"], "clean")

    def test_cleanup_attempts_every_stop_and_does_not_count_it_as_lease_wait(self):
        stopped = []

        def probe(*command):
            if command[:2] == ("am", "force-stop"):
                stopped.append(command[2])
                if len(stopped) == 1:
                    raise subprocess.CalledProcessError(1, command)
            return ""

        self.assertEqual(qualify.cleanup(probe, {})["result"], "unknown")
        self.assertEqual(stopped, list(qualify.SYNTHETIC))

        clock = iter([0.0, 5.0])
        with mock.patch.object(qualify.time, "monotonic", lambda: next(clock)):
            self.assertEqual(qualify.cleanup(lambda *command: "", {})["result"], "clean")

    def test_empty_serials_are_refused_before_adb(self):
        for argv in (
            ["--emulator", "emulator-5554", "--physical", ""],
            ["--emulator", " ", "--emulator-only"],
        ):
            with (
                mock.patch.object(
                    sys,
                    "argv",
                    ["qualify.py", *argv, "--driver", "d", "--evidence-dir", "/nonexistent/e"],
                ),
                mock.patch.object(qualify.subprocess, "run", wraps=subprocess.run) as run,
                mock.patch("sys.stderr"),
                self.assertRaises(SystemExit) as exited,
            ):
                qualify.main()
            self.assertEqual(exited.exception.code, 2)
            self.assertFalse(any(call.args[0][0] == "adb" for call in run.call_args_list))


if __name__ == "__main__":
    unittest.main()
