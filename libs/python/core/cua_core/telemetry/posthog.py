"""Telemetry client using PostHog for collecting anonymous usage data."""

from __future__ import annotations

import contextvars
import logging
import os
import queue
import tempfile
import threading
import uuid
from collections import deque
from pathlib import Path
from typing import Any, Callable, Deque, Dict, Optional

import posthog
from cua_core import __version__
from cua_core.telemetry._config import telemetry_enabled_from_env

logger = logging.getLogger("core.telemetry")

# Public PostHog config for anonymous telemetry
# These values are intentionally public and meant for anonymous telemetry only
# https://posthog.com/docs/product-analytics/troubleshooting#is-it-ok-for-my-api-key-to-be-exposed-and-public
PUBLIC_POSTHOG_API_KEY = "phc_eSkLnbLxsnYFaXksif1ksbrNzYlJShr35miFLDppF14"
PUBLIC_POSTHOG_HOST = "https://eu.i.posthog.com"

#: Events kept while there is no client. The oldest go first.
_MAX_QUEUED_EVENTS = 1000

#: Seconds one upload may take, and how often it is tried again. The defaults
#: of posthog (15 s, 3 times) hold up the exit of a process for a minute when
#: the network is down.
_UPLOAD_TIMEOUT_SECONDS = 5
_UPLOAD_RETRIES = 1

#: Seconds `flush()` and `destroy_client()` may block their caller.
_DRAIN_TIMEOUT_SECONDS = 5.0


def _run_bounded(call: Callable[[], Any]) -> bool:
    """Runs `call`, which may block for as long as the network is down, for at
    most `_DRAIN_TIMEOUT_SECONDS`. Whether it returned in time without error."""
    done = threading.Event()

    def run() -> None:
        try:
            call()
            done.set()
        except Exception as e:
            logger.debug(f"PostHog client error: {type(e).__name__}")

    worker = threading.Thread(target=run, name="cua-telemetry-drain", daemon=True)
    try:
        worker.start()
    except RuntimeError:  # the interpreter is exiting: the client's own hook sends
        return False
    worker.join(_DRAIN_TIMEOUT_SECONDS)
    return done.is_set()


def _read_id(id_file: Path) -> Optional[str]:
    """The installation id in `id_file`, or None if there is none to read."""
    try:
        return id_file.read_text().strip() or None
    except FileNotFoundError:
        return None
    except Exception as e:
        logger.debug(f"Error reading installation id file: {type(e).__name__}")
        return None


def _publish_id(id_file: Path, new_id: str) -> str:
    """Write `new_id` to `id_file` and return the id that the file holds.

    Processes that start together all find no file. The first complete id stays,
    and the others use it. A file without a readable id is replaced.
    """
    fd, name = tempfile.mkstemp(dir=id_file.parent, prefix=".installation_id.")
    temp = Path(name)
    try:
        with os.fdopen(fd, "w") as f:
            f.write(new_id)
        try:
            os.link(temp, id_file)
            return new_id
        except OSError:  # it exists, or the file system has no hard links
            stored_id = _read_id(id_file)
            if stored_id:
                return stored_id
        os.replace(temp, id_file)
        return new_id
    finally:
        temp.unlink(missing_ok=True)


def _discard_pending(client: Any) -> None:
    """Stops `client` and drops the events it has not sent."""
    try:
        for consumer in client.consumers or ():
            consumer.pause()
        for _ in range(client.queue.qsize()):
            client.queue.get_nowait()
            client.queue.task_done()
    except queue.Empty:  # a consumer took the rest
        pass
    except Exception as e:
        logger.debug(f"Failed to discard telemetry events: {type(e).__name__}")


class PostHogTelemetryClient:
    """Collects and reports anonymous telemetry data via PostHog.

    Privacy rules enforced here:

    * enablement follows :func:`cua_core.telemetry._config.telemetry_enabled_from_env`
      (``DO_NOT_TRACK``, ``CUA_TELEMETRY``, legacy switches, CI default off)
    * a dedicated ``posthog.Posthog`` client is used with GeoIP disabled; the
      global ``posthog`` module configuration is never touched
    * the PostHog context of the host application (tags, session) is never sent
    * every event carries ``$process_person_profile: False``; no ``$identify``
    * the installation id file is only created while telemetry is enabled
    * events not sent yet when telemetry is turned off are dropped
    * the installation id, API key and event properties are only logged at DEBUG
    """

    # Global singleton (class-managed)
    _singleton: Optional["PostHogTelemetryClient"] = None
    _singleton_lock = threading.Lock()

    def __init__(self):
        """Initialize PostHog telemetry client."""
        self.installation_id: Optional[str] = None
        self.initialized = False
        self.queued_events: Deque[Dict[str, Any]] = deque(maxlen=_MAX_QUEUED_EVENTS)
        self._client: Optional[Any] = None
        # Guards the switch between queueing events and having a client.
        self._client_lock = threading.RLock()

        if self.is_telemetry_enabled():
            logger.debug("Telemetry enabled")
            self.installation_id = self._get_or_create_installation_id()
            self._initialize_posthog()
        else:
            logger.debug("Telemetry disabled")

    @classmethod
    def is_telemetry_enabled(cls) -> bool:
        """True if telemetry is currently active for this process."""
        return telemetry_enabled_from_env()

    def _get_or_create_installation_id(self) -> str:
        """Get or create a random installation id that persists across runs.

        Stored in ``~/.config/cua/installation_id`` so that the id survives
        package upgrades and is shared across venvs. It is a random UUID and is
        not derived from any personal information. Only called while telemetry
        is enabled.
        """
        try:
            config_dir = Path.home() / ".config" / "cua"
            id_file = config_dir / "installation_id"

            stored_id = _read_id(id_file)
            if stored_id:
                return stored_id

            try:
                config_dir.mkdir(parents=True, exist_ok=True)
                return _publish_id(id_file, str(uuid.uuid4()))
            except Exception as e:
                logger.debug(f"Could not write installation id: {type(e).__name__}")
        except Exception as e:
            logger.debug(f"Error accessing cua config directory: {type(e).__name__}")

        # Last resort: in-memory id (does not persist across runs)
        return str(uuid.uuid4())

    def _create_client(self) -> Any:
        """Create a dedicated PostHog client (never the global module client)."""
        return posthog.Posthog(
            PUBLIC_POSTHOG_API_KEY,
            host=PUBLIC_POSTHOG_HOST,
            disable_geoip=True,
            debug=os.environ.get("CUA_TELEMETRY_DEBUG", "").lower() == "on",
            timeout=_UPLOAD_TIMEOUT_SECONDS,
            max_retries=_UPLOAD_RETRIES,
        )

    def _capture(self, event_name: str, properties: Dict[str, Any]) -> None:
        """Hand an event to the client; one that it refuses is dropped.

        This only queues the event. The client's worker thread delivers it, and
        its exit hook sends what is left. A flush here would block the caller,
        often an event loop, for as long as the network is down.

        It runs in an empty context. The tags and the session of
        ``posthog.new_context()`` are shared by all clients in the process, so an
        application that uses PostHog too would add the email and page of its own
        user to our event.
        """
        client = self._client
        if client is None:  # telemetry was turned off meanwhile
            return
        try:
            contextvars.Context().run(
                client.capture,
                distinct_id=self.installation_id,
                event=event_name,
                properties=properties,
                disable_geoip=True,
            )
        except Exception as e:
            logger.debug(f"Failed to send telemetry event: {type(e).__name__}")

    def _discard(self) -> None:
        """Drops every event not sent yet: telemetry was turned off."""
        with self._client_lock:
            client, self._client = self._client, None
            self.initialized = False
            self.queued_events.clear()
        if client is not None:
            _discard_pending(client)

    def _initialize_posthog(self) -> bool:
        """Initialize the PostHog client.

        Returns:
            bool: True if initialized successfully, False otherwise
        """
        with self._client_lock:
            if self.initialized:
                return True
            if not self.is_telemetry_enabled():
                return False

            try:
                if self.installation_id is None:
                    self.installation_id = self._get_or_create_installation_id()
                self._client = self._create_client()
            except Exception as e:
                logger.debug(f"Failed to initialize PostHog: {type(e).__name__}")
                return False

            self.initialized = True
            while self.queued_events:
                event = self.queued_events.popleft()
                self._capture(event["event"], event["properties"])
            return True

    def record_event(self, event_name: str, properties: Optional[Dict[str, Any]] = None) -> None:
        """Record an event with optional properties.

        Args:
            event_name: Name of the event
            properties: Event properties (must not contain personal data)
        """
        if not self.is_telemetry_enabled():
            self._discard()
            return

        event_properties = {
            "version": __version__,
            **(properties or {}),
            "$process_person_profile": False,
            "$geoip_disable": True,
        }
        logger.debug(f"Recording telemetry event: {event_name}")

        with self._client_lock:
            if not self.initialized:
                self.queued_events.append({"event": event_name, "properties": event_properties})
                self._initialize_posthog()
                return
        self._capture(event_name, event_properties)

    def flush(self) -> bool:
        """Flush any pending events to PostHog, for a few seconds at most.

        Returns:
            bool: True if successful, False otherwise
        """
        if not self.is_telemetry_enabled():
            self._discard()
            return False
        if not self.initialized and not self._initialize_posthog():
            return False

        client = self._client
        return client is not None and _run_bounded(client.flush)

    @classmethod
    def get_client(cls) -> "PostHogTelemetryClient":
        """Return the global PostHogTelemetryClient instance, creating it if needed."""
        with cls._singleton_lock:
            if cls._singleton is None:
                cls._singleton = cls()
            return cls._singleton

    @classmethod
    def destroy_client(cls) -> None:
        """Destroy the global PostHogTelemetryClient instance. Its pending
        events are sent first, for a few seconds at most, or dropped if
        telemetry was turned off."""
        with cls._singleton_lock:
            inst, cls._singleton = cls._singleton, None
        if inst is None:
            return
        client = inst._client
        if client is None:
            return
        if not cls.is_telemetry_enabled() or not _run_bounded(client.shutdown):
            inst._discard()


def destroy_telemetry_client() -> None:
    """Destroy the global PostHogTelemetryClient instance (class-managed)."""
    PostHogTelemetryClient.destroy_client()


def is_telemetry_enabled() -> bool:
    return PostHogTelemetryClient.is_telemetry_enabled()


def record_event(event_name: str, properties: Optional[Dict[str, Any]] | None = None) -> None:
    """Record an arbitrary PostHog event."""
    PostHogTelemetryClient.get_client().record_event(event_name, properties or {})
