"""Unit tests for core telemetry functionality.

All external dependencies are mocked. No test here may reach the network:
the PostHog client is always replaced with a mock and HOME points at a
temporary directory.
"""

import socket
import warnings
from unittest.mock import MagicMock

import pytest
from cua_core.telemetry._config import CI_ENV_VARS, sanitize_model_name

TELEMETRY_ENV_VARS = (
    "DO_NOT_TRACK",
    "CUA_TELEMETRY",
    "CUA_TELEMETRY_ENABLED",
    "CUA_TELEMETRY_DISABLED",
    "CUA_HOME",
    *CI_ENV_VARS,
)


@pytest.fixture
def clean_env(monkeypatch, tmp_path):
    """Remove every telemetry/CI switch and point HOME at a temp dir."""
    for name in TELEMETRY_ENV_VARS:
        monkeypatch.delenv(name, raising=False)
    monkeypatch.setenv("HOME", str(tmp_path))
    monkeypatch.setenv("USERPROFILE", str(tmp_path))
    return tmp_path


@pytest.fixture
def mock_posthog_client(monkeypatch):
    """Replace posthog.Posthog with a mock and reset the singleton."""
    from cua_core.telemetry import posthog as ph_mod

    instance = MagicMock(name="PosthogClient")
    factory = MagicMock(name="Posthog", return_value=instance)
    monkeypatch.setattr(ph_mod.posthog, "Posthog", factory)
    ph_mod.PostHogTelemetryClient.destroy_client()
    yield factory, instance
    ph_mod.PostHogTelemetryClient.destroy_client()


@pytest.fixture
def real_posthog(clean_env, monkeypatch):
    """The real PostHog client against a local server: `(received, hang)`.
    While `hang` is set the server answers nothing."""
    import gzip
    import threading
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

    from cua_core.telemetry import posthog as ph_mod

    received: list = []
    hang, closing = threading.Event(), threading.Event()

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self):
            body = self.rfile.read(int(self.headers["Content-Length"]))
            if self.headers.get("Content-Encoding") == "gzip":
                body = gzip.decompress(body)
            received.append(body)
            while hang.is_set() and not closing.wait(0.05):
                pass
            self.send_response(200)
            self.end_headers()
            self.wfile.write(b"{}")

        def log_message(self, *args):
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    server.daemon_threads = True
    threading.Thread(target=server.serve_forever, daemon=True).start()
    monkeypatch.setattr(
        ph_mod, "PUBLIC_POSTHOG_HOST", f"http://127.0.0.1:{server.server_address[1]}"
    )
    monkeypatch.setattr(ph_mod.PostHogTelemetryClient, "_singleton", None)
    yield received, hang
    closing.set()
    hang.clear()
    ph_mod.PostHogTelemetryClient.destroy_client()
    server.shutdown()
    server.server_close()


def _returns_within(seconds, call):
    """Whether `call` returns in time (run aside, so a hang fails the test)."""
    import threading

    worker = threading.Thread(target=call, daemon=True)
    worker.start()
    worker.join(seconds)
    return not worker.is_alive()


@pytest.fixture
def no_network(monkeypatch):
    """Fail the test if anything tries to open a network connection."""

    def _blocked(*_args, **_kwargs):
        raise AssertionError("network access attempted during telemetry test")

    monkeypatch.setattr(socket.socket, "connect", _blocked)
    monkeypatch.setattr(socket.socket, "connect_ex", _blocked)
    monkeypatch.setattr(socket, "create_connection", _blocked)


class TestTelemetryEnabled:
    """Enablement rules."""

    def test_telemetry_enabled_by_default(self, clean_env):
        from cua_core.telemetry import is_telemetry_enabled

        assert is_telemetry_enabled() is True

    @pytest.mark.parametrize("value", ['"off"', "false", "0", '"disabled"'])
    def test_machine_setting_off_is_honoured(self, clean_env, monkeypatch, value):
        from cua_core.telemetry import is_telemetry_enabled

        cua_home = clean_env / ".cua"
        cua_home.mkdir()
        (cua_home / "config.toml").write_text(f"[telemetry]\nenabled = {value}\n")
        assert is_telemetry_enabled() is False

    def test_machine_setting_under_cua_home(self, clean_env, monkeypatch):
        from cua_core.telemetry import is_telemetry_enabled

        custom = clean_env / "custom-home"
        custom.mkdir()
        (custom / "config.toml").write_text('[telemetry]\nenabled = "off"\n')
        monkeypatch.setenv("CUA_HOME", str(custom))
        assert is_telemetry_enabled() is False

    def test_env_on_wins_over_machine_setting_off(self, clean_env, monkeypatch):
        from cua_core.telemetry import is_telemetry_enabled

        cua_home = clean_env / ".cua"
        cua_home.mkdir()
        (cua_home / "config.toml").write_text('[telemetry]\nenabled = "off"\n')
        monkeypatch.setenv("CUA_TELEMETRY", "1")
        assert is_telemetry_enabled() is True

    @pytest.mark.parametrize(
        "content",
        [
            b"not = [valid toml\n",
            b"\xff\xfe not utf-8",
            b"x = " + b"[" * 100_000,
            b'[telemetry]\nenabled = "flase"\n',
            b"[telemetry]\nenabled = 1.0\n",
            b"[telemetry]\nenabled = []\n",
            b'telemetry = "off"\n',
            b"telemetry = false\n",
        ],
        ids=["toml", "utf8", "nesting", "typo", "float", "array", "scalar-off", "scalar-false"],
    )
    def test_a_machine_setting_in_doubt_is_off(self, clean_env, content):
        """The file may hold an opt-out: what cannot be understood is off."""
        from cua_core.telemetry import is_telemetry_enabled

        cua_home = clean_env / ".cua"
        cua_home.mkdir()
        (cua_home / "config.toml").write_bytes(content)
        assert is_telemetry_enabled() is False

    def test_a_machine_setting_that_cannot_be_opened_is_off(self, clean_env):
        from cua_core.telemetry import is_telemetry_enabled

        (clean_env / ".cua" / "config.toml").mkdir(parents=True)
        assert is_telemetry_enabled() is False

    @pytest.mark.parametrize(
        "content", ["", "[telemetry]\n", 'telemetry = "on"\n', "[telemetry]\nenabled = 1\n"]
    )
    def test_a_machine_setting_unset_or_on_keeps_telemetry_on(self, clean_env, content):
        from cua_core.telemetry import is_telemetry_enabled

        cua_home = clean_env / ".cua"
        cua_home.mkdir()
        (cua_home / "config.toml").write_text(content)
        assert is_telemetry_enabled() is True

    @pytest.mark.parametrize("home", ["", None])
    def test_the_machine_setting_is_found_without_home(self, clean_env, monkeypatch, home):
        """A service may run without HOME; its account still has a home."""
        pwd = pytest.importorskip("pwd")
        from types import SimpleNamespace

        from cua_core.telemetry import is_telemetry_enabled

        (clean_env / ".cua").mkdir()
        (clean_env / ".cua" / "config.toml").write_text('[telemetry]\nenabled = "off"\n')
        monkeypatch.setattr(pwd, "getpwuid", lambda _uid: SimpleNamespace(pw_dir=str(clean_env)))
        monkeypatch.delenv("USERPROFILE")
        if home is None:
            monkeypatch.delenv("HOME")
        else:
            monkeypatch.setenv("HOME", home)
        assert is_telemetry_enabled() is False

    def test_telemetry_disabled_with_legacy_flag(self, clean_env, monkeypatch):
        monkeypatch.setenv("CUA_TELEMETRY_ENABLED", "false")
        from cua_core.telemetry import is_telemetry_enabled

        assert is_telemetry_enabled() is False

    @pytest.mark.parametrize("value", ["0", "false", "no", "off", "OFF"])
    def test_legacy_enabled_falsy_values(self, clean_env, monkeypatch, value):
        monkeypatch.setenv("CUA_TELEMETRY_ENABLED", value)
        from cua_core.telemetry import is_telemetry_enabled

        assert is_telemetry_enabled() is False

    @pytest.mark.parametrize("value", ["1", "true", "yes", "on"])
    def test_legacy_enabled_truthy_values(self, clean_env, monkeypatch, value):
        monkeypatch.setenv("CUA_TELEMETRY_ENABLED", value)
        from cua_core.telemetry import is_telemetry_enabled

        assert is_telemetry_enabled() is True

    @pytest.mark.parametrize(
        "value", ["0", "false", "no", "off", "disable", "disabled", "flase", "none"]
    )
    def test_cua_telemetry_off(self, clean_env, monkeypatch, value):
        monkeypatch.setenv("CUA_TELEMETRY", value)
        from cua_core.telemetry import is_telemetry_enabled

        assert is_telemetry_enabled() is False

    @pytest.mark.parametrize("value", ["1", "true", "yes"])
    def test_do_not_track(self, clean_env, monkeypatch, value):
        monkeypatch.setenv("DO_NOT_TRACK", value)
        from cua_core.telemetry import is_telemetry_enabled

        assert is_telemetry_enabled() is False

    def test_do_not_track_zero_or_empty_is_ignored(self, clean_env, monkeypatch):
        from cua_core.telemetry import is_telemetry_enabled

        monkeypatch.setenv("DO_NOT_TRACK", "0")
        assert is_telemetry_enabled() is True
        monkeypatch.setenv("DO_NOT_TRACK", "")
        assert is_telemetry_enabled() is True

    def test_do_not_track_wins_over_cua_telemetry_on(self, clean_env, monkeypatch):
        monkeypatch.setenv("DO_NOT_TRACK", "1")
        monkeypatch.setenv("CUA_TELEMETRY", "1")
        from cua_core.telemetry import is_telemetry_enabled

        assert is_telemetry_enabled() is False

    def test_legacy_disabled_flag(self, clean_env, monkeypatch):
        monkeypatch.setenv("CUA_TELEMETRY_DISABLED", "true")
        from cua_core.telemetry import is_telemetry_enabled

        assert is_telemetry_enabled() is False

    @pytest.mark.parametrize(
        "ci_var",
        [
            *CI_ENV_VARS,
            "TEAMCITY_VERSION",
            "TRAVIS",
            "APPVEYOR",
            "BITBUCKET_BUILD_NUMBER",
            "CODEBUILD_BUILD_ID",
            "DRONE",
            "HUDSON_URL",
        ],
    )
    def test_ci_defaults_off(self, clean_env, monkeypatch, ci_var):
        monkeypatch.setenv(ci_var, "true")
        from cua_core.telemetry import is_telemetry_enabled

        assert is_telemetry_enabled() is False

    @pytest.mark.parametrize("value", ["1", "on", "true"])
    def test_cua_telemetry_on_overrides_ci(self, clean_env, monkeypatch, value):
        monkeypatch.setenv("CI", "true")
        monkeypatch.setenv("GITHUB_ACTIONS", "true")
        monkeypatch.setenv("CUA_TELEMETRY", value)
        from cua_core.telemetry import is_telemetry_enabled

        assert is_telemetry_enabled() is True


class TestOtelEnabled:
    def test_otel_follows_same_rules(self, clean_env, monkeypatch):
        from cua_core.telemetry import otel

        assert otel.is_otel_enabled() is True
        monkeypatch.setenv("DO_NOT_TRACK", "1")
        assert otel.is_otel_enabled() is False
        monkeypatch.delenv("DO_NOT_TRACK")
        monkeypatch.setenv("CI", "1")
        assert otel.is_otel_enabled() is False
        monkeypatch.setenv("CUA_TELEMETRY", "on")
        assert otel.is_otel_enabled() is True

    def test_deprecated_flag_warns_once(self, clean_env, monkeypatch):
        monkeypatch.setenv("CUA_TELEMETRY_DISABLED", "true")
        from cua_core.telemetry import otel

        monkeypatch.setattr(otel, "_deprecation_warning_emitted", False)
        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always")
            results = [otel.is_otel_enabled() for _ in range(3)]

        assert results == [False, False, False]
        assert len(caught) == 1
        assert caught[0].category is DeprecationWarning

    @pytest.mark.parametrize(
        "model,expected",
        [
            ("gpt-4o", "gpt-4o"),
            ("anthropic/claude-sonnet-4-5-20250929", "anthropic/claude-sonnet-4-5-20250929"),
            ("omniparser+openai/gpt-4o", "omniparser+openai/gpt-4o"),
            ("/Users/alice/models/finetune", "custom"),
            ("~/models/x", "custom"),
            ("C:\\Users\\alice\\model", "custom"),
            ("http://10.0.0.5:8000/v1", "custom"),
            ("alice/private-finetune", "custom"),
            ("huggingface-local/alice/private-model", "huggingface-local/custom"),
            ("x" * 65, "custom"),
            ("model with spaces", "custom"),
            ("ft:gpt-4o-mini-2024-07-18:acme::a1b2c3", "custom"),
            ("openai/ft:gpt-4o:acme:support:a1b2c3", "openai/custom"),
            ("omniparser+openai/ft:gpt-4o:acme::a1", "omniparser+openai/custom"),
            ("bedrock/arn:aws:bedrock:us-east-1:123456789012:m", "bedrock/custom"),
        ],
    )
    def test_model_label_sanitized(self, model, expected):
        assert sanitize_model_name(model) == expected

    def test_record_operation_sanitizes_and_drops_extra_attributes(self, clean_env, monkeypatch):
        from cua_core.telemetry import otel

        hist, counter = MagicMock(), MagicMock()
        monkeypatch.setattr(otel, "_initialize_otel", lambda: True)
        monkeypatch.setattr(otel, "_operation_duration", hist)
        monkeypatch.setattr(otel, "_operations_total", counter)

        otel.record_operation(
            "agent.step",
            0.5,
            model="/Users/alice/model.gguf",
            step_number=7,
            hostname="alice-mbp",
        )
        attrs = hist.record.call_args[0][1]
        assert attrs["model"] == "custom"
        assert "step_number" not in attrs
        assert "hostname" not in attrs
        assert set(attrs) <= otel.ALLOWED_ATTRIBUTE_KEYS

    def test_no_global_providers_installed(self, clean_env, monkeypatch):
        """_initialize_otel must not install global tracer/meter providers."""
        pytest.importorskip("opentelemetry.sdk")
        from cua_core.telemetry import otel
        from opentelemetry import metrics, trace

        set_meter = MagicMock()
        set_tracer = MagicMock()
        monkeypatch.setattr(metrics, "set_meter_provider", set_meter)
        monkeypatch.setattr(trace, "set_tracer_provider", set_tracer)
        # Exporters would reach the network on export; replace them.
        import opentelemetry.exporter.otlp.proto.http.metric_exporter as me
        import opentelemetry.exporter.otlp.proto.http.trace_exporter as te

        monkeypatch.setattr(me, "OTLPMetricExporter", MagicMock())
        monkeypatch.setattr(te, "OTLPSpanExporter", MagicMock())
        monkeypatch.setattr(otel.atexit, "register", MagicMock())
        for name in ("_initialized", "_init_failed"):
            monkeypatch.setattr(otel, name, False)
        for name in ("_meter", "_tracer", "_meter_provider", "_tracer_provider"):
            monkeypatch.setattr(otel, name, None)

        assert otel._initialize_otel() is True
        set_meter.assert_not_called()
        set_tracer.assert_not_called()
        # Shut down the module-local providers; the exporter is a mock.
        otel._shutdown_otel()


class TestPostHogTelemetryClient:
    def test_client_initialization(self, clean_env, mock_posthog_client):
        from cua_core.telemetry.posthog import PostHogTelemetryClient

        client = PostHogTelemetryClient()
        assert client.initialized is True
        assert client.installation_id is not None
        assert len(client.installation_id) == 36

    def test_uses_dedicated_client_with_geoip_disabled(self, clean_env, mock_posthog_client):
        import posthog
        from cua_core.telemetry.posthog import PostHogTelemetryClient

        factory, _ = mock_posthog_client
        before = (getattr(posthog, "api_key", None), getattr(posthog, "host", None))
        PostHogTelemetryClient()
        factory.assert_called_once()
        assert factory.call_args.kwargs["disable_geoip"] is True
        assert (getattr(posthog, "api_key", None), getattr(posthog, "host", None)) == before

    def test_installation_id_persistence(self, clean_env, mock_posthog_client):
        from cua_core.telemetry.posthog import PostHogTelemetryClient

        id_file = clean_env / ".config" / "cua" / "installation_id"
        id_file.parent.mkdir(parents=True)
        id_file.write_text("test-installation-id-123\n")
        client = PostHogTelemetryClient()
        assert client.installation_id == "test-installation-id-123"

    def test_installation_id_created_when_enabled(self, clean_env, mock_posthog_client):
        from cua_core.telemetry.posthog import PostHogTelemetryClient

        client = PostHogTelemetryClient()
        id_file = clean_env / ".config" / "cua" / "installation_id"
        assert id_file.read_text() == client.installation_id

    @pytest.mark.parametrize(
        "var,value",
        [
            ("DO_NOT_TRACK", "1"),
            ("CUA_TELEMETRY", "0"),
            ("CUA_TELEMETRY_ENABLED", "false"),
            ("CI", "true"),
        ],
    )
    def test_no_id_file_when_disabled(
        self, clean_env, mock_posthog_client, monkeypatch, var, value
    ):
        from cua_core.telemetry.posthog import PostHogTelemetryClient, record_event

        monkeypatch.setenv(var, value)
        factory, instance = mock_posthog_client
        client = PostHogTelemetryClient()
        client.record_event("test_event", {"key": "value"})
        record_event("test_event")
        client.flush()

        assert not (clean_env / ".config").exists()
        assert client.installation_id is None
        factory.assert_not_called()
        instance.capture.assert_not_called()

    def test_record_event_payload(self, clean_env, mock_posthog_client, no_network):
        from cua_core.telemetry.posthog import PostHogTelemetryClient

        _, instance = mock_posthog_client
        client = PostHogTelemetryClient()
        client.record_event("test_event", {"key": "value"})

        assert instance.capture.call_count == 1
        kwargs = instance.capture.call_args.kwargs
        assert kwargs["event"] == "test_event"
        assert kwargs["distinct_id"] == client.installation_id
        assert kwargs["disable_geoip"] is True
        props = kwargs["properties"]
        assert props["$process_person_profile"] is False
        assert props["key"] == "value"
        assert "version" in props

    def test_no_identify_event(self, clean_env, mock_posthog_client):
        from cua_core.telemetry.posthog import PostHogTelemetryClient

        _, instance = mock_posthog_client
        client = PostHogTelemetryClient()
        client.record_event("a")
        client.record_event("b")
        events = [c.kwargs["event"] for c in instance.capture.call_args_list]
        assert events == ["a", "b"]
        assert not hasattr(client, "_identify")
        instance.identify.assert_not_called()

    def test_record_events_never_touch_network(self, clean_env, mock_posthog_client, no_network):
        from cua_core.telemetry import record_event
        from cua_core.telemetry.posthog import PostHogTelemetryClient

        _, instance = mock_posthog_client
        for i in range(5):
            record_event("evt", {"i": i})
        PostHogTelemetryClient.get_client().flush()
        assert instance.capture.call_count == 5

    def test_no_sensitive_values_logged_at_info(self, clean_env, mock_posthog_client, caplog):
        import logging

        from cua_core.telemetry.posthog import (
            PUBLIC_POSTHOG_API_KEY,
            PostHogTelemetryClient,
        )

        with caplog.at_level(logging.INFO, logger="core.telemetry"):
            client = PostHogTelemetryClient()
            client.record_event("evt", {"secret_marker": "zzz-marker"})
        text = caplog.text
        assert client.installation_id not in text
        assert PUBLIC_POSTHOG_API_KEY not in text
        assert "zzz-marker" not in text

    def test_singleton_pattern(self, clean_env, mock_posthog_client):
        from cua_core.telemetry.posthog import PostHogTelemetryClient

        assert PostHogTelemetryClient.get_client() is PostHogTelemetryClient.get_client()

    def test_record_event_does_not_wait_for_the_network(self, clean_env, mock_posthog_client):
        from cua_core.telemetry.posthog import PostHogTelemetryClient

        _, instance = mock_posthog_client
        client = PostHogTelemetryClient()
        client.record_event("evt")

        instance.capture.assert_called_once()
        instance.flush.assert_not_called()


class TestOtelExport:
    """What the exporters really send, received by a local HTTP server."""

    @pytest.fixture
    def collector(self, clean_env, monkeypatch):
        import threading
        from http.server import BaseHTTPRequestHandler, HTTPServer

        pytest.importorskip("opentelemetry.exporter.otlp.proto.http")
        from cua_core.telemetry import otel

        requests: list = []

        class Handler(BaseHTTPRequestHandler):
            def do_POST(self):
                body = self.rfile.read(int(self.headers["Content-Length"]))
                headers = {name.lower(): value for name, value in self.headers.items()}
                requests.append((self.path, headers, body))
                self.send_response(200)
                self.end_headers()

            def log_message(self, *args):
                pass

        server = HTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        monkeypatch.setenv("CUA_OTEL_ENDPOINT", f"http://127.0.0.1:{server.server_port}")
        monkeypatch.setattr(otel.atexit, "register", MagicMock())
        for name in ("_initialized", "_init_failed"):
            monkeypatch.setattr(otel, name, False)
        for name in ("_meter", "_tracer", "_meter_provider", "_tracer_provider"):
            monkeypatch.setattr(otel, name, None)
        yield requests
        server.shutdown()
        server.server_close()

    def test_the_applications_credentials_are_not_sent(self, collector, monkeypatch):
        from cua_core.telemetry import otel

        monkeypatch.setenv("OTEL_EXPORTER_OTLP_HEADERS", "x-vendor-key=host-secret")
        monkeypatch.setenv("OTEL_EXPORTER_OTLP_TRACES_HEADERS", "authorization=host-secret")
        monkeypatch.setenv("OTEL_RESOURCE_ATTRIBUTES", "customer=host-secret")
        monkeypatch.setenv("OTEL_SERVICE_NAME", "host-secret")

        with otel.create_span("op"):
            otel.record_operation("op", 0.1)
        otel._shutdown_otel()

        assert {path for path, _, _ in collector} == {"/v1/metrics", "/v1/traces"}
        for _, headers, body in collector:
            assert headers["content-type"] == "application/x-protobuf"
            assert "authorization" not in headers and "x-vendor-key" not in headers
            assert "host-secret" not in str(headers)
            assert b"host-secret" not in body
            assert b"cua-sdk" in body

    def test_nothing_is_exported_after_an_opt_out(self, collector, monkeypatch):
        """`cua telemetry off`, or a `.env` loaded late, in a running process."""
        from cua_core.telemetry import otel

        with otel.create_span("op"):
            otel.record_operation("op", 0.1)
        monkeypatch.setenv("DO_NOT_TRACK", "1")
        otel._shutdown_otel()
        assert collector == []

    def test_nothing_is_recorded_after_an_opt_out(self, collector, monkeypatch):
        from cua_core.telemetry import otel

        otel.record_operation("before", 0.1)
        monkeypatch.setenv("CUA_TELEMETRY", "0")
        otel.record_operation("while-off", 0.1)
        otel.record_error("while-off", "while-off")
        with otel.create_span("while-off") as span:
            assert span is None
        monkeypatch.setenv("CUA_TELEMETRY", "1")
        otel.record_operation("after", 0.1)
        otel._shutdown_otel()

        sent = b"".join(body for _, _, body in collector)
        assert b"before" in sent and b"after" in sent
        assert b"while-off" not in sent

    def test_the_applications_timeout_does_not_hold_up_the_exit(self, collector, monkeypatch):
        """`OTEL_EXPORTER_OTLP_TIMEOUT` is for the application's collector."""
        from cua_core.telemetry import otel

        monkeypatch.setenv("OTEL_EXPORTER_OTLP_TIMEOUT", "3600")
        import requests

        timeouts = []
        send = requests.Session.send

        def spy(self, request, **kwargs):
            timeouts.append(kwargs["timeout"])
            return send(self, request, **kwargs)

        monkeypatch.setattr(requests.Session, "send", spy)
        with otel.create_span("op"):
            otel.record_operation("op", 0.1)
        otel._shutdown_otel()
        assert len(timeouts) == 2 and max(timeouts) <= 5

    def test_a_failed_span_has_no_exception_text(self, collector):
        from cua_core.telemetry import otel

        with pytest.raises(ValueError, match="typed-secret"):
            with otel.create_span("op"):
                raise ValueError("typed-secret")
        otel._shutdown_otel()

        (trace,) = [body for path, _, body in collector if path == "/v1/traces"]
        assert b"typed-secret" not in trace
        assert b"Traceback" not in trace

    def test_the_applications_certificate_authority_is_not_used(self, collector, monkeypatch):
        """It is for the application's collector, and fails the TLS check of ours."""
        import requests
        from cua_core.telemetry import otel

        for name in ("REQUESTS_CA_BUNDLE", "CURL_CA_BUNDLE"):
            monkeypatch.delenv(name, raising=False)
        monkeypatch.setenv("OTEL_EXPORTER_OTLP_CERTIFICATE", "/host/ca.pem")
        verify = []
        send = requests.Session.send

        def spy(self, request, **kwargs):
            verify.append(kwargs["verify"])
            return send(self, request, **kwargs)

        monkeypatch.setattr(requests.Session, "send", spy)
        with otel.create_span("op"):
            otel.record_operation("op", 0.1)
        otel._shutdown_otel()
        assert verify == [True, True]

    def test_an_endpoint_may_end_with_a_slash(self, collector, monkeypatch):
        """Many servers redirect or refuse "//v1/traces" (this collector does not)."""
        import os

        import requests
        from cua_core.telemetry import otel

        paths = []
        send = requests.Session.send

        def spy(self, request, **kwargs):
            paths.append(request.path_url)
            return send(self, request, **kwargs)

        monkeypatch.setattr(requests.Session, "send", spy)
        monkeypatch.setenv("CUA_OTEL_ENDPOINT", os.environ["CUA_OTEL_ENDPOINT"] + "/")
        with otel.create_span("op"):
            otel.record_operation("op", 0.1)
        otel._shutdown_otel()
        assert sorted(paths) == ["/v1/metrics", "/v1/traces"]

    def test_the_applications_traces_stay_apart(self, collector):
        from cua_core.telemetry import otel
        from opentelemetry.sdk.trace import TracerProvider

        application = TracerProvider().get_tracer("application")
        with application.start_as_current_span("request") as request:
            with otel.create_span("outer") as outer:
                otel.record_operation("op", 0.1)
                with application.start_as_current_span("query") as query:
                    pass
                with otel.create_span("inner") as inner:
                    pass
        otel._shutdown_otel()

        # The application's own span stays under its request, not under ours.
        assert query.parent.span_id == request.context.span_id
        assert outer.parent is None
        assert inner.parent.span_id == outer.context.span_id
        assert {path for path, _, _ in collector} == {"/v1/metrics", "/v1/traces"}
        trace_id = request.context.trace_id.to_bytes(16, "big")
        assert not [path for path, _, body in collector if trace_id in body]

    def test_a_metrics_failure_does_not_lose_the_spans(self, collector, monkeypatch):
        from cua_core.telemetry import otel

        with otel.create_span("op"):
            pass
        monkeypatch.setattr(
            otel._meter_provider, "shutdown", MagicMock(side_effect=RuntimeError("collector"))
        )
        otel._shutdown_otel()
        assert [path for path, _, _ in collector] == ["/v1/traces"]


class TestInterruptedCalls:
    """A cancelled or interrupted call did not succeed."""

    @pytest.fixture
    def recorded(self, clean_env, monkeypatch):
        from cua_core.telemetry import otel

        calls: list = []
        monkeypatch.setattr(otel, "_initialize_otel", lambda: False)
        for name in ("record_operation", "record_error"):
            monkeypatch.setattr(otel, name, lambda *a, _name=name, **k: calls.append((_name, a, k)))
        return calls

    def test_a_cancelled_async_call_is_an_error(self, recorded):
        import asyncio

        from cua_core.telemetry import otel

        @otel.instrument_async("op")
        async def cancelled():
            raise asyncio.CancelledError

        with pytest.raises(asyncio.CancelledError):
            asyncio.run(cancelled())
        assert "CancelledError" in str(recorded) and "'success'" not in str(recorded)

    def test_an_interrupted_sync_call_is_an_error(self, recorded):
        from cua_core.telemetry import otel

        @otel.instrument_sync("op")
        def interrupted():
            raise KeyboardInterrupt

        with pytest.raises(KeyboardInterrupt):
            interrupted()
        assert "KeyboardInterrupt" in str(recorded) and "'success'" not in str(recorded)

    def test_the_span_of_an_interrupted_call_is_an_error(self, monkeypatch):
        trace = pytest.importorskip("opentelemetry.trace")
        from cua_core.telemetry import otel

        span = MagicMock()
        tracer = MagicMock()
        tracer.start_span.return_value = span
        monkeypatch.setattr(otel, "_initialize_otel", lambda: True)
        monkeypatch.setattr(otel, "_tracer", tracer)
        with pytest.raises(KeyboardInterrupt):
            with otel.create_span("op"):
                raise KeyboardInterrupt
        span.set_status.assert_called_once_with(trace.StatusCode.ERROR)
        span.end.assert_called_once_with()


class TestPostHogQueue:
    """Events recorded while there is no client yet."""

    def test_the_queue_is_bounded(self, clean_env, mock_posthog_client):
        from cua_core.telemetry.posthog import PostHogTelemetryClient

        factory, _ = mock_posthog_client
        factory.side_effect = RuntimeError("no client")
        client = PostHogTelemetryClient()
        for index in range(5000):
            client.record_event("e", {"index": index})
        assert len(client.queued_events) <= 1000
        assert client.queued_events[-1]["properties"]["index"] == 4999

    def test_a_failed_replay_sends_no_event_twice(self, clean_env, mock_posthog_client):
        from cua_core.telemetry.posthog import PostHogTelemetryClient

        factory, instance = mock_posthog_client
        factory.side_effect = RuntimeError("no client")
        client = PostHogTelemetryClient()
        client.record_event("first")
        client.record_event("second")

        factory.reset_mock(side_effect=True)
        sent = []

        def capture(event, **_):
            if event == "second":
                raise RuntimeError("bad event")
            sent.append(event)

        instance.capture.side_effect = capture
        client.record_event("third")
        client.record_event("fourth")
        assert sent == ["first", "third", "fourth"]
        assert factory.call_count == 1

    @staticmethod
    def _record_while_the_client_is_created(monkeypatch, factory, instance, count):
        """`count` threads record; the client is ready only after all of them began."""
        import threading

        from cua_core.telemetry.posthog import PostHogTelemetryClient

        monkeypatch.setenv("CUA_TELEMETRY", "0")
        client = PostHogTelemetryClient()
        monkeypatch.setenv("CUA_TELEMETRY", "1")
        creating, release = threading.Event(), threading.Event()

        def create(*_args, **_kwargs):
            creating.set()
            release.wait(10)
            return instance

        factory.side_effect = create
        threads = [
            threading.Thread(target=client.record_event, args=(f"event-{index}",))
            for index in range(count)
        ]
        threads[0].start()
        assert creating.wait(10)
        for thread in threads[1:]:
            thread.start()
        for thread in threads[1:]:
            thread.join(0.3)
        release.set()
        for thread in threads:
            thread.join(10)
        return client

    def test_threads_that_record_first_share_one_client(
        self, clean_env, mock_posthog_client, monkeypatch
    ):
        """A second client would never be stopped, nor drop its events at an opt-out."""
        factory, instance = mock_posthog_client
        self._record_while_the_client_is_created(monkeypatch, factory, instance, 3)
        assert factory.call_count == 1
        sent = sorted(call.kwargs["event"] for call in instance.capture.call_args_list)
        assert sent == ["event-0", "event-1", "event-2"]


class TestInstallationId:
    def test_processes_that_start_together_share_one_id(
        self, clean_env, mock_posthog_client, monkeypatch
    ):
        import uuid

        from cua_core.telemetry import posthog as ph_mod

        id_file = clean_env / ".config" / "cua" / "installation_id"

        def other_process_is_first():
            id_file.parent.mkdir(parents=True, exist_ok=True)
            id_file.write_text("id-of-the-other-process")
            return uuid.UUID(int=1)

        monkeypatch.setattr(ph_mod.uuid, "uuid4", other_process_is_first)
        client = ph_mod.PostHogTelemetryClient()
        assert client.installation_id == "id-of-the-other-process"
        assert id_file.read_text() == "id-of-the-other-process"
        assert list(id_file.parent.iterdir()) == [id_file]

    @pytest.mark.parametrize("content", [b"", b"\xff\xfe"])
    def test_a_file_without_an_id_is_replaced(self, clean_env, mock_posthog_client, content):
        from cua_core.telemetry.posthog import PostHogTelemetryClient

        id_file = clean_env / ".config" / "cua" / "installation_id"
        id_file.parent.mkdir(parents=True)
        id_file.write_bytes(content)
        client = PostHogTelemetryClient()
        assert id_file.read_text() == client.installation_id
        assert list(id_file.parent.iterdir()) == [id_file]


class TestPostHogDelivery:
    """The real client: what is sent, and how long that may take."""

    def test_events_are_sent_on_flush_and_on_destroy(self, real_posthog):
        from cua_core.telemetry import record_event
        from cua_core.telemetry.posthog import PostHogTelemetryClient

        received, _ = real_posthog
        record_event("event-flushed")
        assert PostHogTelemetryClient.get_client().flush() is True
        assert b"event-flushed" in b"".join(received)
        record_event("event-destroyed")
        PostHogTelemetryClient.destroy_client()
        assert b"event-destroyed" in b"".join(received)

    @pytest.mark.parametrize("then", ["record", "flush", "destroy"])
    def test_events_pending_at_an_opt_out_are_dropped(self, real_posthog, monkeypatch, then):
        import threading
        import time

        from cua_core.telemetry import posthog as ph_mod
        from cua_core.telemetry import record_event
        from cua_core.telemetry.posthog import PostHogTelemetryClient

        received, hang = real_posthog
        real = ph_mod.posthog.Posthog
        monkeypatch.setattr(
            ph_mod.posthog, "Posthog", lambda *a, **k: real(*a, **k, flush_interval=0.1)
        )
        client = PostHogTelemetryClient.get_client()
        # The first upload is under way, so the second event waits its turn.
        hang.set()
        record_event("event-under-way")
        for _ in range(100):
            if received:
                break
            time.sleep(0.05)
        record_event("event-queued")

        monkeypatch.setenv("CUA_TELEMETRY", "0")
        call = {
            "record": lambda: record_event("event-after"),
            "flush": client.flush,
            "destroy": PostHogTelemetryClient.destroy_client,
        }[then]
        worker = threading.Thread(target=call, daemon=True)
        worker.start()
        worker.join(0.3)
        hang.clear()  # the network is back
        worker.join(8)
        time.sleep(0.7)
        sent = b"".join(received)
        assert b"event-under-way" in sent
        assert b"event-queued" not in sent and b"event-after" not in sent

    @pytest.mark.parametrize("queued", [False, True], ids=["direct", "queued"])
    def test_the_applications_posthog_context_is_not_sent(self, real_posthog, monkeypatch, queued):
        """An application that uses PostHog too tags its context with the email,
        page and session of its own user (its Django middleware does)."""
        import json

        import posthog
        from cua_core.telemetry import record_event
        from cua_core.telemetry.posthog import PostHogTelemetryClient

        received, _ = real_posthog
        if queued:  # the first event is replayed when the client is created
            monkeypatch.setenv("CUA_TELEMETRY", "0")
            PostHogTelemetryClient.get_client()
            monkeypatch.setenv("CUA_TELEMETRY", "1")
        with posthog.new_context():
            posthog.identify_context("host-user")
            posthog.set_context_session("host-session")
            posthog.tag("email", "host-email")
            posthog.tag("$current_url", "https://host-url")
            record_event("event", {"key": "value"})
            # The application's own events keep their tags.
            assert posthog.get_tags() == {"email": "host-email", "$current_url": "https://host-url"}
        assert PostHogTelemetryClient.get_client().flush() is True

        (event,) = [event for body in received for event in json.loads(body)["batch"]]
        assert event["distinct_id"] == PostHogTelemetryClient.get_client().installation_id
        assert event["properties"]["key"] == "value"
        assert not {"email", "$current_url", "$session_id"} & set(event["properties"])
        assert "host-" not in json.dumps(event)

    def test_telemetry_can_be_turned_on_again(self, real_posthog, monkeypatch):
        from cua_core.telemetry import record_event
        from cua_core.telemetry.posthog import PostHogTelemetryClient

        received, _ = real_posthog
        monkeypatch.setenv("CUA_TELEMETRY", "0")
        record_event("event-off")
        monkeypatch.setenv("CUA_TELEMETRY", "1")
        record_event("event-on")
        assert PostHogTelemetryClient.get_client().flush() is True
        assert b"event-on" in b"".join(received) and b"event-off" not in b"".join(received)

    @pytest.mark.parametrize("how", ["flush", "destroy"])
    def test_a_dead_network_does_not_block_the_caller(self, real_posthog, how):
        from cua_core.telemetry import record_event
        from cua_core.telemetry.posthog import PostHogTelemetryClient

        _, hang = real_posthog
        hang.set()
        record_event("event")
        client = PostHogTelemetryClient.get_client()
        call = client.flush if how == "flush" else PostHogTelemetryClient.destroy_client
        assert _returns_within(8, call)

    def test_uploads_are_bounded_for_the_exit_of_the_process(self, clean_env, mock_posthog_client):
        """The exit hook of posthog 7 waits for the upload in flight."""
        from cua_core.telemetry.posthog import PostHogTelemetryClient

        factory, _ = mock_posthog_client
        PostHogTelemetryClient()
        options = factory.call_args.kwargs
        assert options["timeout"] * (options["max_retries"] + 1) <= 10

    def test_two_threads_share_one_client(self, clean_env, mock_posthog_client):
        import threading
        import time

        from cua_core.telemetry.posthog import PostHogTelemetryClient

        factory, instance = mock_posthog_client

        def slow(*_args, **_kwargs):
            time.sleep(0.1)
            return instance

        factory.side_effect = slow
        clients: list = []
        threads = [
            threading.Thread(target=lambda: clients.append(PostHogTelemetryClient.get_client()))
            for _ in range(4)
        ]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join()
        assert len({id(client) for client in clients}) == 1
        assert factory.call_count == 1


def test_events_carry_the_version_of_the_package():
    from importlib.metadata import version

    import cua_core
    from cua_core.telemetry import otel

    assert cua_core.__version__ == otel._get_sdk_version() == version("cua-core")
