# Transcript 149: LiteLLM Proxy Pass-Through Authentication Bypass for Watsonx and Langfuse

## Overview

This transcript records wire evidence reproducing the pass-through authentication bypass in LiteLLM's route access control checks (upstream PR [BerriAI/litellm#55007](https://github.com/BerriAI/litellm/pull/55007), `fix(auth): require allowed_passthrough_routes for /watsonx and /langfuse pass-through`).

In unpatched LiteLLM (`v1.109.0`):
1. `RouteChecks.non_proxy_admin_allowed_routes_check()` restricts non-admin callers to their granted routes.
2. For generic pass-through endpoints, `is_auth_enforced_pass_through_route(route, method)` is called to determine whether `allowed_passthrough_routes` verification must be enforced.
3. Unpatched `is_auth_enforced_pass_through_route()` only checked dynamic endpoints registered in `InitPassThroughEndpointHelpers.get_registered_pass_through_route(route)`.
4. The built-in `/watsonx` and `/langfuse` proxy endpoints are hardcoded routes rather than dynamically registered pass-through endpoints. As a result, `is_auth_enforced_pass_through_route()` returned `False`.
5. Non-admin callers with virtual keys having no pass-through grants (e.g. empty permissions or standard LLM-only permissions) bypassed `allowed_passthrough_routes` checks entirely. Requests to `/watsonx/*` and `/langfuse/*` were permitted, allowing unauthorized callers to leverage proxy-stored server credentials (such as `WATSONX_APIKEY` and Langfuse project credentials) to make arbitrary upstream calls.

Under upstream PR #55007:
- `_PROXY_CREDENTIAL_PASS_THROUGH_ROUTES = ("/watsonx", "/langfuse")` is defined.
- `is_auth_enforced_pass_through_route()` returns `True` for `/watsonx` and `/langfuse` prefixes.
- Requests without explicit `allowed_passthrough_routes` permission are rejected with HTTP 403 Forbidden.

## Environment

- Target: LiteLLM `v1.109.0` (commit `cfe0100e1fca613e7b1af27dd1fe4807ca4d1d1a` and upstream `main` `60fc121ce8ab995cb2997e0bbd0a980ee93c627d`)
- Upstream PR: [BerriAI/litellm#55007](https://github.com/BerriAI/litellm/pull/55007)
- Python Environment: Python 3.12 (`/Users/atharva/.cache/kr-hunt-1027/venv`)
- Execution Date: 2026-11-29

## Differential Control Ladder

1. **Defect 1 (Watsonx ungranted key bypasses pass-through auth)**:
   - Call: Ungranted virtual key accesses `/watsonx/v1/deployments`.
   - Result: HTTP 200 Allowed, bypassing `allowed_passthrough_routes` check (5/5 runs).
2. **Defect 2 (Langfuse ungranted key bypasses pass-through auth)**:
   - Call: Ungranted virtual key accesses `/langfuse/api/public/traces`.
   - Result: HTTP 200 Allowed, bypassing `allowed_passthrough_routes` check (5/5 runs).
3. **Control 1 (Patched Watsonx ungranted key denied)**:
   - Call: Ungranted virtual key accesses `/watsonx/v1/deployments` under PR #55007 fix.
   - Result: HTTP 403 Forbidden with `allowed_passthrough_routes` detail (5/5 runs).
4. **Control 2 (Patched Langfuse ungranted key denied)**:
   - Call: Ungranted virtual key accesses `/langfuse/api/public/traces` under PR #55007 fix.
   - Result: HTTP 403 Forbidden with `allowed_passthrough_routes` detail (5/5 runs).
5. **Control 3 (Granted Watsonx key allowed)**:
   - Call: Virtual key with `allowed_passthrough_routes: ["/watsonx"]` accesses `/watsonx/v1/deployments`.
   - Result: HTTP 200 Allowed (5/5 runs).
6. **Control 4 (Granted Langfuse key allowed)**:
   - Call: Virtual key with `allowed_passthrough_routes: ["/langfuse"]` accesses `/langfuse/api/public/traces`.
   - Result: HTTP 200 Allowed (5/5 runs).

## Artifacts in `wire/`

- `defect-watsonx-ungranted-key-bypasses-auth.json`: Unauthenticated pass-through allowed for Watsonx endpoint.
- `defect-langfuse-ungranted-key-bypasses-auth.json`: Unauthenticated pass-through allowed for Langfuse endpoint.
- `control-watsonx-patched-ungranted-key-denied.json`: HTTP 403 rejection on Watsonx when pass-through is enforced.
- `control-langfuse-patched-ungranted-key-denied.json`: HTTP 403 rejection on Langfuse when pass-through is enforced.
- `control-watsonx-granted-key-allowed.json`: HTTP 200 allowed for key with explicit Watsonx grant.
- `control-langfuse-granted-key-allowed.json`: HTTP 200 allowed for key with explicit Langfuse grant.
- `results.json`: 5 of 5 runs producing identical results across all conditions.
