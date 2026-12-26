#!/usr/bin/env python3
"""Validate Jarvis JSON Schema (Draft 2020-12), gateway YAML, and workflow YAMLs."""

from __future__ import annotations

import json
import os
import sys
from pathlib import Path
from typing import Any

import yaml

REPO_ROOT = Path(__file__).resolve().parent.parent
SCHEMA_PATH = REPO_ROOT / "contracts" / "schemas" / "events.schema.json"
GATEWAY_PATH = REPO_ROOT / "infra" / "gateway" / "config.yaml"
WORKFLOWS_DIR = REPO_ROOT / ".github" / "workflows"
DEPENDABOT_PATH = REPO_ROOT / ".github" / "dependabot.yml"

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
]

STRICT_DEFS = ["Usage", "HostContext", "ActiveWindowContext"]


def check_refs(node: Any, defs: dict[str, Any], path: str = "$") -> None:
    if isinstance(node, dict):
        if "$ref" in node:
            ref = node["$ref"]
            if not isinstance(ref, str) or not ref.startswith("#/$defs/"):
                raise ValueError(f"Unsupported or invalid $ref at {path}: {ref!r}")
            target = ref.removeprefix("#/$defs/")
            if target not in defs:
                raise ValueError(f"Dangling $ref at {path}: {ref!r}")
        for key, value in node.items():
            check_refs(value, defs, f"{path}.{key}")
    elif isinstance(node, list):
        for idx, item in enumerate(node):
            check_refs(item, defs, f"{path}[{idx}]")


def validate_events_schema() -> None:
    with SCHEMA_PATH.open("r", encoding="utf-8") as fh:
        schema = json.load(fh)

    if schema.get("$schema") != "https://json-schema.org/draft/2020-12/schema":
        raise ValueError(f"Unexpected $schema: {schema.get('$schema')!r}")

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

    require_jsonschema = os.environ.get("REQUIRE_JSONSCHEMA") == "1"
    try:
        import jsonschema  # type: ignore[import-untyped]
        from referencing import Registry, Resource  # type: ignore[import-untyped]
    except ImportError:
        if require_jsonschema:
            raise RuntimeError("REQUIRE_JSONSCHEMA=1 but jsonschema package is not installed")
        print("events.schema.json structural check OK (jsonschema not installed locally)")
        return

    validator_cls = jsonschema.Draft202012Validator
    validator_cls.check_schema(schema)
    registry = Registry().with_resource(schema["$id"], Resource.from_contents(schema))

    def validate_sub(def_name: str | None, instance: Any, should_pass: bool, label: str) -> None:
        sub_schema = schema if def_name is None else {"$ref": f"{schema['$id']}#/$defs/{def_name}"}
        validator = validator_cls(sub_schema, registry=registry)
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

    # HostContext & InputTextPayload fixtures
    validate_sub("InputTextPayload", {"text": "oi", "language": "pt"}, True, "plain STT input")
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
        {"sources": ["clipboard"], "clipboard": "x", "extra": 1},
        False,
        "host context extra field forbidden",
    )
    validate_sub(
        "ActiveWindowContext",
        {"class": "kitty"},
        False,
        "active window missing title",
    )

    # Remaining $defs smoke fixtures
    validate_sub(
        "AgentResponsePayload",
        {"text": "ok", "seq": 0, "is_final": True, "model": "jarvis-fast", "iterations": 0},
        True,
        "valid agent response",
    )
    validate_sub(
        "AudioPlayPayload",
        {"audio_id": "t1:0", "seq": 0, "is_final": True, "sample_rate": 22050, "channels": 1},
        True,
        "valid audio play",
    )
    validate_sub(
        "SysStatePayload",
        {"status": "ready", "service": "core-go", "uptime_sec": 10},
        True,
        "valid sys state",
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
        "AgentConfirmReplyPayload",
        {"confirm_id": "c1", "decision": "approve"},
        True,
        "valid confirm reply",
    )
    validate_sub(
        "AudioWakePayload",
        {"keyword": "jarvis", "confidence": 0.9, "engine": "ort"},
        True,
        "valid audio wake",
    )
    validate_sub(
        "AgentCancelPayload",
        {"target_trace_id": "t1", "reason": "barge_in"},
        True,
        "valid agent cancel",
    )

    print("events.schema.json Draft 2020-12 check & fixtures OK")


def validate_gateway_config() -> None:
    with GATEWAY_PATH.open("r", encoding="utf-8") as fh:
        cfg = yaml.safe_load(fh)

    if not isinstance(cfg, dict):
        raise ValueError("infra/gateway/config.yaml must decode to a mapping")

    model_list = cfg.get("model_list")
    if not isinstance(model_list, list):
        raise ValueError("gateway config missing model_list")
    model_names = {entry.get("model_name") for entry in model_list if isinstance(entry, dict)}
    for required in ("jarvis-fast", "jarvis-local"):
        if required not in model_names:
            raise ValueError(f"gateway config missing model_name {required!r}")

    fallbacks = cfg.get("router_settings", {}).get("fallbacks", [])
    if {"jarvis-fast": ["jarvis-local"]} not in fallbacks:
        raise ValueError(f"gateway config missing fallback jarvis-fast -> jarvis-local: {fallbacks!r}")

    if cfg.get("litellm_settings", {}).get("drop_params") is not True:
        raise ValueError("gateway config must set litellm_settings.drop_params: true")

    general = cfg.get("general_settings", {})
    if float(general.get("max_budget", -1)) != 5.0:
        raise ValueError(f"gateway config unexpected max_budget: {general.get('max_budget')!r}")
    if general.get("budget_duration") != "30d":
        raise ValueError(
            f"gateway config unexpected budget_duration: {general.get('budget_duration')!r}"
        )

    print("infra/gateway/config.yaml OK")


def validate_github_yaml() -> None:
    files = sorted(WORKFLOWS_DIR.glob("*.yml")) + sorted(WORKFLOWS_DIR.glob("*.yaml"))
    if DEPENDABOT_PATH.exists():
        files.append(DEPENDABOT_PATH)
    if not files:
        raise ValueError("No .github YAML files found")

    for path in files:
        with path.open("r", encoding="utf-8") as fh:
            doc = yaml.safe_load(fh)
        if not isinstance(doc, dict):
            raise ValueError(f"{path.relative_to(REPO_ROOT)} must decode to a mapping")
        print(f"{path.relative_to(REPO_ROOT)} YAML OK")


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
