"""Steve Assist AssistantServer for EVA-Bench.

Steve (https://github.com/daemon4d-us/steve-assist) is a Rust phone agent that
already speaks Twilio Media Streams on its ``/media-stream`` WebSocket, the
same framing the EVA user simulator uses. This server is therefore a thin
proxy:

    User simulator  --(Twilio frames, 8 kHz mu-law)-->  this bridge  -->  Steve
    User simulator  <--(paced 20 ms frames)----------  this bridge  <--  Steve

Steve runs its own cascade (Deepgram STT -> LLM -> ElevenLabs TTS). The bridge
opens the call in Steve's evaluation mode by sending an ``eval`` custom
parameter on the ``start`` event (instructions, scenario clock, tool schemas,
EVA's fixed greeting, optional model override). In that mode Steve reports, on
the same socket:

- ``transcript``      {text}                 what Steve's STT heard (one user turn)
- ``assistant_text``  {text, model, usage}   what Steve is about to speak
- ``tool_call``       {toolCall: {id, name, arguments}}  answered with
  ``tool_result`` {id, result}; the bridge runs it through EVA's ToolExecutor
- ``assistant_interrupted`` {heardText}      the caller barged in; only this was heard
- ``media`` / ``clear`` / ``mark``           audio, exactly as to Twilio

Steve sends each reply's audio in one burst, as Twilio buffers it; the bridge
paces it to the simulator in real time so the simulator's turn detection sees
a natural stream. Like Twilio, it echoes each ``mark`` back to Steve when
playback reaches it, and on ``clear`` drops the queued audio and echoes the
pending marks at once; Steve uses the echoes to know what the caller heard.

Config (``EVA_FRAMEWORK=steve``)::

    EVA_MODEL__S2S=steve
    EVA_MODEL__S2S_PARAMS='{"url": "ws://127.0.0.1:8080/media-stream",
                            "api_key": "<steve-eval-token output>",
                            "model": "nvidia/nemotron-3-super-120b-a12b"}'

``api_key`` is Steve's organization API token (``steve-eval-token``); it falls
back to the ``STEVE_API_TOKEN`` environment variable. EVA's config validation
requires the ``api_key`` field for every speech framework.
``model`` is optional; without it Steve uses its agent profile's model, and it
must be a model the Steve server's ``LLM_PROVIDER`` serves.
"""

from __future__ import annotations

import asyncio
import base64
import contextlib
import json
import os
import time
import uuid
from pathlib import Path
from typing import Any

try:
    import audioop
except ImportError:  # Python 3.13+
    import audioop_lts as audioop  # type: ignore[no-redef]

import uvicorn
import websockets
from fastapi import FastAPI, WebSocket, WebSocketDisconnect

from eva.assistant.base_server import AbstractAssistantServer
from eva.assistant.pipeline.observers import FrameworkLogWriter, MetricsLogWriter
from eva.models.agents import AgentConfig
from eva.models.config import ModelConfig
from eva.utils.audio_utils import (
    MulawStreamUpsampler,
    create_twilio_media_message,
    parse_twilio_media_message,
)
from eva.utils.logging import get_logger

logger = get_logger(__name__)

_RECORDING_SAMPLE_RATE = 16000
MULAW_CHUNK_SIZE = 160  # 20 ms at 8 kHz
MULAW_CHUNK_DURATION_S = 0.02
ULAW_SILENCE = b"\xff" * MULAW_CHUNK_SIZE
# Real Twilio streams never pause; if the simulator goes quiet for longer than
# this, the bridge keeps Steve's STT fed with silence so it can endpoint.
_KEEPALIVE_GAP_S = 0.1
_DEFAULT_CALLER_PHONE = "+15550100000"


def _pad_buffer_to_walltime(buffer: bytearray, elapsed_s: float, sample_rate: int) -> None:
    """Pad a 16-bit mono PCM buffer with silence up to ``elapsed_s`` of real time."""
    target_bytes = int(elapsed_s * sample_rate) * 2
    if len(buffer) < target_bytes:
        buffer.extend(b"\x00" * (target_bytes - len(buffer)))


def build_steve_tools(agent: AgentConfig) -> list[dict[str, Any]]:
    """EVA agent tools as Steve's eval tool list: name, description, JSON Schema."""
    tools: list[dict[str, Any]] = []
    for tool in agent.tools or []:
        tools.append(
            {
                "name": tool.function_name,
                "description": f"{tool.name}: {tool.description}",
                "inputSchema": {
                    "type": "object",
                    "properties": tool.get_parameter_properties(),
                    "required": tool.get_required_param_names(),
                },
            }
        )
    return tools


class SteveAssistantServer(AbstractAssistantServer):
    def __init__(
        self,
        current_date_time: str,
        pipeline_config: ModelConfig,
        agent: AgentConfig,
        agent_config_path: str,
        scenario_db_path: str,
        output_dir: Path,
        port: int,
        conversation_id: str,
        language: str = "en",
    ):
        super().__init__(
            current_date_time=current_date_time,
            pipeline_config=pipeline_config,
            agent=agent,
            agent_config_path=agent_config_path,
            scenario_db_path=scenario_db_path,
            output_dir=output_dir,
            port=port,
            conversation_id=conversation_id,
            language=language,
        )
        self._audio_sample_rate = _RECORDING_SAMPLE_RATE

        params = self.pipeline_config.s2s_params or {}
        self._steve_url: str = params.get("url", "ws://127.0.0.1:8080/media-stream")
        self._api_token: str | None = (
            params.get("api_key") or params.get("api_token") or os.environ.get("STEVE_API_TOKEN")
        )
        if not self._api_token:
            raise ValueError("Steve needs an API token: set s2s_params.api_key or STEVE_API_TOKEN")
        self._steve_model: str | None = params.get("model") or None
        self._caller_phone: str = params.get("caller_phone", _DEFAULT_CALLER_PHONE)
        # Label for metrics: the model under test, or Steve's profile default.
        self._model = f"steve/{self._steve_model}" if self._steve_model else "steve"

        self._system_prompt = self._build_system_prompt()
        self._tools = build_steve_tools(agent)

    # ── lifecycle ────────────────────────────────────────────────────────

    async def start(self) -> None:
        if self._running:
            logger.warning("Server already running")
            return
        self.output_dir.mkdir(parents=True, exist_ok=True)
        self._fw_log = FrameworkLogWriter(self.output_dir)
        self._metrics_log = MetricsLogWriter(self.output_dir)

        self._app = FastAPI()

        @self._app.websocket("/ws")
        async def websocket_endpoint(websocket: WebSocket):
            await websocket.accept()
            await self._handle_session(websocket)

        @self._app.websocket("/")
        async def websocket_root(websocket: WebSocket):
            await websocket.accept()
            await self._handle_session(websocket)

        config = uvicorn.Config(self._app, host="0.0.0.0", port=self.port, log_level="warning", lifespan="off")
        self._server = uvicorn.Server(config)
        self._running = True
        self._server_task = asyncio.create_task(self._server.serve())
        while not self._server.started:
            await asyncio.sleep(0.01)
        logger.info(f"Steve bridge started on ws://localhost:{self.port} -> {self._steve_url}")

    async def _shutdown(self) -> None:
        if not self._running:
            return
        self._running = False
        if self._server:
            self._server.should_exit = True
            if self._server_task:
                try:
                    await asyncio.wait_for(self._server_task, timeout=5.0)
                except TimeoutError:
                    self._server_task.cancel()
                    with contextlib.suppress(asyncio.CancelledError):
                        await self._server_task
                except (asyncio.CancelledError, KeyboardInterrupt):
                    pass
            self._server = None
            self._server_task = None
        logger.info(f"Steve bridge stopped on port {self.port}")

    def _eval_params(self) -> dict[str, Any]:
        params: dict[str, Any] = {
            "systemPrompt": self._system_prompt,
            "currentDateTime": self.current_date_time,
            "tools": self._tools,
            "greeting": self.initial_message,
        }
        if self._steve_model:
            params["model"] = self._steve_model
        return params

    # ── one conversation ─────────────────────────────────────────────────

    async def _handle_session(self, websocket: WebSocket) -> None:  # noqa: C901
        stream_sid = self.conversation_id
        steve_sid = f"MZeva{uuid.uuid4().hex[:24]}"
        call_sid = f"EVA{uuid.uuid4().hex[:24]}"
        sim_connected = True

        # Turn state
        user_speech_start_ts: str | None = None
        user_speech_stop_ts: str | None = None
        transcript_ts: str | None = None
        pending_text: str | None = None  # assistant text whose audio has not started yet
        next_audio_starts_turn = True
        record_t0: float | None = None
        pad_user_on_turn_start = True
        last_sent_to_steve = time.monotonic()
        steve_closed = asyncio.Event()

        # Items: ("audio", mulaw, pcm, turn_start) or ("mark", name, None, False).
        audio_queue: asyncio.Queue[tuple[str, Any, Any, bool]] = asyncio.Queue()
        user_upsampler = MulawStreamUpsampler(self._audio_sample_rate)
        assistant_upsampler = MulawStreamUpsampler(self._audio_sample_rate)

        def now_ms() -> str:
            return str(int(round(time.time() * 1000)))

        def flush_pending_text(ts: str) -> None:
            nonlocal pending_text
            if pending_text is None:
                return
            self.audit_log.append_assistant_output(pending_text, timestamp_ms=ts)
            self._fw_log.llm_response(pending_text)
            self._fw_log.tts_text(pending_text)
            pending_text = None

        try:
            steve = await websockets.connect(self._steve_url, max_size=None, open_timeout=15)
        except Exception as e:
            logger.error(f"Could not connect to Steve at {self._steve_url}: {e}")
            return

        send_lock = asyncio.Lock()

        async def send_steve(payload: dict) -> None:
            """Send to Steve; once Steve has hung up, drop silently so the caller's
            side keeps running until Steve's last words have played."""
            nonlocal last_sent_to_steve
            if steve_closed.is_set():
                return
            async with send_lock:
                try:
                    await steve.send(json.dumps(payload))
                except websockets.ConnectionClosed:
                    return
                if payload.get("event") == "media":
                    last_sent_to_steve = time.monotonic()

        async def echo_mark(name: str) -> None:
            await send_steve({"event": "mark", "streamSid": steve_sid, "mark": {"name": name}})

        def mark_last_assistant_interrupted(heard: str) -> None:
            """Rewrite the last assistant turn to what the caller heard, EVA's way."""
            nonlocal pending_text
            label = f"{heard} [interrupted]" if heard else "[interrupted]"
            if pending_text is not None:  # its audio never started
                pending_text = None
                self.audit_log.append_assistant_output(label, timestamp_ms=now_ms())
            else:
                for entry in reversed(self.audit_log.transcript):
                    if entry.get("message_type") == "assistant":
                        entry["value"] = label
                        break
                for m in reversed(self.audit_log.conversation_messages):
                    if getattr(m, "role", None) is not None and str(m.role).lower().endswith("assistant"):
                        m.content = label
                        break
            self._fw_log.s2s_transcript(heard)
            self._fw_log.turn_end(was_interrupted=True)

        try:
            await send_steve({"event": "connected", "protocol": "Call", "version": "1.0.0"})
            await send_steve(
                {
                    "event": "start",
                    "streamSid": steve_sid,
                    "start": {
                        "callSid": call_sid,
                        "tracks": ["inbound"],
                        "customParameters": {
                            "token": self._api_token,
                            "callerPhone": self._caller_phone,
                            "eval": json.dumps(self._eval_params(), ensure_ascii=False),
                        },
                    },
                }
            )
            self._fw_log.turn_start()

            async def forward_user_audio() -> None:
                nonlocal stream_sid, sim_connected, user_speech_start_ts, user_speech_stop_ts
                nonlocal record_t0, pad_user_on_turn_start, next_audio_starts_turn
                try:
                    while sim_connected and self._running:
                        try:
                            raw = await asyncio.wait_for(websocket.receive_text(), timeout=1.0)
                        except TimeoutError:
                            continue
                        try:
                            msg = json.loads(raw)
                        except json.JSONDecodeError:
                            continue
                        event = msg.get("event")
                        if event == "start":
                            stream_sid = msg.get("start", {}).get("streamSid", stream_sid)
                        elif event == "stop":
                            sim_connected = False
                            break
                        elif event == "user_speech_start":
                            user_speech_start_ts = msg.get("timestamp_ms")
                            pad_user_on_turn_start = True
                            self._fw_log.turn_end(was_interrupted=False)
                        elif event == "user_speech_stop":
                            user_speech_stop_ts = msg.get("timestamp_ms")
                        elif event == "media":
                            mulaw = parse_twilio_media_message(raw)
                            if not mulaw:
                                continue
                            now = time.monotonic()
                            if record_t0 is None:
                                record_t0 = now
                            if pad_user_on_turn_start:
                                _pad_buffer_to_walltime(
                                    self.user_audio_buffer, now - record_t0, self._audio_sample_rate
                                )
                                pad_user_on_turn_start = False
                            self.user_audio_buffer.extend(user_upsampler.process(mulaw))
                            await send_steve(
                                {
                                    "event": "media",
                                    "streamSid": steve_sid,
                                    "media": {"payload": msg["media"]["payload"]},
                                }
                            )
                except WebSocketDisconnect:
                    pass
                finally:
                    sim_connected = False

            async def keep_steve_fed() -> None:
                """Send silence when the simulator pauses, as a phone line would."""
                silence = {
                    "event": "media",
                    "streamSid": steve_sid,
                    "media": {"payload": base64.b64encode(ULAW_SILENCE).decode()},
                }
                while sim_connected and self._running and not steve_closed.is_set():
                    await asyncio.sleep(MULAW_CHUNK_DURATION_S)
                    if time.monotonic() - last_sent_to_steve > _KEEPALIVE_GAP_S:
                        with contextlib.suppress(Exception):
                            await send_steve(silence)

            async def run_tool(call: dict) -> None:
                name = call.get("name", "")
                args = call.get("arguments") or {}
                if isinstance(args, str):
                    try:
                        args = json.loads(args)
                    except json.JSONDecodeError:
                        args = {}
                try:
                    result = await self.execute_tool(name, args)
                except Exception as e:  # a broken tool must not hang the call
                    logger.error(f"Tool {name} raised: {e}", exc_info=True)
                    result = {"status": "error", "message": str(e)}
                with contextlib.suppress(Exception):
                    await send_steve({"event": "tool_result", "id": call.get("id"), "result": result})

            async def receive_from_steve() -> None:
                nonlocal pending_text, next_audio_starts_turn, transcript_ts, user_speech_start_ts
                try:
                    async for raw in steve:
                        try:
                            msg = json.loads(raw)
                        except (json.JSONDecodeError, TypeError):
                            continue
                        event = msg.get("event")
                        if event == "media":
                            mulaw = base64.b64decode(msg["media"]["payload"])
                            for i in range(0, len(mulaw), MULAW_CHUNK_SIZE):
                                chunk = mulaw[i : i + MULAW_CHUNK_SIZE]
                                if len(chunk) < MULAW_CHUNK_SIZE:
                                    chunk = chunk + ULAW_SILENCE[: MULAW_CHUNK_SIZE - len(chunk)]
                                pcm = assistant_upsampler.process(chunk)
                                await audio_queue.put(("audio", chunk, pcm, next_audio_starts_turn))
                                next_audio_starts_turn = False
                        elif event == "mark":
                            await audio_queue.put(("mark", (msg.get("mark") or {}).get("name", ""), None, False))
                        elif event == "clear":
                            # Like Twilio: drop queued audio, echo pending marks now.
                            while not audio_queue.empty():
                                kind, value, _, _ = audio_queue.get_nowait()
                                if kind == "mark":
                                    await echo_mark(value)
                        elif event == "assistant_interrupted":
                            heard = msg.get("heardText", "")
                            logger.info(f"Caller barged in; Steve was heard saying: {heard!r}")
                            mark_last_assistant_interrupted(heard)
                        elif event == "transcript":
                            transcript_ts = now_ms()
                            text = msg.get("text", "")
                            logger.info(f"Steve heard: {text}")
                            self.audit_log.append_user_input(text, timestamp_ms=user_speech_start_ts or transcript_ts)
                            user_speech_start_ts = None
                        elif event == "assistant_text":
                            # A new reply: any earlier one that never got audio is logged now.
                            flush_pending_text(now_ms())
                            pending_text = msg.get("text", "")
                            next_audio_starts_turn = True
                            usage = msg.get("usage") or {}
                            if usage and self._metrics_log:
                                self._metrics_log.write_token_usage(
                                    processor="steve",
                                    model=msg.get("model") or self._model,
                                    prompt_tokens=int(usage.get("inputTokens", 0)),
                                    completion_tokens=int(usage.get("outputTokens", 0)),
                                )
                            logger.info(f"Steve says: {pending_text}")
                        elif event == "tool_call":
                            asyncio.create_task(run_tool(msg.get("toolCall") or {}))
                except websockets.ConnectionClosed:
                    pass
                finally:
                    logger.info("Steve closed the stream")
                    steve_closed.set()

            async def pace_audio_output() -> None:
                nonlocal record_t0, user_speech_stop_ts, transcript_ts, sim_connected
                next_send = time.monotonic()
                while self._running:
                    if steve_closed.is_set() and audio_queue.empty():
                        return  # Steve hung up and its farewell has played out
                    try:
                        kind, mulaw, pcm, turn_start = await asyncio.wait_for(audio_queue.get(), timeout=0.5)
                    except TimeoutError:
                        continue
                    if kind == "mark":
                        await echo_mark(mulaw)  # playback reached it
                        continue
                    now = time.monotonic()
                    if record_t0 is None:
                        record_t0 = now
                    if turn_start:
                        ts = now_ms()
                        _pad_buffer_to_walltime(self.assistant_audio_buffer, now - record_t0, self._audio_sample_rate)
                        self._fw_log.turn_start()
                        flush_pending_text(ts)
                        # Caller-perceived latency: end of the caller's speech (the
                        # simulator's VAD) to Steve's first audio. Falls back to when
                        # Steve's STT finalized the turn. Absent for the greeting.
                        ref = user_speech_stop_ts or transcript_ts
                        if ref and self._metrics_log:
                            latency_ms = int(ts) - int(ref)
                            if 0 < latency_ms < 30_000:
                                self._metrics_log.write_latency("model_response", latency_ms / 1000, self._model)
                        user_speech_stop_ts = None
                        transcript_ts = None
                    self.assistant_audio_buffer.extend(pcm)
                    try:
                        await websocket.send_text(create_twilio_media_message(stream_sid, mulaw))
                    except Exception:
                        sim_connected = False
                        return
                    if next_send <= now:
                        next_send = now
                    next_send += MULAW_CHUNK_DURATION_S
                    sleep_s = next_send - time.monotonic()
                    if sleep_s > 0:
                        await asyncio.sleep(sleep_s)

            tasks = {
                asyncio.create_task(forward_user_audio(), name="user_audio"),
                asyncio.create_task(keep_steve_fed(), name="keepalive"),
                asyncio.create_task(receive_from_steve(), name="steve_events"),
                asyncio.create_task(pace_audio_output(), name="audio_pacer"),
            }
            # The call ends when the simulator hangs up, or when Steve hangs up and
            # its last words have been played (the pacer returns).
            enders = {t for t in tasks if t.get_name() in ("user_audio", "audio_pacer")}
            done, _ = await asyncio.wait(enders, return_when=asyncio.FIRST_COMPLETED)
            for t in done:
                if not t.cancelled() and t.exception():
                    logger.error(f"Steve bridge task {t.get_name()} failed: {t.exception()}")
            for t in tasks - done:
                t.cancel()
                with contextlib.suppress(asyncio.CancelledError, Exception):
                    await t
        except Exception as e:
            logger.error(f"Steve session error: {e}", exc_info=True)
        finally:
            flush_pending_text(now_ms())
            # Keep both recording tracks the same length (the call's wall time).
            if record_t0 is not None:
                elapsed = time.monotonic() - record_t0
                _pad_buffer_to_walltime(self.user_audio_buffer, elapsed, self._audio_sample_rate)
                _pad_buffer_to_walltime(self.assistant_audio_buffer, elapsed, self._audio_sample_rate)
            with contextlib.suppress(Exception):
                await steve.send(json.dumps({"event": "stop", "streamSid": steve_sid}))
            with contextlib.suppress(Exception):
                await steve.close()
            # If Steve hung up, hang up on the caller too, as the phone network would.
            if steve_closed.is_set():
                with contextlib.suppress(Exception):
                    await websocket.close()
            logger.info("Steve call finished")
