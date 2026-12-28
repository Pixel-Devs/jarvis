#!/usr/bin/env python3
"""Validate Jarvis JSON Schema (Draft 2020-12), gateway YAML, and workflow YAMLs."""

from __future__ import annotations

import json
import os
import sys
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parent.parent
SCHEMA_PATH = REPO_ROOT / "contracts" / "schemas" / "events.schema.json"
GATEWAY_PATH = REPO_ROOT / "infra" / "gateway" / "config.yaml"
WORKFLOWS_DIR = REPO_ROOT / ".github" / "workflows"
DEPENDABOT_PATHS = [
    REPO_ROOT / ".github" / "dependabot.yml",
    REPO_ROOT / ".github" / "dependabot.yaml",
]

REQUIRED_DEFS = [
    "Usage",
    "AgentResponsePayload",
    "AudioPlayPayload",
    "SysStatePayload",
    "AgentConfirmPayload",
    "AgentConfirmReplyPayload",
    "AudioWakePayload",
    "AgentCancelPayload",
    "ActiveWindowContext",
    "HostContext",
    "InputTextPayload",
    "EventsInPayload",
    "SysFocusPayload",
    "DigestItem",
    "AgentDigestPayload",
]

STRICT_DEFS = ["Usage", "HostContext", "ActiveWindowContext", "DigestItem"]
NON_DATA_KEYS = {"const", "default", "enum", "examples"}


def load_strict_json(path: Path) -> Any:
    def reject_duplicate_keys(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
        obj: dict[str, Any] = {}
        for key, value in pairs:
            if key in obj:
                raise ValueError(f"Duplicate JSON key {key!r} in {path.relative_to(REPO_ROOT)}")
            obj[key] = value
        return obj

    with path.open("r", encoding="utf-8") as fh:
        return json.load(fh, object_pairs_hook=reject_duplicate_keys)


def load_strict_yaml(path: Path) -> Any:
    import yaml  # type: ignore[import-untyped]

    class StrictSafeLoader(yaml.SafeLoader):
        pass

    def construct_mapping(
        loader: yaml.SafeLoader, node: yaml.MappingNode, deep: bool = False
    ) -> dict[Any, Any]:
        loader.flatten_mapping(node)
        mapping: dict[Any, Any] = {}
        for key_node, value_node in node.value:
            key = loader.construct_object(key_node, deep=deep)
            try:
                hash(key)
            except TypeError as exc:
                raise ValueError(f"Unhashable YAML key {key!r} in {path}") from exc
            if key in mapping:
                raise ValueError(
                    f"Duplicate YAML key {key!r} in {path.relative_to(REPO_ROOT)}"
                )
            mapping[key] = loader.construct_object(value_node, deep=deep)
        return mapping

    StrictSafeLoader.add_constructor(
        yaml.resolver.BaseResolver.DEFAULT_MAPPING_TAG,
        construct_mapping,
    )

    with path.open("r", encoding="utf-8") as fh:
        return yaml.load(fh, Loader=StrictSafeLoader)


def check_refs(node: Any, defs: dict[str, Any], path: str = "$") -> None:
    if isinstance(node, dict):
        if "$ref" in node:
            ref = node["$ref"]
            if not isinstance(ref, str) or not ref.startswith("#/$defs/"):
                raise ValueError(f"Unsupported or invalid $ref at {path}: {ref!r}")
            target = ref.removeprefix("#/$defs/").split("/", 1)[0]
            target = target.replace("~1", "/").replace("~0", "~")
            if target not in defs:
                raise ValueError(f"Dangling $ref at {path}: {ref!r}")
        for key, value in node.items():
            if key in NON_DATA_KEYS or key == "properties":
                if key == "properties" and isinstance(value, dict):
                    for prop_name, prop_schema in value.items():
                        check_refs(prop_schema, defs, f"{path}.properties.{prop_name}")
                continue
            check_refs(value, defs, f"{path}.{key}")
    elif isinstance(node, list):
        for idx, item in enumerate(node):
            check_refs(item, defs, f"{path}[{idx}]")


def validate_events_schema() -> None:
    schema = load_strict_json(SCHEMA_PATH)

    if schema.get("$schema") != "https://json-schema.org/draft/2020-12/schema":
        raise ValueError(f"Unexpected $schema: {schema.get('$schema')!r}")

    schema_id = schema.get("$id")
    if not isinstance(schema_id, str) or not schema_id.strip():
        raise ValueError("Schema missing non-empty string $id")

    expected_required = {"trace_id", "timestamp", "source", "priority", "payload"}
    if set(schema.get("required", [])) != expected_required:
        raise ValueError(f"Top-level required mismatch: {schema.get('required')!r}")

    if schema.get("additionalProperties") is not False:
        raise ValueError("Top-level envelope must set additionalProperties: false")

    defs = schema.get("$defs")
    if not isinstance(defs, dict):
        raise ValueError("Schema missing $defs object")

    missing = [name for name in REQUIRED_DEFS if name not in defs]
    if missing:
        raise ValueError(f"Schema missing required $defs: {missing}")

    for name in STRICT_DEFS:
        if defs[name].get("additionalProperties") is not False:
            raise ValueError(f"$defs.{name} must set additionalProperties: false")

    check_refs(schema, defs)

    require_jsonschema = os.environ.get("REQUIRE_JSONSCHEMA", "").lower() in {"1", "true"}
    try:
        import jsonschema  # type: ignore[import-untyped]
        from referencing import Registry, Resource  # type: ignore[import-untyped]
    except ImportError as exc:
        if require_jsonschema:
            raise RuntimeError(
                f"REQUIRE_JSONSCHEMA is set but required package is unavailable: {exc}"
            ) from exc
        print("events.schema.json structural check OK (jsonschema not installed locally)")
        return

    validator_cls = jsonschema.Draft202012Validator
    validator_cls.check_schema(schema)
    format_checker = validator_cls.FORMAT_CHECKER
    if "date-time" not in format_checker.checkers:
        if require_jsonschema:
            raise RuntimeError(
                "date-time format checker unavailable (install jsonschema[format-nongpl])"
            )
    registry = Registry().with_resource(schema_id, Resource.from_contents(schema))

    def validate_sub(def_name: str | None, instance: Any, should_pass: bool, label: str) -> None:
        sub_schema = schema if def_name is None else {"$ref": f"{schema_id}#/$defs/{def_name}"}
        validator = validator_cls(
            sub_schema,
            registry=registry,
            format_checker=format_checker,
        )
        errors = list(validator.iter_errors(instance))
        if should_pass and errors:
            raise ValueError(f"Fixture {label!r} unexpectedly failed: {errors[0].message}")
        if not should_pass and not errors:
            raise ValueError(f"Negative fixture {label!r} unexpectedly passed")

    # Top-level envelope fixtures
    base_env = {
        "trace_id": "019af000-0000-7000-8000-000000000001",
        "timestamp": "2026-12-26T12:00:00Z",
        "source": "edge-rust/cli",
        "priority": "normal",
        "payload": {"text": "hello"},
    }
    validate_sub(None, base_env, True, "valid envelope")
    validate_sub(None, {**base_env, "extra": 1}, False, "envelope unknown top-level field")
    validate_sub(None, {**base_env, "priority": "urgent"}, False, "envelope invalid priority")
    validate_sub(None, {**base_env, "timestamp": "not-a-date"}, False, "envelope invalid timestamp")
    validate_sub(None, {**base_env, "payload": "bad"}, False, "envelope non-object payload")
    no_trace = {k: v for k, v in base_env.items() if k != "trace_id"}
    validate_sub(None, no_trace, False, "envelope missing trace_id")

    # Usage strictness
    validate_sub(
        "Usage",
        {"prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120},
        True,
        "valid usage",
    )
    validate_sub(
        "Usage",
        {"prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120, "cached_tokens": 50},
        False,
        "usage extra field forbidden",
    )
    validate_sub("Usage", {"prompt_tokens": -1}, False, "usage negative count")
    validate_sub("Usage", {"prompt_tokens": 1.5}, False, "usage float count")
    validate_sub("Usage", {"prompt_tokens": True}, False, "usage boolean count")

    # HostContext & InputTextPayload fixtures
    validate_sub("InputTextPayload", {"text": "oi", "language": "pt"}, True, "plain STT input")
    validate_sub("InputTextPayload", {}, False, "input missing text")
    validate_sub("InputTextPayload", {"text": ""}, False, "input empty text")
    validate_sub(
        "InputTextPayload",
        {
            "text": "analise",
            "context": {
                "sources": ["clipboard", "active_window", "ocr"],
                "clipboard": "snippet",
                "active_window": {"class": "kitty", "title": "dev", "workspace": "1"},
                "ocr_text": "ERR",
                "truncated": True,
            },
        },
        True,
        "full host context",
    )
    validate_sub(
        "InputTextPayload",
        {"text": "oi", "context": None},
        False,
        "input context null forbidden",
    )
    validate_sub("HostContext", {}, False, "host context missing sources")
    validate_sub("HostContext", {"sources": []}, False, "host context empty sources")
    validate_sub("HostContext", {"sources": ["webcam"]}, False, "host context invalid source")
    validate_sub(
        "HostContext",
        {"sources": ["clipboard", "clipboard"], "clipboard": "dup"},
        False,
        "host context duplicate sources forbidden",
    )
    validate_sub(
        "HostContext",
        {"sources": ["clipboard"], "clipboard": None},
        False,
        "host context null clipboard forbidden",
    )
    validate_sub(
        "HostContext",
        {"sources": ["ocr"], "ocr_text": None},
        False,
        "host context null ocr_text forbidden",
    )
    validate_sub(
        "HostContext",
        {"sources": ["active_window"], "active_window": None},
        False,
        "host context null active_window forbidden",
    )
    validate_sub(
        "HostContext",
        {"sources": ["clipboard"], "truncated": "true"},
        False,
        "host context non-boolean truncated",
    )
    validate_sub(
        "HostContext",
        {"sources": ["clipboard"], "clipboard": "x", "extra": 1},
        False,
        "host context extra field forbidden",
    )
    validate_sub("ActiveWindowContext", {"class": "kitty"}, False, "active window missing title")
    validate_sub("ActiveWindowContext", {"title": "dev"}, False, "active window missing class")
    validate_sub(
        "ActiveWindowContext",
        {"class": "kitty", "title": "dev", "extra": 1},
        False,
        "active window extra field forbidden",
    )

    # Remaining $defs positive & negative fixtures
    validate_sub(
        "AgentResponsePayload",
        {
            "text": "ok",
            "seq": 0,
            "is_final": True,
            "model": "jarvis-fast",
            "iterations": 0,
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
        },
        True,
        "valid agent response",
    )
    validate_sub(
        "AgentResponsePayload",
        {"usage": {"cached_tokens": 1}},
        False,
        "agent response invalid nested usage",
    )
    validate_sub(
        "AudioPlayPayload",
        {"audio_id": "t1:0", "seq": 0, "is_final": True, "sample_rate": 22050, "channels": 1},
        True,
        "valid audio play",
    )
    validate_sub(
        "AudioPlayPayload",
        {"audio_id": "t1:0", "sample_rate": 0, "channels": 1},
        False,
        "audio play zero sample rate",
    )
    validate_sub(
        "SysStatePayload",
        {"status": "ready", "service": "core-go", "uptime_sec": 10},
        True,
        "valid sys state",
    )
    validate_sub(
        "SysStatePayload",
        {"status": "ready", "service": "core-go", "uptime_sec": -1},
        False,
        "sys state negative uptime",
    )
    validate_sub(
        "AgentConfirmPayload",
        {
            "confirm_id": "c1",
            "tool": "create_note",
            "access": "write",
            "arguments": {"path": "a.md"},
            "timeout_sec": 30,
            "summary": "Create note",
        },
        True,
        "valid confirm payload",
    )
    validate_sub(
        "AgentConfirmPayload",
        {
            "confirm_id": "c1",
            "tool": "create_note",
            "access": "admin",
            "arguments": {},
            "timeout_sec": 30,
            "summary": "Create note",
        },
        False,
        "confirm payload invalid access",
    )
    validate_sub(
        "AgentConfirmReplyPayload",
        {"confirm_id": "c1", "decision": "approve"},
        True,
        "valid confirm reply",
    )
    validate_sub(
        "AgentConfirmReplyPayload",
        {"confirm_id": "c1", "decision": "maybe"},
        False,
        "confirm reply invalid decision",
    )
    validate_sub(
        "AudioWakePayload",
        {"keyword": "jarvis", "confidence": 0.9, "engine": "ort"},
        True,
        "valid audio wake",
    )
    validate_sub(
        "AudioWakePayload",
        {"keyword": "jarvis", "confidence": 1.5, "engine": "ort"},
        False,
        "audio wake confidence out of range",
    )
    validate_sub(
        "AgentCancelPayload",
        {"target_trace_id": "t1", "reason": "barge_in"},
        True,
        "valid agent cancel",
    )
    validate_sub(
        "AgentCancelPayload",
        {"target_trace_id": "", "reason": "timeout"},
        False,
        "agent cancel invalid target and reason",
    )

    validate_sub(
        "SysStatePayload",
        {
            "status": "ready",
            "service": "core-go",
            "uptime_sec": 10,
            "focus_mode": True,
            "focus_reason": "manual",
            "pending_digest_count": 3,
        },
        True,
        "valid sys state with focus fields",
    )
    validate_sub(
        "SysStatePayload",
        {"status": "ready", "service": "core-go", "uptime_sec": 10, "pending_digest_count": -1},
        False,
        "sys state negative pending_digest_count",
    )
    validate_sub(
        "SysStatePayload",
        {"status": "ready", "service": "core-go", "uptime_sec": 10, "pending_digest_count": 0, "focus_reason": ""},
        True,
        "valid sys state with zero pending_digest_count",
    )
    validate_sub(
        "SysStatePayload",
        {"status": "ready", "service": "core-go", "uptime_sec": 10, "pending_digest_count": True},
        False,
        "sys state bool pending_digest_count",
    )
    validate_sub(
        "SysStatePayload",
        {"status": "ready", "service": "core-go", "uptime_sec": 10, "focus_reason": 123},
        False,
        "sys state non-string focus_reason",
    )
    validate_sub(
        "SysStatePayload",
        {"status": "ready", "service": "core-go", "uptime_sec": 10, "focus_mode": "yes"},
        False,
        "sys state non-boolean focus_mode",
    )
    validate_sub(
        "SysStatePayload",
        {
            "status": "ready",
            "service": "integrations-ts",
            "uptime_sec": 12,
            "mcp_tools": ["list_connectors", "trigger_n8n_webhook"],
            "notes_root": "/data/notes",
            "webhook_ingest_enabled": True,
            "ingest_allowed_apps": ["calendar", "gmail", "n8n", "whatsapp"],
            "n8n_connectors": ["calendar_create", "gmail_send", "whatsapp_send"],
        },
        True,
        "valid sys state for integrations-ts with V1.7 fields",
    )
    validate_sub(
        "SysStatePayload",
        {"status": "ready", "service": "integrations-ts", "uptime_sec": 12, "webhook_ingest_enabled": "yes"},
        False,
        "sys state non-boolean webhook_ingest_enabled",
    )
    validate_sub(
        "SysStatePayload",
        {"status": "ready", "service": "integrations-ts", "uptime_sec": 12, "mcp_tools": [""]},
        False,
        "sys state empty mcp_tools entry",
    )
    validate_sub(
        "SysStatePayload",
        {"status": "ready", "service": "integrations-ts", "uptime_sec": 12, "n8n_connectors": "whatsapp_send"},
        False,
        "sys state non-array n8n_connectors",
    )
    validate_sub(
        "SysStatePayload",
        {"status": "ready", "service": "integrations-ts", "uptime_sec": 12, "ingest_allowed_apps": [""]},
        False,
        "sys state empty ingest_allowed_apps entry",
    )
    validate_sub(
        "SysStatePayload",
        {"status": "ready", "service": "integrations-ts", "uptime_sec": 12, "notes_root": 123},
        False,
        "sys state non-string notes_root",
    )
    validate_sub(
        "SysStatePayload",
        {"status": "ready", "service": "integrations-ts", "uptime_sec": 12, "n8n_connectors": [""]},
        False,
        "sys state empty n8n_connectors entry",
    )
    validate_sub(
        "SysStatePayload",
        {"status": "ready", "service": "integrations-ts", "uptime_sec": 12, "mcp_tools": None},
        False,
        "sys state null mcp_tools",
    )
    validate_sub(
        "SysStatePayload",
        {"status": "ready", "service": "integrations-ts", "uptime_sec": 12, "ingest_allowed_apps": None},
        False,
        "sys state null ingest_allowed_apps",
    )
    validate_sub(
        "SysStatePayload",
        {"status": "ready", "service": "integrations-ts", "uptime_sec": 12, "webhook_ingest_enabled": None},
        False,
        "sys state null webhook_ingest_enabled",
    )
    validate_sub(
        "EventsInPayload",
        {
            "app": "gmail",
            "event_type": "email.received",
            "title": "Invoice ready",
            "body": "Your monthly invoice is available.",
            "sender": "billing@example.com",
            "priority": "urgent",
            "metadata": {"thread_id": "abc"},
        },
        True,
        "valid events in payload",
    )
    validate_sub(
        "EventsInPayload",
        {
            "app": "gmail",
            "event_type": "email.received",
            "title": "Bad priority",
            "body": "x",
            "priority": "critical",
        },
        False,
        "events in invalid priority",
    )
    validate_sub(
        "EventsInPayload",
        {"app": "gmail", "event_type": "email.received", "title": "Ping", "body": "", "priority": "low"},
        True,
        "events in empty body allowed",
    )
    validate_sub(
        "EventsInPayload",
        {"app": "", "event_type": "email.received", "title": "Ping", "body": "", "priority": "low"},
        False,
        "events in empty app",
    )
    validate_sub(
        "EventsInPayload",
        {"app": "gmail", "event_type": "", "title": "Ping", "body": "", "priority": "low"},
        False,
        "events in empty event_type",
    )
    validate_sub(
        "EventsInPayload",
        {"app": "gmail", "event_type": "email.received", "title": "", "body": "", "priority": "low"},
        False,
        "events in empty title",
    )
    validate_sub(
        "EventsInPayload",
        {"app": "gmail", "event_type": "email.received", "title": "Bad", "body": "", "priority": "low", "sender": None},
        False,
        "events in null sender",
    )
    validate_sub(
        "EventsInPayload",
        {"app": "gmail", "event_type": "email.received", "title": "Bad", "body": "", "priority": "low", "metadata": "bad"},
        False,
        "events in non-object metadata",
    )
    validate_sub(
        "EventsInPayload",
        {"app": "gmail", "title": "Missing event_type", "body": "x", "priority": "normal"},
        False,
        "events in missing event_type",
    )
    for v17_app, v17_type in (
        ("n8n", "workflow.completed"),
        ("whatsapp", "message.received"),
        ("gmail", "email.received"),
        ("calendar", "event.upcoming"),
    ):
        v17_payload = {
            "app": v17_app,
            "event_type": v17_type,
            "title": f"Evento {v17_app}",
            "body": "Corpo sintetico.",
            "priority": "normal",
        }
        validate_sub("EventsInPayload", v17_payload, True, f"valid v1.7 events in {v17_app}")
    validate_sub(
        "EventsInPayload",
        {"app": "whatsapp", "event_type": "message.received", "title": "Bad", "body": "x", "priority": "normal", "metadata": None},
        False,
        "events in null metadata",
    )
    validate_sub(
        "EventsInPayload",
        {"app": "whatsapp", "event_type": "message.received", "title": "Bad", "body": "x", "priority": "normal", "metadata": ["arr"]},
        False,
        "events in array metadata",
    )
    validate_sub(
        "EventsInPayload",
        {"app": "calendar", "event_type": "event.upcoming", "title": "Bad", "body": "x", "priority": None},
        False,
        "events in null priority",
    )
    validate_sub(
        "EventsInPayload",
        {"app": "n8n", "event_type": "workflow.failed", "title": "Bad", "body": None, "priority": "high"},
        False,
        "events in null body",
    )
    # Full envelope emitted by integrations-ts/webhook mapping urgent -> envelope high.
    urgent_webhook_env = {
        "trace_id": "019af000-0000-7000-8000-000000000099",
        "timestamp": "2026-12-26T20:00:00.000Z",
        "source": "integrations-ts/webhook",
        "priority": "high",
        "payload": {
            "app": "gmail",
            "event_type": "email.received",
            "title": "Urgent alert",
            "body": "Action needed.",
            "sender": "alerts@example.com",
            "priority": "urgent",
            "metadata": {"source": "n8n"},
        },
    }
    validate_sub(None, urgent_webhook_env, True, "valid v1.7 urgent webhook envelope")
    validate_sub("EventsInPayload", urgent_webhook_env["payload"], True, "valid v1.7 urgent webhook payload")
    validate_sub(
        "SysFocusPayload",
        {"action": "set", "enabled": True, "mode": "manual", "reason": "deep work", "duration_min": 30},
        True,
        "valid sys focus set",
    )
    validate_sub(
        "SysFocusPayload",
        {"action": "toggle", "mode": "manual"},
        True,
        "valid sys focus toggle",
    )
    validate_sub(
        "SysFocusPayload",
        {"action": "digest", "mode": "manual"},
        True,
        "valid sys focus digest",
    )
    validate_sub(
        "SysFocusPayload",
        {"action": "set", "mode": "manual"},
        False,
        "sys focus set missing enabled",
    )
    validate_sub(
        "SysFocusPayload",
        {"action": "toggle", "mode": "schedule"},
        False,
        "sys focus invalid mode",
    )
    validate_sub(
        "SysFocusPayload",
        {"action": "set", "enabled": True, "mode": "manual", "duration_min": 0},
        True,
        "sys focus zero duration_min allowed",
    )
    validate_sub(
        "SysFocusPayload",
        {"action": "set", "enabled": True, "mode": "manual", "duration_min": 10080},
        True,
        "sys focus max duration_min allowed",
    )
    validate_sub(
        "SysFocusPayload",
        {"action": "set", "enabled": True, "mode": "manual", "duration_min": 10081},
        False,
        "sys focus duration_min above max",
    )
    validate_sub(
        "SysFocusPayload",
        {"action": "set", "enabled": True, "mode": "manual", "duration_min": 1.5},
        False,
        "sys focus float duration_min",
    )
    validate_sub(
        "SysFocusPayload",
        {"action": "set", "enabled": True, "mode": "manual", "duration_min": True},
        False,
        "sys focus bool duration_min",
    )
    validate_sub(
        "SysFocusPayload",
        {"action": "set", "enabled": True, "mode": "manual", "duration_min": -5},
        False,
        "sys focus negative duration_min",
    )
    validate_sub(
        "DigestItem",
        {"app": "", "title": "Ping", "priority": "high", "timestamp": "2026-12-26T17:00:00Z"},
        False,
        "digest item empty app",
    )
    validate_sub(
        "DigestItem",
        {"app": "whatsapp", "title": "", "priority": "high", "timestamp": "2026-12-26T17:00:00Z"},
        False,
        "digest item empty title",
    )
    validate_sub(
        "DigestItem",
        {"app": "whatsapp", "title": "Ping", "priority": "critical", "timestamp": "2026-12-26T17:00:00Z"},
        False,
        "digest item invalid priority",
    )
    validate_sub(
        "DigestItem",
        {
            "app": "whatsapp",
            "title": "Ping",
            "priority": "high",
            "timestamp": "2026-12-26T17:00:00Z",
        },
        True,
        "valid digest item",
    )
    validate_sub(
        "DigestItem",
        {
            "app": "whatsapp",
            "title": "Ping",
            "priority": "high",
            "timestamp": "not-a-date",
        },
        False,
        "digest item invalid timestamp",
    )
    validate_sub(
        "DigestItem",
        {
            "app": "whatsapp",
            "title": "Ping",
            "priority": "high",
            "timestamp": "2026-12-26T17:00:00Z",
            "extra": 1,
        },
        False,
        "digest item extra field forbidden",
    )
    validate_sub(
        "AgentDigestPayload",
        {
            "kind": "digest",
            "count": 1,
            "summary": "- whatsapp [high]: Ping",
            "items": [
                {
                    "app": "whatsapp",
                    "title": "Ping",
                    "priority": "high",
                    "timestamp": "2026-12-26T17:00:00Z",
                }
            ],
            "model": "jarvis-local",
        },
        True,
        "valid agent digest payload",
    )
    validate_sub(
        "AgentDigestPayload",
        {
            "kind": "alert",
            "count": 1,
            "summary": "x",
            "items": [],
            "model": "deterministic-fallback",
        },
        False,
        "agent digest invalid kind",
    )
    validate_sub(
        "AgentDigestPayload",
        {
            "kind": "urgent_alert",
            "count": 1,
            "summary": "Alerta",
            "items": [
                {
                    "app": "n8n",
                    "title": "Falha",
                    "priority": "urgent",
                    "timestamp": "2026-12-26T17:00:00Z",
                }
            ],
            "model": "deterministic-fallback",
        },
        True,
        "valid urgent alert payload",
    )
    validate_sub(
        "AgentDigestPayload",
        {"kind": "digest", "count": -1, "summary": "x", "items": [], "model": "jarvis-local"},
        False,
        "agent digest negative count",
    )
    validate_sub(
        "AgentDigestPayload",
        {"kind": "digest", "count": True, "summary": "x", "items": [], "model": "jarvis-local"},
        False,
        "agent digest bool count",
    )
    validate_sub(
        "AgentDigestPayload",
        {"kind": "digest", "count": 0, "summary": "x", "items": [], "model": ""},
        False,
        "agent digest empty model",
    )
    validate_sub(
        "AgentDigestPayload",
        {
            "kind": "urgent_alert",
            "count": 1,
            "summary": "",
            "items": [],
            "model": "deterministic-fallback",
        },
        False,
        "agent digest empty summary",
    )

    print("events.schema.json Draft 2020-12 check & fixtures OK")


def validate_gateway_config() -> None:
    cfg = load_strict_yaml(GATEWAY_PATH)
    if not isinstance(cfg, dict):
        raise ValueError("infra/gateway/config.yaml must decode to a mapping")

    model_list = cfg.get("model_list")
    if not isinstance(model_list, list) or not model_list:
        raise ValueError("gateway config missing non-empty model_list")
    model_names: set[str] = set()
    for entry in model_list:
        if not isinstance(entry, dict):
            raise ValueError(f"gateway model_list entry must be a mapping: {entry!r}")
        name = entry.get("model_name")
        params = entry.get("litellm_params")
        if not isinstance(name, str) or not name.strip():
            raise ValueError(f"gateway model_name must be a non-empty string: {name!r}")
        if not isinstance(params, dict) or not isinstance(params.get("model"), str):
            raise ValueError(f"gateway model {name!r} missing litellm_params.model string")
        model_names.add(name)
    for required in ("jarvis-fast", "jarvis-local"):
        if required not in model_names:
            raise ValueError(f"gateway config missing model_name {required!r}")

    router_settings = cfg.get("router_settings")
    if not isinstance(router_settings, dict):
        raise ValueError("gateway config router_settings must be a mapping")
    fallbacks = router_settings.get("fallbacks")
    if not isinstance(fallbacks, list):
        raise ValueError("gateway config router_settings.fallbacks must be a list")
    has_fast_to_local = False
    for fb in fallbacks:
        if not isinstance(fb, dict):
            raise ValueError(f"gateway fallback entry must be a mapping: {fb!r}")
        for src, targets in fb.items():
            if not isinstance(src, str) or not isinstance(targets, list) or not all(
                isinstance(t, str) for t in targets
            ):
                raise ValueError(f"invalid gateway fallback entry: {fb!r}")
            if src == "jarvis-fast" and "jarvis-local" in targets:
                has_fast_to_local = True
    if not has_fast_to_local:
        raise ValueError(f"gateway config missing fallback jarvis-fast -> jarvis-local: {fallbacks!r}")

    litellm_settings = cfg.get("litellm_settings")
    if not isinstance(litellm_settings, dict) or litellm_settings.get("drop_params") is not True:
        raise ValueError("gateway config must set litellm_settings.drop_params: true")

    general = cfg.get("general_settings")
    if not isinstance(general, dict):
        raise ValueError("gateway config general_settings must be a mapping")
    max_budget = general.get("max_budget")
    if isinstance(max_budget, bool) or not isinstance(max_budget, (int, float)) or max_budget != 5.0:
        raise ValueError(f"gateway config unexpected max_budget: {max_budget!r}")
    if general.get("budget_duration") != "30d":
        raise ValueError(
            f"gateway config unexpected budget_duration: {general.get('budget_duration')!r}"
        )

    print("infra/gateway/config.yaml OK")


def validate_github_yaml() -> None:
    workflows = sorted(WORKFLOWS_DIR.glob("*.yml")) + sorted(WORKFLOWS_DIR.glob("*.yaml"))
    if not workflows:
        raise ValueError("No .github/workflows YAML files found")

    for path in workflows:
        doc = load_strict_yaml(path)
        if not isinstance(doc, dict):
            raise ValueError(f"{path.relative_to(REPO_ROOT)} must decode to a mapping")
        # PyYAML 1.1 decodes unquoted `on:` as boolean True.
        if "on" not in doc and True not in doc:
            raise ValueError(f"{path.relative_to(REPO_ROOT)} missing 'on' trigger")
        jobs = doc.get("jobs")
        if not isinstance(jobs, dict) or not jobs:
            raise ValueError(f"{path.relative_to(REPO_ROOT)} missing non-empty 'jobs' mapping")
        print(f"{path.relative_to(REPO_ROOT)} YAML OK")

    for dep_path in DEPENDABOT_PATHS:
        if not dep_path.exists():
            continue
        doc = load_strict_yaml(dep_path)
        if not isinstance(doc, dict):
            raise ValueError(f"{dep_path.relative_to(REPO_ROOT)} must decode to a mapping")
        if doc.get("version") != 2:
            raise ValueError(f"{dep_path.relative_to(REPO_ROOT)} must specify version: 2")
        updates = doc.get("updates")
        if not isinstance(updates, list) or not updates:
            raise ValueError(f"{dep_path.relative_to(REPO_ROOT)} missing non-empty updates list")
        print(f"{dep_path.relative_to(REPO_ROOT)} YAML OK")


def main() -> int:
    try:
        validate_events_schema()
        validate_gateway_config()
        validate_github_yaml()
    except Exception as exc:
        print(f"VALIDATION FAILED: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
