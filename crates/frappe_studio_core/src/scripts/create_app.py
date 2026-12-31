"""Non-interactive Frappe app boilerplate helper driven by JSON on stdin."""

from __future__ import annotations

import inspect
import json
import os
import sys
from typing import Any


class _AttrDict(dict):
    """Minimal frappe._dict fallback supporting both dict and attribute access."""

    def __getattr__(self, key: str) -> Any:
        try:
            return self[key]
        except KeyError as exc:
            raise AttributeError(key) from exc

    def __setattr__(self, key: str, value: Any) -> None:
        self[key] = value

    def __delattr__(self, key: str) -> None:
        try:
            del self[key]
        except KeyError as exc:
            raise AttributeError(key) from exc


def _build_hooks(hooks_data: dict[str, Any]) -> Any:
    try:
        from frappe import _dict as frappe_dict

        return frappe_dict(hooks_data)
    except Exception:
        return _AttrDict(hooks_data)


def _bind_boilerplate_args(
    func: Any,
    available: dict[str, Any],
) -> tuple[list[Any], dict[str, Any]]:
    sig = inspect.signature(func)
    pos_args: list[Any] = []
    kw_args: dict[str, Any] = {}

    for param in sig.parameters.values():
        if param.kind in (
            inspect.Parameter.VAR_POSITIONAL,
            inspect.Parameter.VAR_KEYWORD,
        ):
            continue

        if param.name in available:
            if param.kind is inspect.Parameter.POSITIONAL_ONLY:
                pos_args.append(available[param.name])
            else:
                kw_args[param.name] = available[param.name]
        elif param.default is inspect.Parameter.empty:
            raise RuntimeError(
                f"Unsupported required parameter '{param.name}' in {getattr(func, '__name__', '_create_app_boilerplate')}"
            )

    return pos_args, kw_args


def _read_payload() -> dict[str, Any]:
    raw = sys.stdin.read()
    if not raw.strip():
        raise ValueError("Expected JSON payload on stdin.")
    payload = json.loads(raw)
    if not isinstance(payload, dict):
        raise ValueError("JSON payload must be an object.")
    return payload


def _pick_value(payload: dict[str, Any], camel: str, snake: str, default: Any = "") -> Any:
    if camel in payload and payload[camel] is not None:
        return payload[camel]
    if snake in payload and payload[snake] is not None:
        return payload[snake]
    return default


def main() -> int:
    payload = _read_payload()
    bench_path = _pick_value(payload, "benchPath", "bench_path", "").strip()
    app_name = _pick_value(payload, "appName", "app_name", "").strip()
    if not bench_path or not app_name:
        raise ValueError("Payload must include non-empty benchPath and appName.")

    apps_dir = os.path.join(bench_path, "apps")
    frappe_app_dir = os.path.join(apps_dir, "frappe")
    if os.path.isdir(frappe_app_dir) and frappe_app_dir not in sys.path:
        sys.path.insert(0, frappe_app_dir)

    os.makedirs(apps_dir, exist_ok=True)

    create_github_workflow = bool(
        _pick_value(payload, "createGithubWorkflow", "create_github_workflow", False)
    )
    raw_app_title = str(_pick_value(payload, "appTitle", "app_title", "")).strip()
    app_title = raw_app_title or app_name.replace("_", " ").title()
    hooks_data: dict[str, Any] = {
        "app_name": app_name,
        "app_title": app_title,
        "app_description": str(
            _pick_value(payload, "appDescription", "app_description", "")
        ),
        "app_publisher": str(
            _pick_value(payload, "appPublisher", "app_publisher", "")
        ),
        "app_email": str(_pick_value(payload, "appEmail", "app_email", "")),
        "app_license": str(_pick_value(payload, "appLicense", "app_license", "MIT")),
        "create_github_workflow": create_github_workflow,
        "branch_name": str(
            _pick_value(payload, "branchName", "branch_name", "develop")
        ),
    }
    hooks = _build_hooks(hooks_data)

    from frappe.utils import boilerplate

    create_boilerplate = getattr(boilerplate, "_create_app_boilerplate", None) or getattr(
        boilerplate, "_create_boilerplate", None
    )
    if create_boilerplate is None:
        raise ImportError(
            "frappe.utils.boilerplate does not expose _create_app_boilerplate"
        )

    available: dict[str, Any] = {
        "dest": apps_dir,
        "apps_dir": apps_dir,
        "hooks": hooks,
        "no_git": True,
        **hooks_data,
    }
    pos_args, kw_args = _bind_boilerplate_args(create_boilerplate, available)
    create_boilerplate(*pos_args, **kw_args)
    print(f"Created boilerplate for {app_name} in {apps_dir}")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except Exception as exc:
        print(str(exc), file=sys.stderr)
        raise SystemExit(1)
