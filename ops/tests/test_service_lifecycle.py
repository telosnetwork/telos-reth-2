#!/usr/bin/env python3
"""Test the canary's systemd policy; native mode uses synthetic processes only."""

import argparse
import configparser
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import time
import unittest
import uuid


UNITS = Path(__file__).resolve().parents[1] / "systemd"
RETH = "telos-reth@%i.service"
FEEDER = "telos-consensus-client@%i.service"
READY = "telos-reth-readiness@%i.service"
NAMES = (RETH, FEEDER, READY)
COUPLING = ("Requires", "Requisite", "Wants", "BindsTo", "PartOf",
            "Upholds", "OnFailure", "OnSuccess", "PropagatesStopTo",
            "PropagatesReloadTo", "Conflicts")


def read(name):
    # The templates repeat non-lifecycle directives such as ExecStartPre and LoadCredential.
    config = configparser.ConfigParser(interpolation=None, strict=False)
    config.optionxform = str
    with (UNITS / name.replace("%i", "")).open(encoding="utf-8") as stream:
        config.read_file(stream)
    return config


class PolicyTests(unittest.TestCase):
    def test_readiness_does_not_own_the_ingestion_lifecycle(self):
        for name in (RETH, FEEDER):
            unit = read(name)["Unit"]
            for field in COUPLING:
                self.assertFalse(any("readiness" in target
                                     for target in unit.get(field, "").split()), (name, field))
        ready = read(READY)
        for field in COUPLING:
            self.assertFalse(set(ready["Unit"].get(field, "").split()) & {RETH, FEEDER}, field)
        self.assertEqual(ready["Service"]["Type"], "oneshot")
        self.assertEqual(ready["Service"]["TimeoutStartSec"], "25s")
        self.assertEqual(read("telos-reth-readiness@.timer")["Timer"]["Unit"], READY)

    def test_planned_reth_restart_restarts_companion_only_in_one_direction(self):
        unit = read(FEEDER)["Unit"]
        self.assertIn(RETH, unit["After"].split())
        self.assertIn(RETH, unit["Requires"].split())
        self.assertEqual(unit["PartOf"].split(), [RETH])
        for field in COUPLING:
            self.assertNotIn(FEEDER, read(RETH)["Unit"].get(field, "").split())

    def test_failures_have_bounded_restart_and_keep_preflight(self):
        for name in (RETH, FEEDER):
            config = read(name)
            self.assertEqual(config["Service"]["Restart"], "on-failure")
            self.assertEqual(config["Service"]["RestartSec"], "10s")
            self.assertEqual(config["Unit"]["StartLimitIntervalSec"], "15min")
            self.assertEqual(config["Unit"]["StartLimitBurst"], "3")
            self.assertNotIn("RuntimeMaxSec", config["Service"])
            self.assertTrue(config["Service"]["ExecStartPre"].strip())


def systemctl(*args, check=True):
    return subprocess.run(["systemctl", *args], check=check, timeout=35,
                          text=True, capture_output=True)


def status(unit):
    values = systemctl("show", unit, "-p", "ActiveState", "-p", "MainPID",
                       "-p", "InvocationID", "-p", "Result").stdout
    return dict(line.split("=", 1) for line in values.splitlines())


def require(value, message):
    if not value:
        raise RuntimeError(message)


def active(unit):
    row = status(unit)
    require(row["ActiveState"] == "active" and int(row["MainPID"]) > 1,
            f"{unit} is not running: {row}")
    return row["InvocationID"]


def fixture_unit(name, instance, command):
    config = read(name)
    dependencies = {field: config["Unit"][field].replace("%i", instance)
                    for field in (*COUPLING, "After", "StartLimitIntervalSec", "StartLimitBurst")
                    if field in config["Unit"]}
    service = {field: config["Service"][field]
               for field in ("Type", "Restart", "RestartSec", "KillSignal")
               if field in config["Service"]}
    service.update(ExecStart=command, TimeoutStartSec="1s" if name == READY else "5s",
                   TimeoutStopSec="5s")
    return "".join(f"[{section}]\n" + "".join(f"{key}={value}\n" for key, value in rows.items())
                   for section, rows in (("Unit", dependencies), ("Service", service)))


def native(*, execution_crash=False):
    require(os.geteuid() == 0 and os.environ.get("TELOS_DISPOSABLE_LIFECYCLE_VM") == "1",
            "native tests require an explicitly disposable systemd Linux VM")
    instance = "lifecycle-uat-" + uuid.uuid4().hex[:12]
    reth, feeder, ready = (name.replace("%i", instance) for name in NAMES)
    with tempfile.TemporaryDirectory(prefix="telos-lifecycle-", dir="/run") as temp, \
            socket.create_server(("127.0.0.1", 0)) as source:
        source.settimeout(25)
        fixture = Path(temp) / "feed.py"
        fixture.write_text(
            "import socket, sys\n"
            "with socket.create_connection(('127.0.0.1', int(sys.argv[1])), timeout=3) as sock:\n"
            "    sock.settimeout(None)\n"
            "    while sock.recv(1):\n"
            "        pass\n"
            "raise SystemExit(75)\n", encoding="utf-8")
        fixture.chmod(0o600)
        commands = ("/bin/sleep infinity", f"/usr/bin/python3 -I {fixture} {source.getsockname()[1]}",
                    "/bin/sleep 30")
        paths = []
        try:
            for name, unit, command in zip(NAMES, (reth, feeder, ready), commands, strict=True):
                path = Path("/run/systemd/system") / unit
                with path.open("x", encoding="utf-8") as stream:
                    paths.append(path)
                    stream.write(fixture_unit(name, instance, command))
            systemctl("daemon-reload")
            systemctl("start", feeder)
            connection, _ = source.accept()
            with connection:
                reth_before, feeder_before = active(reth), active(feeder)
                if execution_crash:
                    systemctl("kill", "--kill-whom=main", "--signal=KILL", reth)
                    deadline = time.monotonic() + 30
                    while time.monotonic() < deadline:
                        row = status(reth)
                        if (row["ActiveState"] == "active"
                                and row["InvocationID"] != reth_before):
                            break
                        time.sleep(.25)
                    else:
                        raise RuntimeError("execution did not restart after a crash")
                    feeder_row = status(feeder)
                    if feeder_row["InvocationID"] == feeder_before:
                        active(feeder)
                    else:
                        resumed, _ = source.accept()
                        with resumed:
                            active(feeder)
                    print("PASS: execution recovered from SIGKILL with companion active", flush=True)
                    return
                result = systemctl("start", ready, check=False)
                require(result.returncode != 0 and status(ready)["Result"] == "timeout",
                        "readiness fixture did not time out")
                require((active(reth), active(feeder)) == (reth_before, feeder_before),
                        "readiness timeout stopped or replaced ingestion")
                print("PASS: readiness timeout did not interrupt either service", flush=True)
                connection.shutdown(socket.SHUT_RDWR)

            replacement, _ = source.accept()
            with replacement:
                require(active(reth) == reth_before and active(feeder) != feeder_before,
                        "feed EOF did not result in a companion-only restart")
                print("PASS: feed EOF triggered a bounded companion-only restart", flush=True)
                feeder_before = active(feeder)
                systemctl("restart", reth)

            another, _ = source.accept()
            with another:
                require(active(reth) != reth_before and active(feeder) != feeder_before,
                        "planned execution restart did not replace both processes")
                print("PASS: planned Reth restart restarted its companion", flush=True)
                systemctl("stop", feeder)
                require(status(feeder)["ActiveState"] == "inactive" and active(reth),
                        "stopping the companion did not leave execution up")
                print("PASS: companion can be stopped independently for maintenance", flush=True)
        finally:
            owned_units = [path.name for path in paths]
            if owned_units:
                systemctl("stop", *owned_units)
                systemctl("reset-failed", *owned_units, check=False)
                for path in paths:
                    path.unlink()
                systemctl("daemon-reload")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--native", action="store_true")
    native_requested = parser.parse_args().native
    result = unittest.TextTestRunner(verbosity=2).run(
        unittest.defaultTestLoader.loadTestsFromTestCase(PolicyTests))
    if not result.wasSuccessful():
        raise SystemExit(1)
    if native_requested:
        native()
        native(execution_crash=True)
