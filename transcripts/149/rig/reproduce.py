#!/usr/bin/env python3
"""Reproduction rig for LiteLLM bug 149:
Proxy credential pass-through routes (/watsonx and /langfuse) omit auth enforcement,
allowing ungranted virtual keys to consume server credentials.

Upstream PR: https://github.com/BerriAI/litellm/pull/55007
Commit: 248873f1c259fd1f1229c27cdce1cf27544a7fb2
"""

from collections.abc import Callable
import json
from pathlib import Path
import sys
from typing import Any
from unittest.mock import MagicMock

from fastapi import HTTPException
from litellm.proxy._types import LitellmUserRoles, UserAPIKeyAuth
from litellm.proxy.auth.route_checks import RouteChecks


def run_route_check(
    route: str,
    method: str,
    token: UserAPIKeyAuth,
    patch_route_check: bool = False,
) -> tuple[int, str | None, bool]:
    """Execute RouteChecks.non_proxy_admin_allowed_routes_check.

    Returns:
        (status_code, error_detail, allowed)
    """
    req = MagicMock()
    req.method = method

    orig_is_auth = RouteChecks.is_auth_enforced_pass_through_route

    if patch_route_check:
        # Patch simulating PR 55007
        proxy_credential_routes = ("/watsonx", "/langfuse")

        @staticmethod
        def patched_is_auth(route: str, method: str | None = None, **kwargs: Any) -> bool:
            if any(route == p or route.startswith(p + "/") for p in proxy_credential_routes):
                return True
            return orig_is_auth(route=route, method=method)

        RouteChecks.is_auth_enforced_pass_through_route = patched_is_auth

    try:
        RouteChecks.non_proxy_admin_allowed_routes_check(
            user_obj=None,
            _user_role=token.user_role,
            route=route,
            request=req,
            valid_token=token,
            request_data={},
        )
        return 200, None, True
    except HTTPException as exc:
        return exc.status_code, str(exc.detail), False
    finally:
        RouteChecks.is_auth_enforced_pass_through_route = orig_is_auth


def run_reproduction(wire_dir: Path) -> dict[str, Any]:
    wire_dir.mkdir(parents=True, exist_ok=True)

    # 1. Defect: Watsonx ungranted key bypasses auth
    watsonx_route = "/watsonx/ml/v1/text/generation"
    langfuse_route = "/langfuse/api/public/traces"

    ungranted_token = UserAPIKeyAuth(
        token="sk-ungranted-dev-key",
        user_role=LitellmUserRoles.INTERNAL_USER.value,
        metadata={},
    )
    watsonx_granted_token = UserAPIKeyAuth(
        token="sk-watsonx-granted-key",
        user_role=LitellmUserRoles.INTERNAL_USER.value,
        metadata={"allowed_passthrough_routes": ["/watsonx"]},
    )
    langfuse_granted_token = UserAPIKeyAuth(
        token="sk-langfuse-granted-key",
        user_role=LitellmUserRoles.INTERNAL_USER.value,
        metadata={"allowed_passthrough_routes": ["/langfuse"]},
    )

    # Defect runs on unpatched gateway
    status_w_def, err_w_def, allowed_w_def = run_route_check(
        route=watsonx_route,
        method="POST",
        token=ungranted_token,
        patch_route_check=False,
    )

    defect_watsonx_payload = {
        "scenario": "defect_watsonx_ungranted_key_bypasses_auth",
        "route": watsonx_route,
        "method": "POST",
        "client_key": ungranted_token.token,
        "allowed_passthrough_routes": [],
        "gateway_status": status_w_def,
        "gateway_error_detail": err_w_def,
        "gateway_allowed": allowed_w_def,
        "is_defect": allowed_w_def and status_w_def == 200,
    }
    (wire_dir / "defect-watsonx-ungranted-key-bypasses-auth.json").write_text(
        json.dumps(defect_watsonx_payload, indent=2) + "\n"
    )

    status_l_def, err_l_def, allowed_l_def = run_route_check(
        route=langfuse_route,
        method="GET",
        token=ungranted_token,
        patch_route_check=False,
    )

    defect_langfuse_payload = {
        "scenario": "defect_langfuse_ungranted_key_bypasses_auth",
        "route": langfuse_route,
        "method": "GET",
        "client_key": ungranted_token.token,
        "allowed_passthrough_routes": [],
        "gateway_status": status_l_def,
        "gateway_error_detail": err_l_def,
        "gateway_allowed": allowed_l_def,
        "is_defect": allowed_l_def and status_l_def == 200,
    }
    (wire_dir / "defect-langfuse-ungranted-key-bypasses-auth.json").write_text(
        json.dumps(defect_langfuse_payload, indent=2) + "\n"
    )

    # Control 1: Patched Watsonx ungranted key is denied 403
    status_w_ctrl, err_w_ctrl, allowed_w_ctrl = run_route_check(
        route=watsonx_route,
        method="POST",
        token=ungranted_token,
        patch_route_check=True,
    )

    control_watsonx_denied_payload = {
        "scenario": "control_watsonx_patched_ungranted_key_denied",
        "route": watsonx_route,
        "method": "POST",
        "client_key": ungranted_token.token,
        "allowed_passthrough_routes": [],
        "gateway_status": status_w_ctrl,
        "gateway_error_detail": err_w_ctrl,
        "gateway_allowed": allowed_w_ctrl,
        "is_conformant": status_w_ctrl == 403 and "allowed_passthrough_routes" in (err_w_ctrl or ""),
    }
    (wire_dir / "control-watsonx-patched-ungranted-key-denied.json").write_text(
        json.dumps(control_watsonx_denied_payload, indent=2) + "\n"
    )

    # Control 2: Patched Langfuse ungranted key is denied 403
    status_l_ctrl, err_l_ctrl, allowed_l_ctrl = run_route_check(
        route=langfuse_route,
        method="GET",
        token=ungranted_token,
        patch_route_check=True,
    )

    control_langfuse_denied_payload = {
        "scenario": "control_langfuse_patched_ungranted_key_denied",
        "route": langfuse_route,
        "method": "GET",
        "client_key": ungranted_token.token,
        "allowed_passthrough_routes": [],
        "gateway_status": status_l_ctrl,
        "gateway_error_detail": err_l_ctrl,
        "gateway_allowed": allowed_l_ctrl,
        "is_conformant": status_l_ctrl == 403 and "allowed_passthrough_routes" in (err_l_ctrl or ""),
    }
    (wire_dir / "control-langfuse-patched-ungranted-key-denied.json").write_text(
        json.dumps(control_langfuse_denied_payload, indent=2) + "\n"
    )

    # Control 3: Watsonx granted key is allowed 200
    status_w_grant, err_w_grant, allowed_w_grant = run_route_check(
        route=watsonx_route,
        method="POST",
        token=watsonx_granted_token,
        patch_route_check=True,
    )

    control_watsonx_granted_payload = {
        "scenario": "control_watsonx_granted_key_allowed",
        "route": watsonx_route,
        "method": "POST",
        "client_key": watsonx_granted_token.token,
        "allowed_passthrough_routes": ["/watsonx"],
        "gateway_status": status_w_grant,
        "gateway_error_detail": err_w_grant,
        "gateway_allowed": allowed_w_grant,
        "is_conformant": status_w_grant == 200 and allowed_w_grant is True,
    }
    (wire_dir / "control-watsonx-granted-key-allowed.json").write_text(
        json.dumps(control_watsonx_granted_payload, indent=2) + "\n"
    )

    # Control 4: Langfuse granted key is allowed 200
    status_l_grant, err_l_grant, allowed_l_grant = run_route_check(
        route=langfuse_route,
        method="GET",
        token=langfuse_granted_token,
        patch_route_check=True,
    )

    control_langfuse_granted_payload = {
        "scenario": "control_langfuse_granted_key_allowed",
        "route": langfuse_route,
        "method": "GET",
        "client_key": langfuse_granted_token.token,
        "allowed_passthrough_routes": ["/langfuse"],
        "gateway_status": status_l_grant,
        "gateway_error_detail": err_l_grant,
        "gateway_allowed": allowed_l_grant,
        "is_conformant": status_l_grant == 200 and allowed_l_grant is True,
    }
    (wire_dir / "control-langfuse-granted-key-allowed.json").write_text(
        json.dumps(control_langfuse_granted_payload, indent=2) + "\n"
    )

    # Run 5 iterations for N of N consistency
    runs = []
    for i in range(1, 6):
        sw_d, _, aw_d = run_route_check(watsonx_route, "POST", ungranted_token, False)
        sl_d, _, al_d = run_route_check(langfuse_route, "GET", ungranted_token, False)

        sw_c, ew_c, aw_c = run_route_check(watsonx_route, "POST", ungranted_token, True)
        sl_c, el_c, al_c = run_route_check(langfuse_route, "GET", ungranted_token, True)

        sw_g, _, aw_g = run_route_check(watsonx_route, "POST", watsonx_granted_token, True)
        sl_g, _, al_g = run_route_check(langfuse_route, "GET", langfuse_granted_token, True)

        run_result = {
            "run": i,
            "defect_watsonx_ungranted_bypassed": sw_d == 200 and aw_d is True,
            "defect_langfuse_ungranted_bypassed": sl_d == 200 and al_d is True,
            "control_watsonx_ungranted_denied": sw_c == 403 and "allowed_passthrough_routes" in (ew_c or ""),
            "control_langfuse_ungranted_denied": sl_c == 403 and "allowed_passthrough_routes" in (el_c or ""),
            "control_watsonx_granted_allowed": sw_g == 200 and aw_g is True,
            "control_langfuse_granted_allowed": sl_g == 200 and al_g is True,
        }
        runs.append(run_result)

    results_payload = {
        "total_runs": 5,
        "runs": runs,
    }
    (wire_dir / "results.json").write_text(
        json.dumps(results_payload, indent=2) + "\n"
    )

    return results_payload


if __name__ == "__main__":
    script_dir = Path(__file__).resolve().parent
    wire_dir = script_dir.parent / "wire"
    results = run_reproduction(wire_dir)
    print("Reproduction complete. Runs summary:")
    for r in results["runs"]:
        print(r)
